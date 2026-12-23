//! The control logic and the callback on a simulated iOS. No audio.

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use aethergate::{
    Configure, DeviceChoice, DeviceId, Direction, Granted, Host, Io, OnChange, OpenError,
    OpenRequest, Process, Stream, Want,
};

use crate::IosHost;
use crate::control::Control;
use crate::os::{Os, OsError, Unit, UnitGrant};
use crate::recreate::{Notices, Render, RouteChangeReason, SessionFormat, SessionNotice};
use crate::slot::{Buffer, BufferList, CHANNELS, Claim, PARAM_ERROR, State, TimeStamp, render};

/// The slots are one static table, and one test here takes every free slot: the tests run one at a time.
fn alone() -> std::sync::MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct Script {
    log: Vec<String>,
    /// The call that fails.
    fail: Option<&'static str>,
    rate: f64,
    /// The session takes a wished rate.
    obeys: bool,
    device_rate: Option<f64>,
    max: Option<u32>,
    token: usize,
    observers: u64,
    /// Where the OS would report the session's notices.
    notices: Vec<(u64, Notices)>,
}

#[derive(Clone)]
struct Sim(Arc<Mutex<Script>>);

impl Sim {
    fn new() -> Sim {
        Sim(Arc::new(Mutex::new(Script {
            rate: 48_000.0,
            obeys: true,
            ..Script::default()
        })))
    }
    fn host(&self) -> IosHost {
        IosHost {
            config: Default::default(),
            control: Some(Arc::new(Control::new(Box::new(self.clone())))),
        }
    }
    fn set(&self, f: impl FnOnce(&mut Script)) {
        f(&mut self.0.lock().unwrap());
    }
    fn step(&self, call: &'static str) -> Result<(), OsError> {
        let mut s = self.0.lock().unwrap();
        s.log.push(call.into());
        if s.fail == Some(call) {
            return Err(OsError { call, code: -1 });
        }
        Ok(())
    }
    fn log(&self) -> String {
        std::mem::take(&mut self.0.lock().unwrap().log).join(" ")
    }
    fn token(&self) -> usize {
        self.0.lock().unwrap().token
    }
}

impl Os for Sim {
    fn activate(&mut self) -> Result<(), OsError> {
        self.step("activate")
    }
    fn deactivate(&mut self) -> Result<(), OsError> {
        self.step("deactivate")
    }
    fn prefer_rate(&mut self, rate: f64) -> Result<(), OsError> {
        self.set(|s| {
            s.log.push(format!("prefer {rate}"));
            if s.obeys {
                // As the simulator: a wish of 0 is not "no wish".
                s.rate = if rate == 0.0 { 8000.0 } else { rate };
            }
        });
        Ok(())
    }
    fn rate(&mut self) -> f64 {
        self.0.lock().unwrap().rate
    }
    fn buffer_seconds(&mut self) -> f64 {
        512.0 / self.rate()
    }
    fn latency_seconds(&mut self) -> f64 {
        0.01
    }
    fn create(&mut self) -> Result<Unit, OsError> {
        self.step("create").map(|()| Unit(1))
    }
    fn initialize(
        &mut self,
        _: Unit,
        rate: f64,
        max: u32,
        token: usize,
    ) -> Result<UnitGrant, OsError> {
        self.step("initialize")?;
        let mut s = self.0.lock().unwrap();
        s.token = token;
        Ok(UnitGrant {
            rate,
            device_rate: s.device_rate.unwrap_or(rate),
            max_frames: s.max.unwrap_or(max),
            format_kept: true,
        })
    }
    fn start(&mut self, _: Unit) -> Result<(), OsError> {
        self.step("start")
    }
    fn stop(&mut self, _: Unit) -> Result<(), OsError> {
        self.step("stop")
    }
    fn uninitialize(&mut self, _: Unit) -> Result<(), OsError> {
        self.step("uninitialize")
    }
    fn dispose(&mut self, _: Unit) -> Result<(), OsError> {
        self.step("dispose")
    }
    fn observe(&mut self, notices: Notices) -> u64 {
        let mut s = self.0.lock().unwrap();
        s.log.push("observe".into());
        s.observers += 1;
        let id = s.observers;
        s.notices.push((id, notices));
        id
    }
    fn unobserve(&mut self, observer: u64) {
        let mut s = self.0.lock().unwrap();
        s.log.push("unobserve".into());
        s.notices.retain(|(id, _)| *id != observer);
    }
}

