//! What can happen to a playing stream on iOS, on the simulator's real audio unit and session.
//!
//! Each case plays generated markers through the RemoteIO host, makes one thing happen, and writes what the device
//! was given. The session's notifications are posted by the shell to the real notification center, so the host's
//! own observers hear them; where the simulator can raise the real thing (the background, another app's session,
//! a new rate) the case uses it and says so. The tap silences every buffer after it is captured.
use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aethergate::{
    Change, Configure, Direction, Event, Granted, Host, Io, OnChange, OpenRequest, Process, Stream,
    Want,
};
use aethergate_ios::{IosAudioConfig, IosHost, Tap, TapCall, diagnostics};

unsafe extern "C" {
    fn hooks_install();
    fn hooks_enter();
    fn hooks_exit();
    fn hooks_allocs() -> u64;
    fn hooks_locks() -> u64;
    fn hooks_units() -> i32;
    /// Posts a session notification: 1 interruption began, 2 ended (`a`: its options), 3 route change (`a`: its
    /// reason), 4 media services were reset.
    fn shell_post(what: i32, a: u64);
    /// Real notifications of that kind heard so far (those of `shell_post` are not counted).
    fn shell_seen(what: i32) -> u64;
    /// 1 while the app is in the background.
    fn shell_background() -> i32;
    /// Asks the session for a rate. 0, or the error's code.
    fn shell_prefer_rate(rate: f64) -> i32;
    /// The session's rate now.
    fn shell_rate() -> f64;
}

const BEGAN: i32 = 1;
const ENDED: i32 = 2;
const ROUTE: i32 = 3;
const RESET: i32 = 4;
/// `AVAudioSessionRouteChangeReason`.
const NEW_DEVICE: u64 = 1;
const OLD_DEVICE_GONE: u64 = 2;
const CONFIGURATION: u64 = 8;

const LIMIT: u64 = 65_536;
/// The frames one case may play.
const SPAN: u64 = 4 * LIMIT;

/// The marker of frame `g`, counted over all cases: exact in f32, at most 1/8, never zero.
fn marker(g: u64) -> [f32; 2] {
    let (base, p) = (g / LIMIT * LIMIT, g % LIMIT);
    let scale = (1u64 << 25) as f32;
    [
        (base + p + 1) as f32 / scale,
        -((base + LIMIT - p) as f32 / scale),
    ]
}

#[derive(Default)]
struct Heard {
    /// Frames the song has given.
    at: AtomicU64,
    prepares: AtomicU32,
    rate: AtomicU32,
    /// Every flag a call has carried.
    flags: AtomicU32,
}

struct Song {
    from: u64,
    heard: Arc<Heard>,
}

impl Process for Song {
    fn prepare(&mut self, g: &Granted) {
        self.heard.prepares.fetch_add(1, Relaxed);
        self.heard.rate.store(g.rate, Relaxed);
    }
    fn process(&mut self, io: &mut Io<'_>) {
        let at = self.heard.at.load(Relaxed);
        let pairs = io.output.as_chunks_mut::<2>().0;
        for (i, pair) in pairs.iter_mut().take(io.frames).enumerate() {
            let p = at + i as u64;
            if p < SPAN {
                *pair = marker(self.from + p);
            }
        }
        self.heard.flags.fetch_or(io.time.flags, Relaxed);
        self.heard.at.store(at + io.frames as u64, Release);
    }
}

const CALLS: usize = 16_384;
const SAMPLES: usize = 2 * 2 * SPAN as usize;

struct Capture {
    samples: UnsafeCell<Box<[f32]>>,
    used: AtomicUsize,
    n: AtomicUsize,
    overflow: AtomicUsize,
    /// Calls that allocated, and lock calls inside any call.
    allocating: AtomicU64,
    locks: AtomicU64,
    before: [AtomicU64; 2],
}
// SAFETY: one writer, the audio thread; the reader comes after the drain.
unsafe impl Sync for Capture {}

fn hooks() -> [u64; 2] {
    // SAFETY: plain reads.
    unsafe { [hooks_allocs(), hooks_locks()] }
}

