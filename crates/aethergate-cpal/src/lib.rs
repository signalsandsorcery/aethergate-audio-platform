//! `aethergate-cpal`: the default audio device backend, an [`aethergate::Host`] over cpal (ALSA on Linux, through a
//! sound server's ALSA plugin where one runs; WASAPI shared mode on Windows; CoreAudio where chosen).
//!
//! - **Negotiation** keeps aethergate's rules ([`aethergate::Want`], [`aethergate::Configure`]): the device's current
//!   rate unless `MayConfigure`; a `Prefer` below the floor or outside the device's buffer range lands on the nearest
//!   period it takes; a `Require` it cannot meet is refused and nothing stays open. The callback is always `f32`: a
//!   device without `f32` is driven in 32- or 16-bit integers, converted inside the call's realtime scope.
//! - **The thread** is cpal's. Its first call is the *priming call*: it touches the thread-locals the callback reads
//!   (`runecraft_rt::alloc_guard::prime_thread`), asks runecraft-rt for the realtime class the open asked for, writes
//!   silence and returns; the outcome is the grant's [`aethergate::RoleReport`]. A grant reported before that call
//!   (an open whose first call is late, every [`aethergate::Event::Regranted`]) says
//!   [`aethergate::RoleReport::Pending`], and the outcome is announced once when it is known
//!   ([`aethergate::Change::Role`]). cpal's own `realtime` feature is not used, so every backend has one grant policy.
//! - **Every later call** goes through [`aethergate::runner::Runner`] (calls split to the grant, the realtime scopes,
//!   panic poisoning), into a scratch buffer allocated at open.
//! - **Errors** arrive on cpal's error callback, never the realtime one: an xrun is counted in `starved` and marks the
//!   next call's [`aethergate::DISCONTINUITY`]. On an input stream it also counts in `input_discontinuities`, and the
//!   call says how many frames are missing ([`aethergate::IoTime::lost_frames`]), worked out from the capture times on
//!   both sides of the gap and marked [`aethergate::LOST_ESTIMATED`]. A refused promotion counts in `role_lost`. A
//!   stream cpal ended (a device not available, a stream invalidated) is handed to the stream's owner thread, which
//!   asks the system where the device stands at that moment: gone, the stream's grant is broken with
//!   [`aethergate::Event::Lost`]; still listed, its settings changed under the stream,
//!   [`aethergate::Event::ResetRequest`]. Any other error on WASAPI ended the stream there and is a loss.
//! - **A broken grant** ends the stream or opens it again, as [`aethergate::OnChange`] says, by the sequence every
//!   backend shares ([`aethergate::runner::recreate_or_break`]). Opening again happens on the owner thread: the old
//!   cpal stream is dropped (which returns after its call in flight), the device is looked up and negotiated again,
//!   a new cpal stream is built, and the stream's runner, with the app's `Process`, moves to it. The callback's part
//!   is to take the runner from a slot on its first call and give it back when its cpal stream is dropped; no later
//!   call does anything new. A stream that follows the system default looks at it every 500 ms
//!   (every 0.1 s when it was opened by id), and one whose device went away waits up to a second for the system to name the next default.
//! - **The system default is opened through cpal's default-device handle.** On Windows that keeps a default stream
//!   playing through a change of its device's format, which ends a stream opened by id. There,
//!   when the default moves, cpal ends a stream on the handle; a stream that follows the default is opened on the new
//!   one (the move is its cause), and one that does not ends with [`aethergate::Event::ResetRequest`], its device still
//!   being there.
//! - **On macOS** the system itself moves an output on the default handle to the new default. An output that is to be held
//!   after a loss ([`aethergate::AfterLoss::Hold`]) is therefore opened by its device's id and moved by its owner thread,
//!   which looks every 0.1 s, so headphones that are pulled out do not start the speakers. A change of the device's rate
//!   opens such a stream again. It writes the rate it prefers at most once in two seconds; if another app changes it again
//!   in that time, it takes the device's rate. A device that keeps ending it gets it back on the handle. Both are told in
//!   [`aethergate::Granted::fallback`]. Where a Mac's headphone jack and its speakers are one device, pulling the plug out
//!   is no loss of a device, and the speakers play. Every other output on the default stays on the handle:
//!   [`aethergate::AfterLoss::Continue`] moves without a gap, and an [`aethergate::OnChange::Stop`] stream plays on, on the
//!   new device, with the old one in its grant.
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

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use aethergate::runner::{Reopen, Runner, RunnerControl, Standing, recreate_or_break};
use aethergate::{
    AfterLoss, Change, Configure, Counters, DISCONTINUITY, DeviceChoice, DeviceId, DeviceInfo,
    DeviceSettings, Direction, Event, EventSink, Granted, Host, HostError, IoTime, LOST_ESTIMATED,
    Mode, OnChange, OpenError, OpenRequest, Process, RoleReport, SampleFormat, Stream, ThreadClass,
    Transport, Want, Watch,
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
/// How long a device that is no longer the default is given to leave the list, before its stream is taken to have been
/// moved and not to have lost it. Where the move ended the cpal stream (Windows), a stream that is to be held after a loss
/// is silent for this much longer. The system promises no time, so this is a judgement, as is the next.
const LEAVES_WITHIN: Duration = Duration::from_millis(200);
/// How long the system is given to name another default after the default device went away.
const HANDS_ON_WITHIN: Duration = Duration::from_secs(1);
/// How often a stream that was opened by id to follow the default looks at it: nothing else tells it of a move.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(100);
/// After such a stream has written its device's rate again, it leaves the rate alone for this long.
const WRITES_AGAIN: Duration = Duration::from_secs(2);
/// A stream opened by id that starts this many times within [`SAME_WITHIN`] with the same grant goes back to the handle.
const SAME_AT_MOST: usize = 3;
const SAME_WITHIN: Duration = Duration::from_secs(2);
/// What its new grant then says ([`Granted::fallback`]).
const ON_HANDLE: &str = "the device kept ending the stream opened by its id, so the system moves the stream when the default changes, \
     and after a loss it can be heard on the new device for a moment before it is held";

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
    remake: Remake,
    /// [`CpalHost::default_moves_by_itself`].
    moves_by_itself: bool,
    /// [`CpalHost::errors_end_streams`].
    errors_end: bool,
}

