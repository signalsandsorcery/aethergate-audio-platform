//! An open stream's device: opened, looked after, and opened again when it changes ([`aethergate::OnChange::Recreate`]).
//!
//! One thread looks after a stream, every [`STREAM_CHECK`]. It alone finds a change and it alone opens the device again,
//! so no two changes meet. What a change means is the runner's to decide ([`recreate_or_break`]); here are the steps of
//! the device. The locks are taken in one order: the stream's [`Device`], then the HAL. The HAL is not locked while the
//! app's `prepare` runs.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aethergate::runner::{Reopen, Runner, RunnerControl, Standing, recreate_or_break};
use aethergate::{
    AfterLoss, Change, Counters, DeviceChoice, DeviceId, Direction, Event, Granted, HostError,
    Mode, OnChange, OpenError, OpenRequest, Process, RoleReport, SampleFormat, Stream, Terminal,
    below_floor,
};

use crate::callback::{Callback, SocketGate};
use crate::hal::{self, Hal, HalError, IoProcId, ListenerId, MicrophoneAccess, Notice};
use crate::host::{
    Plan, Shared, Ticker, channels, choose, host_error, joined, latency_report, lock, open_error,
    source, unsupported,
};

/// How often an open stream's device is checked.
const STREAM_CHECK: Duration = Duration::from_millis(100);
/// How long a device may take to report a newly written rate.
const RATE_WAIT: Duration = Duration::from_millis(500);
/// An input that has been called is lost after this long without a call.
const INPUT_STALL: Duration = Duration::from_secs(1);
/// An input that was not called since its start is lost after this long: some wireless devices need many seconds.
const INPUT_START: Duration = Duration::from_secs(30);
/// The most frames passed to the app's buffer at once, when the device's own buffer is smaller.
const MIN_SCRATCH: u32 = 4096;
/// How long a device that is no longer the default is given to go away, before its stream is taken to have been moved
/// and not to have lost it. The system promises no time, so this is a judgement, as is the next.
const LEAVES_WITHIN: Duration = Duration::from_millis(200);
/// How long the system is given to name another default after the default device went away.
const HANDS_ON_WITHIN: Duration = Duration::from_secs(1);
/// How long a device may take to stop, before its stream is ended as lost.
const STOPS_WITHIN: Duration = Duration::from_secs(2);

/// Told once for an output: in [`Granted::fallback`], or later as a [`Change::Other`].
const INPUTS_ON: &str =
    "the device's inputs could not be switched off, so macOS may ask for the microphone";

/// Opens a stream and starts its device.
pub(crate) fn open(
    shared: &Arc<Shared>,
    req: &OpenRequest,
    process: Box<dyn Process>,
) -> Result<Stream, OpenError> {
    let overloads = Arc::new(AtomicU64::new(0));
    let (mut on, granted) = connect(shared, req, None, &overloads)?;
    let sink = lock(&shared.sink).clone();
    // No crash log: a panic of the app's `prepare` goes on to the app, after the device is let go.
    let prepared = catch_unwind(AssertUnwindSafe(|| Runner::new(process, &granted, sink)));
    let runner = match prepared {
        Ok(runner) => runner,
        Err(panic) => {
            on.undo(shared);
            resume_unwind(panic)
        }
    };
    let (counters, stopped) = (runner.counters(), runner.stopped());
    let (poisoned, ended) = (runner.poisoned(), runner.ended());
    let (current, held) = (runner.current(), runner.held());
    let control = runner.control();
    on.callback.give(runner);
    let started = on.start(&mut **lock(&shared.hal), &counters);
    if let Err(e) = started {
        on.undo(shared);
        return Err(open_error(e));
    }

    let closing = Arc::new(AtomicBool::new(false));
    let device = Arc::new(Mutex::new(Device {
        shared: shared.clone(),
        direction: req.direction,
        follows: after_loss(req).is_some(),
        holds: after_loss(req) == Some(AfterLoss::Hold),
        control: control.clone(),
        counters: counters.clone(),
        stopped: stopped.clone(),
        held: held.0.clone(),
        closing: closing.clone(),
        overloads,
        paused: false,
        on: Some(on),
        next: None,
        parked: None,
        since: None,
        loss_told: false,
        before: None,
        wrote: None,
    }));
    let (looking, request) = (device.clone(), req.clone());
    let ticker = Ticker::start("aethergate-stream", STREAM_CHECK, move || {
        let event = lock(&looking).look();
        if let Some(event) = event {
            recreate_or_break(&control, &looking, &request, event);
        }
    });
    let ticker = match ticker {
        Ok(t) => t,
        Err(e) => {
            if let Some(on) = lock(&device).on.take() {
                on.undo(shared);
            }
            return Err(OpenError::Backend {
                code: 0,
                text: e.to_string(),
            });
        }
    };
    let pausing = device.clone();
    Ok(Stream::new(granted, counters, stopped, poisoned, move || {
        closing.store(true, Ordering::Release);
        ticker.stop();
        let runners = lock(&device).close();
        // The app's process is dropped here, with nothing locked.
        drop(runners);
    })
    .reporting_end(ended)
    .regranting(current, held)
    .pausing(move |paused| lock(&pausing).pause(paused)))
}