impl Tap for Capture {
    fn enter(&self) {
        for (b, n) in self.before.iter().zip(hooks()) {
            b.store(n, Relaxed);
        }
        // SAFETY: stores this thread.
        unsafe { hooks_enter() };
    }
    fn block(&self, call: TapCall, samples: &[f32]) {
        let (at, n) = (self.used.load(Relaxed), self.n.load(Relaxed));
        if n >= CALLS || at + samples.len() > SAMPLES || call.bytes < samples.len() * 4 {
            self.overflow.fetch_add(1, Relaxed);
            return;
        }
        // SAFETY: the only writer.
        unsafe { (&mut *self.samples.get())[at..at + samples.len()].copy_from_slice(samples) };
        self.used.store(at + samples.len(), Relaxed);
        self.n.store(n + 1, Release);
    }
    fn exit(&self) {
        // SAFETY: clears the thread.
        unsafe { hooks_exit() };
        let now = hooks();
        if now[0] != self.before[0].load(Relaxed) {
            self.allocating.fetch_add(1, Relaxed);
        }
        self.locks
            .fetch_add(now[1] - self.before[1].load(Relaxed), Relaxed);
    }
}

struct Lab<'a> {
    host: IosHost,
    dir: &'a Path,
    report: Mutex<String>,
}

fn post(what: i32, a: u64) {
    // SAFETY: the shell's function; any thread.
    unsafe { shell_post(what, a) }
}
fn seen(what: i32) -> u64 {
    // SAFETY: a plain read.
    unsafe { shell_seen(what) }
}
fn in_background() -> bool {
    // SAFETY: a plain read.
    unsafe { shell_background() == 1 }
}
fn session_rate() -> u32 {
    // SAFETY: reads the session.
    unsafe { shell_rate() as u32 }
}
fn units() -> i32 {
    // SAFETY: a plain read.
    unsafe { hooks_units() }
}
fn wait(what: impl Fn() -> bool, limit_ms: u64) -> bool {
    let began = Instant::now();
    while !what() {
        if began.elapsed() > Duration::from_millis(limit_ms) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    true
}
fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// One open stream and what the case found.
struct Case<'a> {
    lab: &'a Lab<'a>,
    name: &'static str,
    index: u64,
    s: Stream,
    heard: Arc<Heard>,
    capture: Arc<Capture>,
    checks: Vec<(String, bool)>,
    /// How long each wait took, in milliseconds.
    times: Vec<(String, u128)>,
    notes: Vec<String>,
    began: Instant,
    /// Times the unit was started: the calls that may allocate (a new audio thread primes itself once).
    starts: u64,
    units_before: i32,
}

