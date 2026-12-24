//! Recreating a `RemoteIO` stream when its route changes: which `AVAudioSession` notices start it, the thread that
//! runs it, and the device steps it takes.
//!
//! The order of a recreate, its checks and its events are [`aethergate::runner::recreate_or_break`]'s. This module
//! supplies what is particular to iOS, in three parts:
//!
//! 1. [`action_for`] reads one [`SessionNotice`] and says what it is for the stream: an event that may recreate it,
//!    an interruption, a resume, or nothing.
//! 2. [`Notices`] takes the notices on the OS's own notification thread without blocking it, and one worker thread
//!    runs the recreate.
//! 3. [`open`] runs a stream whose five device steps go through a [`RemoteIo`], the few `AudioUnit` and
//!    `AVAudioSession` calls a binding supplies.
//!
//! Nothing here calls the OS, so every rule in this file runs in a test on any host, over a scripted [`RemoteIo`].
//!
//! An interruption (a phone call, Siri) is not a recreate. The same unit is paused and started again, and the grant
//! holds.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};

use aethergate::runner::{Reopen, Runner, RunnerControl, Standing, recreate_or_break};
use aethergate::{
    CLOCK_RESET, Change, Counters, DISCONTINUITY, DeviceId, Event, EventSink, Granted,
    Interruption, IoTime, OpenError, OpenRequest, Process, Stream,
};
use runecraft_core::scope;

/// Why the route changed: `AVAudioSessionRouteChangeReason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteChangeReason {
    /// The reason is not known (0).
    Unknown,
    /// A device was connected: headphones, a Bluetooth device (1).
    NewDeviceAvailable,
    /// The device in use went away: headphones unplugged, a Bluetooth device out of range (2).
    OldDeviceUnavailable,
    /// The session's category changed (3).
    CategoryChange,
    /// The route was overridden, for example to the speaker (4).
    Override,
    /// The device woke from sleep (6).
    WakeFromSleep,
    /// No route suits the session's category (7).
    NoSuitableRouteForCategory,
    /// The route's configuration changed, for example its channels (8).
    RouteConfigurationChange,
}

impl RouteChangeReason {
    /// The reason for the number in the notification's `AVAudioSessionRouteChangeReasonKey`. A number this crate does
    /// not know is [`RouteChangeReason::Unknown`].
    pub fn from_raw(raw: u64) -> RouteChangeReason {
        match raw {
            1 => RouteChangeReason::NewDeviceAvailable,
            2 => RouteChangeReason::OldDeviceUnavailable,
            3 => RouteChangeReason::CategoryChange,
            4 => RouteChangeReason::Override,
            6 => RouteChangeReason::WakeFromSleep,
            7 => RouteChangeReason::NoSuitableRouteForCategory,
            8 => RouteChangeReason::RouteConfigurationChange,
            _ => RouteChangeReason::Unknown,
        }
    }
}

/// What the session gives on its current route, read when a notice arrives: `sampleRate`, `IOBufferDuration` times
/// the rate (rounded to frames), and `outputNumberOfChannels`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionFormat {
    /// The sample rate.
    pub rate: u32,
    /// The IO buffer, in frames.
    pub period_frames: u32,
    /// The output channel count.
    pub channels: u16,
}

/// One `AVAudioSession` notification, as the binding's observer reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionNotice {
    /// `AVAudioSessionRouteChangeNotification`.
    RouteChanged {
        /// Why.
        reason: RouteChangeReason,
        /// What the session gives now.
        now: SessionFormat,
    },
    /// `AVAudioSessionMediaServicesWereResetNotification`: every audio object the app held is dead.
    MediaServicesReset,
    /// `AVAudioSessionInterruptionNotification`, type began.
    InterruptionBegan,
    /// `AVAudioSessionInterruptionNotification`, type ended.
    InterruptionEnded {
        /// The notification carried `AVAudioSessionInterruptionOptionShouldResume`.
        should_resume: bool,
    },
}

