//! `aethergate-web`: browser `AudioWorklet` adapter for [`aethergate::Process`].
//!
//! In a browser, the page (`AudioContext` + `AudioWorkletProcessor`) owns the audio device and calls us with
//! fixed-size blocks (128 frames per render quantum). There are no OS threads, no `Instant`, and (under
//! `panic = "abort"`) no unwind catching. `WebRunner` adapts any `aethergate::Process` into a pre-allocated
//! planar/interleaved WASM buffer bridge that `worklet.js` can call with zero allocations per block.
//!
//! For an engine that runs in the worklet itself there is a ready worklet and its page side: [`ENGINE_WORKLET_JS`] and
//! [`ENGINE_JS`], with [`StepAnnouncer`] for showing what is heard. The example `metronome` uses all three.
#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use aethergate::runner::{Runner, RunnerControl};
use aethergate::{Counters, DeviceId, Direction, Granted, IoTime, Process, SampleFormat};

mod period;
mod steps;

use period::PeriodFinder;
pub use steps::StepAnnouncer;

/// `js/engine-worklet.js`: runs an engine compiled to WebAssembly in an `AudioWorkletProcessor`. The text of an ES
/// module, for a build that puts it into its page: your own worklet can follow it in the same module.
pub const ENGINE_WORKLET_JS: &str = include_str!("../js/engine-worklet.js");

/// `js/engine.js`: opens that worklet from the page, and says which step is heard now. The text of an ES
/// module; in a `<script type="module">` of its own it leaves `aethergate.engine` for the scripts after it.
pub const ENGINE_JS: &str = include_str!("../js/engine.js");

/// Transport mode used between the main/worker thread and the `AudioWorklet`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum WebTransportMode {
    /// Zero-copy `SharedArrayBuffer` rings (requires `COOP`/`COEP` headers).
    SharedArrayBuffer,
    /// Transferable `ArrayBuffer` slabs over `MessagePort` (works on any site, including iframes).
    MessagePortTransfer,
}

/// Pre-allocated `AudioWorklet` runner wrapping [`aethergate::runner::Runner`].
pub struct WebRunner {
    runner: Runner,
    control: RunnerControl,
    channels: usize,
    max_frames: usize,
    sample_rate: u32,
    rendered_frames: u64,
    /// Set by the first call that comes with its time.
    period: Option<PeriodFinder>,
    period_frames: Option<u32>,
    interleaved_out: Vec<f32>,
    planar_out: Vec<f32>,
    /// Empty in a runner that records nothing.
    interleaved_in: Vec<f32>,
    planar_in: Vec<f32>,
    /// Frames of input that the page has written for the quantum that comes next.
    input_frames: usize,
}

impl WebRunner {
    /// Creates a new `WebRunner` for `process` at the browser's `sample_rate`, `channels`, and `max_frames`
    /// (typically 128 frames per AudioWorklet quantum).
    pub fn new(
        process: Box<dyn Process>,
        sample_rate: u32,
        channels: u16,
        max_frames: u32,
    ) -> Self {
        let ch = channels.max(1);
        let mf = max_frames.max(1);
        let granted = Granted::new(
            DeviceId("webaudio".into()),
            Direction::Output,
            sample_rate.max(1),
            mf,
            ch,
            SampleFormat::F32,
        );
        let runner = Runner::new(process, &granted, None);
        let control = runner.control();
        let buf_len = usize::from(ch) * (mf as usize);
        Self {
            runner,
            control,
            channels: usize::from(ch),
            max_frames: mf as usize,
            sample_rate: sample_rate.max(1),
            rendered_frames: 0,
            period: None,
            period_frames: None,
            interleaved_out: vec![0.0; buf_len],
            planar_out: vec![0.0; buf_len],
            interleaved_in: Vec::new(),
            planar_in: Vec::new(),
            input_frames: 0,
        }
    }

    /// [`WebRunner::new`], with room for an input of the same channels: what a microphone brings.
    ///
    /// A browser gives a worklet what comes in and asks for what goes out in the same call, so one runner has both,
    /// on one clock. Before each quantum the worklet writes the frames that came in through
    /// [`WebRunner::planar_in_channel_mut`] and says how many with [`WebRunner::input_ready`]. The process then finds
    /// them in `Io::input`, interleaved. A quantum without that call has an empty input, as before a microphone is
    /// connected: silence that nobody recorded is never handed on as an input.
    ///
    /// The page asks the person for the microphone, not this crate.
    pub fn with_input(
        process: Box<dyn Process>,
        sample_rate: u32,
        channels: u16,
        max_frames: u32,
    ) -> Self {
        let mut runner = Self::new(process, sample_rate, channels, max_frames);
        let room = runner.channels * runner.max_frames;
        runner.interleaved_in = vec![0.0; room];
        runner.planar_in = vec![0.0; room];
        runner
    }

