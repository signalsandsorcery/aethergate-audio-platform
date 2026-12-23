//! The stream's own thread: open the client, promote, hand the opener its answer, then capture until closed or lost.
//!
//! The loop allocates nothing and takes no lock. Its buffer is made before the first packet; the runner's realtime
//! scope covers only `process`. A failure ends the loop first: the thread is demoted, and only then is the loss posted
//! (posting is not realtime-safe).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::time::{Duration, Instant};

use aethergate::runner::Runner;
use aethergate::{
    Counters, DISCONTINUITY, DeviceId, Event, IoTime, LOST_ESTIMATED, OpenError, RoleReport,
    ThreadClass,
};

use crate::api::{
    Api, ApiError, Capture, FLAG_DISCONTINUITY, FLAG_SILENT, FLAG_TIMESTAMP_ERROR, Format,
};
use crate::convert::to_f32;
use crate::plan::{Plan, open_error};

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

/// The thread's body.
#[allow(clippy::too_many_arguments)]
pub(crate) fn thread<A: Api>(
    api: Arc<A>,
    plan: Plan,
    role: ThreadClass,
    device: DeviceId,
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
    let report = promote(role, plan.shape.rate, plan.period_frames);
    let promoted = matches!(report, RoleReport::Realtime { .. });
    let opened = Opened {
        buffer_frames: cap.buffer_frames(),
        role: report,
    };
    let runner = if ready.send(Ok(opened)).is_ok() {
        go.recv().ok().flatten()
    } else {
        None
    };
    if let Some(mut runner) = runner {
        let failed = Loop::new(&plan, &cap, &flags).run(&mut cap, &mut runner);
        if failed.is_some() {
            // Demoted before the post, which may wake another thread.
            if promoted {
                runecraft_rt::os::demote_current();
            }
            runner.control().break_grant(Event::Lost(device));
        }
        // The process is dropped here, before close's join returns.
        drop(runner);
    }
    let _ = cap.stop();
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
}

impl<'f> Loop<'f> {
    fn new<C: Capture>(plan: &Plan, cap: &C, flags: &'f Flags) -> Loop<'f> {
        let channels = usize::from(plan.shape.channels.max(1));
        let out_channels = usize::from(plan.channels.max(1)).min(channels);
        let frames = cap.buffer_frames().max(plan.period_frames).max(1) as usize;
        Loop {
            channels,
            out_channels,
            format: plan.shape.format,
            buf: vec![0.0; frames * channels],
            flags,
        }
    }

    /// Capture until closed (`None`) or failed (`Some`: the client error, or [`ApiError::Invalidated`] for a stall).
    fn run<C: Capture>(&mut self, cap: &mut C, runner: &mut Runner) -> Option<ApiError> {
        runner.prime(&mut []);
        let counters = runner.counters();
        let mut s = State::default();
        let mut running = false;
        loop {
            if self.flags.stop.load(Ordering::Acquire) {
                return None;
            }
            if self.flags.paused.load(Ordering::Acquire) {
                if running {
                    if let Err(e) = cap.stop() {
                        return Some(e);
                    }
                    running = false;
                }
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            if !running {
                if let Err(e) = cap.start() {
                    return Some(e);
                }
                running = true;
                s = State::started(Instant::now());
            }
            if let Err(e) = cap.wait(WAIT_MS) {
                return Some(e);
            }
            loop {
                match self.packet(cap, runner, &counters, &mut s) {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => return Some(e),
                }
            }
            if s.stalled(Instant::now()) {
                return Some(ApiError::Invalidated);
            }
        }
    }

    /// One packet into the runner. False when none was ready.
    fn packet<C: Capture>(
        &mut self,
        cap: &mut C,
        runner: &mut Runner,
        counters: &Counters,
        s: &mut State,
    ) -> Result<bool, ApiError> {
        let (frames, flags, position, qpc) = {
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
            (frames, p.flags, p.device_position, p.qpc_100ns)
        };
        cap.release(frames as u32)?;
        let time = s.time(frames as u64, flags, position, qpc);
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
        s.last_packet = Some(Instant::now());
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
        let captured = qpc_100ns.saturating_mul(100);
        IoTime::new(at, captured, out)
            .at_device((!ts_error).then_some(captured))
            .after_losing(lost)
    }
}
