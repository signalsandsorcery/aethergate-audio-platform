//! A simulated CoreAudio, for tests only (the `simulator` feature, off by default).
//!
//! Scripted devices sit behind a real [`CoreAudioHost`], so an app's tests run this crate's own stream code (the open,
//! the device checks, the IO callback, the events) with no hardware and without calling CoreAudio. Nothing here
//! touches a device, and none of it belongs in a shipped build.
//!
//! - [`SimDevice`]: one device as CoreAudio describes it: four-character codes, stream layouts, its rates and block.
//! - [`SimulatedCoreAudio`]: the devices and the system defaults. Change them at any time, as another app or the user
//!   would, and the host sees the change as it would see CoreAudio's.
//! - [`Drive`]: the devices call their streams from their own threads on a timer, or only when the test says.
//!
//! ```
//! use aethergate::{Direction, Host, OpenRequest};
//! use aethergate_coreaudio::CoreAudioHost;
//! use aethergate_coreaudio::simulator::{Drive, SimDevice, SimulatedCoreAudio};
//!
//! let sim = SimulatedCoreAudio::new(Drive::Manual);
//! let speakers = sim.add(SimDevice::builtin_speakers("speakers"));
//! sim.set_default(Direction::Output, Some(speakers));
//! let host = CoreAudioHost::simulated(&sim);
//! assert_eq!(host.devices().unwrap()[0].id.0, "speakers");
//! # let _ = OpenRequest::new(Direction::Output);
//! ```

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use aethergate::Direction;
use runecraft_rt::clock;

use crate::hal::{
    self, Cycle, Hal, HalError, Handler, Input, IoProcId, Latency, ListenerId, MicrophoneAccess,
    Notice, Output, RawBuffer, Stamp, fourcc,
};
use crate::host::CoreAudioHost;

/// A device's handle in a [`SimulatedCoreAudio`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SimId(u32);

/// One simulated device, in CoreAudio's terms. Build one with a constructor, then set any field.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SimDevice {
    /// Its unique id: the host's [`aethergate::DeviceId`].
    pub uid: String,
    /// The name the system shows.
    pub name: String,
    /// The transport type's four-character code (`bltn`, `usb `, `blue`, `virt`...).
    pub transport: [u8; 4],
    /// The terminal type of its first output stream (`spkr`, `hdph`, `line`...), if it has one.
    pub output_terminal: Option<[u8; 4]>,
    /// The terminal type of its first input stream (`micr`...), if it has one.
    pub input_terminal: Option<[u8; 4]>,
    /// Its output data source (`ispk`, `hdpn`...): a built-in output that switches between its speaker and the
    /// headphone jack names it here.
    pub output_source: Option<[u8; 4]>,
    /// Its input data source (`imic`...).
    pub input_source: Option<[u8; 4]>,
    /// Its output streams' channel counts, in order.
    pub outputs: Vec<u32>,
    /// Its input streams' channel counts, in order.
    pub inputs: Vec<u32>,
    /// Its nominal sample rate.
    pub rate: u32,
    /// The nominal rates it offers.
    pub rates: Vec<u32>,
    /// Its buffer size in frames.
    pub block: u32,
    /// Frames in each call, when the device gives more than its block in one call.
    pub frames_per_call: Option<usize>,
    /// Its streams carry 32-bit floats.
    pub float: bool,
    /// The process that holds it exclusively (hog mode), if any.
    pub hog_pid: Option<i32>,
    /// Another process runs audio on it.
    pub running_elsewhere: bool,
    /// It is still there. A device that is unplugged, or whose driver died, is not.
    pub alive: bool,
    /// Rate writes are taken but do not change the rate, as some devices do while another app plays.
    pub rate_fixed: bool,
    /// Its own names for its output channels, the first channel first. A missing or empty name has none.
    pub channel_names: Vec<String>,
    /// Its own names for its input channels, likewise.
    pub input_channel_names: Vec<String>,
    /// Its latency in frames, in either direction.
    pub latency_frames: u32,
    /// Its safety offset in frames, in either direction.
    pub safety_offset_frames: u32,
    /// Its streams' latency in frames.
    pub stream_latency_frames: u32,
    /// Its clock domain (0: not known).
    pub clock_domain: u32,
    /// Its inputs give exact zeros. Otherwise input channel `c`, counted from 1 over all streams, holds `c` plus
    /// 1/1024 for each frame of the call.
    pub input_silent: bool,
    /// It stops calling its streams, and says nothing.
    pub stalled: bool,
    /// How long it keeps a call that stops it.
    pub stop_takes: Duration,
    /// Its calls carry times on this computer's clock: a block is played one block after its call, and was recorded one
    /// block before it. Otherwise the clock is the count of frames, so that a test knows every time beforehand.
    pub on_host_clock: bool,
}

