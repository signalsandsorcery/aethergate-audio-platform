//! The stream's own thread: open the client, promote, hand the opener its answer, then capture until closed or lost.
//!
//! The loop allocates nothing and takes no lock. Its buffer is made before the first packet; the runner's realtime
//! scope covers only `process`. A failure ends the loop first: the thread is demoted, and only then is the loss posted
//! (posting is not realtime-safe).
//!
//! The same thread is the stream's control thread whenever it is outside the loop. A client that failed, or a system
//! default that moved, ends the loop; the thread, demoted, asks the system where its endpoint stands and runs the
//! sequence every backend shares ([`aethergate::runner::recreate_or_break`]): the stream ends, is opened again
//! (here, on this thread, as WASAPI wants a client used where it was made), or goes on as it was. Then it is
//! promoted again and captures on.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use aethergate::runner::{Reopen, Runner, Standing, recreate_or_break};
use aethergate::{
    Counters, DISCONTINUITY, DeviceId, Direction, Event, Granted, IoTime, LOST_ESTIMATED,
    OpenError, OpenRequest, RoleReport, ThreadClass, now_ns,
};

use crate::api::{
    Api, ApiError, Capture, FLAG_DISCONTINUITY, FLAG_SILENT, FLAG_TIMESTAMP_ERROR, Format,
};
use crate::convert::to_f32;
use crate::plan::{Plan, open_error, plan as plan_for};

/// An input that has delivered is lost after this long without a packet.
pub(crate) const STALL_AFTER_FIRST: Duration = Duration::from_secs(1);
/// An input that has not delivered yet is lost after this long: some wireless devices take seconds to start.
pub(crate) const STALL_BEFORE_FIRST: Duration = Duration::from_secs(5);
/// The longest wait for the endpoint's event, so that a close or a pause is seen promptly.
const WAIT_MS: u32 = 50;

/// What the thread tells the opener once its client is open.
pub(crate) struct Opened {
    /// The engine buffer it got, in frames.
    pub buffer_frames: u32,
    /// The thread class it got.
    pub role: RoleReport,
}

/// The flags control sets and the thread reads.
#[derive(Default)]
pub(crate) struct Flags {
    /// Close: end the loop.
    pub stop: AtomicBool,
    /// Pause: stop the client and wait; resume starts it again.
    pub paused: AtomicBool,
    /// The system default moved (set by the default watch of a stream that follows it): leave the loop and ask
    /// where the endpoint stands.
    pub moved: AtomicBool,
}

/// What an open of `plan` grants, with the engine buffer the client got and the thread's class.
pub(crate) fn grant_of(plan: &Plan, buffer_frames: u32, role: RoleReport) -> Granted {
    let mut granted = Granted::new(
        DeviceId(plan.id.clone()),
        Direction::Input,
        plan.shape.rate,
        plan.period_frames,
        plan.channels,
        plan.shape.format.sample_format(),
    );
    granted.max_frames_per_call = plan.period_frames;
    granted.fallback = plan.fallback.clone();
    granted.role = role;
    granted.latency.buffer_frames = Some(buffer_frames);
    granted.latency.input_device_frames = Some(plan.period_frames);
    granted.server_mediated = Some(true);
    granted.device_time = true;
    // A shared-mode capture client runs on its own engine period, never in one IO cycle with an output.
    granted.shared_cycle = Some(false);
    granted
}

/// The thread class asked for, from runecraft-rt, for a deadline of one period.
fn promote(role: ThreadClass, rate: u32, period: u32) -> RoleReport {
    match role {
        ThreadClass::Realtime => {
            let p =
                Duration::from_nanos(u64::from(period) * 1_000_000_000 / u64::from(rate.max(1)));
            match runecraft_rt::os::promote_current(runecraft_rt::os::ThreadClass::Realtime {
                period: p,
                computation: p / 2,
                constraint: p,
            }) {
                Ok(g) => {
                    g.keep_for_thread();
                    RoleReport::Realtime {
                        by: "the OS realtime class (runecraft-rt)".into(),
                    }
                }
                Err(e) => RoleReport::Degraded {
                    reason: format!("the realtime class was refused: {e}"),
                },
            }
        }
        _ => RoleReport::Degraded {
            reason: "normal priority was asked for".into(),
        },
    }
}