/// What a stream that follows the default does after its device was lost. `None` for one that does not follow it.
fn after_loss(req: &OpenRequest) -> Option<AfterLoss> {
    match req.on_change {
        OnChange::Recreate { after_lost_default } if req.device == DeviceChoice::Default => {
            Some(after_lost_default)
        }
        _ => None,
    }
}

/// Opens the device `req` means, without a runner and without starting it.
fn connect(
    shared: &Shared,
    req: &OpenRequest,
    wrote: Option<(hal::DeviceId, Instant)>,
    overloads: &Arc<AtomicU64>,
) -> Result<(Open, Granted), OpenError> {
    if req.mode == Mode::Exclusive {
        return Err(unsupported("exclusive access"));
    }
    let (dev, plan, before, holds) = {
        let mut hal = lock(&shared.hal);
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
        let plan = Plan::read(hal, dev, req, wrote)?;
        let before = hal.nominal_sample_rate(dev).map_err(open_error)?;
        if let Some(rate) = plan.set_rate {
            hal.set_nominal_sample_rate(dev, rate.into())
                .map_err(|e| OpenError::RateNotSet {
                    rate,
                    code: e.code(),
                    text: e.to_string(),
                })?;
        }
        let holds = after_loss(req) == Some(AfterLoss::Hold);
        (dev, plan, before, holds)
    };
    // Release `shared.hal` while waiting up to `RATE_WAIT` for the device to switch rate so
    // concurrent host calls and callbacks never stall behind the 10 ms poll sleeps.
    if !runs_at(shared, dev, plan.rate) {
        if plan.set_rate.is_some() {
            let mut hal = lock(&shared.hal);
            let _ = hal.set_nominal_sample_rate(dev, before);
        }
        return Err(unsupported(format!(
            "the device did not change to {} Hz",
            plan.rate
        )));
    }
    let mut hal = lock(&shared.hal);
    let hal = &mut **hal;
    match register(hal, dev, &plan, overloads, holds) {
        Ok((mut on, granted)) => {
            on.rate_before = plan.set_rate.map(|_| before);
            lock(&shared.mine).push(dev);
            Ok((on, granted))
        }
        Err(e) => {
            if plan.set_rate.is_some() {
                let _ = hal.set_nominal_sample_rate(dev, before);
            }
            Err(e)
        }
    }
}