/// Writes its own frame count, from `first`: left positive, right negative. Counts its drops.
struct Ramp {
    at: usize,
    drops: Arc<AtomicUsize>,
    /// Told that a call is inside, then waits to be let go.
    hold: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}
impl Process for Ramp {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        if let Some((inside, go)) = self.hold.take() {
            inside.send(()).unwrap();
            go.recv().unwrap();
        }
        for pair in io.output.as_chunks_mut::<2>().0 {
            self.at += 1;
            *pair = [self.at as f32, -(self.at as f32)];
        }
    }
}
impl Drop for Ramp {
    fn drop(&mut self) {
        self.drops.fetch_add(1, SeqCst);
    }
}

fn ramp(first: usize) -> (Box<Ramp>, Arc<AtomicUsize>) {
    let drops = Arc::new(AtomicUsize::new(0));
    let ramp = Ramp {
        at: first,
        drops: drops.clone(),
        hold: None,
    };
    (Box::new(ramp), drops)
}

fn output() -> OpenRequest {
    OpenRequest::new(Direction::Output)
}

/// One device call: `frames` asked of a buffer that says it holds `holds` frames, in memory with room for more.
///
/// A thread's first admitted call primes it and is silent, so a thread that has made none is primed here first: the
/// call a test looks at is one that plays.
fn call(token: usize, frames: u32, holds: u32) -> (i32, Vec<f32>, u32) {
    if !runecraft_core::scope::thread_primed() {
        runecraft_core::scope::prime_thread();
    }
    device_call(token, frames, holds)
}

/// One device call, on the thread as it is.
fn device_call(token: usize, frames: u32, holds: u32) -> (i32, Vec<f32>, u32) {
    let mut memory = vec![9.0f32; (frames.max(holds) as usize + 4) * CHANNELS];
    let mut list = BufferList {
        count: 1,
        buffers: [Buffer {
            channels: 2,
            bytes: holds * 8,
            data: memory.as_mut_ptr().cast(),
        }],
    };
    let mut flags = 0;
    // SAFETY: live buffers, larger than they claim.
    let status = unsafe {
        render(
            token as *mut c_void,
            &mut flags,
            null(),
            0,
            frames,
            &mut list,
        )
    };
    (status, memory, flags)
}

fn is_ramp(samples: &[f32], first: usize) -> bool {
    samples
        .as_chunks::<2>()
        .0
        .iter()
        .enumerate()
        .all(|(i, p)| *p == [(first + i + 1) as f32, -((first + i + 1) as f32)])
}

fn unsupported(r: Result<Stream, OpenError>) -> bool {
    matches!(r, Err(OpenError::Unsupported { .. }))
}