/// One stream's endpoint, held by the stream's thread while it is outside the capture loop: the client it captures
/// from, and the steps [`recreate_or_break`] takes to open it again. Nothing here runs inside the loop.
struct Device<A: Api> {
    api: Arc<A>,
    flags: Arc<Flags>,
    /// The endpoint the last open was on, started or not.
    id: DeviceId,
    /// The client the stream captures from.
    cap: Option<A::Capture>,
    plan: Plan,
    runner: Option<Runner>,
    /// The client opened again and not started yet.
    next: Option<(A::Capture, Plan)>,
    /// The runner of an ended stream, kept until the close.
    parked: Option<Runner>,
    /// `cap` is a client the loop has not run on yet.
    fresh: bool,
}

impl<A: Api> Reopen for Device<A> {
    fn stop(&mut self) -> Option<Runner> {
        if self.flags.stop.load(Ordering::Acquire) {
            return None;
        }
        // The loop has ended: no call is in flight and none can start.
        if let Some(mut cap) = self.cap.take() {
            let _ = cap.stop();
        }
        self.runner.take()
    }

    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError> {
        self.next = None;
        let plan = plan_for(&*self.api, req)?;
        let cap = self
            .api
            .open(&plan.id, &plan.shape, plan.buffer_frames)
            .map_err(open_error)?;
        // The thread is promoted for the new period when it captures again; its class is announced then.
        let granted = grant_of(&plan, cap.buffer_frames(), RoleReport::Pending);
        self.id = DeviceId(plan.id.clone());
        self.next = Some((cap, plan));
        Ok(granted)
    }

    fn discard(&mut self) {
        self.next = None;
    }

    fn start(&mut self, runner: Runner) {
        if let Some((cap, plan)) = self.next.take() {
            self.cap = Some(cap);
            self.plan = plan;
            self.fresh = true;
        }
        self.runner = Some(runner);
    }

    fn park(&mut self, runner: Runner) {
        self.parked = Some(runner);
    }

    fn standing(&mut self) -> Standing {
        standing(&*self.api, &self.id.0)
    }
}

/// Where endpoint `id` stands now, read from the system at the call. An endpoint list that cannot be read answers
/// [`Standing::Gone`].
fn standing<A: Api>(api: &A, id: &str) -> Standing {
    match api.endpoints() {
        Ok(all) if all.iter().any(|e| e.id == id) => match api.default_endpoint() {
            Ok(Some(default)) if default == id => Standing::Default,
            _ => Standing::Other,
        },
        _ => Standing::Gone,
    }
}

/// The thread's body.
pub(crate) fn thread<A: Api>(
    api: Arc<A>,
    plan: Plan,
    req: OpenRequest,
    flags: Arc<Flags>,
    ready: SyncSender<Result<Opened, OpenError>>,
    go: Receiver<Option<Runner>>,
) {
    let mut cap = match api.open(&plan.id, &plan.shape, plan.buffer_frames) {
        Ok(c) => c,
        Err(e) => {
            let _ = ready.send(Err(open_error(e)));
            return;
        }
    };
    runecraft_rt::alloc_guard::prime_thread();
    let report = promote(req.role, plan.shape.rate, plan.period_frames);
    let mut promoted = matches!(report, RoleReport::Realtime { .. });
    let opened = Opened {
        buffer_frames: cap.buffer_frames(),
        role: report,
    };
    let runner = if ready.send(Ok(opened)).is_ok() {
        go.recv().ok().flatten()
    } else {
        None
    };
    let Some(mut runner) = runner else {
        let _ = cap.stop();
        return;
    };
    let (control, counters, ended) = (runner.control(), runner.counters(), runner.stopped());
    let (held, _) = runner.held();
    let mut lp = Loop::new(&plan, &cap, &flags, &held);
    let device = Mutex::new(Device {
        api: api.clone(),
        flags: flags.clone(),
        id: DeviceId(plan.id.clone()),
        cap: None,
        plan,
        runner: None,
        next: None,
        parked: None,
        fresh: false,
    });
    let dev = || device.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        let why = lp.run(&mut cap, &mut runner);
        if why == Ended::Closed {
            break;
        }
        // Demoted before anything is posted or opened: a post may wake another thread, and an open blocks.
        if std::mem::take(&mut promoted) {
            runecraft_rt::os::demote_current();
        }
        let id = dev().id.clone();
        let event = match why {
            Ended::Moved => Event::DefaultChanged {
                direction: Direction::Input,
            },
            // WASAPI invalidates a client when its endpoint goes away and when the endpoint's format changes, with
            // the one code. The system says which: an endpoint still listed changed under the stream.
            // (`--cfg mutant_wasapi_invalidated_always_lost` never asks: the format-change test fails.)
            Ended::Failed(ApiError::Invalidated)
                if !cfg!(mutant_wasapi_invalidated_always_lost)
                    && standing(&*api, &id.0) != Standing::Gone =>
            {
                Event::ResetRequest(id)
            }
            _ => Event::Lost(id),
        };
        {
            let mut d = dev();
            d.cap = Some(cap);
            d.runner = Some(runner);
        }
        recreate_or_break(&control, &device, &req, event);
        let mut d = dev();
        let over = ended.load(Ordering::Acquire) || flags.stop.load(Ordering::Acquire);
        match (d.cap.take(), d.runner.take()) {
            (Some(c), Some(r)) if !over => {
                cap = c;
                runner = r;
            }
            // The stream ended (or is closing). A runner that was parked keeps its process until the close; one
            // that was not is dropped here, with its process.
            (c, r) => {
                if let Some(mut c) = c {
                    let _ = c.stop();
                }
                drop(r);
                let parked = d.parked.take();
                drop(d);
                while parked.is_some() && !flags.stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                return;
            }
        }
        let fresh = std::mem::take(&mut d.fresh);
        if fresh {
            lp = Loop::new(&d.plan, &cap, &flags, &held);
        }
        let report = promote(req.role, d.plan.shape.rate, d.plan.period_frames);
        drop(d);
        promoted = matches!(report, RoleReport::Realtime { .. });
        if fresh {
            // The grant of a client opened again said the class was pending: here it is, once.
            control.settle_role(report);
        } else if req.role == ThreadClass::Realtime && !promoted {
            // The same client goes on, and the class the grant reports was not given again.
            Counters::bump(&counters.role_lost);
        }
    }
    // The process is dropped here, before close's join returns.
    drop(runner);
    let _ = cap.stop();
}

