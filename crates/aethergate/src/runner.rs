//! The callback contract, written once for every backend: a backend's thread calls [`Runner::run`] with the frames
//! the device wants, and the runner keeps the promises of the trait.
//! - Calls of at most `max_frames_per_call` frames (an oversized delivery is split).
//! - `process` and nothing else inside the realtime scopes (`RealtimeScope`, the allocation guard; `FzScope`).
//! - A panic in `process` is caught here: that call's output is zeroed, `panics` is counted, and the stream is
//!   poisoned: every later call writes silence and never re-enters `process`. Under runecraft-rt's allocation guard
//!   (`GuardedAlloc`) the panic machinery's own allocations (the payload box, the hook's formatting) happen inside the
//!   realtime scope and would abort the process before the catch: an application with the guard installed calls
//!   [`install_realtime_panic_hook`] once at start-up, or its own hook calls
//!   `runecraft_core::scope::leave_realtime_for_unwind` first. A panic whose message is formatted (`panic!("{x}")`,
//!   and std's own: an index out of bounds, `unwrap` on `None` or `Err`) builds that message before any hook runs; the
//!   guard lets a panicking thread allocate, so that passes too, and the hook covers the payload's free at the catch.
//!   The guard is a debug and test allocator: a release build without it is unaffected.
//! - A broken grant ([`RunnerControl::break_grant`]): the stream stopped, the event posted without blocking; every
//!   later call is silence.
//! - An interruption ([`RunnerControl::interrupt`] until [`RunnerControl::resume`]): silence and no `process` call,
//!   the grant kept.
//! - A recreate ([`recreate_or_break`], for a stream opened with [`crate::OnChange::Recreate`]): the one sequence
//!   every backend runs when a grant breaks on a device it can still reach. Stop the old calls, open again with the
//!   same request, `prepare` the same `Process` with the new grant, post [`Event::Regranted`], start again; the first
//!   call carries `CLOCK_RESET | DISCONTINUITY`. Anything that fails ends the stream as a broken grant does, with
//!   the original event. A backend supplies only the device steps ([`Reopen`]). The same sequence moves a stream
//!   opened on the system default when that default moves ([`Reopen::standing`]).
//! - A hold ([`crate::AfterLoss::Hold`]): after a lost default device, silence and no `process` call until the app
//!   calls [`crate::Stream::release_hold`].
//!
//! The runner is the callback thread's (`run` takes `&mut`); everything another thread does to the stream goes
//! through its [`RunnerControl`] (atomics plus a non-blocking post), so no lock is shared with the callback.
//! - `late`: a call starting more than 2 periods after the previous one (on the monotonic time).
//!
//! `run` allocates nothing and takes no lock; the only shared state is atomics.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use runecraft_core::fpu::FzScope;
use runecraft_core::scope::RealtimeScope;

use crate::{
    AfterLoss, CLOCK_RESET, Change, Counters, DISCONTINUITY, DeviceChoice, Event, EventSink,
    Granted, Io, IoTime, OnChange, OpenError, OpenRequest, Process,
};

/// Installs, once per process, a panic hook that first ends the panicking thread's realtime scope for the unwind
/// (`runecraft_core::scope::leave_realtime_for_unwind`; nothing on a thread outside one) and then runs the hook
/// that was installed before. Under the allocation guard this is what lets a panic in `process` reach the runner's
/// catch, poisoning the stream, instead of aborting the process. Idempotent; call it before opening a stream.
///
/// A panic whose message is formatted (`panic!("{x}")`, and std's own: an index out of bounds, `unwrap` on `None` or
/// `Err`) builds that message before any hook runs; the guard lets a panicking thread allocate, so it reaches the catch
/// too (tests/panic_under_guard.rs). The guard is a debug and test allocator: a release build without it is unaffected.
pub fn install_realtime_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // `--cfg mutant_hook_stays_realtime` (never in a normal build) skips it: tests/panic_under_guard.rs
            // then dies in the guard.
            if !cfg!(mutant_hook_stays_realtime) {
                runecraft_core::scope::leave_realtime_for_unwind();
            }
            previous(info);
        }));
    });
}

/// The shared callback machinery of one stream.
pub struct Runner {
    process: Box<dyn Process>,
    channels: usize,
    max_frames: usize,
    period_ns: u64,
    /// Frames a second, never 0.
    rate: u64,
    last_start_ns: Option<u64>,
    counters: Arc<Counters>,
    stopped: Arc<AtomicBool>,
    poisoned: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    /// Set by a pause: the gap before the next call is not a late call.
    rested: Arc<AtomicBool>,
    events: Option<EventSink>,
    /// Why the grant broke, recorded before the stream stops ([`crate::Stream::ended_by`]). Never touched by `run`.
    ended: Arc<Mutex<Option<Event>>>,
    /// Held after a lost default device ([`crate::AfterLoss::Hold`]): silence until the app releases it.
    held: Arc<AtomicBool>,
    /// The grant the runner runs on ([`crate::Stream::grant`]). Written by [`Runner::regrant`], never read by `run`.
    current: Arc<Mutex<Granted>>,
    /// The next call into `process` carries `CLOCK_RESET | DISCONTINUITY` (set by a regrant).
    reset_next: bool,
}

