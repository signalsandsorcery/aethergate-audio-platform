//! Checks the real default output of this Mac without making a sound: every process here writes only zeros.
//!
//! It runs the portable contract suite on the device, then a two-second stream, a pause, and twenty opens and
//! closes, and prints what it measured as one JSON line each. Exit code 0: every check held.

#[cfg(target_os = "macos")]
mod check {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
    use std::time::{Duration, Instant};

    use aethergate::contract::{self, Expect};
    use aethergate::{DeviceChoice, Direction, Granted, Host, Io, OpenRequest, Process};

    #[derive(Default)]
    struct Seen {
        frames: AtomicU64,
        calls: AtomicU64,
        largest: AtomicU64,
        smallest: AtomicU64,
        /// Every flag a call carried.
        flags: AtomicU32,
        /// The longest time between two calls' starts, in nanoseconds.
        longest_gap_ns: AtomicU64,
        last_ns: AtomicU64,
        prepares: AtomicU32,
    }

    struct Silent(Arc<Seen>);

    impl Process for Silent {
        fn prepare(&mut self, _: &Granted) {
            self.0.prepares.fetch_add(1, Relaxed);
            self.0.smallest.store(u64::MAX, Relaxed);
        }
        fn process(&mut self, io: &mut Io<'_>) {
            io.output.fill(0.0);
            let s = &self.0;
            let n = io.frames as u64;
            s.largest.fetch_max(n, Relaxed);
            s.smallest.fetch_min(n, Relaxed);
            s.flags.fetch_or(io.time.flags, Relaxed);
            let last = s.last_ns.swap(io.time.host_ns, Relaxed);
            if last != 0 && io.time.host_ns > last {
                s.longest_gap_ns.fetch_max(io.time.host_ns - last, Relaxed);
            }
            s.calls.fetch_add(1, Relaxed);
            s.frames.fetch_add(n, Relaxed);
        }
    }

