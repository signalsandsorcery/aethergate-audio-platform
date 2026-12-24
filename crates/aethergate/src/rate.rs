//! How fast a stream's device really runs, and how far two devices drift apart, from the times their calls carry.

use crate::{CLOCK_RESET, IoTime, LOST_ESTIMATED};

/// Measures a device's rate against the host's clock: the straight line through its calls'
/// ([`IoTime::device_ns`], [`IoTime::device_frame`]) points. Fixed size and allocation-free, so it can be fed inside
/// `process`; it needs [`crate::Granted::device_time`].
#[derive(Clone, Copy, Debug, Default)]
pub struct RateMeter {
    /// The first point, so the sums below stay small.
    first: Option<(u64, u64)>,
    n: f64,
    mean_s: f64,
    mean_f: f64,
    ss: f64,
    sf: f64,
    ff: f64,
}

/// A rate, with its standard error: about two thirds of measurements this good are within `error_hz` of the truth.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct MeasuredRate {
    /// Frames a second.
    pub hz: f64,
    /// The standard error, in frames a second.
    pub error_hz: f64,
}

impl RateMeter {
    /// Add one call. A call without a device time, or whose position is an estimate, is skipped; one after the device's
    /// clock restarted begins the measurement again.
    pub fn add(&mut self, time: &IoTime) {
        if time.flags & CLOCK_RESET != 0 {
            *self = RateMeter::default();
        }
        let Some(ns) = time.device_ns else { return };
        if time.flags & LOST_ESTIMATED != 0 {
            return;
        }
        let (ns0, frame0) = *self.first.get_or_insert((ns, time.device_frame));
        let s = (ns as f64 - ns0 as f64) / 1e9;
        let f = time.device_frame as f64 - frame0 as f64;
        self.n += 1.0;
        let (ds, df) = (s - self.mean_s, f - self.mean_f);
        self.mean_s += ds / self.n;
        self.mean_f += df / self.n;
        self.ss += ds * (s - self.mean_s);
        self.sf += ds * (f - self.mean_f);
        self.ff += df * (f - self.mean_f);
    }

    /// The rate so far, or `None` before the third call.
    pub fn rate(&self) -> Option<MeasuredRate> {
        if self.n < 3.0 || self.ss <= 0.0 {
            return None;
        }
        let hz = self.sf / self.ss;
        let left = (self.ff - hz * self.sf).max(0.0);
        Some(MeasuredRate {
            hz,
            error_hz: (left / (self.n - 2.0) / self.ss).sqrt(),
        })
    }
}

/// How much faster `a` runs than it should beside `b`, in parts per million, with its standard error: 50 ppm is 15 ms in
/// five minutes. The nominal rates are the two grants' ([`crate::Granted::rate`]), so streams at different rates can be
/// compared.
pub fn drift_ppm(a: (MeasuredRate, u32), b: (MeasuredRate, u32)) -> (f64, f64) {
    let part = |(m, nominal): (MeasuredRate, u32)| {
        let nominal = f64::from(nominal.max(1));
        (m.hz / nominal, m.error_hz / nominal)
    };
    let ((ra, ea), (rb, eb)) = (part(a), part(b));
    ((ra / rb - 1.0) * 1e6, ea.hypot(eb) * 1e6)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `calls` calls of 480 frames from a device running at `hz`, first heard at `start_ns`, each time off by up to
    /// `jitter_ns` either way (a fixed sequence).
    fn metered(hz: f64, start_ns: u64, calls: u64, jitter_ns: u64) -> RateMeter {
        let mut m = RateMeter::default();
        let mut x = 1u64;
        for n in 0..calls {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let frame = 1_000_000 + n * 480;
            let at = start_ns + ((n * 480) as f64 / hz * 1e9) as u64;
            let off = if jitter_ns == 0 {
                0
            } else {
                (x >> 33) % (2 * jitter_ns)
            };
            m.add(&IoTime::new(frame, 0, 0).at_device(Some(at + off)));
        }
        m
    }

    #[test]
    fn a_known_drift_is_measured_within_its_error() {
        // A minute of calls: a 48 kHz device 50 ppm fast beside a 44.1 kHz one 30 ppm slow, with half a millisecond
        // of jitter on each.
        let a = metered(48_000.0 * (1.0 + 50e-6), 1_000_000, 6_000, 500_000);
        let b = metered(44_100.0 * (1.0 - 30e-6), 7_000_000_000, 5_512, 500_000);
        let (ppm, error) = drift_ppm((a.rate().unwrap(), 48_000), (b.rate().unwrap(), 44_100));
        assert!((ppm - 80.0).abs() < 4.0 * error, "{ppm} +- {error}");
        assert!(error < 1.0, "{error}");
        // Two devices on one clock do not drift.
        let (ppm, error) = drift_ppm((a.rate().unwrap(), 48_000), (a.rate().unwrap(), 48_000));
        assert!(ppm.abs() < error, "{ppm} +- {error}");
    }

    #[test]
    fn an_exact_clock_measures_exactly_and_too_few_calls_measure_nothing() {
        let m = metered(48_000.0, 0, 100, 0).rate().unwrap();
        assert!(
            (m.hz - 48_000.0).abs() < 0.001 && m.error_hz < 0.001,
            "{m:?}"
        );
        assert_eq!(metered(48_000.0, 0, 2, 0).rate(), None);
        assert_eq!(RateMeter::default().rate(), None);
    }

    #[test]
    fn a_clock_reset_starts_again_and_an_unplaced_call_is_skipped() {
        let mut m = metered(96_000.0, 0, 100, 0);
        // The device restarts at frame 0, at half the rate.
        for n in 0..100u64 {
            let flags = if n == 0 { CLOCK_RESET } else { 0 };
            m.add(&IoTime::new(n * 480, 0, flags).at_device(Some(5_000_000_000 + n * 10_000_000)));
            m.add(&IoTime::new(77, 0, 0));
            m.add(&IoTime::new(77, 0, LOST_ESTIMATED).at_device(Some(1)));
        }
        assert!((m.rate().unwrap().hz - 48_000.0).abs() < 0.001, "{m:?}");
    }
}
