//! The IO callback's body: the stream's runner, between the device's buffers and the app's interleaved ones.
//!
//! The runner is in a slot, because a stream that is opened again takes it along to its next device. While the slot is
//! empty, a call is silent.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use aethergate::runner::Runner;
use aethergate::{CLOCK_RESET, Counters, DISCONTINUITY, Direction, IoTime};
use runecraft_rt::{alloc_guard, clock};

use crate::hal::{Cycle, Handler, Input, Output, Stamp};

/// Closes an output at once when a headphone plug is pulled out of a device that then plays from its speaker, for a stream
/// that is to be held after a loss. The system's notice closes it. The thread that looks after the stream finds out what
/// the notice was about, up to a tenth of a second later.
#[derive(Default)]
pub(crate) struct SocketGate {
    /// The system's notices of a changed output source.
    pub(crate) notices: Arc<AtomicU64>,
    /// Those that were looked into.
    seen: AtomicU64,
    on_headphones: AtomicBool,
}

impl SocketGate {
    /// The source was read after `seen` notices.
    pub(crate) fn looked(&self, seen: u64, on_headphones: bool) {
        // In this order, so that a plug that was put in does not close the gate for a block.
        self.seen.store(seen, Ordering::Release);
        self.on_headphones.store(on_headphones, Ordering::Release);
    }

    /// Nothing may be heard until somebody has looked. A device that played from its speaker has nothing to be silent about.
    /// (`--cfg mutant_coreaudio_socket_gate_open` never closes: the pulled-plug test fails.)
    fn closed(&self) -> bool {
        self.on_headphones.load(Ordering::Acquire)
            && self.notices.load(Ordering::Acquire) != self.seen.load(Ordering::Acquire)
            && !cfg!(mutant_coreaudio_socket_gate_open)
    }
}

struct State {
    runner: Option<Runner>,
    gate: Option<Arc<SocketGate>>,
    /// Frames a second.
    rate: u32,
    direction: Direction,
    /// Interleaved, whole frames.
    scratch: Box<[f32]>,
    channels: usize,
    /// The device frame the next call should start at.
    next: Option<u64>,
}

/// The time `frames` after `ns`.
fn later(ns: Option<u64>, frames: usize, rate: u32) -> Option<u64> {
    ns.map(|ns| ns + frames as u64 * 1_000_000_000 / u64::from(rate.max(1)))
}

pub(crate) struct Callback {
    busy: AtomicBool,
    /// The device was stopped and started: its clock moving on is not a skip.
    restarted: AtomicBool,
    state: UnsafeCell<State>,
}

// SAFETY: `state` is touched only between taking `busy` and releasing it, so by one thread at a time; `Runner` is `Send`.
unsafe impl Sync for Callback {}

impl Callback {
    /// A callback with an empty slot.
    pub(crate) fn new(
        gate: Option<Arc<SocketGate>>,
        rate: u32,
        direction: Direction,
        channels: usize,
        max_frames: usize,
    ) -> Callback {
        Callback {
            busy: AtomicBool::new(false),
            restarted: AtomicBool::new(false),
            state: UnsafeCell::new(State {
                runner: None,
                gate,
                rate,
                direction,
                scratch: vec![0.0; channels * max_frames].into_boxed_slice(),
                channels,
                next: None,
            }),
        }
    }

    /// Runs `f` between two calls, or gives `None` if a call does not end within `patience`. Never called by the device.
    fn between_calls<T>(&self, patience: Duration, f: impl FnOnce(&mut State) -> T) -> Option<T> {
        let began = Instant::now();
        while self.busy.swap(true, Ordering::Acquire) {
            if began.elapsed() >= patience {
                return None;
            }
            thread::sleep(Duration::from_millis(1));
        }
        // SAFETY: `busy` is held.
        let out = f(unsafe { &mut *self.state.get() });
        self.busy.store(false, Ordering::Release);
        Some(out)
    }

    /// Puts the runner in, before the device is started.
    pub(crate) fn give(&self, runner: Runner) {
        self.between_calls(Duration::MAX, |state| state.runner = Some(runner));
    }

    /// Takes the runner out. `None` when there is none, or when a call holds it for longer than `patience`.
    pub(crate) fn take(&self, patience: Duration) -> Option<Runner> {
        self.between_calls(patience, |state| state.runner.take())
            .flatten()
    }
}

impl Callback {
    pub(crate) fn restart(&self) {
        self.restarted.store(true, Ordering::Release);
    }
}

