//! An engine as `js/engine-worklet.js` runs it allocates nothing: the metronome example's exported functions, called
//! natively in the worklet's order, under the guarded allocator. No test harness, so nothing else runs and is counted.

use aethergate::{Granted, Io, Process};
use aethergate_web::WebRunner;
use runecraft_rt::alloc_guard::{GuardedAlloc, allocation_count};

#[path = "../examples/metronome/lib.rs"]
mod metronome;

#[global_allocator]
static GUARD: GuardedAlloc = GuardedAlloc;

/// Plays what it hears.
struct Through;
impl Process for Through {
    fn prepare(&mut self, _granted: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        io.output.fill(0.0);
        let heard = io.input.len().min(io.output.len());
        io.output[..heard].copy_from_slice(&io.input[..heard]);
    }
}

/// A runner with an input, as a worklet with a microphone calls it: a minute of quanta, each with what came in.
fn a_minute_with_an_input() {
    let mut runner = WebRunner::with_input(Box::new(Through), 48_000, 2, 128);
    let before = allocation_count();
    let mut the_same = true;
    for block in 0..22_500u32 {
        let level = (block % 200) as f32 / 256.0;
        for channel in 0..2 {
            if let Some(room) = runner.planar_in_channel_mut(channel) {
                room.fill(level + channel as f32);
            }
        }
        runner.input_ready(128);
        runner.render_quantum(128);
        for channel in 0..2 {
            let out = runner.planar_out_channel(channel, 128).unwrap_or(&[]);
            the_same &= out.len() == 128 && out.iter().all(|s| *s == level + channel as f32);
        }
    }
    let allocations = allocation_count() - before;
    assert_eq!(
        allocations, 0,
        "allocations in a minute of blocks with an input"
    );
    assert!(the_same, "what came in is not what went out");
    println!("a minute of blocks with an input: {allocations} allocations");
}

fn main() {
    // A count that cannot move would prove nothing.
    let before = allocation_count();
    drop(std::hint::black_box(Box::new(0u8)));
    assert!(allocation_count() > before, "the guard counts nothing");

    assert!(metronome::start(48_000));
    assert!(!metronome::tempo(0.0), "a refused tempo");
    metronome::play(true);

    // A minute at 120 beats a minute, half of it at 240, changed within a beat.
    let before = allocation_count();
    let (mut steps, mut last) = (0, None);
    let mut clicks_on_their_frames = true;
    for block in 0..22_500u64 {
        if block == 11_300 {
            metronome::tempo(240.0);
        }
        // Four calls in a row for a device that takes 512 frames at a time.
        metronome::render(128, (block / 4 * 512) as f64 / 48.0);
        while metronome::next_step() {
            steps += 1;
            last = Some(metronome::step());
            clicks_on_their_frames &= metronome::step_frame() + 128.0 >= (block * 128) as f64;
        }
    }
    let allocations = allocation_count() - before;
    assert_eq!(allocations, 0, "allocations in a minute of blocks");
    // 60.3 beats and then 119.5, and the first is on frame 0.
    assert_eq!(steps, 180, "beats");
    assert!(last.is_some_and(|step| (0..4).contains(&step)));
    assert!(clicks_on_their_frames, "a beat was announced late");
    assert_eq!(metronome::late(), 0.0, "late calls");
    println!("a minute of blocks: {steps} beats announced, {allocations} allocations");
    a_minute_with_an_input();
}
