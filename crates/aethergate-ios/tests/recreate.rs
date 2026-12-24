//! The iOS recreate wiring over a scripted unit, on any host: which notices recreate a stream, the device steps and
//! their order, and that an interruption keeps the grant.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aethergate::{
    AfterLoss, CLOCK_RESET, Change, DISCONTINUITY, DeviceId, Direction, Event, EventSink, Granted,
    Interruption, Io, OnChange, OpenError, OpenRequest, Process, SampleFormat,
};
use aethergate_ios::recreate::{
    Action, Notices, Opened, RemoteIo, Render, RouteChangeReason, SessionFormat, SessionNotice,
    action_for, open,
};

const WAIT: Duration = Duration::from_secs(10);

fn id() -> DeviceId {
    DeviceId("ios:avsession".into())
}

fn format(rate: u32, period_frames: u32, channels: u16) -> SessionFormat {
    SessionFormat {
        rate,
        period_frames,
        channels,
    }
}

const SPEAKER: SessionFormat = SessionFormat {
    rate: 48_000,
    period_frames: 256,
    channels: 2,
};

/// What the scripted unit was asked to do, and what it answers.
#[derive(Default)]
struct Script {
    calls: Vec<&'static str>,
    /// What each open grants, in order. The last one repeats. `None` refuses the open.
    opens: VecDeque<Option<SessionFormat>>,
    last: Option<SessionFormat>,
    refuse_resume: bool,
    /// Posted from inside the next open: the route changed again while the unit opened.
    during_next_open: Option<(Notices, SessionNotice)>,
    /// What each start was given, in order.
    renders: Vec<Render>,
}

#[derive(Clone, Default)]
struct Unit(Arc<Mutex<Script>>);

impl Unit {
    fn granting(formats: &[Option<SessionFormat>]) -> Unit {
        let unit = Unit::default();
        unit.0.lock().unwrap().opens = formats.iter().copied().collect();
        unit
    }

    fn calls(&self) -> Vec<&'static str> {
        self.0.lock().unwrap().calls.clone()
    }

    /// One render call of `frames` frames from the unit of the latest start, as the OS would make it. Returns the
    /// samples.
    fn render(&self, frames: usize, channels: usize, host_ns: u64) -> Vec<f32> {
        let latest = self.0.lock().unwrap().renders.len() - 1;
        self.render_from(latest, frames, channels, host_ns)
    }

    /// The same, from the unit of start number `start` (0 is the first).
    fn render_from(&self, start: usize, frames: usize, channels: usize, host_ns: u64) -> Vec<f32> {
        let render = self.0.lock().unwrap().renders[start].clone();
        let mut out = vec![9.0; frames * channels];
        render.render(&mut out, None, host_ns);
        out
    }
}

impl RemoteIo for Unit {
    fn open(&mut self, _req: &OpenRequest) -> Result<Granted, OpenError> {
        let (granted, during) = {
            let mut s = self.0.lock().unwrap();
            s.calls.push("open");
            let next = match s.opens.pop_front() {
                Some(next) => next,
                None => s.last,
            };
            s.last = next;
            (next, s.during_next_open.take())
        };
        if let Some((notices, notice)) = during {
            notices.post(&notice);
        }
        let f = granted.ok_or(OpenError::NoDevice)?;
        Ok(Granted::new(
            id(),
            Direction::Output,
            f.rate,
            f.period_frames,
            f.channels,
            SampleFormat::F32,
        ))
    }

    fn start(&mut self, render: Render) -> Result<(), OpenError> {
        let mut s = self.0.lock().unwrap();
        s.calls.push("start");
        s.renders.push(render);
        Ok(())
    }

    fn stop(&mut self) {
        self.0.lock().unwrap().calls.push("stop");
    }

    fn resume(&mut self) -> Result<(), OpenError> {
        let mut s = self.0.lock().unwrap();
        s.calls.push("resume");
        if s.refuse_resume {
            return Err(OpenError::NoDevice);
        }
        Ok(())
    }

    fn dispose(&mut self) {
        self.0.lock().unwrap().calls.push("dispose");
    }
}

/// What the process saw, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    /// Rate, channels, generation.
    Prepare(u32, u16, u32),
    /// Frames, flags.
    Call(usize, u32),
}

struct Rec {
    log: Arc<Mutex<Vec<Seen>>>,
    dropped: Arc<AtomicBool>,
}

