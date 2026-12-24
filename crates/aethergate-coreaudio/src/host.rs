//! The [`Host`]: what a device offers, opening a stream, and watching for changes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aethergate::runner::{Runner, RunnerControl};
use aethergate::{
    Change, Configure, Counters, DeviceChoice, DeviceId, DeviceInfo, DeviceSettings, Direction,
    Event, EventSink, Granted, Host, HostError, LatencyReport, Mode, OpenError, OpenRequest,
    Process, RoleReport, SampleFormat, Stream, Terminal, Transport, Want, Watch, below_floor,
};

use crate::callback::Callback;
use crate::hal::{self, Hal, HalError, IoProcId, ListenerId, MicrophoneAccess, fourcc};

/// How often an open stream's device is checked.
const STREAM_CHECK: Duration = Duration::from_millis(100);
/// How often a watch compares the device list.
const WATCH_CHECK: Duration = Duration::from_millis(500);
/// How long a device may take to report a newly written rate.
const RATE_WAIT: Duration = Duration::from_millis(500);
/// The rates a device listing is checked for.
const COMMON_RATES: [u32; 8] = [
    22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 176_400, 192_000,
];
/// An input that has been called is lost after this long without a call.
const INPUT_STALL: Duration = Duration::from_secs(1);
/// An input that was never called is lost after this long: some wireless devices need many seconds to start.
const INPUT_START: Duration = Duration::from_secs(30);
/// The most frames passed to the app's buffer at once, when the device's own buffer is smaller.
const MIN_SCRATCH: u32 = 4096;