impl Runner {
    /// A runner over `process` for what was `granted`; `prepare` is called here, on the opening thread.
    pub fn new(
        mut process: Box<dyn Process>,
        granted: &Granted,
        events: Option<EventSink>,
    ) -> Runner {
        process.prepare(granted);
        let rate = u64::from(granted.rate.max(1));
        Runner {
            process,
            channels: usize::from(granted.channels),
            max_frames: granted.max_frames_per_call as usize,
            period_ns: u64::from(granted.period_frames) * 1_000_000_000 / rate,
            rate,
            last_start_ns: None,
            counters: Arc::new(Counters::default()),
            stopped: Arc::new(AtomicBool::new(false)),
            ended: Arc::new(Mutex::new(None)),
            poisoned: Arc::new(AtomicBool::new(false)),
            interrupted: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            rested: Arc::new(AtomicBool::new(false)),
            events,
            held: Arc::new(AtomicBool::new(false)),
            current: Arc::new(Mutex::new(granted.clone())),
            reset_next: false,
        }
    }

    /// The current grant, to hand to the [`crate::Stream`] ([`crate::Stream::regranting`]).
    pub fn current(&self) -> Arc<Mutex<Granted>> {
        self.current.clone()
    }

    /// From now on a call counts as late if it starts more than two periods of `frames` after the one before. For a host
    /// that does not say its period at the open, such as a browser, where it is found from the calls. The grant is not
    /// changed, and the process is not told.
    pub fn set_late_period(&mut self, frames: u32) {
        self.period_ns = u64::from(frames) * 1_000_000_000 / self.rate;
    }

    /// The hold flag and the rested flag, to hand to the [`crate::Stream`] ([`crate::Stream::regranting`]).
    pub fn held(&self) -> (Arc<AtomicBool>, Arc<AtomicBool>) {
        (self.held.clone(), self.rested.clone())
    }

    /// Prepare the same `Process` for a new grant, off the callback thread, while no call is in flight (the backend
    /// stopped the old calls; [`recreate_or_break`] is the only caller). False when `prepare` panicked: the caller
    /// ends the stream. The next call into `process` carries `CLOCK_RESET | DISCONTINUITY` and the gap before it is
    /// not counted late.
    pub fn regrant(&mut self, granted: &Granted) -> bool {
        let process = &mut self.process;
        if catch_unwind(AssertUnwindSafe(|| process.prepare(granted))).is_err() {
            return false;
        }
        let rate = u64::from(granted.rate.max(1));
        self.channels = usize::from(granted.channels);
        self.max_frames = granted.max_frames_per_call as usize;
        self.period_ns = u64::from(granted.period_frames) * 1_000_000_000 / rate;
        self.rate = rate;
        self.last_start_ns = None;
        // `--cfg mutant_regrant_no_clock_reset` drops the flags: the recreate test fails.
        self.reset_next = !cfg!(mutant_regrant_no_clock_reset);
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = granted.clone();
        Counters::bump(&self.counters.regrants);
        true
    }

    fn generation(&self) -> u32 {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
    }

    /// The counters, to hand to the [`crate::Stream`].
    pub fn counters(&self) -> Arc<Counters> {
        self.counters.clone()
    }

    /// The stopped flag, to hand to the [`crate::Stream`].
    pub fn stopped(&self) -> Arc<AtomicBool> {
        self.stopped.clone()
    }

    /// Why the grant broke, to hand to the [`crate::Stream`] ([`crate::Stream::reporting_end`]).
    pub fn ended(&self) -> Arc<Mutex<Option<Event>>> {
        self.ended.clone()
    }

    /// The poisoned flag, to hand to the [`crate::Stream`].
    pub fn poisoned(&self) -> Arc<AtomicBool> {
        self.poisoned.clone()
    }

    /// Prime the calling thread before its first real call: silence written, no `process`.
    pub fn prime(&mut self, output: &mut [f32]) {
        // The thread-locals the callback reads are touched here, outside the realtime scopes, so their first use
        // (a lazily registered destructor) never allocates inside one.
        runecraft_core::scope::prime_thread();
        output.fill(0.0);
        Counters::bump(&self.counters.primes);
    }