impl SimDevice {
    fn base(uid: &str, name: &str, transport: &[u8; 4]) -> SimDevice {
        SimDevice {
            uid: uid.into(),
            name: name.into(),
            transport: *transport,
            output_terminal: None,
            input_terminal: None,
            output_source: None,
            input_source: None,
            outputs: Vec::new(),
            inputs: Vec::new(),
            rate: 48_000,
            rates: vec![44_100, 48_000],
            block: 128,
            frames_per_call: None,
            float: true,
            hog_pid: None,
            running_elsewhere: false,
            alive: true,
            rate_fixed: false,
            channel_names: Vec::new(),
            input_channel_names: Vec::new(),
            latency_frames: 0,
            safety_offset_frames: 0,
            stream_latency_frames: 0,
            clock_domain: 0,
            input_silent: false,
            stalled: false,
            stop_takes: Duration::ZERO,
            on_host_clock: false,
        }
    }

    /// A USB output with one stream of `channels`, at 48 kHz and 128 frames.
    pub fn output(uid: &str, name: &str, channels: u32) -> SimDevice {
        SimDevice {
            outputs: vec![channels],
            ..SimDevice::base(uid, name, b"usb ")
        }
    }

    /// A USB input with one stream of `channels`, at 48 kHz and 128 frames.
    pub fn input(uid: &str, name: &str, channels: u32) -> SimDevice {
        SimDevice {
            inputs: vec![channels],
            ..SimDevice::base(uid, name, b"usb ")
        }
    }

    /// A Mac's built-in stereo speakers: transport `bltn`, output data source `ispk`.
    pub fn builtin_speakers(uid: &str) -> SimDevice {
        SimDevice {
            outputs: vec![2],
            output_source: Some(*b"ispk"),
            ..SimDevice::base(uid, "Built-in Speakers", b"bltn")
        }
    }

    /// A Mac's built-in mono microphone: transport `bltn`, terminal `micr`, data source `imic`.
    pub fn builtin_microphone(uid: &str) -> SimDevice {
        SimDevice {
            inputs: vec![1],
            input_terminal: Some(*b"micr"),
            input_source: Some(*b"imic"),
            ..SimDevice::base(uid, "Built-in Microphone", b"bltn")
        }
    }
}

/// How the simulated devices call their streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Drive {
    /// Each running stream is called from its own thread, one block after each wait of this long.
    Every(Duration),
    /// Streams are called only by [`SimulatedCoreAudio::cycle`], on the caller's thread.
    Manual,
}

/// A HAL call to make fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SimFailure {
    /// Registering an IO callback.
    CreateIoProc,
    /// Starting a device.
    Start,
    /// Stopping a device.
    Stop,
    /// Switching the other direction's streams off.
    SwitchOff,
    /// Writing the nominal sample rate.
    SetRate,
    /// Registering a listener.
    AddListener,
}

/// A HAL call the host made that changes a device or registers with it, in the order made.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SimCall {
    /// The nominal rate was written, failed or not.
    SetRate(SimId, u32),
    /// An IO callback was registered.
    CreateIoProc(SimId),
    /// Streams of a direction were switched off for a callback.
    SwitchOff(SimId, Direction, usize),
    /// The device was started.
    Start(SimId),
    /// The device was stopped.
    Stop(SimId),
    /// An IO callback was removed.
    DestroyIoProc(SimId),
    /// A listener was registered.
    Listen(SimId),
    /// A listener was removed.
    Unlisten(SimId),
}

