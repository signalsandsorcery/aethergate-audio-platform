//! A stream opened with `OnChange::Recreate`, on the fake host (every OS): a broken grant on a device that can still
//! be reached opens the stream again behind the same `Stream` and `Process`, through the runner's one sequence
//! (`runner::recreate_or_break`). `OnChange::Stop` keeps the break, bit for bit. A moved system default moves a
//! `Recreate` stream that was opened on the default, and no other.

use std::sync::{Arc, Mutex};

use aethergate::{
    AfterLoss, CLOCK_RESET, Change, Configure, DISCONTINUITY, DeviceChoice, DeviceId, Direction,
    Event, EventSink, FakeDriver, FakeHost, Granted, Host, Io, OnChange, OpenRequest, Process,
    Script, Stream, Want,
};

/// What the process saw, in order: each `prepare` (rate, channels, generation) and each call (frames, flags).
#[derive(Clone, Debug, PartialEq, Eq)]
enum Seen {
    Prepare(u32, u16, u32),
    Call(usize, u32),
}

struct Rec {
    log: Arc<Mutex<Vec<Seen>>>,
    panic_in_prepare_at: Option<usize>,
    prepares: usize,
}

impl Process for Rec {
    fn prepare(&mut self, g: &Granted) {
        self.prepares += 1;
        if Some(self.prepares) == self.panic_in_prepare_at {
            panic!("injected panic in prepare");
        }
        self.log
            .lock()
            .unwrap()
            .push(Seen::Prepare(g.rate, g.channels, g.generation));
    }
    fn process(&mut self, io: &mut Io<'_>) {
        // The test's own log: the Vec has room reserved, and no allocation guard is installed here.
        if let Ok(mut l) = self.log.try_lock() {
            l.push(Seen::Call(io.frames, io.time.flags));
        }
        io.output.fill(1.0);
    }
}

fn rec(panic_in_prepare_at: Option<usize>) -> (Box<dyn Process>, Arc<Mutex<Vec<Seen>>>) {
    let log = Arc::new(Mutex::new(Vec::with_capacity(256)));
    (
        Box::new(Rec {
            log: log.clone(),
            panic_in_prepare_at,
            prepares: 0,
        }),
        log,
    )
}

fn req(on_change: OnChange) -> OpenRequest {
    let mut r = OpenRequest::new(Direction::Output);
    r.on_change = on_change;
    r
}

fn watched(host: &FakeHost) -> (aethergate::Watch, std::sync::mpsc::Receiver<Event>) {
    let (sink, rx) = EventSink::channel(16);
    (host.watch(sink).unwrap(), rx)
}

fn out() -> DeviceId {
    DeviceId("fake-out".into())
}

#[test]
fn a_rate_change_recreates_behind_the_same_stream() {
    let host = FakeHost::default();
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    d.change_rate(44_100);

    assert!(!s.is_stopped(), "a recreate is not a break");
    assert_eq!(s.ended_by(), None);
    assert_eq!(
        s.granted().rate,
        48_000,
        "granted() stays the opening grant"
    );
    let g = s.grant();
    assert_eq!((g.rate, g.generation), (44_100, 1));
    match rx.try_recv() {
        Ok(Event::Regranted { id, granted, cause }) => {
            assert_eq!(id, out());
            assert_eq!((granted.rate, granted.generation), (44_100, 1));
            assert_eq!(
                *cause,
                Event::Changed {
                    id: out(),
                    what: Change::Rate(44_100)
                }
            );
        }
        other => panic!("expected Regranted, got {other:?}"),
    }
    let after = d.tick(256, &[]);
    assert!(after.iter().all(|x| *x == 1.0), "the same process plays on");
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            Seen::Prepare(48_000, 2, 0),
            Seen::Call(256, 0),
            Seen::Prepare(44_100, 2, 1),
            Seen::Call(256, CLOCK_RESET | DISCONTINUITY),
        ],
        "prepare again with the new grant, no call between, the first call flagged \
         (`--cfg mutant_regrant_no_clock_reset` fails this)"
    );
    let c = s.counters().read();
    assert_eq!((c.regrants, c.late, c.recreates_coalesced), (1, 0, 0));
}