/// Why the capture loop returned.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    /// The stream is closing.
    Closed,
    /// The client failed.
    Failed(ApiError),
    /// The endpoint went quiet for longer than the stall rule allows.
    Stalled,
    /// The system default moved.
    Moved,
}

/// The capture loop's state.
struct Loop<'f> {
    /// The endpoint's channels (a packet's frame).
    channels: usize,
    /// The granted channels: each frame's first `out_channels`.
    out_channels: usize,
    format: Format,
    buf: Vec<f32>,
    flags: &'f Flags,
    /// The client is started. Kept across a return that changed nothing, so the loop goes on where it was.
    running: bool,
    /// The timing state between packets, kept the same way.
    s: State,
    /// The runner's priming call was made.
    primed: bool,
    /// The stream is held after a lost default ([`aethergate::Stream::release_hold`] clears it).
    held: Arc<AtomicBool>,
}

impl<'f> Loop<'f> {
    fn new<C: Capture>(plan: &Plan, cap: &C, flags: &'f Flags, held: &Arc<AtomicBool>) -> Loop<'f> {
        let channels = usize::from(plan.shape.channels.max(1));
        let out_channels = usize::from(plan.channels.max(1)).min(channels);
        let frames = cap.buffer_frames().max(plan.period_frames).max(1) as usize;
        Loop {
            channels,
            out_channels,
            format: plan.shape.format,
            buf: vec![0.0; frames * channels],
            flags,
            running: false,
            s: State::default(),
            primed: false,
            held: held.clone(),
        }
    }

    /// Capture until the stream closes, the client fails, the endpoint stalls or the system default moves.
    fn run<C: Capture>(&mut self, cap: &mut C, runner: &mut Runner) -> Ended {
        if !std::mem::replace(&mut self.primed, true) {
            runner.prime(&mut []);
        }
        let counters = runner.counters();
        loop {
            if self.flags.stop.load(Ordering::Acquire) {
                return Ended::Closed;
            }
            // One load per wake; the flag is cleared only when it was set.
            // (`--cfg mutant_wasapi_default_move_unseen` never looks: the default-move tests fail.)
            if self.flags.moved.load(Ordering::Relaxed)
                && !cfg!(mutant_wasapi_default_move_unseen)
                && self.flags.moved.swap(false, Ordering::AcqRel)
            {
                return Ended::Moved;
            }
            // A paused stream stops its client. So does a held one: the app has not yet agreed to the endpoint the
            // stream was moved to, and until it does that microphone is not captured.
            // (`--cfg mutant_wasapi_held_captures` captures while held: the hold test fails.)
            if self.flags.paused.load(Ordering::Acquire)
                || (self.held.load(Ordering::Acquire) && !cfg!(mutant_wasapi_held_captures))
            {
                if self.running {
                    if let Err(e) = cap.stop() {
                        return Ended::Failed(e);
                    }
                    self.running = false;
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            if !self.running {
                if let Err(e) = cap.start() {
                    return Ended::Failed(e);
                }
                self.running = true;
                self.s = State::started(Instant::now());
            }
            if let Err(e) = cap.wait(WAIT_MS) {
                return Ended::Failed(e);
            }
            loop {
                match self.packet(cap, runner, &counters) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => return Ended::Failed(e),
                }
            }
            if self.s.stalled(Instant::now()) {
                return Ended::Stalled;
            }
        }
    }

    /// One packet into the runner. False when none was ready.
    fn packet<C: Capture>(
        &mut self,
        cap: &mut C,
        runner: &mut Runner,
        counters: &Counters,
    ) -> Result<bool, ApiError> {
        let (frames, flags, position, qpc, captured) = {
            let Some(p) = cap.next()? else {
                return Ok(false);
            };
            let frames = p.frames as usize;
            let samples = (frames * self.channels).min(self.buf.len());
            if p.flags & FLAG_SILENT != 0 {
                self.buf[..samples].fill(0.0);
            } else {
                to_f32(self.format, p.data, &mut self.buf[..samples]);
            }
            (
                frames,
                p.flags,
                p.device_position,
                p.qpc_100ns,
                now_ns().saturating_sub(p.age_100ns.saturating_mul(100)),
            )
        };
        cap.release(frames as u32)?;
        let mut time = self.s.time(frames as u64, flags, position, qpc);
        // A packet whose times the system marks unreliable has none. `--cfg mutant_wasapi_device_time_is_the_read`
        // gives the time the packet was read: the device-time test fails.
        if flags & FLAG_TIMESTAMP_ERROR == 0 {
            time = time.at_device(if cfg!(mutant_wasapi_device_time_is_the_read) {
                now_ns()
            } else {
                captured
            });
        }
        if time.flags & DISCONTINUITY != 0 && !cfg!(mutant_wasapi_discontinuity_uncounted) {
            Counters::bump(&counters.input_discontinuities);
        }
        // A packet is never larger than the buffer; a shorter buffer than a packet is clipped, never overrun.
        let frames = frames.min(self.buf.len() / self.channels);
        let (c, k) = (self.channels, self.out_channels);
        if k < c {
            // Keep each frame's first `k` channels, in place: a frame's new place never passes its old one.
            for f in 0..frames {
                self.buf.copy_within(f * c..f * c + k, f * k);
            }
        }
        runner.run(frames, &mut [], &self.buf[..frames * k], time);
        self.s.last_packet = Some(Instant::now());
        Ok(true)
    }
}

/// The timing state between packets.
#[derive(Default)]
struct State {
    /// When the client was (re)started.
    started: Option<Instant>,
    /// When the last packet arrived.
    last_packet: Option<Instant>,
    /// The device position the next packet should start at.
    expected: Option<u64>,
}

impl State {
    fn started(at: Instant) -> State {
        State {
            started: Some(at),
            last_packet: None,
            expected: None,
        }
    }

    /// Whether the endpoint has gone quiet for longer than the stall rule allows.
    fn stalled(&self, now: Instant) -> bool {
        if cfg!(mutant_wasapi_stall_unchecked) {
            return false;
        }
        match (self.last_packet, self.started) {
            (Some(last), _) => now.duration_since(last) > STALL_AFTER_FIRST,
            (None, Some(start)) => now.duration_since(start) > STALL_BEFORE_FIRST,
            (None, None) => false,
        }
    }

    /// A packet's [`IoTime`], and the next expected position.
    ///
    /// - The first packet after a start: its discontinuity flag is undefined, so it is ignored.
    /// - Lost frames: the device position's gap past the expected one (the device's own count).
    /// - `TIMESTAMP_ERROR`: the positions are unreliable, so no gap is computed; a discontinuity then has an unknown
    ///   loss, and the time is marked [`LOST_ESTIMATED`].
    fn time(&mut self, frames: u64, flags: u32, position: u64, qpc_100ns: u64) -> IoTime {
        let first = self.expected.is_none();
        let ts_error = flags & FLAG_TIMESTAMP_ERROR != 0;
        let flagged = flags & FLAG_DISCONTINUITY != 0 && !first;
        let lost = match self.expected {
            Some(e) if !ts_error && position > e => position - e,
            _ => 0,
        };
        let mut out = 0;
        if flagged || lost > 0 {
            out |= DISCONTINUITY;
        }
        if ts_error {
            out |= LOST_ESTIMATED;
        }
        let at = if ts_error {
            self.expected.unwrap_or(position)
        } else {
            position
        };
        self.expected = Some(at + frames);
        IoTime::new(at, qpc_100ns.saturating_mul(100), out).after_losing(lost)
    }
}