    fn wait(what: impl Fn() -> bool, limit: Duration) -> bool {
        let began = Instant::now();
        while !what() {
            if began.elapsed() > limit {
                return false;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        true
    }

    pub fn run() -> Result<bool, String> {
        let host = aethergate_coreaudio::CoreAudioHost::new();
        let device = DeviceChoice::Default;
        let now = host
            .current(&device, Direction::Output)
            .map_err(|e| format!("current: {e}"))?;
        let outputs = host.devices().map_err(|e| e.to_string())?.len();
        println!(
            "{{\"device\":\"default output\",\"devices\":{outputs},\"rate\":{},\"period\":{},\"channels\":{},\
             \"latency_device_frames\":{:?},\"latency_buffer_frames\":{:?}}}",
            now.rate,
            now.period_frames,
            now.channels,
            now.latency.output_device_frames,
            now.latency.buffer_frames
        );
        let mut ok = true;

        // 1. The portable contract, on the real device. Its processes write zeros.
        let expect = Expect::new(
            device.clone(),
            Direction::Output,
            12_345,
            64,
            now.period_frames,
        );
        let kept = catch_unwind(AssertUnwindSafe(|| contract::all(&host, &expect))).is_ok();
        println!("{{\"contract\":{kept}}}");
        ok &= kept;

        // 2. Two seconds of a silent stream.
        let seen = Arc::new(Seen::default());
        let req = OpenRequest::new(Direction::Output);
        let began = Instant::now();
        let s = host
            .open(&req, Box::new(Silent(seen.clone())))
            .map_err(|e| format!("open: {e}"))?;
        let g = s.granted().clone();
        wait(|| seen.frames.load(Relaxed) > 0, Duration::from_secs(2));
        let first_ms = began.elapsed().as_secs_f64() * 1000.0;
        let (f0, t0) = (seen.frames.load(Relaxed), Instant::now());
        std::thread::sleep(Duration::from_secs(2));
        let played = seen.frames.load(Relaxed) - f0;
        let wanted = t0.elapsed().as_secs_f64() * f64::from(g.rate);
        let cadence =
            (played as f64 - wanted).abs() < 0.02 * wanted + 2.0 * f64::from(g.period_frames);
        let c = s.counters().read();
        let flags_playing = seen.flags.load(Relaxed);
        let gap_ms = seen.longest_gap_ns.load(Relaxed) as f64 / 1e6;
        println!(
            "{{\"stream\":true,\"rate\":{},\"period\":{},\"max_call\":{},\"channels\":{},\"open_to_first_call_ms\":{first_ms:.1},\
             \"frames_in_2s\":{played},\"cadence\":{cadence},\"largest_call\":{},\"smallest_call\":{},\"longest_gap_ms\":{gap_ms:.2},\
             \"late\":{},\"starved\":{},\"primes\":{},\"splits\":{},\"role_lost\":{},\"flags\":{flags_playing}}}",
            g.rate,
            g.period_frames,
            g.max_frames_per_call,
            g.channels,
            seen.largest.load(Relaxed),
            seen.smallest.load(Relaxed),
            c.late,
            c.starved,
            c.primes,
            c.splits,
            c.role_lost
        );
        ok &= cadence
            && flags_playing == 0
            && seen.largest.load(Relaxed) <= u64::from(g.max_frames_per_call);

        // 3. A pause rests the device; the resume goes on and is no skip of the clock.
        let paused = s.pause();
        std::thread::sleep(Duration::from_millis(50));
        let at = seen.frames.load(Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        let rested = seen.frames.load(Relaxed) == at;
        let resumed = s.resume();
        let t = Instant::now();
        let on = wait(|| seen.frames.load(Relaxed) > at, Duration::from_secs(2));
        let resume_ms = t.elapsed().as_secs_f64() * 1000.0;
        std::thread::sleep(Duration::from_millis(200));
        let flags_after = seen.flags.load(Relaxed);
        let late_after = s.counters().read().late;
        println!(
            "{{\"pause\":{},\"no_call_while_paused\":{rested},\"resume\":{},\"plays_on\":{on},\"resume_to_call_ms\":{resume_ms:.1},\
             \"flags_after_resume\":{flags_after},\"late_after_resume\":{late_after}}}",
            paused.is_ok(),
            resumed.is_ok()
        );
        ok &= paused.is_ok() && rested && resumed.is_ok() && on && flags_after == 0;

        // 4. Close: no call after it returns.
        s.close();
        let at = seen.calls.load(Relaxed);
        std::thread::sleep(Duration::from_millis(150));
        let quiet = seen.calls.load(Relaxed) == at;
        println!("{{\"closed\":true,\"no_call_after_close\":{quiet}}}");
        ok &= quiet;

        // 5. Twenty opens and closes.
        let mut first = Vec::new();
        for _ in 0..20 {
            let seen = Arc::new(Seen::default());
            let began = Instant::now();
            let s = host
                .open(&req, Box::new(Silent(seen.clone())))
                .map_err(|e| format!("reopen: {e}"))?;
            ok &= wait(|| seen.frames.load(Relaxed) > 0, Duration::from_secs(2));
            first.push(began.elapsed().as_secs_f64() * 1000.0);
            ok &= s.granted().rate == g.rate && s.granted().period_frames == g.period_frames;
            s.close();
        }
        first.sort_by(f64::total_cmp);
        println!(
            "{{\"cycles\":20,\"open_to_first_call_ms\":[{:.1},{:.1},{:.1}]}}",
            first[0], first[10], first[19]
        );
        Ok(ok)
    }
}

#[cfg(target_os = "macos")]
fn main() {
    match check::run() {
        Ok(true) => println!("PASS"),
        Ok(false) => {
            println!("FAIL");
            std::process::exit(1);
        }
        Err(e) => {
            println!("FAIL {e}");
            std::process::exit(2);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {
    println!("This example needs macOS.");
}
