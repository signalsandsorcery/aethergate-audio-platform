//! The whole backend on a simulated cpal device, so it runs on any machine: the contract every backend keeps, a device that
//! dies without a word, and one that never lets go.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use aethergate::contract::{self, Expect};
use aethergate::{
    DeviceChoice, Direction, Event, EventSink, Granted, Host, Io, OpenRequest, Process,
    ThreadClass, Want,
};
use aethergate_cpal::{CLOSE_WAIT, CpalHost, STALLED_MS};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// How far ahead of a call the simulated driver says its first frame is played.
const AHEAD: Duration = Duration::from_millis(30);

/// A device that calls every period, until a test makes it misbehave.
#[derive(Clone)]
struct Sim(Arc<State>);

#[derive(Default)]
struct State {
    paused: AtomicBool,
    /// Stop calling, without an error.
    dead: AtomicBool,
    /// Never let a stream's drop return.
    stuck: AtomicBool,
    cannot_pause: AtomicBool,
}

struct SimStream {
    state: Arc<State>,
    exit: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PartialEq for Sim {
    fn eq(&self, other: &Sim) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Sim {}
impl std::hash::Hash for Sim {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        Arc::as_ptr(&self.0).hash(h);
    }
}
impl std::fmt::Debug for Sim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sim")
    }
}
impl std::fmt::Display for Sim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sim")
    }
}

const SIZES: cpal::SupportedBufferSize = cpal::SupportedBufferSize::Range { min: 64, max: 8192 };

impl HostTrait for Sim {
    type Devices = std::iter::Once<Sim>;
    type Device = Sim;
    fn is_available() -> bool {
        true
    }
    fn devices(&self) -> Result<Self::Devices, cpal::Error> {
        Ok(std::iter::once(self.clone()))
    }
    fn default_input_device(&self) -> Option<Sim> {
        None
    }
    fn default_output_device(&self) -> Option<Sim> {
        Some(self.clone())
    }
}

impl DeviceTrait for Sim {
    type SupportedInputConfigs = std::iter::Empty<cpal::SupportedStreamConfigRange>;
    type SupportedOutputConfigs = std::iter::Once<cpal::SupportedStreamConfigRange>;
    type Stream = SimStream;
    fn description(&self) -> Result<cpal::DeviceDescription, cpal::Error> {
        Ok(cpal::DeviceDescriptionBuilder::new("Simulated").build())
    }
    fn id(&self) -> Result<cpal::DeviceId, cpal::Error> {
        Ok(cpal::DeviceId::new(cpal::HostId::Custom, "sim"))
    }
    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, cpal::Error> {
        Ok(std::iter::empty())
    }
    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, cpal::Error> {
        let f32s = cpal::SampleFormat::F32;
        Ok(std::iter::once(cpal::SupportedStreamConfigRange::new(
            2, 44_100, 48_000, SIZES, f32s,
        )))
    }
    fn default_input_config(&self) -> Result<cpal::SupportedStreamConfig, cpal::Error> {
        Err(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig))
    }
    fn default_output_config(&self) -> Result<cpal::SupportedStreamConfig, cpal::Error> {
        Ok(cpal::SupportedStreamConfig::new(
            2,
            48_000,
            SIZES,
            cpal::SampleFormat::F32,
        ))
    }
    fn build_input_stream_raw<D, E>(
        &self,
        _: cpal::StreamConfig,
        _: cpal::SampleFormat,
        _: D,
        _: E,
        _: Option<Duration>,
    ) -> Result<SimStream, cpal::Error>
    where
        D: FnMut(&cpal::Data, &cpal::InputCallbackInfo) + Send + 'static,
        E: FnMut(cpal::Error) + Send + 'static,
    {
        Err(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig))
    }
    fn build_output_stream_raw<D, E>(
        &self,
        config: cpal::StreamConfig,
        _: cpal::SampleFormat,
        mut call: D,
        _: E,
        _: Option<Duration>,
    ) -> Result<SimStream, cpal::Error>
    where
        D: FnMut(&mut cpal::Data, &cpal::OutputCallbackInfo) + Send + 'static,
        E: FnMut(cpal::Error) + Send + 'static,
    {
        let cpal::BufferSize::Fixed(frames) = config.buffer_size else {
            return Err(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig));
        };
        self.0.paused.store(true, Ordering::Release);
        let exit = Arc::new(AtomicBool::new(false));
        let (state, ended) = (self.0.clone(), exit.clone());
        let period = Duration::from_secs_f64(f64::from(frames) / f64::from(config.sample_rate));
        let thread = std::thread::spawn(move || {
            let mut buffer = vec![0.0f32; frames as usize * 2];
            let zero = cpal::StreamInstant::ZERO;
            let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
                callback: zero,
                playback: zero + AHEAD,
            });
            while !ended.load(Ordering::Acquire) {
                if !state.paused.load(Ordering::Acquire) && !state.dead.load(Ordering::Acquire) {
                    let (data, len) = (buffer.as_mut_ptr().cast(), buffer.len());
                    // SAFETY: `data` points at `len` f32 samples that nothing else uses until the call returns.
                    let mut data =
                        unsafe { cpal::Data::from_parts(data, len, cpal::SampleFormat::F32) };
                    call(&mut data, &info);
                }
                std::thread::sleep(period);
            }
        });
        Ok(SimStream {
            state: self.0.clone(),
            exit,
            thread: Some(thread),
        })
    }
}