impl Process for Rec {
    fn prepare(&mut self, g: &Granted) {
        self.log
            .lock()
            .unwrap()
            .push(Seen::Prepare(g.rate, g.channels, g.generation));
    }
    fn process(&mut self, io: &mut Io<'_>) {
        // The test's own log: the Vec has room reserved.
        if let Ok(mut l) = self.log.try_lock() {
            l.push(Seen::Call(io.frames, io.time.flags));
        }
        io.output.fill(1.0);
    }
}

impl Drop for Rec {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

struct Rig {
    unit: Unit,
    opened: Opened,
    events: Receiver<Event>,
    log: Arc<Mutex<Vec<Seen>>>,
    dropped: Arc<AtomicBool>,
}

impl Rig {
    fn new(on_change: OnChange, formats: &[Option<SessionFormat>]) -> Rig {
        let unit = Unit::granting(formats);
        let (sink, events) = EventSink::channel(16);
        let log = Arc::new(Mutex::new(Vec::with_capacity(256)));
        let dropped = Arc::new(AtomicBool::new(false));
        let process = Box::new(Rec {
            log: log.clone(),
            dropped: dropped.clone(),
        });
        let mut req = OpenRequest::new(Direction::Output);
        req.on_change = on_change;
        let opened = open(unit.clone(), &req, process, Some(sink)).expect("the first open");
        Rig {
            unit,
            opened,
            events,
            log,
            dropped,
        }
    }

    fn post(&self, notice: SessionNotice) {
        self.opened.notices.post(&notice);
    }

    fn next_event(&self) -> Event {
        self.events.recv_timeout(WAIT).expect("an event")
    }

    /// Waits for the worker to have made exactly these calls on the unit. An event can arrive before the last of
    /// them (a regrant is posted before the unit starts).
    fn expect_calls(&self, expected: &[&str]) {
        let end = Instant::now() + WAIT;
        while self.unit.calls() != expected && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(self.unit.calls(), expected);
    }