    /// Where the worklet writes channel `ch` of what came in (`len == max_frames`). `None` in a runner made without
    /// an input, and for a channel it does not have.
    pub fn planar_in_channel_mut(&mut self, ch: usize) -> Option<&mut [f32]> {
        if ch >= self.channels || self.planar_in.is_empty() {
            return None;
        }
        let start = ch * self.max_frames;
        Some(&mut self.planar_in[start..start + self.max_frames])
    }

    /// The quantum that comes next has `frames` frames of input, written through
    /// [`WebRunner::planar_in_channel_mut`]. It counts for that one quantum, and more frames than the quantum has
    /// are cut to it. In a runner made without an input it does nothing.
    ///
    /// Allocates nothing and takes no lock.
    pub fn input_ready(&mut self, frames: usize) {
        if !self.planar_in.is_empty() {
            self.input_frames = frames;
        }
    }

    /// Control handle for pausing and resuming from outside the callback.
    pub fn control(&self) -> &RunnerControl {
        &self.control
    }

    /// The counters: calls, late calls, panics.
    pub fn counters(&self) -> Arc<Counters> {
        self.runner.counters()
    }

    /// How many frames the device takes at a time, as [`WebRunner::render_quantum_at`] has found it from the calls. `None`
    /// until it is known, and always if the calls come without their time. It can change with the device.
    pub fn period_frames(&self) -> Option<u32> {
        self.period_frames
    }

    /// Returns a mutable slice for planar channel `ch` of the output buffer (`len == max_frames`).
    pub fn planar_out_channel_mut(&mut self, ch: usize) -> Option<&mut [f32]> {
        if ch >= self.channels {
            return None;
        }
        let start = ch * self.max_frames;
        Some(&mut self.planar_out[start..start + self.max_frames])
    }

    /// Returns a slice for planar channel `ch` of the last rendered block (`len == frames`).
    pub fn planar_out_channel(&self, ch: usize, frames: usize) -> Option<&[f32]> {
        if ch >= self.channels || frames > self.max_frames {
            return None;
        }
        let start = ch * self.max_frames;
        Some(&self.planar_out[start..start + frames])
    }

    /// Runs one `AudioWorklet` render quantum of `frames` (`<= max_frames`), de-interleaving into `planar_out`.
    ///
    /// The time it gives the process is worked out from the frames rendered so far. By that clock no call is ever late:
    /// use [`WebRunner::render_quantum_at`] to have late calls counted.
    ///
    /// Allocates nothing and takes no lock.
    pub fn render_quantum(&mut self, frames: usize) -> usize {
        let now_ns =
            (self.rendered_frames as u128 * 1_000_000_000 / u128::from(self.sample_rate)) as u64;
        self.render(frames, now_ns)
    }

    /// [`WebRunner::render_quantum`] for a call that began at `host_ns`, in nanoseconds from any fixed moment. In a
    /// worklet that is `Date.now() * 1e6`. The process gets it as [`IoTime::host_ns`], and calls that come late count in
    /// `Counters::late`.
    ///
    /// A call is late if it begins more than two periods of the device after the one before. A browser does not say what
    /// that period is; it is found from the calls, which come in groups of one period each. Until 16 groups have come,
    /// and for a device whose period is longer, it is taken to be 8,192 frames.
    ///
    /// The time while a context is suspended counts as one late call, unless `control().set_paused(false)` is called when
    /// it goes on. Give the time with every call or with none.
    ///
    /// Allocates nothing and takes no lock.
    pub fn render_quantum_at(&mut self, frames: usize, host_ns: u64) -> usize {
        let n = frames.min(self.max_frames);
        if n == 0 {
            return 0;
        }
        if self.period.is_none() {
            self.runner.set_late_period(PeriodFinder::UNKNOWN);
        }
        let finder = self
            .period
            .get_or_insert_with(|| PeriodFinder::new(self.sample_rate));
        let found = finder.call(n as u32, host_ns);
        let rendered = self.render(n, host_ns);
        // For the calls after this one: the one that ended the group is judged by what was known before it.
        if let Some(period) = found {
            self.runner.set_late_period(period);
            self.period_frames = Some(period);
        }
        rendered
    }