    /// One wake: `frames` frames into `output` (interleaved, `frames × channels`) from `input`, at `time`.
    pub fn run(&mut self, frames: usize, output: &mut [f32], input: &[f32], time: IoTime) {
        Counters::bump(&self.counters.callbacks);
        if self.rested.swap(false, Ordering::AcqRel) {
            self.last_start_ns = None;
        }
        if let Some(prev) = self.last_start_ns
            && time.host_ns > prev
            && time.host_ns - prev > 2 * self.period_ns
        {
            Counters::bump(&self.counters.late);
        }
        self.last_start_ns = Some(time.host_ns);
        debug_assert!(
            output.is_empty() || output.len() >= frames * self.channels,
            "an output of {} samples for {frames} frames of {} channels",
            output.len(),
            self.channels
        );
        let out_len = (frames * self.channels).min(output.len());
        let in_len = (frames * self.channels).min(input.len());
        if in_len > 0 {
            let silent = &self.counters.input_silent_frames;
            if input[..in_len].iter().all(|s| *s == 0.0) {
                Counters::bump_by(silent, frames as u64);
            } else {
                silent.store(0, Ordering::Relaxed);
            }
        }
        // `--cfg mutant_runner_interrupt_still_calls` ignores the interruption: the contract's interruption test fails.
        let interrupted =
            self.interrupted.load(Ordering::Acquire) && !cfg!(mutant_runner_interrupt_still_calls);
        if self.stopped.load(Ordering::Acquire)
            || self.poisoned.load(Ordering::Acquire)
            || self.paused.load(Ordering::Acquire)
            || self.held.load(Ordering::Acquire)
            || interrupted
        {
            output[..out_len].fill(0.0);
            return;
        }
        let step = if cfg!(mutant_runner_no_split) {
            frames.max(1)
        } else {
            self.max_frames.max(1)
        };
        if frames > step {
            Counters::bump(&self.counters.splits);
        }
        let flags = if std::mem::take(&mut self.reset_next) {
            time.flags | CLOCK_RESET | DISCONTINUITY
        } else {
            time.flags
        };
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(step);
            let (o0, o1) = (
                (done * self.channels).min(out_len),
                ((done + n) * self.channels).min(out_len),
            );
            let (i0, i1) = (
                (done * self.channels).min(in_len),
                ((done + n) * self.channels).min(in_len),
            );
            let mut io = Io {
                frames: n,
                channels: self.channels,
                output: &mut output[o0..o1],
                input: &input[i0..i1],
                time: IoTime {
                    device_frame: time.device_frame + done as u64,
                    host_ns: time.host_ns,
                    // `--cfg mutant_runner_split_one_time` gives every part the first part's: the split test fails.
                    device_ns: time.device_ns.map(|ns| {
                        let before = if cfg!(mutant_runner_split_one_time) {
                            0
                        } else {
                            done as u64
                        };
                        ns + before * 1_000_000_000 / self.rate
                    }),
                    // Told once, with the first part of a split call.
                    lost_frames: if done == 0 { time.lost_frames } else { 0 },
                    flags,
                },
            };
            let process = &mut self.process;
            let ok = {
                let _rt = RealtimeScope::enter();
                let _fz = FzScope::enter();
                // No crash log: the realtime boundary; a panic is counted and poisons the stream (both readable).
                catch_unwind(AssertUnwindSafe(|| process.process(&mut io))).is_ok()
            };
            if !ok {
                // Poisoned first, counted last: whoever sees the panic counted sees the flag and a zeroed block.
                if cfg!(mutant_runner_count_first) {
                    self.counters.panics.fetch_add(1, Ordering::Release);
                }
                if !cfg!(mutant_runner_no_poison) {
                    self.poisoned.store(true, Ordering::Release);
                }
                output[o0..out_len].fill(0.0);
                if !cfg!(mutant_runner_count_first) {
                    self.counters.panics.fetch_add(1, Ordering::Release);
                }
                return;
            }
            done += n;
        }
        Counters::bump_by(&self.counters.frames, frames as u64);
    }

    /// The thread-safe handle the backend's notifier and error threads use to stop, interrupt or resume this stream
    /// and post its events, while the callback thread alone holds the runner (`run`, `&mut`). No lock is shared with
    /// the callback: the handle's state is atomics, and `run` reads them.
    pub fn control(&self) -> RunnerControl {
        RunnerControl {
            stopped: self.stopped.clone(),
            interrupted: self.interrupted.clone(),
            paused: self.paused.clone(),
            rested: self.rested.clone(),
            events: self.events.clone(),
            ended: self.ended.clone(),
            held: self.held.clone(),
            counters: self.counters.clone(),
            recreating: Arc::new(AtomicBool::new(false)),
            deferred: Arc::new(Mutex::new(None)),
            current: self.current.clone(),
        }
    }

    /// Whether the stream is interrupted now (read by [`crate::Stream::is_interrupted`]).
    pub fn interrupted(&self) -> Arc<AtomicBool> {
        self.interrupted.clone()
    }
}

/// [`Runner::control`]: stop, interrupt and resume a stream and post its events from any thread but the callback's.
/// `Clone + Send + Sync`; every call is a store and a non-blocking post. Posting is not realtime-safe
/// ([`EventSink`]), so these are for a notifier, error or control thread, never the callback; the callback sees the
/// effect at its next `run` (silence, `process` not entered).
#[derive(Clone, Debug)]
pub struct RunnerControl {
    stopped: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    rested: Arc<AtomicBool>,
    events: Option<EventSink>,
    ended: Arc<Mutex<Option<Event>>>,
    held: Arc<AtomicBool>,
    counters: Arc<Counters>,
    /// A recreate is running ([`recreate_or_break`]); a change that arrives meanwhile waits in `deferred`.
    recreating: Arc<AtomicBool>,
    /// The latest change that arrived during a recreate (latest wins).
    deferred: Arc<Mutex<Option<Event>>>,
    /// The stream's grant now (the device a moved default is measured against).
    current: Arc<Mutex<Granted>>,
}

