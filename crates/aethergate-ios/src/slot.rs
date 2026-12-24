//! The render callback and the memory it may touch.
//!
//! CoreAudio is never given a pointer. Its reference value is a token: a slot number and a generation. Slots are static, so a
//! callback that arrives late, even after its stream was closed and the slot reused, reads valid memory, sees another
//! generation and writes silence.
//!
//! A stream's state is reached only between two steps of a callback: it adds itself to `active`, then finds its own generation in
//! `admitted`. Closing clears `admitted` and then waits for `active` to be zero. All four are sequentially consistent,
//! so either the callback sees the closed gate or the closer sees the callback.

use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicU32, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
};
use std::time::{Duration, Instant};

use crate::recreate::Render;
use runecraft_rt::clock;

/// Streams that can be open, or quarantined, at once.
pub(crate) const SLOTS: usize = if cfg!(test) { 64 } else { 8 };
const SLOT_BITS: u32 = 8;
pub(crate) const CHANNELS: usize = 2;
const FRAME_BYTES: usize = CHANNELS * size_of::<f32>();

pub(crate) const PARAM_ERROR: i32 = -50;
const OUTPUT_IS_SILENCE: u32 = 1 << 4;
const SAMPLE_TIME_VALID: u32 = 1;

/// `AudioBuffer`.
#[repr(C)]
pub(crate) struct Buffer {
    pub channels: u32,
    pub bytes: u32,
    pub data: *mut c_void,
}

/// `AudioBufferList`, with its first buffer.
#[repr(C)]
pub(crate) struct BufferList {
    pub count: u32,
    pub buffers: [Buffer; 1],
}

/// `AudioTimeStamp`.
#[repr(C)]
pub(crate) struct TimeStamp {
    pub sample_time: f64,
    pub host_time: u64,
    pub rate_scalar: f64,
    pub word_clock: u64,
    pub smpte: [u32; 6],
    pub flags: u32,
    pub reserved: u32,
}
const _: () = assert!(size_of::<Buffer>() == 16);
const _: () = assert!(size_of::<BufferList>() == 24);
const _: () = assert!(size_of::<TimeStamp>() == 64);
const _: () = assert!(size_of::<usize>() == 8, "a token needs 64 bits");

/// What a [`Tap`] is told about one admitted callback.
#[derive(Clone, Copy, Debug)]
// Without the `tap` feature nothing outside the crate can install a tap, so nothing reads these.
#[cfg_attr(not(feature = "tap"), allow(dead_code))]
pub struct TapCall {
    /// The frames the device asked for.
    pub frames: usize,
    /// The bytes the device's buffer holds.
    pub bytes: usize,
}

/// A test observer on the audio thread, called with the finished interleaved buffer of each admitted callback. It must
/// not allocate, lock or wait. The buffer is silenced after it returns, so a test plays nothing aloud.
pub trait Tap: Send + Sync {
    /// The callback began (before anything else happens in it).
    fn enter(&self) {}
    /// The finished samples.
    fn block(&self, call: TapCall, samples: &[f32]);
    /// The callback is about to return.
    fn exit(&self) {}
}

/// What only the admitted callback, and the closer after the drain, may touch.
pub(crate) struct State {
    /// The stream's runner, behind the start it belongs to.
    pub render: Render,
    pub tap: Option<std::sync::Arc<dyn Tap>>,
}

/// A slot's callback counts, for the stream that owns it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallbackCounts {
    /// Callbacks that carried this stream's token.
    pub calls: u64,
    /// Those that were given silence and an error: the stream was closed, or the buffer did not fit the request.
    pub refused: u64,
    /// Frames the admitted ones carried.
    pub frames: u64,
}

struct Slot {
    /// The generation that may render. 0: closed.
    admitted: AtomicU64,
    /// The generation that owns the slot. 0: free.
    owner: AtomicU64,
    /// Callbacks inside.
    active: AtomicU32,
    busy: AtomicBool,
    max_frames: AtomicUsize,
    calls: AtomicU64,
    refused: AtomicU64,
    frames: AtomicU64,
    state: UnsafeCell<Option<Box<State>>>,
}

// SAFETY: `state` is written by the slot's owner while the gate is closed and no callback is inside, and used by the one
// admitted callback that holds `busy`. `State` is `Send` (checked below). Everything else is atomic.
unsafe impl Sync for Slot {}
const _: fn() = || {
    fn send<T: Send>() {}
    send::<State>();
};

