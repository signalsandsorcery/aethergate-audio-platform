//! The control owner: opens, pauses and closes output streams, one call at a time, never on the audio thread.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aethergate::{
    Configure, DeviceChoice, DeviceId, DeviceSettings, Direction, Granted, HostError,
    LatencyReport, Mode, OpenError, OpenRequest, Process, RoleReport, SampleFormat, Stream, Want,
    below_floor,
};

use crate::os::{Os, OsError, Unit};
use crate::recreate::{self, RemoteIo, Render};
use crate::slot::{CHANNELS, CallbackCounts, Claim, State, Tap};

pub(crate) const DEVICE: &str = "ios:avsession";
/// iOS asks for slices of up to 4096 frames while the screen is locked.
pub(crate) const LOCKED_SCREEN_FRAMES: u32 = 4096;
const MOST_FRAMES: u32 = 65_536;
const LOWEST_RATE: f64 = 8000.0;
/// How long a changed session rate may take to show.
const RATE_WAIT: Duration = Duration::from_millis(500);
/// How long a close waits for a callback inside before it keeps the stream's memory for good.
const DRAIN: Duration = Duration::from_secs(2);

fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unsupported(what: impl Into<String>) -> OpenError {
    OpenError::Unsupported { what: what.into() }
}

fn backend(e: OsError) -> OpenError {
    OpenError::Backend {
        code: e.code,
        text: e.call.into(),
    }
}

fn host_error(e: OsError) -> HostError {
    HostError::Backend {
        code: e.code,
        text: e.call.into(),
    }
}

struct Inner {
    os: Box<dyn Os>,
    /// Open streams. The session is active while there is one.
    open: usize,
    /// A rate was asked of the session for them. This is the rate it had before, to ask for again when they are gone:
    /// taking a wish back (a rate of 0) drops the simulator's session to 8000 Hz.
    before: Option<f64>,
    tap: Option<Arc<dyn Tap>>,
    last: Option<CallbackCounts>,
}

/// The one owner of the session and the units.
pub(crate) struct Control(Mutex<Inner>);

/// A unit on its way up or down, and how far it came.
struct Rig {
    unit: Unit,
    claim: Claim,
    initialized: bool,
    started: bool,
    /// The largest slice the unit asks for.
    max_frames: u32,
}

/// What one stream's control calls share: the device steps of its opening, its recreates and its close, and the app's
/// pause. Always locked inside the control lock.
#[derive(Default)]
struct Seat {
    rig: Option<Rig>,
    /// The stream wants its unit running: started, and not stopped for an interruption or a recreate.
    wanted: bool,
    /// The app paused the stream.
    paused: bool,
    /// The running start's render, to tell it that a start after a stop on purpose is no skip of the clock.
    render: Option<Render>,
}

impl Seat {
    /// Starts or stops the unit, so that it runs exactly when it is wanted and not paused.
    fn settle(&mut self, os: &mut dyn Os) -> Result<(), OsError> {
        let run = self.wanted && !self.paused;
        let Some(rig) = &mut self.rig else {
            return Ok(());
        };
        if run == rig.started {
            return Ok(());
        }
        // Set before the call: a unit that fails to start may have called already, and is stopped all the same.
        rig.started = run;
        if run {
            if let Some(render) = &self.render {
                render.restart();
            }
            os.start(rig.unit)
        } else {
            os.stop(rig.unit)
        }
    }
}

impl Rig {
    /// Closes the gate, stops and removes the unit, waits for the callbacks inside, frees the state. A unit that could not be
    /// removed may still call, so its slot and state are kept.
    fn retire(self, os: &mut dyn Os) -> Option<CallbackCounts> {
        self.claim.close_gate();
        if self.started {
            let _ = os.stop(self.unit);
        }
        if self.initialized {
            let _ = os.uninitialize(self.unit);
        }
        if os.dispose(self.unit).is_err() {
            self.claim.quarantine();
            return None;
        }
        self.claim.release(DRAIN).ok()
    }
}

impl Inner {
    /// The last stream is gone, or the first never came.
    fn rest(&mut self) {
        if self.open == 0 {
            if let Some(rate) = self.before.take() {
                let _ = self.os.prefer_rate(rate);
            }
            let _ = self.os.deactivate();
        }
    }