#[test]
fn stop_keeps_the_break_bit_for_bit() {
    // `--cfg mutant_recreate_under_stop` fails this.
    let host = FakeHost::default();
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::Stop), p).unwrap();
    d.tick(256, &[]);
    d.change_rate(44_100);
    let cause = Event::Changed {
        id: out(),
        what: Change::Rate(44_100),
    };
    assert!(s.is_stopped());
    assert_eq!(s.ended_by(), Some(cause.clone()));
    assert_eq!(rx.try_recv(), Ok(cause));
    assert!(d.tick(256, &[]).iter().all(|x| *x == 0.0));
    assert_eq!(log.lock().unwrap().len(), 2, "one prepare, one call");
    assert_eq!(s.grant().generation, 0);
    assert_eq!(s.counters().read().regrants, 0);
}

#[test]
fn a_require_the_new_rate_cannot_meet_ends_with_the_original_event() {
    let host = FakeHost::default();
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    let mut r = req(OnChange::recreate());
    r.rate = Want::Require(48_000);
    let (s, mut d) = host.open_manual(&r, p).unwrap();
    d.tick(256, &[]);
    d.change_rate(44_100);
    let cause = Event::Changed {
        id: out(),
        what: Change::Rate(44_100),
    };
    assert!(s.is_stopped(), "never a silent downgrade");
    assert_eq!(s.ended_by(), Some(cause.clone()));
    assert_eq!(rx.try_recv(), Ok(cause));
    assert!(d.tick(256, &[]).iter().all(|x| *x == 0.0));
    assert_eq!(log.lock().unwrap().len(), 2, "no second prepare");
    // And Configure::MayConfigure with the same Require recreates at 48 kHz (the fake may set it back).
    let (p, _log) = rec(None);
    r.configure = Configure::MayConfigure;
    let (s, mut d) = host.open_manual(&r, p).unwrap();
    d.change_rate(44_100);
    assert!(!s.is_stopped());
    assert_eq!((s.grant().rate, s.grant().generation), (48_000, 1));
}

#[test]
fn a_panic_in_prepare_ends_with_the_original_event() {
    let host = FakeHost::default();
    let (_w, _rx) = watched(&host);
    let (p, _log) = rec(Some(2));
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    d.request_reset();
    assert!(s.is_stopped());
    assert_eq!(s.ended_by(), Some(Event::ResetRequest(out())));
    assert_eq!(s.grant().generation, 0, "the failed grant is not reported");
    assert!(d.tick(256, &[]).iter().all(|x| *x == 0.0));
    s.close();
}

#[test]
fn a_lost_default_device_holds_on_the_new_default_until_the_app_releases_it() {
    // `--cfg mutant_hold_ignored` fails this.
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    d.lose();
    assert!(!s.is_stopped());
    assert!(s.is_held(), "Hold is the default under Recreate");
    let g = s.grant();
    assert_eq!((g.device.0.as_str(), g.generation), ("fake-speaker", 1));
    match rx.try_recv() {
        Ok(Event::Regranted { id, cause, .. }) => {
            assert_eq!(id.0, "fake-speaker");
            assert_eq!(*cause, Event::Lost(out()));
        }
        other => panic!("expected Regranted, got {other:?}"),
    }
    for _ in 0..3 {
        assert!(
            d.tick(256, &[]).iter().all(|x| *x == 0.0),
            "no frames reach the new device while held"
        );
    }
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            Seen::Prepare(48_000, 2, 0),
            Seen::Call(256, 0),
            Seen::Prepare(48_000, 2, 1),
        ],
        "prepared with the new grant, zero process calls until released"
    );
    s.release_hold();
    assert!(!s.is_held());
    assert!(d.tick(256, &[]).iter().all(|x| *x == 1.0));
    assert_eq!(
        log.lock().unwrap().last(),
        Some(&Seen::Call(256, CLOCK_RESET | DISCONTINUITY))
    );
    assert_eq!(s.counters().read().late, 0, "the hold is not a late call");
}

