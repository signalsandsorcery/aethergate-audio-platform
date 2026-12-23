//! `aethergate-cpal`: the default audio device backend, an [`aethergate::Host`] over cpal (ALSA on Linux, through a
//! sound server's ALSA plugin where one runs; WASAPI shared mode on Windows; CoreAudio where chosen).
//!
//! - **Negotiation** keeps aethergate's rules ([`aethergate::Want`], [`aethergate::Configure`]): the device's current
//!   rate unless `MayConfigure`; a `Prefer` below the floor or outside the device's buffer range lands on the nearest
//!   period it takes; a `Require` it cannot meet is refused and nothing stays open. The callback is always `f32`: a
//!   device without `f32` is driven in 32- or 16-bit integers, converted inside the call's realtime scope.
//! - **The thread** is cpal's. Its first call is the *priming call*: it touches the thread-locals the callback reads
//!   (`runecraft_rt::alloc_guard::prime_thread`), asks runecraft-rt for the realtime class the open asked for, writes
//!   silence and returns; the outcome is the grant's [`aethergate::RoleReport`]. cpal's own `realtime` feature is not
//!   used, so every backend has one grant policy.
//! - **Every later call** goes through [`aethergate::runner::Runner`] (calls split to the grant, the realtime scopes,
//!   panic poisoning), into a scratch buffer allocated at open.
//! - **Errors** arrive on cpal's error callback, never the realtime one: an xrun is counted in `starved` and marks the
//!   next call's [`aethergate::DISCONTINUITY`]. On an input stream it also counts in `input_discontinuities`, and the
//!   call says how many frames are missing ([`aethergate::IoTime::lost_frames`]), worked out from the capture times on
//!   both sides of the gap and marked [`aethergate::LOST_ESTIMATED`]. A lost or invalidated device stops the stream and posts
//!   [`aethergate::Event::Lost`], as any other error does on WASAPI (it ended the stream there); a refused promotion
//!   counts in `role_lost`.
//! - **A stream** lives on its own owner thread (a cpal stream is not `Send` everywhere); closing it drops the cpal
//!   stream there, which returns only after the callback in flight, so nothing is called after `close`.
//! - **A device that dies without a word** (a sound server that was killed) stops calling. The owner thread notices
//!   after [`STALLED_MS`] without a call, stops the stream and posts [`aethergate::Event::Lost`]. Dropping such a stream can
//!   block for ever inside the system's audio library, so a close waits at most [`CLOSE_WAIT`]; after that the owner
//!   thread is left behind, and [`aethergate::Process::process`] is never entered again.
//! - **Pausing** asks cpal to pause the device. Where the device cannot (many ALSA plugins), the pause is refused as
//!   [`aethergate::HostError::Unsupported`] and the stream plays on.
//! - **Devices** are watched by re-enumerating every 500 ms (cpal has no device notification on every system).
//! - **JACK (Linux, with the `jack` feature)**: the JACK server's endpoints are listed beside the default host's (`jack:output`, `jack:input`;
//!   [`aethergate::Transport::Virtual`]) when a server answers, probed each time the list is read or a `jack:` id is
//!   opened, never started (cpal's JACK host does not start a server). The server fixes the rate and period: a
//!   `Require` of anything else is refused. Its process thread is the server's: it is never promoted or demoted, and
//!   the grant reports [`aethergate::RoleReport::Host`]. The default device stays the default host's. The device watch
//!   covers the default host only (re-probing JACK would add a client to the server's graph every half second).
//! - **A device that keeps no clock** (an ALSA file or null sink takes every period at once) is found by the wall
//!   clock: a rate, not an offset. A stream whose lead over real time grows by more than the larger of
//!   [`CLOCKLESS_GROWTH_SECONDS`] of frames and [`CLOCKLESS_GROWTH_CALLS`] of its largest calls within one
//!   [`CLOCKLESS_WINDOW_MS`] wall window is clockless: a clocked device's lead is bounded by its buffer (however large
//!   a sound server makes it) and drifts by parts per million. Its thread is then demoted once, from the thread itself
//!   (`runecraft_rt::os::demote_current`, one system call), before the OS's realtime CPU limit could end the process;
//!   `role_lost` counts a demotion that took, an [`aethergate::Event::Changed`] reports it from the stream's owner
//!   thread, and from then on the callback paces itself by the wall clock. It never sleeps while promoted, except on
//!   Linux when the demotion failed: a blocking sleep is what keeps a realtime thread under that CPU limit.
#![deny(missing_docs)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use aethergate::runner::{Runner, RunnerControl};
use aethergate::{
    Change, Configure, Counters, DISCONTINUITY, DeviceChoice, DeviceId, DeviceInfo, DeviceSettings,
    Direction, Event, EventSink, Granted, Host, HostError, IoTime, LOST_ESTIMATED, Mode, OpenError,
    OpenRequest, Process, RoleReport, SampleFormat, Stream, ThreadClass, Transport, Want, Watch,
};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, Sample, SizedSample};
use runecraft_rt::clock;

/// The period asked for when the open leaves it to the device (`Want::Any`): long enough to run without a realtime
/// grant on a loaded machine.
pub const DEFAULT_PERIOD_FRAMES: u32 = 1024;
/// The rates a device's listing reports (cpal gives ranges).
const LISTED_RATES: [u32; 7] = [22_050, 32_000, 44_100, 48_000, 88_200, 96_000, 192_000];
/// How long an open waits for the stream's first call (its priming, which decides the role).
const FIRST_CALL_WAIT: Duration = Duration::from_secs(2);
/// How often a watch re-enumerates the devices.
const WATCH_INTERVAL: Duration = Duration::from_millis(500);
/// A playing stream whose device has not called for this long is lost. Counted in the owner thread's own steps, so a
/// computer that slept does not lose its streams on waking.
pub const STALLED_MS: u64 = 2_000;
/// The same, for a stream that has only just started or resumed.
pub const START_MS: u64 = 10_000;
/// The calls after which a stream counts as under way.
const WARM_CALLS: u64 = 16;
/// The longest a close, a pause or a resume waits for the device.
pub const CLOSE_WAIT: Duration = Duration::from_secs(2);
/// How often the owner thread looks after its stream.
const OWNER_STEP: Duration = Duration::from_millis(50);

/// The scratch holds this many periods, so a backend that delivers more than one period per call needs no split
/// beyond the runner's.
const SCRATCH_PERIODS: usize = 8;

/// The wall window over which a stream's lead over real time may grow: its start moves up every window.
pub const CLOCKLESS_WINDOW_MS: u64 = 1_000;
/// The lead growth within one window, in seconds of frames, past which a stream is clockless (unless its calls are so
/// large that [`CLOCKLESS_GROWTH_CALLS`] of them is more): above any buffer a sound server negotiates (PulseAudio's
/// is about 2 s), so a clocked device's prefill or refill never reaches it.
pub const CLOCKLESS_GROWTH_SECONDS: u64 = 3;
/// The lead growth within one window, in the stream's largest calls so far, past which a stream is clockless.
pub const CLOCKLESS_GROWTH_CALLS: u64 = 4;
/// The notice an open stream's owner thread posts when its device was found to keep no clock.
pub const CLOCKLESS_NOTICE: &str = "the device keeps no clock (it took frames faster than real time): the stream's thread was demoted to normal \
     priority and is paced by the wall clock";

/// The cpal host of this system, as an [`aethergate::Host`].
pub struct CpalHost {
    host: cpal::Host,
    name: String,
    events: Arc<Mutex<Option<EventSink>>>,
}

impl std::fmt::Debug for CpalHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CpalHost")
            .field("name", &self.name)
            .finish()
    }
}

impl Default for CpalHost {
    fn default() -> CpalHost {
        CpalHost::new()
    }
}

impl CpalHost {
    /// The system's default cpal host (ALSA on Linux, WASAPI on Windows, CoreAudio on macOS).
    pub fn new() -> CpalHost {
        CpalHost::from_cpal(cpal::default_host())
    }

    /// Another cpal host: one the application chose, or a custom one.
    pub fn from_cpal(host: cpal::Host) -> CpalHost {
        let name = format!("cpal-{:?}", host.id()).to_lowercase();
        CpalHost {
            host,
            name,
            events: Arc::new(Mutex::new(None)),
        }
    }