#[test]
fn a_stream_plays_what_its_process_writes_and_closes_in_order() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let (p, drops) = ramp(0);
    let s = host.open(&output(), p).unwrap();
    let g = s.granted();
    assert_eq!(
        (g.rate, g.period_frames, g.max_frames_per_call, g.channels),
        (48_000, 512, 4096, 2)
    );
    assert_eq!(g.latency.output_device_frames, Some(480));
    let token = sim.token();
    // This thread has made no call yet: the first one primes it, and is silence that costs the song nothing.
    assert!(!runecraft_core::scope::thread_primed());
    let (status, pcm, _) = device_call(token, 512, 512);
    assert_eq!(status, 0);
    assert!(pcm[..1024].iter().all(|s| *s == 0.0), "the priming call");
    let (status, pcm, flags) = call(token, 512, 512);
    assert_eq!((status, flags), (0, 0));
    assert!(
        is_ramp(&pcm[..1024], 0),
        "the next call plays from the start"
    );
    assert!(
        pcm[1024..].iter().all(|s| *s == 9.0),
        "nothing past the buffer"
    );
    let (_, pcm, _) = call(token, 4096, 4096);
    assert!(
        is_ramp(&pcm[..8192], 512),
        "a locked screen's slice, in one piece"
    );
    let c = s.counters().read();
    assert_eq!((c.callbacks, c.frames, c.primes), (2, 4608, 1));
    s.close();
    assert_eq!(drops.load(SeqCst), 1);
    assert_eq!(
        sim.log(),
        "activate create initialize start observe stop uninitialize dispose unobserve deactivate"
    );
    let n = host.control.as_ref().unwrap().last_counts().unwrap();
    assert_eq!(
        (n.calls, n.refused, n.frames),
        (3, 0, 5120),
        "the priming call included"
    );
}

/// `mutant_ios_byte_capacity` fails this.
#[test]
fn a_buffer_that_does_not_fit_the_request_is_silenced_and_refused() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let s = host.open(&output(), ramp(0).0).unwrap();
    let token = sim.token();
    let (status, pcm, flags) = call(token, 512, 511);
    assert_eq!((status, flags), (PARAM_ERROR, 1 << 4));
    assert!(pcm[..1022].iter().all(|s| *s == 0.0));
    assert!(
        pcm[1022..].iter().all(|s| *s == 9.0),
        "nothing past what it holds"
    );
    assert_eq!(
        call(token, 4097, 4097).0,
        PARAM_ERROR,
        "above the granted slice"
    );
    let mut four = [9.0f32; 4];
    for (count, channels, data) in [
        (1, 1, four.as_mut_ptr()),
        (2, 2, four.as_mut_ptr()),
        (1, 2, null_mut()),
        (0, 2, four.as_mut_ptr()),
    ] {
        let buffers = [Buffer {
            channels,
            bytes: 16,
            data: data.cast(),
        }];
        let mut list = BufferList { count, buffers };
        // SAFETY: a live list. Its buffer is null or live.
        let status = unsafe { render(token as _, null_mut(), null(), 0, 2, &mut list) };
        assert_eq!(status, PARAM_ERROR);
    }
    // SAFETY: null is allowed.
    assert_eq!(
        unsafe { render(token as _, null_mut(), null(), 0, 2, null_mut()) },
        PARAM_ERROR
    );
    let (status, pcm, _) = call(token, 2, 2);
    assert!(
        status == 0 && is_ramp(&pcm[..4], 0),
        "no refused call reached the process"
    );
    s.close();
    let n = host.control.as_ref().unwrap().last_counts().unwrap();
    assert_eq!((n.calls, n.refused, n.frames), (8, 7, 2));
}

/// `mutant_ios_admission_bypassed` and `mutant_ios_stale_generation` fail this.
#[test]
fn a_late_callback_never_reaches_the_stream_that_took_its_place() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let old = {
        let s = host.open(&output(), ramp(0).0).unwrap();
        s.close();
        sim.token()
    };
    // Tests share the table: hold every free slot's successor until this one's is reused.
    let mut others = Vec::new();
    let next = loop {
        let s = host.open(&output(), ramp(1000).0).unwrap();
        if sim.token() & 0xff == old & 0xff {
            break s;
        }
        others.push(s);
        assert!(others.len() < 60, "the slot was never reused");
    };
    let token = sim.token();
    assert_ne!(token, old);
    let (status, pcm, flags) = call(old, 64, 64);
    assert_eq!((status, flags), (PARAM_ERROR, 1 << 4));
    assert!(pcm[..128].iter().all(|s| *s == 0.0));
    assert!(
        is_ramp(&call(token, 64, 64).1[..128], 1000),
        "the new stream lost nothing"
    );
    next.close();
    let n = host.control.as_ref().unwrap().last_counts().unwrap();
    assert_eq!(
        (n.calls, n.refused),
        (1, 0),
        "the late call is not the new stream's"
    );
}