#[test]
fn continue_plays_on_the_new_default_and_a_device_chosen_by_id_still_breaks() {
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, _rx) = watched(&host);
    let (p, _log) = rec(None);
    let cont = OnChange::Recreate {
        after_lost_default: AfterLoss::Continue,
    };
    let (s, mut d) = host.open_manual(&req(cont), p).unwrap();
    d.lose();
    assert!(!s.is_held());
    assert!(d.tick(256, &[]).iter().all(|x| *x == 1.0));

    let (p, _log) = rec(None);
    let mut by_id = req(OnChange::recreate());
    by_id.device = DeviceChoice::Id(out());
    let (s, mut d) = host.open_manual(&by_id, p).unwrap();
    d.lose();
    assert!(s.is_stopped());
    assert_eq!(s.ended_by(), Some(Event::Lost(out())));
}

#[test]
fn a_change_during_a_recreate_opens_once_more_for_the_latest_state() {
    let host = FakeHost::default();
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    // The second change arrives between "stop the old calls" and "start the new".
    d.change_during_next_open(Change::Rate(96_000));
    d.change_rate(44_100);
    assert!(!s.is_stopped());
    let g = s.grant();
    assert_eq!(
        (g.rate, g.generation),
        (96_000, 1),
        "the latest state, one regrant"
    );
    assert_eq!(s.counters().read().recreates_coalesced, 1);
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|x| matches!(x, Seen::Prepare(..)))
            .count(),
        2,
        "the discarded open was never prepared"
    );
    match rx.try_recv() {
        Ok(Event::Regranted { granted, cause, .. }) => {
            assert_eq!(granted.rate, 96_000);
            assert_eq!(
                *cause,
                Event::Changed {
                    id: out(),
                    what: Change::Rate(96_000)
                }
            );
        }
        other => panic!("expected one Regranted, got {other:?}"),
    }
    assert!(
        rx.try_recv().is_err(),
        "one Regranted for the coalesced pair"
    );
}

#[test]
fn input_and_output_on_one_device_are_regranted_each_on_its_own() {
    // The contract: each stream recreates on its own, not as one step. A pair on one device can run for a moment
    // on different generations; the app pairs them by `generation` (each stream's `Regranted`).
    let host = FakeHost::default();
    let (_w, rx) = watched(&host);
    let (po, logo) = rec(None);
    let (pi, logi) = rec(None);
    let mut inr = OpenRequest::new(Direction::Input);
    inr.on_change = OnChange::recreate();
    let (so, mut dout) = host.open_manual(&req(OnChange::recreate()), po).unwrap();
    let (si, mut din) = host.open_manual(&inr, pi).unwrap();
    let silence = vec![0.0f32; 256 * 2];
    dout.tick(256, &[]);
    din.tick(256, &silence);
    // The device's rate changes once; each stream's notifier reports it.
    dout.change_rate(44_100);
    assert_eq!(
        (so.grant().generation, si.grant().generation),
        (1, 0),
        "between the two"
    );
    din.change_rate(44_100);
    assert_eq!((so.grant().rate, si.grant().rate), (44_100, 44_100));
    assert_eq!((so.grant().generation, si.grant().generation), (1, 1));
    let regranted = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|e| matches!(e, Event::Regranted { .. }))
        .count();
    assert_eq!(regranted, 2, "one Regranted per stream");
    dout.tick(256, &[]);
    din.tick(256, &silence);
    for log in [logo, logi] {
        assert_eq!(
            log.lock().unwrap().last(),
            Some(&Seen::Call(256, CLOCK_RESET | DISCONTINUITY))
        );
    }
}

fn speaker() -> DeviceId {
    DeviceId("fake-speaker".into())
}

fn moved() -> Event {
    Event::DefaultChanged {
        direction: Direction::Output,
    }
}