type Thread = (Arc<AtomicBool>, JoinHandle<()>);

struct Slot {
    id: u32,
    dev: SimDevice,
    present: bool,
    skip: u64,
    heard: Vec<f32>,
}

struct Proc {
    id: u64,
    dev: u32,
    handler: Arc<dyn Handler>,
    /// The direction switched off, and how many of its streams.
    off: Option<(Direction, usize)>,
    running: bool,
    at: u64,
    /// When it was last stopped: the device's clock counts on from there.
    stopped: Option<Instant>,
    thread: Option<Thread>,
}

struct World {
    next: u32,
    next_handle: u64,
    devices: Vec<Slot>,
    defaults: [Option<u32>; 2],
    access: MicrophoneAccess,
    prompted: bool,
    failing: Vec<SimFailure>,
    once: Vec<SimFailure>,
    calls: Vec<SimCall>,
    procs: Vec<Proc>,
    listeners: Vec<(u64, u32, Arc<AtomicU64>, Notice)>,
}

impl World {
    fn slot(&self, dev: u32) -> Result<&Slot, HalError> {
        self.devices.iter().find(|s| s.id == dev).ok_or(BAD_OBJECT)
    }

    fn slot_mut(&mut self, dev: u32) -> Result<&mut Slot, HalError> {
        self.devices
            .iter_mut()
            .find(|s| s.id == dev)
            .ok_or(BAD_OBJECT)
    }

    fn proc_mut(&mut self, id: IoProcId) -> Result<&mut Proc, HalError> {
        self.procs
            .iter_mut()
            .find(|p| p.id == id.0)
            .ok_or(HalError::NoSuchProc)
    }

    fn notify(&self, dev: u32, notice: Notice, n: u64) {
        for (_, on, count, of) in &self.listeners {
            if *on == dev && *of == notice {
                count.fetch_add(n, Ordering::Release);
            }
        }
    }

    fn fails(&mut self, f: SimFailure) -> bool {
        if self.failing.contains(&f) {
            return true;
        }
        match self.once.iter().position(|o| *o == f) {
            Some(i) => {
                self.once.remove(i);
                true
            }
            None => false,
        }
    }
}

/// `kAudioHardwareBadObjectError` ('!obj'): no such device.
const BAD_OBJECT: HalError = HalError::Status {
    call: "a simulated call on no such device",
    status: 0x216F_626A,
};

const FAILED: HalError = HalError::Status {
    call: "a simulated call",
    status: -50,
};

struct Inner {
    world: Mutex<World>,
    drive: Drive,
}

impl Inner {
    fn world(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Simulated CoreAudio devices and the system's defaults. Clones share the same devices.
#[derive(Clone)]
pub struct SimulatedCoreAudio {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SimulatedCoreAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SimulatedCoreAudio")
    }
}

impl Default for SimulatedCoreAudio {
    /// No devices, each stream called every millisecond.
    fn default() -> Self {
        SimulatedCoreAudio::new(Drive::Every(Duration::from_millis(1)))
    }
}

impl SimulatedCoreAudio {
    /// No devices and no defaults; the microphone allowed.
    pub fn new(drive: Drive) -> SimulatedCoreAudio {
        SimulatedCoreAudio {
            inner: Arc::new(Inner {
                world: Mutex::new(World {
                    next: 64,
                    next_handle: 1,
                    devices: Vec::new(),
                    defaults: [None, None],
                    access: MicrophoneAccess::Allowed,
                    prompted: false,
                    failing: Vec::new(),
                    once: Vec::new(),
                    calls: Vec::new(),
                    procs: Vec::new(),
                    listeners: Vec::new(),
                }),
                drive,
            }),
        }
    }

