//! The contract every [`Host`] keeps, as checks a backend's own tests run against its host: open a real stream
//! through [`Host::open`], let real time pass, and assert what the trait promises. The fake device runs them
//! (`tests/contract.rs`), and so does every OS backend, against a device its test machine has (a loopback, a null sink).
//!
//! Each check panics (an `assert!`) on a broken promise, so call them from tests only. What the checks need to know
//! about the device is in [`Expect`].

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{
    AfterLoss, Configure, DeviceChoice, DeviceId, Direction, Event, EventSink, FLOOR_PERIOD_NS,
    Granted, Host, HostError, Io, OnChange, OpenError, OpenRequest, Process, Stream, Want,
};

/// What the checks may assume about the device a host opens.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Expect {
    /// The device to open (and its direction).
    pub device: DeviceChoice,
    /// The direction.
    pub direction: Direction,
    /// A sample rate the device does not offer at all (a `Require` of it must be refused).
    pub unsupported_rate: u32,
    /// A channel count above what the device has.
    pub too_many_channels: u16,
    /// A period, in frames, the device takes as asked (`Require`d by the playing checks).
    pub period_frames: u32,
    /// How long a check waits for a stream to reach its next call count before it fails.
    pub patience: Duration,
}

impl Expect {
    /// The device's expectations: open `device` in `direction`, with these facts.
    pub fn new(
        device: DeviceChoice,
        direction: Direction,
        unsupported_rate: u32,
        too_many_channels: u16,
        period_frames: u32,
    ) -> Expect {
        Expect {
            device,
            direction,
            unsupported_rate,
            too_many_channels,
            period_frames,
            patience: Duration::from_secs(10),
        }
    }

    fn request(&self) -> OpenRequest {
        let mut r = OpenRequest::new(self.direction);
        r.device = self.device.clone();
        r
    }
}

/// [`Probe`]'s `after` while it waits for a call: the next call writes what its time says there.
const ARMED: u64 = u64::MAX;
/// In [`Probe`]'s `after`, above the call's flags: the call reported lost frames.
const LOST: u64 = 1 << 32;

/// Counts its calls, records the largest call and whether a call is running, panics (with a fixed message, which
/// needs no allocation) on call `panic_at`, records its drop. Once `after` is [`ARMED`], the next call writes its
/// time flags there, and [`LOST`] if it reported lost frames.
struct Probe {
    after: Arc<AtomicU64>,
    calls: Arc<AtomicU64>,
    largest: Arc<AtomicU64>,
    in_call: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
    panic_at: u64,
}