impl Handler for Callback {
    fn io(&self, cycle: &mut Cycle<'_>) {
        // A device makes one call at a time. Should two ever meet, the second is silent.
        if self.busy.swap(true, Ordering::Acquire) {
            cycle.output.silence();
            return;
        }
        // SAFETY: `busy` is held.
        let state = unsafe { &mut *self.state.get() };
        if self.restarted.swap(false, Ordering::AcqRel) {
            state.next = None;
        }
        state.cycle(cycle);
        self.busy.store(false, Ordering::Release);
    }
}

impl State {
    fn cycle(&mut self, cycle: &mut Cycle<'_>) {
        cycle.output.silence();
        if self.gate.as_ref().is_some_and(|gate| gate.closed()) {
            return;
        }
        let Some(runner) = &mut self.runner else {
            return;
        };
        if !alloc_guard::thread_primed() {
            runner.prime(&mut self.scratch);
            return;
        }
        match self.direction {
            Direction::Input => self.record(&cycle.input, cycle.input_time),
            _ => self.play(&mut cycle.output, cycle.output_time),
        }
    }

    /// Where a cycle of `frames` frames starts, the frames skipped before it, and what to flag.
    fn place(&mut self, stamp: Stamp, frames: usize) -> (u64, u64, u32) {
        let expected = self.next;
        let start = stamp
            .sample_time
            .map_or(expected.unwrap_or(0), |t| t.max(0.0) as u64);
        self.next = Some(start + frames as u64);
        match expected {
            Some(e) if start > e => (start, start - e, DISCONTINUITY),
            Some(e) if start < e => (start, 0, CLOCK_RESET),
            _ => (start, 0, 0),
        }
    }

    fn play(&mut self, out: &mut Output<'_>, stamp: Stamp) {
        let frames = out.frames();
        let (start, _, mut flags) = self.place(stamp, frames);
        let Some(runner) = &mut self.runner else {
            return;
        };
        let host_ns = clock::ticks_to_ns(clock::host_ticks());
        let device_ns = stamp.host_ticks.map(clock::ticks_to_ns);
        let room = self.scratch.len() / self.channels;
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(room);
            let block = &mut self.scratch[..n * self.channels];
            let time = IoTime::new(start + done as u64, host_ns, flags)
                .at_device(later(device_ns, done, self.rate));
            runner.run(n, block, &[], time);
            deliver(out, block, self.channels, done);
            done += n;
            flags = 0;
        }
    }

    fn record(&mut self, input: &Input<'_>, stamp: Stamp) {
        let frames = input.frames();
        let (start, mut lost, mut flags) = self.place(stamp, frames);
        let Some(runner) = &mut self.runner else {
            return;
        };
        if flags != 0 {
            Counters::bump(&runner.counters().input_discontinuities);
        }
        let host_ns = clock::ticks_to_ns(stamp.host_ticks.unwrap_or_else(clock::host_ticks));
        let device_ns = stamp.host_ticks.map(clock::ticks_to_ns);
        let room = self.scratch.len() / self.channels;
        let mut done = 0;
        while done < frames {
            let n = (frames - done).min(room);
            let block = &mut self.scratch[..n * self.channels];
            collect(input, block, self.channels, done);
            let time = IoTime::new(start + done as u64, host_ns, flags)
                .at_device(later(device_ns, done, self.rate))
                .after_losing(lost);
            runner.run(n, &mut [], block, time);
            done += n;
            (lost, flags) = (0, 0);
        }
    }
}

/// Reads interleaved `block` from frame `at` of the device's buffers. What a buffer does not hold is silence.
fn collect(input: &Input<'_>, block: &mut [f32], channels: usize, at: usize) {
    block.fill(0.0);
    let mut first = 0;
    for (width, samples) in input.each() {
        if width == 0 {
            continue;
        }
        let used = channels.saturating_sub(first).min(width);
        if used > 0 {
            let rows = samples.chunks_exact(width).skip(at);
            for (to, from) in block.chunks_mut(channels).zip(rows) {
                to[first..first + used].copy_from_slice(&from[..used]);
            }
        }
        first += width;
    }
}

/// Writes interleaved `block` from frame `at` of the device's buffers. Device channels past the stream's stay silent.
fn deliver(out: &mut Output<'_>, block: &[f32], channels: usize, at: usize) {
    let mut first = 0;
    for (width, samples) in out.each() {
        if width == 0 {
            continue;
        }
        let used = channels.saturating_sub(first).min(width);
        if used > 0 {
            let rows = samples.chunks_mut(width).skip(at);
            for (to, from) in rows.zip(block.chunks(channels)) {
                if to.len() == width {
                    to[..used].copy_from_slice(&from[first..first + used]);
                }
            }
        }
        first += width;
    }
}