    fn find(&self, choice: &DeviceChoice, direction: Direction) -> Result<cpal::Device, OpenError> {
        #[cfg(all(target_os = "linux", feature = "jack"))]
        if let DeviceChoice::Id(id) = choice
            && is_jack(id)
        {
            return jack_host()
                .ok_or(OpenError::NoSuchDevice)?
                .devices()
                .map_err(|e| backend(e.to_string()))?
                .find(|d| id_of(d).as_ref() == Some(id))
                .ok_or(OpenError::NoSuchDevice);
        }
        match choice {
            DeviceChoice::Default => match direction {
                Direction::Output => self.host.default_output_device(),
                _ => self.host.default_input_device(),
            }
            .ok_or(OpenError::NoDevice),
            DeviceChoice::Id(id) => self
                .host
                .devices()
                .map_err(|e| backend(e.to_string()))?
                .find(|d| id_of(d).as_ref() == Some(id))
                .ok_or(OpenError::NoSuchDevice),
            _ => Err(OpenError::NoSuchDevice),
        }
    }
}

fn backend(text: impl Into<String>) -> OpenError {
    OpenError::Backend {
        code: 0,
        text: text.into(),
    }
}

fn host_backend(text: impl Into<String>) -> HostError {
    HostError::Backend {
        code: 0,
        text: text.into(),
    }
}

fn unsupported(what: impl Into<String>) -> OpenError {
    OpenError::Unsupported { what: what.into() }
}

fn id_of(d: &cpal::Device) -> Option<DeviceId> {
    d.id().ok().map(|i| DeviceId(i.to_string()))
}

/// A JACK endpoint's id (cpal's host prefix).
fn is_jack(id: &DeviceId) -> bool {
    id.0.starts_with("jack:")
}

/// cpal's JACK host, when libjack loads and a server answers (its endpoints are probed as it is made; none otherwise).
#[cfg(all(target_os = "linux", feature = "jack"))]
fn jack_host() -> Option<cpal::Host> {
    let host = cpal::host_from_id(cpal::HostId::Jack).ok()?;
    let any = host
        .devices()
        .map(|mut d| d.next().is_some())
        .unwrap_or(false);
    any.then_some(host)
}

/// What an open settled on, before the stream is built.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    rate: u32,
    channels: u16,
    period: u32,
    format: cpal::SampleFormat,
    fallback: Option<String>,
}

/// The device's facts an open is negotiated against (cpal's, reduced to what the rules read).
#[derive(Clone, Debug)]
struct Offer {
    /// (format, channels, min rate, max rate, min period, max period) per supported range.
    ranges: Vec<(cpal::SampleFormat, u16, u32, u32, u32, u32)>,
    /// The rate and channel count the device runs at now.
    current_rate: u32,
    current_channels: u16,
}

impl Offer {
    fn of(d: &cpal::Device, direction: Direction) -> Result<Offer, OpenError> {
        let (ranges, current): (Vec<cpal::SupportedStreamConfigRange>, _) = match direction {
            Direction::Output => (
                d.supported_output_configs()
                    .map_err(|e| backend(e.to_string()))?
                    .collect(),
                d.default_output_config()
                    .map_err(|e| backend(e.to_string()))?,
            ),
            Direction::Input => (
                d.supported_input_configs()
                    .map_err(|e| backend(e.to_string()))?
                    .collect(),
                d.default_input_config()
                    .map_err(|e| backend(e.to_string()))?,
            ),
            _ => return Err(unsupported("a duplex stream")),
        };
        let ranges = ranges
            .iter()
            .map(|r| {
                let (lo, hi) = match r.buffer_size() {
                    cpal::SupportedBufferSize::Range { min, max } => (*min, *max),
                    cpal::SupportedBufferSize::Unknown => (1, u32::MAX),
                };
                (
                    r.sample_format(),
                    r.channels(),
                    r.min_sample_rate(),
                    r.max_sample_rate(),
                    lo,
                    hi,
                )
            })
            .collect();
        Ok(Offer {
            ranges,
            current_rate: current.sample_rate(),
            current_channels: current.channels(),
        })
    }
}

/// Finds a playing stream whose device stopped calling. The silence is measured in elapsed time, so a busy owner thread
/// that wakes late, or early for a request, does not change when a stream is lost.
#[derive(Debug)]
struct Stall {
    limit: Duration,
    seen: u64,
    idle: Duration,
    /// When the last step ran.
    last: Option<Instant>,
    /// Calls since the stream started or resumed.
    warm: u64,
    told: bool,
}

/// A longer gap between two steps counts as at most this much silence: a computer that slept, or a thread that was
/// not scheduled, has not watched the device for that time.
const STEP_AT_MOST: Duration = Duration::from_millis(500);

impl Stall {
    /// For calls of `period` frames at `rate`: [`STALLED_MS`], or eight periods if that is longer.
    fn new(rate: u32, period: u32) -> Stall {
        let periods_ms = 8_000 * u64::from(period) / u64::from(rate.max(1));
        Stall {
            limit: Duration::from_millis(STALLED_MS.max(periods_ms)),
            seen: 0,
            idle: Duration::ZERO,
            last: None,
            warm: 0,
            told: false,
        }
    }

    /// One step at `now`, with the number of calls so far. True once, when the device has been silent for too long. A
    /// sound server may take two calls and then nothing for a second or two before a stream is under way, so until
    /// [`WARM_CALLS`] calls have come the wait is [`START_MS`].
    fn step(&mut self, now: Instant, calls: u64, paused: bool) -> bool {
        let gap = self
            .last
            .map_or(Duration::ZERO, |last| now.saturating_duration_since(last))
            .min(STEP_AT_MOST);
        self.last = Some(now);
        if paused {
            (self.seen, self.idle, self.warm, self.told) = (calls, Duration::ZERO, 0, false);
            return false;
        }
        if calls != self.seen {
            self.warm += calls - self.seen;
            (self.seen, self.idle, self.told) = (calls, Duration::ZERO, false);
            return false;
        }
        self.idle += gap;
        let limit = if self.warm < WARM_CALLS {
            self.limit.max(Duration::from_millis(START_MS))
        } else {
            self.limit
        };
        if self.told || self.idle < limit || cfg!(mutant_cpal_stall_unchecked) {
            return false;
        }
        self.told = true;
        true
    }
}

/// aethergate's negotiation rules over a device's [`Offer`].
fn negotiate(req: &OpenRequest, offer: &Offer) -> Result<Plan, OpenError> {
    if req.mode == Mode::Exclusive {
        return Err(unsupported("exclusive access (cpal opens devices shared)"));
    }
    let format = [
        cpal::SampleFormat::F32,
        cpal::SampleFormat::I32,
        cpal::SampleFormat::I16,
    ]
    .into_iter()
    .find(|f| offer.ranges.iter().any(|r| r.0 == *f))
    .ok_or_else(|| unsupported("a sample format the backend converts (f32, i32 or i16)"))?;
    let ranges: Vec<_> = offer.ranges.iter().filter(|r| r.0 == format).collect();
    let offered = |rate: u32| ranges.iter().any(|r| r.2 <= rate && rate <= r.3);
    let r0 = offer.current_rate;
    let may_configure = req.configure == Configure::MayConfigure;
    let rate = match req.rate {
        Want::Require(r) if !offered(r) => return Err(unsupported(format!("a rate of {r} Hz"))),
        Want::Require(r)
            if r != r0 && !may_configure && !cfg!(mutant_cpal_require_rate_ignored) =>
        {
            return Err(unsupported(format!(
                "a rate of {r} Hz under Configure::ReadOnly (the device runs at {r0} Hz)"
            )));
        }
        Want::Require(r) => r,
        Want::Prefer(r) if offered(r) && (r == r0 || may_configure) => r,
        Want::AtMost(r) if r0 > r => {
            return Err(unsupported(format!(
                "at most {r} Hz on a device running at {r0} Hz"
            )));
        }
        _ if offered(r0) => r0,
        _ => ranges
            .first()
            .map(|r| r.2)
            .ok_or_else(|| unsupported("any rate"))?,
    };
    let at_rate: Vec<_> = ranges
        .iter()
        .filter(|r| r.2 <= rate && rate <= r.3)
        .collect();
    let mut channel_set: Vec<u16> = at_rate.iter().map(|r| r.1).collect();
    channel_set.sort_unstable();
    channel_set.dedup();
    let channels = match req.channels {
        Want::Require(c) if !channel_set.contains(&c) => {
            return Err(unsupported(format!("{c} channels")));
        }
        Want::Require(c) => c,
        Want::Prefer(c) => channel_set
            .iter()
            .copied()
            .min_by_key(|x| (i32::from(*x) - i32::from(c)).abs())
            .ok_or_else(|| unsupported("any channel count"))?,
        Want::AtMost(c)
            if channel_set.contains(&offer.current_channels) && offer.current_channels <= c =>
        {
            offer.current_channels
        }
        Want::AtMost(c) => *channel_set
            .iter()
            .rev()
            .find(|x| **x <= c && **x > 0)
            .ok_or_else(|| unsupported(format!("at most {c} channels")))?,
        _ if channel_set.contains(&offer.current_channels) => offer.current_channels,
        _ => *channel_set
            .first()
            .ok_or_else(|| unsupported("any channel count"))?,
    };
    let (lo, hi) = at_rate
        .iter()
        .filter(|r| r.1 == channels)
        .map(|r| (r.4, r.5))
        .fold((u32::MAX, 0), |(a, b), (l, h)| (a.min(l), b.max(h)));
    let floor = aethergate::floor_period_frames(rate);
    let low = lo.max(floor);
    let period = match req.period_frames {
        Want::Require(p) if aethergate::below_floor(p, rate) => {
            let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
            return Err(OpenError::BelowFloor { period_ns });
        }
        Want::Require(p) if !(lo..=hi).contains(&p) => {
            return Err(unsupported(format!(
                "a period of {p} frames (the device takes {lo}..={hi})"
            )));
        }
        Want::Require(p) => p,
        Want::AtMost(p) if aethergate::below_floor(p, rate) => {
            let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
            return Err(OpenError::BelowFloor { period_ns });
        }
        _ if low > hi => return Err(unsupported("a period at or above the floor")),
        Want::AtMost(p) if low > p => {
            return Err(unsupported(format!(
                "a period of at most {p} frames (the device takes {lo}..={hi})"
            )));
        }
        Want::AtMost(p) => DEFAULT_PERIOD_FRAMES.min(p).clamp(low, hi),
        Want::Prefer(p) => p.clamp(low, hi),
        _ => DEFAULT_PERIOD_FRAMES.clamp(low, hi),
    };
    Ok(Plan {
        rate,
        channels,
        period,
        format,
        fallback: (req.mode == Mode::Auto).then(|| "cpal opens devices shared".to_string()),
    })
}

