//! Finds out how many frames a device takes at a time, from when a browser calls.

/// Groups are counted by how many of these they hold.
const QUANTUM: u32 = 128;
/// The largest group that is told apart: 8,192 frames.
const MOST: usize = 64;
/// Groups before the first answer, and groups after which the old ones count half.
const FIRST: u32 = 16;
const KEEP: u32 = 256;

/// A browser asks for 128 frames a call, and most devices take more at once. So the calls come in groups: a few in a row,
/// then a rest. With a period of one call every rest would count as late.
#[derive(Debug)]
pub(crate) struct PeriodFinder {
    /// How often a group had so many quanta.
    groups: [u32; MOST],
    /// Frames in the group that is going on.
    frames: u32,
    last_ns: Option<u64>,
    /// A longer time between two calls ends a group.
    rest_ns: u64,
}

impl PeriodFinder {
    /// The period to go by until the first answer: only a long silence is late.
    pub(crate) const UNKNOWN: u32 = QUANTUM * MOST as u32;

    pub(crate) fn new(sample_rate: u32) -> Self {
        Self {
            groups: [0; MOST],
            frames: 0,
            last_ns: None,
            rest_ns: u64::from(QUANTUM / 2) * 1_000_000_000 / u64::from(sample_rate.max(1)),
        }
    }

    /// A call for `frames` frames began at `now_ns`. Answers with the period when a group has ended: the frames that nine
    /// of ten groups do not exceed. A larger group follows each late call, and must not raise it.
    pub(crate) fn call(&mut self, frames: u32, now_ns: u64) -> Option<u32> {
        let ended = self
            .last_ns
            .is_some_and(|last| now_ns.saturating_sub(last) > self.rest_ns);
        self.last_ns = Some(now_ns);
        if !ended {
            self.frames = self.frames.saturating_add(frames);
            return None;
        }
        let quanta = self.frames.div_ceil(QUANTUM) as usize;
        self.groups[quanta.clamp(1, MOST) - 1] += 1;
        self.frames = frames;
        let mut all: u32 = self.groups.iter().sum();
        if all >= KEEP {
            // The device can change while the page plays.
            self.groups.iter_mut().for_each(|count| *count /= 2);
            all = self.groups.iter().sum();
        }
        if all < FIRST {
            return None;
        }
        let mut left = (all * 9).div_ceil(10);
        for (quanta, count) in (1..).zip(self.groups) {
            if count >= left {
                return Some(quanta * QUANTUM);
            }
            left -= count;
        }
        None
    }
}
