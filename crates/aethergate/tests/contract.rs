//! The device trait's contract, on the fake host (every OS): what an open grants and refuses, the callback's
//! guarantees, the events, close, and the driver-shaped calls a backend may not have.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aethergate::contract::Expect;
use aethergate::{
    CLOCK_RESET, Change, Configure, DISCONTINUITY, DeviceChoice, DeviceId, DeviceInfo, Direction,
    Event, EventSink, FakeHost, Granted, Host, HostError, Interruption, Io, IoTime, Mode, Offline,
    OpenError, OpenRequest, Process, RoleReport, Script, Stream, ThreadClass, Want, Watch,
};

/// Counts calls, fills its output with its call number, panics on call `panic_at`, records its drop.
struct Probe {
    calls: Arc<AtomicU64>,
    in_call: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    panic_at: u64,
}

impl Process for Probe {
    fn prepare(&mut self, _g: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        self.in_call.store(true, Ordering::SeqCst);
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if n == self.panic_at {
            self.in_call.store(false, Ordering::SeqCst);
            panic!("injected panic in process");
        }
        io.output.fill(n as f32);
        self.in_call.store(false, Ordering::SeqCst);
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

struct Handles {
    calls: Arc<AtomicU64>,
    in_call: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

fn probe(panic_at: u64) -> (Box<dyn Process>, Handles) {
    let h = Handles {
        calls: Arc::new(AtomicU64::new(0)),
        in_call: Arc::new(AtomicBool::new(false)),
        dropped: Arc::new(AtomicBool::new(false)),
    };
    let p = Probe {
        calls: h.calls.clone(),
        in_call: h.in_call.clone(),
        dropped: h.dropped.clone(),
        panic_at,
    };
    (Box::new(p), h)
}

fn out_req() -> OpenRequest {
    OpenRequest::new(Direction::Output)
}

#[test]
fn an_open_grants_what_it_can_and_refuses_what_it_cannot() {
    let host = FakeHost::default();
    let (p, _) = probe(0);
    let (s, _d) = host.open_manual(&out_req(), p).unwrap();
    let g = s.granted();
    assert_eq!(
        (g.rate, g.period_frames, g.channels, g.max_frames_per_call),
        (48_000, 256, 2, 256)
    );
    assert_eq!(g.device, DeviceId("fake-out".into()));

    let mut r = out_req();
    r.rate = Want::Prefer(22_050);
    let (s, _d) = host.open_manual(&r, probe(0).0).unwrap();
    assert_eq!(
        s.granted().rate,
        48_000,
        "an unmet Prefer is visible in the grant"
    );

    r.rate = Want::Require(22_050);
    assert!(matches!(
        host.open_manual(&r, probe(0).0),
        Err(OpenError::Unsupported { .. })
    ));

    let mut r = out_req();
    r.period_frames = Want::Require(16); // 333 us at 48 kHz
    assert!(matches!(
        host.open_manual(&r, probe(0).0),
        Err(OpenError::BelowFloor { .. })
    ));

    let mut r = out_req();
    r.channels = Want::Require(8);
    assert!(matches!(
        host.open_manual(&r, probe(0).0),
        Err(OpenError::Unsupported { .. })
    ));

    let mut r = out_req();
    r.device = DeviceChoice::Id(DeviceId("nope".into()));
    assert!(matches!(
        host.open_manual(&r, probe(0).0),
        Err(OpenError::NoSuchDevice)
    ));

    let busy = FakeHost::new(Script::default().with_exclusive_busy(true));
    let mut r = out_req();
    r.mode = Mode::Exclusive;
    assert!(matches!(
        busy.open_manual(&r, probe(0).0),
        Err(OpenError::Busy { .. })
    ));
}

#[test]
fn variable_deliveries_reach_process_within_the_grant() {
    let host = FakeHost::default();
    let (p, h) = probe(0);
    let (s, mut d) = host.open_manual(&out_req(), p).unwrap();
    for frames in [100usize, 256, 300, 700] {
        let out = d.tick(frames, &[]);
        assert_eq!(out.len(), frames * 2);
    }
    // 100 -> 1 call, 256 -> 1, 300 -> 2, 700 -> 3.
    assert_eq!(h.calls.load(Ordering::SeqCst), 7);
    assert_eq!(s.counters().splits.load(Ordering::Relaxed), 2);
    assert_eq!(s.counters().frames.load(Ordering::Relaxed), 1356);
}

#[test]
fn a_panic_poisons_the_stream_until_it_is_closed() {
    let host = FakeHost::default();
    let (p, h) = probe(2);
    let (s, mut d) = host.open_manual(&out_req(), p).unwrap();
    assert!(d.tick(256, &[]).iter().all(|x| *x == 1.0));
    assert!(
        d.tick(256, &[]).iter().all(|x| *x == 0.0),
        "the panicking call is silence"
    );
    assert!(s.is_poisoned());
    assert!(d.tick(256, &[]).iter().all(|x| *x == 0.0));
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        2,
        "process is never entered after the panic"
    );
    assert_eq!(s.counters().panics.load(Ordering::Relaxed), 1);
}

#[test]
fn a_rate_change_a_loss_and_a_reset_request_stop_the_stream_and_are_posted() {
    let host = FakeHost::default();
    let (sink, rx) = EventSink::channel(8);
    let _w = host.watch(sink).unwrap();
    for (i, expect) in [
        Event::Changed {
            id: DeviceId("fake-out".into()),
            what: Change::Rate(44_100),
        },
        Event::Lost(DeviceId("fake-out".into())),
        Event::ResetRequest(DeviceId("fake-out".into())),
    ]
    .into_iter()
    .enumerate()
    {
        let (p, h) = probe(0);
        let (s, mut d) = host.open_manual(&out_req(), p).unwrap();
        d.tick(256, &[]);
        match i {
            0 => d.change_rate(44_100),
            1 => d.lose(),
            _ => d.request_reset(),
        }
        assert!(s.is_stopped());
        assert!(d.tick(256, &[]).iter().all(|x| *x == 0.0));
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            1,
            "process is not entered after the break"
        );
        assert_eq!(rx.try_recv(), Ok(expect));
    }
}

#[test]
fn an_interruption_pauses_without_breaking_the_grant_and_a_resume_continues() {
    let host = FakeHost::default();
    let (sink, rx) = EventSink::channel(8);
    let _w = host.watch(sink).unwrap();
    let (p, h) = probe(0);
    let (s, mut d) = host.open_manual(&out_req(), p).unwrap();
    d.tick(256, &[]);
    d.interrupt(Interruption::Session);
    assert_eq!(
        rx.try_recv(),
        Ok(Event::Interrupted {
            id: DeviceId("fake-out".into()),
            why: Interruption::Session,
        })
    );
    assert!(!s.is_stopped(), "an interruption is not a broken grant");
    assert!(s.is_interrupted(), "the stream reports the interruption");
    assert!(
        d.tick(256, &[]).iter().all(|x| *x == 0.0),
        "silence while interrupted"
    );
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        1,
        "process is not called while interrupted"
    );
    d.resume();
    assert_eq!(
        rx.try_recv(),
        Ok(Event::Resumed(DeviceId("fake-out".into())))
    );
    d.tick(256, &[]);
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        2,
        "process runs again on the same grant"
    );
    assert!(!s.is_interrupted(), "and its end");
    assert!(!s.is_stopped());
}

