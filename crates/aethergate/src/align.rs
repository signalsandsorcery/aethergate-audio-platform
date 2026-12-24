//! A recording lined up with what was heard, and the input laid down by its frames.
//!
//! An app that records over something it plays has two streams: an output and an input. Each counts its own frames,
//! on its own device clock. This module answers three questions for such an app, with plain arithmetic: no device, no
//! thread, and nothing here is called from an audio callback.
//!
//! # Which input frame was captured when an output frame was heard? [`align`]
//!
//! The only bridge between the two streams is time, read from one clock by both callbacks. Each callback hands the
//! control side one [`Call`] for every call: its first device frame, how many frames, and when it began.
//!
//! 1. **When does output frame `f` sound?** A call that renders frames `f..f+n` begins about `n` frames before `f`
//!    reaches the device, and the device adds its own latency. So `heard(f) = line_out + f/rate + latency_out`, where
//!    `latency_out` is what waits in front of the device where that was measured
//!    ([`crate::LatencyReport::output_queue_frames`]) and the call's buffer elsewhere, plus what the device reports, and
//!    `line_out` is the call start of frame 0.
//! 2. **When was input frame `g` captured?** A call that brings frames `g..g+m` begins once all of them are in, plus
//!    the device's reported input latency. So `captured(g) = line_in + g/rate − latency_in`, where `line_in` is the
//!    call start of frame 0 (the call that ends at frame 0). Where the backend gives each call's capture time
//!    ([`Granted::capture_time`]), that time is used directly and no latency is subtracted.
//! 3. **The lines.** A callback is never called early, only late. So each line is the *earliest* call start seen,
//!    over the calls within a second of the frame that is asked for. Late calls, on a busy machine, do not move it;
//!    how far the others lie above it is reported as the spread.
//!
//! The answer is the `g` with `captured(g) = heard(f)`, rounded to the nearest frame.
//!
//! What it cannot know: a latency that the backend does not report counts as 0, so the answer can be late by what the
//! devices hide. And it lines up one moment: two device clocks that drift apart during a long recording are not
//! corrected. Where a backend gives [`crate::IoTime::device_ns`], the time a call's first frame is at the device, a
//! line through the calls is not needed at all; this module does not use it yet.
//!
//! # Which output frame was heard at a moment? [`heard_at`]
//!
//! A key is pressed, a pad is hit: the app has a time, and wants the frame the player heard as they did it. This is
//! the output's line of step 1 read the other way: `f = (t − line_out) · rate − latency_out`, to the nearest frame.
//! No input stream is needed. The moment must be on the clock that the output's calls were read from.
//!
//! What is counted, and what is an estimate:
//!
//! - **Counted:** the device frames of the calls. The backend counts them; nothing here guesses them.
//! - **An estimate: when a call began.** A clock is read at the start of each callback. The earliest call of the
//!   second around the moment makes the line, so one late call does not move the answer. If every call of that second
//!   was late, the answer is an earlier frame than was heard, by that much. The spread says how uneven they were.
//! - **An estimate: the latency.** It is what the device says of itself. What it does not say counts as 0, and then
//!   the answer is a later frame than was heard, by what is hidden.
//! - **Not known here: how old the moment is.** A key press has a time stamp from the system or the browser. Between
//!   the finger and that stamp lie the keyboard and its driver. An app can let the player tap along to a click and
//!   take the average away; this module cannot see it.
//! - **Not corrected:** the device's clock and the system's clock do not run at exactly the same speed. Only calls
//!   within a second of the moment are used, so this does not add up over a long take.
//!
//! Where the platform itself says which frame is at the device at a time, as a browser does with
//! `AudioContext.getOutputTimestamp()` (its `contextTime` and `performanceTime`; MDN Web Docs,
//! <https://developer.mozilla.org/en-US/docs/Web/API/AudioContext/getOutputTimestamp>), hand that pair over as one
//! [`Call`] with no frames and ask with [`StreamFacts::at_the_device`]: the pair is the line, and no latency is added.
//! What the browser gives there is its own estimate.
//!
//! # What arrived, and what did not? [`Laid`]
//!
//! Input blocks are laid down by their device frame. A jump in the device frame, because the device lost frames or
//! the app had no room for them, is filled with silence of the same length. So everything after it stays in its
//! place, and the gap is counted and listed with its cause.
//!
//! # Example
//!
//! ```
//! use aethergate::align::{Call, Laid, StreamFacts, align, heard_at};
//!
//! let output = StreamFacts { rate: 48_000, latency_frames: 480, capture_time: false };
//! let input = StreamFacts { rate: 48_000, latency_frames: 0, capture_time: false };
//! // What the two callbacks handed over. An output call begins as its first frame is due, an input call when its
//! // last one is in.
//! let ms = |n: u64| n * 1_000_000;
//! let out_calls: Vec<Call> = (0..100).map(|k| Call { frame: k * 480, frames: 480, ns: ms(10 * k) }).collect();
//! let in_calls: Vec<Call> = (0..100).map(|k| Call { frame: k * 480, frames: 480, ns: ms(10 * k + 10) }).collect();
//!
//! // Which input frame was captured as output frame 24,000 left the device? 480 frames of latency later.
//! let lined_up = align(output, input, &out_calls, &in_calls, 24_000).unwrap();
//! assert_eq!(lined_up.input_frame, 24_480);
//!
//! // A key was pressed at 510 ms. Which output frame did the player hear then? The one of the call at 500 ms.
//! let heard = heard_at(output, &out_calls, ms(510)).unwrap();
//! assert_eq!(heard.output_frame, 24_000);
//!
//! // The input laid down by its device frames: 100 frames never arrived, and are silence.
//! let mut laid = Laid::new(48_000, 1, 16);
//! laid.lay(0, 0, &[0.5; 480]);
//! laid.lay(580, 100, &[0.5; 480]);
//! assert_eq!((laid.gap_frames(), laid.frames()), (100, 1_060));
//! ```