impl StreamTrait for SimStream {
    fn play(&self) -> Result<(), cpal::Error> {
        self.state.paused.store(false, Ordering::Release);
        Ok(())
    }
    fn pause(&self) -> Result<(), cpal::Error> {
        if self.state.cannot_pause.load(Ordering::Acquire) {
            return Err(cpal::Error::new(cpal::ErrorKind::UnsupportedOperation));
        }
        self.state.paused.store(true, Ordering::Release);
        Ok(())
    }
    fn now(&self) -> cpal::StreamInstant {
        cpal::StreamInstant::ZERO
    }
    fn buffer_size(&self) -> Result<cpal::FrameCount, cpal::Error> {
        Err(cpal::Error::new(cpal::ErrorKind::UnsupportedOperation))
    }
}

impl Drop for SimStream {
    fn drop(&mut self) {
        while self.state.stuck.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(20));
        }
        self.exit.store(true, Ordering::Release);
        let _ = self.thread.take().map(|t| t.join());
    }
}

fn sim() -> (CpalHost, Arc<State>) {
    let state = Arc::new(State::default());
    let host = cpal::platform::CustomHost::from_host(Sim(state.clone()));
    (CpalHost::from_cpal(host.into()), state)
}

/// Counts its calls.
struct Count(Arc<AtomicU64>);

impl Process for Count {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, _: &mut Io<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn open(host: &CpalHost) -> (aethergate::Stream, Arc<AtomicU64>) {
    let mut r = OpenRequest::new(Direction::Output);
    r.role = ThreadClass::Normal;
    r.period_frames = Want::Require(256);
    let calls = Arc::new(AtomicU64::new(0));
    let s = host.open(&r, Box::new(Count(calls.clone()))).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(calls.load(Ordering::Relaxed) > 0);
    (s, calls)
}

/// Every check a backend must pass, and again on a device that cannot pause.
#[test]
fn the_simulated_device_keeps_the_contract() {
    for cannot_pause in [false, true] {
        let (host, state) = sim();
        state.cannot_pause.store(cannot_pause, Ordering::Release);
        contract::all(
            &host,
            &Expect::new(DeviceChoice::Default, Direction::Output, 7, 64, 256),
        );
    }
    let (host, _) = sim();
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 7, 64, 256);
    contract::device_times_are_on_the_hosts_clock(&host, &e, || {
        runecraft_rt::clock::ticks_to_ns(runecraft_rt::clock::host_ticks())
    });
}