#[test]
fn a_stopped_stream_says_what_ended_it_even_when_its_event_is_dropped() {
    let host = FakeHost::default();
    // A full channel: the break's event is dropped, and the stream still says why it stopped.
    let (sink, _rx) = EventSink::channel(1);
    assert!(sink.post(Event::Added(DeviceId("filler".into()))));
    let _w = host.watch(sink).unwrap();
    let (p, _h) = probe(0);
    let (s, mut d) = host.open_manual(&out_req(), p).unwrap();
    d.tick(256, &[]);
    assert_eq!(s.ended_by(), None, "the grant holds");
    d.change_rate(44_100);
    assert!(s.is_stopped());
    assert_eq!(
        s.ended_by(),
        Some(Event::Changed {
            id: DeviceId("fake-out".into()),
            what: Change::Rate(44_100),
        })
    );
    s.close();
}

#[test]
fn hot_plug_events_reach_the_watcher_and_a_full_channel_resyncs() {
    let host = FakeHost::default();
    let (sink, rx) = EventSink::channel(1);
    let w = host.watch(sink.clone()).unwrap();
    assert!(host.post(Event::Added(DeviceId("usb".into()))));
    assert!(!host.post(Event::Removed(DeviceId("usb".into()))), "full");
    assert_eq!(rx.try_recv(), Ok(Event::Added(DeviceId("usb".into()))));
    assert!(sink.take_resync());
    drop(w);
    assert!(
        !host.post(Event::Added(DeviceId("x".into()))),
        "no watcher after the drop"
    );
}

