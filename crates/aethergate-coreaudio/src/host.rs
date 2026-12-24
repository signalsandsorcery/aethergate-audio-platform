//! The [`Host`]: what a device offers, opening a stream, and watching for changes.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aethergate::{
    Configure, DeviceChoice, DeviceId, DeviceInfo, DeviceSettings, Direction, Event, EventSink,
    Host, HostError, LatencyReport, Mode, OpenError, OpenRequest, Process, Stream, Terminal,
    Transport, Want, Watch, below_floor,
};

use crate::hal::{self, Hal, HalError, MicrophoneAccess, fourcc};
use crate::stream;

/// How often a watch compares the device list.
const WATCH_CHECK: Duration = Duration::from_millis(500);
/// After a stream has written its rate again, it leaves the device's rate alone for this long.
const WRITES_AGAIN: Duration = Duration::from_secs(2);
/// The rates a device listing is checked for.
const COMMON_RATES: [u32; 8] = [
    22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
];

pub(crate) struct Shared {
    pub(crate) hal: Mutex<Box<dyn Hal>>,
    /// The newest watch's sink: an open stream's events go there.
    pub(crate) sink: Mutex<Option<EventSink>>,
    /// The devices this host has a stream open on, once for each stream.
    pub(crate) mine: Mutex<Vec<hal::DeviceId>>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn host_error(e: HalError) -> HostError {
    HostError::Backend {
        code: e.code(),
        text: e.to_string(),
    }
}

pub(crate) fn open_error(e: HalError) -> OpenError {
    OpenError::Backend {
        code: e.code(),
        text: e.to_string(),
    }
}

/// A direction's latency report from the device's terms: device and stream latency, the safety offset apart, and the
/// period as the buffer.
pub(crate) fn latency_report(l: hal::Latency, direction: Direction, block: u32) -> LatencyReport {
    let mut r = LatencyReport::default();
    r.buffer_frames = Some(block);
    let device_frames = l.device.saturating_add(l.stream);
    if direction == Direction::Input {
        r.input_device_frames = Some(device_frames);
        r.input_safety_frames = Some(l.safety_offset);
    } else {
        r.output_device_frames = Some(device_frames);
        r.output_safety_frames = Some(l.safety_offset);
    }
    r
}

pub(crate) fn unsupported(what: impl Into<String>) -> OpenError {
    OpenError::Unsupported { what: what.into() }
}

/// The CoreAudio devices of this Mac.
pub struct CoreAudioHost {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for CoreAudioHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CoreAudioHost")
    }
}

#[cfg(target_os = "macos")]
impl Default for CoreAudioHost {
    fn default() -> Self {
        Self::new()
    }
}

impl CoreAudioHost {
    /// The host. Nothing is opened or asked of CoreAudio yet.
    #[cfg(target_os = "macos")]
    pub fn new() -> CoreAudioHost {
        CoreAudioHost::over(Box::new(crate::sys::CoreAudio::new()))
    }