/// `mutant_ios_drain_ignored` fails this.
#[test]
fn a_close_waits_for_the_callback_inside() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let (mut p, drops) = ramp(0);
    let ((inside, entered), (go, wait)) = (mpsc::channel(), mpsc::channel());
    p.hold = Some((inside, wait));
    let s = host.open(&output(), p).unwrap();
    let token = sim.token();
    let audio = std::thread::spawn(move || call(token, 64, 64));
    entered.recv().unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let told = closed.clone();
    let closer = std::thread::spawn(move || {
        s.close();
        told.store(true, SeqCst);
    });
    std::thread::sleep(Duration::from_millis(100));
    let early = closed.load(SeqCst) || drops.load(SeqCst) != 0;
    // Under the mutant the process is gone already: leave the audio thread where it is.
    assert!(!early, "closed with a callback inside");
    assert_eq!(
        call(token, 64, 64).0,
        PARAM_ERROR,
        "the gate is closed at once"
    );
    go.send(()).unwrap();
    assert!(
        is_ramp(&audio.join().unwrap().1[..128], 0),
        "the call inside finishes"
    );
    closer.join().unwrap();
    assert_eq!(drops.load(SeqCst), 1);
}

#[test]
fn a_teardown_that_is_not_confirmed_keeps_the_memory() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let (p, drops) = ramp(0);
    let s = host.open(&output(), p).unwrap();
    let token = sim.token();
    sim.set(|s| s.fail = Some("dispose"));
    s.close();
    assert_eq!(
        drops.load(SeqCst),
        1,
        "the process goes once no call is inside; the callback's own memory stays"
    );
    assert_eq!(host.control.as_ref().unwrap().last_counts(), None);
    assert_eq!(call(token, 64, 64).0, PARAM_ERROR);
    sim.set(|s| s.fail = None);
    let s = host.open(&output(), ramp(0).0).unwrap();
    assert_ne!(sim.token() & 0xff, token & 0xff, "its slot is not reused");
    s.close();

    // A callback that never leaves.
    let mut claim = Claim::reserve().unwrap();
    let (mut p, drops) = ramp(0);
    let granted = Granted::new(
        DeviceId("t".into()),
        Direction::Output,
        48_000,
        64,
        2,
        aethergate::SampleFormat::F32,
    );
    let ((inside, entered), (go, wait)) = (mpsc::channel(), mpsc::channel());
    p.hold = Some((inside, wait));
    let state = State {
        render: Render::alone(aethergate::runner::Runner::new(p, &granted, None), 2),
        tap: None,
    };
    claim.fill(64, state);
    claim.admit();
    let token = claim.token();
    let audio = std::thread::spawn(move || call(token, 64, 64).0);
    entered.recv().unwrap();
    assert!(claim.release(Duration::from_millis(20)).is_err());
    assert_eq!(drops.load(SeqCst), 0);
    go.send(()).unwrap();
    assert_eq!(audio.join().unwrap(), 0, "it still had valid memory");
}

#[test]
fn every_failed_step_undoes_the_ones_before_it() {
    let _alone = alone();
    for (step, undone) in [
        ("activate", "activate deactivate"),
        ("create", "activate create deactivate"),
        (
            "initialize",
            "activate create initialize dispose deactivate",
        ),
        (
            "start",
            "activate create initialize start stop uninitialize dispose deactivate",
        ),
    ] {
        let sim = Sim::new();
        sim.set(|s| s.fail = Some(step));
        let (p, drops) = ramp(0);
        let refused = sim.host().open(&output(), p);
        assert!(
            matches!(refused, Err(OpenError::Backend { code: -1, .. })),
            "{step}"
        );
        assert_eq!(sim.log(), undone);
        assert_eq!(drops.load(SeqCst), 1, "{step}");
        if step == "start" {
            assert_eq!(call(sim.token(), 8, 8).0, PARAM_ERROR);
        }
    }
}