/// What a [`SessionNotice`] is for one stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// The grant may have broken: hand this event to the recreate sequence, which recreates or ends the stream as
    /// the stream's `OnChange` says.
    Regrant(Event),
    /// The OS paused the stream. The grant holds.
    Interrupt(Interruption),
    /// The OS let the stream run again.
    Resume,
    /// Nothing for this stream.
    Nothing,
}

/// What `notice` is for a stream running on `granted`.
///
/// - The device in use went away, no route suits the category, or media services were reset: the stream's device is
///   lost ([`Event::Lost`]). An iOS stream is on the default route, so a `Recreate` stream opens again on the new
///   route.
/// - Any other route change is compared with the grant. A different rate, channel count or buffer is an
///   [`Event::Changed`] (the first that differs, in that order). The same format is nothing: the unit plays on.
/// - An interruption is never a recreate.
pub fn action_for(notice: &SessionNotice, granted: &Granted) -> Action {
    let id = granted.device.clone();
    match notice {
        SessionNotice::MediaServicesReset => Action::Regrant(Event::Lost(id)),
        SessionNotice::RouteChanged {
            reason:
                RouteChangeReason::OldDeviceUnavailable | RouteChangeReason::NoSuitableRouteForCategory,
            ..
        } => Action::Regrant(Event::Lost(id)),
        SessionNotice::RouteChanged { now, .. } => {
            let what = if now.rate != granted.rate {
                Change::Rate(now.rate)
            } else if now.channels != granted.channels {
                Change::Channels(now.channels)
            } else if now.period_frames != granted.period_frames {
                Change::Period(now.period_frames)
            } else {
                return Action::Nothing;
            };
            Action::Regrant(Event::Changed { id, what })
        }
        SessionNotice::InterruptionBegan => Action::Interrupt(Interruption::Session),
        SessionNotice::InterruptionEnded {
            should_resume: true,
        } => Action::Resume,
        SessionNotice::InterruptionEnded {
            should_resume: false,
        } => Action::Nothing,
    }
}

/// The `AudioUnit` and `AVAudioSession` calls a recreate needs. A binding implements this over the OS, and a test
/// over a script. Every method is called from the stream's worker thread or its opening and closing thread, never
/// from the render callback.
pub trait RemoteIo: Send {
    /// Configure and activate the session, then make a unit for its current route and initialise it, without
    /// starting it: `AVAudioSession.setCategory` and `setActive(true)`, `AudioComponentInstanceNew`, the client
    /// format (interleaved 32-bit float), `AudioUnitInitialize`. Returns what the route really grants, read back
    /// from the unit's `kAudioUnitProperty_StreamFormat` and the session's `IOBufferDuration`, never a value kept
    /// from an earlier open. After a media services reset the session's settings are gone, which is why they are
    /// set here each time.
    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError>;
    /// Start the unit [`RemoteIo::open`] made: set its render callback to call [`Render::render`] on `render`, then
    /// `AudioOutputUnitStart`. `render` belongs to this start: a unit never calls one it got at an earlier start.
    fn start(&mut self, render: Render) -> Result<(), OpenError>;
    /// `AudioOutputUnitStop` on the running unit. Nothing when no unit runs.
    fn stop(&mut self);
    /// Start the stopped unit again after an interruption, on the same grant: `setActive(true)`, then
    /// `AudioOutputUnitStart`.
    fn resume(&mut self) -> Result<(), OpenError>;
    /// `AudioUnitUninitialize` and `AudioComponentInstanceDispose` on the unit, started or not. Nothing when there
    /// is none. Errors are ignored: after a media services reset the unit is dead already.
    fn dispose(&mut self);
    /// The stream was closed: its unit is disposed and no method is called again. The binding removes its
    /// notification observers here and lets the session rest.
    fn closed(&mut self) {}
}

struct Voice {
    runner: Runner,
    counters: Arc<Counters>,
    channels: usize,
    /// The start this runner was put in for.
    generation: u32,
    /// The device frame the next call should start at.
    next: Option<u64>,
}

#[derive(Default)]
struct Held {
    voice: Option<Voice>,
    /// One more at each start.
    generation: u32,
}