    fn render(&mut self, frames: usize, now_ns: u64) -> usize {
        let n = frames.min(self.max_frames);
        if n == 0 {
            return 0;
        }
        let samples = n * self.channels;
        let time = IoTime::new(self.rendered_frames, now_ns, 0);
        // What the page wrote for this quantum, and for no other. Never more than the quantum, which is never more
        // than the room.
        let heard = std::mem::take(&mut self.input_frames).min(n);
        for f in 0..heard {
            for c in 0..self.channels {
                self.interleaved_in[f * self.channels + c] =
                    self.planar_in[c * self.max_frames + f];
            }
        }
        self.runner.run(
            n,
            &mut self.interleaved_out[..samples],
            // Without it the process records nothing. Silence here would count as a silent input.
            &self.interleaved_in[..heard * self.channels],
            time,
        );
        for f in 0..n {
            for c in 0..self.channels {
                self.planar_out[c * self.max_frames + f] =
                    self.interleaved_out[f * self.channels + c];
            }
        }
        self.rendered_frames += n as u64;
        n
    }

    /// Renders `frames` and pushes interleaved samples into a lock-free [`SabTransportRing`]
    /// (`SharedArrayBuffer` mode). Allocates nothing and takes no lock.
    pub fn render_quantum_to_sab(&mut self, frames: usize, ring: &SabTransportRing) -> usize {
        let n = self.render_quantum(frames);
        if n == 0 {
            return 0;
        }
        ring.push_interleaved(&self.interleaved_out[..n * self.channels])
    }

    /// Renders `frames` and enqueues a pre-allocated slab into [`MessagePortSlabQueue`]
    /// (`MessagePortTransfer` mode). Returns `false` if no pre-allocated slab is available.
    pub fn render_quantum_to_message_port(
        &mut self,
        frames: usize,
        queue: &mut MessagePortSlabQueue,
    ) -> bool {
        let n = self.render_quantum(frames);
        if n == 0 {
            return false;
        }
        queue.push_slab(&self.interleaved_out[..n * self.channels])
    }
}

/// Lock-free SPSC ring buffer modeling `WebTransportMode::SharedArrayBuffer` (`#![forbid(unsafe_code)]`).
///
/// Pre-allocated at setup; `push_interleaved` and `pop_interleaved` allocate nothing and take no locks.
pub struct SabTransportRing {
    slots: Vec<AtomicU32>,
    capacity: usize,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
}

impl SabTransportRing {
    /// Creates a pre-allocated SPSC ring with `capacity` scalar `f32` slots.
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(2);
        let slots = (0..cap).map(|_| AtomicU32::new(0)).collect();
        Self {
            slots,
            capacity: cap,
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
        }
    }

    /// Pushes as many interleaved samples as fit without allocating or blocking.
    pub fn push_interleaved(&self, samples: &[f32]) -> usize {
        let r = self.read_pos.load(Ordering::Acquire);
        let mut w = self.write_pos.load(Ordering::Relaxed);
        let free = self.capacity - 1 - w.wrapping_sub(r);
        let count = samples.len().min(free);
        for &s in &samples[..count] {
            self.slots[w % self.capacity].store(s.to_bits(), Ordering::Relaxed);
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
        count
    }

    /// Pops up to `dst.len()` interleaved samples without allocating or blocking.
    pub fn pop_interleaved(&self, dst: &mut [f32]) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let mut r = self.read_pos.load(Ordering::Relaxed);
        let avail = w.wrapping_sub(r);
        let count = dst.len().min(avail);
        for out in &mut dst[..count] {
            let bits = self.slots[r % self.capacity].load(Ordering::Relaxed);
            *out = f32::from_bits(bits);
            r = r.wrapping_add(1);
        }
        self.read_pos.store(r, Ordering::Release);
        count
    }
}

/// Pre-allocated slab pool modeling `WebTransportMode::MessagePortTransfer`.
///
/// Once pre-allocated, `push_slab` / `pop_slab` / `recycle_slab` perform zero heap allocations.
pub struct MessagePortSlabQueue {
    free: VecDeque<Vec<f32>>,
    ready: VecDeque<(Vec<f32>, usize)>,
    slab_capacity: usize,
}