impl Process for Probe {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        self.in_call.store(true, Ordering::SeqCst);
        // Before the call is counted, so whoever sees the count sees this too.
        let lost = if io.time.lost_frames == 0 { 0 } else { LOST };
        let seen = u64::from(io.time.flags) | lost;
        let _ = self
            .after
            .compare_exchange(ARMED, seen, Ordering::SeqCst, Ordering::SeqCst);
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        self.largest.fetch_max(io.frames as u64, Ordering::SeqCst);
        if n == self.panic_at {
            self.in_call.store(false, Ordering::SeqCst);
            panic!("the contract's injected panic");
        }
        io.output.fill(0.0);
        self.in_call.store(false, Ordering::SeqCst);
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

struct Handles {
    after: Arc<AtomicU64>,
    calls: Arc<AtomicU64>,
    largest: Arc<AtomicU64>,
    in_call: Arc<AtomicBool>,
    dropped: Arc<AtomicBool>,
}

fn probe(panic_at: u64) -> (Box<dyn Process>, Handles) {
    let h = Handles {
        after: Arc::default(),
        calls: Arc::default(),
        largest: Arc::default(),
        in_call: Arc::default(),
        dropped: Arc::default(),
    };
    let p = Probe {
        after: h.after.clone(),
        calls: h.calls.clone(),
        largest: h.largest.clone(),
        in_call: h.in_call.clone(),
        dropped: h.dropped.clone(),
        panic_at,
    };
    (Box::new(p), h)
}

fn wait_for(e: &Expect, what: &str, done: impl Fn() -> bool) {
    let t0 = Instant::now();
    while !done() {
        assert!(
            t0.elapsed() < e.patience,
            "the stream never reached: {what}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn open_ok<H: Host>(host: &H, r: &OpenRequest, p: Box<dyn Process>) -> Stream {
    match host.open(r, p) {
        Ok(s) => s,
        Err(e) => panic!(
            "{}: an open the device should grant was refused: {e}",
            host.name()
        ),
    }
}

/// The `Want` rules ([`Want`]'s docs): an unmet `Require` is refused, a `Prefer` below the floor falls back to at least
/// the floor, a `Prefer` the device lacks is granted as something else, and a refused open leaves nothing open.
pub fn negotiation<H: Host>(host: &H, e: &Expect) {
    let name = host.name();
    let mut r = e.request();
    r.rate = Want::Require(e.unsupported_rate);
    let (p, h) = probe(0);
    assert!(
        matches!(host.open(&r, p), Err(OpenError::Unsupported { .. })),
        "{name}: a required rate the device lacks is refused"
    );
    assert!(
        h.dropped.load(Ordering::SeqCst),
        "{name}: a refused open keeps nothing (its process is dropped)"
    );

    let mut r = e.request();
    r.period_frames = Want::Require(1);
    assert!(
        matches!(host.open(&r, probe(0).0), Err(OpenError::BelowFloor { .. })),
        "{name}: a required period below the floor is refused"
    );

    let mut r = e.request();
    r.period_frames = Want::Prefer(1);
    let s = open_ok(host, &r, probe(0).0);
    let g = s.granted().clone();
    s.close();
    let period_ns = u64::from(g.period_frames) * 1_000_000_000 / u64::from(g.rate.max(1));
    assert!(
        period_ns >= FLOOR_PERIOD_NS,
        "{name}: a Prefer below the floor falls back to the floor ({g:?})"
    );

    let mut r = e.request();
    r.rate = Want::Prefer(e.unsupported_rate);
    let s = open_ok(host, &r, probe(0).0);
    assert_ne!(
        s.granted().rate,
        e.unsupported_rate,
        "{name}: an unmet Prefer shows in the grant"
    );
    s.close();

    for c in [0, e.too_many_channels] {
        let mut r = e.request();
        r.channels = Want::Require(c);
        assert!(
            matches!(
                host.open(&r, probe(0).0),
                Err(OpenError::Unsupported { .. })
            ),
            "{name}: {c} required channels are refused"
        );
    }

    let mut r = e.request();
    r.configure = Configure::ReadOnly;
    r.rate = Want::Prefer(e.unsupported_rate);
    let s = open_ok(host, &r, probe(0).0);
    s.close();
    // AtMost: the device's own value when it is at most the limit, refused above it, BelowFloor below the floor.
    let s = open_ok(host, &e.request(), probe(0).0);
    let own = s.granted().clone();
    s.close();
    let mut r = e.request();
    r.period_frames = Want::AtMost(own.period_frames);
    r.rate = Want::AtMost(own.rate);
    let s = open_ok(host, &r, probe(0).0);
    let g = s.granted().clone();
    s.close();
    assert!(
        g.period_frames <= own.period_frames && g.rate == own.rate,
        "{name}: AtMost the device's own values grants them ({g:?} against {own:?})"
    );
    let mut r = e.request();
    r.period_frames = Want::AtMost(1);
    assert!(
        matches!(host.open(&r, probe(0).0), Err(OpenError::BelowFloor { .. })),
        "{name}: AtMost a period below the floor is refused"
    );
    let mut r = e.request();
    r.rate = Want::AtMost(own.rate - 1);
    assert!(
        matches!(
            host.open(&r, probe(0).0),
            Err(OpenError::Unsupported { .. })
        ),
        "{name}: AtMost a rate below the device's is refused"
    );
    let mut r = e.request();
    r.channels = Want::AtMost(0);
    assert!(
        matches!(
            host.open(&r, probe(0).0),
            Err(OpenError::Unsupported { .. })
        ),
        "{name}: AtMost 0 channels is refused"
    );
}

/// A stream plays: `process` is called with at most `max_frames_per_call` frames, the counters move, the first call
/// came after a priming, and `close` waits for a call in flight, drops the process and nothing is called after it.
pub fn plays_and_closes<H: Host>(host: &H, e: &Expect) {
    let name = host.name();
    let mut r = e.request();
    r.period_frames = Want::Require(e.period_frames);
    let (p, h) = probe(0);
    let s = open_ok(host, &r, p);
    let max = u64::from(s.granted().max_frames_per_call);
    wait_for(e, "five calls", || h.calls.load(Ordering::SeqCst) >= 5);
    let c = s.counters().read();
    assert!(
        c.frames > 0 && c.callbacks >= 5,
        "{name}: the counters move ({c:?})"
    );
    assert!(
        c.primes >= 1,
        "{name}: the thread was primed before its first call"
    );
    assert!(
        h.largest.load(Ordering::SeqCst) <= max,
        "{name}: no call exceeds max_frames_per_call"
    );
    s.close();
    assert!(
        !h.in_call.load(Ordering::SeqCst),
        "{name}: close returned with a call in flight"
    );
    assert!(
        h.dropped.load(Ordering::SeqCst),
        "{name}: close drops the process"
    );
    let after = h.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        after,
        "{name}: no call after close"
    );
}

/// A panic in `process` is caught: counted, the stream poisoned, `process` never entered again, and the host's
/// thread lives on (the stream still closes). Needs [`crate::runner::install_realtime_panic_hook`] when the
/// allocation guard is installed (it frees the panic's payload at the catch, outside the realtime scope).
///
/// Interruptions are not checked here: no backend can be made to interrupt on demand, so their forwarding
/// ([`crate::runner::RunnerControl::interrupt`]) is checked through the fake device only. So is a recreate
/// ([`crate::OnChange::Recreate`], `tests/recreate.rs`): its order is the runner's
/// ([`crate::runner::recreate_or_break`]), and a backend's part ([`crate::runner::Reopen`]) is checked on its device.
pub fn a_panic_poisons<H: Host>(host: &H, e: &Expect) {
    let name = host.name();
    let mut r = e.request();
    r.period_frames = Want::Require(e.period_frames);
    let (p, h) = probe(2);
    let s = open_ok(host, &r, p);
    wait_for(e, "the panic", || s.counters().read().panics == 1);
    assert!(s.is_poisoned(), "{name}: a panic poisons the stream");
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        2,
        "{name}: process is never entered after the panic"
    );
    // No crash log: a conformance check of a backend; a panic in close fails the check below.
    let closed = catch_unwind(AssertUnwindSafe(|| s.close()));
    assert!(closed.is_ok(), "{name}: a poisoned stream still closes");
}

/// A backend that can pause: no new call while paused, calls again after resuming, the same grant.
/// One that cannot says so and plays on.
///
/// The app asked for this stop, so the first call after it is not a gap: it carries no clock flag at all (no
/// [`crate::DISCONTINUITY`], no [`crate::CLOCK_RESET`], no [`crate::LOST_ESTIMATED`]) and no lost frames. Those are
/// for what nobody announced. A backend whose device starts counting from zero again re-bases its positions, so
/// the stream's clock goes on.
///
/// The same holds for a stop the system announces ([`crate::Event::Interrupted`], then [`crate::Event::Resumed`]).
/// A host cannot be made to interrupt through [`Host`], so that case stays a test of each backend, on its own
/// scripted device.
pub fn pauses_and_resumes<H: Host>(host: &H, e: &Expect) {
    let name = host.name();
    let mut r = e.request();
    r.period_frames = Want::Require(e.period_frames);
    let (p, h) = probe(0);
    let s = open_ok(host, &r, p);
    wait_for(e, "a first call", || h.calls.load(Ordering::SeqCst) >= 1);
    match s.pause() {
        Err(HostError::Unsupported { .. }) => return,
        other => assert_eq!(other, Ok(()), "{name}: a pause"),
    }
    assert_eq!(s.pause(), Ok(()), "{name}: pausing twice");
    // A call in flight may finish.
    std::thread::sleep(Duration::from_millis(50));
    let at = h.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        at,
        "{name}: no call while paused"
    );
    assert!(!s.is_stopped(), "{name}: a pause keeps the grant");
    h.after.store(ARMED, Ordering::SeqCst);
    assert_eq!(s.resume(), Ok(()), "{name}: a resume");
    wait_for(e, "a call after resuming", || {
        h.calls.load(Ordering::SeqCst) > at
    });
    let after = h.after.load(Ordering::SeqCst);
    assert_eq!(
        after & u64::from(u32::MAX),
        0,
        "{name}: the first call after a pause the app asked for carries no clock flag"
    );
    assert_eq!(
        after & LOST,
        0,
        "{name}: the first call after a pause the app asked for reports no lost frames"
    );
    assert_eq!(s.pause(), Ok(()), "{name}: a second pause");
    s.close();
    assert!(
        h.dropped.load(Ordering::SeqCst),
        "{name}: a paused stream closes"
    );
}