static TABLE: [Slot; SLOTS] = [const {
    Slot {
        admitted: AtomicU64::new(0),
        owner: AtomicU64::new(0),
        active: AtomicU32::new(0),
        busy: AtomicBool::new(false),
        max_frames: AtomicUsize::new(0),
        calls: AtomicU64::new(0),
        refused: AtomicU64::new(0),
        frames: AtomicU64::new(0),
        state: UnsafeCell::new(None),
    }
}; SLOTS];
static GENERATION: AtomicU64 = AtomicU64::new(1);
/// Callbacks whose stream no longer owned its slot.
static STALE: AtomicU64 = AtomicU64::new(0);
static QUARANTINED: AtomicU64 = AtomicU64::new(0);

/// Callbacks that arrived after their stream's slot had moved on.
pub(crate) fn stale() -> u64 {
    STALE.load(Relaxed)
}

/// Streams whose teardown could not be confirmed. Their state is kept for the life of the process.
pub(crate) fn quarantined() -> u64 {
    QUARANTINED.load(Relaxed)
}

/// Slots in use, the quarantined ones included.
pub(crate) fn in_use() -> usize {
    TABLE.iter().filter(|s| s.owner.load(Acquire) != 0).count()
}

/// The callbacks' memory did not drain: it was kept, not freed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Quarantined;

/// An open's claim on a slot. It is given up by [`Claim::release`] or [`Claim::quarantine`] only.
#[derive(Debug)]
pub(crate) struct Claim {
    index: usize,
    generation: u64,
}

impl Claim {
    /// A free slot, its gate closed and its counters at zero.
    pub(crate) fn reserve() -> Option<Claim> {
        let generation = GENERATION.fetch_add(1, Relaxed);
        let index = TABLE.iter().position(|s| {
            s.owner
                .compare_exchange(0, generation, AcqRel, Relaxed)
                .is_ok()
        })?;
        let slot = &TABLE[index];
        slot.max_frames.store(0, Relaxed);
        for n in [&slot.calls, &slot.refused, &slot.frames] {
            n.store(0, Relaxed);
        }
        Some(Claim { index, generation })
    }

    /// What the callbacks will use. Before [`Claim::admit`], once.
    pub(crate) fn fill(&mut self, max_frames: usize, state: State) {
        let slot = self.slot();
        slot.max_frames.store(max_frames, Relaxed);
        // SAFETY: the gate has been closed since the last owner's callbacks left, and this claim owns the slot.
        unsafe { *slot.state.get() = Some(Box::new(state)) };
    }