/// Close returns only when no call is in flight and none can start; the process is dropped then (timer mode).
#[test]
fn close_waits_for_the_call_in_flight_and_no_call_follows() {
    let host = FakeHost::default();
    let mut r = out_req();
    r.period_frames = Want::Require(48); // 1 ms
    let (p, h) = probe(0);
    let s = host.open(&r, p).unwrap();
    let t0 = std::time::Instant::now();
    while h.calls.load(Ordering::SeqCst) < 5 {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "the timer thread never called"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        s.counters().primes.load(Ordering::Relaxed) >= 1,
        "primed before its first call"
    );
    s.close();
    assert!(
        !h.in_call.load(Ordering::SeqCst),
        "close returned with a call in flight"
    );
    assert!(
        h.dropped.load(Ordering::SeqCst),
        "the process is dropped by close"
    );
    let after = h.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(h.calls.load(Ordering::SeqCst), after, "no call after close");
}

#[test]
fn offline_renders_on_the_callers_thread() {
    let (p, h) = probe(0);
    let mut off = Offline::new(48_000, 2, 128, p);
    let mut out = vec![0.0f32; 300 * 2];
    off.render(&mut out);
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        3,
        "300 frames in calls of at most 128"
    );
    assert!(out[..256].iter().all(|x| *x == 1.0) && out[256..512].iter().all(|x| *x == 2.0));
}

/// The driver-shaped calls a backend lacks answer Unsupported, never a stub.
#[test]
fn the_driver_shaped_calls_are_unsupported_where_absent() {
    let host = FakeHost::default();
    let id = DeviceId("fake-out".into());
    assert!(matches!(
        host.buffer_sizes(&id),
        Err(HostError::Unsupported { .. })
    ));
    assert!(matches!(
        host.clock_sources(&id),
        Err(HostError::Unsupported { .. })
    ));
    assert!(matches!(
        host.open_control_panel(&id),
        Err(HostError::Unsupported { .. })
    ));
}

/// The generic contract (`aethergate::contract`), run against the fake device: the same checks an OS backend runs
/// against its own.
#[test]
fn the_fake_device_keeps_the_generic_contract() {
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 22_050, 8, 48);
    aethergate::contract::all(&FakeHost::default(), &e);
}

/// The fake host, except that the first call after a silence of 40 ms or more is marked the way a backend that
/// forgot the stop was asked for would mark it: `mark` changes that call's time.
struct Forgetful {
    host: FakeHost,
    mark: fn(&mut IoTime),
}

/// Applies `mark` to a call that comes 40 ms or more after the one before.
struct MarkAfterSilence {
    inner: Box<dyn Process>,
    mark: fn(&mut IoTime),
    last: Option<Instant>,
}

impl Process for MarkAfterSilence {
    fn prepare(&mut self, g: &Granted) {
        self.inner.prepare(g);
    }
    fn process(&mut self, io: &mut Io<'_>) {
        let now = Instant::now();
        if self
            .last
            .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(40))
        {
            (self.mark)(&mut io.time);
        }
        self.last = Some(now);
        self.inner.process(io);
    }
}

impl Host for Forgetful {
    fn name(&self) -> &str {
        "forgetful"
    }
    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        self.host.devices()
    }
    fn watch(&self, sink: EventSink) -> Result<Watch, HostError> {
        self.host.watch(sink)
    }
    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let marked = MarkAfterSilence {
            inner: process,
            mark: self.mark,
            last: None,
        };
        self.host.open(req, Box::new(marked))
    }
}