impl RunnerControl {
    /// A change that arrives while a recreate runs: kept, the latest wins, for the running recreate to take. False
    /// (nothing kept) when no recreate is running; the caller then starts one ([`recreate_or_break`]) on a thread
    /// that may block. Call it on the thread the OS's notices arrive on, never on the audio thread: it takes a lock,
    /// held only while the event is stored.
    pub fn defer(&self, event: Event) -> bool {
        if !self.recreating.load(Ordering::Acquire) {
            return false;
        }
        self.keep(event);
        true
    }

    fn take_deferred(&self) -> Option<Event> {
        self.deferred
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Keep `event` for the running recreate. The latest wins, except that a default move replaces nothing: any
    /// kept change already opens the device again, and an open follows the default.
    fn keep(&self, event: Event) {
        let mut kept = self.deferred.lock().unwrap_or_else(PoisonError::into_inner);
        // `--cfg mutant_default_move_replaces_kept` lets it replace a kept change: the kept-rate test fails.
        let replaces = !matches!(event, Event::DefaultChanged { .. })
            || cfg!(mutant_default_move_replaces_kept);
        if kept.is_none() || replaces {
            *kept = Some(event);
        }
    }

    /// The class the stream's thread got, known only after a grant that said [`crate::RoleReport::Pending`] (the
    /// thread's first call comes after the grant): written into the stream's current grant and announced once, as
    /// [`Event::Changed`] with [`Change::Role`]. Nothing when the current grant does not say pending, so a late
    /// report for an earlier grant changes nothing. For a backend's control thread, never its callback.
    pub fn settle_role(&self, role: crate::RoleReport) {
        let id = {
            let mut g = self.current.lock().unwrap_or_else(PoisonError::into_inner);
            // `--cfg mutant_role_announced_twice` announces every report: the announced-once test fails.
            if g.role != crate::RoleReport::Pending && !cfg!(mutant_role_announced_twice) {
                return;
            }
            g.role = role.clone();
            g.device.clone()
        };
        self.notify(Event::Changed {
            id,
            what: Change::Role(role),
        });
    }

    /// The device the stream runs on now.
    fn device(&self) -> crate::DeviceId {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .device
            .clone()
    }

    /// Post `event` without blocking and without stopping the stream.
    pub fn notify(&self, event: Event) {
        if let Some(e) = &self.events {
            e.post(event);
        }
    }

    /// The grant broke (a new rate, fewer channels, a lost device): the stream stops, so every later call writes
    /// silence and `process` is not entered again, and `event` is posted without blocking (a full channel sets the
    /// sticky resync). The first cause is recorded before the stream stops, so a stream found stopped already says
    /// why ([`crate::Stream::ended_by`]), whether or not the event was delivered.
    pub fn break_grant(&self, event: Event) {
        if !cfg!(mutant_runner_end_unrecorded) {
            let mut ended = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
            if ended.is_none() {
                *ended = Some(event.clone());
            }
        }
        if !cfg!(mutant_runner_break_not_stopped) {
            self.stopped.store(true, Ordering::Release);
        }
        self.notify(event);
    }

    /// The app paused the stream, or resumed it ([`crate::Stream::pause`]). While paused, every call writes silence and
    /// `process` is not entered. The backend also stops and starts the device.
    pub fn set_paused(&self, paused: bool) {
        self.rested.store(true, Ordering::Release);
        self.paused.store(paused, Ordering::Release);
    }

    /// The OS paused the stream on `id`: until [`RunnerControl::resume`], every call writes silence and `process` is
    /// not entered; the grant holds (nothing is stopped). Posts [`Event::Interrupted`].
    pub fn interrupt(&self, id: crate::DeviceId, why: crate::Interruption) {
        self.interrupted.store(true, Ordering::Release);
        self.notify(Event::Interrupted { id, why });
    }

    /// The interrupted stream on `id` runs again on the same grant. Posts [`Event::Resumed`].
    pub fn resume(&self, id: crate::DeviceId) {
        self.interrupted.store(false, Ordering::Release);
        self.notify(Event::Resumed(id));
    }
}

/// The device steps of one stream that [`recreate_or_break`] runs in its one order. A backend implements this for
/// its stream's device; the order, the checks and the events are the runner's, never a backend's.
pub trait Reopen {
    /// Stop the device's calls and return once none is in flight and none can start; hand back the runner (`None`
    /// when the stream is closing: nothing is recreated).
    fn stop(&mut self) -> Option<Runner>;
    /// Open the device for `req` again, without starting it: what it grants. Never on the callback thread (some OSes
    /// deadlock closing a stream from its own callback).
    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError>;
    /// Close what [`Reopen::open`] opened, unstarted (a newer change came first, or `prepare` failed).
    fn discard(&mut self);
    /// Start the calls on what [`Reopen::open`] opened, with this runner.
    fn start(&mut self, runner: Runner);
    /// Keep the runner of an ended stream (its calls are silence) until the stream closes, where its `Process` is
    /// dropped.
    fn park(&mut self, runner: Runner);
    /// Where the device this stream has open (the one [`Reopen::open`] opened last, started or not) stands now.
    /// Asked when the system default moved; the answer decides whether the stream moves, and how. Read it from the
    /// OS at the call, never from a notice received earlier: the notices of one unplugged device arrive in no fixed
    /// order. A backend that cannot tell answers [`Standing::Gone`], the safe reading: the stream is then treated as
    /// after a loss, so nothing starts on a speaker by mistake.
    fn standing(&mut self) -> Standing;
}

/// [`Reopen::standing`]: a stream's device, against the system default for the stream's direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// It is the default: the stream already follows it. Also the answer where the OS moves the stream itself.
    Default,
    /// It is still there and is no longer the default.
    Other,
    /// It went away. Also the answer of a backend that cannot tell.
    Gone,
}