#[test]
fn a_moved_default_moves_the_stream_that_follows_it_and_plays_on() {
    // Headphones plugged in: the old device is still there. `--cfg mutant_default_move_holds` fails the runner's
    // own test of this rule; here the whole sequence runs.
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    // `recreate()` holds after a lost default device. Nothing is lost here.
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    d.move_default(&speaker());

    assert!(!s.is_stopped());
    assert_eq!(s.ended_by(), None);
    assert!(!s.is_held(), "nothing was lost, so nothing is held");
    let g = s.grant();
    assert_eq!((g.device.0.as_str(), g.generation), ("fake-speaker", 1));
    match rx.try_recv() {
        Ok(Event::Regranted { id, cause, .. }) => {
            assert_eq!(id, speaker());
            assert_eq!(*cause, moved());
        }
        other => panic!("expected Regranted, got {other:?}"),
    }
    assert!(
        d.tick(256, &[]).iter().all(|x| *x == 1.0),
        "the same process plays on, on the new default"
    );
    assert_eq!(
        *log.lock().unwrap(),
        vec![
            Seen::Prepare(48_000, 2, 0),
            Seen::Call(256, 0),
            Seen::Prepare(48_000, 2, 1),
            Seen::Call(256, CLOCK_RESET | DISCONTINUITY),
        ],
        "the clock rule of every recreate"
    );
    let c = s.counters().read();
    assert_eq!((c.regrants, c.late, c.recreates_coalesced), (1, 0, 0));
}

#[test]
fn two_default_notices_inside_one_block_make_one_recreate() {
    // `--cfg mutant_default_move_twice` fails this.
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, rx) = watched(&host);
    let (p, log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    // Three notices of one move and no call between them: the first, one while the device opens, one after the
    // stream started again.
    d.default_notice_during_next_open(Direction::Output);
    d.move_default(&speaker());
    d.default_notice(Direction::Output);

    let g = s.grant();
    assert_eq!((g.device.0.as_str(), g.generation), ("fake-speaker", 1));
    let c = s.counters().read();
    assert_eq!(
        (c.regrants, c.recreates_coalesced),
        (1, 0),
        "one open and one regrant"
    );
    assert!(matches!(rx.try_recv(), Ok(Event::Regranted { .. })));
    assert!(rx.try_recv().is_err(), "one Regranted for three notices");
    assert_eq!(
        log.lock()
            .unwrap()
            .iter()
            .filter(|x| matches!(x, Seen::Prepare(..)))
            .count(),
        2
    );
    assert!(d.tick(256, &[]).iter().all(|x| *x == 1.0));
}

/// The stream runs on "fake-out" as it was opened, and plays.
fn untouched(s: &Stream, d: &mut FakeDriver, why: &str) {
    assert!(!s.is_stopped(), "{why}");
    assert_eq!(s.ended_by(), None, "{why}");
    let g = s.grant();
    assert_eq!(
        (g.device.0.as_str(), g.generation),
        ("fake-out", 0),
        "{why}"
    );
    assert_eq!(s.counters().read().regrants, 0, "{why}");
    assert!(d.tick(256, &[]).iter().all(|x| *x == 1.0), "{why}");
}

#[test]
fn a_default_move_touches_no_stream_that_does_not_follow_it() {
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, rx) = watched(&host);

    let (p, _log) = rec(None);
    let mut by_id = req(OnChange::recreate());
    by_id.device = DeviceChoice::Id(out());
    let (s, mut d) = host.open_manual(&by_id, p).unwrap();
    d.move_default(&speaker());
    untouched(&s, &mut d, "a device chosen by id stays on it");

    let (p, _log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::Stop), p).unwrap();
    d.move_default(&speaker());
    untouched(&s, &mut d, "a move does not end a Stop stream");

    let (p, _log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.default_notice(Direction::Input);
    untouched(&s, &mut d, "an output stream ignores the input's default");

    assert!(
        rx.try_recv().is_err(),
        "a stream that is not touched posts nothing"
    );
}