/// The contract's pause check has teeth: a backend that flags the first call after a pause the app asked for
/// fails it.
#[test]
#[should_panic(expected = "carries no clock flag")]
fn a_backend_that_flags_a_pause_it_was_asked_for_fails_the_contract() {
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 22_050, 8, 48);
    let host = Forgetful {
        host: FakeHost::default(),
        mark: |t| t.flags |= DISCONTINUITY,
    };
    aethergate::contract::pauses_and_resumes(&host, &e);
}

/// Any clock flag fails it, not only a discontinuity: a backend that lets its device's restart at zero show as a
/// clock reset.
#[test]
#[should_panic(expected = "carries no clock flag")]
fn a_backend_that_shows_a_pause_it_was_asked_for_as_a_clock_reset_fails_the_contract() {
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 22_050, 8, 48);
    let host = Forgetful {
        host: FakeHost::default(),
        mark: |t| t.flags |= CLOCK_RESET,
    };
    aethergate::contract::pauses_and_resumes(&host, &e);
}

/// And so does one that reports frames lost across that pause.
#[test]
#[should_panic(expected = "reports no lost frames")]
fn a_backend_that_counts_a_pause_it_was_asked_for_as_lost_frames_fails_the_contract() {
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 22_050, 8, 48);
    let host = Forgetful {
        host: FakeHost::default(),
        mark: |t| t.lost_frames = 480,
    };
    aethergate::contract::pauses_and_resumes(&host, &e);
}

/// `Configure`: under `ReadOnly` (the default) the device's own rate is kept: a `Prefer` of another offered rate
/// falls back to it and a `Require` of one is refused; `MayConfigure` grants it.
#[test]
fn read_only_keeps_the_devices_rate_and_may_configure_changes_it() {
    let host = FakeHost::default();
    let mut r = out_req();
    r.rate = Want::Prefer(44_100);
    let (s, _d) = host.open_manual(&r, probe(0).0).unwrap();
    assert_eq!(
        s.granted().rate,
        48_000,
        "ReadOnly: the device's rate, not the wish"
    );
    r.rate = Want::Require(44_100);
    assert!(matches!(
        host.open_manual(&r, probe(0).0),
        Err(OpenError::Unsupported { .. })
    ));
    r.configure = Configure::MayConfigure;
    let (s, _d) = host.open_manual(&r, probe(0).0).unwrap();
    assert_eq!(s.granted().rate, 44_100, "MayConfigure: the required rate");
    r.rate = Want::Prefer(96_000);
    let (s, _d) = host.open_manual(&r, probe(0).0).unwrap();
    assert_eq!(s.granted().rate, 96_000, "MayConfigure: the preferred rate");
}

/// `ThreadClass::Normal` is reported as such, not as a refused promotion.
#[test]
fn a_normal_thread_class_is_reported_as_asked() {
    let host = FakeHost::default();
    let mut r = out_req();
    r.role = ThreadClass::Normal;
    let (s, _d) = host.open_manual(&r, probe(0).0).unwrap();
    assert!(
        matches!(&s.granted().role, RoleReport::Degraded { reason } if reason.contains("normal")),
        "{:?}",
        s.granted().role
    );
}

/// An event channel of no capacity is refused (it would be a rendezvous channel where every post is a resync).
#[test]
#[should_panic(expected = "at least one event")]
fn an_event_channel_of_no_capacity_is_refused() {
    let _ = EventSink::channel(0);
}

/// Writes silence.
struct Silence;

impl Process for Silence {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        io.output.fill(0.0);
    }
}

/// The fake device's own period is its script's: `AtMost` above it grants it, below it (and above the floor) refuses.
#[test]
fn at_most_a_period_below_the_fakes_refuses() {
    let host = FakeHost::new(Script::default());
    let (_, p0, _) = Script::default().defaults;
    let mut r = OpenRequest::new(Direction::Output);
    r.period_frames = Want::AtMost(p0 * 2);
    let s = host.open(&r, Box::new(Silence)).unwrap();
    assert_eq!(s.granted().period_frames, p0);
    s.close();
    r.period_frames = Want::AtMost(p0 / 2);
    assert!(matches!(
        host.open(&r, Box::new(Silence)),
        Err(OpenError::Unsupported { .. })
    ));
}