/// Waits until `dev` runs at `rate`, releasing `shared.hal` between polls so sleeps never hold the lock.
fn runs_at(shared: &Shared, dev: hal::DeviceId, rate: u32) -> bool {
    let began = Instant::now();
    loop {
        let now = lock(&shared.hal).nominal_sample_rate(dev);
        match now {
            Ok(now) if now.round() == f64::from(rate) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
        if began.elapsed() >= RATE_WAIT {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Registers with a device that already runs at the plan's rate.
fn register(
    hal: &mut dyn Hal,
    dev: hal::DeviceId,
    plan: &Plan,
    overloads: &Arc<AtomicU64>,
    holds: bool,
) -> Result<(Open, Granted), OpenError> {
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
    granted.role = RoleReport::Realtime {
        by: "CoreAudio's own IO thread".into(),
    };
    granted.latency = latency_report(latency, plan.direction, block);
    granted.clock_domain = hal.clock_domain(dev).ok().filter(|d| *d != 0);
    granted.server_mediated = Some(false);
    // The callback stamps an input call with the device's own capture time (`callback.rs`).
    granted.capture_time = plan.direction == Direction::Input;
    granted.device_time = true;
    // A device's IOProcs, input and output, run in its one IO cycle on its one IO thread.
    granted.shared_cycle = Some(true);

    let gate = (holds && plan.direction == Direction::Output).then(Arc::<SocketGate>::default);
    let callback = Arc::new(Callback::new(
        gate.clone(),
        plan.rate,
        plan.direction,
        plan.channels.into(),
        block.max(MIN_SCRATCH) as usize,
    ));
    // Each failure below undoes the steps before it.
    let listener = hal
        .add_listener(dev, Notice::Overload, overloads.clone())
        .map_err(open_error)?;
    let id = match hal.create_io_proc(dev, callback.clone()) {
        Ok(id) => id,
        Err(e) => {
            let _ = hal.remove_listener(dev, listener);
            return Err(open_error(e));
        }
    };
    let (unused, off) = hal::use_only(hal, dev, id, plan.direction);
    // Without the notices, as on a device that has no data source, the regular look still reads it.
    let socket = gate.map(|gate| {
        let listener = hal.add_listener(dev, Notice::OutputSource, gate.notices.clone());
        let mut socket = Socket {
            gate,
            listener: listener.ok(),
            at: None,
        };
        socket.pulled_out(hal, dev);
        socket
    });
    let inputs_on = !off && plan.direction == Direction::Output;
    granted.fallback = joined([plan.fallback.clone(), inputs_on.then(|| INPUTS_ON.into())]);
    let on = Open {
        dev,
        id,
        listener,
        socket,
        callback,
        uid: plan.uid.clone(),
        direction: plan.direction,
        rate: plan.rate,
        block,
        channels: plan.device_channels,
        rate_before: None,
        unused,
        inputs_told: inputs_on || plan.direction != Direction::Output,
        running: false,
        calls_before: 0,
        calls: 0,
        quiet: Duration::ZERO,
        checked: Instant::now(),
    };
    Ok((on, granted))
}

/// The headphone socket of a device that has its speaker behind it: what the device plays from.
struct Socket {
    gate: Arc<SocketGate>,
    listener: Option<ListenerId>,
    /// What was read last.
    at: Option<Terminal>,
}

impl Socket {
    /// Reads what the device plays from. True if that was headphones, and is a speaker now.
    fn pulled_out(&mut self, hal: &mut dyn Hal, dev: hal::DeviceId) -> bool {
        // Counted before the reading: a change after it is another notice, and closes the gate again.
        let notices = self.gate.notices.load(Ordering::Acquire);
        let now = source(hal, dev, Direction::Output).or(self.at);
        let before = std::mem::replace(&mut self.at, now);
        // `--cfg mutant_coreaudio_socket_unseen` sees nothing: the pulled-plug test fails.
        if (before, now) == (Some(Terminal::Headphones), Some(Terminal::Speaker))
            && !cfg!(mutant_coreaudio_socket_unseen)
        {
            // The gate stays as it is: the stream leaves this callback now.
            return true;
        }
        self.gate.looked(notices, now == Some(Terminal::Headphones));
        false
    }
}

/// A device this stream is registered with, and what it was when it was opened.
struct Open {
    dev: hal::DeviceId,
    id: IoProcId,
    listener: ListenerId,
    /// For an output that is to be held after a loss.
    socket: Option<Socket>,
    callback: Arc<Callback>,
    uid: DeviceId,
    direction: Direction,
    rate: u32,
    block: u32,
    channels: u32,
    /// The device's rate before this open wrote another.
    rate_before: Option<f64>,
    /// The streams that were switched off, in the direction this stream does not use.
    unused: Vec<u32>,
    /// The app knows that this output's inputs are on. Nothing needs telling for an input.
    inputs_told: bool,
    /// The device is started.
    running: bool,
    /// The stream's calls when the device was started, those seen at the last look, and how long there has been no new one.
    calls_before: u64,
    calls: u64,
    quiet: Duration,
    checked: Instant,
}

impl Open {
    fn start(&mut self, hal: &mut dyn Hal, counters: &Counters) -> Result<(), HalError> {
        self.callback.restart();
        self.calls_before = counters.callbacks.load(Ordering::Relaxed);
        (self.calls, self.quiet) = (self.calls_before, Duration::ZERO);
        self.checked = Instant::now();
        hal.start(self.dev, self.id)?;
        self.running = true;
        Ok(())
    }

    /// Stops the device's calls, then removes the callback and the listener. When this returns, no call is running.
    fn close(&self, hal: &mut dyn Hal, shared: &Shared) {
        let _ = hal.stop(self.dev, self.id);
        let _ = hal.destroy_io_proc(self.dev, self.id);
        let _ = hal.remove_listener(self.dev, self.listener);
        if let Some(listener) = self.socket.as_ref().and_then(|s| s.listener) {
            let _ = hal.remove_listener(self.dev, listener);
        }
        let mut mine = lock(&shared.mine);
        if let Some(at) = mine.iter().position(|d| *d == self.dev) {
            mine.swap_remove(at);
        }
    }

    /// Closes a device that was opened for nothing. True if its rate was put back.
    fn undo(self, shared: &Shared) -> bool {
        let mut hal = lock(&shared.hal);
        self.close(&mut **hal, shared);
        self.put_rate_back(&mut **hal)
    }

    /// Writes the rate from before this open, unless somebody has changed it since.
    fn put_rate_back(&self, hal: &mut dyn Hal) -> bool {
        let ours = |now: f64| now.round() == f64::from(self.rate);
        match self.rate_before {
            Some(before) if hal.nominal_sample_rate(self.dev).is_ok_and(ours) => {
                hal.set_nominal_sample_rate(self.dev, before).is_ok()
            }
            _ => false,
        }
    }

    /// Whether an input has stopped being called. A look counts for at most twice its interval, so a Mac that slept or was
    /// very busy is not taken for a lost device, and neither is a device that was not started.
    fn stalled(&mut self, counters: &Counters) -> bool {
        let passed = self.checked.elapsed().min(STREAM_CHECK * 2);
        self.checked = Instant::now();
        let calls = counters.callbacks.load(Ordering::Relaxed);
        // `--cfg mutant_coreaudio_resting_is_lost` also counts for a device at rest: the resting-input test fails.
        let rests = !self.running && !cfg!(mutant_coreaudio_resting_is_lost);
        if self.direction != Direction::Input || calls != self.calls || rests {
            (self.calls, self.quiet) = (calls, Duration::ZERO);
            return false;
        }
        self.quiet += passed;
        // `--cfg mutant_coreaudio_slow_start_is_lost` counts the calls of the device before: the slow-microphone test
        // fails.
        let before = match cfg!(mutant_coreaudio_slow_start_is_lost) {
            true => 0,
            false => self.calls_before,
        };
        self.quiet
            >= if calls == before {
                INPUT_START
            } else {
                INPUT_STALL
            }
    }

    /// Switches the unused direction off again if its streams have changed. The stream plays on either way.
    fn switch_off_new(&mut self, hal: &mut dyn Hal, control: &RunnerControl) {
        if hal.streams(self.dev, hal::other(self.direction)).as_ref() == Ok(&self.unused) {
            return;
        }
        let (unused, off) = hal::use_only(hal, self.dev, self.id, self.direction);
        self.unused = unused;
        if !off && !self.inputs_told {
            self.inputs_told = true;
            control.notify(Event::Changed {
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

/// The system's default device in a direction, if there is one.
fn default_device(hal: &mut dyn Hal, direction: Direction) -> Option<hal::DeviceId> {
    hal.default_device(direction).ok().filter(|d| *d != 0)
}

/// A stream's device: the one open now, and the steps to the next.
struct Device {
    shared: Arc<Shared>,
    direction: Direction,
    /// The stream goes with the system's default device.
    follows: bool,
    /// It follows, and rests after its device was lost until the app releases it.
    holds: bool,
    control: RunnerControl,
    counters: Arc<Counters>,
    stopped: Arc<AtomicBool>,
    held: Arc<AtomicBool>,
    closing: Arc<AtomicBool>,
    overloads: Arc<AtomicU64>,
    /// The app paused the stream.
    paused: bool,
    on: Option<Open>,
    /// Opened and not started.
    next: Option<Open>,
    /// The runner of a stream that ended while it was opened again.
    parked: Option<Runner>,
    /// Since when the device has been gone, or has not been the default any more.
    since: Option<Instant>,
    /// The runner knows that the device before this one was lost.
    loss_told: bool,
    /// The device before this one.
    before: Option<(hal::DeviceId, DeviceId)>,
    /// When the stream last wrote a rate again, and on which device.
    wrote: Option<(hal::DeviceId, Instant)>,
}

impl Device {
    fn count(&self) {
        let n = self.overloads.swap(0, Ordering::Relaxed);
        self.counters.starved.fetch_add(n, Ordering::Relaxed);
    }

    /// The device is not to run now.
    fn rests(&self) -> bool {
        // `--cfg mutant_coreaudio_reopen_unpauses`: the paused-reopen test fails.
        // `--cfg mutant_coreaudio_held_starts`: the contract's hold check fails for an input.
        (self.paused && !cfg!(mutant_coreaudio_reopen_unpauses))
            || (self.held.load(Ordering::Acquire) && !cfg!(mutant_coreaudio_held_starts))
    }

    /// The regular look at the device: what happened to it, if the stream cannot go on as it is.
    fn look(&mut self) -> Option<Event> {
        self.count();
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let rests = self.rests();
        let shared = self.shared.clone();
        let mut hal = lock(&shared.hal);
        let hal = &mut **hal;
        let on = self.on.as_mut()?;
        let stalled = on.stalled(&self.counters);
        let change = on.change(hal);
        let default = default_device(hal, self.direction);
        // How long it has been so, counted from the first look that saw it.
        let since = self.since.unwrap_or_else(Instant::now);
        let waits = match change {
            // Gone, and the system has not named another default yet: there is nothing to go to.
            // (`--cfg mutant_coreaudio_default_not_awaited` goes at once: the late-default test fails.)
            Err(Gone) => {
                default.is_none_or(|d| d == on.dev)
                    && since.elapsed() < HANDS_ON_WITHIN
                    && !cfg!(mutant_coreaudio_default_not_awaited)
            }
            // No longer the default. A device that is pulled out goes away and hands on the default in no fixed order,
            // and a stream that is to rest after a loss must not play from the speakers because the default moved first.
            // Until it is known, the stream plays on where it is.
            // (`--cfg mutant_coreaudio_moves_at_once` never waits: the late-unplug test fails.)
            Ok(_) if default.is_some_and(|d| d != on.dev) => {
                self.holds
                    && since.elapsed() < LEAVES_WITHIN
                    && !cfg!(mutant_coreaudio_moves_at_once)
            }
            Ok(_) => false,
        };
        if self.follows && waits {
            self.since = Some(since);
            return None;
        }
        self.since = None;
        let dev = on.dev;
        let pulled_out = on.socket.as_mut().is_some_and(|s| s.pulled_out(hal, dev));
        let lost = || Some(Event::Lost(on.uid.clone()));
        let event = match change {
            Err(Gone) => lost(),
            Ok(_) if pulled_out => lost(),
            Ok(_) if self.follows && default.is_some_and(|d| d != on.dev) => {
                Some(Event::DefaultChanged {
                    direction: self.direction,
                })
            }
            Ok(_) if stalled => lost(),
            Ok(Some(what)) => Some(Event::Changed {
                id: on.uid.clone(),
                what,
            }),
            Ok(None) => None,
        };
        if event.is_some() {
            self.loss_told = matches!(event, Some(Event::Lost(_)));
            return event;
        }
        on.switch_off_new(hal, &self.control);
        // The app has released the stream.
        if !on.running && !rests && on.start(hal, &self.counters).is_err() {
            self.control.break_grant(Event::Lost(on.uid.clone()));
        }
        None
    }

    fn pause(&mut self, paused: bool) -> Result<(), HostError> {
        if self.paused == paused {
            return Ok(());
        }
        // Resuming opens the gate first, so that the device's first call already plays.
        self.control.set_paused(paused);
        self.paused = paused;
        let rests = self.rests() || self.stopped.load(Ordering::Acquire);
        let Some(on) = &mut self.on else {
            return Ok(());
        };
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        let done = if paused && on.running {
            hal.stop(on.dev, on.id).map(|()| on.running = false)
        } else if !paused && !on.running && !rests {
            hal::use_only(hal, on.dev, on.id, on.direction);
            on.start(hal, &self.counters)
        } else {
            Ok(())
        };
        if done.is_err() {
            // The device goes on as it was, and so does the gate.
            self.control.set_paused(!paused);
            self.paused = !paused;
        }
        done.map_err(host_error)
    }

    /// Closes the device. What is left of the stream is given back, to be dropped by the caller.
    fn close(&mut self) -> [Option<Runner>; 2] {
        let runner = self.on.take().and_then(|on| {
            on.close(&mut **lock(&self.shared.hal), &self.shared);
            on.callback.take(STOPS_WITHIN)
        });
        self.count();
        [runner, self.parked.take()]
    }
}

impl Reopen for Device {
    fn stop(&mut self) -> Option<Runner> {
        if self.closing.load(Ordering::Acquire) || self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let on = self.on.take()?;
        self.before = Some((on.dev, on.uid.clone()));
        // A device that died can keep `stop` for ever. A stream must not look alive meanwhile, so another thread ends it.
        // (`--cfg mutant_coreaudio_stuck_looks_alive` does not: the slow-stop test fails.)
        let (done, waited) = mpsc::sync_channel::<()>(1);
        let (control, id) = (self.control.clone(), on.uid.clone());
        let watchdog = thread::Builder::new()
            .name("aethergate-stop".into())
            .spawn(move || {
                if waited.recv_timeout(STOPS_WITHIN) == Err(RecvTimeoutError::Timeout)
                    && !cfg!(mutant_coreaudio_stuck_looks_alive)
                {
                    control.break_grant(Event::Lost(id));
                }
            });
        on.close(&mut **lock(&self.shared.hal), &self.shared);
        // A call that began before the stop may still have the runner. One that comes later finds none and is silent.
        // (`--cfg mutant_coreaudio_late_call_not_awaited` does not wait: the reopen-under-way test fails.)
        let patience = match cfg!(mutant_coreaudio_late_call_not_awaited) {
            true => Duration::ZERO,
            false => STOPS_WITHIN,
        };
        let runner = on.callback.take(patience);
        let _ = done.send(());
        if let Ok(w) = watchdog {
            let _ = w.join();
        }
        if self.stopped.load(Ordering::Acquire) {
            self.parked = runner;
            return None;
        }
        if runner.is_none() {
            self.control.break_grant(Event::Lost(on.uid.clone()));
        }
        runner
    }

    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError> {
        // The device went away after the last look, which saw only that it had changed: the runner must know, or the
        // stream would play on where it should rest.
        // (`--cfg mutant_coreaudio_late_loss_untold` does not tell it: the loss-while-stopping test fails.)
        if let Some((dev, id)) = &self.before
            && self.holds
            && !self.loss_told
            && !cfg!(mutant_coreaudio_late_loss_untold)
            && !lock(&self.shared.hal).is_alive(*dev).unwrap_or(false)
        {
            self.loss_told = true;
            self.control.defer(Event::Lost(id.clone()));
        }
        let (on, granted) = connect(&self.shared, req, self.wrote, &self.overloads)?;
        if on.rate_before.is_some() {
            self.wrote = Some((on.dev, Instant::now()));
        }
        self.next = Some(on);
        Ok(granted)
    }

    fn discard(&mut self) {
        if let Some(on) = self.next.take()
            && on.undo(&self.shared)
        {
            self.wrote = None;
        }
    }

    fn start(&mut self, runner: Runner) {
        let Some(mut on) = self.next.take() else {
            self.parked = Some(runner);
            return;
        };
        on.callback.give(runner);
        if !self.rests() {
            let mut hal = lock(&self.shared.hal);
            if on.start(&mut **hal, &self.counters).is_err() {
                on.put_rate_back(&mut **hal);
                self.control.break_grant(Event::Lost(on.uid.clone()));
            }
        }
        self.on = Some(on);
    }

    fn park(&mut self, runner: Runner) {
        self.parked = Some(runner);
    }

    fn standing(&mut self) -> Standing {
        let Some(on) = self.next.as_ref().or(self.on.as_ref()) else {
            return Standing::Gone;
        };
        let mut hal = lock(&self.shared.hal);
        let hal = &mut **hal;
        if !hal.is_alive(on.dev).unwrap_or(false) {
            self.loss_told = true;
            return Standing::Gone;
        }
        match default_device(hal, self.direction) {
            Some(d) if d != on.dev => Standing::Other,
            // It is the default, or there is none to go to.
            _ => Standing::Default,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulator::{Drive, SimDevice, SimulatedCoreAudio};

    #[test]
    fn runs_at_releases_hal_lock_while_waiting() {
        let sim = SimulatedCoreAudio::new(Drive::Manual);
        let sim_dev = sim.add(SimDevice::builtin_speakers("wait-rate"));
        sim.set_default(Direction::Output, Some(sim_dev));
        let dev = {
            let mut hal = sim.hal();
            hal.default_device(Direction::Output).unwrap()
        };
        let shared = Arc::new(Shared {
            hal: Mutex::new(sim.hal()),
            sink: Mutex::new(None),
            mine: Mutex::new(Vec::new()),
        });
        let waiter_shared = Arc::clone(&shared);
        let waiter = thread::spawn(move || runs_at(&waiter_shared, dev, 44_100));

        // Let `runs_at` enter its sleep loop, then prove another thread can acquire
        // `shared.hal` promptly instead of blocking for the full 500 ms `RATE_WAIT`.
        thread::sleep(Duration::from_millis(25));
        let began = Instant::now();
        {
            let _guard = lock(&shared.hal);
        }
        let waited = began.elapsed();
        assert!(
            waited < Duration::from_millis(100),
            "shared.hal stayed locked during runs_at wait: {waited:?}"
        );
        sim.edit(sim_dev, |d| d.rate = 44_100);
        assert!(waiter.join().unwrap());
    }
}