    fn session_rate(&mut self) -> Result<u32, OpenError> {
        let rate = self.os.rate();
        if !rate.is_finite() || rate < LOWEST_RATE || rate.fract() != 0.0 || rate > 768_000.0 {
            return Err(unsupported(format!("a session rate of {rate} Hz")));
        }
        Ok(rate as u32)
    }

    /// `others`: the open streams beside the one asking.
    fn negotiate_rate(&mut self, req: &OpenRequest, others: usize) -> Result<u32, OpenError> {
        let own = self.session_rate()?;
        let (wanted, required) = match req.rate {
            Want::AtMost(r) if own > r => {
                return Err(unsupported(format!(
                    "at most {r} Hz on a session at {own} Hz"
                )));
            }
            Want::Prefer(r) => (r, false),
            Want::Require(r) => (r, true),
            _ => (own, false),
        };
        if wanted == own {
            return Ok(own);
        }
        let mut got = own;
        // The rate is the session's, so another open stream would lose its grant.
        if req.configure == Configure::MayConfigure && others == 0 && wanted > 0 {
            self.before.get_or_insert(own.into());
            if self.os.prefer_rate(wanted.into()).is_ok() {
                let began = Instant::now();
                loop {
                    got = self.session_rate()?;
                    if got == wanted || began.elapsed() >= RATE_WAIT {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        if required && got != wanted {
            return Err(unsupported(format!("{wanted} Hz on a session at {got} Hz")));
        }
        Ok(got)
    }

    /// The session's own buffer, in frames.
    fn period(&mut self, rate: u32) -> u32 {
        (self.os.buffer_seconds() * f64::from(rate)).round() as u32
    }

    fn latency(&mut self, rate: u32, period: u32) -> LatencyReport {
        let mut report = LatencyReport::default();
        report.buffer_frames = Some(period);
        let seconds = self.os.latency_seconds();
        if seconds.is_finite() && seconds >= 0.0 {
            report.output_device_frames = Some((seconds * f64::from(rate)).round() as u32);
        }
        report
    }

    /// An initialised unit for the session as it is now, not started, or nothing.
    fn build(&mut self, req: &OpenRequest, others: usize) -> Result<(Granted, Rig), OpenError> {
        let rate = self.negotiate_rate(req, others)?;
        let period = self.period(rate);
        check_period(req.period_frames, period, rate)?;
        let claim = Claim::reserve().ok_or(OpenError::Busy { pid: None })?;
        let unit = match self.os.create() {
            Ok(unit) => unit,
            Err(e) => {
                let _ = claim.release(DRAIN);
                return Err(backend(e));
            }
        };
        let mut rig = Rig {
            unit,
            claim,
            initialized: false,
            started: false,
            max_frames: 0,
        };
        match self.bring_up(req, rate, period, &mut rig) {
            Ok(granted) => Ok((granted, rig)),
            Err(e) => {
                rig.retire(&mut *self.os);
                Err(e)
            }
        }
    }

    fn bring_up(
        &mut self,
        req: &OpenRequest,
        rate: u32,
        period: u32,
        rig: &mut Rig,
    ) -> Result<Granted, OpenError> {
        let hz = f64::from(rate);
        let slice = LOCKED_SCREEN_FRAMES.max(period);
        let unit = self
            .os
            .initialize(rig.unit, hz, slice, rig.claim.token())
            .map_err(backend)?;
        rig.initialized = true;
        if !unit.format_kept {
            return Err(unsupported("interleaved stereo f32 on this unit"));
        }
        // The unit would resample behind the app's back, or the rate moved while it was built.
        let now = self.os.rate();
        if !cfg!(mutant_ios_rate_unchecked)
            && (unit.rate != hz || unit.device_rate != hz || now != hz)
        {
            return Err(unsupported(format!(
                "{rate} Hz on a unit at {} Hz, a device at {} Hz and a session at {now} Hz",
                unit.rate, unit.device_rate
            )));
        }
        if unit.max_frames < period || unit.max_frames > MOST_FRAMES {
            return Err(unsupported(format!(
                "slices of up to {} frames",
                unit.max_frames
            )));
        }
        rig.max_frames = unit.max_frames;
        let mut granted = Granted::new(
            DeviceId(DEVICE.into()),
            Direction::Output,
            rate,
            period,
            CHANNELS as u16,
            SampleFormat::F32,
        );
        granted.max_frames_per_call = unit.max_frames;
        granted.role = RoleReport::Realtime {
            by: "RemoteIO's own IO thread".into(),
        };
        granted.latency = self.latency(rate, period);
        if req.mode == Mode::Auto {
            granted.fallback = Some("exclusive access is not supported".into());
        }
        Ok(granted)
    }
}

/// One stream's unit, as the recreate sequence drives it: built for the session as it is at each open.
struct IosUnit {
    owner: Arc<Control>,
    seat: Arc<Mutex<Seat>>,
    /// Counted in `Inner::open`, which keeps the session active.
    counted: bool,
    /// What `Os::observe` returned for this stream. 0: nothing.
    observer: Arc<AtomicU64>,
}

impl RemoteIo for IosUnit {
    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError> {
        let mut guard = lock(&self.owner.0);
        let inner = &mut *guard;
        let others = inner.open - usize::from(self.counted);
        // Each time: after a media services reset the session's settings are gone.
        let built = match inner.os.activate() {
            Ok(()) => inner.build(req, others),
            Err(e) => Err(backend(e)),
        };
        match built {
            Ok((granted, rig)) => {
                let mut seat = lock(&self.seat);
                seat.rig = Some(rig);
                seat.wanted = false;
                if !std::mem::replace(&mut self.counted, true) {
                    inner.open += 1;
                }
                Ok(granted)
            }
            Err(e) => {
                inner.rest();
                Err(e)
            }
        }
    }

    fn start(&mut self, render: Render) -> Result<(), OpenError> {
        let mut guard = lock(&self.owner.0);
        let inner = &mut *guard;
        let mut guard = lock(&self.seat);
        let seat = &mut *guard;
        let Some(rig) = &mut seat.rig else {
            return Err(unsupported("a start with no unit"));
        };
        let tap = inner.tap.clone();
        seat.render = Some(render.clone());
        rig.claim
            .fill(rig.max_frames as usize, State { render, tap });
        // The gate opens before the device's first call.
        rig.claim.admit();
        seat.wanted = true;
        seat.settle(&mut *inner.os).map_err(backend)
    }

    fn stop(&mut self) {
        let mut inner = lock(&self.owner.0);
        let mut seat = lock(&self.seat);
        seat.wanted = false;
        let _ = seat.settle(&mut *inner.os);
    }

    fn resume(&mut self) -> Result<(), OpenError> {
        let mut inner = lock(&self.owner.0);
        inner.os.activate().map_err(backend)?;
        let mut seat = lock(&self.seat);
        seat.wanted = true;
        seat.settle(&mut *inner.os).map_err(backend)
    }

    fn dispose(&mut self) {
        let mut guard = lock(&self.owner.0);
        let inner = &mut *guard;
        let mut seat = lock(&self.seat);
        seat.wanted = false;
        seat.render = None;
        if let Some(rig) = seat.rig.take() {
            inner.last = rig.retire(&mut *inner.os);
        }
    }

    fn closed(&mut self) {
        let mut inner = lock(&self.owner.0);
        let observer = self.observer.swap(0, SeqCst);
        if observer != 0 {
            inner.os.unobserve(observer);
        }
        if std::mem::take(&mut self.counted) {
            inner.open -= 1;
            inner.rest();
        }
    }
}

impl Drop for IosUnit {
    /// An open that failed half way, or a `Process` that panicked in `prepare`: nothing stays behind.
    fn drop(&mut self) {
        self.dispose();
        self.closed();
    }
}

/// The period is the session's own: a wish for another one is refused where it must be met.
fn check_period(want: Want<u32>, own: u32, rate: u32) -> Result<(), OpenError> {
    let floor = |p: u32| {
        if below_floor(p, rate) {
            let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
            return Err(OpenError::BelowFloor { period_ns });
        }
        Ok(())
    };
    match want {
        Want::Require(p) => {
            floor(p)?;
            if p != own {
                return Err(unsupported(format!(
                    "a period of {p} frames on a session using {own}"
                )));
            }
        }
        Want::AtMost(p) => {
            floor(p)?;
            if own > p {
                return Err(unsupported(format!(
                    "a period of at most {p} frames on a session using {own}"
                )));
            }
        }
        _ => {}
    }
    floor(own)
}

fn check_request(req: &OpenRequest) -> Result<(), OpenError> {
    if req.direction != Direction::Output {
        return Err(unsupported("input: this backend keeps the microphone off"));
    }
    if req.mode == Mode::Exclusive {
        return Err(unsupported("exclusive access"));
    }
    match &req.device {
        DeviceChoice::Default => {}
        DeviceChoice::Id(id) if id.0 == DEVICE => {}
        DeviceChoice::Id(_) => return Err(OpenError::NoSuchDevice),
        _ => return Err(unsupported("this device choice")),
    }
    match req.channels {
        Want::Require(c) if usize::from(c) != CHANNELS => {
            Err(unsupported(format!("{c} channels: output is stereo")))
        }
        Want::AtMost(c) if usize::from(c) < CHANNELS => Err(unsupported(format!(
            "at most {c} channels: output is stereo"
        ))),
        _ => Ok(()),
    }
}

impl Control {
    pub(crate) fn new(os: Box<dyn Os>) -> Control {
        Control(Mutex::new(Inner {
            os,
            open: 0,
            before: None,
            tap: None,
            last: None,
        }))
    }

    #[cfg(any(test, feature = "tap"))]
    pub(crate) fn set_tap(&self, tap: Option<Arc<dyn Tap>>) {
        lock(&self.0).tap = tap;
    }

    /// The callback counts of the stream closed last, `None` if its teardown could not be confirmed.
    #[cfg(any(test, feature = "tap"))]
    pub(crate) fn last_counts(&self) -> Option<CallbackCounts> {
        lock(&self.0).last
    }

    /// The session's settings. They are only known while it is active.
    pub(crate) fn current(&self) -> Result<DeviceSettings, HostError> {
        let mut inner = lock(&self.0);
        let inner = &mut *inner;
        inner.os.activate().map_err(host_error)?;
        let read = inner.session_rate().map(|rate| {
            let period = inner.period(rate);
            let mut now = DeviceSettings::new(rate, period, CHANNELS as u16);
            now.latency = inner.latency(rate, period);
            now
        });
        inner.rest();
        read.map_err(|e| HostError::Unsupported {
            what: e.to_string(),
        })
    }

    pub(crate) fn open(
        self: &Arc<Self>,
        req: &OpenRequest,
        process: Box<dyn Process>,
    ) -> Result<Stream, OpenError> {
        check_request(req)?;
        let seat = Arc::new(Mutex::new(Seat::default()));
        let observer = Arc::new(AtomicU64::new(0));
        let unit = IosUnit {
            owner: self.clone(),
            seat: seat.clone(),
            counted: false,
            observer: observer.clone(),
        };
        // The app's own code runs in here (`prepare`). Should it panic, the unit still goes away.
        let opened = catch_unwind(AssertUnwindSafe(|| {
            recreate::open(unit, req, process, None)
        }))
        .map_err(|_| OpenError::Backend {
            code: 0,
            text: "the process panicked in prepare".into(),
        })??;
        observer.store(lock(&self.0).os.observe(opened.notices.clone()), SeqCst);

        let (owner, control) = (self.clone(), opened.control.clone());
        let notices = opened.notices.clone();
        let pause = move |paused: bool| {
            let mut inner = lock(&owner.0);
            let mut seat = lock(&seat);
            if !paused {
                // Play also ends an interruption the OS left standing. The device is taken back here, so that a
                // refusal reaches the caller with its code instead of a stream that stays silent.
                inner.os.activate().map_err(host_error)?;
            }
            if seat.paused != paused {
                seat.paused = paused;
                control.set_paused(paused);
                // A unit stopped for an interruption or being recreated stays as it is: it starts when both allow.
                if let Err(e) = seat.settle(&mut *inner.os) {
                    seat.paused = !paused;
                    control.set_paused(!paused);
                    return Err(host_error(e));
                }
            }
            drop((seat, inner));
            if !paused {
                // Nothing when the stream is not interrupted.
                notices.play();
            }
            Ok(())
        };
        Ok(opened.stream.pausing(pause))
    }
}