/// The most opens one recreate makes when newer changes keep arriving; past it the stream ends with the original
/// event.
pub const MAX_RECREATE_OPENS: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Break,
    Recreate {
        hold: bool,
    },
    /// The event is not about this stream: nothing stops and nothing is posted.
    Leave,
}

/// Break, recreate or leave: [`crate::OnChange`]'s rule, in one place.
fn plan(req: &OpenRequest, event: &Event) -> Plan {
    if let Event::DefaultChanged { direction } = event {
        // A stream set to the system default follows it; a stream on a chosen device stays there. The old device
        // is still reachable, so the move alone never ends a stream and never holds one ([`ask`] reads the case
        // where it is not). Each `--cfg mutant_default_move_*` below fails the runner's default-move test.
        let follows = matches!(req.on_change, OnChange::Recreate { .. })
            && (req.device == DeviceChoice::Default || cfg!(mutant_default_move_by_id))
            && (*direction == req.direction || cfg!(mutant_default_move_any_direction));
        return match follows {
            true => Plan::Recreate {
                hold: cfg!(mutant_default_move_holds),
            },
            false if cfg!(mutant_default_move_breaks) => Plan::Break,
            false => Plan::Leave,
        };
    }
    let after = match req.on_change {
        OnChange::Recreate { after_lost_default } => after_lost_default,
        // `--cfg mutant_recreate_under_stop` recreates a `Stop` stream: the Stop test fails.
        OnChange::Stop if cfg!(mutant_recreate_under_stop) => AfterLoss::Continue,
        _ => return Plan::Break,
    };
    match event {
        Event::Changed {
            what: Change::Rate(_) | Change::Period(_) | Change::Channels(_),
            ..
        }
        | Event::ResetRequest(_) => Plan::Recreate { hold: false },
        Event::Lost(_) if req.device == DeviceChoice::Default => Plan::Recreate {
            // `--cfg mutant_hold_ignored` plays on the new default at once: the hold test fails.
            hold: after == AfterLoss::Hold && !cfg!(mutant_hold_ignored),
        },
        _ => Plan::Break,
    }
}

/// What a change asks of a stream, once the device has been asked where it stands.
enum Ask {
    /// Nothing: the stream is not touched and nothing is posted.
    Nothing,
    /// The stream ends with this event.
    End(Event),
    /// The stream is opened again, then held or not; `cause` is what [`Event::Regranted`] reports.
    Reopen { hold: bool, cause: Event },
}

/// What `event` asks of the stream opened with `req`, running on the device `on` that `r` has open: [`plan`]'s
/// rule, with a default move measured against the device ([`Reopen::standing`]):
/// - the device is the default: nothing (the second notice of one move; Windows posts one per role);
/// - the device is still there: the stream moves to the new default and plays on, whatever `after_lost_default`
///   says;
/// - the device went away: its loss moved the default and this notice came first, so it is read as
///   [`Event::Lost`] and `after_lost_default` decides. Taking headphones off must not start the speaker,
///   whichever notice the OS posts first.
fn ask<R: Reopen + ?Sized>(
    r: &mut R,
    req: &OpenRequest,
    event: Event,
    on: &crate::DeviceId,
) -> Ask {
    let event = match plan(req, &event) {
        Plan::Break => return Ask::End(event),
        Plan::Leave => return Ask::Nothing,
        Plan::Recreate { hold } if !matches!(event, Event::DefaultChanged { .. }) => {
            return Ask::Reopen { hold, cause: event };
        }
        Plan::Recreate { hold } => match r.standing() {
            // `--cfg mutant_default_move_twice` moves again for every notice: the two-notice test fails.
            Standing::Default if !cfg!(mutant_default_move_twice) => return Ask::Nothing,
            // `--cfg mutant_default_move_before_loss_plays` plays on: the notice-before-loss test fails.
            Standing::Gone if !cfg!(mutant_default_move_before_loss_plays) => {
                Event::Lost(on.clone())
            }
            _ => return Ask::Reopen { hold, cause: event },
        },
    };
    match plan(req, &event) {
        Plan::Recreate { hold } => Ask::Reopen { hold, cause: event },
        _ => Ask::End(event),
    }
}