/// The priming call's grant: runecraft-rt's realtime class for a deadline of one period, or why not.
fn promote(role: ThreadClass, rate: u32, period: u32) -> RoleReport {
    match role {
        ThreadClass::Realtime => {
            let p =
                Duration::from_nanos(u64::from(period) * 1_000_000_000 / u64::from(rate.max(1)));
            match runecraft_rt::os::promote_current(runecraft_rt::os::ThreadClass::Realtime {
                period: p,
                computation: p / 2,
                constraint: p,
            }) {
                Ok(g) => {
                    g.keep_for_thread();
                    RoleReport::Realtime {
                        by: "the OS realtime class (runecraft-rt)".into(),
                    }
                }
                Err(e) => RoleReport::Degraded {
                    reason: format!("the realtime class was refused: {e}"),
                },
            }
        }
        _ => RoleReport::Degraded {
            reason: "normal priority was asked for".into(),
        },
    }
}

/// What cpal's error callback reaches (from cpal's error path, never the realtime callback).
struct ErrorPath {
    counters: Arc<Counters>,
    control: RunnerControl,
    discontinuity: Arc<AtomicBool>,
    device: DeviceId,
    direction: Direction,
}

impl ErrorPath {
    fn on(&self, kind: cpal::ErrorKind) {
        match kind {
            cpal::ErrorKind::Xrun => {
                if !cfg!(mutant_cpal_xrun_uncounted) {
                    Counters::bump(&self.counters.starved);
                }
                if self.direction == Direction::Input {
                    Counters::bump(&self.counters.input_discontinuities);
                }
                self.discontinuity.store(true, Ordering::Release);
            }
            cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated => {
                self.control.break_grant(Event::Lost(self.device.clone()));
            }
            cpal::ErrorKind::DeviceChanged => self.control.notify(Event::DefaultChanged {
                direction: self.direction,
            }),
            cpal::ErrorKind::RealtimeDenied => Counters::bump(&self.counters.role_lost),
            _ if ends_stream(cfg!(windows)) => {
                self.control.break_grant(Event::Lost(self.device.clone()));
            }
            _ => {}
        }
    }
}

/// Whether an error cpal reports under any other kind ended the stream. WASAPI: yes, cpal's stream thread returns after
/// it (the audio service stopped, access withdrawn, an unnamed failure), so a stream that is not marked lost would
/// look alive and never be called again. ALSA and JACK: no, their workers go on after it.
/// `--cfg mutant_cpal_wasapi_error_ignored`: never.
fn ends_stream(wasapi: bool) -> bool {
    wasapi && !cfg!(mutant_cpal_wasapi_error_ignored)
}

/// The wall-clock check of one stream (pure arithmetic, so it is tested with a fake clock).
#[derive(Debug)]
struct ClockWatch {
    rate: u64,
    /// The wall time and frame count the lead is measured from: the first real call; after the trip, the trip.
    base: Option<(u64, u64)>,
    frames: u64,
    largest_call: u64,
    /// The current window's start: its wall time and the lead then.
    window: (u64, i128),
    tripped: bool,
}

/// What a call's clock check asks of the callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Step {
    /// The device was just found to keep no clock (once per stream).
    trip: bool,
    /// Sleep this long before returning (only once tripped: the frames are ahead of the wall clock).
    sleep_ns: u64,
}

impl ClockWatch {
    fn new(rate: u32) -> ClockWatch {
        ClockWatch {
            rate: u64::from(rate.max(1)),
            base: None,
            frames: 0,
            largest_call: 0,
            window: (0, 0),
            tripped: false,
        }
    }

    /// Frames played since the base minus the frames real time allows since it (positive: ahead).
    fn lead(&self, now_ns: u64) -> i128 {
        let (t0, f0) = self.base.unwrap_or((now_ns, self.frames));
        let real = i128::from(now_ns.saturating_sub(t0)) * i128::from(self.rate) / 1_000_000_000;
        i128::from(self.frames - f0) - real
    }

    /// After a call that moved `n` frames, at wall time `now_ns`.
    fn step(&mut self, n: u64, now_ns: u64) -> Step {
        if self.base.is_none() {
            self.base = Some((now_ns, self.frames));
            self.window = (now_ns, 0);
        }
        self.frames += n;
        self.largest_call = self.largest_call.max(n);
        let lead = self.lead(now_ns);
        let mut trip = false;
        if !self.tripped {
            let limit = (CLOCKLESS_GROWTH_SECONDS * self.rate)
                .max(CLOCKLESS_GROWTH_CALLS * self.largest_call);
            if lead - self.window.1 > i128::from(limit) && !cfg!(mutant_cpal_clockless_unchecked) {
                self.tripped = true;
                trip = true;
                // Paced from here: the lead gathered so far is not paid back.
                self.base = Some((now_ns, self.frames));
            } else if now_ns.saturating_sub(self.window.0) >= CLOCKLESS_WINDOW_MS * 1_000_000 {
                self.window = (now_ns, lead);
            }
        }
        let lead = self.lead(now_ns);
        let sleep_ns = if self.tripped && lead > 0 {
            (lead as u128 * 1_000_000_000 / u128::from(self.rate)) as u64
        } else {
            0
        };
        Step { trip, sleep_ns }
    }
}

/// The callback's clock, demotion and sleep (the real ones, or a test's).
trait Pace: Send {
    /// Monotonic nanoseconds.
    fn now_ns(&mut self) -> u64;
    /// Demote the calling thread from the realtime class.
    fn demote(&mut self) -> bool;
    /// Sleep the calling thread.
    fn sleep_ns(&mut self, ns: u64);
}

struct RealPace {
    t0: Instant,
}

impl Pace for RealPace {
    fn now_ns(&mut self) -> u64 {
        self.t0.elapsed().as_nanos() as u64
    }
    fn demote(&mut self) -> bool {
        runecraft_rt::os::demote_current()
    }
    fn sleep_ns(&mut self, ns: u64) {
        std::thread::sleep(Duration::from_nanos(ns));
    }
}

/// One stream's callback state, shared by the output and input closures.
struct Callback {
    runner: Runner,
    channels: usize,
    rate: u32,
    period: u32,
    role: ThreadClass,
    role_tx: mpsc::SyncSender<RoleReport>,
    primed: bool,
    scratch: Vec<f32>,
    device_frame: u64,
    /// When the current call's first frame is at the device ([`IoTime::device_ns`]).
    device_ns: Option<u64>,
    /// When the last recorded frame ended ([`IoTime::device_ns`]'s clock); none before the first call and after a pause.
    recorded_until: Option<u64>,
    /// Set by a pause: the time until the next call is not a loss.
    was_paused: Arc<AtomicBool>,
    discontinuity: Arc<AtomicBool>,
    t0: Instant,
    counters: Arc<Counters>,
    /// The priming call's promotion was granted.
    promoted: bool,
    /// The thread is an audio server's (JACK): never promoted or demoted; the grant reports `RoleReport::Host`.
    server_thread: bool,
    clock: ClockWatch,
    pace: Box<dyn Pace>,
    /// Set when the device was found to keep no clock; the owner thread reports it.
    clockless: Arc<AtomicBool>,
}