    fn slot(&self) -> &'static Slot {
        &TABLE[self.index]
    }

    /// What CoreAudio is given.
    pub(crate) fn token(&self) -> usize {
        ((self.generation << SLOT_BITS) as usize) | self.index
    }

    /// Lets this stream's callbacks render.
    pub(crate) fn admit(&self) {
        self.slot().admitted.store(self.generation, SeqCst);
    }

    /// No callback that starts from here on renders.
    pub(crate) fn close_gate(&self) {
        self.slot().admitted.store(0, SeqCst);
    }

    pub(crate) fn counts(&self) -> CallbackCounts {
        let s = self.slot();
        CallbackCounts {
            calls: s.calls.load(Acquire),
            refused: s.refused.load(Acquire),
            frames: s.frames.load(Acquire),
        }
    }

    /// Closes the gate, waits for the callbacks inside and frees the state. If one is still inside after `patience`, the
    /// slot and the state are kept for good.
    pub(crate) fn release(self, patience: Duration) -> Result<CallbackCounts, Quarantined> {
        self.close_gate();
        let slot = self.slot();
        let began = Instant::now();
        while slot.active.load(SeqCst) != 0 && !cfg!(mutant_ios_drain_ignored) {
            if began.elapsed() >= patience {
                self.quarantine();
                return Err(Quarantined);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        // SAFETY: the gate is closed and no callback is inside, so none can reach the state again.
        let state = unsafe { (*slot.state.get()).take() };
        drop(state);
        let counts = self.counts();
        slot.owner.store(0, Release);
        Ok(counts)
    }

    /// Gives the slot and its state up without freeing or reusing them.
    pub(crate) fn quarantine(self) {
        self.close_gate();
        QUARANTINED.fetch_add(1, Relaxed);
    }
}

/// `AURenderCallback`.
///
/// # Safety
/// CoreAudio calls it with its own buffers: `list`, when not null, is a live `AudioBufferList` whose first buffer has
/// `mDataByteSize` writable bytes; `flags` and `stamp` are null or live.
pub(crate) unsafe extern "C" fn render(
    refcon: *mut c_void,
    flags: *mut u32,
    stamp: *const TimeStamp,
    bus: u32,
    frames: u32,
    list: *mut BufferList,
) -> i32 {
    let token = refcon as usize as u64;
    let Some(slot) = TABLE.get((token & ((1 << SLOT_BITS) - 1)) as usize) else {
        return PARAM_ERROR;
    };
    slot.active.fetch_add(1, SeqCst);
    // SAFETY: the caller's promise, passed on.
    let status = unsafe { slot.call(token >> SLOT_BITS, flags, stamp, bus, frames as usize, list) };
    slot.active.fetch_sub(1, SeqCst);
    status
}

impl Slot {
    /// # Safety
    /// As [`render`], and this call is counted in `active`.
    unsafe fn call(
        &self,
        generation: u64,
        flags: *mut u32,
        stamp: *const TimeStamp,
        bus: u32,
        frames: usize,
        list: *mut BufferList,
    ) -> i32 {
        let owned = self.owner.load(Acquire) == generation;
        if owned {
            self.calls.fetch_add(1, Relaxed);
        } else {
            STALE.fetch_add(1, Relaxed);
        }
        let set_silent = |silent: bool| {
            // SAFETY: null or live, by the caller's promise.
            if let Some(f) = unsafe { flags.as_mut() } {
                *f = (*f & !OUTPUT_IS_SILENCE) | if silent { OUTPUT_IS_SILENCE } else { 0 };
            }
        };
        set_silent(true);
        let refuse = || {
            if owned {
                self.refused.fetch_add(1, Release);
            }
            PARAM_ERROR
        };
        // SAFETY: null or live, by the caller's promise.
        let Some(list) = (unsafe { list.as_mut() }) else {
            return refuse();
        };
        let buffer = &mut list.buffers[0];
        let limit = self.max_frames.load(Relaxed);
        let holds = buffer.bytes as usize;
        if list.count == 0 || buffer.data.is_null() {
            return refuse();
        }
        // SAFETY: the buffer has `holds` writable bytes. Never more than one full slice, whatever it claims.
        unsafe {
            buffer
                .data
                .cast::<u8>()
                .write_bytes(0, holds.min(limit * FRAME_BYTES))
        };

        let admitted = self.admitted.load(SeqCst);
        let mine = if cfg!(mutant_ios_admission_bypassed) {
            true
        } else if cfg!(mutant_ios_stale_generation) {
            admitted != 0
        } else {
            admitted == generation
        };
        let needs = if cfg!(mutant_ios_byte_capacity) {
            frames * size_of::<f32>()
        } else {
            frames * FRAME_BYTES
        };
        let fits = list.count == 1
            && buffer.channels as usize == CHANNELS
            && frames <= limit
            && holds >= needs
            && buffer.data.cast::<f32>().is_aligned();
        if !mine || bus != 0 || !fits || self.busy.swap(true, Acquire) {
            return refuse();
        }
        // SAFETY: admitted while counted in `active`, so the closer has not freed it; `busy` makes this the only user.
        let state = unsafe { &mut *self.state.get() };
        let played = if let Some(state) = state {
            // SAFETY: `fits`: at least `frames` stereo samples, aligned, ours for this call.
            let out = unsafe {
                std::slice::from_raw_parts_mut(buffer.data.cast::<f32>(), frames * CHANNELS)
            };
            // SAFETY: null or live, by the caller's promise.
            let sample_time = unsafe { stamp.as_ref() }
                .filter(|t| t.flags & SAMPLE_TIME_VALID != 0)
                .map(|t| t.sample_time);
            state.play(frames, holds, out, sample_time);
            set_silent(state.tap.is_some());
            self.frames.fetch_add(frames as u64, Release);
            true
        } else {
            false
        };
        self.busy.store(false, Release);
        if played { 0 } else { refuse() }
    }
}

impl State {
    fn play(&mut self, frames: usize, bytes: usize, out: &mut [f32], sample_time: Option<f64>) {
        if let Some(tap) = &self.tap {
            tap.enter();
        }
        let host_ns = clock::ticks_to_ns(clock::host_ticks());
        // A thread's first call primes it and is silent; the song loses no frame to it.
        self.render.render(out, sample_time, host_ns);
        if let Some(tap) = &self.tap {
            tap.block(TapCall { frames, bytes }, out);
            out.fill(0.0);
            tap.exit();
        }
    }
}
