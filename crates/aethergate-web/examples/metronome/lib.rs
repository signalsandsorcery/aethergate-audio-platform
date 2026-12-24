//! A metronome in a web page: an engine in an AudioWorklet, and a light on the beat that is heard.
//!
//! ```sh
//! cargo build --release -p aethergate-web --example metronome --target wasm32-unknown-unknown
//! python3 -m http.server 8000 --bind 127.0.0.1
//! ```
//!
//! Then open <http://127.0.0.1:8000/crates/aethergate-web/examples/metronome/>.
//!
//! These are the functions that `js/engine-worklet.js` calls, and two of its own, [`tempo`] and [`play`].

use std::cell::RefCell;
use std::f32::consts::TAU;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use aethergate::{Granted, Io, Process};
use aethergate_web::{StepAnnouncer, WebRunner};

const BLOCK: u32 = 128;
const BEATS: f64 = 4.0;

/// Where the beats are: `at` beats at frame `from`, and `speed` more with each frame. Stopped at speed 0.
#[derive(Clone, Copy)]
struct Beats {
    from: u64,
    at: f64,
    speed: f64,
}

impl Beats {
    fn beats(&self, frame: u64) -> f64 {
        self.at + frame.saturating_sub(self.from) as f64 * self.speed
    }

    /// The beat of the bar that sounds on `frame`.
    fn step(&self, frame: u64) -> i32 {
        if self.speed > 0.0 {
            (self.beats(frame) % BEATS) as i32
        } else {
            StepAnnouncer::NONE
        }
    }
}

/// Hands [`Beats`] to the callback. In a worklet it is written and read on one thread, between two blocks; with a second
/// thread the three numbers would have to change as one.
#[derive(Default)]
struct Shared([AtomicU64; 3]);

impl Shared {
    fn set(&self, beats: Beats) {
        let values = [beats.from, beats.at.to_bits(), beats.speed.to_bits()];
        for (slot, value) in self.0.iter().zip(values) {
            slot.store(value, Relaxed);
        }
    }

    fn get(&self) -> Beats {
        let [from, at, speed] = self.0.each_ref().map(|slot| slot.load(Relaxed));
        Beats {
            from,
            at: f64::from_bits(at),
            speed: f64::from_bits(speed),
        }
    }
}

struct Click {
    shared: Arc<Shared>,
    rate: f32,
    /// The beat that sounds, and the frames since it began.
    beat: i32,
    age: u32,
}

impl Process for Click {
    fn prepare(&mut self, granted: &Granted) {
        self.rate = granted.rate as f32;
    }

    fn process(&mut self, io: &mut Io<'_>) {
        let beats = self.shared.get();
        for (n, frame) in io.output.chunks_mut(io.channels).enumerate() {
            let beat = beats.step(io.time.device_frame + n as u64);
            if beat != self.beat {
                self.beat = beat;
                self.age = 0;
            }
            let seconds = self.age as f32 / self.rate;
            let pitch = if beat == 0 { 1_760.0 } else { 880.0 };
            let level = if beat < 0 {
                0.0
            } else {
                0.4 * (-seconds * 60.0).exp()
            };
            frame.fill(level * (TAU * pitch * seconds).sin());
            self.age += 1;
        }
    }
}

struct Metronome {
    runner: WebRunner,
    shared: Arc<Shared>,
    /// Frames rendered.
    now: u64,
    rate: u32,
    /// Beats a minute.
    tempo: f64,
    playing: bool,
    steps: StepAnnouncer,
}

impl Metronome {
    /// Another tempo, a start or a stop, from the next frame on. The beat goes on from where it is.
    fn change(&mut self) {
        let (now, before) = (self.now, self.shared.get());
        self.steps.take_back(now, |frame| before.step(frame));
        self.shared.set(Beats {
            from: now,
            at: if self.playing && before.speed > 0.0 {
                before.beats(now)
            } else {
                0.0
            },
            speed: if self.playing {
                self.tempo / (60.0 * f64::from(self.rate))
            } else {
                0.0
            },
        });
    }
}

thread_local!(static METRONOME: RefCell<Option<Metronome>> = const { RefCell::new(None) });

fn with<T>(f: impl FnOnce(&mut Metronome) -> T) -> Option<T> {
    METRONOME.with_borrow_mut(|metronome| metronome.as_mut().map(f))
}

/// Builds the engine at the browser's sample rate.
#[unsafe(no_mangle)]
pub extern "C" fn start(sample_rate: u32) -> bool {
    let shared = Arc::new(Shared::default());
    let click = Click {
        shared: shared.clone(),
        rate: 0.0,
        beat: StepAnnouncer::NONE,
        age: 0,
    };
    METRONOME.set(Some(Metronome {
        runner: WebRunner::new(Box::new(click), sample_rate, 2, BLOCK),
        shared,
        now: 0,
        rate: sample_rate,
        tempo: 120.0,
        playing: false,
        steps: StepAnnouncer::default(),
    }));
    sample_rate > 0
}

/// Where a channel's rendered frames are.
#[unsafe(no_mangle)]
pub extern "C" fn output(channel: usize) -> *const f32 {
    with(|m| {
        let frames = m.runner.planar_out_channel(channel, BLOCK as usize);
        frames.map_or(std::ptr::null(), <[f32]>::as_ptr)
    })
    .unwrap_or(std::ptr::null())
}

/// The audio callback, called at `ms` milliseconds. Allocates nothing.
#[unsafe(no_mangle)]
pub extern "C" fn render(frames: usize, ms: f64) {
    with(|m| m.now += m.runner.render_quantum_at(frames, (ms * 1e6) as u64) as u64);
}

/// Calls that came late so far.
#[unsafe(no_mangle)]
pub extern "C" fn late() -> f64 {
    with(|m| m.runner.counters().read().late as f64).unwrap_or(0.0)
}

/// Goes to the next beat that begins within 50 ms.
#[unsafe(no_mangle)]
pub extern "C" fn next_step() -> bool {
    with(|m| {
        let beats = m.shared.get();
        let until = m.now + u64::from(m.rate / 20);
        m.steps.next(until, |frame| beats.step(frame))
    })
    .unwrap_or(false)
}

/// The beat announced last.
#[unsafe(no_mangle)]
pub extern "C" fn step() -> i32 {
    with(|m| m.steps.step()).unwrap_or(StepAnnouncer::NONE)
}

/// The frame it begins on.
#[unsafe(no_mangle)]
pub extern "C" fn step_frame() -> f64 {
    with(|m| m.steps.frame() as f64).unwrap_or(0.0)
}

/// Sets the beats a minute. False if the metronome does not go that slow or fast.
#[unsafe(no_mangle)]
pub extern "C" fn tempo(bpm: f64) -> bool {
    let taken = (30.0..=300.0).contains(&bpm);
    if taken {
        with(|m| {
            m.tempo = bpm;
            m.change();
        });
    }
    taken
}

/// Starts on the first beat, or stops.
#[unsafe(no_mangle)]
pub extern "C" fn play(on: bool) {
    with(|m| {
        m.playing = on;
        m.change();
    });
}