impl Callback {
    /// The priming call (the first on cpal's thread): prime, promote, report, silence. True when this was it.
    fn prime(&mut self) -> bool {
        if self.primed {
            return false;
        }
        self.primed = true;
        runecraft_rt::alloc_guard::prime_thread();
        // Mutation `mutant_cpal_jack_promoted`: the server thread is promoted like any other (tests/linux_jack.rs).
        let report = if self.server_thread && !cfg!(mutant_cpal_jack_promoted) {
            RoleReport::Host {
                by: "the JACK server".into(),
            }
        } else {
            promote(self.role, self.rate, self.period)
        };
        self.promoted = matches!(report, RoleReport::Realtime { .. });
        let _ = self.role_tx.try_send(report);
        self.runner.prime(&mut self.scratch);
        true
    }

    /// After a real call of `frames` frames, inside the realtime scope: the wall-clock check. On the trip (once) a
    /// promoted thread is demoted first; `role_lost` counts the demotion only when it took. The sleeps follow: on a
    /// thread no longer promoted, or on Linux after a failed demotion (still realtime, a blocking sleep is what keeps
    /// it under the realtime CPU limit). Elsewhere a promoted thread is never paced.
    fn paced(&mut self, frames: usize) {
        let now = self.pace.now_ns();
        let step = self.clock.step(frames as u64, now);
        if step.trip {
            if self.promoted && !cfg!(mutant_cpal_clockless_not_demoted) && self.pace.demote() {
                self.promoted = false;
                Counters::bump(&self.counters.role_lost);
            }
            self.clockless.store(true, Ordering::Release);
        }
        let may_sleep = !self.promoted || (self.clock.tripped && cfg!(target_os = "linux"));
        if step.sleep_ns > 0 && may_sleep && !cfg!(mutant_cpal_clockless_not_demoted) {
            self.pace.sleep_ns(step.sleep_ns);
        }
    }

    /// Notes when the next call's first frame is at the device, from cpal's two times of the call. Their clocks differ by
    /// system (some start with the stream), so only the distance between them is used, on the host's clock.
    ///
    /// Mutation `mutant_cpal_device_time_ignored`: the call's own time is taken for the device's.
    fn at_device(&mut self, direction: Direction, away: Duration) {
        let now = clock::ticks_to_ns(clock::host_ticks());
        let away = if cfg!(mutant_cpal_device_time_ignored) {
            0
        } else {
            u64::try_from(away.as_nanos()).unwrap_or(u64::MAX)
        };
        self.device_ns = Some(match direction {
            Direction::Input => now.saturating_sub(away),
            _ => now.saturating_add(away),
        });
    }

    fn time(&mut self, at: usize) -> IoTime {
        let flags = if self.discontinuity.swap(false, Ordering::AcqRel) {
            DISCONTINUITY
        } else {
            0
        };
        IoTime::new(
            self.device_frame + at as u64,
            self.t0.elapsed().as_nanos() as u64,
            flags,
        )
        .at_device(
            self.device_ns
                .map(|ns| ns + at as u64 * 1_000_000_000 / u64::from(self.rate.max(1))),
        )
    }

    /// The frames lost before this input call of `frames` frames: none, unless an overrun came between. cpal says that
    /// one happened, not how long it was, so the length is what lies between the two calls' capture times.
    ///
    /// Mutation `mutant_cpal_pause_is_loss`: the time of a pause counts.
    fn lost(&mut self, frames: usize) -> u64 {
        let rate = u128::from(self.rate.max(1));
        let paused = self.was_paused.swap(false, Ordering::AcqRel);
        let before = self
            .recorded_until
            .filter(|_| !paused || cfg!(mutant_cpal_pause_is_loss));
        self.recorded_until = self
            .device_ns
            .map(|ns| ns + (frames as u128 * 1_000_000_000 / rate) as u64);
        match (before, self.device_ns) {
            (Some(end), Some(start)) if self.discontinuity.load(Ordering::Acquire) => {
                let gap = u128::from(start.saturating_sub(end));
                ((gap * rate + 500_000_000) / 1_000_000_000) as u64
            }
            _ => 0,
        }
    }

    fn output<T: SizedSample + FromSample<f32>>(&mut self, data: &mut [T]) {
        let ch = self.channels;
        let frames = data.len() / ch;
        if self.prime() {
            data.fill(T::EQUILIBRIUM);
            self.device_frame += frames as u64;
            return;
        }
        // The whole call, the chunking and the conversion included, is realtime code (the runner's scope nests).
        let _rt = runecraft_rt::alloc_guard::RealtimeScope::enter();
        let cap = self.scratch.len() / ch;
        let mut done = 0;
        while done < frames && cap > 0 {
            let n = (frames - done).min(cap);
            let time = self.time(done);
            let scratch = &mut self.scratch[..n * ch];
            self.runner.run(n, scratch, &[], time);
            // `--cfg mutant_cpal_chunk_offset_lost` writes every chunk at the call's start: the chunking test fails.
            let at = if cfg!(mutant_cpal_chunk_offset_lost) {
                0
            } else {
                done
            };
            for (d, s) in data[at * ch..(at + n) * ch].iter_mut().zip(scratch.iter()) {
                *d = T::from_sample(*s);
            }
            done += n;
        }
        self.device_frame += frames as u64;
        self.paced(frames);
    }

    fn input<T: SizedSample>(&mut self, data: &[T])
    where
        f32: FromSample<T>,
    {
        let ch = self.channels;
        let frames = data.len() / ch;
        let lost = self.lost(frames);
        self.device_frame += lost;
        if self.prime() {
            self.device_frame += frames as u64;
            return;
        }
        let _rt = runecraft_rt::alloc_guard::RealtimeScope::enter();
        let cap = self.scratch.len() / ch;
        let mut done = 0;
        while done < frames && cap > 0 {
            let n = (frames - done).min(cap);
            let mut time = self.time(done);
            if time.flags & DISCONTINUITY != 0 {
                time.flags |= LOST_ESTIMATED;
            }
            if done == 0 {
                time = time.after_losing(lost);
            }
            for (s, d) in self.scratch[..n * ch]
                .iter_mut()
                .zip(&data[done * ch..(done + n) * ch])
            {
                *s = f32::from_sample(*d);
            }
            let scratch = &self.scratch[..n * ch];
            self.runner.run(n, &mut [], scratch, time);
            done += n;
        }
        self.device_frame += frames as u64;
        self.paced(frames);
    }
}

fn build<T>(
    device: &cpal::Device,
    direction: Direction,
    config: &cpal::StreamConfig,
    mut cb: Callback,
    errors: ErrorPath,
) -> Result<cpal::Stream, OpenError>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
    f32: FromSample<T>,
{
    let on_error = move |e: cpal::Error| errors.on(e.kind());
    let built = match direction {
        Direction::Output => device.build_output_stream(
            *config,
            move |data: &mut [T], info: &cpal::OutputCallbackInfo| {
                let t = info.timestamp();
                cb.at_device(direction, t.playback.duration_since(t.callback));
                cb.output(data);
            },
            on_error,
            None,
        ),
        _ => device.build_input_stream(
            *config,
            move |data: &[T], info: &cpal::InputCallbackInfo| {
                let t = info.timestamp();
                cb.at_device(direction, t.callback.duration_since(t.capture));
                cb.input(data);
            },
            on_error,
            None,
        ),
    };
    built.map_err(|e| match e.kind() {
        cpal::ErrorKind::DeviceBusy => OpenError::Busy { pid: None },
        cpal::ErrorKind::DeviceNotAvailable => OpenError::NoSuchDevice,
        cpal::ErrorKind::PermissionDenied => OpenError::Denied,
        cpal::ErrorKind::UnsupportedConfig => unsupported(e.to_string()),
        _ => backend(e.to_string()),
    })
}

/// What the stream's handle asks of the owner thread.
enum Ask {
    /// Pause or resume, and answer.
    Pause {
        pause: bool,
        done: mpsc::SyncSender<Result<(), HostError>>,
    },
    /// Drop the cpal stream.
    Close,
}

/// Pauses or resumes the device. On an error the stream goes on as it was.
fn set_paused(
    stream: &cpal::Stream,
    gate: &RunnerControl,
    was_paused: &AtomicBool,
    pause: bool,
) -> Result<(), HostError> {
    was_paused.store(true, Ordering::Release);
    // The gate first: a paused stream's last calls are silent, and a resumed one's first call plays.
    gate.set_paused(pause);
    let done = if pause { stream.pause() } else { stream.play() };
    done.map_err(|e| {
        gate.set_paused(!pause);
        match e.kind() {
            cpal::ErrorKind::UnsupportedOperation => HostError::Unsupported {
                what: "pausing this device".into(),
            },
            _ => host_backend(e.to_string()),
        }
    })
}