impl MessagePortSlabQueue {
    /// Pre-allocates `slab_count` slabs of `slab_capacity` scalar `f32`s each.
    pub fn new(slab_count: usize, slab_capacity: usize) -> Self {
        let mut free = VecDeque::with_capacity(slab_count);
        for _ in 0..slab_count {
            free.push_back(vec![0.0; slab_capacity]);
        }
        Self {
            free,
            ready: VecDeque::with_capacity(slab_count),
            slab_capacity,
        }
    }

    /// Copies `samples` into a recycled slab and marks it ready. Returns `false` if pool is exhausted.
    pub fn push_slab(&mut self, samples: &[f32]) -> bool {
        if samples.len() > self.slab_capacity {
            return false;
        }
        let Some(mut slab) = self.free.pop_front() else {
            return false;
        };
        slab[..samples.len()].copy_from_slice(samples);
        self.ready.push_back((slab, samples.len()));
        true
    }

    /// Pops the next ready slab and its valid sample count.
    pub fn pop_slab(&mut self) -> Option<(Vec<f32>, usize)> {
        self.ready.pop_front()
    }

    /// Returns a consumed slab to the free pool without freeing or reallocating.
    pub fn recycle_slab(&mut self, slab: Vec<f32>) {
        if slab.len() == self.slab_capacity {
            self.free.push_back(slab);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aethergate::Io;

    struct Tone(f32);
    impl Process for Tone {
        fn prepare(&mut self, _granted: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            for frame in io.output.chunks_mut(io.channels) {
                frame[0] = self.0;
                if io.channels > 1 {
                    frame[1] = -self.0;
                }
            }
        }
    }

    #[test]
    fn renders_128_frame_worklet_quantum_and_deinterleaves() {
        let mut runner = WebRunner::new(Box::new(Tone(0.25)), 48_000, 2, 128);
        let rendered = runner.render_quantum(128);
        assert_eq!(rendered, 128);
        let left = runner.planar_out_channel(0, 128).unwrap();
        let right = runner.planar_out_channel(1, 128).unwrap();
        assert!(left.iter().all(|&s| (s - 0.25).abs() < 1e-6));
        assert!(right.iter().all(|&s| (s + 0.25).abs() < 1e-6));
    }

    /// Keeps the longest input it was given.
    struct Hears(Arc<AtomicUsize>);
    impl Process for Hears {
        fn prepare(&mut self, _granted: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            self.0.fetch_max(io.input.len(), Ordering::Relaxed);
            io.output.fill(0.0);
        }
    }

    #[test]
    fn an_output_stream_has_no_input_and_counts_none() {
        let longest = Arc::new(AtomicUsize::new(0));
        let mut runner = WebRunner::new(Box::new(Hears(longest.clone())), 48_000, 2, 128);
        for _ in 0..100 {
            assert_eq!(runner.render_quantum(128), 128);
        }
        assert_eq!(longest.load(Ordering::Relaxed), 0);
        assert_eq!(runner.counters().read().input_silent_frames, 0);
    }

    /// Plays what it hears, left and right changed over, and keeps how long each input was.
    struct Through(Arc<AtomicUsize>);
    impl Process for Through {
        fn prepare(&mut self, _granted: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            self.0.store(io.input.len(), Ordering::Relaxed);
            io.output.fill(0.0);
            for (out, heard) in io.output.chunks_mut(2).zip(io.input.chunks(2)) {
                (out[0], out[1]) = (heard[1], heard[0]);
            }
        }
    }

    #[test]
    fn what_comes_in_is_what_the_process_gets_for_one_quantum() {
        let length = Arc::new(AtomicUsize::new(0));
        let mut runner = WebRunner::with_input(Box::new(Through(length.clone())), 48_000, 2, 128);
        // Before the page has written anything there is no input, and none is counted as silent.
        assert_eq!(runner.render_quantum(128), 128);
        assert_eq!(length.load(Ordering::Relaxed), 0);
        assert_eq!(runner.counters().read().input_silent_frames, 0);

        let wave = |channel: usize, frame: usize| (channel * 1_000 + frame) as f32 / 4_096.0 - 0.1;
        for frames in [128, 64, 128] {
            for channel in 0..2 {
                let room = runner.planar_in_channel_mut(channel).unwrap();
                assert_eq!(room.len(), 128);
                for (frame, sample) in room.iter_mut().enumerate() {
                    *sample = wave(channel, frame);
                }
            }
            runner.input_ready(frames);
            assert_eq!(runner.render_quantum(128), 128);
            assert_eq!(length.load(Ordering::Relaxed), frames * 2);
            for channel in 0..2 {
                let out = runner.planar_out_channel(channel, 128).unwrap();
                for (frame, sample) in out.iter().enumerate() {
                    let heard = if frame < frames {
                        wave(1 - channel, frame)
                    } else {
                        0.0
                    };
                    assert_eq!(
                        sample.to_bits(),
                        heard.to_bits(),
                        "channel {channel}, frame {frame}"
                    );
                }
            }
            // It counted for that quantum only.
            assert_eq!(runner.render_quantum(128), 128);
            assert_eq!(length.load(Ordering::Relaxed), 0);
        }
        assert!(runner.planar_in_channel_mut(2).is_none());
    }

    #[test]
    fn more_input_than_there_is_room_for_is_cut() {
        let length = Arc::new(AtomicUsize::new(0));
        let mut runner = WebRunner::with_input(Box::new(Through(length.clone())), 48_000, 2, 128);
        for channel in 0..2 {
            runner.planar_in_channel_mut(channel).unwrap().fill(0.5);
        }
        // More frames than the room holds: the room is all there is.
        runner.input_ready(10_000);
        assert_eq!(runner.render_quantum(128), 128);
        assert_eq!(length.load(Ordering::Relaxed), 128 * 2);
        // More than the quantum has: the quantum's frames.
        runner.input_ready(128);
        assert_eq!(runner.render_quantum(64), 64);
        assert_eq!(length.load(Ordering::Relaxed), 64 * 2);
        let out = runner.planar_out_channel(0, 64).unwrap();
        assert!(out.iter().all(|s| *s == 0.5));
    }

    #[test]
    fn a_runner_made_without_an_input_has_none() {
        let length = Arc::new(AtomicUsize::new(0));
        let mut runner = WebRunner::new(Box::new(Through(length.clone())), 48_000, 2, 128);
        assert!(runner.planar_in_channel_mut(0).is_none());
        runner.input_ready(128);
        assert_eq!(runner.render_quantum(128), 128);
        assert_eq!(length.load(Ordering::Relaxed), 0);
        assert_eq!(runner.counters().read().input_silent_frames, 0);
    }

    #[test]
    fn transport_sab_and_message_port_steady_state_64_quanta() {
        // 1. SharedArrayBuffer lock-free SPSC ring across 64 x 128-frame stereo quanta
        let mut runner_sab = WebRunner::new(Box::new(Tone(0.5)), 48_000, 2, 128);
        let ring = SabTransportRing::new(128 * 2 * 4);
        let mut popped = vec![0.0f32; 128 * 2];
        for _ in 0..64 {
            let pushed = runner_sab.render_quantum_to_sab(128, &ring);
            assert_eq!(pushed, 256);
            let got = ring.pop_interleaved(&mut popped);
            assert_eq!(got, 256);
            assert!((popped[0] - 0.5).abs() < 1e-6);
            assert!((popped[1] + 0.5).abs() < 1e-6);
        }

        // 2. MessagePortTransfer pre-allocated slab recycling across 64 x 128-frame stereo quanta
        let mut runner_mp = WebRunner::new(Box::new(Tone(0.75)), 48_000, 2, 128);
        let mut queue = MessagePortSlabQueue::new(4, 128 * 2);
        for _ in 0..64 {
            assert!(runner_mp.render_quantum_to_message_port(128, &mut queue));
            let (slab, len) = queue.pop_slab().unwrap();
            assert_eq!(len, 256);
            assert!((slab[0] - 0.75).abs() < 1e-6);
            assert!((slab[1] + 0.75).abs() < 1e-6);
            queue.recycle_slab(slab);
        }
    }

    #[test]
    fn transport_sab_and_message_port_overflow_and_underrun() {
        // 1. SabTransportRing underrun returns 0; overflow caps without overwriting unread data.
        let ring = SabTransportRing::new(16); // usable capacity = 15 samples
        let mut out = [0.0f32; 8];
        assert_eq!(ring.pop_interleaved(&mut out), 0);

        let src = [1.0f32; 20];
        let pushed = ring.push_interleaved(&src);
        assert_eq!(pushed, 15);
        assert_eq!(ring.push_interleaved(&[2.0f32; 4]), 0);
        assert_eq!(ring.pop_interleaved(&mut out), 8);
        assert!(out.iter().all(|&s| (s - 1.0).abs() < 1e-6));

        // 2. MessagePortSlabQueue underrun returns None; exhaustion returns false cleanly.
        let mut runner = WebRunner::new(Box::new(Tone(0.25)), 48_000, 2, 128);
        let mut queue = MessagePortSlabQueue::new(2, 128 * 2);
        assert!(queue.pop_slab().is_none());
        assert!(runner.render_quantum_to_message_port(128, &mut queue));
        assert!(runner.render_quantum_to_message_port(128, &mut queue));
        // Pool exhausted (3rd push returns false without allocating or panicking)
        assert!(!runner.render_quantum_to_message_port(128, &mut queue));
    }

    #[test]
    fn transport_sab_wrapping_across_usize_max_and_capacity_stability() {
        let mut runner = WebRunner::new(Box::new(Tone(0.5)), 48_000, 2, 128);
        let cap_out = runner.interleaved_out.capacity();
        let cap_planar = runner.planar_out.capacity();

        // Force write_pos/read_pos right before usize::MAX to verify wraparound arithmetic
        let ring = SabTransportRing::new(512);
        ring.write_pos.store(usize::MAX - 100, Ordering::Relaxed);
        ring.read_pos.store(usize::MAX - 100, Ordering::Relaxed);

        let mut popped = [0.0f32; 256];
        for _ in 0..8 {
            assert_eq!(runner.render_quantum_to_sab(128, &ring), 256);
            assert_eq!(ring.pop_interleaved(&mut popped), 256);
            assert!((popped[0] - 0.5).abs() < 1e-6);
            assert!((popped[1] + 0.5).abs() < 1e-6);
        }
        assert_eq!(runner.interleaved_out.capacity(), cap_out);
        assert_eq!(runner.planar_out.capacity(), cap_planar);
    }

    /// Calls as a browser makes them for a device that takes `quanta` × 128 frames at a time, with a clock of whole
    /// milliseconds. `gap_ms` is how much later than due the group number `gap_at` comes; the device catches up after it.
    fn late_calls(quanta: u64, gap_at: u64, gap_ms: u64, with_time: bool) -> u64 {
        let mut runner = WebRunner::new(Box::new(Tone(0.25)), 48_000, 2, 128);
        for group in 0..2_000 {
            let due = 1_700_000_000_000 + group * quanta * 128 / 48;
            let behind = if group < gap_at { 0 } else { gap_ms };
            // It stays behind only as long as the missing time lasts.
            let from_gap = group.saturating_sub(gap_at) * quanta * 128 / 48;
            let now_ms = due + behind.saturating_sub(from_gap);
            for _ in 0..quanta {
                let rendered = if with_time {
                    runner.render_quantum_at(128, now_ms * 1_000_000)
                } else {
                    runner.render_quantum(128)
                };
                assert_eq!(rendered, 128);
            }
        }
        let found = with_time.then_some(quanta as u32 * 128);
        assert_eq!(runner.period_frames(), found);
        runner.counters().read().late
    }

    #[test]
    fn a_late_call_is_counted_and_the_rests_between_groups_are_not() {
        for quanta in [1u64, 2, 3, 4, 8, 16, 32] {
            let period_ms = (quanta * 128).div_ceil(48);
            assert_eq!(late_calls(quanta, 1_000, 0, true), 0, "{quanta} on time");
            assert_eq!(
                late_calls(quanta, 1_000, 2 * period_ms + 2, true),
                1,
                "{quanta} late"
            );
        }
        // The clock made of frames cannot see it: this is what was wrong in a browser.
        assert_eq!(late_calls(4, 1_000, 500, false), 0);
    }

    #[test]
    fn a_long_silence_counts_before_the_period_is_known() {
        assert_eq!(late_calls(4, 3, 300, true), 0);
        assert_eq!(late_calls(4, 3, 400, true), 1);
    }

    #[test]
    fn the_period_follows_another_device() {
        let mut finder = PeriodFinder::new(48_000);
        let (mut now, mut period) = (0, None);
        for (quanta, groups) in [(4u64, 300), (16, 600), (2, 600)] {
            for _ in 0..groups {
                now += quanta * 128 * 1_000_000_000 / 48_000;
                for _ in 0..quanta {
                    period = finder.call(128, now).or(period);
                }
            }
            assert_eq!(period.map(u64::from), Some(quanta * 128));
        }
    }
}