struct Shared {
    hal: Mutex<Box<dyn Hal>>,
    /// The newest watch's sink: an open stream's events go there.
    sink: Mutex<Option<EventSink>>,
    /// The devices this host has a stream open on, once for each stream.
    mine: Mutex<Vec<hal::DeviceId>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn host_error(e: HalError) -> HostError {
    HostError::Backend {
        code: e.code(),
        text: e.to_string(),
    }
}

fn open_error(e: HalError) -> OpenError {
    OpenError::Backend {
        code: e.code(),
        text: e.to_string(),
    }
}

/// Told once for an output: in [`Granted::fallback`], or later as a [`Change::Other`].
const INPUTS_ON: &str =
    "the device's inputs could not be switched off, so macOS may ask for the microphone";

/// A direction's latency report from the device's terms: device and stream latency, the safety offset apart, and the
/// period as the buffer.
fn latency_report(l: hal::Latency, direction: Direction, block: u32) -> LatencyReport {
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

fn unsupported(what: impl Into<String>) -> OpenError {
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

fn channels(hal: &mut dyn Hal, dev: hal::DeviceId, dir: Direction) -> Result<u32, HalError> {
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
    const BY_SOURCE: [(&[u8; 4], Terminal); 4] = [
        (b"ispk", Terminal::Speaker),
        (b"espk", Terminal::Speaker),
        (b"hdpn", Terminal::Headphones),
        (b"imic", Terminal::Microphone),
    ];
    let code = hal.terminal_type(dev, dir).unwrap_or(0);
    if let Some((_, t)) = BY_TYPE.iter().find(|(c, _)| fourcc(c) == code) {
        return *t;
    }
    let source = hal.data_source(dev, dir).ok().flatten();
    BY_SOURCE
        .iter()
        .find(|(c, _)| Some(fourcc(c)) == source)
        .map_or(Terminal::Unknown, |(_, t)| *t)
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
struct Ticker {
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Ticker {
    fn start(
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

    fn stop(self) {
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
        if req.mode == Mode::Exclusive {
            return Err(unsupported("exclusive access"));
        }
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        // Before anything else: opening an input without the user's answer would make the system ask.
        if req.direction == Direction::Input {
            match hal.microphone_access().map_err(open_error)? {
                MicrophoneAccess::Allowed => {}
                MicrophoneAccess::NotAsked => return Err(OpenError::PermissionNeeded),
                _ => return Err(OpenError::Denied),
            }
        }
        let dev = choose(hal, &req.device, req.direction)?;
        let plan = Plan::read(hal, dev, req)?;
        let before = hal.nominal_sample_rate(dev).map_err(open_error)?;
        if let Some(rate) = plan.set_rate {
            hal.set_nominal_sample_rate(dev, rate.into())
                .map_err(|e| OpenError::RateNotSet {
                    rate,
                    code: e.code(),
                    text: e.to_string(),
                })?;
        }
        let opened = self.start(hal, dev, &plan, process);
        if opened.is_err() && plan.set_rate.is_some() {
            let _ = hal.set_nominal_sample_rate(dev, before);
        }
        opened
    }
}

/// The device a request means.
fn choose(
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
struct Plan {
    uid: DeviceId,
    direction: Direction,
    rate: u32,
    /// The rate to write first, when it is not the device's own.
    set_rate: Option<u32>,
    channels: u16,
    device_channels: u32,
    fallback: Option<String>,
}

impl Plan {
    fn read(hal: &mut dyn Hal, dev: hal::DeviceId, req: &OpenRequest) -> Result<Plan, OpenError> {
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
        let may_set = wanted != own
            && direction == Direction::Output
            && req.configure == Configure::MayConfigure
            && offers(
                &hal.available_nominal_sample_rates(dev).unwrap_or_default(),
                wanted,
            );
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
            fallback: (req.mode == Mode::Auto).then(|| "exclusive access is not supported".into()),
        })
    }
}

/// Waits until `dev` runs at `rate`.
fn runs_at(hal: &mut dyn Hal, dev: hal::DeviceId, rate: u32) -> bool {
    let began = Instant::now();
    while let Ok(now) = hal.nominal_sample_rate(dev) {
        if now.round() == f64::from(rate) {
            return true;
        }
        if began.elapsed() >= RATE_WAIT {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

impl CoreAudioHost {
    fn start(
        &self,
        hal: &mut dyn Hal,
        dev: hal::DeviceId,
        plan: &Plan,
        process: Box<dyn Process>,
    ) -> Result<Stream, OpenError> {
        if !runs_at(hal, dev, plan.rate) {
            return Err(unsupported(format!(
                "the device did not change to {} Hz",
                plan.rate
            )));
        }
        let block = hal.buffer_frame_size(dev).map_err(open_error)?;
        if below_floor(block, plan.rate) {
            let period_ns = u64::from(block) * 1_000_000_000 / u64::from(plan.rate.max(1));
            return Err(OpenError::BelowFloor { period_ns });
        }
        let latency = hal.latency(dev, plan.direction).unwrap_or_default();
        let mut granted = Granted::new(
            plan.uid.clone(),
            plan.direction,
            plan.rate,
            block,
            plan.channels,
            SampleFormat::F32,
        );
        granted.fallback = plan.fallback.clone();
        granted.role = RoleReport::Realtime {
            by: "CoreAudio's own IO thread".into(),
        };
        granted.latency.buffer_frames = Some(block);
        granted.latency = latency_report(latency, plan.direction, block);
        granted.clock_domain = hal.clock_domain(dev).ok().filter(|d| *d != 0);
        granted.server_mediated = Some(false);
        // The callback stamps an input call with the device's own capture time (`callback.rs`).
        granted.capture_time = plan.direction == Direction::Input;
        granted.device_time = true;
        // A device's IOProcs, input and output, run in its one IO cycle on its one IO thread.
        granted.shared_cycle = Some(true);

        let runner = Runner::new(process, &granted, lock(&self.shared.sink).clone());
        let (counters, stopped, poisoned) =
            (runner.counters(), runner.stopped(), runner.poisoned());
        let ended = runner.ended();
        let control = runner.control();
        let callback = Arc::new(Callback::new(
            runner,
            plan.direction,
            plan.channels.into(),
            block.max(MIN_SCRATCH) as usize,
        ));

        // Each failure below undoes the steps before it.
        let overloads = Arc::new(AtomicU64::new(0));
        let listener = hal
            .add_overload_listener(dev, overloads.clone())
            .map_err(open_error)?;
        let id = match hal.create_io_proc(dev, callback.clone()) {
            Ok(id) => id,
            Err(e) => {
                let _ = hal.remove_overload_listener(dev, listener);
                return Err(open_error(e));
            }
        };
        let open = Open { dev, id, listener };
        let (unused, off) = hal::use_only(hal, dev, id, plan.direction);
        if let Err(e) = hal.start(dev, id) {
            open.close(hal);
            return Err(open_error(e));
        }
        let inputs_on = !off && plan.direction == Direction::Output;
        if inputs_on {
            let before = granted.fallback.take().map(|f| f + "; ");
            granted.fallback = Some(before.unwrap_or_default() + INPUTS_ON);
        }
        let direction = plan.direction;
        let pausing = (
            self.shared.clone(),
            control.clone(),
            Arc::downgrade(&callback),
            Arc::new(Mutex::new(false)),
        );
        let is_paused = pausing.3.clone();
        drop(callback);
        let check = Check {
            dev,
            id,
            unused,
            inputs_told: inputs_on || plan.direction != Direction::Output,
            uid: plan.uid.clone(),
            rate: plan.rate,
            block,
            direction: plan.direction,
            channels: plan.device_channels,
            is_paused,
            calls: 0,
            quiet: Duration::ZERO,
            checked: Instant::now(),
            control,
            overloads,
            counters: counters.clone(),
            broken: false,
        };
        let (shared, check) = (self.shared.clone(), Arc::new(Mutex::new(check)));
        let ticking = (shared.clone(), check.clone());
        let ticker = Ticker::start("aethergate-stream", STREAM_CHECK, move || {
            lock(&ticking.1).tick(&mut **lock(&ticking.0.hal));
        });
        let ticker = match ticker {
            Ok(t) => t,
            Err(e) => {
                open.close(hal);
                return Err(OpenError::Backend {
                    code: 0,
                    text: e.to_string(),
                });
            }
        };
        lock(&self.shared.mine).push(dev);
        Ok(Stream::new(granted, counters, stopped, poisoned, move || {
            ticker.stop();
            open.close(&mut **lock(&shared.hal));
            lock(&check).count();
            let mut mine = lock(&shared.mine);
            if let Some(at) = mine.iter().position(|d| *d == dev) {
                mine.swap_remove(at);
            }
        })
        .reporting_end(ended)
        .pausing(move |paused| {
            let (shared, control, callback, is_paused) = &pausing;
            // Held to the end, so that the device is started or stopped once for each change.
            let mut is_paused = lock(is_paused);
            if *is_paused == paused {
                return Ok(());
            }
            let mut hal = lock(&shared.hal);
            let done = if paused {
                control.set_paused(true);
                hal.stop(dev, id)
            } else {
                if let Some(callback) = callback.upgrade() {
                    callback.restart();
                }
                // Open the gate first, so that the device's first call already plays.
                control.set_paused(false);
                hal::use_only(&mut **hal, dev, id, direction);
                hal.start(dev, id)
            };
            match done {
                Ok(()) => *is_paused = paused,
                // The device goes on as it was, and so does the gate.
                Err(_) => control.set_paused(!paused),
            }
            done.map_err(host_error)
        }))
    }
}

/// An open stream's registrations.
struct Open {
    dev: hal::DeviceId,
    id: IoProcId,
    listener: ListenerId,
}

impl Open {
    /// Stops the device's calls, then removes the callback and the listener. When this returns, no call is running.
    fn close(self, hal: &mut dyn Hal) {
        let _ = hal.stop(self.dev, self.id);
        let _ = hal.destroy_io_proc(self.dev, self.id);
        let _ = hal.remove_overload_listener(self.dev, self.listener);
    }
}

/// The regular check of an open stream's device.
struct Check {
    dev: hal::DeviceId,
    id: IoProcId,
    /// The streams that were switched off, in the direction this stream does not use.
    unused: Vec<u32>,
    /// The app knows that this output's inputs are on. Nothing needs telling for an input.
    inputs_told: bool,
    uid: DeviceId,
    rate: u32,
    block: u32,
    direction: Direction,
    channels: u32,
    is_paused: Arc<Mutex<bool>>,
    /// The calls seen at the last check, and how long there has been no new one.
    calls: u64,
    quiet: Duration,
    checked: Instant,
    control: RunnerControl,
    overloads: Arc<AtomicU64>,
    counters: Arc<Counters>,
    broken: bool,
}

impl Check {
    fn count(&self) {
        let n = self.overloads.swap(0, Ordering::Relaxed);
        self.counters.starved.fetch_add(n, Ordering::Relaxed);
    }

    fn tick(&mut self, hal: &mut dyn Hal) {
        self.count();
        if self.broken {
            return;
        }
        let stalled = self.stalled();
        self.switch_off_new(hal);
        let event = match self.change(hal) {
            Ok(_) if stalled => Event::Lost(self.uid.clone()),
            Ok(None) => return,
            Ok(Some(what)) => Event::Changed {
                id: self.uid.clone(),
                what,
            },
            Err(Gone) => Event::Lost(self.uid.clone()),
        };
        self.broken = true;
        self.control.break_grant(event);
    }

    /// Whether an input has stopped being called. A check counts for at most twice its interval, so a Mac that slept or was
    /// very busy is not taken for a lost device.
    fn stalled(&mut self) -> bool {
        let passed = self.checked.elapsed().min(STREAM_CHECK * 2);
        self.checked = Instant::now();
        let calls = self.counters.callbacks.load(Ordering::Relaxed);
        if self.direction != Direction::Input
            || calls != self.calls
            || self.is_paused.try_lock().map_or(true, |p| *p)
        {
            self.calls = calls;
            self.quiet = Duration::ZERO;
            return false;
        }
        self.quiet += passed;
        self.quiet >= if calls == 0 { INPUT_START } else { INPUT_STALL }
    }

    /// Switches the unused direction off again if its streams have changed. The stream plays on either way.
    fn switch_off_new(&mut self, hal: &mut dyn Hal) {
        if hal.streams(self.dev, hal::other(self.direction)).as_ref() == Ok(&self.unused) {
            return;
        }
        let (unused, off) = hal::use_only(hal, self.dev, self.id, self.direction);
        self.unused = unused;
        if !off && !self.inputs_told {
            self.inputs_told = true;
            self.control.notify(Event::Changed {
                id: self.uid.clone(),
                what: Change::Other(INPUTS_ON.into()),
            });
        }
    }

    /// What no longer matches the grant.
    fn change(&self, hal: &mut dyn Hal) -> Result<Option<Change>, Gone> {
        if !hal.is_alive(self.dev)? {
            return Err(Gone);
        }
        let rate = hal.nominal_sample_rate(self.dev)?.round() as u32;
        let block = hal.buffer_frame_size(self.dev)?;
        let channels = channels(hal, self.dev, self.direction)?;
        Ok(if rate != self.rate {
            Some(Change::Rate(rate))
        } else if block != self.block {
            Some(Change::Period(block))
        } else if channels != self.channels {
            Some(Change::Channels(
                u16::try_from(channels).unwrap_or(u16::MAX),
            ))
        } else {
            None
        })
    }
}

/// The device is gone, or no longer answers.
struct Gone;

impl From<HalError> for Gone {
    fn from(_: HalError) -> Gone {
        Gone
    }
}