impl Host for CpalHost {
    fn name(&self) -> &str {
        &self.name
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        let default_out = self.host.default_output_device().and_then(|d| id_of(&d));
        let default_in = self.host.default_input_device().and_then(|d| id_of(&d));
        let mut out = Vec::new();
        let all: Vec<cpal::Device> = self
            .host
            .devices()
            .map_err(|e| host_backend(e.to_string()))?
            .collect();
        #[cfg(all(target_os = "linux", feature = "jack"))]
        let all = {
            let mut all = all;
            if let Some(jack) = jack_host() {
                all.extend(jack.devices().into_iter().flatten());
            }
            all
        };
        for d in all {
            let Some(id) = id_of(&d) else { continue };
            let name = d
                .description()
                .map(|x| x.name().to_string())
                .unwrap_or_else(|_| id.0.clone());
            let oc: Vec<_> = d
                .supported_output_configs()
                .map(|c| c.collect())
                .unwrap_or_default();
            let ic: Vec<_> = d
                .supported_input_configs()
                .map(|c| c.collect())
                .unwrap_or_default();
            let mut dirs = Vec::new();
            if !oc.is_empty() {
                dirs.push(Direction::Output);
            }
            if !ic.is_empty() {
                dirs.push(Direction::Input);
            }
            let mut info = DeviceInfo::new(id.clone(), name, dirs);
            info.output_channels = oc
                .iter()
                .map(|c: &cpal::SupportedStreamConfigRange| c.channels())
                .max();
            info.input_channels = ic
                .iter()
                .map(|c: &cpal::SupportedStreamConfigRange| c.channels())
                .max();
            info.rates = LISTED_RATES
                .into_iter()
                .filter(|r| {
                    oc.iter()
                        .chain(ic.iter())
                        .any(|c: &cpal::SupportedStreamConfigRange| {
                            c.min_sample_rate() <= *r && *r <= c.max_sample_rate()
                        })
                })
                .collect();
            info.is_default = Some(&id) == default_out.as_ref() || Some(&id) == default_in.as_ref();
            info.transport = if is_jack(&id) {
                Transport::Virtual
            } else {
                Transport::Unknown
            };
            out.push(info);
        }
        Ok(out)
    }

    fn watch(&self, sink: EventSink) -> Result<Watch, HostError> {
        *self.events.lock().unwrap() = Some(sink.clone());
        let id = self.host.id();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("aethergate-cpal-watch".into())
            .spawn(move || {
                let Ok(host) = cpal::host_from_id(id) else {
                    return;
                };
                let snapshot = |h: &cpal::Host| {
                    let ids: Vec<DeviceId> = h
                        .devices()
                        .map(|d| d.filter_map(|x| id_of(&x)).collect())
                        .unwrap_or_default();
                    let out = h.default_output_device().and_then(|d| id_of(&d));
                    let inp = h.default_input_device().and_then(|d| id_of(&d));
                    (ids, out, inp)
                };
                let mut last = snapshot(&host);
                while !stop2.load(Ordering::Acquire) {
                    std::thread::sleep(WATCH_INTERVAL);
                    let now = snapshot(&host);
                    for added in now.0.iter().filter(|i| !last.0.contains(i)) {
                        sink.post(Event::Added(added.clone()));
                    }
                    for removed in last.0.iter().filter(|i| !now.0.contains(i)) {
                        sink.post(Event::Removed(removed.clone()));
                    }
                    if now.1 != last.1 {
                        sink.post(Event::DefaultChanged {
                            direction: Direction::Output,
                        });
                    }
                    if now.2 != last.2 {
                        sink.post(Event::DefaultChanged {
                            direction: Direction::Input,
                        });
                    }
                    last = now;
                }
            })
            .map_err(|e| host_backend(e.to_string()))?;
        Ok(Watch::new(move || {
            stop.store(true, Ordering::Release);
            let _ = thread.join();
        }))
    }