/// Where the render callback finds the stream's runner. The worker thread takes the runner out for a recreate and
/// puts it back for the next start.
///
/// The slot is empty while a recreate runs and after the stream closes.
struct RenderSlot {
    /// Taken by whichever side is inside `held`: one render call, or `take` / `put`.
    busy: AtomicBool,
    /// Calls that did not belong to the running start ([`Opened::stale_calls`]).
    stale: Arc<AtomicU64>,
    /// The unit is starting again after a stop on purpose ([`Render::restart`]).
    restart: AtomicBool,
    held: UnsafeCell<Held>,
}

// SAFETY: `held` is touched only between taking `busy` and releasing it, so by one thread at a time. `Runner` is
// `Send`.
unsafe impl Sync for RenderSlot {}

impl std::fmt::Debug for RenderSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderSlot").finish_non_exhaustive()
    }
}

/// Releases `busy` when the side that took it leaves, also on an unwind.
struct Busy<'a>(&'a AtomicBool);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// What one started unit's render callback calls. Each start gets its own, so a call that arrives late from a unit
/// that was stopped or replaced is told apart: it is given silence and counted, and never reaches the stream's
/// `Process`.
#[derive(Clone, Debug)]
pub struct Render {
    slot: Arc<RenderSlot>,
    generation: u32,
}