/// A grant broke on `control`'s stream (opened with `req`) with `event`, or the system default moved: end the
/// stream, recreate it behind the same [`crate::Stream`] and `Process`, or leave it, as `req.on_change` says. Called
/// from a backend's notifier, error or control thread, never its callback. Blocks while it recreates (it stops and
/// opens a device).
///
/// A backend reports [`Event::DefaultChanged`] here for each of its streams when the OS says the default moved, and
/// [`Event::Lost`] only for the device a stream has open. The host's watch posts the move to the app as before; a
/// stream posts only what happened to it.
///
/// The sequence, the same for every backend:
/// 1. A `Stop` stream, or an event `Recreate` does not cover, breaks the grant ([`RunnerControl::break_grant`]),
///    as before. A default move breaks nothing: a stream that does not follow it (`Stop`, a device chosen by id,
///    the other direction) is left alone, and so is a stream already on the new default.
/// 2. A change that arrives while a recreate runs is kept (the latest wins; a default move replaces nothing kept)
///    for the running recreate, and this call returns.
/// 3. Stop the old calls ([`Reopen::stop`]); open again with the same request ([`Reopen::open`]). If a newer change
///    arrived meanwhile, discard that open and open again for the latest state, at most [`MAX_RECREATE_OPENS`] opens
///    (each discard counted, `recreates_coalesced`). A newer change `Recreate` does not cover ends the stream with
///    that change. A default move the open already followed discards nothing.
/// 4. [`Runner::regrant`] (`prepare` with the new grant, `generation` one more). A refused open, too many opens or a
///    `prepare` that panics ends the stream with the original event: never a silent downgrade.
/// 5. After a lost default device under [`AfterLoss::Hold`], hold the stream (no `process` call until the app
///    releases it). A default that moved while the old device is still there never holds.
/// 6. Post [`Event::Regranted`] (not awaited), then start the calls.
/// 7. A change that arrived after the last look runs this again, by the same rule.
pub fn recreate_or_break<R: Reopen + ?Sized>(
    control: &RunnerControl,
    reopen: &Mutex<R>,
    req: &OpenRequest,
    event: Event,
) {
    match plan(req, &event) {
        Plan::Break => return control.break_grant(event),
        Plan::Leave => return,
        Plan::Recreate { .. } => {}
    }
    if control.recreating.swap(true, Ordering::AcqRel) {
        control.keep(event);
        return;
    }
    let mut r = reopen.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut hold, original) = match ask(&mut *r, req, event, &control.device()) {
        Ask::Reopen { hold, cause } => (hold, cause),
        // Before anything is stopped: the device keeps its calls.
        Ask::Nothing => {
            drop(r);
            return settle(control, reopen, req);
        }
        Ask::End(event) => {
            control.break_grant(event);
            control.take_deferred();
            control.recreating.store(false, Ordering::Release);
            return;
        }
    };
    let Some(mut runner) = r.stop() else {
        control.recreating.store(false, Ordering::Release);
        return;
    };
    let mut cause = original.clone();
    let mut opens = 0;
    let mut granted = loop {
        opens += 1;
        let Ok(granted) = r.open(req) else {
            return end(control, &mut *r, runner, original);
        };
        let Some(newer) = control.take_deferred() else {
            break granted;
        };
        let (h, newer) = match ask(&mut *r, req, newer, &granted.device) {
            // The open just made already stands where the newer notice points.
            Ask::Nothing => break granted,
            Ask::End(newer) => {
                r.discard();
                Counters::bump(&control.counters.recreates_coalesced);
                let event = if opens >= MAX_RECREATE_OPENS {
                    original
                } else {
                    newer
                };
                return end(control, &mut *r, runner, event);
            }
            Ask::Reopen { hold, cause } => (hold, cause),
        };
        r.discard();
        Counters::bump(&control.counters.recreates_coalesced);
        if opens >= MAX_RECREATE_OPENS {
            return end(control, &mut *r, runner, original);
        }
        hold |= h;
        cause = newer;
    };
    granted.generation = runner.generation().wrapping_add(1);
    if !runner.regrant(&granted) {
        r.discard();
        return end(control, &mut *r, runner, original);
    }
    if hold {
        control.held.store(true, Ordering::Release);
    }
    control.notify(Event::Regranted {
        id: granted.device.clone(),
        granted: Box::new(granted),
        cause: Box::new(cause),
    });
    r.start(runner);
    drop(r);
    settle(control, reopen, req);
}

/// The recreate is over (or there was nothing to do): a change that arrived after the last look runs the rule again.
fn settle<R: Reopen + ?Sized>(control: &RunnerControl, reopen: &Mutex<R>, req: &OpenRequest) {
    control.recreating.store(false, Ordering::Release);
    if let Some(late) = control.take_deferred() {
        recreate_or_break(control, reopen, req, late);
    }
}

/// End a recreate that could not finish: the grant broken with `event`, the runner parked until close.
fn end<R: Reopen + ?Sized>(control: &RunnerControl, r: &mut R, runner: Runner, event: Event) {
    control.break_grant(event);
    r.park(runner);
    control.take_deferred();
    control.recreating.store(false, Ordering::Release);
}

impl Counters {
    /// Add `n` to a counter.
    pub fn bump_by(c: &std::sync::atomic::AtomicU64, n: u64) {
        c.fetch_add(n, Ordering::Relaxed);
    }
}