    /// Plug a device in.
    pub fn add(&self, dev: SimDevice) -> SimId {
        let mut w = self.inner.world();
        let id = w.next;
        w.next += 1;
        w.devices.push(Slot {
            id,
            dev,
            present: true,
            skip: 0,
            heard: Vec::new(),
        });
        SimId(id)
    }

    /// Unplug a device: it leaves the list and is no longer alive.
    pub fn unplug(&self, id: SimId) {
        let mut w = self.inner.world();
        if let Ok(s) = w.slot_mut(id.0) {
            s.present = false;
            s.dev.alive = false;
        }
    }

    /// The system's default device in a direction (`None`: there is none).
    pub fn set_default(&self, dir: Direction, id: Option<SimId>) {
        self.inner.world().defaults[usize::from(dir == Direction::Input)] = id.map(|i| i.0);
    }

    /// Change a device as another app, the user or the device itself would. A change to its stream layout switches
    /// its new streams on, as CoreAudio does, and a change of its output source is told at once: a built-in output whose
    /// `output_source` goes from `hdpn` to `ispk` had a headphone plug pulled out. Panics on an unknown id.
    pub fn edit<T>(&self, id: SimId, f: impl FnOnce(&mut SimDevice) -> T) -> T {
        let mut w = self.inner.world();
        let slot = w.slot_mut(id.0).expect("a device of this simulator");
        let before = (slot.dev.outputs.clone(), slot.dev.inputs.clone());
        let source = slot.dev.output_source;
        let out = f(&mut slot.dev);
        let switched = source != slot.dev.output_source;
        if before != (slot.dev.outputs.clone(), slot.dev.inputs.clone()) {
            for p in w.procs.iter_mut().filter(|p| p.dev == id.0) {
                p.off = None;
            }
        }
        if switched {
            w.notify(id.0, Notice::OutputSource, 1);
        }
        out
    }

    /// A device as it is now, or `None` for an unknown id.
    pub fn device(&self, id: SimId) -> Option<SimDevice> {
        self.inner.world().slot(id.0).ok().map(|s| s.dev.clone())
    }

    /// What the system says about the microphone.
    pub fn set_microphone_access(&self, access: MicrophoneAccess) {
        self.inner.world().access = access;
    }

    /// A device started with its inputs on while the microphone was not allowed: on a real Mac, the system would have
    /// asked the user.
    pub fn microphone_prompted(&self) -> bool {
        self.inner.world().prompted
    }

    /// Make a HAL call fail every time (`on`), or stop failing it.
    pub fn fail(&self, call: SimFailure, on: bool) {
        let mut w = self.inner.world();
        w.failing.retain(|f| *f != call);
        if on {
            w.failing.push(call);
        }
    }

    /// Make the next such HAL call fail, once.
    pub fn fail_once(&self, call: SimFailure) {
        self.inner.world().once.push(call);
    }

    /// The device reports `n` processor overloads.
    pub fn overload(&self, id: SimId, n: u64) {
        self.inner.world().notify(id.0, Notice::Overload, n);
    }

    /// A listener is registered on the device.
    pub fn listening(&self, id: SimId) -> bool {
        self.inner.world().listeners.iter().any(|l| l.1 == id.0)
    }

    /// IO callbacks registered on the device.
    pub fn io_procs(&self, id: SimId) -> usize {
        self.inner
            .world()
            .procs
            .iter()
            .filter(|p| p.dev == id.0)
            .count()
    }

    /// The device is started for at least one callback.
    pub fn is_running(&self, id: SimId) -> bool {
        self.inner
            .world()
            .procs
            .iter()
            .any(|p| p.dev == id.0 && p.running)
    }

    /// Streams of the device switched off, over its callbacks.
    pub fn switched_off(&self, id: SimId) -> usize {
        self.inner
            .world()
            .procs
            .iter()
            .filter(|p| p.dev == id.0)
            .filter_map(|p| p.off.map(|o| o.1))
            .sum()
    }

    /// The device's clock jumps `frames` ahead before its next call.
    pub fn skip(&self, id: SimId, frames: u64) {
        if let Ok(s) = self.inner.world().slot_mut(id.0) {
            s.skip += frames;
        }
    }