impl<'a> Case<'a> {
    fn open(
        lab: &'a Lab<'a>,
        name: &'static str,
        index: u64,
        req: &OpenRequest,
    ) -> Result<Case<'a>, String> {
        let capture = Arc::new(Capture {
            samples: UnsafeCell::new(vec![0.0; SAMPLES].into()),
            used: AtomicUsize::new(0),
            n: AtomicUsize::new(0),
            overflow: AtomicUsize::new(0),
            allocating: AtomicU64::new(0),
            locks: AtomicU64::new(0),
            before: Default::default(),
        });
        lab.host.set_tap(Some(capture.clone()));
        let heard = Arc::new(Heard::default());
        let song = Song {
            from: index * SPAN,
            heard: heard.clone(),
        };
        let units_before = units();
        let began = Instant::now();
        let s = lab
            .host
            .open(req, Box::new(song))
            .map_err(|e| format!("{name}: open: {e}"))?;
        Ok(Case {
            lab,
            name,
            index,
            s,
            heard,
            capture,
            checks: Vec::new(),
            times: Vec::new(),
            notes: Vec::new(),
            began,
            starts: 1,
            units_before,
        })
    }
    fn check(&mut self, what: &str, ok: bool) -> bool {
        self.checks.push((what.to_string(), ok));
        ok
    }
    fn note(&mut self, what: String) {
        self.notes.push(what);
    }
    fn at(&self) -> u64 {
        self.heard.at.load(Acquire)
    }
    fn calls(&self) -> usize {
        self.capture.n.load(Acquire)
    }
    /// The song goes on for `frames` more.
    fn plays(&mut self, what: &str, frames: u64) -> bool {
        let (from, began) = (self.at(), Instant::now());
        let heard = self.heard.clone();
        // The first new frame, then the rest.
        wait(|| heard.at.load(Acquire) > from, 4000);
        self.times
            .push((format!("{what}: first frame"), began.elapsed().as_millis()));
        let ok = wait(|| heard.at.load(Acquire) >= from + frames, 4000);
        self.check(what, ok)
    }
    fn until(&mut self, what: &str, done: impl Fn(&Stream) -> bool) -> bool {
        let began = Instant::now();
        let ok = wait(|| done(&self.s), 4000);
        self.times
            .push((what.to_string(), began.elapsed().as_millis()));
        self.check(what, ok)
    }
    /// For `ms` the song gives nothing. `silent_unit`: and the device makes no call at all.
    fn rests(&mut self, what: &str, ms: u64, silent_unit: bool) {
        // A call on its way when the unit stopped may still land.
        sleep(80);
        let (at, calls) = (self.at(), self.calls());
        sleep(ms);
        let ok = self.at() == at && (!silent_unit || self.calls() == calls);
        self.check(what, ok);
    }
    fn generation(&self) -> u64 {
        u64::from(self.s.grant().generation)
    }
    /// What the calls' times said: nothing after a pause or an interruption (the app was told, the song lost
    /// nothing), a new clock on a new grant.
    fn clock(&mut self, what: &str, flags: u32) {
        let seen = self.heard.flags.load(Relaxed);
        self.check(what, seen == flags);
    }
    fn finish(self) {
        let c = self.s.counters().read();
        let (generation, rate) = (self.generation(), self.s.grant().rate);
        let ended = self.s.ended_by();
        let flags = self.heard.flags.load(Relaxed);
        self.s.close();
        let counts = self.lab.host.last_counts();
        let d = diagnostics();
        let left = units() - self.units_before;
        let (n, used) = (
            self.capture.n.load(Acquire),
            self.capture.used.load(Acquire),
        );
        // SAFETY: the close has waited for the audio thread.
        let samples = unsafe { &(&*self.capture.samples.get())[..used] };
        let raw: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let written = std::fs::write(self.lab.dir.join(format!("{}.raw", self.name)), raw).is_ok();
        let allocating = self.capture.allocating.load(Relaxed);
        let locks = self.capture.locks.load(Relaxed);
        let mut checks = String::new();
        for (what, ok) in &self.checks {
            let _ = write!(checks, "{what:?}:{ok},");
        }
        let notes: Vec<String> = self.notes.iter().map(|n| format!("{n:?}")).collect();
        let times: Vec<String> = self
            .times
            .iter()
            .map(|(w, t)| format!("{w:?}:{t}"))
            .collect();
        self.lab.say(format!(
            "{{\"case\":{:?},\"index\":{},\"song_frames\":{},\"calls\":{n},\"captured_frames\":{},\"written\":{written},\
             \"generation\":{generation},\"rate\":{rate},\"prepares\":{},\"regrants\":{},\"coalesced\":{},\
             \"primes\":{},\"late\":{},\"panics\":{},\"splits\":{},\"flags\":{flags},\"overflow\":{},\
             \"allocating_calls\":{allocating},\"starts\":{},\"locks\":{locks},\"units_left\":{left},\"slots\":{},\
             \"quarantined\":{},\"stale\":{},\"closed_counts\":{},\"ended\":{:?},\"ms\":{},\"checks\":{{{}}},\
             \"times\":{{{}}},\"notes\":[{}]}}",
            self.name,
            self.index,
            self.heard.at.load(Acquire),
            used / 2,
            self.heard.prepares.load(Relaxed),
            c.regrants,
            c.recreates_coalesced,
            c.primes,
            c.late,
            c.panics,
            c.splits,
            self.capture.overflow.load(Relaxed),
            self.starts,
            d.slots_in_use,
            d.quarantined,
            d.stale_callbacks,
            counts.is_some(),
            ended.map(|e| format!("{e:?}")).unwrap_or_default(),
            self.began.elapsed().as_millis(),
            checks.trim_end_matches(','),
            times.join(","),
            notes.join(",")
        ));
    }
}

type Outcome = Result<(), String>;

fn plain() -> OpenRequest {
    OpenRequest::new(Direction::Output)
}
fn recreating() -> OpenRequest {
    let mut req = plain();
    req.on_change = OnChange::recreate();
    req
}