// The control handle crosses to a backend's notifier and error threads.
const _: fn() = || {
    fn send_sync<T: Send + Sync + Clone>() {}
    send_sync::<RunnerControl>();
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DeviceId, Direction, LatencyReport, Mode, RoleReport, SampleFormat};
    use std::sync::Mutex;

    pub(crate) fn granted(max: u32) -> Granted {
        Granted {
            device: DeviceId("t".into()),
            direction: Direction::Output,
            rate: 48_000,
            period_frames: max,
            max_frames_per_call: max,
            channels: 2,
            format: SampleFormat::F32,
            mode: Mode::Shared,
            fallback: None,
            role: RoleReport::Degraded {
                reason: "test".into(),
            },
            rt_join: None,
            latency: LatencyReport::default(),
            server_mediated: None,
            clock_domain: None,
            capture_time: false,
            device_time: false,
            shared_cycle: None,
            generation: 0,
        }
    }

    /// A process that records each call's frame count and fills with 1.0; it panics on call `panic_at`.
    struct Rec {
        calls: Arc<Mutex<Vec<usize>>>,
        panic_at: Option<usize>,
        n: usize,
    }
    impl Process for Rec {
        fn prepare(&mut self, _g: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            self.n += 1;
            if Some(self.n) == self.panic_at {
                panic!("injected");
            }
            // No allocation here: the Vec has room reserved by the test.
            if let Ok(mut c) = self.calls.try_lock() {
                c.push(io.frames);
            }
            io.output.fill(1.0);
        }
    }

    fn rec(panic_at: Option<usize>) -> (Box<dyn Process>, Arc<Mutex<Vec<usize>>>) {
        let calls = Arc::new(Mutex::new(Vec::with_capacity(64)));
        (
            Box::new(Rec {
                calls: calls.clone(),
                panic_at,
                n: 0,
            }),
            calls,
        )
    }

    fn t(ns: u64) -> IoTime {
        IoTime {
            device_frame: 0,
            host_ns: ns,
            device_ns: None,
            lost_frames: 0,
            flags: 0,
        }
    }

    /// Each part of a split delivery carries the time of its own first frame at the device (`--cfg
    /// mutant_runner_split_one_time` fails this); without one it carries none.
    #[test]
    fn a_split_delivery_keeps_each_parts_time_at_the_device() {
        struct Times(std::sync::mpsc::Sender<Option<u64>>);
        impl Process for Times {
            fn prepare(&mut self, _: &Granted) {}
            fn process(&mut self, io: &mut Io<'_>) {
                self.0.send(io.time.device_ns).unwrap();
            }
        }
        let (tx, times) = std::sync::mpsc::channel();
        let g = granted(256);
        let mut r = Runner::new(Box::new(Times(tx)), &g, None);
        r.run(600, &mut [0.0; 1200], &[], t(7).at_device(Some(1_000_000)));
        r.run(256, &mut [0.0; 512], &[], t(8));
        let times: Vec<_> = times.try_iter().collect();
        let part = 256 * 1_000_000_000 / 48_000;
        assert_eq!(
            times,
            [
                Some(1_000_000),
                Some(1_000_000 + part),
                Some(1_000_000 + 2 * part),
                None
            ]
        );
    }

    /// An oversized delivery is split into calls within the grant (`--cfg mutant_runner_no_split` fails this).
    #[test]
    fn an_oversized_delivery_is_split_within_the_grant() {
        let (p, calls) = rec(None);
        let mut r = Runner::new(p, &granted(64), None);
        let mut out = vec![0.0f32; 150 * 2];
        r.run(150, &mut out, &[], t(1));
        assert_eq!(*calls.lock().unwrap(), vec![64, 64, 22]);
        assert!(out.iter().all(|s| *s == 1.0));
        assert_eq!(r.counters().splits.load(Ordering::Relaxed), 1);
        assert_eq!(r.counters().frames.load(Ordering::Relaxed), 150);
    }

    /// Whoever sees a panic counted also sees the stream poisoned: the flag is set before the count
    /// (`--cfg mutant_runner_count_first` fails this). The delivery is large, so zeroing the rest of it takes
    /// milliseconds: with the count first, a watcher sees the count long before the flag.
    #[test]
    fn a_counted_panic_is_already_poisoned() {
        let (p, _calls) = rec(Some(1));
        let mut r = Runner::new(p, &granted(64), None);
        let (counters, poisoned) = (r.counters(), r.poisoned());
        let watching = Arc::new(AtomicBool::new(false));
        let started = watching.clone();
        let watcher = std::thread::spawn(move || {
            started.store(true, Ordering::Release);
            while counters.panics.load(Ordering::Acquire) == 0 {
                std::hint::spin_loop();
            }
            poisoned.load(Ordering::Acquire)
        });
        while !watching.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
        let frames = 1 << 22;
        let mut out = vec![0.5f32; frames * 2];
        r.run(frames, &mut out, &[], t(1));
        assert!(
            watcher.join().unwrap(),
            "the panic was counted before the stream was poisoned"
        );
        assert!(out.iter().all(|s| *s == 0.0), "the delivery is zeroed");
    }

    /// A panic poisons the stream: that call's output is zeroed, and every later call is silence with `process`
    /// never entered (`--cfg mutant_runner_no_poison` fails this).
    #[test]
    fn a_panic_poisons_the_stream() {
        let (p, calls) = rec(Some(2));
        let mut r = Runner::new(p, &granted(64), None);
        let mut out = vec![0.5f32; 64 * 2];
        r.run(64, &mut out, &[], t(1));
        assert!(out.iter().all(|s| *s == 1.0));
        r.run(64, &mut out, &[], t(2));
        assert!(
            out.iter().all(|s| *s == 0.0),
            "the panicking call's output is zeroed"
        );
        assert_eq!(r.counters().panics.load(Ordering::Relaxed), 1);
        assert!(r.poisoned().load(Ordering::Relaxed));
        out.fill(0.5);
        r.run(64, &mut out, &[], t(3));
        assert!(out.iter().all(|s| *s == 0.0), "silence after poisoning");
        assert_eq!(
            calls.lock().unwrap().len(),
            1,
            "process is never entered again"
        );
    }

    /// A broken grant: silence, stopped, the event posted; a full channel sets the sticky resync
    /// (`--cfg mutant_runner_break_not_stopped` fails this).
    #[test]
    fn a_broken_grant_stops_the_stream_and_posts_without_blocking() {
        let (sink, rx) = EventSink::channel(1);
        let (p, calls) = rec(None);
        let mut r = Runner::new(p, &granted(64), Some(sink.clone()));
        let mut out = vec![0.5f32; 64 * 2];
        // From another thread, as a backend's error path does.
        let control = r.control();
        std::thread::spawn(move || control.break_grant(Event::Lost(DeviceId("t".into()))))
            .join()
            .unwrap();
        assert!(r.stopped().load(Ordering::Relaxed));
        assert_eq!(
            *r.ended().lock().unwrap(),
            Some(Event::Lost(DeviceId("t".into()))),
            "the cause is recorded with the stop (`--cfg mutant_runner_end_unrecorded` fails this)"
        );
        // A second break keeps the first cause.
        r.control()
            .break_grant(Event::Lost(DeviceId("again".into())));
        assert_eq!(
            *r.ended().lock().unwrap(),
            Some(Event::Lost(DeviceId("t".into())))
        );
        r.run(64, &mut out, &[], t(1));
        assert!(out.iter().all(|s| *s == 0.0));
        assert!(
            calls.lock().unwrap().is_empty(),
            "process is not entered after the break"
        );
        assert_eq!(rx.try_recv(), Ok(Event::Lost(DeviceId("t".into()))));
        assert!(sink.post(Event::Lost(DeviceId("u".into()))));
        assert!(
            !sink.post(Event::Lost(DeviceId("v".into()))),
            "the channel is full"
        );
        assert!(sink.take_resync(), "a dropped event sets the sticky flag");
        assert!(!sink.take_resync(), "and reading clears it");
    }

    /// `late` is defined in time: a call more than 2 periods after the previous one.
    #[test]
    fn late_is_two_periods_in_time() {
        let (p, _) = rec(None);
        let mut r = Runner::new(p, &granted(480), None); // 10 ms at 48 kHz
        let mut out = vec![0.0f32; 480 * 2];
        r.run(480, &mut out, &[], t(1_000_000_000));
        r.run(480, &mut out, &[], t(1_020_000_000)); // 20 ms: not late
        r.run(480, &mut out, &[], t(1_040_000_001)); // just over 20 ms: late
        assert_eq!(r.counters().late.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_default_move_is_followed_only_on_the_default_under_recreate_in_its_own_direction() {
        // Each of `--cfg mutant_default_move_holds`, `mutant_default_move_any_direction`,
        // `mutant_default_move_by_id` and `mutant_default_move_breaks` fails one line here.
        let moved = Event::DefaultChanged {
            direction: Direction::Output,
        };
        let mut follows = OpenRequest::new(Direction::Output);
        follows.on_change = OnChange::recreate();
        assert_eq!(
            plan(&follows, &moved),
            Plan::Recreate { hold: false },
            "it moves and plays on, also under AfterLoss::Hold"
        );
        let other = Event::DefaultChanged {
            direction: Direction::Input,
        };
        assert_eq!(plan(&follows, &other), Plan::Leave, "the input's default");
        let mut by_id = follows.clone();
        by_id.device = DeviceChoice::Id(DeviceId("t".into()));
        assert_eq!(plan(&by_id, &moved), Plan::Leave, "a chosen device stays");
        let stop = OpenRequest::new(Direction::Output);
        assert_eq!(plan(&stop, &moved), Plan::Leave, "a move ends no stream");
    }

    /// A grant that said its thread's class was pending is corrected and announced once. A second report, or a report
    /// for a grant that never said pending, changes nothing. (`--cfg mutant_role_announced_twice` fails it.)
    #[test]
    fn a_pending_role_is_settled_and_announced_once() {
        let (sink, rx) = EventSink::channel(8);
        let mut g = granted(256);
        g.role = RoleReport::Pending;
        let runner = Runner::new(rec(None).0, &g, Some(sink));
        let control = runner.control();
        let role = RoleReport::Realtime { by: "test".into() };
        control.settle_role(role.clone());
        assert_eq!(runner.current().lock().unwrap().role, role);
        assert_eq!(
            rx.try_recv(),
            Ok(Event::Changed {
                id: DeviceId("t".into()),
                what: Change::Role(role.clone()),
            })
        );
        control.settle_role(RoleReport::Degraded {
            reason: "late".into(),
        });
        assert_eq!(
            runner.current().lock().unwrap().role,
            role,
            "the first report stands"
        );
        assert!(rx.try_recv().is_err(), "announced once");
    }
}