/// `mutant_ios_rate_unchecked` fails this.
#[test]
fn a_unit_that_would_resample_is_refused_before_it_starts() {
    let _alone = alone();
    let sim = Sim::new();
    sim.set(|s| s.device_rate = Some(44_100.0));
    assert!(unsupported(sim.host().open(&output(), ramp(0).0)));
    assert_eq!(
        sim.log(),
        "activate create initialize uninitialize dispose deactivate"
    );
}

#[test]
fn the_rate_is_the_sessions_unless_the_app_may_change_it() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let mut req = output();
    req.rate = Want::Require(44_100);
    assert!(unsupported(host.open(&req, ramp(0).0)), "read-only");
    req.rate = Want::Prefer(44_100);
    assert_eq!(host.open(&req, ramp(0).0).unwrap().granted().rate, 48_000);
    req.rate = Want::AtMost(44_100);
    assert!(unsupported(host.open(&req, ramp(0).0)));
    assert!(!sim.log().contains("prefer"));

    req.rate = Want::Require(44_100);
    req.configure = Configure::MayConfigure;
    let first = host.open(&req, ramp(0).0).unwrap();
    assert_eq!(first.granted().rate, 44_100);
    let mut back = req.clone();
    back.rate = Want::Require(48_000);
    assert!(
        unsupported(host.open(&back, ramp(0).0)),
        "not under an open stream"
    );
    assert_eq!(call(sim.token(), 64, 64).0, 0, "which plays on");
    first.close();
    assert!(
        sim.log()
            .ends_with("dispose unobserve prefer 48000 deactivate"),
        "the wish is taken back"
    );
    assert_eq!(sim.0.lock().unwrap().rate, 48_000.0, "at the rate it had");

    sim.set(|s| s.obeys = false);
    assert!(
        unsupported(host.open(&req, ramp(0).0)),
        "a session that keeps its rate"
    );
    assert_eq!(sim.log(), "activate prefer 44100 prefer 48000 deactivate");
    for odd in [0.0, f64::NAN, 7999.0, 44_100.5] {
        sim.set(|s| s.rate = odd);
        assert!(unsupported(host.open(&output(), ramp(0).0)), "{odd}");
    }
}

#[test]
fn a_pause_stops_the_unit_and_a_resume_goes_on_at_the_next_frame() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let s = host.open(&output(), ramp(0).0).unwrap();
    let token = sim.token();
    call(token, 64, 64);
    sim.log();
    assert_eq!((s.pause(), s.pause()), (Ok(()), Ok(())));
    assert!(
        call(token, 64, 64).1[..128].iter().all(|s| *s == 0.0),
        "one already on its way"
    );
    assert_eq!((s.resume(), s.resume()), (Ok(()), Ok(())));
    assert_eq!(sim.log(), "stop activate start activate");
    assert!(is_ramp(&call(token, 64, 64).1[..128], 64));
    sim.set(|s| s.fail = Some("stop"));
    assert!(s.pause().is_err());
    assert!(
        is_ramp(&call(token, 64, 64).1[..128], 128),
        "a pause that failed plays on"
    );
}

#[test]
fn what_it_cannot_do_is_refused() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let mut bad: Vec<OpenRequest> = Vec::new();
    for change in [
        (|r: &mut OpenRequest| r.direction = Direction::Input) as fn(&mut OpenRequest),
        |r| r.mode = aethergate::Mode::Exclusive,
        |r| r.channels = Want::Require(1),
        |r| r.channels = Want::AtMost(1),
        |r| r.period_frames = Want::Require(256),
        |r| r.period_frames = Want::AtMost(256),
    ] {
        let mut r = output();
        change(&mut r);
        bad.push(r);
    }
    for r in &bad {
        assert!(unsupported(host.open(r, ramp(0).0)), "{r:?}");
    }
    let mut r = output();
    r.device = DeviceChoice::Id(DeviceId("other".into()));
    assert_eq!(
        host.open(&r, ramp(0).0).err(),
        Some(OpenError::NoSuchDevice)
    );
    sim.set(|s| s.max = Some(256));
    assert!(
        unsupported(host.open(&output(), ramp(0).0)),
        "slices shorter than the period"
    );
}