/// The driver's word on when a call is heard reaches the process, on the host's clock, though the driver's own clock is
/// another one. (`--cfg mutant_cpal_device_time_ignored` fails it.)
#[test]
fn a_call_carries_the_time_it_is_heard() {
    struct Times(mpsc::Sender<(Option<u64>, u64)>);
    impl Process for Times {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            let now = runecraft_rt::clock::ticks_to_ns(runecraft_rt::clock::host_ticks());
            let _ = self.0.send((io.time.device_ns, now));
        }
    }
    let (host, _) = sim();
    let mut r = OpenRequest::new(Direction::Output);
    r.role = ThreadClass::Normal;
    r.period_frames = Want::Require(256);
    let (tx, times) = mpsc::channel();
    let stream = host.open(&r, Box::new(Times(tx))).unwrap();
    // As many calls as it takes, however long: a busy computer makes few of them in a tenth of a second.
    let mut early: Vec<i64> =
        std::iter::from_fn(|| times.recv_timeout(Duration::from_secs(10)).ok())
            .take(15)
            .map(|(heard, now)| heard.expect("the driver told it") as i64 - now as i64)
            .collect();
    stream.close();
    assert_eq!(early.len(), 15, "{early:?}");
    let ahead = AHEAD.as_nanos() as i64;
    assert!(early.iter().all(|e| *e <= ahead), "{early:?}");
    early.sort_unstable();
    let usual = early[early.len() / 2];
    assert!(usual > ahead - 5_000_000, "{early:?}");
}

/// A sound server that dies says nothing: its device just stops calling. The stream is lost, the app is told once, and the
/// close is quick. A pause of the same length loses nothing. (`--cfg mutant_cpal_stall_unchecked` fails it.)
#[test]
fn a_device_that_stops_calling_is_lost_and_a_paused_one_is_not() {
    let (host, state) = sim();
    let (sink, events) = EventSink::channel(8);
    let _watch = host.watch(sink).unwrap();
    let (s, calls) = open(&host);
    assert_eq!(s.pause(), Ok(()));
    std::thread::sleep(Duration::from_millis(STALLED_MS + 600));
    assert!(!s.is_stopped(), "a paused stream is not lost");
    assert_eq!(s.resume(), Ok(()));
    // Under way again: enough calls for the stream to count as started, however slow this machine is.
    let resumed = calls.load(Ordering::Relaxed);
    let t = Instant::now();
    while calls.load(Ordering::Relaxed) < resumed + 64 && t.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(500));
    state.dead.store(true, Ordering::Release);
    let dead = Instant::now();
    std::thread::sleep(Duration::from_millis(STALLED_MS / 2));
    assert!(!s.is_stopped(), "not yet");
    // The silence is measured in elapsed time, so even a busy machine notices it about on time.
    while !s.is_stopped() && dead.elapsed() < Duration::from_millis(STALLED_MS * 3) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let after = dead.elapsed();
    assert!(s.is_stopped(), "a silent device is lost");
    assert!(
        after >= Duration::from_millis(STALLED_MS - 250)
            && after < Duration::from_millis(STALLED_MS * 2),
        "lost after {after:?}"
    );
    let lost = events.try_iter().filter(|e| matches!(e, Event::Lost(_)));
    assert_eq!(lost.count(), 1, "told once");
    let t = Instant::now();
    s.close();
    assert!(t.elapsed() < CLOSE_WAIT / 2, "a quick close");
}

/// A device that never lets go does not take the app with it: the close returns, and the app's callback is never entered
/// again. (`--cfg mutant_cpal_close_waits` fails it.)
#[test]
fn a_stuck_device_does_not_hang_the_close() {
    let (host, state) = sim();
    let (s, calls) = open(&host);
    state.stuck.store(true, Ordering::Release);
    let (done, closed) = mpsc::channel();
    std::thread::spawn(move || {
        s.close();
        let _ = done.send(());
    });
    assert!(
        closed.recv_timeout(CLOSE_WAIT * 2).is_ok(),
        "the close returns"
    );
    let after = calls.load(Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        after,
        "no call after the close"
    );
    state.stuck.store(false, Ordering::Release);
}