impl Lab<'_> {
    fn say(&self, line: String) {
        eprintln!("probe {line}");
        let _ = writeln!(self.report.lock().unwrap(), "{line}");
    }
    /// Tells the script outside what to do next.
    fn stage(&self, word: &str) {
        let tmp = self.dir.join("stage.tmp");
        let _ = std::fs::write(&tmp, word);
        let _ = std::fs::rename(tmp, self.dir.join("stage"));
    }

    // Case 4: the OS pauses us and gives the device back.
    fn interruption(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "interruption", index, &plain())?;
        c.plays("plays", 8192);
        post(BEGAN, 0);
        c.until("interrupted", |s| s.is_interrupted());
        c.rests("no call while interrupted", 200, true);
        post(ENDED, 1);
        c.until("resumed", |s| !s.is_interrupted());
        c.starts += 1;
        c.plays("plays on", 8192);
        let same = c.generation() == 0;
        c.check("the grant is kept", same);
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        Ok(())
    }

    // Case 4, when the OS does not say to go on: only Play starts sound again.
    fn interruption_without_resume(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "interruption_without_resume", index, &plain())?;
        c.plays("plays", 8192);
        post(BEGAN, 0);
        c.until("interrupted", |s| s.is_interrupted());
        post(ENDED, 0);
        c.rests("nothing starts on its own", 250, true);
        let still = c.s.is_interrupted();
        c.check("still interrupted", still);
        let played = c.s.resume();
        c.check("Play is accepted", played.is_ok());
        c.until("resumed", |s| !s.is_interrupted());
        c.starts += 1;
        c.plays("plays on", 8192);
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        Ok(())
    }

    // Cases 4 and 14: an interruption that ends does not undo the listener's Pause.
    fn pause_through_interruption(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "pause_through_interruption", index, &plain())?;
        c.plays("plays", 8192);
        let paused = c.s.pause();
        c.check("pause", paused.is_ok());
        post(BEGAN, 0);
        c.until("interrupted", |s| s.is_interrupted());
        post(ENDED, 1);
        c.until("the interruption is over", |s| !s.is_interrupted());
        c.rests("still paused", 250, true);
        let resumed = c.s.resume();
        c.check("resume", resumed.is_ok());
        c.starts += 1;
        c.plays("plays on", 8192);
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        Ok(())
    }

    // Case 7: the output goes away, and the stream asked to be rebuilt.
    fn route_lost_recreated(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "route_lost_recreated", index, &recreating())?;
        c.plays("plays", 8192);
        post(ROUTE, OLD_DEVICE_GONE);
        c.until("granted again", |s| s.grant().generation == 1);
        c.starts += 1;
        let held = c.s.is_held();
        c.check("held", held);
        let calls = c.calls();
        c.rests("silent while held", 200, false);
        let running = c.calls() > calls;
        c.check("the new unit runs while held", running);
        c.s.release_hold();
        c.plays("plays on after the hold", 8192);
        let twice = c.heard.prepares.load(Relaxed) == 2;
        c.check("prepared again", twice);
        c.clock(
            "the new grant's first call says the clock is new",
            aethergate::CLOCK_RESET | aethergate::DISCONTINUITY,
        );
        c.finish();
        Ok(())
    }

    // Cases 7 and 8 for a stream that did not ask: it ends, and says why.
    fn route_lost_stops(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "route_lost_stops", index, &plain())?;
        c.plays("plays", 8192);
        post(ROUTE, OLD_DEVICE_GONE);
        c.until("stopped", |s| s.is_stopped());
        let why = matches!(c.s.ended_by(), Some(Event::Lost(_)));
        c.check("ended by the loss", why);
        c.rests("nothing more is played", 150, false);
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        Ok(())
    }

    // Case 9, and every route notice that changes nothing: the stream plays on untouched.
    fn route_notices_that_change_nothing(&self, index: u64) -> Outcome {
        let mut c = Case::open(
            self,
            "route_notices_that_change_nothing",
            index,
            &recreating(),
        )?;
        c.plays("plays", 8192);
        for reason in [NEW_DEVICE, 3, 4, 6, CONFIGURATION] {
            post(ROUTE, reason);
            c.plays("plays through a notice", 2048);
        }
        sleep(100);
        let same = c.generation() == 0 && c.heard.prepares.load(Relaxed) == 1;
        c.check("never rebuilt", same);
        let untouched = !c.s.is_held() && !c.s.is_interrupted() && !c.s.is_stopped();
        c.check("never held or stopped", untouched);
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        Ok(())
    }

    /// Asks the real session for another rate while a stream is open. `None`: the simulator would not change.
    fn move_session(&self, c: &mut Case<'_>, to: u32) -> Option<()> {
        let heard = seen(ROUTE);
        // SAFETY: the shell's function.
        let code = unsafe { shell_prefer_rate(f64::from(to)) };
        let moved = wait(|| session_rate() == to, 1500);
        c.note(format!(
            "asked the session for {to}: code {code}, rate now {}",
            session_rate()
        ));
        if !moved {
            return None;
        }
        sleep(150);
        let real = seen(ROUTE) - heard;
        c.note(format!("real route notices after the change: {real}"));
        if real == 0 {
            post(ROUTE, CONFIGURATION);
        }
        Some(())
    }

    /// The session at the rate the simulator's device really runs at.
    fn at_the_devices_rate(&self) -> Result<u32, String> {
        // SAFETY: the shell's function.
        unsafe { shell_prefer_rate(48_000.0) };
        if wait(|| session_rate() == 48_000, 1500) {
            Ok(48_000)
        } else {
            Err(format!("the session stays at {}", session_rate()))
        }
    }

    // Case 10: the session's rate changes under an open stream that takes any rate. The simulator's session then
    // says 44.1 kHz while its device still runs at 48 kHz: a unit there would convert the rate out of sight, which
    // the host refuses. So the rebuild fails, and the stream ends with the change by name. (A phone's device really
    // changes its rate; the rebuild at a new rate is shown on the Mac with the scripted device.)
    fn rate_changes_to_one_the_device_does_not_run(&self, index: u64) -> Outcome {
        let first = self.at_the_devices_rate()?;
        let other = 44_100;
        let name = "rate_changes_to_one_the_device_does_not_run";
        let mut c = Case::open(self, name, index, &recreating())?;
        c.plays("plays", 8192);
        if self.move_session(&mut c, other).is_some() {
            c.until("stopped", |s| s.is_stopped());
            let why = matches!(
                c.s.ended_by(),
                Some(Event::Changed { what: Change::Rate(r), .. }) if r == other
            );
            c.check("ended by the new rate", why);
            let none = c.generation() == 0 && c.heard.prepares.load(Relaxed) == 1;
            c.check("never prepared at a rate it does not play at", none);
            c.rests("nothing more is played", 150, false);
        } else {
            c.check("the session took the new rate", false);
        }
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        self.at_the_devices_rate().map(|_| ())?;
        let _ = first;
        Ok(())
    }

    // Case 10 for a song with one rate, in an app that may set the session's: rebuilt at the song's rate.
    fn rate_changes_and_is_set_back(&self, index: u64) -> Outcome {
        let first = self.at_the_devices_rate()?;
        let other = 44_100;
        let mut req = recreating();
        req.rate = Want::Require(first);
        req.configure = Configure::MayConfigure;
        let mut c = Case::open(self, "rate_changes_and_is_set_back", index, &req)?;
        c.plays("plays", 8192);
        if self.move_session(&mut c, other).is_some() {
            c.until("granted again", |s| s.grant().generation == 1);
            c.starts += 1;
            let rate = c.s.grant().rate == first && session_rate() == first;
            c.check("the song's rate is back", rate);
            c.plays("plays on", 8192);
        } else {
            c.check("the session took the new rate", false);
        }
        c.clock(
            "the new grant's first call says the clock is new",
            aethergate::CLOCK_RESET | aethergate::DISCONTINUITY,
        );
        c.finish();
        self.at_the_devices_rate().map(|_| ())
    }

    // Case 10 for a song with one rate, in an app that may not set the session's: a named end, never a wrong pitch.
    fn rate_changes_and_is_refused(&self, index: u64) -> Outcome {
        let first = self.at_the_devices_rate()?;
        let other = 44_100;
        let mut req = recreating();
        req.rate = Want::Require(first);
        let mut c = Case::open(self, "rate_changes_and_is_refused", index, &req)?;
        c.plays("plays", 8192);
        if self.move_session(&mut c, other).is_some() {
            c.until("stopped", |s| s.is_stopped());
            let why = matches!(
                c.s.ended_by(),
                Some(Event::Changed { what: Change::Rate(r), .. }) if r == other
            );
            c.check("ended by the new rate", why);
            c.rests("nothing more is played", 150, false);
        } else {
            c.check("the session took the new rate", false);
        }
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        self.at_the_devices_rate().map(|_| ())
    }

    // Case 12: the audio service restarted. Everything is built again.
    fn media_services_reset(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "media_services_reset", index, &recreating())?;
        c.plays("plays", 8192);
        post(RESET, 0);
        c.until("granted again", |s| s.grant().generation == 1);
        c.starts += 1;
        let held = c.s.is_held();
        c.check("held", held);
        c.s.release_hold();
        c.plays("plays on", 8192);
        c.clock(
            "the new grant's first call says the clock is new",
            aethergate::CLOCK_RESET | aethergate::DISCONTINUITY,
        );
        c.finish();
        Ok(())
    }

    // Cases 7 and 14: a paused stream is rebuilt, and stays paused.
    fn pause_through_recreate(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "pause_through_recreate", index, &recreating())?;
        c.plays("plays", 8192);
        let paused = c.s.pause();
        c.check("pause", paused.is_ok());
        post(ROUTE, OLD_DEVICE_GONE);
        c.until("granted again", |s| s.grant().generation == 1);
        c.rests("the new unit is not started", 250, true);
        c.s.release_hold();
        c.rests("releasing the hold does not start it", 150, true);
        let resumed = c.s.resume();
        c.check("resume", resumed.is_ok());
        c.starts += 1;
        c.plays("plays on", 8192);
        c.clock(
            "the new grant's first call says the clock is new",
            aethergate::CLOCK_RESET | aethergate::DISCONTINUITY,
        );
        c.finish();
        Ok(())
    }

    // Cases 4 and 15: closed while interrupted.
    fn close_while_interrupted(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "close_while_interrupted", index, &plain())?;
        c.plays("plays", 8192);
        post(BEGAN, 0);
        c.until("interrupted", |s| s.is_interrupted());
        c.clock("no skip of the clock is reported", 0);
        c.finish();
        Ok(())
    }

    // Cases 7 and 12 arriving on top of each other: one stream, one unit at the end, nothing lost.
    fn changes_in_a_burst(&self, index: u64) -> Outcome {
        let mut c = Case::open(self, "changes_in_a_burst", index, &recreating())?;
        c.plays("plays", 8192);
        for _ in 0..4 {
            post(ROUTE, OLD_DEVICE_GONE);
        }
        post(RESET, 0);
        post(ROUTE, OLD_DEVICE_GONE);
        c.until("granted again", |s| s.grant().generation >= 1);
        // The rest of the burst is worked off.
        sleep(600);
        let generation = c.generation();
        c.starts += generation;
        c.note(format!("generations after the burst: {generation}"));
        c.s.release_hold();
        c.plays("plays on", 8192);
        c.clock(
            "the new grant's first call says the clock is new",
            aethergate::CLOCK_RESET | aethergate::DISCONTINUITY,
        );
        c.finish();
        Ok(())
    }

    fn synthetic(&self) -> Outcome {
        self.interruption(0)?;
        self.interruption_without_resume(1)?;
        self.pause_through_interruption(2)?;
        self.route_lost_recreated(3)?;
        self.route_lost_stops(4)?;
        self.route_notices_that_change_nothing(5)?;
        self.media_services_reset(6)?;
        self.pause_through_recreate(7)?;
        self.close_while_interrupted(8)?;
        self.changes_in_a_burst(9)?;
        self.rate_changes_to_one_the_device_does_not_run(10)?;
        self.rate_changes_and_is_set_back(11)?;
        self.rate_changes_and_is_refused(12)
    }

    // Cases 6 and 4 for real: the app goes to the background and plays on; another app takes the session.
    fn background(&self) -> Outcome {
        let mut c = Case::open(self, "background", 13, &plain())?;
        c.plays("plays", 8192);
        self.stage("background");
        let gone = wait(in_background, 10_000);
        c.check("the app is in the background", gone);
        // A second and a half of sound with no window on screen.
        let to = c.at() + 72_000;
        let heard = c.heard.clone();
        let played = wait(|| heard.at.load(Acquire) >= to, 3000);
        c.check("plays on in the background", played && in_background());
        let free = !c.s.is_interrupted();
        c.check("not interrupted by going to the background", free);

        let (began, ended) = (seen(BEGAN), seen(ENDED));
        self.stage("other");
        let raised = wait(|| c.s.is_interrupted(), 5000);
        c.note(format!(
            "another app's session: interrupted {raised}, real began notices {}",
            seen(BEGAN) - began
        ));
        if raised {
            c.rests("no call while the other app has the session", 200, true);
            // Play while the other app still holds the device.
            let refused = c.s.resume();
            c.note(format!("Play during the other app's session: {refused:?}"));
            let over = wait(|| seen(ENDED) > ended, 8000);
            c.note(format!("real ended notices: {}", seen(ENDED) - ended));
            sleep(200);
            if over && c.s.is_interrupted() {
                c.note("the OS did not say to go on: Play".to_string());
            }
            if c.s.is_interrupted() {
                let again = c.s.resume();
                c.check("Play after the other app is done", again.is_ok());
            }
            c.until("resumed", |s| !s.is_interrupted());
            c.starts += 2;
            c.plays("plays on after the real interruption", 8192);
        }
        self.stage("foreground");
        let back = wait(|| !in_background(), 10_000);
        c.check("back in the foreground", back);
        c.plays("plays on in the foreground", 8192);
        c.finish();
        Ok(())
    }

    // Case 5: no background audio mode. On a phone the app is suspended with the stream open and the calls stop.
    // The simulator does not suspend it: the calls go on. So this case shows only that nothing breaks when an app
    // without the mode leaves the screen and returns, and writes down what the simulator did.
    fn suspended(&self) -> Outcome {
        let mut c = Case::open(self, "suspended", 14, &plain())?;
        c.plays("plays", 8192);
        let (began, ended) = (seen(BEGAN), seen(ENDED));
        self.stage("suspend");
        // Frozen: this thread would see one long step of the clock.
        let mut longest = Duration::ZERO;
        let (start, mut last) = (Instant::now(), Instant::now());
        let (mut was_gone, mut back) = (false, false);
        while start.elapsed() < Duration::from_secs(20) {
            sleep(5);
            let now = Instant::now();
            longest = longest.max(now - last);
            last = now;
            was_gone |= in_background();
            if was_gone && !in_background() {
                back = true;
                break;
            }
        }
        c.check("went to the background and came back", back);
        sleep(300);
        c.note(format!(
            "suspended: {}; longest step of this thread's clock: {} ms; real notices: began {}, ended {}; \
             interrupted now {}; late calls {}",
            longest > Duration::from_secs(1),
            longest.as_millis(),
            seen(BEGAN) - began,
            seen(ENDED) - ended,
            c.s.is_interrupted(),
            c.s.counters().read().late
        ));
        if c.s.is_interrupted() {
            let played = c.s.resume();
            c.check("Play after the return", played.is_ok());
            c.until("resumed", |s| !s.is_interrupted());
        }
        c.starts += 1;
        if c.at() < SPAN - 16_384 {
            c.plays("plays on after the return", 8192);
        }
        c.finish();
        Ok(())
    }
}