/// What [`Host::current`] reads is what a plain open is granted, where the backend can read it.
pub fn current_matches_an_open<H: Host>(host: &H, e: &Expect) {
    let name = host.name();
    let now = match host.current(&e.device, e.direction) {
        Err(HostError::Unsupported { .. }) => return,
        other => other.unwrap_or_else(|x| panic!("{name}: the current settings: {x}")),
    };
    let s = open_ok(host, &e.request(), probe(0).0);
    let g = s.granted();
    assert_eq!(
        (now.rate, now.period_frames, now.channels),
        (g.rate, g.period_frames, g.channels),
        "{name}: the current settings are a plain open's"
    );
    s.close();
}

/// Records its first calls' device times: each one's time, and the clock when the call began.
struct Placed {
    direction: Direction,
    now_ns: fn() -> u64,
    seen: Arc<[(AtomicU64, AtomicU64); 16]>,
    calls: Arc<AtomicU64>,
}

impl Process for Placed {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        let n = self.calls.load(Ordering::SeqCst);
        if let Some((at, now)) = self.seen.get(n as usize) {
            now.store((self.now_ns)(), Ordering::SeqCst);
            at.store(io.time.device_ns.unwrap_or(u64::MAX), Ordering::SeqCst);
            self.calls.store(n + 1, Ordering::SeqCst);
        }
        if self.direction != Direction::Input {
            io.output.fill(0.0);
        }
    }
}