    fn seen(&self) -> Vec<Seen> {
        self.log.lock().unwrap().clone()
    }
}

fn recreate() -> OnChange {
    OnChange::Recreate {
        after_lost_default: AfterLoss::Continue,
    }
}

fn route(reason: RouteChangeReason, now: SessionFormat) -> SessionNotice {
    SessionNotice::RouteChanged { reason, now }
}

fn granted(f: SessionFormat) -> Granted {
    Granted::new(
        id(),
        Direction::Output,
        f.rate,
        f.period_frames,
        f.channels,
        SampleFormat::F32,
    )
}

#[test]
fn each_notice_maps_to_one_action() {
    use RouteChangeReason::{
        CategoryChange, NewDeviceAvailable, NoSuitableRouteForCategory, OldDeviceUnavailable,
        Override, RouteConfigurationChange, Unknown, WakeFromSleep,
    };
    let g = granted(SPEAKER);
    let lost = Action::Regrant(Event::Lost(id()));
    let changed = |what| Action::Regrant(Event::Changed { id: id(), what });

    // The device in use went away, whatever the new route's format is.
    assert_eq!(action_for(&route(OldDeviceUnavailable, SPEAKER), &g), lost);
    assert_eq!(
        action_for(&route(NoSuitableRouteForCategory, SPEAKER), &g),
        lost
    );
    assert_eq!(action_for(&SessionNotice::MediaServicesReset, &g), lost);

    // Any other reason is read by what the route gives now: rate first, then channels, then the period.
    for reason in [
        NewDeviceAvailable,
        CategoryChange,
        Override,
        WakeFromSleep,
        RouteConfigurationChange,
        Unknown,
    ] {
        assert_eq!(action_for(&route(reason, SPEAKER), &g), Action::Nothing);
        assert_eq!(
            action_for(&route(reason, format(44_100, 512, 1)), &g),
            changed(Change::Rate(44_100))
        );
        assert_eq!(
            action_for(&route(reason, format(48_000, 512, 1)), &g),
            changed(Change::Channels(1))
        );
        assert_eq!(
            action_for(&route(reason, format(48_000, 512, 2)), &g),
            changed(Change::Period(512))
        );
    }

    // An interruption is never a recreate.
    assert_eq!(
        action_for(&SessionNotice::InterruptionBegan, &g),
        Action::Interrupt(Interruption::Session)
    );
    assert_eq!(
        action_for(
            &SessionNotice::InterruptionEnded {
                should_resume: true
            },
            &g
        ),
        Action::Resume
    );
    assert_eq!(
        action_for(
            &SessionNotice::InterruptionEnded {
                should_resume: false
            },
            &g
        ),
        Action::Nothing
    );
}

#[test]
fn the_reason_numbers_are_the_os_numbers() {
    use RouteChangeReason::*;
    let table = [
        (0, Unknown),
        (1, NewDeviceAvailable),
        (2, OldDeviceUnavailable),
        (3, CategoryChange),
        (4, Override),
        (6, WakeFromSleep),
        (7, NoSuitableRouteForCategory),
        (8, RouteConfigurationChange),
        (5, Unknown),
        (99, Unknown),
    ];
    for (raw, reason) in table {
        assert_eq!(RouteChangeReason::from_raw(raw), reason, "{raw}");
    }
}

#[test]
fn a_new_route_at_another_rate_recreates_behind_the_same_stream() {
    let headphones = format(44_100, 256, 2);
    let rig = Rig::new(recreate(), &[Some(SPEAKER), Some(headphones)]);
    // The first call on a thread primes it and is silent; the next reaches the process.
    assert_eq!(rig.unit.render(256, 2, 0), vec![0.0; 512]);
    assert_eq!(rig.unit.render(256, 2, 5_333_333), vec![1.0; 512]);

    rig.post(route(RouteChangeReason::NewDeviceAvailable, headphones));
    let Event::Regranted {
        id: on,
        granted,
        cause,
    } = rig.next_event()
    else {
        panic!("expected a regrant");
    };
    assert_eq!(on, id());
    assert_eq!((granted.rate, granted.generation), (44_100, 1));
    assert_eq!(
        *cause,
        Event::Changed {
            id: id(),
            what: Change::Rate(44_100)
        }
    );
    // The old unit is stopped before it is disposed of, and the new one is opened before it is started.
    rig.expect_calls(&["open", "start", "stop", "dispose", "open", "start"]);

    let stream = &rig.opened.stream;
    assert!(!stream.is_stopped());
    assert_eq!(stream.grant().rate, 44_100);
    assert_eq!(stream.counters().regrants.load(Ordering::Relaxed), 1);

    // The same process runs on the new grant, and its first call there carries the clock reset.
    assert_eq!(rig.unit.render(256, 2, 1_000_000_000), vec![1.0; 512]);
    assert_eq!(
        rig.seen(),
        [
            Seen::Prepare(48_000, 2, 0),
            Seen::Call(256, 0),
            Seen::Prepare(44_100, 2, 1),
            Seen::Call(256, CLOCK_RESET | DISCONTINUITY),
        ]
    );
    assert_eq!(stream.counters().late.load(Ordering::Relaxed), 0);

    // A late call from the unit that was replaced is given silence and counted. It does not reach the process.
    assert_eq!(rig.opened.stale_calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        rig.unit.render_from(0, 256, 2, 1_010_000_000),
        vec![0.0; 512]
    );
    assert_eq!(rig.opened.stale_calls.load(Ordering::Relaxed), 1);
    assert_eq!(rig.seen().len(), 4);
}

#[test]
fn a_route_change_at_the_same_format_changes_nothing() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    rig.post(route(RouteChangeReason::NewDeviceAvailable, SPEAKER));
    // Work is done in order: the interruption after it shows the route change did nothing.
    rig.post(SessionNotice::InterruptionBegan);
    assert!(matches!(rig.next_event(), Event::Interrupted { .. }));
    assert_eq!(rig.unit.calls(), ["open", "start", "stop"]);
}

#[test]
fn a_lost_route_under_stop_ends_the_stream() {
    let rig = Rig::new(OnChange::Stop, &[Some(SPEAKER)]);
    rig.post(route(RouteChangeReason::OldDeviceUnavailable, SPEAKER));
    assert_eq!(rig.next_event(), Event::Lost(id()));
    let stream = &rig.opened.stream;
    assert!(stream.is_stopped());
    assert_eq!(stream.ended_by(), Some(Event::Lost(id())));
    // Nothing was stopped or opened: the app decides.
    assert_eq!(rig.unit.calls(), ["open", "start"]);
}