#[test]
fn the_devices_clock_is_passed_on_and_its_jumps_flagged() {
    let _alone = alone();
    struct Times(Arc<Mutex<Vec<(u64, u32)>>>);
    impl Process for Times {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            self.0
                .lock()
                .unwrap()
                .push((io.time.device_frame, io.time.flags));
        }
    }
    let sim = Sim::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = sim
        .host()
        .open(&output(), Box::new(Times(seen.clone())))
        .unwrap();
    let mut samples = [0.0f32; 128];
    let mut at = |sample_time: f64| {
        let buffers = [Buffer {
            channels: 2,
            bytes: 512,
            data: samples.as_mut_ptr().cast(),
        }];
        let mut list = BufferList { count: 1, buffers };
        let stamp = TimeStamp {
            sample_time,
            host_time: 0,
            rate_scalar: 1.0,
            word_clock: 0,
            smpte: [0; 6],
            flags: 1,
            reserved: 0,
        };
        // SAFETY: live values.
        assert_eq!(
            unsafe { render(sim.token() as _, null_mut(), &stamp, 0, 64, &mut list) },
            0
        );
    };
    runecraft_core::scope::prime_thread();
    at(100.0);
    at(164.0);
    at(300.0);
    at(0.0);
    s.pause().unwrap();
    s.resume().unwrap();
    at(5000.0);
    assert_eq!(
        *seen.lock().unwrap(),
        [(100, 0), (164, 0), (300, 1), (0, 2), (5000, 0)],
        "a pause is no skip of the clock"
    );
}

// ---------------------------------------------------------------------------------------------------------------
// What the session reports, through the real control path: interruption, lost route, new rate, reset.

fn route(reason: RouteChangeReason, rate: u32) -> SessionNotice {
    SessionNotice::RouteChanged {
        reason,
        now: SessionFormat {
            rate,
            period_frames: 512,
            channels: 2,
        },
    }
}