/// Runs the cases of `mode` and writes `report-<mode>.jsonl` and one `<case>.raw` each. 0: it finished.
///
/// # Safety
/// Both are C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lifecycle_probe_run(directory: *const c_char, mode: *const c_char) -> i32 {
    // SAFETY: the caller's promise.
    let (dir, mode) = unsafe {
        (
            CStr::from_ptr(directory).to_string_lossy(),
            CStr::from_ptr(mode).to_string_lossy(),
        )
    };
    // SAFETY: before any stream opens.
    unsafe { hooks_install() };
    let lab = Lab {
        host: IosHost::new(IosAudioConfig::default()),
        dir: Path::new(dir.as_ref()),
        report: Mutex::default(),
    };
    let path = lab.dir.join(format!("report-{mode}.jsonl"));
    // An earlier run's: without a new one the check fails.
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(lab.dir.join("stage"));
    let done = match mode.as_ref() {
        "synthetic" => lab.synthetic(),
        "background" => lab.background(),
        "suspended" => lab.suspended(),
        other => Err(format!("unknown mode {other}")),
    };
    if let Err(e) = &done {
        lab.say(format!("{{\"error\":{e:?}}}"));
    }
    lab.host.set_tap(None);
    let written = std::fs::write(path, lab.report.lock().unwrap().as_bytes());
    lab.stage("done");
    i32::from(done.is_err() || written.is_err())
}