#[test]
fn a_lost_route_under_hold_waits_for_the_app() {
    let rig = Rig::new(
        OnChange::Recreate {
            after_lost_default: AfterLoss::Hold,
        },
        &[Some(SPEAKER)],
    );
    rig.unit.render(256, 2, 0);
    rig.post(route(RouteChangeReason::OldDeviceUnavailable, SPEAKER));
    assert!(matches!(rig.next_event(), Event::Regranted { .. }));
    rig.expect_calls(&["open", "start", "stop", "dispose", "open", "start"]);
    let stream = &rig.opened.stream;
    assert!(stream.is_held());
    // Headphones pulled out: nothing plays from the speaker until the app says so.
    assert_eq!(rig.unit.render(256, 2, 1_000_000_000), vec![0.0; 512]);
    assert_eq!(rig.unit.render(256, 2, 1_005_333_333), vec![0.0; 512]);
    stream.release_hold();
    assert_eq!(rig.unit.render(256, 2, 9_000_000_000), vec![1.0; 512]);
    assert_eq!(stream.counters().late.load(Ordering::Relaxed), 0);
}

#[test]
fn media_services_reset_recreates_the_stream() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    rig.post(SessionNotice::MediaServicesReset);
    let Event::Regranted { cause, .. } = rig.next_event() else {
        panic!("expected a regrant");
    };
    assert_eq!(*cause, Event::Lost(id()));
    rig.expect_calls(&["open", "start", "stop", "dispose", "open", "start"]);
}

#[test]
fn a_refused_open_ends_the_stream_with_the_event_that_broke_it() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER), None]);
    rig.post(route(RouteChangeReason::OldDeviceUnavailable, SPEAKER));
    assert_eq!(rig.next_event(), Event::Lost(id()));
    let stream = &rig.opened.stream;
    assert!(stream.is_stopped());
    assert_eq!(stream.ended_by(), Some(Event::Lost(id())));
    assert_eq!(
        rig.unit.calls(),
        ["open", "start", "stop", "dispose", "open"]
    );

    // An ended stream is not recreated by a later notice.
    rig.post(SessionNotice::MediaServicesReset);
    rig.post(SessionNotice::InterruptionBegan);
    assert!(rig.events.recv_timeout(Duration::from_millis(300)).is_err());
    assert_eq!(
        rig.unit.calls(),
        ["open", "start", "stop", "dispose", "open"]
    );
}

#[test]
fn a_change_during_the_open_is_coalesced_into_one_regrant() {
    let headphones = format(44_100, 256, 2);
    let car = format(48_000, 1024, 2);
    let rig = Rig::new(recreate(), &[Some(SPEAKER), Some(headphones), Some(car)]);
    rig.unit.0.lock().unwrap().during_next_open = Some((
        rig.opened.notices.clone(),
        route(RouteChangeReason::NewDeviceAvailable, car),
    ));
    rig.post(route(RouteChangeReason::NewDeviceAvailable, headphones));
    let Event::Regranted { granted, cause, .. } = rig.next_event() else {
        panic!("expected a regrant");
    };
    // One regrant, for the route as it is last: the open made for the headphones was discarded unstarted.
    assert_eq!((granted.period_frames, granted.generation), (1024, 1));
    assert_eq!(
        *cause,
        Event::Changed {
            id: id(),
            what: Change::Period(1024)
        }
    );
    rig.expect_calls(&[
        "open", "start", "stop", "dispose", "open", "dispose", "dispose", "open", "start",
    ]);
    let counters = rig.opened.stream.counters();
    assert_eq!(counters.regrants.load(Ordering::Relaxed), 1);
    assert_eq!(counters.recreates_coalesced.load(Ordering::Relaxed), 1);
    assert!(rig.events.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn an_interruption_keeps_the_grant() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    rig.unit.render(256, 2, 0);
    rig.unit.render(256, 2, 5_333_333);

    rig.post(SessionNotice::InterruptionBegan);
    assert_eq!(
        rig.next_event(),
        Event::Interrupted {
            id: id(),
            why: Interruption::Session
        }
    );
    let stream = &rig.opened.stream;
    assert!(stream.is_interrupted());
    // An ended interruption that says not to resume leaves the stream interrupted.
    rig.post(SessionNotice::InterruptionEnded {
        should_resume: false,
    });
    rig.post(SessionNotice::InterruptionEnded {
        should_resume: true,
    });
    assert_eq!(rig.next_event(), Event::Resumed(id()));
    assert!(!stream.is_interrupted());

    // The same unit: stopped and started again, never disposed of or opened.
    assert_eq!(rig.unit.calls(), ["open", "start", "stop", "resume"]);
    assert_eq!(stream.grant().generation, 0);
    assert_eq!(stream.counters().regrants.load(Ordering::Relaxed), 0);
    // A minute later the process runs again, and the gap is not a late call.
    assert_eq!(rig.unit.render(256, 2, 60_000_000_000), vec![1.0; 512]);
    assert_eq!(stream.counters().late.load(Ordering::Relaxed), 0);
    assert_eq!(
        rig.seen(),
        [
            Seen::Prepare(48_000, 2, 0),
            Seen::Call(256, 0),
            Seen::Call(256, 0),
        ]
    );
}

#[test]
fn play_ends_an_interruption_the_os_left_standing_and_is_nothing_otherwise() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    rig.unit.render(256, 2, 0);
    // Not interrupted: nothing to end.
    rig.opened.notices.play();
    rig.post(SessionNotice::InterruptionBegan);
    assert!(matches!(rig.next_event(), Event::Interrupted { .. }));
    rig.post(SessionNotice::InterruptionEnded {
        should_resume: false,
    });
    // The listener presses Play.
    rig.opened.notices.play();
    assert_eq!(rig.next_event(), Event::Resumed(id()));
    let stream = &rig.opened.stream;
    assert!(!stream.is_interrupted());
    // The same unit, resumed once: the first `play` did nothing.
    assert_eq!(rig.unit.calls(), ["open", "start", "stop", "resume"]);
    assert_eq!(stream.grant().generation, 0);
    // A second Play is nothing too.
    rig.opened.notices.play();
    assert_eq!(rig.unit.render(256, 2, 60_000_000_000), vec![1.0; 512]);
    assert_eq!(rig.unit.calls(), ["open", "start", "stop", "resume"]);
}