    fn current(
        &self,
        device: &DeviceChoice,
        direction: Direction,
    ) -> Result<DeviceSettings, HostError> {
        let host_error = |e| match e {
            OpenError::NoDevice | OpenError::NoSuchDevice => HostError::NoSuchDevice,
            OpenError::Unsupported { what } => HostError::Unsupported { what },
            OpenError::Backend { code, text } => HostError::Backend { code, text },
            e => host_backend(e.to_string()),
        };
        let device = self.find(device, direction).map_err(host_error)?;
        let offer = Offer::of(&device, direction).map_err(host_error)?;
        let plan = negotiate(&OpenRequest::new(direction), &offer).map_err(host_error)?;
        Ok(DeviceSettings::new(plan.rate, plan.period, plan.channels))
    }

    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let device = self.find(&req.device, req.direction)?;
        let id = id_of(&device).ok_or_else(|| backend("a device without an id"))?;
        let plan = negotiate(req, &Offer::of(&device, req.direction)?)?;
        let format = match plan.format {
            cpal::SampleFormat::I32 => SampleFormat::I32,
            cpal::SampleFormat::I16 => SampleFormat::I16,
            _ => SampleFormat::F32,
        };
        let mut granted = Granted::new(
            id.clone(),
            req.direction,
            plan.rate,
            plan.period,
            plan.channels,
            format,
        );
        granted.fallback = plan.fallback.clone();
        granted.role = RoleReport::Degraded {
            reason: "pending: the stream's first call promotes its thread".into(),
        };
        granted.latency.buffer_frames = Some(plan.period);
        let runner = Runner::new(process, &granted, self.events.lock().unwrap().clone());
        let (counters, stopped, poisoned) =
            (runner.counters(), runner.stopped(), runner.poisoned());
        let ended = runner.ended();
        let control = runner.control();
        let (watched, closing, gate) = (control.clone(), stopped.clone(), control.clone());
        let calls = counters.clone();
        let mut stall = Stall::new(plan.rate, plan.period);
        let discontinuity = Arc::new(AtomicBool::new(false));
        let was_paused = Arc::new(AtomicBool::new(false));
        let (role_tx, role_rx) = mpsc::sync_channel::<RoleReport>(1);
        let channels = usize::from(plan.channels);
        let clockless = Arc::new(AtomicBool::new(false));
        let (notice, notice_id, notice_sink) = (
            clockless.clone(),
            id.clone(),
            self.events.lock().unwrap().clone(),
        );
        let cb = Callback {
            runner,
            channels,
            rate: plan.rate,
            period: plan.period,
            role: req.role,
            role_tx,
            primed: false,
            scratch: vec![0.0; plan.period as usize * channels * SCRATCH_PERIODS],
            device_frame: 0,
            device_ns: None,
            recorded_until: None,
            was_paused: was_paused.clone(),
            discontinuity: discontinuity.clone(),
            t0: Instant::now(),
            counters: counters.clone(),
            promoted: false,
            server_thread: is_jack(&id),
            clock: ClockWatch::new(plan.rate),
            pace: Box::new(RealPace { t0: Instant::now() }),
            clockless,
        };
        let errors = ErrorPath {
            counters: counters.clone(),
            control,
            discontinuity,
            device: id,
            direction: req.direction,
        };
        let config = cpal::StreamConfig {
            channels: plan.channels,
            sample_rate: plan.rate,
            buffer_size: cpal::BufferSize::Fixed(plan.period),
        };
        let direction = req.direction;
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), OpenError>>(1);
        let (ask_tx, ask_rx) = mpsc::channel::<Ask>();
        let (closed_tx, closed_rx) = mpsc::sync_channel::<()>(1);
        let owner = std::thread::Builder::new()
            .name("aethergate-cpal-stream".into())
            .spawn(move || {
                let built = match plan.format {
                    cpal::SampleFormat::I32 => {
                        build::<i32>(&device, direction, &config, cb, errors)
                    }
                    cpal::SampleFormat::I16 => {
                        build::<i16>(&device, direction, &config, cb, errors)
                    }
                    _ => build::<f32>(&device, direction, &config, cb, errors),
                };
                let stream = match built {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                if let Err(e) = stream.play() {
                    let _ = ready_tx.send(Err(backend(e.to_string())));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                // Until `close` (or the handle's drop): then the cpal stream is dropped here, which returns only after
                // its callback in flight. Meanwhile it posts the clockless notice the callback cannot (its sink is not
                // realtime-safe).
                let mut paused = false;
                loop {
                    match ask_rx.recv_timeout(OWNER_STEP) {
                        Ok(Ask::Pause { pause, done }) => {
                            let result = if pause == paused {
                                Ok(())
                            } else {
                                set_paused(&stream, &gate, &was_paused, pause)
                            };
                            if result.is_ok() {
                                paused = pause;
                            }
                            let _ = done.send(result);
                            continue;
                        }
                        Ok(Ask::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    let now = calls.read();
                    if stall.step(Instant::now(), now.callbacks + now.primes, paused) {
                        watched.break_grant(Event::Lost(notice_id.clone()));
                    }
                    if notice.swap(false, Ordering::AcqRel)
                        && let Some(sink) = &notice_sink
                    {
                        sink.post(Event::Changed {
                            id: notice_id.clone(),
                            what: Change::Other(CLOCKLESS_NOTICE.into()),
                        });
                    }
                }
                drop(stream);
                let _ = closed_tx.send(());
            })
            .map_err(|e| backend(e.to_string()))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = owner.join();
                return Err(e);
            }
            Err(_) => {
                let _ = owner.join();
                return Err(backend("the stream's owner thread ended"));
            }
        }
        granted.role = role_rx
            .recv_timeout(FIRST_CALL_WAIT)
            .unwrap_or(RoleReport::Degraded {
                reason: "no first call within 2 s: the thread's promotion is still pending".into(),
            });
        Ok(Stream::new(granted, counters, stopped, poisoned, {
            let ask_tx = ask_tx.clone();
            move || {
                // From here on every call writes silence, so a device that never lets go cannot reach the app.
                closing.store(true, Ordering::Release);
                let _ = ask_tx.send(Ask::Close);
                let wait = if cfg!(mutant_cpal_close_waits) {
                    Duration::from_secs(3600)
                } else {
                    CLOSE_WAIT
                };
                if closed_rx.recv_timeout(wait) != Err(mpsc::RecvTimeoutError::Timeout) {
                    let _ = owner.join();
                }
            }
        })
        .reporting_end(ended)
        .pausing(move |pause| {
            let (done, answer) = mpsc::sync_channel(1);
            let gone = || host_backend("the device does not answer");
            ask_tx
                .send(Ask::Pause { pause, done })
                .map_err(|_| gone())?;
            answer.recv_timeout(CLOSE_WAIT).map_err(|_| gone())?
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aethergate::Io;

    /// N1 here too: an allocation inside the callback's realtime scope (the conversion loop included) aborts the test.
    #[global_allocator]
    static ALLOC: runecraft_rt::alloc_guard::GuardedAlloc = runecraft_rt::alloc_guard::GuardedAlloc;

    fn offer(
        ranges: Vec<(cpal::SampleFormat, u16, u32, u32, u32, u32)>,
        rate: u32,
        ch: u16,
    ) -> Offer {
        Offer {
            ranges,
            current_rate: rate,
            current_channels: ch,
        }
    }

    struct Silent;
    impl Process for Silent {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut aethergate::Io<'_>) {
            io.output.fill(0.0);
        }
    }

    fn loopback_like() -> Offer {
        use cpal::SampleFormat::{F32, I16};
        offer(
            vec![
                (I16, 2, 8_000, 192_000, 16, 65_536),
                (F32, 2, 8_000, 192_000, 16, 65_536),
                (F32, 1, 8_000, 192_000, 16, 65_536),
            ],
            48_000,
            2,
        )
    }

    /// The rules over a device's offer: f32 first; ReadOnly keeps the device's rate; MayConfigure grants an offered
    /// one; the floor, the buffer range and the channel set; Exclusive refused, Auto falls back with its reason.
    #[test]
    fn negotiation_keeps_aethergates_rules() {
        let o = loopback_like();
        let mut r = OpenRequest::new(Direction::Output);
        let p = negotiate(&r, &o).unwrap();
        assert_eq!(
            (p.rate, p.channels, p.period, p.format),
            (48_000, 2, DEFAULT_PERIOD_FRAMES, cpal::SampleFormat::F32)
        );
        r.rate = Want::Prefer(44_100);
        assert_eq!(
            negotiate(&r, &o).unwrap().rate,
            48_000,
            "ReadOnly keeps the device's rate"
        );
        r.rate = Want::Require(44_100);
        assert!(
            matches!(negotiate(&r, &o), Err(OpenError::Unsupported { .. })),
            "and refuses another required one"
        );
        r.configure = Configure::MayConfigure;
        assert_eq!(negotiate(&r, &o).unwrap().rate, 44_100);
        let mut r = OpenRequest::new(Direction::Output);
        r.period_frames = Want::Require(16);
        assert!(matches!(
            negotiate(&r, &o),
            Err(OpenError::BelowFloor { .. })
        ));
        r.period_frames = Want::Prefer(16);
        assert_eq!(
            negotiate(&r, &o).unwrap().period,
            aethergate::floor_period_frames(48_000)
        );
        r.period_frames = Want::Require(100_000);
        assert!(
            matches!(negotiate(&r, &o), Err(OpenError::Unsupported { .. })),
            "outside the buffer range"
        );
        let mut r = OpenRequest::new(Direction::Output);
        r.channels = Want::Require(6);
        assert!(matches!(
            negotiate(&r, &o),
            Err(OpenError::Unsupported { .. })
        ));
        r.channels = Want::Prefer(6);
        assert_eq!(
            negotiate(&r, &o).unwrap().channels,
            2,
            "the nearest offered"
        );
        let mut r = OpenRequest::new(Direction::Output);
        r.mode = Mode::Exclusive;
        assert!(matches!(
            negotiate(&r, &o),
            Err(OpenError::Unsupported { .. })
        ));
        r.mode = Mode::Auto;
        assert!(negotiate(&r, &o).unwrap().fallback.is_some());
        let i16_only = offer(
            vec![(cpal::SampleFormat::I16, 2, 44_100, 48_000, 64, 8192)],
            44_100,
            2,
        );
        assert_eq!(
            negotiate(&OpenRequest::new(Direction::Output), &i16_only)
                .unwrap()
                .format,
            cpal::SampleFormat::I16
        );
    }

    /// cpal's errors, as the error callback maps them (`--cfg mutant_cpal_xrun_uncounted` fails the xrun case).
    #[test]
    fn errors_map_to_counters_and_events() {
        let (sink, rx) = EventSink::channel(4);
        let g = Granted::new(
            DeviceId("d".into()),
            Direction::Output,
            48_000,
            256,
            2,
            SampleFormat::F32,
        );
        let runner = Runner::new(Box::new(Silent), &g, Some(sink));
        let e = ErrorPath {
            counters: runner.counters(),
            control: runner.control(),
            discontinuity: Arc::new(AtomicBool::new(false)),
            device: DeviceId("d".into()),
            direction: Direction::Output,
        };
        e.on(cpal::ErrorKind::Xrun);
        assert_eq!(e.counters.read().starved, 1);
        assert_eq!(e.counters.read().input_discontinuities, 0);
        assert!(
            e.discontinuity.load(Ordering::Acquire),
            "the next call carries DISCONTINUITY"
        );
        e.on(cpal::ErrorKind::RealtimeDenied);
        assert_eq!(e.counters.read().role_lost, 1);
        e.on(cpal::ErrorKind::DeviceNotAvailable);
        assert!(
            runner.stopped().load(Ordering::Acquire),
            "a lost device stops the stream"
        );
        assert_eq!(rx.try_recv(), Ok(Event::Lost(DeviceId("d".into()))));
        let recording = ErrorPath {
            direction: Direction::Input,
            ..e
        };
        recording.on(cpal::ErrorKind::Xrun);
        assert_eq!(recording.counters.read().input_discontinuities, 1);
    }

    /// An error with no kind of its own ends a WASAPI stream, and only there (`--cfg mutant_cpal_wasapi_error_ignored`
    /// fails it).
    #[test]
    fn any_other_error_ends_a_wasapi_stream_only() {
        assert!(ends_stream(true));
        assert!(!ends_stream(false));
        for kind in [
            cpal::ErrorKind::HostUnavailable,
            cpal::ErrorKind::BackendError,
        ] {
            let (sink, _rx) = EventSink::channel(4);
            let id = DeviceId("d".into());
            let g = Granted::new(
                id.clone(),
                Direction::Input,
                48_000,
                256,
                2,
                SampleFormat::F32,
            );
            let runner = Runner::new(Box::new(Silent), &g, Some(sink));
            ErrorPath {
                counters: runner.counters(),
                control: runner.control(),
                discontinuity: Arc::new(AtomicBool::new(false)),
                device: id,
                direction: Direction::Input,
            }
            .on(kind);
            assert_eq!(
                runner.stopped().load(Ordering::Acquire),
                cfg!(windows),
                "{kind:?}"
            );
        }
    }

    /// A normal thread class is reported as asked, without a promotion attempt.
    #[test]
    fn a_normal_class_is_not_promoted() {
        assert!(
            matches!(promote(ThreadClass::Normal, 48_000, 1024), RoleReport::Degraded { reason } if reason.contains("normal"))
        );
    }

    /// Writes a ramp that runs on across calls: frame `n` is `(n % 1024) / 1024` on the left and its negative on the
    /// right, so a dropped, repeated or misplaced chunk shows.
    struct Ramp {
        n: u64,
    }
    impl Process for Ramp {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            for frame in io.output.chunks_mut(io.channels) {
                let v = (self.n % 1024) as f32 / 1024.0;
                frame[0] = v;
                frame[1] = -v;
                self.n += 1;
            }
        }
    }

    fn ramp_callback(period: u32) -> Callback {
        let g = Granted::new(
            DeviceId("test".into()),
            Direction::Output,
            48_000,
            period,
            2,
            SampleFormat::F32,
        );
        let (role_tx, _) = mpsc::sync_channel(1);
        Callback {
            runner: Runner::new(Box::new(Ramp { n: 0 }), &g, None),
            channels: 2,
            rate: 48_000,
            period,
            role: ThreadClass::Normal,
            role_tx,
            primed: false,
            scratch: vec![0.0; period as usize * 2 * SCRATCH_PERIODS],
            device_frame: 0,
            device_ns: None,
            recorded_until: None,
            was_paused: Arc::new(AtomicBool::new(false)),
            discontinuity: Arc::new(AtomicBool::new(false)),
            t0: Instant::now(),
            counters: Arc::new(Counters::default()),
            promoted: false,
            server_thread: false,
            clock: ClockWatch::new(48_000),
            // Real time stands still for the chunking test: one call of many periods is "ahead", but never three.
            pace: Box::new(FakePace::still()),
            clockless: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The demotions and sleeps a [`FakePace`] saw, in order (fixed size, atomics: no allocation and no lock while
    /// the callback runs under the guarded allocator).
    struct Log {
        cells: [std::sync::atomic::AtomicU8; 64],
        len: std::sync::atomic::AtomicUsize,
    }

    impl Default for Log {
        fn default() -> Log {
            Log {
                cells: std::array::from_fn(|_| std::sync::atomic::AtomicU8::new(0)),
                len: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl Log {
        fn note(&self, c: u8) {
            let i = self.len.fetch_add(1, Ordering::Relaxed);
            if i < self.cells.len() {
                self.cells[i].store(c, Ordering::Relaxed);
            }
        }
        fn read(&self) -> Vec<u8> {
            let n = self.len.load(Ordering::Relaxed).min(self.cells.len());
            self.cells[..n]
                .iter()
                .map(|c| c.load(Ordering::Relaxed))
                .collect()
        }
    }

    /// A clock the test moves: it stands still unless a sleep moves it.
    struct FakePace {
        now: u64,
        log: Arc<Log>,
        /// What `demote` returns.
        demotes: bool,
    }

    impl FakePace {
        fn still() -> FakePace {
            FakePace {
                now: 0,
                log: Arc::new(Log::default()),
                demotes: true,
            }
        }
    }

    impl Pace for FakePace {
        fn now_ns(&mut self) -> u64 {
            self.now
        }
        fn demote(&mut self) -> bool {
            self.log.note(b'D');
            self.demotes
        }
        fn sleep_ns(&mut self, ns: u64) {
            self.log.note(b'S');
            self.now += ns;
        }
    }

    /// Feeds `w` calls of `n` frames, the k-th at wall time `at(k)`; the call index of the first trip, if any.
    fn first_trip(w: &mut ClockWatch, calls: u64, n: u64, at: impl Fn(u64) -> u64) -> Option<u64> {
        (0..calls).find(|k| w.step(n, at(*k)).trip)
    }

    /// The wall-clock check never takes a clocked device for a clockless one: one that keeps time exactly, prefill
    /// included, for an hour; one whose crystal runs 100 ppm fast, for ten minutes at a 64-frame period; one behind a
    /// sound server that negotiated 1024-frame calls and a 2 s buffer (filled at once) for a 64-frame request; one that
    /// stalls for a second and then refills.
    #[test]
    fn the_clock_check_never_takes_a_clocked_device_for_a_clockless_one() {
        let ns = |frames: u64| frames * 1_000_000_000 / 48_000;
        let mut exact = ClockWatch::new(48_000);
        assert!(!exact.step(4 * 512, 0).trip);
        assert_eq!(
            first_trip(&mut exact, 3600 * 48_000 / 512, 512, |k| ns(512 * (k + 1))),
            None
        );

        let mut fast = ClockWatch::new(48_000);
        let calls = 600 * 48_000 / 64;
        // 100 ppm fast: each 64-frame call comes 100 ppm sooner than real time allows.
        assert_eq!(
            first_trip(&mut fast, calls, 64, |k| ns(64 * k) * 9_999 / 10_000),
            None
        );

        let mut server = ClockWatch::new(48_000);
        let prefill = 2 * 48_000 / 1024; // 2 s of 1024-frame calls at once
        assert_eq!(first_trip(&mut server, prefill, 1024, |k| k * 1_000), None);
        assert_eq!(
            first_trip(&mut server, 600 * 48_000 / 1024, 1024, |k| 1_000_000
                + ns(1024 * k)),
            None
        );

        let mut stalled = ClockWatch::new(48_000);
        stalled.step(512, 0);
        stalled.step(512, 1_000_000_000);
        assert_eq!(
            first_trip(&mut stalled, 64, 512, |k| 1_000_000_000 + k * 1_000),
            None
        );
    }

    /// A device that takes frames 65 times faster than real time (as an ALSA file sink over `null` did here) is
    /// found within 100 ms of wall time, far inside the 180 ms realtime CPU limit; once; and is paced after.
    #[test]
    fn the_clock_check_finds_a_device_without_a_clock_quickly() {
        let per_call_ns = 512 * 1_000_000_000 / 48_000 / 65;
        let mut w = ClockWatch::new(48_000);
        let k = first_trip(&mut w, 10_000, 512, |k| k * per_call_ns).expect("it trips");
        assert!(
            k * per_call_ns < 100_000_000,
            "found after {} ms",
            k * per_call_ns / 1_000_000
        );
        let later: Vec<Step> = (k + 1..k + 50)
            .map(|i| w.step(512, i * per_call_ns))
            .collect();
        assert!(later.iter().all(|s| !s.trip), "once");
        assert!(
            later.iter().all(|s| s.sleep_ns > 0),
            "paced from the trip on"
        );
    }

    /// The callback with a fake clock that stands still (an infinitely fast device): a promoted thread is demoted once
    /// and only then sleeps, `role_lost` counts exactly one and the notice is raised; an unpromoted one is never
    /// demoted but still paced; a promoted one whose demotion fails counts no `role_lost`, raises the notice, and is
    /// paced only on Linux (where the sleep keeps it under the realtime CPU limit).
    #[test]
    fn a_clockless_stream_is_demoted_once_then_paced_never_the_other_way() {
        for (promoted, demotes) in [(true, true), (false, true), (true, false)] {
            let mut cb = ramp_callback(64);
            let mut pace = FakePace::still();
            pace.demotes = demotes;
            let log = pace.log.clone();
            cb.pace = Box::new(pace);
            let mut prime = [0.0f32; 128];
            cb.output(&mut prime);
            cb.promoted = promoted;
            let mut data = [0.0f32; 128];
            for _ in 0..3_000 {
                cb.output(&mut data);
            }
            let log = log.read();
            let case = (promoted, demotes);
            assert!(
                cb.clockless.load(Ordering::Acquire),
                "{case:?}: the notice is raised"
            );
            assert_eq!(
                cb.counters.read().role_lost,
                u64::from(promoted && demotes),
                "{case:?}: role_lost counts a demotion that took"
            );
            let sleeps = log.iter().filter(|c| **c == b'S').count();
            let demotions = log.iter().filter(|c| **c == b'D').count();
            assert_eq!(
                demotions,
                usize::from(promoted),
                "{case:?}: one demotion, only if promoted"
            );
            if promoted {
                assert_eq!(log[0], b'D', "{case:?}: demoted before any sleep: {log:?}");
            }
            let paced = !(promoted && !demotes) || cfg!(target_os = "linux");
            assert_eq!(sleeps > 20, paced, "{case:?}: {sleeps} sleeps");
        }
    }

    /// What was captured is behind the call, what is written now ahead of it, and each later part of a long call has its own
    /// time.
    #[test]
    fn a_calls_time_at_the_device_is_the_drivers_distance_from_now() {
        let mut cb = ramp_callback(64);
        assert_eq!(cb.time(0).device_ns, None, "not told yet");
        // On Linux the clock starts at its first reading, and no time is before that.
        clock::host_ticks();
        std::thread::sleep(Duration::from_millis(40));
        let away = Duration::from_millis(30);
        for (direction, sign) in [(Direction::Input, -1), (Direction::Output, 1)] {
            let now = || clock::ticks_to_ns(clock::host_ticks()) as i64;
            let before = now();
            cb.at_device(direction, away);
            let after = now();
            let first = cb.time(0).device_ns.unwrap();
            let call = first as i64 - sign * 30_000_000;
            assert!((before..=after).contains(&call), "{direction:?}");
            let part = cb.time(480).device_ns.unwrap() - first;
            assert_eq!(part, 480 * 1_000_000_000 / u64::from(cb.rate));
        }
    }

    /// What a recording got: per call its time and its frames.
    #[derive(Clone)]
    struct Takes(Arc<Mutex<Vec<(IoTime, usize)>>>);
    impl Process for Takes {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            // Room was made before: no allocation here.
            self.0.lock().unwrap().push((io.time, io.frames));
        }
    }

    /// A recording at 48 kHz in calls of 480 frames (10 ms): `start_ms` is when each call's first frame was captured.
    fn recorded(calls: &[(u64, usize, Between)]) -> Vec<(IoTime, usize)> {
        let takes = Takes(Arc::new(Mutex::new(Vec::with_capacity(256))));
        // macOS makes a lock's own memory at its first use, which must not be in the audio callback.
        drop(takes.0.lock());
        let mut cb = ramp_callback(480);
        let g = Granted::new(
            DeviceId("test".into()),
            Direction::Input,
            48_000,
            480,
            2,
            SampleFormat::F32,
        );
        cb.runner = Runner::new(Box::new(takes.clone()), &g, None);
        for (start_ms, frames, before) in calls {
            match before {
                Between::Nothing => {}
                Between::Overrun => cb.discontinuity.store(true, Ordering::Release),
                Between::PauseAndOverrun => {
                    cb.was_paused.store(true, Ordering::Release);
                    cb.discontinuity.store(true, Ordering::Release);
                }
            }
            cb.device_ns = Some(start_ms * 1_000_000);
            cb.input(&vec![0.5f32; frames * 2]);
        }
        takes.0.lock().unwrap().clone()
    }

    enum Between {
        Nothing,
        Overrun,
        PauseAndOverrun,
    }
    use Between::{Nothing, Overrun, PauseAndOverrun};

    /// `(lost_frames, flags, device_frame)` of each call.
    fn losses(calls: &[(u64, usize, Between)]) -> Vec<(u64, u32, u64)> {
        let seen = recorded(calls);
        seen.iter()
            .map(|(t, _)| (t.lost_frames, t.flags, t.device_frame))
            .collect()
    }

    #[test]
    fn an_overrun_says_how_many_recorded_frames_are_missing() {
        const GAP: u32 = DISCONTINUITY | LOST_ESTIMATED;
        // The first call primes the thread and is not recorded.
        let got = losses(&[
            (0, 480, Nothing),
            (10, 480, Nothing),
            // 25 ms after the last frame: 1200 frames never came.
            (45, 480, Overrun),
            (55, 480, Nothing),
            // The times of ordinary calls wander: without an overrun nothing is missing.
            (68, 480, Nothing),
            // An overrun with no time missing, and one whose time went back.
            (78, 480, Overrun),
            (80, 480, Overrun),
        ]);
        let expected = [
            (0, 0, 480),
            (1_200, GAP, 2_160),
            (0, 0, 2_640),
            (0, 0, 3_120),
            (0, GAP, 3_600),
            (0, GAP, 4_080),
        ];
        assert_eq!(got, expected);
    }

    #[test]
    fn the_time_of_a_pause_is_not_lost_sound() {
        let got = losses(&[
            (0, 480, Nothing),
            (10, 480, Nothing),
            (5_000, 480, PauseAndOverrun),
            (5_020, 480, Overrun),
        ]);
        let lost: Vec<u64> = got.iter().map(|g| g.0).collect();
        assert_eq!(lost, [0, 0, 480], "only the gap after the pause");
    }

    #[test]
    fn a_large_call_after_a_gap_tells_the_loss_once() {
        let large = 480 * SCRATCH_PERIODS * 2 + 7;
        let got = recorded(&[(0, 480, Nothing), (10, 480, Nothing), (30, large, Overrun)]);
        let after = &got[1..];
        assert_eq!(after.iter().map(|c| c.1).sum::<usize>(), large);
        assert_eq!(after.iter().map(|c| c.0.lost_frames).sum::<u64>(), 480);
        assert_eq!(after[0].0.lost_frames, 480);
        for pair in got.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let next = a.0.device_frame + a.1 as u64 + b.0.lost_frames;
            assert_eq!(b.0.device_frame, next, "no frame is missing or repeated");
        }
    }

    /// One call of more frames than the scratch holds and not a whole number of periods, into a `T` buffer.
    fn chunked<T: SizedSample + FromSample<f32> + PartialEq + std::fmt::Debug>() {
        const PERIOD: u32 = 64;
        let frames = PERIOD as usize * SCRATCH_PERIODS * 2 + 37;
        let mut cb = ramp_callback(PERIOD);
        let mut prime = vec![T::EQUILIBRIUM; PERIOD as usize * 2];
        cb.output(&mut prime);
        let mut data = vec![T::EQUILIBRIUM; frames * 2];
        cb.output(&mut data);
        for (n, frame) in data.as_chunks::<2>().0.iter().enumerate() {
            let v = (n as u64 % 1024) as f32 / 1024.0;
            assert_eq!(
                *frame,
                [T::from_sample(v), T::from_sample(-v)],
                "frame {n} of {frames}"
            );
        }
        assert_eq!(cb.device_frame, PERIOD as u64 + frames as u64);
    }

    /// The output path splits a call larger than its scratch into chunks, in order, with nothing dropped or repeated,
    /// for each sample format it builds (f32, i32, i16), and allocates nothing while it does.
    #[test]
    fn an_oversized_odd_call_is_played_in_order_in_every_format() {
        chunked::<f32>();
        chunked::<i32>();
        chunked::<i16>();
    }

    /// The wait: two seconds once a stream is under way, longer for a very long period, ten seconds after a start or a
    /// resume; a pause never counts; a long gap between steps counts as little; it is said once.
    #[test]
    fn the_stall_check_allows_for_long_periods_slow_starts_and_pauses() {
        let t0 = Instant::now();
        let ms = |n: u64| t0 + Duration::from_millis(n);
        // Steps every `every` ms from `from`; the elapsed ms at the first true.
        let lost_after = |s: &mut Stall, from: u64, every: u64, calls: u64| {
            (1..100_000)
                .map(|n| from + n * every)
                .find(|&at| s.step(ms(at), calls, false))
                .map(|at| at - from)
        };
        let warm = |rate, period| {
            let mut s = Stall::new(rate, period);
            assert!(!s.step(ms(0), WARM_CALLS, false));
            s
        };
        assert_eq!(
            lost_after(&mut warm(48_000, 256), 0, 50, WARM_CALLS),
            Some(STALLED_MS)
        );
        assert_eq!(
            lost_after(&mut warm(48_000, 256), 0, 7, WARM_CALLS),
            Some(2_002),
            "steps of any length"
        );
        assert_eq!(
            lost_after(&mut warm(48_000, 256), 0, 400, WARM_CALLS),
            Some(2_000)
        );
        assert_eq!(
            lost_after(&mut warm(8_000, 8_000), 0, 50, WARM_CALLS),
            Some(8_000)
        );
        let mut cold = Stall::new(48_000, 256);
        assert!(!cold.step(ms(0), 2, false));
        assert_eq!(
            lost_after(&mut cold, 0, 50, 2),
            Some(START_MS),
            "two calls, then a wait"
        );
        assert_eq!(
            lost_after(&mut Stall::new(48_000, 256), 0, 50, 0),
            Some(START_MS + 50),
            "no call at all: the first step only starts the clock"
        );
        let mut paused = warm(48_000, 256);
        (1..=10_000).for_each(|n| assert!(!paused.step(ms(n * 50), WARM_CALLS, true)));
        assert_eq!(
            lost_after(&mut paused, 500_000, 50, WARM_CALLS),
            Some(START_MS),
            "after a resume"
        );

        let mut slept = warm(48_000, 256);
        assert!(
            !slept.step(ms(3_600_000), WARM_CALLS, false),
            "an hour asleep is not silence"
        );
        assert_eq!(
            lost_after(&mut slept, 3_600_000, 50, WARM_CALLS),
            Some(STALLED_MS - 500)
        );

        let mut once = warm(48_000, 256);
        assert_eq!(lost_after(&mut once, 0, 50, WARM_CALLS), Some(STALLED_MS));
        assert_eq!(
            lost_after(&mut once, 2_000, 50, WARM_CALLS),
            None,
            "said once"
        );
    }
}

/// Compiles the repository's README.
#[cfg(doctest)]
#[doc = include_str!("../../../README.md")]
struct Readme;