use std::fmt;

use crate::Granted;

/// How far from the frame that is asked for a call may be and still be used for a line, in seconds.
const WINDOW_S: f64 = 1.0;

/// One stream's timing facts, from its grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFacts {
    /// The sample rate.
    pub rate: u32,
    /// Frames from a call's start to the device, for output (buffer, device, safety), or from the device to a call's
    /// end, for input (device, safety). Whatever the backend does not report counts as 0.
    pub latency_frames: u32,
    /// Input only: each call's time is when its first frame was captured.
    pub capture_time: bool,
}

impl StreamFacts {
    /// The output facts of `g`. Take the running grant ([`crate::Stream::grant`]), a second after the start: it has the
    /// wait that was measured, where a backend measures it, and on Windows that is several periods.
    pub fn output(g: &Granted) -> StreamFacts {
        let l = &g.latency;
        StreamFacts {
            rate: g.rate,
            latency_frames: l.output_queue_frames.unwrap_or_else(|| {
                l.buffer_frames.unwrap_or(g.period_frames) + l.output_safety_frames.unwrap_or(0)
            }) + l.output_device_frames.unwrap_or(0),
            capture_time: false,
        }
    }

    /// The facts of an output whose calls say when their frame is at the device itself, not when a callback began:
    /// no latency is added. See the [module](self) for where such a pair comes from.
    pub fn at_the_device(rate: u32) -> StreamFacts {
        StreamFacts {
            rate,
            latency_frames: 0,
            capture_time: false,
        }
    }

    /// The input facts of `g`. `own_clock`: the app reads its own clock at each call, so a capture time from the
    /// backend is not what its [`Call`]s hold.
    pub fn input(g: &Granted, own_clock: bool) -> StreamFacts {
        let l = &g.latency;
        StreamFacts {
            rate: g.rate,
            latency_frames: l.input_device_frames.unwrap_or(0) + l.input_safety_frames.unwrap_or(0),
            capture_time: g.capture_time && !own_clock,
        }
    }
}

/// One call of a stream, as its callback saw it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Call {
    /// The device frame of the call's first frame ([`crate::IoTime::device_frame`]).
    pub frame: u64,
    /// Frames in the call.
    pub frames: u32,
    /// When the call began, in nanoseconds, on a clock that both streams read. For an input whose backend gives the
    /// capture time, when its first frame was captured.
    pub ns: u64,
}

impl Call {
    /// The device frame after the call's last one.
    pub fn end(&self) -> u64 {
        self.frame + u64::from(self.frames)
    }

    /// Take `next` in if it is the rest of this call: it has the same time and goes on where this one ends. A
    /// callback that hands a long call over in pieces makes one call of them again with this. Returns whether it did.
    pub fn extend(&mut self, next: &Call) -> bool {
        let same = next.ns == self.ns && next.frame == self.end();
        if same {
            self.frames += next.frames;
        }
        same
    }
}

/// Where an output frame lies in the input, and from what it was worked out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Alignment {
    /// The output device frame that was asked for.
    pub output_frame: u64,
    /// The input device frame that was captured as it was heard.
    pub input_frame: u64,
    /// The output latency used, in frames of the output.
    pub out_latency_frames: u32,
    /// The input latency used, in frames of the input. 0 where the calls carry the capture time.
    pub in_latency_frames: u32,
    /// How many output calls the line was found from.
    pub out_calls: usize,
    /// How much later than the earliest of them these calls began on average, in frames of the output.
    pub out_spread_frames: f64,
    /// How many input calls the line was found from.
    pub in_calls: usize,
    /// How much later than the earliest of them these calls began on average, in frames of the input.
    pub in_spread_frames: f64,
}

/// Why two streams could not be lined up, or a moment not be found in the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AlignError {
    /// No output call within a second of the frame, or of the moment.
    NoOutputCall,
    /// No input call within a second of the moment the frame was heard.
    NoInputCall,
    /// The frame was heard before the input's frame 0 was captured.
    BeforeTheInput,
    /// The moment was before the output's frame 0 was heard.
    BeforeTheOutput,
}

impl fmt::Display for AlignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AlignError::NoOutputCall => "no output call within a second of it",
            AlignError::NoInputCall => "no input call within a second of the moment it was heard",
            AlignError::BeforeTheInput => "it was heard before the input's first frame",
            AlignError::BeforeTheOutput => "it was before the output's first frame was heard",
        })
    }
}

impl std::error::Error for AlignError {}

