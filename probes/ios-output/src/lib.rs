//! Plays generated markers through the real RemoteIO host on the simulator, and writes what the device was given.
//! The tap silences every buffer after it is captured.
#[path = "adapter.rs"]
mod adapter;

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use adapter::Adapter;
use aethergate::contract::{self, Expect};
use aethergate::{
    Configure, DeviceChoice, Direction, Granted, Host, Io, OpenRequest, Process, Want,
};
use aethergate_ios::{IosAudioConfig, IosHost, Tap, TapCall, diagnostics};

unsafe extern "C" {
    fn hooks_install();
    fn hooks_enter();
    fn hooks_exit();
    fn hooks_allocs() -> u64;
    fn hooks_locks() -> u64;
    fn hooks_units() -> i32;
    fn pthread_mutex_lock(m: *mut u8) -> i32;
    fn pthread_mutex_unlock(m: *mut u8) -> i32;
}

const LIMIT: u64 = 65_536;

/// The checker's marker: epoch and position, exact in f32, at most 1/8.
fn marker(epoch: u64, position: u64) -> [f32; 2] {
    let base = (epoch - 1) * LIMIT;
    let scale = (1u64 << 25) as f32;
    [
        (base + position + 1) as f32 / scale,
        -((base + LIMIT - position) as f32 / scale),
    ]
}

struct Markers {
    epoch: u64,
    total: u64,
    adapter: Option<Adapter<Box<[f32]>>>,
    /// Breaks the rules on purpose, to show that the counters see it.
    misbehave: Option<Box<[u64; 16]>>,
}

impl Process for Markers {
    fn prepare(&mut self, g: &Granted) {
        let scratch = vec![0.0; 1024].into_boxed_slice();
        self.adapter = Adapter::open(g.rate, g.channels, g.max_frames_per_call, scratch).ok();
    }
    fn process(&mut self, io: &mut Io<'_>) {
        if let Some(mutex) = &mut self.misbehave {
            std::hint::black_box(Box::new(1u64));
            let m = mutex.as_mut_ptr().cast();
            // SAFETY: an initialised mutex (PTHREAD_MUTEX_INITIALIZER) of this process alone.
            unsafe { (pthread_mutex_lock(m), pthread_mutex_unlock(m)) };
        }
        let Some(adapter) = &mut self.adapter else {
            return;
        };
        let (epoch, total) = (self.epoch, self.total);
        let _ = adapter.render(io.frames, io.output, |_, position, block| {
            for (i, pair) in block.chunks_exact_mut(2).enumerate() {
                let p = position + i as u64;
                if p < total {
                    pair.copy_from_slice(&marker(epoch, p));
                }
            }
        });
    }
}

const CALLS: usize = 4096;
const SAMPLES: usize = 2 * 4 * LIMIT as usize;

/// One stream's captured buffers. Written by the audio thread, read after the close has waited for it.
struct Capture {
    samples: UnsafeCell<Box<[f32]>>,
    used: AtomicUsize,
    calls: Box<[AtomicUsize]>,
    n: AtomicUsize,
    overflow: AtomicUsize,
    /// Allocations and locks inside the first callback, and in all the others.
    first: [AtomicU64; 2],
    later: [AtomicU64; 2],
    before: [AtomicU64; 2],
}
// SAFETY: one writer, the audio thread; the reader comes after the drain.
unsafe impl Sync for Capture {}

impl Capture {
    fn new() -> Arc<Capture> {
        Arc::new(Capture {
            samples: UnsafeCell::new(vec![0.0; SAMPLES].into()),
            used: AtomicUsize::new(0),
            calls: (0..CALLS).map(|_| AtomicUsize::new(0)).collect(),
            n: AtomicUsize::new(0),
            overflow: AtomicUsize::new(0),
            first: Default::default(),
            later: Default::default(),
            before: Default::default(),
        })
    }
}

fn hooks() -> [u64; 2] {
    // SAFETY: plain reads.
    unsafe { [hooks_allocs(), hooks_locks()] }
}

impl Tap for Capture {
    fn enter(&self) {
        for (b, n) in self.before.iter().zip(hooks()) {
            b.store(n, Relaxed);
        }
        // SAFETY: stores this thread.
        unsafe { hooks_enter() };
    }
    fn block(&self, call: TapCall, samples: &[f32]) {
        let (at, n) = (self.used.load(Relaxed), self.n.load(Relaxed));
        if n >= CALLS || at + samples.len() > SAMPLES || call.bytes < samples.len() * 4 {
            self.overflow.fetch_add(1, Relaxed);
            return;
        }
        // SAFETY: the only writer.
        unsafe { (&mut *self.samples.get())[at..at + samples.len()].copy_from_slice(samples) };
        self.calls[n].store(call.frames, Relaxed);
        self.used.store(at + samples.len(), Relaxed);
        self.n.store(n + 1, Release);
    }
    fn exit(&self) {
        // SAFETY: clears the thread.
        unsafe { hooks_exit() };
        let now = hooks();
        let first = self.n.load(Relaxed) <= 1;
        let to = if first { &self.first } else { &self.later };
        for i in 0..2 {
            to[i].fetch_add(now[i] - self.before[i].load(Relaxed), Relaxed);
        }
    }
}

struct Lab<'a> {
    host: IosHost,
    dir: &'a Path,
    report: Mutex<String>,
}

type Outcome = Result<(), String>;