#[test]
fn a_rate_change_on_the_new_default_is_reported_not_swallowed() {
    // `--cfg mutant_default_move_replaces_kept` fails this.
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, rx) = watched(&host);
    let (p, _log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    // While the stream opens on the new default, that device changes its rate, and then one more notice of the
    // move arrives. The later notice must not take the rate change's place.
    d.change_during_next_open(Change::Rate(44_100));
    d.default_notice_during_next_open(Direction::Output);
    d.move_default(&speaker());

    let g = s.grant();
    assert_eq!(
        (g.device.0.as_str(), g.rate, g.generation),
        ("fake-speaker", 44_100, 1)
    );
    assert_eq!(s.counters().read().recreates_coalesced, 1);
    match rx.try_recv() {
        Ok(Event::Regranted { id, granted, cause }) => {
            assert_eq!(id, speaker());
            assert_eq!(granted.rate, 44_100);
            assert_eq!(
                *cause,
                Event::Changed {
                    id: speaker(),
                    what: Change::Rate(44_100)
                }
            );
        }
        other => panic!("expected Regranted, got {other:?}"),
    }
    assert!(rx.try_recv().is_err());

    // Afterwards the new default is a device like any other.
    d.change_rate(48_000);
    let g = s.grant();
    assert_eq!((g.rate, g.generation), (48_000, 2));
    match rx.try_recv() {
        Ok(Event::Regranted { cause, .. }) => assert_eq!(
            *cause,
            Event::Changed {
                id: speaker(),
                what: Change::Rate(48_000)
            }
        ),
        other => panic!("expected Regranted, got {other:?}"),
    }
}

#[test]
fn a_default_notice_ahead_of_its_loss_is_the_loss() {
    // Headphones pulled out, and the OS says "the default moved" before "the device is lost".
    // `--cfg mutant_default_move_before_loss_plays` fails this.
    let host = FakeHost::new(Script::default().with_second_output());
    let (_w, rx) = watched(&host);
    let (p, _log) = rec(None);
    let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
    d.tick(256, &[]);
    d.lose_default_notice_first();

    assert!(!s.is_stopped());
    assert!(s.is_held(), "the speaker does not start");
    let g = s.grant();
    assert_eq!((g.device.0.as_str(), g.generation), ("fake-speaker", 1));
    match rx.try_recv() {
        Ok(Event::Regranted { id, cause, .. }) => {
            assert_eq!(id, speaker());
            assert_eq!(*cause, Event::Lost(out()), "reported as the loss it is");
        }
        other => panic!("expected Regranted, got {other:?}"),
    }
    assert!(rx.try_recv().is_err(), "one recreate for the two notices");
    assert!(d.tick(256, &[]).iter().all(|x| *x == 0.0));
    assert_eq!(s.counters().read().regrants, 1);

    // The same order on a device chosen by id: the move is not followed and the loss ends the stream, as before.
    let (p, _log) = rec(None);
    let mut by_id = req(OnChange::recreate());
    by_id.device = DeviceChoice::Id(out());
    let (s, mut d) = host.open_manual(&by_id, p).unwrap();
    d.lose_default_notice_first();
    assert!(s.is_stopped());
    assert_eq!(s.ended_by(), Some(Event::Lost(out())));
}

#[test]
fn moved_then_lost_and_lost_then_moved_give_the_same_events() {
    // One unplugged default device, its two notices in both orders.
    let run = |default_notice_first: bool| {
        let host = FakeHost::new(Script::default().with_second_output());
        let (_w, rx) = watched(&host);
        let (p, log) = rec(None);
        let (s, mut d) = host.open_manual(&req(OnChange::recreate()), p).unwrap();
        d.tick(256, &[]);
        if default_notice_first {
            d.lose_default_notice_first();
        } else {
            d.lose();
            d.default_notice(Direction::Output);
        }
        d.tick(256, &[]);
        let seen = log.lock().unwrap().clone();
        (
            rx.try_iter().collect::<Vec<_>>(),
            s.is_held(),
            s.grant(),
            seen,
        )
    };
    let (moved_first, lost_first) = (run(true), run(false));
    assert_eq!(moved_first, lost_first);
    assert_eq!(
        moved_first.0.len(),
        1,
        "one Regranted, whichever notice came first"
    );
    assert!(moved_first.1, "held in both orders");
}