/// The input frame that was captured as output frame `heard` left the device.
///
/// `out_calls` and `in_calls` are the calls of the two streams so far, in any order. Only those within a second of
/// `heard` are used. See the [module](self) for the arithmetic and for what it cannot know.
pub fn align(
    output: StreamFacts,
    input: StreamFacts,
    out_calls: &[Call],
    in_calls: &[Call],
    heard: u64,
) -> Result<Alignment, AlignError> {
    let (out_rate, in_rate) = (f64::from(output.rate), f64::from(input.rate));
    let ns_out = 1e9 / out_rate;
    let ns_in = 1e9 / in_rate;
    // 1. The output line: the earliest (call start − frame time) over calls near the frame.
    let near = |frame: u64| frame.abs_diff(heard) as f64 <= WINDOW_S * out_rate;
    let (out_line, out_spread, out_count) = earliest(
        out_calls
            .iter()
            .filter(|c| near(c.frame))
            .map(|c| c.ns as f64 - c.frame as f64 * ns_out),
    )
    .ok_or(AlignError::NoOutputCall)?;
    let moment = out_line + (heard as f64 + f64::from(output.latency_frames)) * ns_out;
    // 2. The input line, over calls near that moment.
    let near = |ns: u64| (ns as f64 - moment).abs() <= WINDOW_S * 1e9;
    let (in_line, in_spread, in_count) =
        earliest(in_calls.iter().filter(|c| near(c.ns)).map(|c| {
            let at = if input.capture_time { c.frame } else { c.end() };
            c.ns as f64 - at as f64 * ns_in
        }))
        .ok_or(AlignError::NoInputCall)?;
    let in_latency = if input.capture_time {
        0
    } else {
        input.latency_frames
    };
    // 3. The input frame captured at that moment.
    let start = ((moment - in_line) / ns_in + f64::from(in_latency)).round();
    if start < 0.0 {
        return Err(AlignError::BeforeTheInput);
    }
    Ok(Alignment {
        output_frame: heard,
        input_frame: start as u64,
        out_latency_frames: output.latency_frames,
        in_latency_frames: in_latency,
        out_calls: out_count,
        out_spread_frames: out_spread / ns_out,
        in_calls: in_count,
        in_spread_frames: in_spread / ns_in,
    })
}

/// Which output frame was heard at a moment, and from what it was worked out.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Heard {
    /// The moment that was asked for, in nanoseconds on the clock of the calls.
    pub ns: u64,
    /// The output device frame that was heard then. It may be one that no call has rendered yet: the line goes on.
    pub output_frame: u64,
    /// The output latency used, in frames.
    pub out_latency_frames: u32,
    /// How many output calls the line was found from.
    pub out_calls: usize,
    /// How much later than the earliest of them these calls began on average, in frames.
    pub out_spread_frames: f64,
}

/// The output frame that was heard at the moment `ns`: the frame a player heard as they pressed a key then.
///
/// `out_calls` are the calls of the output so far, in any order. Only those that began within a second of `ns` are
/// used. See the [module](self) for the arithmetic, and for what in it is counted and what is an estimate.
pub fn heard_at(output: StreamFacts, out_calls: &[Call], ns: u64) -> Result<Heard, AlignError> {
    let ns_out = 1e9 / f64::from(output.rate);
    let near = |c: &&Call| c.ns.abs_diff(ns) as f64 <= WINDOW_S * 1e9;
    // The same line as `align` finds: the earliest (call start − frame time).
    let (line, spread, count) = earliest(
        out_calls
            .iter()
            .filter(near)
            .map(|c| c.ns as f64 - c.frame as f64 * ns_out),
    )
    .ok_or(AlignError::NoOutputCall)?;
    let frame = ((ns as f64 - line) / ns_out - f64::from(output.latency_frames)).round();
    if frame < 0.0 {
        return Err(AlignError::BeforeTheOutput);
    }
    Ok(Heard {
        ns,
        output_frame: frame as u64,
        out_latency_frames: output.latency_frames,
        out_calls: count,
        out_spread_frames: spread / ns_out,
    })
}

/// The earliest of `values`, how far the average is above it, and how many there were.
fn earliest(values: impl Iterator<Item = f64>) -> Option<(f64, f64, usize)> {
    let (mut min, mut sum, mut n) = (f64::INFINITY, 0.0, 0usize);
    for v in values {
        min = min.min(v);
        sum += v;
        n += 1;
    }
    (n > 0).then(|| (min, sum / n as f64 - min, n))
}

/// Frames missing from the input, laid down as silence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    /// The input device frame where it starts.
    pub at: u64,
    /// How long it is, in frames.
    pub frames: u64,
    /// Of these, how many the device said it lost. The rest the app had no room for.
    pub device_lost: u64,
}

/// The input as it arrived, laid down by its device frames, with silence where frames are missing.
///
/// Its room is made once, in [`Laid::new`]. [`Laid::lay`] never allocates: what does not fit is counted, not kept.
#[derive(Clone, Debug)]
pub struct Laid {
    channels: usize,
    /// The most samples and gaps that are kept: the room made at the start.
    room: usize,
    listed: usize,
    /// Interleaved, from `first`.
    samples: Vec<f32>,
    first: Option<u64>,
    end: u64,
    unkept: u64,
    gaps: Vec<Gap>,
    gap_frames: u64,
    gaps_unlisted: u64,
    went_back: u64,
}

impl Laid {
    /// Room for `frames` frames of `channels` channels (at least one), and for `gaps_listed` gaps listed one by one.
    pub fn new(frames: usize, channels: usize, gaps_listed: usize) -> Laid {
        let channels = channels.max(1);
        Laid {
            channels,
            room: frames * channels,
            listed: gaps_listed,
            samples: Vec::with_capacity(frames * channels),
            first: None,
            end: 0,
            unkept: 0,
            gaps: Vec::with_capacity(gaps_listed),
            gap_frames: 0,
            gaps_unlisted: 0,
            went_back: 0,
        }
    }

