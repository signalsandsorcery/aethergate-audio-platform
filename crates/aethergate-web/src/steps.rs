//! Which step begins on which frame, told a little ahead of the audio.

/// Frames looked at in one go. Every step must be at least this long.
const STRIDE: u64 = 128;

/// Finds the steps that are about to begin, so that a page can show each one when it is heard.
///
/// A step is whatever the page follows: a beat, a note, a place in a song. The page is told early because its thread can
/// be busy just when the step sounds. `js/engine-worklet.js` calls an engine's `next_step`, `step` and `step_frame`, which
/// are [`StepAnnouncer::next`], [`StepAnnouncer::step`] and [`StepAnnouncer::frame`].
///
/// ```
/// use aethergate_web::StepAnnouncer;
///
/// let step_at = |frame: u64| (frame / 1_000) as i32;
/// let mut steps = StepAnnouncer::default();
/// let mut seen = Vec::new();
/// while steps.next(2_500, step_at) {
///     seen.push((steps.step(), steps.frame()));
/// }
/// assert_eq!(seen, [(0, 0), (1, 1_000), (2, 2_000)]);
/// ```
///
/// Allocates nothing and takes no lock.
#[derive(Clone, Copy, Debug)]
pub struct StepAnnouncer {
    step: i32,
    frame: u64,
    announced: u64,
}

impl Default for StepAnnouncer {
    fn default() -> Self {
        Self {
            step: Self::NONE,
            frame: 0,
            announced: 0,
        }
    }
}

impl StepAnnouncer {
    /// The step while nothing plays.
    pub const NONE: i32 = -1;

    /// The step announced last, or [`StepAnnouncer::NONE`].
    pub fn step(&self) -> i32 {
        self.step
    }

    /// The frame that step begins on. After [`StepAnnouncer::take_back`], the frame from which steps are announced again.
    pub fn frame(&self) -> u64 {
        self.frame
    }

    /// Goes to the next step that begins before frame `until`. True if there is one: call it until it says false.
    ///
    /// `step_at` says which step sounds on a frame, or [`StepAnnouncer::NONE`]. A step lasts 128 frames or more; a shorter
    /// one can be missed.
    pub fn next(&mut self, until: u64, step_at: impl Fn(u64) -> i32) -> bool {
        while self.announced < until {
            // No step is shorter than this, so there is at most one change in it.
            let end = until.min(self.announced + STRIDE);
            let step = step_at(end - 1);
            if step == self.step {
                self.announced = end;
                continue;
            }
            // Find its frame by halving.
            let (mut low, mut high) = (self.announced, end - 1);
            while low < high {
                let middle = low + (high - low) / 2;
                if step_at(middle) == step {
                    high = middle;
                } else {
                    low = middle + 1;
                }
            }
            (self.step, self.frame, self.announced) = (step, low, low + 1);
            return true;
        }
        false
    }

    /// A change is about to be made that is heard from frame `from` on, so steps announced from there may be wrong.
    /// They are announced again.
    ///
    /// Call it before the change, while `step_at` still answers for the frames before it.
    pub fn take_back(&mut self, from: u64, step_at: impl Fn(u64) -> i32) {
        let from = from.min(self.announced);
        self.step = from.checked_sub(1).map_or(Self::NONE, step_at);
        (self.frame, self.announced) = (from, from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(steps: &mut StepAnnouncer, until: u64, step_at: impl Fn(u64) -> i32) -> Vec<(i32, u64)> {
        let mut seen = Vec::new();
        while steps.next(until, &step_at) {
            seen.push((steps.step(), steps.frame()));
        }
        seen
    }

    #[test]
    fn every_step_is_announced_once_on_its_frame_however_far_ahead_one_asks() {
        let step_at = |frame: u64| match frame.checked_sub(100) {
            Some(since) => (since / 777) as i32,
            None => StepAnnouncer::NONE,
        };
        let expected: Vec<_> = (0..10).map(|n| (n, 100 + 777 * n as u64)).collect();
        let until = 100 + 777 * 10;
        assert_eq!(all(&mut StepAnnouncer::default(), until, step_at), expected);
        let mut steps = StepAnnouncer::default();
        let bit_by_bit: Vec<_> = (1..=until)
            .flat_map(|until| all(&mut steps, until, step_at))
            .collect();
        assert_eq!(bit_by_bit, expected);
    }

    #[test]
    fn a_change_takes_back_only_what_comes_after_it() {
        let slow = |frame: u64| (frame / 1_000) as i32;
        let mut steps = StepAnnouncer::default();
        assert_eq!(all(&mut steps, 2_500, slow).last(), Some(&(2, 2_000)));
        steps.take_back(1_500, slow);
        assert_eq!((steps.step(), steps.frame()), (1, 1_500));
        // From frame 1500 on, twice as fast.
        let fast = |frame: u64| match frame.checked_sub(1_500) {
            Some(since) => 1 + (since / 500) as i32,
            None => slow(frame),
        };
        assert_eq!(all(&mut steps, 2_600, fast), [(2, 2_000), (3, 2_500)]);
    }
}