/// Not in [`all`], because this crate reads no clock of the system: a backend's tests give theirs as `now_ns`
/// (`runecraft_rt::clock`, in nanoseconds). A call's [`crate::IoTime::device_ns`] is on it and on the right side of the
/// call: an output's first frame is heard after it, an input's was captured before it, neither by more than two seconds;
/// and it never goes back. Every call after the first carries one: the first can come before the device's clock runs. A
/// backend that does not grant [`Granted::device_time`] gives none.
pub fn device_times_are_on_the_hosts_clock<H: Host>(host: &H, e: &Expect, now_ns: fn() -> u64) {
    /// Two readings of the clock in one call are this close, at the worst.
    const READING_NS: u64 = 5_000_000;
    const FAR_NS: u64 = 2_000_000_000;
    let name = host.name();
    let seen: Arc<[(AtomicU64, AtomicU64); 16]> = Arc::default();
    let calls = Arc::new(AtomicU64::new(0));
    let p = Placed {
        direction: e.direction,
        now_ns,
        seen: seen.clone(),
        calls: calls.clone(),
    };
    let s = open_ok(host, &e.request(), Box::new(p));
    wait_for(e, "sixteen calls", || {
        calls.load(Ordering::SeqCst) == seen.len() as u64
    });
    let granted = s.granted().device_time;
    s.close();
    let mut last = 0;
    for (n, (at, now)) in seen.iter().enumerate() {
        let (at, now) = (at.load(Ordering::SeqCst), now.load(Ordering::SeqCst));
        if at == u64::MAX {
            assert!(
                n == 0 || !granted,
                "{name}: device times were granted and call {n} has none"
            );
            continue;
        }
        assert!(granted, "{name}: a device time that was not granted");
        let (early, late) = match e.direction {
            Direction::Input => (FAR_NS, READING_NS),
            _ => (READING_NS, FAR_NS),
        };
        assert!(
            at + early >= now && at <= now + late,
            "{name}: a device time on the host's clock, on its side of the call: {at} at {now}"
        );
        assert!(at >= last, "{name}: device times go back: {last}, {at}");
        last = at;
    }
    assert!(
        !granted || last > 0,
        "{name}: device times were granted and none came"
    );
}

/// A backend's scripted device, for the checks no real device can be asked for: [`Host`] has no call that breaks a
/// stream. Each check takes a fresh bench, with at least two devices of the direction under test; the stream opened on
/// [`DeviceChoice::Default`] runs on the first default.
pub trait Bench {
    /// The host under test.
    type Host: Host;
    /// The host, on the scripted device.
    fn host(&self) -> &Self::Host;
    /// The system ends the streams on the default device while the device stays in the list and stays the default (its
    /// format was changed, its driver restarted).
    fn end_while_listed(&self);
    /// The default device is pulled out: it leaves the list, another becomes the default, and its streams end.
    fn unplug(&self);
    /// How many times a device has been started, over every stream, or `None` where the script cannot tell.
    fn starts(&self) -> Option<u64>;
}

fn sink<H: Host>(host: &H) -> (crate::Watch, std::sync::mpsc::Receiver<Event>) {
    let (sink, events) = EventSink::channel(64);
    let watch = host
        .watch(sink)
        .unwrap_or_else(|x| panic!("{}: a watch: {x}", host.name()));
    (watch, events)
}