#[test]
fn a_route_lost_during_an_interruption_is_recreated_at_the_resume() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    rig.post(SessionNotice::InterruptionBegan);
    assert!(matches!(rig.next_event(), Event::Interrupted { .. }));
    // Headphones unplugged during a phone call: the session cannot be activated yet, so nothing is opened.
    rig.post(route(RouteChangeReason::OldDeviceUnavailable, SPEAKER));
    rig.post(route(
        RouteChangeReason::RouteConfigurationChange,
        format(48_000, 512, 2),
    ));
    rig.post(SessionNotice::InterruptionEnded {
        should_resume: true,
    });
    let Event::Regranted { cause, .. } = rig.next_event() else {
        panic!("expected a regrant");
    };
    // The lost device is kept over the later change of format.
    assert_eq!(*cause, Event::Lost(id()));
    assert_eq!(rig.next_event(), Event::Resumed(id()));
    assert!(!rig.opened.stream.is_interrupted());
    rig.expect_calls(&["open", "start", "stop", "stop", "dispose", "open", "start"]);
}

#[test]
fn a_unit_that_cannot_resume_is_recreated() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    rig.unit.0.lock().unwrap().refuse_resume = true;
    rig.post(SessionNotice::InterruptionBegan);
    assert!(matches!(rig.next_event(), Event::Interrupted { .. }));
    rig.post(SessionNotice::InterruptionEnded {
        should_resume: true,
    });
    let Event::Regranted { cause, .. } = rig.next_event() else {
        panic!("expected a regrant");
    };
    assert_eq!(*cause, Event::Lost(id()));
    assert_eq!(rig.next_event(), Event::Resumed(id()));
    rig.expect_calls(&[
        "open", "start", "stop", "resume", "stop", "dispose", "open", "start",
    ]);
}

#[test]
fn closing_stops_the_unit_and_drops_the_process() {
    let rig = Rig::new(recreate(), &[Some(SPEAKER)]);
    let Rig {
        unit,
        opened,
        dropped,
        ..
    } = rig;
    let Opened {
        stream,
        notices,
        stale_calls,
        ..
    } = opened;
    stream.close();
    assert!(dropped.load(Ordering::Acquire));
    assert_eq!(unit.calls(), ["open", "start", "stop", "dispose"]);
    // A notice after the close does nothing.
    notices.post(&SessionNotice::MediaServicesReset);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(unit.calls(), ["open", "start", "stop", "dispose"]);
    // A late call from the closed unit is given silence and counted.
    assert_eq!(unit.render(256, 2, 0), vec![0.0; 512]);
    assert_eq!(stale_calls.load(Ordering::Relaxed), 1);
}