/// How the backend's own threads (a watch, a stream's owner) get a cpal host of their own: a cpal host cannot be
/// cloned or shared. `None` when this host cannot be made a second time.
type Remake = Arc<dyn Fn() -> Option<cpal::Host> + Send + Sync>;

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

    /// Another cpal host: one the application chose, or a custom one. A stream's own thread makes the host again
    /// from its id when it has to open the device again ([`aethergate::OnChange::Recreate`]); a custom host cannot
    /// be made from an id, so give one through [`CpalHost::from_factory`] if its streams are to be recreated.
    pub fn from_cpal(host: cpal::Host) -> CpalHost {
        let id = host.id();
        CpalHost::with(host, Arc::new(move || cpal::host_from_id(id).ok()))
    }

    /// A cpal host this backend can make again on its own threads: `make` is called once here, once for a device
    /// watch, and once by each stream that has to open its device again.
    pub fn from_factory(make: impl Fn() -> cpal::Host + Send + Sync + 'static) -> CpalHost {
        CpalHost::with(make(), Arc::new(move || Some(make())))
    }

    /// Says that this host's system moves an open output on the default-device handle to the new default by itself. The
    /// system's own CoreAudio and WASAPI hosts do that, and are known to; this is for a host made some other way that does the
    /// same, such as a scripted one. An output that is to be held after its default device was lost ([`AfterLoss::Hold`]) is
    /// then opened by its device's id and moved by its owner thread, or it would be heard on the new device before anybody
    /// could look.
    ///
    /// On Windows the system moves the stream because cpal activates the handle on the default role ([automatic stream
    /// routing](https://learn.microsoft.com/en-us/windows/win32/coreaudio/automatic-stream-routing)). cpal ends the stream
    /// when it is told of the move, which is a moment later.
    ///
    /// Do not say it of a host whose handle stays on its device.
    pub fn default_moves_by_itself(mut self) -> CpalHost {
        self.moves_by_itself = true;
        self
    }

    /// Says that a stream of this host is dead once it has reported an error, as WASAPI's are, and are known to be. Then a
    /// stream opened by its device's id is always opened again after one. CoreAudio only pauses a stream when its device's
    /// rate was set, and such a stream can go on as it is.
    pub fn errors_end_streams(mut self) -> CpalHost {
        self.errors_end = true;
        self
    }

    fn with(host: cpal::Host, remake: Remake) -> CpalHost {
        let name = format!("cpal-{:?}", host.id()).to_lowercase();
        #[cfg(target_os = "macos")]
        let moves_by_itself = host.id() == cpal::HostId::CoreAudio;
        #[cfg(windows)]
        let moves_by_itself = host.id() == cpal::HostId::Wasapi;
        #[cfg(not(any(target_os = "macos", windows)))]
        let moves_by_itself = false;
        let errors_end = cfg!(windows) && moves_by_itself;
        CpalHost {
            host,
            name,
            events: Arc::new(Mutex::new(None)),
            remake,
            moves_by_itself,
            errors_end,
        }
    }
}

/// The device an open means, on `host`.
///
/// The system default is opened through cpal's default-device handle. On Windows that is the stream routing every
/// player relies on: the system keeps a stream on the default role playing through a change of the device's format,
/// which ends a stream opened on the device by id. What the handle costs there is that the stream ends when the default
/// moves, after the system has moved it; the stream's owner reads that end as the move, which a `Recreate` stream follows
/// and which ends a `Stop` stream with `ResetRequest`. `--cfg mutant_cpal_default_by_id` opens the default through its id: the format-change
/// test fails.
///
/// `follows_by_id`: an output that is to be held after a loss, on a system that moves the handle by itself. Through the
/// handle, the speakers would play before anybody could look whether headphones were pulled out, so the device is opened
/// by its id. A change of the device's format then ends it on Windows, and it is opened again on the same device. A stream
/// that is to play on after a loss (`AfterLoss::Continue`) keeps the handle. `--cfg mutant_cpal_follows_the_handle` opens
/// the handle: the test of pulled-out headphones on such a system fails.
fn find(
    host: &cpal::Host,
    choice: &DeviceChoice,
    direction: Direction,
    follows_by_id: bool,
) -> Result<cpal::Device, OpenError> {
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
    let by_id = |id: &DeviceId| {
        host.devices()
            .map_err(|e| backend(e.to_string()))
            .map(|mut all| all.find(|d| id_of(d).as_ref() == Some(id)))
    };
    match choice {
        DeviceChoice::Default => {
            let handle = match direction {
                Direction::Output => host.default_output_device(),
                _ => host.default_input_device(),
            }
            .ok_or(OpenError::NoDevice)?;
            if (follows_by_id && !cfg!(mutant_cpal_follows_the_handle)
                || cfg!(mutant_cpal_default_by_id))
                && let Some(id) = id_of(&handle)
                && let Ok(Some(listed)) = by_id(&id)
            {
                return Ok(listed);
            }
            Ok(handle)
        }
        DeviceChoice::Id(id) => by_id(id)?.ok_or(OpenError::NoSuchDevice),
        _ => Err(OpenError::NoSuchDevice),
    }
}

/// The id of the system default for `direction`, now.
fn default_id(host: &cpal::Host, direction: Direction) -> Option<DeviceId> {
    match direction {
        Direction::Output => host.default_output_device(),
        _ => host.default_input_device(),
    }
    .and_then(|d| id_of(&d))
}