/// Wait for a posted event that `want` picks.
fn wait_event(
    e: &Expect,
    name: &str,
    events: &std::sync::mpsc::Receiver<Event>,
    what: &str,
    want: impl Fn(&Event) -> bool,
) -> Event {
    let end = Instant::now() + e.patience;
    loop {
        let left = end.saturating_duration_since(Instant::now());
        match events.recv_timeout(left) {
            Ok(event) if want(&event) => return event,
            Ok(_) => {}
            Err(_) => panic!("{name}: never posted: {what}"),
        }
    }
}

/// A stream that stops on a change ([`OnChange::Stop`]) says why it ended, by where its device is now:
/// - **still listed**: [`Event::ResetRequest`], or [`Event::Changed`] from a backend that knows what changed. Opening
///   the same device again is expected to work, so it is never [`Event::Lost`];
/// - **gone from the list**: [`Event::Lost`].
///
/// Either way the same event is posted to the watch, and `process` is not called again.
pub fn a_broken_stream_says_why<B: Bench>(bench: impl Fn() -> B, e: &Expect) {
    for unplugged in [false, true] {
        let b = bench();
        let host = b.host();
        let name = host.name();
        let (_watch, events) = sink(host);
        let mut r = e.request();
        r.device = DeviceChoice::Default;
        r.on_change = OnChange::Stop;
        let (p, h) = probe(0);
        let s = open_ok(host, &r, p);
        let id: DeviceId = s.granted().device.clone();
        wait_for(e, "a first call", || h.calls.load(Ordering::SeqCst) >= 1);
        match unplugged {
            true => b.unplug(),
            false => b.end_while_listed(),
        }
        wait_for(e, "the end of a broken stream", || s.is_stopped());
        let why = s
            .ended_by()
            .unwrap_or_else(|| panic!("{name}: a broken stream says why it ended"));
        if unplugged {
            assert_eq!(
                why,
                Event::Lost(id),
                "{name}: a device gone from the list is lost"
            );
        } else {
            let kept = match &why {
                Event::ResetRequest(on) | Event::Changed { id: on, .. } => *on == id,
                _ => false,
            };
            assert!(
                kept,
                "{name}: a stream that ended with its device still listed asks for a reset, not {why:?}"
            );
        }
        wait_event(e, name, &events, "the event a stream ended with", |x| {
            *x == why
        });
        // A call in flight may finish.
        std::thread::sleep(Duration::from_millis(50));
        let at = h.calls.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            h.calls.load(Ordering::SeqCst),
            at,
            "{name}: no call after the end"
        );
        s.close();
    }
}

/// A stream recreated under [`AfterLoss::Hold`] rests on its new device until [`Stream::release_hold`]: `process` is
/// not called, and an input's new device is not even started, so no microphone the app did not choose is captured.
/// Released, the stream runs, on a device started once more.
pub fn a_held_stream_rests<B: Bench>(bench: impl Fn() -> B, e: &Expect) {
    let b = bench();
    let host = b.host();
    let name = host.name();
    let (_watch, events) = sink(host);
    let mut r = e.request();
    r.device = DeviceChoice::Default;
    r.on_change = OnChange::Recreate {
        after_lost_default: AfterLoss::Hold,
    };
    let (p, h) = probe(0);
    let s = open_ok(host, &r, p);
    wait_for(e, "a first call", || h.calls.load(Ordering::SeqCst) >= 1);
    let started = b.starts();
    b.unplug();
    wait_event(e, name, &events, "a new grant after the loss", |x| {
        matches!(x, Event::Regranted { .. })
    });
    assert!(s.is_held(), "{name}: held after the default was lost");
    let at = h.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        h.calls.load(Ordering::SeqCst),
        at,
        "{name}: no call while held"
    );
    if e.direction == Direction::Input {
        assert_eq!(
            b.starts(),
            started,
            "{name}: a held input's new device is not started"
        );
    }
    s.release_hold();
    wait_for(e, "a call after the hold", || {
        h.calls.load(Ordering::SeqCst) > at
    });
    if e.direction == Direction::Input {
        assert_eq!(
            b.starts(),
            started.map(|n| n + 1),
            "{name}: a released input's new device is started once"
        );
    }
    s.close();
}

/// Every check that needs a scripted device. A backend's own tests run this beside [`all`].
pub fn all_scripted<B: Bench>(bench: impl Fn() -> B, e: &Expect) {
    a_broken_stream_says_why(&bench, e);
    a_held_stream_rests(&bench, e);
}

/// Every check above that a real device can pass too. With a scripted device, run [`all_scripted`] as well.
pub fn all<H: Host>(host: &H, e: &Expect) {
    negotiation(host, e);
    plays_and_closes(host, e);
    a_panic_poisons(host, e);
    pauses_and_resumes(host, e);
    current_matches_an_open(host, e);
}