    /// Lay down one block: `samples`, interleaved, whose first frame is device frame `frame`. `lost` is how many
    /// frames the device says it lost just before it ([`crate::IoTime::lost_frames`]).
    ///
    /// If frames are missing before the block, they become silence and a [`Gap`]. If the device's frame count went
    /// back, what overlaps is already laid down and is skipped. Never allocates.
    pub fn lay(&mut self, frame: u64, lost: u64, samples: &[f32]) {
        let frames = (samples.len() / self.channels) as u64;
        let expected = *self.first.get_or_insert(frame) + self.frames();
        let mut skip = 0;
        if frame > expected {
            let missing = frame - expected;
            self.gap_frames += missing;
            if self.gaps.len() < self.listed {
                self.gaps.push(Gap {
                    at: expected,
                    frames: missing,
                    device_lost: lost.min(missing),
                });
            } else {
                self.gaps_unlisted += 1;
            }
            self.keep(None, missing as usize);
        } else if frame < expected {
            self.went_back += 1;
            skip = (expected - frame).min(frames);
        }
        let n = (frames - skip) as usize;
        let from = skip as usize * self.channels;
        self.keep(Some(&samples[from..from + n * self.channels]), n);
        self.end = frame + frames;
    }

    /// Begin again with the same room, for the next recording: nothing is laid down, and every count is 0. Never
    /// allocates.
    pub fn clear(&mut self) {
        self.samples.clear();
        self.gaps.clear();
        self.first = None;
        self.end = 0;
        self.unkept = 0;
        self.gap_frames = 0;
        self.gaps_unlisted = 0;
        self.went_back = 0;
    }

    /// Lay down `n` frames: `samples`, or silence.
    fn keep(&mut self, samples: Option<&[f32]>, n: usize) {
        let room = (self.room - self.samples.len()) / self.channels;
        let kept = n.min(room);
        match samples {
            Some(s) => self.samples.extend_from_slice(&s[..kept * self.channels]),
            None => self
                .samples
                .resize(self.samples.len() + kept * self.channels, 0.0),
        }
        self.unkept += (n - kept) as u64;
    }

    /// How many channels a frame has.
    pub fn channels(&self) -> usize {
        self.channels
    }

    /// The device frame of the first frame laid down. `None` before the first block.
    pub fn first(&self) -> Option<u64> {
        self.first
    }

    /// The device frame after the last block that arrived. 0 before the first block.
    pub fn end(&self) -> u64 {
        self.end
    }

    /// Frames laid down so far, the silence of the gaps included, and also those that did not fit.
    pub fn frames(&self) -> u64 {
        (self.samples.len() / self.channels) as u64 + self.unkept
    }

    /// Everything that was kept, interleaved, from [`Laid::first`] on.
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Frames that did not fit in the room made at the start. They are counted in [`Laid::frames`] and not kept.
    pub fn unkept(&self) -> u64 {
        self.unkept
    }

    /// Every gap, as listed (see [`Laid::gaps_unlisted`]).
    pub fn gaps(&self) -> &[Gap] {
        &self.gaps
    }

    /// Frames missing from the input, in all its gaps.
    pub fn gap_frames(&self) -> u64 {
        self.gap_frames
    }

    /// Gaps counted in [`Laid::gap_frames`] but not listed, for lack of room in the list.
    pub fn gaps_unlisted(&self) -> u64 {
        self.gaps_unlisted
    }

    /// Times the input's device frame went back.
    pub fn went_back(&self) -> u64 {
        self.went_back
    }