impl Render {
    /// The render callback's body: fill `output` (interleaved, whole frames) for the call that starts at
    /// `sample_time` (the timestamp's `mSampleTime`, when it is valid) and `host_ns` (its `mHostTime` in
    /// nanoseconds). Realtime-safe: no lock, no allocation, no wait.
    ///
    /// Silence when this start is not the running one, or while the worker thread is inside the slot. The first
    /// call on a thread primes it and is silent.
    pub fn render(&self, output: &mut [f32], sample_time: Option<f64>, host_ns: u64) {
        let slot = &*self.slot;
        if slot.busy.swap(true, Ordering::Acquire) {
            output.fill(0.0);
            return;
        }
        let _busy = Busy(&slot.busy);
        // SAFETY: `busy` is held.
        let held = unsafe { &mut *slot.held.get() };
        match &mut held.voice {
            Some(voice) if voice.generation == self.generation => {
                if slot.restart.load(Ordering::Relaxed)
                    && slot.restart.swap(false, Ordering::AcqRel)
                {
                    voice.next = None;
                }
                voice.render(output, sample_time, host_ns);
            }
            _ => {
                output.fill(0.0);
                slot.stale.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

impl Render {
    /// The binding is about to start a unit it stopped on purpose (a pause, an interruption's end). The device's
    /// clock went on meanwhile: the next call's time is a new start, not a jump, so it carries no
    /// [`DISCONTINUITY`]. Nothing when the unit has made no call yet.
    pub fn restart(&self) {
        self.slot.restart.store(true, Ordering::Release);
    }
}

#[cfg(test)]
impl Render {
    /// A render over `runner` with no stream around it.
    pub(crate) fn alone(runner: Runner, channels: usize) -> Render {
        Arc::new(RenderSlot::new(Arc::default())).put(runner, channels)
    }
}

impl RenderSlot {
    fn new(stale: Arc<AtomicU64>) -> RenderSlot {
        RenderSlot {
            busy: AtomicBool::new(false),
            stale,
            restart: AtomicBool::new(false),
            held: UnsafeCell::new(Held::default()),
        }
    }

    /// Wait out a call in flight, then run `f` on the slot's content.
    fn with<T>(&self, f: impl FnOnce(&mut Held) -> T) -> T {
        while self.busy.swap(true, Ordering::Acquire) {
            std::thread::yield_now();
        }
        let _busy = Busy(&self.busy);
        // SAFETY: `busy` is held.
        f(unsafe { &mut *self.held.get() })
    }

    /// Take the runner out. Returns once no call is in flight. A call that starts later finds the slot empty.
    fn take(&self) -> Option<Runner> {
        self.with(|held| held.voice.take().map(|v| v.runner))
    }

    /// Put `runner` in for a unit that is about to start, with `channels` interleaved channels per frame. Returns
    /// what that unit's render callback calls.
    fn put(self: &Arc<Self>, runner: Runner, channels: usize) -> Render {
        let generation = self.with(|held| {
            held.generation = held.generation.wrapping_add(1);
            held.voice = Some(Voice {
                counters: runner.counters(),
                runner,
                channels: channels.max(1),
                generation: held.generation,
                next: None,
            });
            held.generation
        });
        Render {
            slot: self.clone(),
            generation,
        }
    }
}

impl Voice {
    fn render(&mut self, output: &mut [f32], sample_time: Option<f64>, host_ns: u64) {
        // Checked outside the realtime scope, which the runner enters inside `run`.
        if !scope::thread_primed() {
            self.runner.prime(output);
            return;
        }
        let frames = output.len() / self.channels;
        // A buffer that is not whole frames: what is left over is silence.
        output[frames * self.channels..].fill(0.0);
        let expected = self.next;
        let start = sample_time.map_or(expected.unwrap_or(0), |t| t.max(0.0) as u64);
        self.next = Some(start + frames as u64);
        let flags = match expected {
            Some(e) if start > e => {
                // iOS has no notice for it: the device's clock went on past the frames it was given.
                if !cfg!(mutant_ios_gap_uncounted) {
                    Counters::bump(&self.counters.starved);
                }
                DISCONTINUITY
            }
            Some(e) if start < e => CLOCK_RESET,
            _ => 0,
        };
        let whole = &mut output[..frames * self.channels];
        self.runner
            .run(frames, whole, &[], IoTime::new(start, host_ns, flags));
    }
}

/// The device steps of one iOS stream, for [`recreate_or_break`], and its interruption state.
struct IosReopen<U: RemoteIo> {
    unit: U,
    slot: Arc<RenderSlot>,
    control: RunnerControl,
    /// The stream ended (its grant broke and was not recreated).
    stopped: Arc<AtomicBool>,
    /// Set before the calls start again after an interruption, so the gap is not counted late.
    rested: Arc<AtomicBool>,
    /// The device and channel count of the last successful open.
    device: DeviceId,
    channels: usize,
    /// The runner of a stream that could not be recreated, kept until close.
    parked: Option<Runner>,
    /// Between an interruption's beginning and its end.
    interrupted: bool,
    /// A change that arrived during the interruption. It waits for the resume, because the session cannot be
    /// activated before then.
    pending: Option<Event>,
    closing: bool,
}

impl<U: RemoteIo> IosReopen<U> {
    fn over(&self) -> bool {
        self.closing || self.stopped.load(Ordering::Acquire)
    }

    /// Keep `event` for the resume. A lost device stays kept over a later change of format.
    fn keep(&mut self, event: Event) {
        let lost = |e: &Event| matches!(e, Event::Lost(_));
        if lost(&event) || !self.pending.as_ref().is_some_and(lost) {
            self.pending = Some(event);
        }
    }

    /// The interruption is over and the calls have started again: tell the runner, unless the stream ended.
    fn resumed(&mut self) {
        if !std::mem::take(&mut self.interrupted) {
            return;
        }
        self.pending = None;
        if self.over() {
            return;
        }
        self.rested.store(true, Ordering::Release);
        self.control.resume(self.device.clone());
    }

    /// Stop the unit, drop the runner (and with it the `Process`), and dispose of the unit.
    fn close(&mut self) {
        self.closing = true;
        self.unit.stop();
        drop(self.slot.take());
        drop(self.parked.take());
        self.unit.dispose();
        self.unit.closed();
    }
}

impl<U: RemoteIo> Reopen for IosReopen<U> {
    fn stop(&mut self) -> Option<Runner> {
        if self.over() {
            return None;
        }
        self.unit.stop();
        // `AudioOutputUnitStop` may return while the last render call still runs: `take` waits it out.
        self.slot.take()
    }

    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError> {
        // The stopped unit, or an open this sequence discarded, belongs to the old route.
        self.unit.dispose();
        let granted = self.unit.open(req)?;
        self.device = granted.device.clone();
        self.channels = usize::from(granted.channels);
        Ok(granted)
    }

    fn discard(&mut self) {
        self.unit.dispose();
    }

    fn start(&mut self, runner: Runner) {
        let render = self.slot.put(runner, self.channels);
        if self.unit.start(render).is_err() {
            // The runner stays in the slot, silent, until close.
            self.control.break_grant(Event::Lost(self.device.clone()));
        }
    }

    fn park(&mut self, runner: Runner) {
        self.parked = Some(runner);
    }

    fn standing(&mut self) -> Standing {
        // The unit follows the route: the OS moves the stream itself and says so with a route change.
        Standing::Default
    }
}

enum Work {
    Regrant {
        event: Event,
        /// Media services were reset: recreate now, also during an interruption (which the reset ended).
        reset: bool,
    },
    Interrupt(Interruption),
    /// The OS ended the interruption and said to go on.
    Resume,
    /// The listener asked to play ([`Notices::play`]).
    Play,
}

/// Where the binding's notification observer posts each [`SessionNotice`]. `Clone + Send`: one per observer.
///
/// [`Notices::post`] never blocks the thread that calls it, which is often the app's main thread: it reads the
/// notice, and either hands it to a recreate that is already running or queues it for the stream's worker thread.
#[derive(Clone, Debug)]
pub struct Notices {
    tx: mpsc::Sender<Work>,
    control: RunnerControl,
    current: Arc<Mutex<Granted>>,
}

impl Notices {
    /// Report one notification. Call it on the thread the notification arrives on. Not for the render callback.
    ///
    /// After an interruption that ended without `should_resume`, the stream stays interrupted until the listener
    /// asks to play ([`Notices::play`]).
    pub fn post(&self, notice: &SessionNotice) {
        let granted = lock(&self.current).clone();
        let work = match action_for(notice, &granted) {
            Action::Nothing => {
                if let SessionNotice::RouteChanged { now, .. } = notice {
                    // The grant compared with is the one a running recreate is replacing, so "the same" proves
                    // nothing: that recreate opens once more for the route as it is now. Kept only while one runs.
                    self.control.defer(Event::Changed {
                        id: granted.device,
                        what: Change::Rate(now.rate),
                    });
                }
                return;
            }
            Action::Interrupt(why) => Work::Interrupt(why),
            Action::Resume => Work::Resume,
            // A recreate that is running takes the event at its next look, by the runner's rule (the latest
            // wins). Otherwise the worker starts one.
            Action::Regrant(event) => {
                if self.control.defer(event.clone()) {
                    return;
                }
                Work::Regrant {
                    event,
                    reset: matches!(notice, SessionNotice::MediaServicesReset),
                }
            }
        };
        // The worker is gone only when the stream closed.
        let _ = self.tx.send(work);
    }

    /// The listener asked to play. On an interrupted stream this ends the interruption as the OS's own "ended, and
    /// resume" does: the unit starts and [`Event::Resumed`] is posted. Nothing when the stream is not interrupted.
    /// A binding calls it from its `Stream::resume`, after it has taken the session back, so that a refusal there
    /// reaches the caller. It is its own request, not a forged notice: what the OS ended and what the app ended
    /// stay apart.
    pub fn play(&self) {
        let _ = self.tx.send(Work::Play);
    }
}

/// A stream opened over a [`RemoteIo`], and where its notices go.
#[derive(Debug)]
pub struct Opened {
    /// The stream.
    pub stream: Stream,
    /// Where the binding's notification observer posts.
    pub notices: Notices,
    /// The stream's runner control, for a binding that offers `Stream::pause`: it calls
    /// [`RunnerControl::set_paused`] around stopping and starting its unit.
    pub control: RunnerControl,
    /// Render calls that did not belong to the running start (a late call from a unit that was stopped, replaced
    /// or closed). Each was given silence.
    pub stale_calls: Arc<AtomicU64>,
}

/// Open an output stream over `unit` for `req` and start it. The binding's `Host::open` calls this with its real
/// unit, then registers its notification observers to post to [`Opened::notices`].
///
/// The stream reports its current grant, its hold, its interruption state and why it ended. Closing it stops the
/// unit and drops `process`. The worker thread ends when the stream is closed and every [`Notices`] is dropped.
pub fn open<U: RemoteIo + 'static>(
    mut unit: U,
    req: &OpenRequest,
    process: Box<dyn Process>,
    events: Option<EventSink>,
) -> Result<Opened, OpenError> {
    let granted = unit.open(req)?;
    let runner = Runner::new(process, &granted, events);
    // One control for the stream: its clones share the recreate's state.
    let control = runner.control();
    let (counters, stopped, poisoned) = (runner.counters(), runner.stopped(), runner.poisoned());
    let (ended, interrupted) = (runner.ended(), runner.interrupted());
    let (current, held) = (runner.current(), runner.held());

    let stale_calls = Arc::new(AtomicU64::new(0));
    let slot = Arc::new(RenderSlot::new(stale_calls.clone()));
    let render = slot.put(runner, usize::from(granted.channels));
    if let Err(e) = unit.start(render) {
        drop(slot.take());
        unit.dispose();
        return Err(e);
    }
    let reopen = Arc::new(Mutex::new(IosReopen {
        unit,
        slot,
        control: control.clone(),
        stopped: stopped.clone(),
        rested: held.1.clone(),
        device: granted.device.clone(),
        channels: usize::from(granted.channels),
        parked: None,
        interrupted: false,
        pending: None,
        closing: false,
    }));

    let (tx, rx) = mpsc::channel();
    let worker = Worker {
        control: control.clone(),
        reopen: reopen.clone(),
        req: req.clone(),
    };
    std::thread::Builder::new()
        .name("aethergate-ios-notices".into())
        .spawn(move || {
            for work in rx {
                worker.run(work);
            }
        })
        .map_err(|e| {
            lock(&reopen).close();
            OpenError::Backend {
                code: 0,
                text: e.to_string(),
            }
        })?;
    let notices = Notices {
        tx,
        control: control.clone(),
        current: current.clone(),
    };
    let stream = Stream::new(granted, counters, stopped, poisoned, move || {
        // A recreate in flight finishes first (it holds the lock). One that starts later finds the stream closing
        // and does nothing.
        lock(&reopen).close();
    })
    .reporting_end(ended)
    .watching_interruption(interrupted)
    .regranting(current, held);
    Ok(Opened {
        stream,
        notices,
        control,
        stale_calls,
    })
}

/// The stream's worker thread: one piece of work at a time, in the order the notices arrived.
struct Worker<U: RemoteIo> {
    control: RunnerControl,
    reopen: Arc<Mutex<IosReopen<U>>>,
    req: OpenRequest,
}

impl<U: RemoteIo> Worker<U> {
    fn run(&self, work: Work) {
        match work {
            Work::Regrant { event, reset } => {
                {
                    let mut r = lock(&self.reopen);
                    if r.interrupted && !reset {
                        r.keep(event);
                        return;
                    }
                }
                self.recreate(event);
            }
            Work::Interrupt(why) => {
                let mut r = lock(&self.reopen);
                if r.over() || r.interrupted {
                    return;
                }
                // iOS has stopped the unit already. Stopping it here too makes the resume one rule.
                r.unit.stop();
                r.interrupted = true;
                self.control.interrupt(r.device.clone(), why);
            }
            Work::Resume | Work::Play => {
                let event = {
                    let mut r = lock(&self.reopen);
                    if r.over() || !r.interrupted {
                        return;
                    }
                    match r.pending.take() {
                        Some(event) => event,
                        None => {
                            // The unit was stopped on purpose: its next call is no skip of the clock.
                            r.slot.restart.store(true, Ordering::Release);
                            match r.unit.resume() {
                                Ok(()) => {
                                    r.resumed();
                                    return;
                                }
                                // The unit did not survive the interruption: its device is lost.
                                Err(_) => Event::Lost(r.device.clone()),
                            }
                        }
                    }
                };
                self.recreate(event);
            }
        }
    }

    /// Recreate or end the stream for `event`, then end an interruption it ran under.
    fn recreate(&self, event: Event) {
        recreate_or_break(&self.control, &*self.reopen, &self.req, event);
        lock(&self.reopen).resumed();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