    /// The device's last call's output, one stream after another (each interleaved). Before any call, empty.
    pub fn heard(&self, id: SimId) -> Vec<f32> {
        self.inner
            .world()
            .slot(id.0)
            .map(|s| s.heard.clone())
            .unwrap_or_default()
    }

    /// Call each running stream of the device once, on this thread ([`Drive::Manual`]). Whether any ran.
    pub fn cycle(&self, id: SimId) -> bool {
        let procs: Vec<u64> = self
            .inner
            .world()
            .procs
            .iter()
            .filter(|p| p.dev == id.0 && p.running)
            .map(|p| p.id)
            .collect();
        // Every stream is called, not only up to the first that runs.
        let mut ran = false;
        for p in procs {
            ran |= call(&self.inner, p);
        }
        ran
    }

    /// The HAL calls that changed a device or registered with it, in order.
    pub fn calls(&self) -> Vec<SimCall> {
        self.inner.world().calls.clone()
    }
}

impl CoreAudioHost {
    /// A host over simulated devices, for tests only (the `simulator` feature): nothing calls CoreAudio.
    pub fn simulated(sim: &SimulatedCoreAudio) -> CoreAudioHost {
        CoreAudioHost::over(sim.hal())
    }
}

impl SimulatedCoreAudio {
    pub(crate) fn hal(&self) -> Box<dyn Hal> {
        Box::new(SimHal(self.inner.clone()))
    }
}

/// One call of a running callback: the device's buffers filled as the device would, the callback run, the output
/// kept. False when the callback is gone or not running.
fn call(inner: &Arc<Inner>, proc: u64) -> bool {
    let (handler, inputs, outputs, frames, silent, off, at, host_clock) = {
        let mut w = inner.world();
        let Some(p) = w.procs.iter().find(|p| p.id == proc && p.running) else {
            return false;
        };
        let (handler, dev, off) = (p.handler.clone(), p.dev, p.off);
        let Ok(slot) = w.slot_mut(dev) else {
            return false;
        };
        if slot.dev.stalled {
            return true;
        }
        let skip = std::mem::take(&mut slot.skip);
        let d = &slot.dev;
        let got = (
            d.inputs.clone(),
            d.outputs.clone(),
            d.frames_per_call.unwrap_or(d.block as usize),
            d.input_silent,
            d.on_host_clock.then_some(d.rate),
        );
        let p = w
            .procs
            .iter_mut()
            .find(|p| p.id == proc)
            .expect("found above");
        p.at += skip;
        (handler, got.0, got.1, got.2, got.3, off, p.at, got.4)
    };
    let mut first = 0;
    let mut recorded: Vec<Vec<f32>> = Vec::new();
    for width in inputs.iter().map(|w| *w as usize) {
        let sample = |i: usize| (first + i % width + 1) as f32 + (i / width) as f32 / 1024.0;
        recorded.push(
            (0..width * frames)
                .map(|i| if silent { 0.0 } else { sample(i) })
                .collect(),
        );
        first += width;
    }
    let mut played: Vec<Vec<f32>> = outputs
        .iter()
        .map(|w| vec![9.0; *w as usize * frames])
        .collect();
    let (mut given, mut wanted) = (raw(&mut recorded, &inputs), raw(&mut played, &outputs));
    if let Some((dir, count)) = off {
        let unused = if dir == Direction::Input {
            &mut given
        } else {
            &mut wanted
        };
        for b in unused.iter_mut().take(count) {
            b.data = std::ptr::null_mut();
        }
    }
    let (recorded_at, played_at) = match host_clock {
        None => (1_000 + at, 1_000 + at),
        Some(rate) => {
            let now = clock::host_ticks();
            let block = clock::ns_to_ticks(frames as u64 * 1_000_000_000 / u64::from(rate.max(1)));
            (now.saturating_sub(block), now + block)
        }
    };
    let stamp = |host_ticks: u64| Stamp {
        sample_time: Some(at as f64),
        host_ticks: Some(host_ticks),
    };
    // SAFETY: the buffers point into `recorded` and `played`, which nothing else uses during the call, and a null one
    // has no data to read.
    let mut cycle = unsafe {
        Cycle {
            input: Input::new(&given),
            input_time: stamp(recorded_at),
            output: Output::new(&wanted),
            output_time: stamp(played_at),
        }
    };
    {
        // The whole call is watched, not only the app's part of it. Not a thread's first, which makes the thread ready.
        #[cfg(test)]
        let _watched = runecraft_rt::alloc_guard::thread_primed()
            .then(runecraft_rt::alloc_guard::RealtimeScope::enter);
        handler.io(&mut cycle);
    }
    let mut w = inner.world();
    let Some(p) = w.procs.iter_mut().find(|p| p.id == proc) else {
        return true;
    };
    p.at += frames as u64;
    let dev = p.dev;
    if let Ok(s) = w.slot_mut(dev) {
        s.heard = played.concat();
    }
    true
}

fn raw(data: &mut [Vec<f32>], layout: &[u32]) -> Vec<RawBuffer> {
    data.iter_mut()
        .zip(layout)
        .map(|(d, c)| RawBuffer {
            channels: *c,
            bytes: d.len() as u32 * 4,
            data: d.as_mut_ptr().cast::<c_void>(),
        })
        .collect()
}

fn code(c: Option<[u8; 4]>) -> u32 {
    c.map_or(0, |c| fourcc(&c))
}

/// The simulator as the backend's HAL.
struct SimHal(Arc<Inner>);

impl SimHal {
    fn read<T>(&self, dev: u32, f: impl FnOnce(&SimDevice) -> T) -> Result<T, HalError> {
        self.0.world().slot(dev).map(|s| f(&s.dev))
    }