    /// The listed gaps inside the device frames `begin..end`, each as (frames after `begin`, how many frames), cut
    /// to that range.
    pub fn gaps_in(&self, begin: u64, end: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.gaps
            .iter()
            .filter(move |g| g.at < end && g.at + g.frames > begin)
            .map(move |g| {
                let from = g.at.max(begin);
                (from - begin, (g.at + g.frames).min(end) - from)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FACTS: StreamFacts = StreamFacts {
        rate: 48_000,
        latency_frames: 0,
        capture_time: false,
    };

    /// Nanoseconds of a frame count at a rate, exactly where the numbers allow it.
    fn ns(frames: u64, rate: u64) -> u64 {
        frames * 1_000_000_000 / rate
    }

    /// Output calls of `block` frames up to `until`: each begins as its first frame is due, and `late` is added.
    fn out_calls(block: u32, until: u64, rate: u64, late: impl Fn(u64) -> u64) -> Vec<Call> {
        (0..until / u64::from(block))
            .map(|k| Call {
                frame: k * u64::from(block),
                frames: block,
                ns: ns(k * u64::from(block), rate) + late(k),
            })
            .collect()
    }

    /// Input calls of `block` frames: frame 0 is captured `began` nanoseconds in, and a call begins when its last
    /// frame is in.
    fn in_calls(
        block: u32,
        until: u64,
        rate: u64,
        began: u64,
        late: impl Fn(u64) -> u64,
    ) -> Vec<Call> {
        (0..until / u64::from(block))
            .map(|k| Call {
                frame: k * u64::from(block),
                frames: block,
                ns: began + ns((k + 1) * u64::from(block), rate) + late(k),
            })
            .collect()
    }

    #[test]
    fn the_earliest_call_is_the_line_and_the_rest_are_its_spread() {
        let (line, spread, n) = earliest([10.0, 12.0, 14.0].into_iter()).unwrap();
        assert_eq!((line, spread, n), (10.0, 2.0, 3));
        assert!(earliest(std::iter::empty()).is_none());
    }

    #[test]
    fn two_streams_that_began_together_line_up_frame_for_frame() {
        let outs = out_calls(256, 96_000, 48_000, |_| 0);
        let ins = in_calls(256, 96_000, 48_000, 0, |_| 0);
        let a = align(FACTS, FACTS, &outs, &ins, 48_000).unwrap();
        assert_eq!((a.output_frame, a.input_frame), (48_000, 48_000));
        assert_eq!((a.out_latency_frames, a.in_latency_frames), (0, 0));
        // 256 frames a call, and a second each way: frames 0 to 96,000 for the output, and for the input the calls
        // that began within a second of the moment.
        assert_eq!((a.out_calls, a.in_calls), (375, 374));
        // The times are whole nanoseconds, so a call can seem a part of one late.
        assert!(a.out_spread_frames.abs() < 1e-3 && a.in_spread_frames.abs() < 1e-3);
    }

    #[test]
    fn the_latencies_and_a_later_start_of_the_input_move_it() {
        let output = StreamFacts {
            latency_frames: 480 + 37,
            ..FACTS
        };
        let input = StreamFacts {
            latency_frames: 96,
            ..FACTS
        };
        // The input's frame 0 was captured a quarter of a second after the output's frame 0 began: 12,000 frames.
        let outs = out_calls(480, 144_000, 48_000, |_| 0);
        let ins = in_calls(128, 144_000, 48_000, 250_000_000, |_| 0);
        let a = align(output, input, &outs, &ins, 72_000).unwrap();
        // Heard 517 frames after its call began, and captured 96 frames before its call says.
        assert_eq!(a.input_frame, 72_000 + 517 + 96 - 12_000);
        assert_eq!((a.out_latency_frames, a.in_latency_frames), (517, 96));
    }

    #[test]
    fn calls_that_come_late_do_not_move_it_and_are_reported() {
        // Every third output call is 3 ms late, every fifth input call 5 ms.
        let outs = out_calls(
            256,
            96_000,
            48_000,
            |k| if k % 3 == 1 { 3_000_000 } else { 0 },
        );
        let ins = in_calls(256, 96_000, 48_000, 0, |k| {
            if k % 5 == 2 { 5_000_000 } else { 0 }
        });
        let a = align(FACTS, FACTS, &outs, &ins, 48_000).unwrap();
        assert_eq!(a.input_frame, 48_000);
        // A third of the calls by 144 frames, a fifth by 240.
        assert!(
            (a.out_spread_frames - 48.0).abs() < 0.5,
            "{}",
            a.out_spread_frames
        );
        assert!(
            (a.in_spread_frames - 48.0).abs() < 0.5,
            "{}",
            a.in_spread_frames
        );
    }

    #[test]
    fn only_the_calls_within_a_second_count() {
        let mut outs = out_calls(
            256,
            240_000,
            48_000,
            |k| if k < 400 { 0 } else { 2_000_000 },
        );
        let ins = in_calls(256, 240_000, 48_000, 0, |_| 0);
        // From the call at frame 102,400 on, every output call begins 2 ms later: the clock was set.
        let a = align(FACTS, FACTS, &outs, &ins, 192_000).unwrap();
        assert_eq!(a.input_frame, 192_000 + 96);
        // One early call near the frame would be the line.
        outs.push(Call {
            frame: 190_000,
            frames: 256,
            ns: ns(190_000, 48_000),
        });
        let a = align(FACTS, FACTS, &outs, &ins, 192_000).unwrap();
        assert_eq!(a.input_frame, 192_000);
    }

    #[test]
    fn a_capture_time_is_used_as_it_is() {
        let input = StreamFacts {
            latency_frames: 96,
            capture_time: true,
            ..FACTS
        };
        let outs = out_calls(256, 96_000, 48_000, |_| 0);
        // Each call's time is when its first frame was captured.
        let ins: Vec<Call> = (0..375)
            .map(|k| Call {
                frame: k * 256,
                frames: 256,
                ns: ns(k * 256, 48_000),
            })
            .collect();
        let a = align(FACTS, input, &outs, &ins, 48_000).unwrap();
        assert_eq!((a.input_frame, a.in_latency_frames), (48_000, 0));
    }

    #[test]
    fn two_rates() {
        let input = StreamFacts {
            rate: 44_100,
            ..FACTS
        };
        let outs = out_calls(256, 96_000, 48_000, |_| 0);
        let ins = in_calls(441, 88_200, 44_100, 0, |_| 0);
        let a = align(FACTS, input, &outs, &ins, 48_000).unwrap();
        assert_eq!(a.input_frame, 44_100);
    }

    #[test]
    fn what_cannot_be_lined_up_says_why() {
        let outs = out_calls(256, 96_000, 48_000, |_| 0);
        let ins = in_calls(256, 96_000, 48_000, 0, |_| 0);
        assert_eq!(
            align(FACTS, FACTS, &[], &ins, 48_000),
            Err(AlignError::NoOutputCall)
        );
        assert_eq!(
            align(FACTS, FACTS, &outs, &ins, 480_000),
            Err(AlignError::NoOutputCall)
        );
        assert_eq!(
            align(FACTS, FACTS, &outs, &[], 48_000),
            Err(AlignError::NoInputCall)
        );
        // The input began half a second after the frame was heard.
        let late = in_calls(256, 96_000, 48_000, 1_000_000_000, |_| 0);
        assert_eq!(
            align(FACTS, FACTS, &outs, &late, 24_000),
            Err(AlignError::BeforeTheInput)
        );
        assert_eq!(
            AlignError::BeforeTheInput.to_string(),
            "it was heard before the input's first frame"
        );
    }

    #[test]
    fn the_frame_heard_at_a_moment_by_hand() {
        // Calls of 480 frames every 10 ms from 0. The buffer and the device together: 517 frames.
        let output = StreamFacts {
            latency_frames: 517,
            ..FACTS
        };
        let outs = out_calls(480, 144_000, 48_000, |_| 0);
        // Frame 72,000 is rendered by the call at 1.5 s and heard 517 frames later.
        let moment = ns(72_000 + 517, 48_000);
        let h = heard_at(output, &outs, moment).unwrap();
        assert_eq!((h.ns, h.output_frame), (moment, 72_000));
        assert_eq!(h.out_latency_frames, 517);
        // The calls that began within a second of the moment: 100 a second each way, both ends counted, less the
        // one call that is 10.77 ms short of a second after.
        assert_eq!(h.out_calls, 200);
        assert!(h.out_spread_frames.abs() < 1e-3);
        // To the nearest frame: 10 microseconds are not half a frame at 48 kHz, 11 are.
        assert_eq!(
            heard_at(output, &outs, moment + 10_000)
                .unwrap()
                .output_frame,
            72_000
        );
        assert_eq!(
            heard_at(output, &outs, moment + 11_000)
                .unwrap()
                .output_frame,
            72_001
        );
        assert_eq!(
            heard_at(output, &outs, moment - 11_000)
                .unwrap()
                .output_frame,
            71_999
        );
        // A moment after the last call that was handed over: the line goes on.
        let late = heard_at(output, &outs, ns(144_000 + 517 + 4_800, 48_000)).unwrap();
        assert_eq!(late.output_frame, 144_000 + 4_800);
    }

    #[test]
    fn the_frame_heard_is_the_frame_that_align_takes_the_moment_of() {
        // `align` says which input frame was captured as an output frame was heard. With an input that began with
        // the output and has no latency, that input frame is the moment, in frames. Asked the other way, the moment
        // gives the output frame back.
        let output = StreamFacts {
            latency_frames: 256 + 91,
            ..FACTS
        };
        let outs = out_calls(
            256,
            240_000,
            48_000,
            |k| if k % 4 == 3 { 2_000_000 } else { 0 },
        );
        let ins = in_calls(256, 240_000, 48_000, 0, |_| 0);
        for frame in [48_000, 60_001, 99_999, 150_000] {
            let a = align(output, FACTS, &outs, &ins, frame).unwrap();
            assert_eq!(a.input_frame, frame + 256 + 91);
            let h = heard_at(output, &outs, ns(a.input_frame, 48_000)).unwrap();
            assert_eq!(h.output_frame, frame, "frame {frame}");
        }
    }

    #[test]
    fn late_calls_do_not_move_the_frame_heard_and_are_reported() {
        let even = out_calls(256, 96_000, 48_000, |_| 0);
        let uneven = out_calls(
            256,
            96_000,
            48_000,
            |k| if k % 3 == 1 { 3_000_000 } else { 0 },
        );
        let moment = ns(48_000, 48_000);
        let (a, b) = (
            heard_at(FACTS, &even, moment).unwrap(),
            heard_at(FACTS, &uneven, moment).unwrap(),
        );
        assert_eq!((a.output_frame, b.output_frame), (48_000, 48_000));
        // A third of the calls by 144 frames.
        assert!(
            (b.out_spread_frames - 48.0).abs() < 0.5,
            "{}",
            b.out_spread_frames
        );
        // If every call of that second is late, nothing here can know: an earlier frame is said, by that much.
        let all = out_calls(256, 96_000, 48_000, |_| 3_000_000);
        assert_eq!(
            heard_at(FACTS, &all, moment).unwrap().output_frame,
            48_000 - 144
        );
    }

    #[test]
    fn only_the_calls_within_a_second_of_the_moment_count_for_it() {
        // The device stood still for 100 ms after frame 96,000: from there on every frame is 100 ms later.
        let mut outs = out_calls(256, 240_000, 48_000, |_| 0);
        for call in outs.iter_mut().filter(|c| c.frame >= 96_000) {
            call.ns += 100_000_000;
        }
        // Well before it and well after it, each side has its own line.
        let before = heard_at(FACTS, &outs, ns(40_000, 48_000)).unwrap();
        let after = heard_at(FACTS, &outs, ns(200_000, 48_000) + 100_000_000).unwrap();
        assert_eq!((before.output_frame, after.output_frame), (40_000, 200_000));
        // One call an hour old, and seemingly early by a second, is not looked at.
        outs.push(Call {
            frame: 172_800_000,
            frames: 256,
            ns: 3_599_000_000_000,
        });
        assert_eq!(heard_at(FACTS, &outs, ns(40_000, 48_000)).unwrap(), before);
        // On its edge: a call that began exactly a second before the moment counts, one nanosecond more does not.
        let one = [Call {
            frame: 0,
            frames: 256,
            ns: 5_000_000_000,
        }];
        assert_eq!(
            heard_at(FACTS, &one, 6_000_000_000).unwrap().output_frame,
            48_000
        );
        assert_eq!(
            heard_at(FACTS, &one, 6_000_000_001),
            Err(AlignError::NoOutputCall)
        );
        assert_eq!(
            heard_at(FACTS, &one, 4_000_000_000 - 1),
            Err(AlignError::NoOutputCall)
        );
    }

    #[test]
    fn a_moment_that_cannot_be_found_says_why() {
        let output = StreamFacts {
            latency_frames: 480,
            ..FACTS
        };
        // The output's frame 0 was rendered at 2 s and heard 10 ms later.
        let outs: Vec<Call> = out_calls(480, 96_000, 48_000, |_| 2_000_000_000);
        assert_eq!(
            heard_at(output, &[], 2_500_000_000),
            Err(AlignError::NoOutputCall)
        );
        assert_eq!(
            heard_at(output, &outs, 500_000_000),
            Err(AlignError::NoOutputCall)
        );
        assert_eq!(
            heard_at(output, &outs, 2_010_000_000).unwrap().output_frame,
            0
        );
        // Half a frame before frame 0 is still frame 0; a whole frame before it is before the output.
        assert_eq!(
            heard_at(output, &outs, 2_010_000_000 - 10_000)
                .unwrap()
                .output_frame,
            0
        );
        assert_eq!(
            heard_at(output, &outs, 2_010_000_000 - 21_000),
            Err(AlignError::BeforeTheOutput)
        );
        assert_eq!(
            heard_at(output, &outs, 2_005_000_000),
            Err(AlignError::BeforeTheOutput)
        );
        assert_eq!(
            AlignError::BeforeTheOutput.to_string(),
            "it was before the output's first frame was heard"
        );
        assert_eq!(
            AlignError::NoOutputCall.to_string(),
            "no output call within a second of it"
        );
    }

    #[test]
    fn a_frame_and_its_time_at_the_device_are_the_line() {
        // What a browser says: frame 441,000 is at the device at 12.5 s. 20 ms later a key is pressed.
        let pair = [Call {
            frame: 441_000,
            frames: 0,
            ns: 12_500_000_000,
        }];
        let facts = StreamFacts::at_the_device(44_100);
        assert_eq!(
            (facts.rate, facts.latency_frames, facts.capture_time),
            (44_100, 0, false)
        );
        let h = heard_at(facts, &pair, 12_520_000_000).unwrap();
        assert_eq!(
            (h.output_frame, h.out_latency_frames, h.out_calls),
            (441_000 + 882, 0, 1)
        );
        // And a key pressed 20 ms before the pair was read.
        assert_eq!(
            heard_at(facts, &pair, 12_480_000_000).unwrap().output_frame,
            441_000 - 882
        );
    }

    #[test]
    fn a_call_handed_over_in_pieces_is_one_call() {
        let mut call = Call {
            frame: 1_000,
            frames: 128,
            ns: 77,
        };
        let rest = Call {
            frame: 1_128,
            frames: 64,
            ns: 77,
        };
        assert!(call.extend(&rest));
        assert_eq!((call.frame, call.frames, call.end()), (1_000, 192, 1_192));
        // Another time, or another place, is another call.
        assert!(!call.extend(&Call {
            ns: 78,
            frame: 1_192,
            frames: 64
        }));
        assert!(!call.extend(&Call {
            ns: 77,
            frame: 1_193,
            frames: 64
        }));
        assert_eq!(call.frames, 192);
    }

    #[test]
    fn the_facts_of_a_grant() {
        let mut g = Granted::new(
            crate::DeviceId("a".into()),
            crate::Direction::Output,
            48_000,
            256,
            2,
            crate::SampleFormat::F32,
        );
        // What is not reported counts as nothing, and the buffer is the period.
        assert_eq!(StreamFacts::output(&g).latency_frames, 256);
        assert_eq!(StreamFacts::input(&g, false).latency_frames, 0);
        g.latency.buffer_frames = Some(512);
        g.latency.output_device_frames = Some(100);
        g.latency.output_safety_frames = Some(20);
        g.latency.input_device_frames = Some(70);
        g.latency.input_safety_frames = Some(8);
        g.capture_time = true;
        assert_eq!(StreamFacts::output(&g).latency_frames, 632);
        // What was measured counts in place of the buffer and the safety offset, not on top of them.
        g.latency.output_queue_frames = Some(1_650);
        assert_eq!(StreamFacts::output(&g).latency_frames, 1_750);
        assert!(!StreamFacts::output(&g).capture_time);
        let input = StreamFacts::input(&g, false);
        assert_eq!((input.latency_frames, input.capture_time), (78, true));
        assert!(!StreamFacts::input(&g, true).capture_time);
    }

    /// `frames` frames of two channels: the left is the frame's number, the right its negative.
    fn block(from: u64, frames: u64) -> Vec<f32> {
        (from..from + frames)
            .flat_map(|f| [f as f32, -(f as f32)])
            .collect()
    }

    #[test]
    fn blocks_in_a_row_are_laid_down_as_they_are() {
        let mut laid = Laid::new(1_000, 2, 4);
        assert_eq!((laid.first(), laid.end(), laid.frames()), (None, 0, 0));
        laid.lay(500, 0, &block(500, 100));
        laid.lay(600, 0, &block(600, 28));
        assert_eq!(
            (laid.first(), laid.end(), laid.frames()),
            (Some(500), 628, 128)
        );
        assert_eq!(laid.samples(), &block(500, 128)[..]);
        assert_eq!(
            (laid.gap_frames(), laid.went_back(), laid.unkept()),
            (0, 0, 0)
        );
        assert!(laid.gaps().is_empty());
    }

    #[test]
    fn missing_frames_are_silence_of_the_same_length_and_listed_with_their_cause() {
        let mut laid = Laid::new(1_000, 2, 4);
        laid.lay(0, 0, &block(0, 100));
        // The device lost 40 frames and says so.
        laid.lay(140, 40, &block(140, 60));
        // The app had no room for 50, and the device lost 10 of the 60 that are missing.
        laid.lay(260, 10, &block(260, 40));
        let mut expected = block(0, 100);
        expected.extend([0.0; 80]);
        expected.extend(block(140, 60));
        expected.extend([0.0; 120]);
        expected.extend(block(260, 40));
        assert_eq!(laid.samples(), &expected[..]);
        assert_eq!(
            laid.gaps(),
            [
                Gap {
                    at: 100,
                    frames: 40,
                    device_lost: 40
                },
                Gap {
                    at: 200,
                    frames: 60,
                    device_lost: 10
                },
            ]
        );
        assert_eq!(
            (laid.gap_frames(), laid.frames(), laid.end()),
            (100, 300, 300)
        );
        // A take from frame 120 to 230 has the end of the first gap and the beginning of the second.
        let inside: Vec<(u64, u64)> = laid.gaps_in(120, 230).collect();
        assert_eq!(inside, [(0, 20), (80, 30)]);
        assert_eq!(laid.gaps_in(140, 200).count(), 0);
    }

    #[test]
    fn a_frame_count_that_goes_back_lays_nothing_twice() {
        let mut laid = Laid::new(1_000, 2, 4);
        laid.lay(0, 0, &block(0, 100));
        laid.lay(90, 0, &block(90, 30));
        assert_eq!(laid.samples(), &block(0, 120)[..]);
        // A block that is wholly behind adds nothing.
        laid.lay(10, 0, &block(10, 20));
        assert_eq!(laid.samples(), &block(0, 120)[..]);
        assert_eq!((laid.went_back(), laid.gap_frames()), (2, 0));
    }

    #[test]
    fn what_does_not_fit_is_counted_and_the_room_never_grows() {
        let mut laid = Laid::new(100, 2, 1);
        let room = (laid.samples.as_ptr(), laid.samples.capacity());
        let list = (laid.gaps.as_ptr(), laid.gaps.capacity());
        laid.lay(0, 0, &block(0, 60));
        laid.lay(70, 0, &block(70, 20));
        // Ten frames of this block fit, and none of the gap after it or of the last block.
        laid.lay(90, 0, &block(90, 30));
        laid.lay(150, 0, &block(150, 10));
        assert_eq!((laid.samples.as_ptr(), laid.samples.capacity()), room);
        assert_eq!((laid.gaps.as_ptr(), laid.gaps.capacity()), list);
        assert_eq!(laid.samples().len(), 200);
        assert_eq!((laid.unkept(), laid.frames(), laid.end()), (60, 160, 160));
        // The second gap is counted and not listed.
        assert_eq!(
            laid.gaps(),
            [Gap {
                at: 60,
                frames: 10,
                device_lost: 0
            }]
        );
        assert_eq!((laid.gap_frames(), laid.gaps_unlisted()), (40, 1));
    }

    #[test]
    fn cleared_it_is_as_new_in_the_same_room() {
        let mut laid = Laid::new(100, 2, 1);
        let room = (laid.samples.as_ptr(), laid.samples.capacity());
        let list = (laid.gaps.as_ptr(), laid.gaps.capacity());
        // Everything that is counted: a gap listed, one unlisted, frames that came again, and more than fits.
        laid.lay(0, 0, &block(0, 60));
        laid.lay(70, 0, &block(70, 20));
        laid.lay(80, 0, &block(80, 10));
        laid.lay(150, 0, &block(150, 10));
        assert!(laid.unkept() > 0 && laid.went_back() > 0 && laid.gaps_unlisted() > 0);
        laid.clear();
        assert_eq!((laid.first(), laid.end(), laid.frames()), (None, 0, 0));
        assert_eq!(
            (laid.unkept(), laid.went_back(), laid.gaps_unlisted()),
            (0, 0, 0)
        );
        assert_eq!(
            (laid.gap_frames(), laid.gaps().len(), laid.samples().len()),
            (0, 0, 0)
        );
        // The next recording begins at a frame of its own, in the room of the first.
        laid.lay(5_000, 0, &block(5_000, 100));
        assert_eq!(
            (laid.first(), laid.end(), laid.unkept()),
            (Some(5_000), 5_100, 0)
        );
        assert_eq!(laid.samples(), block(5_000, 100));
        assert_eq!((laid.samples.as_ptr(), laid.samples.capacity()), room);
        assert_eq!((laid.gaps.as_ptr(), laid.gaps.capacity()), list);
    }

    #[test]
    fn one_channel_and_never_none() {
        let mut laid = Laid::new(8, 0, 0);
        assert_eq!(laid.channels(), 1);
        laid.lay(3, 0, &[0.5, 0.25]);
        assert_eq!((laid.samples(), laid.frames()), (&[0.5, 0.25][..], 2));
    }
}