    pub(crate) fn over(hal: Box<dyn Hal>) -> CoreAudioHost {
        CoreAudioHost {
            shared: Arc::new(Shared {
                hal: Mutex::new(hal),
                sink: Mutex::new(None),
                mine: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Whether this app may use the microphone, as the system has it now. It shows nothing and asks nothing. An input opens
    /// only when the answer is [`MicrophoneAccess::Allowed`].
    pub fn microphone_access(&self) -> Result<MicrophoneAccess, HostError> {
        lock(&self.shared.hal)
            .microphone_access()
            .map_err(host_error)
    }

    /// The names of a device's output channels, in order. A channel the device does not name is `Output <n>`.
    pub fn output_channel_names(&self, id: &DeviceId) -> Result<Vec<String>, HostError> {
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        let dev = find(hal, id)
            .map_err(host_error)?
            .ok_or(HostError::NoSuchDevice)?;
        let total = channels(hal, dev, Direction::Output).map_err(host_error)?;
        hal::channel_names(hal, dev, Direction::Output, total).map_err(host_error)
    }
}

fn find(hal: &mut dyn Hal, id: &DeviceId) -> Result<Option<hal::DeviceId>, HalError> {
    Ok(hal
        .devices()?
        .into_iter()
        .find(|&d| hal.uid(d).is_ok_and(|u| u == id.0)))
}

pub(crate) fn channels(
    hal: &mut dyn Hal,
    dev: hal::DeviceId,
    dir: Direction,
) -> Result<u32, HalError> {
    Ok(hal.layout(dev, dir)?.iter().sum())
}

fn offers(ranges: &[(f64, f64)], rate: u32) -> bool {
    ranges
        .iter()
        .any(|&(lo, hi)| (lo..=hi).contains(&f64::from(rate)))
}

/// A device's terminal in a direction: its first stream's terminal type, else its data source (a built-in output that
/// switches between its speaker and the headphone jack names it there).
fn terminal(hal: &mut dyn Hal, dev: hal::DeviceId, dir: Direction) -> Terminal {
    const BY_TYPE: [(&[u8; 4], Terminal); 12] = [
        (b"spkr", Terminal::Speaker),
        (b"lfes", Terminal::Speaker),
        (b"rspk", Terminal::Speaker),
        (b"hdph", Terminal::Headphones),
        (b"line", Terminal::Line),
        (b"spdf", Terminal::Digital),
        (b"hdmi", Terminal::Digital),
        (b"dprt", Terminal::Digital),
        (b"micr", Terminal::Microphone),
        (b"hmic", Terminal::Microphone),
        (b"rmic", Terminal::Microphone),
        (b"tty_", Terminal::Unknown),
    ];
    let code = hal.terminal_type(dev, dir).unwrap_or(0);
    if let Some((_, t)) = BY_TYPE.iter().find(|(c, _)| fourcc(c) == code) {
        return *t;
    }
    source(hal, dev, dir).unwrap_or(Terminal::Unknown)
}

/// What a device's data source is, if it has one that is known.
pub(crate) fn source(hal: &mut dyn Hal, dev: hal::DeviceId, dir: Direction) -> Option<Terminal> {
    const BY_SOURCE: [(&[u8; 4], Terminal); 4] = [
        (b"ispk", Terminal::Speaker),
        (b"espk", Terminal::Speaker),
        (b"hdpn", Terminal::Headphones),
        (b"imic", Terminal::Microphone),
    ];
    let source = hal.data_source(dev, dir).ok().flatten();
    BY_SOURCE
        .iter()
        .find(|(c, _)| Some(fourcc(c)) == source)
        .map(|(_, t)| *t)
}

fn transport(code: u32) -> Transport {
    const BUILT_IN: u32 = fourcc(b"bltn");
    const USB: u32 = fourcc(b"usb ");
    const BLUETOOTH: u32 = fourcc(b"blue");
    const BLUETOOTH_LE: u32 = fourcc(b"blea");
    const VIRTUAL: u32 = fourcc(b"virt");
    match code {
        BUILT_IN => Transport::BuiltIn,
        USB => Transport::Usb,
        BLUETOOTH | BLUETOOTH_LE => Transport::Bluetooth,
        VIRTUAL => Transport::Virtual,
        _ => Transport::Unknown,
    }
}

/// The devices' ids, and the default output's and input's.
type Listing = (Vec<DeviceId>, [Option<DeviceId>; 2]);
const DIRECTIONS: [Direction; 2] = [Direction::Output, Direction::Input];

fn listing(hal: &mut dyn Hal) -> Result<Listing, HalError> {
    let mut ids = Vec::new();
    for dev in hal.devices()? {
        if DIRECTIONS
            .iter()
            .any(|&dir| channels(hal, dev, dir).is_ok_and(|c| c > 0))
            && let Ok(uid) = hal.uid(dev)
        {
            ids.push(DeviceId(uid));
        }
    }
    let defaults = DIRECTIONS.map(|dir| {
        hal.default_device(dir)
            .and_then(|d| hal.uid(d))
            .ok()
            .map(DeviceId)
    });
    Ok((ids, defaults))
}

/// A thread that runs `tick` every `every` until it is stopped.
pub(crate) struct Ticker {
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Ticker {
    pub(crate) fn start(
        name: &str,
        every: Duration,
        mut tick: impl FnMut() + Send + 'static,
    ) -> std::io::Result<Ticker> {
        let (stop, stopped) = mpsc::channel();
        let thread = thread::Builder::new().name(name.into()).spawn(move || {
            while stopped.recv_timeout(every) == Err(RecvTimeoutError::Timeout) {
                tick();
            }
        })?;
        Ok(Ticker { stop, thread })
    }

    pub(crate) fn stop(self) {
        drop(self.stop);
        let _ = self.thread.join();
    }
}

impl Host for CoreAudioHost {
    fn name(&self) -> &str {
        "coreaudio"
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        let defaults = DIRECTIONS.map(|dir| hal.default_device(dir).ok());
        let mut found = Vec::new();
        for dev in hal.devices().map_err(host_error)? {
            // A device can go away while it is being read: it is then left out.
            let [outputs, inputs] = DIRECTIONS.map(|dir| channels(hal, dev, dir).unwrap_or(0));
            let Ok(uid) = hal.uid(dev) else { continue };
            let directions: Vec<Direction> = DIRECTIONS
                .into_iter()
                .zip([outputs, inputs])
                .filter(|d| d.1 > 0)
                .map(|d| d.0)
                .collect();
            if directions.is_empty() {
                continue;
            }
            let name = hal.name(dev).unwrap_or_default();
            let ranges = hal.available_nominal_sample_rates(dev).unwrap_or_default();
            let mut info = DeviceInfo::new(DeviceId(uid), name, directions);
            let known = |count: u32| u16::try_from(count).ok().filter(|c| *c > 0);
            info.output_channels = known(outputs);
            info.input_channels = known(inputs);
            info.rates = COMMON_RATES
                .into_iter()
                .filter(|&r| offers(&ranges, r))
                .collect();
            info.is_default = defaults.contains(&Some(dev));
            info.default_for = DIRECTIONS
                .iter()
                .zip(defaults)
                .filter(|(_, d)| *d == Some(dev))
                .map(|(dir, _)| *dir)
                .collect();
            info.transport = hal
                .transport_type(dev)
                .map_or(Transport::Unknown, transport);
            info.terminal = terminal(hal, dev, info.directions[0]);
            // The device's flag counts this process too, so with a stream of ours open it cannot tell: `None`.
            info.in_use_elsewhere = if lock(&self.shared.mine).contains(&dev) {
                None
            } else {
                hal.running_somewhere(dev).ok()
            };
            found.push(info);
        }
        Ok(found)
    }

    fn watch(&self, sink: EventSink) -> Result<Watch, HostError> {
        let mut last = listing(&mut **lock(&self.shared.hal)).map_err(host_error)?;
        *lock(&self.shared.sink) = Some(sink.clone());
        let shared = self.shared.clone();
        let ticker = Ticker::start("aethergate-watch", WATCH_CHECK, move || {
            let Ok(now) = listing(&mut **lock(&shared.hal)) else {
                return;
            };
            for id in now.0.iter().filter(|id| !last.0.contains(id)) {
                sink.post(Event::Added(id.clone()));
            }
            for id in last.0.iter().filter(|id| !now.0.contains(id)) {
                sink.post(Event::Removed(id.clone()));
            }
            for (i, direction) in DIRECTIONS.into_iter().enumerate() {
                if now.1[i] != last.1[i] {
                    sink.post(Event::DefaultChanged { direction });
                }
            }
            last = now;
        });
        let ticker = ticker.map_err(|e| HostError::Backend {
            code: 0,
            text: e.to_string(),
        })?;
        Ok(Watch::new(move || ticker.stop()))
    }

    fn channel_names(&self, id: &DeviceId, direction: Direction) -> Result<Vec<String>, HostError> {
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        let dev = find(hal, id)
            .map_err(host_error)?
            .ok_or(HostError::NoSuchDevice)?;
        let total = channels(hal, dev, direction).map_err(host_error)?;
        hal::channel_names(hal, dev, direction, total).map_err(host_error)
    }

    fn current(
        &self,
        device: &DeviceChoice,
        direction: Direction,
    ) -> Result<DeviceSettings, HostError> {
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        let dev = choose(hal, device, direction).map_err(|e| match e {
            OpenError::Backend { code, text } => HostError::Backend { code, text },
            _ => HostError::NoSuchDevice,
        })?;
        let rate = hal.nominal_sample_rate(dev).map_err(host_error)?.round() as u32;
        let block = hal.buffer_frame_size(dev).map_err(host_error)?;
        let total = channels(hal, dev, direction).map_err(host_error)?;
        let mut settings =
            DeviceSettings::new(rate, block, u16::try_from(total).unwrap_or(u16::MAX));
        settings.latency = latency_report(
            hal.latency(dev, direction).unwrap_or_default(),
            direction,
            block,
        );
        settings.clock_domain = hal.clock_domain(dev).ok().filter(|d| *d != 0);
        // As an open would grant them: one IO cycle per device, direct access.
        settings.shared_cycle = Some(true);
        settings.server_mediated = Some(false);
        Ok(settings)
    }

    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        stream::open(&self.shared, req, process)
    }
}

/// The device a request means.
pub(crate) fn choose(
    hal: &mut dyn Hal,
    choice: &DeviceChoice,
    dir: Direction,
) -> Result<hal::DeviceId, OpenError> {
    match choice {
        DeviceChoice::Default => match hal.default_device(dir) {
            Ok(0) | Err(_) => Err(OpenError::NoDevice),
            Ok(dev) => Ok(dev),
        },
        DeviceChoice::Id(id) => find(hal, id)
            .map_err(open_error)?
            .ok_or(OpenError::NoSuchDevice),
        _ => Err(unsupported("this device choice")),
    }
}

/// What an open will use.
pub(crate) struct Plan {
    pub(crate) uid: DeviceId,
    pub(crate) direction: Direction,
    pub(crate) rate: u32,
    /// The rate to write first, when it is not the device's own.
    pub(crate) set_rate: Option<u32>,
    pub(crate) channels: u16,
    pub(crate) device_channels: u32,
    pub(crate) fallback: Option<String>,
}

impl Plan {
    /// `wrote`: the last time the stream wrote a device's rate *again*, and the device.
    pub(crate) fn read(
        hal: &mut dyn Hal,
        dev: hal::DeviceId,
        req: &OpenRequest,
        wrote: Option<(hal::DeviceId, Instant)>,
    ) -> Result<Plan, OpenError> {
        let owner = hal.hog_mode_owner(dev).unwrap_or(-1);
        if owner != -1 && u32::try_from(owner) != Ok(std::process::id()) {
            return Err(OpenError::Busy {
                pid: u32::try_from(owner).ok(),
            });
        }
        let direction = req.direction;
        let device_channels = channels(hal, dev, direction).map_err(open_error)?;
        let most = u16::try_from(device_channels).unwrap_or(u16::MAX);
        if most == 0 {
            return Err(OpenError::NoDevice);
        }
        if !hal.is_f32(dev, direction).map_err(open_error)? {
            return Err(unsupported(
                "a device that does not use 32-bit float samples",
            ));
        }
        let channels = match req.channels {
            Want::AtMost(0) => return Err(unsupported("at most 0 channels")),
            Want::AtMost(c) => c.min(most),
            Want::Prefer(c) => c.clamp(1, most),
            Want::Require(c) if c == 0 || c > most => {
                return Err(unsupported(format!("{c} channels on a device with {most}")));
            }
            Want::Require(c) => c,
            _ => most,
        };

        let own = hal.nominal_sample_rate(dev).map_err(open_error)?.round() as u32;
        if let Want::AtMost(r) = req.rate
            && own > r
        {
            return Err(unsupported(format!(
                "at most {r} Hz on a device running at {own} Hz"
            )));
        }
        let (wanted, required) = match req.rate {
            Want::Prefer(r) => (r, false),
            Want::Require(r) => (r, true),
            _ => (own, false),
        };
        // Nothing is ever written to an input device.
        let could_set = wanted != own
            && direction == Direction::Output
            && req.configure == Configure::MayConfigure
            && offers(
                &hal.available_nominal_sample_rates(dev).unwrap_or_default(),
                wanted,
            );
        // Two apps that each want their own rate would change it back and forth for ever.
        // (`--cfg mutant_coreaudio_rate_war` writes every time: the rate-war test fails.)
        let yields = could_set
            && wrote.is_some_and(|(on, at)| on == dev && at.elapsed() < WRITES_AGAIN)
            && !cfg!(mutant_coreaudio_rate_war);
        let may_set = could_set && !yields;
        if wanted != own && required && !may_set {
            return Err(unsupported(format!(
                "{wanted} Hz on a device running at {own} Hz"
            )));
        }
        let rate = if may_set { wanted } else { own };

        if let Want::AtMost(p) = req.period_frames {
            if below_floor(p, rate) {
                let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
                return Err(OpenError::BelowFloor { period_ns });
            }
            let block = hal.buffer_frame_size(dev).map_err(open_error)?;
            if block > p {
                return Err(unsupported(format!(
                    "a period of at most {p} frames on a device using {block}"
                )));
            }
        }
        if let Want::Require(p) = req.period_frames {
            if below_floor(p, rate) {
                let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
                return Err(OpenError::BelowFloor { period_ns });
            }
            let block = hal.buffer_frame_size(dev).map_err(open_error)?;
            if p != block {
                return Err(unsupported(format!(
                    "a period of {p} frames on a device using {block}"
                )));
            }
        }
        Ok(Plan {
            uid: DeviceId(hal.uid(dev).map_err(open_error)?),
            direction,
            rate,
            set_rate: may_set.then_some(wanted),
            channels,
            device_channels,
            fallback: joined([
                (req.mode == Mode::Auto).then(|| "exclusive access is not supported".into()),
                yields.then(|| {
                    format!("another app changed the device's rate again, so {own} Hz is taken and not {wanted} Hz")
                }),
            ]),
        })
    }
}

/// The reasons there are, as one text.
pub(crate) fn joined<const N: usize>(why: [Option<String>; N]) -> Option<String> {
    let why: Vec<String> = why.into_iter().flatten().collect();
    (!why.is_empty()).then(|| why.join("; "))
}