    /// Stop a callback's thread, if it has one, outside the lock.
    fn halt(&self, id: IoProcId) {
        let thread = self
            .0
            .world()
            .procs
            .iter_mut()
            .find(|p| p.id == id.0)
            .and_then(|p| p.thread.take());
        if let Some((stop, thread)) = thread {
            stop.store(true, Ordering::Release);
            let _ = thread.join();
        }
    }
}

impl Hal for SimHal {
    fn devices(&mut self) -> Result<Vec<hal::DeviceId>, HalError> {
        Ok(self
            .0
            .world()
            .devices
            .iter()
            .filter(|s| s.present)
            .map(|s| s.id)
            .collect())
    }
    fn default_device(&mut self, dir: Direction) -> Result<hal::DeviceId, HalError> {
        // CoreAudio answers kAudioObjectUnknown (0) when there is none.
        Ok(self.0.world().defaults[usize::from(dir == Direction::Input)].unwrap_or(0))
    }
    fn uid(&mut self, dev: hal::DeviceId) -> Result<String, HalError> {
        self.read(dev, |d| d.uid.clone())
    }
    fn name(&mut self, dev: hal::DeviceId) -> Result<String, HalError> {
        self.read(dev, |d| d.name.clone())
    }
    fn transport_type(&mut self, dev: hal::DeviceId) -> Result<u32, HalError> {
        self.read(dev, |d| fourcc(&d.transport))
    }
    fn terminal_type(&mut self, dev: hal::DeviceId, dir: Direction) -> Result<u32, HalError> {
        self.read(dev, |d| match dir {
            Direction::Input => code(d.input_terminal),
            _ => code(d.output_terminal),
        })
    }
    fn data_source(&mut self, dev: hal::DeviceId, dir: Direction) -> Result<Option<u32>, HalError> {
        self.read(dev, |d| match dir {
            Direction::Input => d.input_source,
            _ => d.output_source,
        })
        .map(|c| c.map(|c| fourcc(&c)))
    }
    fn running_somewhere(&mut self, dev: hal::DeviceId) -> Result<bool, HalError> {
        let w = self.0.world();
        let elsewhere = w.slot(dev)?.dev.running_elsewhere;
        Ok(elsewhere || w.procs.iter().any(|p| p.dev == dev && p.running))
    }
    fn layout(&mut self, dev: hal::DeviceId, dir: Direction) -> Result<Vec<u32>, HalError> {
        self.read(dev, |d| match dir {
            Direction::Input => d.inputs.clone(),
            _ => d.outputs.clone(),
        })
    }
    fn is_f32(&mut self, dev: hal::DeviceId, _: Direction) -> Result<bool, HalError> {
        self.read(dev, |d| d.float)
    }
    fn channel_name(
        &mut self,
        dev: hal::DeviceId,
        dir: Direction,
        channel: u32,
    ) -> Result<String, HalError> {
        self.read(dev, |d| {
            let names = if dir == Direction::Input {
                &d.input_channel_names
            } else {
                &d.channel_names
            };
            channel
                .checked_sub(1)
                .and_then(|i| names.get(i as usize))
                .cloned()
                .unwrap_or_default()
        })
    }
    fn nominal_sample_rate(&mut self, dev: hal::DeviceId) -> Result<f64, HalError> {
        self.read(dev, |d| f64::from(d.rate))
    }
    fn available_nominal_sample_rates(
        &mut self,
        dev: hal::DeviceId,
    ) -> Result<Vec<(f64, f64)>, HalError> {
        self.read(dev, |d| {
            d.rates
                .iter()
                .map(|r| (f64::from(*r), f64::from(*r)))
                .collect()
        })
    }
    fn set_nominal_sample_rate(&mut self, dev: hal::DeviceId, hz: f64) -> Result<(), HalError> {
        let mut w = self.0.world();
        w.slot(dev)?;
        w.calls.push(SimCall::SetRate(SimId(dev), hz as u32));
        if w.fails(SimFailure::SetRate) {
            return Err(FAILED);
        }
        let slot = w.slot_mut(dev)?;
        if !slot.dev.rate_fixed {
            slot.dev.rate = hz as u32;
        }
        Ok(())
    }
    fn buffer_frame_size(&mut self, dev: hal::DeviceId) -> Result<u32, HalError> {
        self.read(dev, |d| d.block)
    }
    fn latency(&mut self, dev: hal::DeviceId, _: Direction) -> Result<Latency, HalError> {
        self.read(dev, |d| Latency {
            device: d.latency_frames,
            safety_offset: d.safety_offset_frames,
            stream: d.stream_latency_frames,
        })
    }
    fn clock_domain(&mut self, dev: hal::DeviceId) -> Result<u32, HalError> {
        self.read(dev, |d| d.clock_domain)
    }
    fn microphone_access(&mut self) -> Result<MicrophoneAccess, HalError> {
        Ok(self.0.world().access)
    }
    fn hog_mode_owner(&mut self, dev: hal::DeviceId) -> Result<i32, HalError> {
        self.read(dev, |d| d.hog_pid.unwrap_or(-1))
    }
    fn is_alive(&mut self, dev: hal::DeviceId) -> Result<bool, HalError> {
        self.read(dev, |d| d.alive)
    }
    fn create_io_proc(
        &mut self,
        dev: hal::DeviceId,
        handler: Arc<dyn Handler>,
    ) -> Result<IoProcId, HalError> {
        let mut w = self.0.world();
        w.slot(dev)?;
        if w.fails(SimFailure::CreateIoProc) {
            return Err(FAILED);
        }
        w.calls.push(SimCall::CreateIoProc(SimId(dev)));
        let id = w.next_handle;
        w.next_handle += 1;
        w.procs.push(Proc {
            id,
            dev,
            handler,
            off: None,
            running: false,
            at: 0,
            stopped: None,
            thread: None,
        });
        Ok(IoProcId(id))
    }
    fn streams(&mut self, dev: hal::DeviceId, dir: Direction) -> Result<Vec<u32>, HalError> {
        let streams = self.layout(dev, dir)?.len() as u32;
        Ok((100..100 + streams).collect())
    }
    fn switch_off(
        &mut self,
        dev: hal::DeviceId,
        id: IoProcId,
        dir: Direction,
        count: usize,
    ) -> Result<(), HalError> {
        let streams = self.layout(dev, dir)?.len();
        let mut w = self.0.world();
        w.calls.push(SimCall::SwitchOff(SimId(dev), dir, count));
        if w.fails(SimFailure::SwitchOff) || count != streams {
            return Err(FAILED);
        }
        w.proc_mut(id)?.off = Some((dir, count));
        Ok(())
    }
    fn start(&mut self, dev: hal::DeviceId, id: IoProcId) -> Result<(), HalError> {
        {
            let mut w = self.0.world();
            let d = &w.slot(dev)?.dev;
            let (inputs, rate, block) = (d.inputs.len(), d.rate, d.block);
            if w.fails(SimFailure::Start) {
                return Err(FAILED);
            }
            w.calls.push(SimCall::Start(SimId(dev)));
            let p = w.proc_mut(id)?;
            p.running = true;
            // A device's clock does not stand still while a stream rests: by the next start it has counted on, by the
            // time that passed and never by less than one block. A backend that forgets to say that it stopped the
            // device itself then reports a gap, as on a real device.
            if let Some(since) = p.stopped.take() {
                let passed = (since.elapsed().as_secs_f64() * f64::from(rate)) as u64;
                p.at += passed.max(u64::from(block));
            }
            let off = match p.off {
                Some((Direction::Input, n)) => n,
                _ => 0,
            };
            if off < inputs && w.access != MicrophoneAccess::Allowed {
                w.prompted = true;
            }
        }
        if let Drive::Every(period) = self.0.drive {
            let stop = Arc::new(AtomicBool::new(false));
            let (stopping, inner) = (stop.clone(), self.0.clone());
            let thread = thread::spawn(move || {
                while !stopping.load(Ordering::Acquire) {
                    thread::sleep(period);
                    if !call(&inner, id.0) {
                        break;
                    }
                }
            });
            self.0.world().proc_mut(id)?.thread = Some((stop, thread));
        }
        Ok(())
    }
    fn stop(&mut self, dev: hal::DeviceId, id: IoProcId) -> Result<(), HalError> {
        let takes = {
            let mut w = self.0.world();
            if w.fails(SimFailure::Stop) {
                return Err(FAILED);
            }
            w.calls.push(SimCall::Stop(SimId(dev)));
            let p = w.proc_mut(id)?;
            if std::mem::take(&mut p.running) {
                p.stopped = Some(Instant::now());
            }
            w.slot(dev)?.dev.stop_takes
        };
        self.halt(id);
        thread::sleep(takes);
        Ok(())
    }
    fn destroy_io_proc(&mut self, dev: hal::DeviceId, id: IoProcId) -> Result<(), HalError> {
        self.halt(id);
        let gone = {
            let mut w = self.0.world();
            w.calls.push(SimCall::DestroyIoProc(SimId(dev)));
            let i = w
                .procs
                .iter()
                .position(|p| p.id == id.0)
                .ok_or(HalError::NoSuchProc)?;
            w.procs.remove(i)
        };
        drop(gone);
        Ok(())
    }
    fn add_listener(
        &mut self,
        dev: hal::DeviceId,
        notice: Notice,
        count: Arc<AtomicU64>,
    ) -> Result<ListenerId, HalError> {
        let mut w = self.0.world();
        w.slot(dev)?;
        if w.fails(SimFailure::AddListener) {
            return Err(FAILED);
        }
        w.calls.push(SimCall::Listen(SimId(dev)));
        let id = w.next_handle;
        w.next_handle += 1;
        w.listeners.push((id, dev, count, notice));
        Ok(ListenerId(id))
    }
    fn remove_listener(&mut self, dev: hal::DeviceId, id: ListenerId) -> Result<(), HalError> {
        let mut w = self.0.world();
        w.calls.push(SimCall::Unlisten(SimId(dev)));
        let i = w
            .listeners
            .iter()
            .position(|l| l.0 == id.0)
            .ok_or(HalError::NoSuchListener)?;
        w.listeners.remove(i);
        Ok(())
    }
}