/// Where device `id` stands now, read from the system at the call.
fn standing_of(host: &cpal::Host, id: &DeviceId, direction: Direction) -> Standing {
    let listed = host
        .devices()
        .map(|mut all| all.any(|d| id_of(&d).as_ref() == Some(id)))
        .unwrap_or(false);
    if !listed {
        Standing::Gone
    } else if default_id(host, direction).as_ref() == Some(id) {
        Standing::Default
    } else {
        Standing::Other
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

impl Plan {
    /// Adds a reason to the grant's fallback.
    fn also(&mut self, why: String) {
        self.fallback = Some(match self.fallback.take() {
            Some(before) => format!("{before}; {why}"),
            None => why,
        });
    }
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

/// What cpal's error callback reaches (from cpal's error path, never the realtime callback). An error that ended the
/// cpal stream is handed to the stream's owner thread, which decides what becomes of the stream.
struct ErrorPath {
    counters: Arc<Counters>,
    control: RunnerControl,
    discontinuity: Arc<AtomicBool>,
    direction: Direction,
    /// The stream's owner thread.
    owner: mpsc::Sender<Ask>,
    /// Which of the stream's builds this is ([`Device::build`]).
    build: u64,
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
            // The device went away, or its settings changed under the stream (cpal reports both the same way): the
            // owner thread asks the system which.
            cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated => {
                let _ = self.owner.send(Ask::Broke {
                    lost: false,
                    build: self.build,
                });
            }
            cpal::ErrorKind::DeviceChanged => self.control.notify(Event::DefaultChanged {
                direction: self.direction,
            }),
            cpal::ErrorKind::RealtimeDenied => Counters::bump(&self.counters.role_lost),
            _ if ends_stream(cfg!(windows)) => {
                let _ = self.owner.send(Ask::Broke {
                    lost: true,
                    build: self.build,
                });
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

/// The first calls of an output fill the device's buffer, and the wait grows with each of them.
const FILLING_CALLS: usize = 8;
/// The calls whose middle wait is the stream's.
const SETTLING_CALLS: usize = 32;

/// How long an output's calls wait for the device ([`aethergate::LatencyReport::output_queue_frames`]): found once, after
/// the start, because the wait itself wanders by a millisecond for as long as the stream runs.
struct Settling {
    calls: usize,
    waits: [u32; SETTLING_CALLS],
    /// Where the stream's handle reads it; 0 until it is found.
    found: Arc<AtomicU32>,
}

impl Settling {
    fn new(found: Arc<AtomicU32>) -> Settling {
        found.store(0, Ordering::Release);
        Settling {
            calls: 0,
            waits: [0; SETTLING_CALLS],
            found,
        }
    }

    /// One call, whose first frame is at the device in `frames` frames. Arithmetic only.
    fn call(&mut self, frames: u32) {
        let Some(at) = self.calls.checked_sub(FILLING_CALLS) else {
            self.calls += 1;
            return;
        };
        let Some(wait) = self.waits.get_mut(at) else {
            return;
        };
        *wait = frames;
        self.calls += 1;
        if at + 1 == SETTLING_CALLS {
            self.waits.sort_unstable();
            self.found
                .store(self.waits[SETTLING_CALLS / 2], Ordering::Release);
        }
    }
}

/// One stream's callback state, shared by the output and input closures.
struct Callback {
    /// The stream's runner, once this callback has taken it from `slot`. One cpal stream is built for every open of
    /// the device, and the runner outlives them all.
    runner: Option<Runner>,
    /// Where the runner waits while no callback holds it: the owner thread puts it there before the device starts,
    /// and this callback gives it back when its cpal stream is dropped.
    slot: Arc<Mutex<Option<Runner>>>,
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
    settling: Settling,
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
        self.take_runner();
        true
    }

    /// Take the runner from the slot if it is there, and prime this thread for it. Never waits: a slot the owner
    /// thread holds at this instant is tried again at the next call. Outside the realtime scope, and only until the
    /// runner has arrived: a call that has its runner never comes here.
    fn take_runner(&mut self) {
        if let Ok(mut slot) = self.slot.try_lock()
            && let Some(mut runner) = slot.take()
        {
            runner.prime(&mut self.scratch);
            self.runner = Some(runner);
        }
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
    /// Mutation `mutant_cpal_device_time_ignored`: the call's own time is taken for the device's. Mutation
    /// `mutant_cpal_one_period_reported`: an output is said to wait one period, whatever the device says.
    fn at_device(&mut self, direction: Direction, away: Duration) {
        if direction == Direction::Output {
            let frames = away.as_nanos() * u128::from(self.rate) / 1_000_000_000;
            self.settling
                .call(if cfg!(mutant_cpal_one_period_reported) {
                    self.period
                } else {
                    u32::try_from(frames).unwrap_or(u32::MAX)
                });
        }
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
        // A device that calls before it was started has no runner yet: silence, and another look.
        if self.runner.is_none() {
            self.take_runner();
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
            if let Some(runner) = self.runner.as_mut() {
                runner.run(n, scratch, &[], time);
            }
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
        if self.runner.is_none() {
            self.take_runner();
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
            if let Some(runner) = self.runner.as_mut() {
                runner.run(n, &mut [], scratch, time);
            }
            done += n;
        }
        self.device_frame += frames as u64;
        self.paced(frames);
    }
}

impl Drop for Callback {
    /// The cpal stream is being dropped, which is never inside a call: the runner goes back to the slot, where the
    /// owner thread finds it.
    fn drop(&mut self) {
        if let Some(runner) = self.runner.take() {
            *self.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(runner);
        }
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

/// What every cpal stream built for one aethergate stream shares: one is built at the open and one more for every
/// time the device is opened again.
#[derive(Clone)]
struct Wiring {
    counters: Arc<Counters>,
    control: RunnerControl,
    slot: Arc<Mutex<Option<Runner>>>,
    direction: Direction,
    role: ThreadClass,
    role_tx: mpsc::SyncSender<RoleReport>,
    clockless: Arc<AtomicBool>,
    /// Set by a pause, read by the callback's count of lost frames ([`Callback::lost`]).
    was_paused: Arc<AtomicBool>,
    /// See [`Settling::found`].
    queue: Arc<AtomicU32>,
    owner: mpsc::Sender<Ask>,
}

/// Build the cpal stream for `plan` on `device`, not started, with a callback that takes the runner from the slot.
fn build_for(
    device: &cpal::Device,
    id: &DeviceId,
    plan: &Plan,
    w: &Wiring,
    build_no: u64,
) -> Result<cpal::Stream, OpenError> {
    let channels = usize::from(plan.channels);
    let discontinuity = Arc::new(AtomicBool::new(false));
    let cb = Callback {
        runner: None,
        slot: w.slot.clone(),
        channels,
        rate: plan.rate,
        period: plan.period,
        role: w.role,
        role_tx: w.role_tx.clone(),
        primed: false,
        scratch: vec![0.0; plan.period as usize * channels * SCRATCH_PERIODS],
        device_frame: 0,
        device_ns: None,
        settling: Settling::new(w.queue.clone()),
        // A stream opened again starts here: the time without a device is a regrant, not a loss.
        recorded_until: None,
        was_paused: w.was_paused.clone(),
        discontinuity: discontinuity.clone(),
        t0: Instant::now(),
        counters: w.counters.clone(),
        promoted: false,
        server_thread: is_jack(id),
        clock: ClockWatch::new(plan.rate),
        pace: Box::new(RealPace { t0: Instant::now() }),
        clockless: w.clockless.clone(),
    };
    let errors = ErrorPath {
        counters: w.counters.clone(),
        control: w.control.clone(),
        discontinuity,
        direction: w.direction,
        owner: w.owner.clone(),
        build: build_no,
    };
    let config = cpal::StreamConfig {
        channels: plan.channels,
        sample_rate: plan.rate,
        buffer_size: cpal::BufferSize::Fixed(plan.period),
    };
    match plan.format {
        cpal::SampleFormat::I32 => build::<i32>(device, w.direction, &config, cb, errors),
        cpal::SampleFormat::I16 => build::<i16>(device, w.direction, &config, cb, errors),
        _ => build::<f32>(device, w.direction, &config, cb, errors),
    }
}

/// What an open of `plan` on device `id` grants. The thread's class is settled by the stream's first call, which
/// comes later: until then it is [`RoleReport::Pending`].
fn grant_of(id: &DeviceId, direction: Direction, plan: &Plan) -> Granted {
    let format = match plan.format {
        cpal::SampleFormat::I32 => SampleFormat::I32,
        cpal::SampleFormat::I16 => SampleFormat::I16,
        _ => SampleFormat::F32,
    };
    let mut granted = Granted::new(
        id.clone(),
        direction,
        plan.rate,
        plan.period,
        plan.channels,
        format,
    );
    granted.fallback = plan.fallback.clone();
    granted.role = RoleReport::Pending;
    granted.device_time = true;
    granted.latency.buffer_frames = Some(plan.period);
    granted
}

/// One stream's device, on the stream's owner thread: the cpal stream it runs on now, and the steps
/// [`recreate_or_break`] takes to open it again. Nothing here is reached from the callback.
struct Device {
    remake: Remake,
    /// This thread's own cpal host, made when the device is first looked up again.
    host: Option<cpal::Host>,
    wiring: Wiring,
    stopped: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    /// The cpal stream that runs now.
    stream: Option<cpal::Stream>,
    /// The cpal stream opened again and not started yet, with what it was negotiated to.
    next: Option<(cpal::Stream, Plan)>,
    /// The device the last open was on, started or not.
    on: DeviceId,
    plan: Plan,
    /// Counts the cpal streams built, so an error from one already replaced is told apart.
    build: u64,
    paused: bool,
    /// The runner of an ended stream, kept until the close.
    parked: Option<Runner>,
    /// A new cpal stream was started: the owner's stall watch starts over.
    restarted: bool,
    /// The stream follows the default and is opened by id ([`CpalHost::default_moves_by_itself`]).
    by_id: bool,
    /// An error ends a stream here ([`CpalHost::errors_end_streams`]).
    errors_end: bool,
    /// When such a stream was started again with the grant it already had, the latest times.
    same_again: Vec<Instant>,
    /// It is opened on the default handle after all.
    on_handle: bool,
    /// When such a stream last wrote a device's rate again, and which device's.
    wrote: Option<(DeviceId, Instant)>,
}

impl Device {
    /// cpal paused a stream opened by id because it was told of a new rate, and the rate is the one the stream has: it is
    /// started again as it is. cpal sets the device's format at every open, and if that made such a notice, opening
    /// again would go on for ever. (`--cfg mutant_cpal_same_rate_reopened` opens again: the same-rate test fails.)
    ///
    /// Where the error ended the stream, there is nothing to start: after a change of the format at the same rate it would
    /// stay silent, and then be held as lost. (`--cfg mutant_cpal_dead_stream_goes_on` starts it: the test of a new format
    /// under a stream that is to be held fails.)
    fn goes_on(&mut self) -> bool {
        let dead = self.errors_end && !cfg!(mutant_cpal_dead_stream_goes_on);
        if !self.by_id || dead || cfg!(mutant_cpal_same_rate_reopened) {
            return false;
        }
        let (id, direction) = (DeviceChoice::Id(self.on.clone()), self.wiring.direction);
        let same = self
            .host()
            .and_then(|h| find(h, &id, direction, false).ok())
            .and_then(|d| Offer::of(&d, direction).ok())
            .is_some_and(|o| o.current_rate == self.plan.rate);
        if !same || (!self.paused && self.starts_too_often()) {
            return false;
        }
        match &self.stream {
            Some(stream) if !self.paused => stream.play().is_ok(),
            stream => stream.is_some(),
        }
    }

    /// A stream opened by id starts once more with the grant it has. True at the third time within [`SAME_WITHIN`]: this
    /// device does not keep a stream opened by id, so from now on it is opened on the default handle, whatever the reason
    /// is. (`--cfg mutant_cpal_same_grant_for_ever` never says so: the endless-start test fails.)
    fn starts_too_often(&mut self) -> bool {
        self.same_again.retain(|at| at.elapsed() < SAME_WITHIN);
        self.same_again.push(Instant::now());
        if self.same_again.len() < SAME_AT_MOST || cfg!(mutant_cpal_same_grant_for_ever) {
            return false;
        }
        self.by_id = false;
        self.on_handle = true;
        true
    }

    fn host(&mut self) -> Option<&cpal::Host> {
        if self.host.is_none() {
            self.host = (self.remake)();
        }
        self.host.as_ref()
    }

    /// The system default for this stream's direction, now. `None` when this thread has no host to ask.
    fn default_now(&mut self) -> Option<Option<DeviceId>> {
        let direction = self.wiring.direction;
        self.host().map(|h| default_id(h, direction))
    }

    fn runner_from_slot(&self) -> Option<Runner> {
        self.wiring
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

impl Reopen for Device {
    fn stop(&mut self) -> Option<Runner> {
        if self.closing.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return None;
        }
        // Dropping a cpal stream returns only after its call in flight, and can block for ever inside the system's
        // audio library on a device that died. A stream must never look alive while it is stuck there: past
        // `CLOSE_WAIT` it is ended as lost, from a thread that is not stuck.
        let (done, waited) = mpsc::sync_channel::<()>(1);
        let (control, id) = (self.wiring.control.clone(), self.on.clone());
        let watchdog = std::thread::Builder::new()
            .name("aethergate-cpal-stop".into())
            .spawn(move || {
                if waited.recv_timeout(CLOSE_WAIT) == Err(mpsc::RecvTimeoutError::Timeout) {
                    control.break_grant(Event::Lost(id));
                }
            });
        drop(self.stream.take());
        let _ = done.send(());
        if let Ok(w) = watchdog {
            let _ = w.join();
        }
        // The callback gave the runner back as it was dropped (or never took it).
        let runner = self.runner_from_slot();
        if self.stopped.load(Ordering::Acquire) {
            self.parked = runner;
            return None;
        }
        if runner.is_none() {
            // A host that drops its callback later than its stream: nothing can be opened again without the runner.
            self.wiring
                .control
                .break_grant(Event::Lost(self.on.clone()));
        }
        runner
    }

    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError> {
        self.next = None;
        let direction = self.wiring.direction;
        if self.host.is_none() {
            self.host = (self.remake)();
        }
        let Some(host) = self.host.as_ref() else {
            return Err(backend(
                "this cpal host cannot be made again on the stream's thread (CpalHost::from_factory gives one that can)",
            ));
        };
        let device = find(host, &req.device, direction, self.by_id)?;
        let id = id_of(&device).ok_or_else(|| backend("a device without an id"))?;
        let offer = Offer::of(&device, direction)?;
        let mut plan = negotiate(req, &offer)?;
        if self.by_id && plan.rate != offer.current_rate {
            // Two apps that each want their own rate would change it back and forth for ever.
            // (`--cfg mutant_cpal_rate_war` writes every time: the rate-war test fails.)
            let again = self
                .wrote
                .as_ref()
                .is_some_and(|(on, at)| *on == id && at.elapsed() < WRITES_AGAIN);
            if again && !cfg!(mutant_cpal_rate_war) {
                let mut takes = req.clone();
                takes.configure = Configure::ReadOnly;
                let wanted = plan.rate;
                plan = negotiate(&takes, &offer)?;
                let why = format!(
                    "another app changed the device's rate again, so {} Hz is taken and not {wanted} Hz",
                    plan.rate
                );
                plan.also(why);
            } else {
                self.wrote = Some((id.clone(), Instant::now()));
            }
        }
        if self.by_id && id == self.on && plan == self.plan && self.starts_too_often() {
            return self.open(req);
        }
        if self.on_handle {
            plan.also(ON_HANDLE.into());
        }
        self.build += 1;
        let stream = build_for(&device, &id, &plan, &self.wiring, self.build)?;
        let granted = grant_of(&id, direction, &plan);
        self.on = id;
        self.next = Some((stream, plan));
        Ok(granted)
    }

    fn discard(&mut self) {
        self.next = None;
    }

    fn start(&mut self, runner: Runner) {
        *self
            .wiring
            .slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(runner);
        let Some((stream, plan)) = self.next.take() else {
            return;
        };
        // A stream the app has paused stays paused on its new device; `resume` starts it.
        // (`--cfg mutant_cpal_reopen_unpauses` starts it: tests/recreate.rs's paused test fails.)
        let started = if self.paused && !cfg!(mutant_cpal_reopen_unpauses) {
            let _ = stream.pause();
            Ok(())
        } else {
            stream.play()
        };
        self.plan = plan;
        self.stream = Some(stream);
        self.restarted = true;
        if started.is_err() {
            self.wiring
                .control
                .break_grant(Event::Lost(self.on.clone()));
        }
    }

    fn park(&mut self, runner: Runner) {
        self.parked = Some(runner);
    }

    fn standing(&mut self) -> Standing {
        let (id, direction) = (self.on.clone(), self.wiring.direction);
        match self.host() {
            Some(host) => standing_of(host, &id, direction),
            None => Standing::Gone,
        }
    }
}

/// The owner thread of the stream opened last, for the unit test that reports a broken stream on a real device.
#[cfg(test)]
static LAST_OWNER: Mutex<Option<mpsc::Sender<Ask>>> = Mutex::new(None);

/// What the stream's handle asks of the owner thread.
enum Ask {
    /// Pause or resume, and answer.
    Pause {
        pause: bool,
        done: mpsc::SyncSender<Result<(), HostError>>,
    },
    /// The cpal stream of build `build` ended with an error. `lost`: the error says the device is gone; otherwise the
    /// owner asks the system whether the device is still there.
    Broke {
        /// The device is gone, whatever the device list says.
        lost: bool,
        /// The build the error came from: an error from a stream already replaced is dropped.
        build: u64,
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
        let remake = self.remake.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let thread = std::thread::Builder::new()
            .name("aethergate-cpal-watch".into())
            .spawn(move || {
                let Some(host) = remake() else {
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
        let device = find(&self.host, device, direction, false).map_err(host_error)?;
        let offer = Offer::of(&device, direction).map_err(host_error)?;
        let plan = negotiate(&OpenRequest::new(direction), &offer).map_err(host_error)?;
        Ok(DeviceSettings::new(plan.rate, plan.period, plan.channels))
    }

    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        // A stream that follows the system default looks at it itself, as often as a device watch does: cpal has no notice
        // of a moved default that leaves the stream alone.
        let follows = matches!(req.on_change, OnChange::Recreate { .. })
            && req.device == DeviceChoice::Default;
        let holds = matches!(
            req.on_change,
            OnChange::Recreate {
                after_lost_default: AfterLoss::Hold
            }
        );
        let by_id = follows && holds && self.moves_by_itself && req.direction == Direction::Output;
        let errors_end = self.errors_end;
        let device = find(&self.host, &req.device, req.direction, by_id)?;
        let id = id_of(&device).ok_or_else(|| backend("a device without an id"))?;
        let plan = negotiate(req, &Offer::of(&device, req.direction)?)?;
        let mut granted = grant_of(&id, req.direction, &plan);
        let runner = Runner::new(process, &granted, self.events.lock().unwrap().clone());
        let (counters, stopped, poisoned) =
            (runner.counters(), runner.stopped(), runner.poisoned());
        let (ended, current, held) = (runner.ended(), runner.current(), runner.held());
        let control = runner.control();
        let closing = Arc::new(AtomicBool::new(false));
        let (role_tx, role_rx) = mpsc::sync_channel::<RoleReport>(1);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<Option<RoleReport>, OpenError>>(1);
        let (ask_tx, ask_rx) = mpsc::channel::<Ask>();
        let (closed_tx, closed_rx) = mpsc::sync_channel::<()>(1);
        #[cfg(test)]
        {
            *LAST_OWNER.lock().unwrap_or_else(PoisonError::into_inner) = Some(ask_tx.clone());
        }
        let queue = Arc::new(AtomicU32::new(0));
        let wiring = Wiring {
            counters: counters.clone(),
            control: control.clone(),
            slot: Arc::new(Mutex::new(None)),
            direction: req.direction,
            role: req.role,
            role_tx,
            clockless: Arc::new(AtomicBool::new(false)),
            was_paused: Arc::new(AtomicBool::new(false)),
            queue: queue.clone(),
            owner: ask_tx.clone(),
        };
        let notice_sink = self.events.lock().unwrap().clone();
        let (remake, req2) = (self.remake.clone(), req.clone());
        let (ended_flag, closing2) = (stopped.clone(), closing.clone());
        let owner = std::thread::Builder::new()
            .name("aethergate-cpal-stream".into())
            .spawn(move || {
                let req = req2;
                let stream = match build_for(&device, &id, &plan, &wiring, 0) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // The runner waits in the slot; the stream's first call takes it.
                *wiring.slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(runner);
                if let Err(e) = stream.play() {
                    let _ = ready_tx.send(Err(backend(e.to_string())));
                    return;
                }
                // The first call settles the thread's class; the open waits for it, a little.
                let _ = ready_tx.send(Ok(role_rx.recv_timeout(FIRST_CALL_WAIT).ok()));
                let (control, calls, clockless, was_paused) = (
                    wiring.control.clone(),
                    wiring.counters.clone(),
                    wiring.clockless.clone(),
                    wiring.was_paused.clone(),
                );
                let direction = wiring.direction;
                let look_every = if by_id {
                    FOLLOW_INTERVAL
                } else {
                    WATCH_INTERVAL
                };
                let mut default_seen = Some(id.clone());
                let mut looked = Instant::now();
                let mut stall = Stall::new(plan.rate, plan.period);
                let device = Mutex::new(Device {
                    remake,
                    host: None,
                    wiring,
                    stopped: ended_flag.clone(),
                    closing: closing2.clone(),
                    stream: Some(stream),
                    next: None,
                    on: id,
                    plan,
                    build: 0,
                    paused: false,
                    parked: None,
                    restarted: false,
                    by_id,
                    errors_end,
                    same_again: Vec::new(),
                    on_handle: false,
                    wrote: None,
                });
                let dev = || device.lock().unwrap_or_else(PoisonError::into_inner);
                // Whether the device, no longer the default, leaves the list within `LEAVES_WITHIN`. A device that is
                // pulled out leaves the list and hands on the default in no fixed order, and a stream that is to be
                // held after a loss must not play from the speakers because the default moved first. Only such a stream
                // waits. (`--cfg mutant_cpal_moves_at_once` never waits: the late-unplug test fails.)
                let leaves_late = || {
                    let since = Instant::now();
                    loop {
                        match dev().standing() {
                            Standing::Gone => return true,
                            Standing::Default => return false,
                            Standing::Other => {}
                        }
                        if !holds
                            || cfg!(mutant_cpal_moves_at_once)
                            || since.elapsed() >= LEAVES_WITHIN
                            || closing2.load(Ordering::Acquire)
                        {
                            return false;
                        }
                        std::thread::sleep(OWNER_STEP);
                    }
                };
                // A device that went away before the system named the next default: opening again now would find nothing and
                // end the stream. (`--cfg mutant_cpal_default_not_awaited` does not wait: the late-default test fails.)
                let awaits_default = |event: &Event| {
                    let Event::Lost(old) = event else { return };
                    let since = Instant::now();
                    while follows
                        && !cfg!(mutant_cpal_default_not_awaited)
                        && since.elapsed() < HANDS_ON_WITHIN
                        && !closing2.load(Ordering::Acquire)
                    {
                        let mut d = dev();
                        let named = d.default_now().flatten();
                        // Lost and still there: a device that stopped calling. It can be opened again at once.
                        if named.as_ref().is_some_and(|n| n != old)
                            || d.standing() != Standing::Gone
                        {
                            return;
                        }
                        drop(d);
                        std::thread::sleep(OWNER_STEP);
                    }
                };
                // Until `close` (or the handle's drop): then the cpal stream is dropped here, which returns only after
                // its callback in flight. Meanwhile this thread is the stream's control thread: it pauses and resumes
                // the device, decides what a broken stream becomes, follows the default, finds a device that stopped
                // calling, and posts what the callback cannot (its sink is not realtime-safe).
                loop {
                    match ask_rx.recv_timeout(OWNER_STEP) {
                        Ok(Ask::Pause { pause, done }) => {
                            let mut d = dev();
                            let result = if pause == d.paused {
                                Ok(())
                            } else {
                                match &d.stream {
                                    Some(stream) => {
                                        set_paused(stream, &control, &was_paused, pause)
                                    }
                                    None => {
                                        control.set_paused(pause);
                                        Ok(())
                                    }
                                }
                            };
                            if result.is_ok() {
                                d.paused = pause;
                            }
                            let _ = done.send(result);
                            continue;
                        }
                        Ok(Ask::Broke { lost, build }) => {
                            // The cpal stream is dead. Still listed: its settings changed under it, so it is opened
                            // again. Gone: lost. Read from the system now, never from an earlier notice.
                            let event = {
                                let leaves = follows && !lost && leaves_late();
                                let mut d = dev();
                                // `--cfg mutant_cpal_stale_error_kept` acts on a report from a stream already
                                // replaced: tests/recreate.rs's two-errors test fails.
                                if build != d.build && !cfg!(mutant_cpal_stale_error_kept) {
                                    continue;
                                }
                                let id = d.on.clone();
                                // `--cfg mutant_cpal_broke_always_lost` never asks: a rate change reads as a loss.
                                let standing = d.standing();
                                if lost
                                    || leaves
                                    || cfg!(mutant_cpal_broke_always_lost)
                                    || standing == Standing::Gone
                                {
                                    Event::Lost(id)
                                } else if follows
                                    && standing == Standing::Other
                                    && !cfg!(mutant_cpal_moved_default_is_reset)
                                {
                                    // A stream on the default handle ends when the default moves away from a device
                                    // that is still there: the move, which a following stream follows.
                                    // (`--cfg mutant_cpal_moved_default_is_reset`: the default-move test fails.)
                                    Event::DefaultChanged { direction }
                                } else if d.goes_on() {
                                    continue;
                                } else {
                                    Event::ResetRequest(id)
                                }
                            };
                            awaits_default(&event);
                            recreate_or_break(&control, &device, &req, event);
                        }
                        Ok(Ask::Close) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if closing2.load(Ordering::Acquire) {
                        break;
                    }
                    if follows
                        && looked.elapsed() >= look_every
                        && !ended_flag.load(Ordering::Acquire)
                    {
                        looked = Instant::now();
                        let now = dev().default_now();
                        if let Some(now) = now {
                            // While the system names no default, a device that is still there plays on.
                            let nowhere = now.is_none() && dev().standing() != Standing::Gone;
                            if now != default_seen && !nowhere {
                                let old = dev().on.clone();
                                let event = match leaves_late() {
                                    true => Event::Lost(old),
                                    false => Event::DefaultChanged { direction },
                                };
                                awaits_default(&event);
                                recreate_or_break(&control, &device, &req, event);
                            }
                            default_seen = now;
                        }
                    }
                    // The class of a thread that made its first call after its grant was reported.
                    while let Ok(role) = role_rx.try_recv() {
                        control.settle_role(role);
                    }
                    let (paused, id) = {
                        let mut d = dev();
                        if std::mem::take(&mut d.restarted) {
                            stall = Stall::new(d.plan.rate, d.plan.period);
                        }
                        (d.paused, d.on.clone())
                    };
                    let now = calls.read();
                    if stall.step(Instant::now(), now.callbacks + now.primes, paused) {
                        let lost = Event::Lost(id.clone());
                        awaits_default(&lost);
                        recreate_or_break(&control, &device, &req, lost);
                    }
                    if clockless.swap(false, Ordering::AcqRel)
                        && let Some(sink) = &notice_sink
                    {
                        sink.post(Event::Changed {
                            id,
                            what: Change::Other(CLOCKLESS_NOTICE.into()),
                        });
                    }
                }
                let mut d = device.into_inner().unwrap_or_else(PoisonError::into_inner);
                d.next = None;
                // Returns after the call in flight; the callback hands its runner back as it goes.
                drop(d.stream.take());
                drop(d.runner_from_slot());
                drop(d.parked.take());
                let _ = closed_tx.send(());
            })
            .map_err(|e| backend(e.to_string()))?;
        let role = match ready_rx.recv() {
            Ok(Ok(role)) => role,
            Ok(Err(e)) => {
                let _ = owner.join();
                return Err(e);
            }
            Err(_) => {
                let _ = owner.join();
                return Err(backend("the stream's owner thread ended"));
            }
        };
        // No first call within the wait: the class stays pending, and the owner thread announces it when it is known.
        if let Some(role) = role {
            granted.role = role.clone();
            current.lock().unwrap_or_else(PoisonError::into_inner).role = role;
        }
        Ok(Stream::new(granted, counters, stopped.clone(), poisoned, {
            let ask_tx = ask_tx.clone();
            move || {
                // From here on every call writes silence, so a device that never lets go cannot reach the app.
                stopped.store(true, Ordering::Release);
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
        .regranting(current, held)
        .measuring_queue(queue)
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
        let (owner, asked) = mpsc::channel();
        let e = ErrorPath {
            counters: runner.counters(),
            control: runner.control(),
            discontinuity: Arc::new(AtomicBool::new(false)),
            direction: Direction::Output,
            owner,
            build: 7,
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
        // A stream cpal ended goes to the owner thread, with the build it came from. The owner asks the system
        // whether the device is still there and decides (tests/recreate.rs).
        for kind in [
            cpal::ErrorKind::DeviceNotAvailable,
            cpal::ErrorKind::StreamInvalidated,
        ] {
            e.on(kind);
            assert!(
                matches!(
                    asked.try_recv(),
                    Ok(Ask::Broke {
                        lost: false,
                        build: 7
                    })
                ),
                "{kind:?}"
            );
        }
        assert!(
            !runner.stopped().load(Ordering::Acquire),
            "the error path decides nothing"
        );
        assert!(rx.try_recv().is_err());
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
            let (owner, asked) = mpsc::channel();
            ErrorPath {
                counters: runner.counters(),
                control: runner.control(),
                discontinuity: Arc::new(AtomicBool::new(false)),
                direction: Direction::Input,
                owner,
                build: 0,
            }
            .on(kind);
            // Reported to the owner thread as a lost device, whatever the device list says.
            assert_eq!(
                matches!(asked.try_recv(), Ok(Ask::Broke { lost: true, .. })),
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

    /// Opt-in, real device: what the stream's owner thread does when cpal reports the stream ended while its device
    /// is still there (a rate or format change in the system's settings). The real default output is stopped, looked
    /// up and negotiated again, opened and started, behind the same `Stream` and `Process`. Nothing is changed in the
    /// system: the report is posted by the test. Prints how long the stream was without calls and how many
    /// allocations the whole process made meanwhile (none of them in a call: the guarded allocator would abort).
    #[test]
    #[ignore = "opens the real default output (silence)"]
    #[allow(clippy::print_stdout)] // the numbers are the point of an opt-in run
    fn the_real_output_is_opened_again() {
        use std::sync::atomic::AtomicU64;
        struct Count {
            calls: Arc<AtomicU64>,
            first_flags: Arc<AtomicU64>,
            armed: bool,
        }
        impl Process for Count {
            fn prepare(&mut self, _: &Granted) {
                self.armed = true;
            }
            fn process(&mut self, io: &mut Io<'_>) {
                if std::mem::take(&mut self.armed) {
                    self.first_flags
                        .store(u64::from(io.time.flags), Ordering::SeqCst);
                }
                self.calls.fetch_add(1, Ordering::SeqCst);
                io.output.fill(0.0);
            }
        }
        let wait = |what: &str, f: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(15);
            while !f() {
                assert!(Instant::now() < end, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let host = CpalHost::new();
        let (sink, events) = EventSink::channel(16);
        *host.events.lock().unwrap() = Some(sink);
        let (calls, first_flags) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let mut req = OpenRequest::new(Direction::Output);
        req.on_change = OnChange::Recreate {
            after_lost_default: aethergate::AfterLoss::Continue,
        };
        let stream = host
            .open(
                &req,
                Box::new(Count {
                    calls: calls.clone(),
                    first_flags: first_flags.clone(),
                    armed: false,
                }),
            )
            .unwrap();
        let before = stream.grant();
        wait("the first calls", &|| calls.load(Ordering::SeqCst) >= 50);
        let owner = LAST_OWNER.lock().unwrap().clone().unwrap();
        let (at, allocations, t) = (
            calls.load(Ordering::SeqCst),
            runecraft_rt::alloc_guard::allocation_count(),
            Instant::now(),
        );
        owner
            .send(Ask::Broke {
                lost: false,
                build: 0,
            })
            .unwrap();
        wait("a call on the new grant", &|| {
            stream.grant().generation == 1 && calls.load(Ordering::SeqCst) > at + 1
        });
        let (gap, allocated) = (
            t.elapsed(),
            runecraft_rt::alloc_guard::allocation_count() - allocations,
        );
        let cause = loop {
            match events.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::Regranted { cause, granted, .. }) => {
                    assert_eq!(granted.generation, 1);
                    break *cause;
                }
                Ok(_) => {}
                Err(e) => panic!("no Regranted: {e}"),
            }
        };
        assert_eq!(cause, Event::ResetRequest(before.device.clone()));
        wait("fifty more calls", &|| {
            calls.load(Ordering::SeqCst) >= at + 50
        });
        let after = stream.grant();
        assert_eq!(
            (after.device.clone(), after.rate, after.channels),
            (before.device.clone(), before.rate, before.channels),
            "nothing changed in the system: the same grant again"
        );
        assert_eq!(
            first_flags.load(Ordering::SeqCst),
            u64::from(aethergate::CLOCK_RESET | DISCONTINUITY),
            "the first call on the new grant says the clock started again"
        );
        wait("the role", &|| stream.grant().role != RoleReport::Pending);
        assert!(!stream.is_stopped() && !stream.is_held());
        println!(
            "opened again on {} at {} Hz, period {}: {:.1} ms from the report to the second call on the new grant, \
             {allocated} allocations in the process meanwhile, role {:?}",
            after.device.0,
            after.rate,
            after.period_frames,
            gap.as_secs_f64() * 1e3,
            stream.grant().role
        );
        stream.close();
    }

    /// Opt-in: what one output call costs here (a 256-frame stereo call through the runner, the chunking and the
    /// conversion), for comparing two builds.
    #[test]
    #[ignore = "a measurement"]
    #[allow(clippy::print_stdout)] // the numbers are the point of an opt-in run
    fn callback_cost() {
        let mut cb = ramp_callback(256);
        let mut data = vec![0.0f32; 512];
        cb.output::<f32>(&mut data);
        let mut best = f64::MAX;
        for _ in 0..20 {
            let t = Instant::now();
            for _ in 0..100_000 {
                cb.output::<f32>(std::hint::black_box(&mut data));
            }
            best = best.min(t.elapsed().as_secs_f64() * 1e9 / 100_000.0);
        }
        println!("output call, 256 frames stereo f32: {best:.1} ns (best of 20 rounds of 100,000)");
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
            // As a stream has it: the runner waits in the slot, and the first call takes it and primes its thread.
            runner: None,
            slot: Arc::new(Mutex::new(Some(Runner::new(
                Box::new(Ramp { n: 0 }),
                &g,
                None,
            )))),
            channels: 2,
            rate: 48_000,
            period,
            role: ThreadClass::Normal,
            role_tx,
            primed: false,
            scratch: vec![0.0; period as usize * 2 * SCRATCH_PERIODS],
            device_frame: 0,
            device_ns: None,
            settling: Settling::new(Arc::default()),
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
        // The first call takes the runner from the slot, as in a real stream.
        let runner = Runner::new(Box::new(takes.clone()), &g, None);
        *cb.slot.lock().unwrap() = Some(runner);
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