impl Sim {
    /// The OS reports `notice` to every observer.
    fn post(&self, notice: SessionNotice) {
        let observers: Vec<Notices> = {
            let s = self.0.lock().unwrap();
            s.notices.iter().map(|(_, n)| n.clone()).collect()
        };
        for n in observers {
            n.post(&notice);
        }
    }
    /// The stream's worker thread acts on a notice a moment later.
    fn until(&self, what: &str, done: impl Fn(&Script) -> bool) {
        for _ in 0..400 {
            if done(&self.0.lock().unwrap()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("never: {what}; log: {}", self.log());
    }
    fn until_logged(&self, steps: &str) {
        self.until(steps, |s| s.log.join(" ").ends_with(steps));
    }
}

fn recreating() -> OpenRequest {
    let mut req = output();
    req.on_change = OnChange::recreate();
    req
}

#[test]
fn an_interruption_stops_the_unit_and_only_a_resume_the_os_allows_starts_it() {
    let _alone = alone();
    let sim = Sim::new();
    let s = sim.host().open(&output(), ramp(0).0).unwrap();
    let token = sim.token();
    assert!(is_ramp(&call(token, 64, 64).1[..128], 0));
    sim.log();

    sim.post(SessionNotice::InterruptionBegan);
    sim.until_logged("stop");
    assert!(s.is_interrupted());
    assert!(
        call(token, 64, 64).1[..128].iter().all(|x| *x == 0.0),
        "a call on its way plays nothing"
    );
    // It ended, and the OS did not say to go on (the user hung up and is looking at the phone app).
    sim.post(SessionNotice::InterruptionEnded {
        should_resume: false,
    });
    std::thread::sleep(Duration::from_millis(60));
    assert!(s.is_interrupted(), "nothing starts sound on its own");
    assert_eq!(sim.log(), "stop");
    // The listener presses Play while another app still holds the device: refused, with the OS's code.
    sim.set(|s| s.fail = Some("activate"));
    assert!(matches!(
        s.resume(),
        Err(aethergate::HostError::Backend { code: -1, .. })
    ));
    assert!(s.is_interrupted());
    sim.set(|s| s.fail = None);
    sim.log();
    // The listener presses Play again and the device is free: the same unit goes on.
    s.resume().unwrap();
    sim.until_logged("activate activate start");
    sim.until("resumed", |_| !s.is_interrupted());
    assert!(
        is_ramp(&call(token, 64, 64).1[..128], 64),
        "on the same unit, at the next frame"
    );
    assert_eq!(s.grant().generation, 0, "the grant held");
    s.close();
}

#[test]
fn a_lost_route_recreates_a_stream_that_asked_for_it_and_ends_one_that_did_not() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    let s = host.open(&recreating(), ramp(0).0).unwrap();
    let old = sim.token();
    assert!(is_ramp(&call(old, 64, 64).1[..128], 0));
    sim.log();

    sim.post(route(RouteChangeReason::OldDeviceUnavailable, 48_000));
    sim.until_logged("stop uninitialize dispose activate create initialize start");
    sim.until("regranted", |_| s.grant().generation == 1);
    let new = sim.token();
    assert_ne!(new, old);
    assert_eq!(
        call(old, 64, 64).0,
        PARAM_ERROR,
        "the old unit's late call is refused"
    );
    // Headphones came off: the speaker stays quiet until the listener says so.
    assert!(s.is_held());
    assert!(call(new, 64, 64).1[..128].iter().all(|x| *x == 0.0));
    s.release_hold();
    assert!(
        is_ramp(&call(new, 64, 64).1[..128], 64),
        "the same song, at the next frame"
    );
    assert!(!s.is_stopped());
    s.close();

    // The default: the stream ends and says why.
    let s = host.open(&output(), ramp(0).0).unwrap();
    sim.log();
    sim.post(route(RouteChangeReason::OldDeviceUnavailable, 48_000));
    sim.until("ended", |_| s.is_stopped());
    assert!(matches!(s.ended_by(), Some(aethergate::Event::Lost(_))));
    assert!(call(sim.token(), 64, 64).1[..128].iter().all(|x| *x == 0.0));
    s.close();
    assert!(sim.log().ends_with("dispose unobserve deactivate"));
}

#[test]
fn a_new_rate_is_recreated_at_the_rate_the_request_needs_or_ends_the_stream() {
    let _alone = alone();
    let sim = Sim::new();
    let host = sim.host();
    // Other tests leave slots aside on purpose (a unit that could not be removed).
    let slots = crate::diagnostics().slots_in_use;
    let mut req = recreating();
    req.rate = Want::Require(48_000);
    req.configure = Configure::MayConfigure;
    let s = host.open(&req, ramp(0).0).unwrap();
    assert!(is_ramp(&call(sim.token(), 64, 64).1[..128], 0));
    sim.log();

    // A route at 44.1 kHz arrives. The app may set the session's rate, and the session takes the wish.
    sim.set(|s| s.rate = 44_100.0);
    sim.post(route(RouteChangeReason::NewDeviceAvailable, 44_100));
    sim.until_logged("activate prefer 48000 create initialize start");
    sim.until("regranted", |_| s.grant().generation == 1);
    assert_eq!(s.grant().rate, 48_000);
    assert!(!s.is_held(), "an arrival goes on by itself");
    assert!(
        is_ramp(&call(sim.token(), 64, 64).1[..128], 64),
        "nothing lost"
    );

    // The next route keeps its own rate. The song is not played at another speed: the stream ends.
    sim.set(|s| {
        s.rate = 44_100.0;
        s.obeys = false;
    });
    sim.post(route(RouteChangeReason::NewDeviceAvailable, 44_100));
    sim.until("ended", |_| s.is_stopped());
    assert!(matches!(
        s.ended_by(),
        Some(aethergate::Event::Changed {
            what: aethergate::Change::Rate(44_100),
            ..
        })
    ));
    s.close();
    assert_eq!(
        crate::diagnostics().slots_in_use,
        slots,
        "the unit that was never granted left nothing"
    );
}

#[test]
fn a_media_services_reset_builds_the_session_and_the_unit_again() {
    let _alone = alone();
    let sim = Sim::new();
    let s = sim.host().open(&recreating(), ramp(0).0).unwrap();
    assert!(is_ramp(&call(sim.token(), 64, 64).1[..128], 0));
    sim.log();
    // Every audio object is dead: removing the old unit fails, and its slot is kept aside for good.
    let before = crate::diagnostics().quarantined;
    sim.set(|s| s.fail = Some("dispose"));
    sim.post(SessionNotice::MediaServicesReset);
    sim.until_logged("stop uninitialize dispose activate create initialize start");
    sim.set(|s| s.fail = None);
    sim.until("regranted", |_| s.grant().generation == 1);
    assert_eq!(crate::diagnostics().quarantined, before + 1);
    s.release_hold();
    assert!(is_ramp(&call(sim.token(), 64, 64).1[..128], 64));
    s.close();
}

#[test]
fn a_paused_stream_stays_stopped_through_an_interruption_and_a_recreate() {
    let _alone = alone();
    let sim = Sim::new();
    let s = sim.host().open(&recreating(), ramp(0).0).unwrap();
    assert!(is_ramp(&call(sim.token(), 64, 64).1[..128], 0));
    sim.log();
    s.pause().unwrap();
    assert_eq!(sim.log(), "stop");

    sim.post(SessionNotice::InterruptionBegan);
    sim.until("interrupted", |_| s.is_interrupted());
    // The OS says to go on, but the listener had pressed Pause: nothing starts.
    sim.post(SessionNotice::InterruptionEnded {
        should_resume: true,
    });
    sim.until("resumed", |_| !s.is_interrupted());
    assert_eq!(
        sim.log(),
        "activate",
        "the session is back, the unit waits for Play"
    );

    sim.post(route(RouteChangeReason::OldDeviceUnavailable, 48_000));
    sim.until("regranted", |_| s.grant().generation == 1);
    assert_eq!(
        sim.log(),
        "uninitialize dispose activate create initialize",
        "built, not started"
    );
    s.release_hold();
    s.resume().unwrap();
    assert_eq!(sim.log(), "activate start");
    assert!(
        is_ramp(&call(sim.token(), 64, 64).1[..128], 64),
        "at the next frame"
    );
    s.close();
}

/// `mutant_ios_gap_uncounted` fails this.
#[test]
fn a_gap_in_the_device_clock_is_counted_as_starved_and_a_restart_is_not() {
    let (p, _) = ramp(0);
    let granted = Granted::new(
        DeviceId("t".into()),
        Direction::Output,
        48_000,
        64,
        2,
        aethergate::SampleFormat::F32,
    );
    let runner = aethergate::runner::Runner::new(p, &granted, None);
    let counters = runner.counters();
    let render = Render::alone(runner, 2);
    let mut out = [0.0; 128];
    let mut at = |frame: u64| {
        render.render(&mut out, Some(frame as f64), 1 + frame * 1_000_000 / 48);
        counters.read().starved
    };
    // The first call primes the thread, the second starts the clock.
    assert_eq!([at(0), at(64), at(128)], [0, 0, 0]);
    assert_eq!(at(320), 1, "two blocks were never asked for");
    assert_eq!(at(384), 1, "it goes on without another gap");
    assert_eq!(at(100), 1, "a clock that starts again is no gap");
    render.restart();
    assert_eq!(
        at(9_600),
        1,
        "the pause before a start on purpose is no gap"
    );
    assert_eq!(at(9_728), 2);
}