impl Lab<'_> {
    fn say(&self, line: String) {
        eprintln!("probe {line}");
        let _ = writeln!(self.report.lock().unwrap(), "{line}");
    }

    /// Opens, plays `total` marker frames to the end, closes, and writes the capture.
    fn run(&self, name: &str, epoch: u64, total: u64, rate: Option<u32>, bad: bool) -> Outcome {
        let capture = Capture::new();
        self.host.set_tap(Some(capture.clone()));
        let mut req = OpenRequest::new(Direction::Output);
        if let Some(r) = rate {
            req.rate = Want::Require(r);
            req.configure = Configure::MayConfigure;
        }
        let misbehave = bad.then(|| {
            let mut m = Box::new([0u64; 16]);
            m[0] = 0x32AA_ABA7; // PTHREAD_MUTEX_INITIALIZER
            m
        });
        let markers = Markers {
            epoch,
            total,
            adapter: None,
            misbehave,
        };
        let began = Instant::now();
        let s = self
            .host
            .open(&req, Box::new(markers))
            .map_err(|e| format!("{name}: open: {e}"))?;
        let g = s.granted().clone();
        while s.counters().read().frames < total + 1 {
            if began.elapsed() > Duration::from_secs(8) {
                return Err(format!("{name}: stalled at {:?}", s.counters().read()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let c = s.counters().read();
        s.close();
        let counts = self
            .host
            .last_counts()
            .ok_or(format!("{name}: quarantined"))?;
        let n = capture.n.load(Acquire);
        // SAFETY: the close has waited for the audio thread.
        let samples = unsafe { &(&*capture.samples.get())[..capture.used.load(Acquire)] };
        let raw: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        std::fs::write(self.dir.join(format!("{epoch}.raw")), raw).map_err(|e| e.to_string())?;
        let sizes: Vec<usize> = capture.calls[..n].iter().map(|c| c.load(Relaxed)).collect();
        let [fa, fl] = [0, 1].map(|i| capture.first[i].load(Relaxed));
        let [la, ll] = [0, 1].map(|i| capture.later[i].load(Relaxed));
        // SAFETY: a plain read.
        let units = unsafe { hooks_units() };
        let d = diagnostics();
        self.say(format!(
            "{{\"run\":\"{name}\",\"epoch\":{epoch},\"total\":{total},\"rate\":{},\"period\":{},\"maximum\":{},\
             \"calls\":{},\"refused\":{},\"frames\":{},\"sizes\":{sizes:?},\"overflow\":{},\"panics\":{},\"late\":{},\
             \"first_allocs\":{fa},\"first_locks\":{fl},\"later_allocs\":{la},\"later_locks\":{ll},\"units\":{units},\
             \"slots\":{},\"stale\":{},\"quarantined\":{},\"latency\":{},\"ms\":{}}}",
            g.rate,
            g.period_frames,
            g.max_frames_per_call,
            counts.calls,
            counts.refused,
            counts.frames,
            capture.overflow.load(Relaxed),
            c.panics,
            c.late,
            d.slots_in_use,
            d.stale_callbacks,
            d.quarantined,
            g.latency.output_device_frames.unwrap_or(0),
            began.elapsed().as_millis()
        ));
        Ok(())
    }

    fn all(&self) -> Outcome {
        self.run("control", 64, 4096, None, true)?;
        for epoch in 1..=3 {
            self.run("markers", epoch, 48_000, None, false)?;
        }
        for epoch in 4..54 {
            self.run("cycle", epoch, 2048, None, false)?;
        }
        for (epoch, rate) in [(54, 44_100), (55, 48_000)] {
            if let Err(e) = self.run("reopen", epoch, 20_000, Some(rate), false) {
                self.say(format!("{{\"not_granted\":{rate},\"why\":{e:?}}}"));
            }
        }
        self.run("after", 56, 4096, None, false)?;
        let device = DeviceChoice::Default;
        let now = self.host.current(&device, Direction::Output);
        let now = now.map_err(|e| e.to_string())?;
        self.host.set_tap(Some(Capture::new()));
        let expect = Expect::new(device, Direction::Output, 12_345, 3, now.period_frames);
        let kept = catch_unwind(AssertUnwindSafe(|| contract::all(&self.host, &expect)));
        self.say(format!("{{\"contract\":{}}}", kept.is_ok()));
        self.host.set_tap(None);
        Ok(())
    }
}

/// Runs everything and writes `report.jsonl` and one `<epoch>.raw` for each run. 0: it finished.
///
/// # Safety
/// `directory` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn output_probe_run(directory: *const c_char) -> i32 {
    // SAFETY: the caller's promise.
    let dir = unsafe { CStr::from_ptr(directory) }.to_string_lossy();
    // SAFETY: before any stream opens.
    unsafe { hooks_install() };
    let lab = Lab {
        host: IosHost::new(IosAudioConfig::default()),
        dir: Path::new(dir.as_ref()),
        report: Mutex::default(),
    };
    let path = lab.dir.join("report.jsonl");
    // An earlier run's: without a new one the check fails.
    let _ = std::fs::remove_file(&path);
    let done = lab.all();
    if let Err(e) = &done {
        lab.say(format!("{{\"error\":{e:?}}}"));
    }
    let written = std::fs::write(path, lab.report.lock().unwrap().as_bytes());
    i32::from(done.is_err() || written.is_err())
}
