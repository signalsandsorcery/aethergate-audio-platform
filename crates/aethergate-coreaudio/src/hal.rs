//! What the backend needs from the CoreAudio HAL, as a trait, so that tests run on a simulated device.

use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use aethergate::Direction;

/// An `AudioObjectID`.
pub(crate) type DeviceId = u32;

/// A four-character code.
pub(crate) const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

/// A registered IO callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IoProcId(pub u64);

/// What a listener counts the notices of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Notice {
    /// A device's processor overloads.
    Overload,
    /// Its output's data source was changed: a built-in output went from the headphone jack to its speaker, or back.
    OutputSource,
}

/// A registered listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ListenerId(pub u64);

/// A HAL call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum HalError {
    /// A CoreAudio function answered a status other than 0.
    Status { call: &'static str, status: i32 },
    /// CoreAudio could not be loaded.
    NotLoaded,
    /// A reply of the wrong size.
    Malformed,
    /// No such callback is registered.
    NoSuchProc,
    /// No such listener is registered.
    NoSuchListener,
}

impl fmt::Display for HalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HalError::Status { call, status } => write!(f, "{call} failed with status {status}"),
            HalError::NotLoaded => f.write_str("CoreAudio could not be loaded"),
            HalError::Malformed => f.write_str("a reply of the wrong size"),
            HalError::NoSuchProc => f.write_str("no such callback"),
            HalError::NoSuchListener => f.write_str("no such listener"),
        }
    }
}

impl HalError {
    pub(crate) fn code(&self) -> i64 {
        match self {
            HalError::Status { status, .. } => i64::from(*status),
            _ => 0,
        }
    }
}

/// Whether this app may use the microphone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicrophoneAccess {
    /// The user allowed it.
    Allowed,
    /// The user has not been asked. Asking is the app's job: this crate never shows the system's question.
    NotAsked,
    /// The user refused it.
    Denied,
    /// The Mac's settings do not let the user allow it.
    Restricted,
}

/// Three latency figures of one device and direction, each a frame count. Fields the device leaves unreported hold zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Latency {
    pub device: u32,
    pub safety_offset: u32,
    pub stream: u32,
}

/// `AudioBuffer`: one buffer of a device's output.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct RawBuffer {
    pub channels: u32,
    pub bytes: u32,
    pub data: *mut c_void,
}

/// One cycle's output buffers.
pub(crate) struct Output<'a> {
    buffers: &'a [RawBuffer],
}

impl<'a> Output<'a> {
    /// # Safety
    /// For `'a`, every buffer's `data` is null, or points to `bytes` writable bytes that nothing else uses.
    pub(crate) unsafe fn new(buffers: &'a [RawBuffer]) -> Output<'a> {
        Output { buffers }
    }

    /// Each buffer's channel count and samples. A null or misaligned buffer has none.
    pub(crate) fn each(&mut self) -> impl Iterator<Item = (usize, &mut [f32])> {
        self.buffers.iter().map(|b| {
            let data = b.data.cast::<f32>();
            let samples: &mut [f32] = if data.is_null() || !data.is_aligned() {
                &mut []
            } else {
                // SAFETY: `new`'s contract; the buffers do not overlap, and `&mut self` covers them all.
                unsafe { std::slice::from_raw_parts_mut(data, b.bytes as usize / 4) }
            };
            (b.channels as usize, samples)
        })
    }

    /// The frames every buffer that has samples can take.
    pub(crate) fn frames(&mut self) -> usize {
        self.each()
            .filter(|(channels, samples)| *channels > 0 && !samples.is_empty())
            .map(|(channels, samples)| samples.len() / channels)
            .min()
            .unwrap_or(0)
    }

    pub(crate) fn silence(&mut self) {
        self.each().for_each(|(_, samples)| samples.fill(0.0));
    }
}

/// One cycle's input buffers.
pub(crate) struct Input<'a> {
    buffers: &'a [RawBuffer],
}

impl<'a> Input<'a> {
    /// # Safety
    /// For `'a`, every buffer's `data` is null, or points to `bytes` readable bytes that nothing writes.
    pub(crate) unsafe fn new(buffers: &'a [RawBuffer]) -> Input<'a> {
        Input { buffers }
    }

    /// Each buffer's channel count and samples. A null or misaligned buffer has none.
    pub(crate) fn each(&self) -> impl Iterator<Item = (usize, &'a [f32])> {
        self.buffers.iter().map(|b| {
            let data = b.data.cast_const().cast::<f32>();
            let samples: &'a [f32] = if data.is_null() || !data.is_aligned() {
                &[]
            } else {
                // SAFETY: `new`'s contract.
                unsafe { std::slice::from_raw_parts(data, b.bytes as usize / 4) }
            };
            (b.channels as usize, samples)
        })
    }

    /// The frames of the cycle: those of its longest buffer, since a buffer without data still took time.
    pub(crate) fn frames(&self) -> usize {
        self.buffers
            .iter()
            .filter(|b| b.channels > 0)
            .map(|b| b.bytes as usize / 4 / b.channels as usize)
            .max()
            .unwrap_or(0)
    }
}

/// When a cycle's audio is, as the device gives it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Stamp {
    /// The device's sample position.
    pub sample_time: Option<f64>,
    /// The host clock's ticks at that position.
    pub host_ticks: Option<u64>,
}

/// One IO cycle of a device.
pub(crate) struct Cycle<'a> {
    pub input: Input<'a>,
    pub input_time: Stamp,
    pub output: Output<'a>,
    pub output_time: Stamp,
}

/// The body of an IO callback. It runs on the device's IO thread.
pub(crate) trait Handler: Send + Sync {
    fn io(&self, cycle: &mut Cycle<'_>);
}

/// The HAL, as far as this backend uses it. Control threads only.
pub(crate) trait Hal: Send {
    fn devices(&mut self) -> Result<Vec<DeviceId>, HalError>;
    fn default_device(&mut self, dir: Direction) -> Result<DeviceId, HalError>;
    fn uid(&mut self, dev: DeviceId) -> Result<String, HalError>;
    fn name(&mut self, dev: DeviceId) -> Result<String, HalError>;
    /// The transport type's four-character code.
    fn transport_type(&mut self, dev: DeviceId) -> Result<u32, HalError>;
    /// The terminal type's four-character code of the device's first stream in this direction (0: unknown).
    fn terminal_type(&mut self, dev: DeviceId, dir: Direction) -> Result<u32, HalError>;
    /// The current data source's four-character code in this direction; `None` when the device has none.
    fn data_source(&mut self, dev: DeviceId, dir: Direction) -> Result<Option<u32>, HalError>;
    /// Whether some process runs IO on the device now (this one included).
    fn running_somewhere(&mut self, dev: DeviceId) -> Result<bool, HalError>;
    /// The channels of each buffer in this direction.
    fn layout(&mut self, dev: DeviceId, dir: Direction) -> Result<Vec<u32>, HalError>;
    /// Whether every stream in this direction uses native packed 32-bit float samples.
    fn is_f32(&mut self, dev: DeviceId, dir: Direction) -> Result<bool, HalError>;
    /// A channel's own name in a direction, counted from 1 (empty: the device has none).
    fn channel_name(
        &mut self,
        dev: DeviceId,
        dir: Direction,
        channel: u32,
    ) -> Result<String, HalError>;
    fn nominal_sample_rate(&mut self, dev: DeviceId) -> Result<f64, HalError>;
    /// The (minimum, maximum) ranges of the nominal rates the device supports, in Hz.
    fn available_nominal_sample_rates(
        &mut self,
        dev: DeviceId,
    ) -> Result<Vec<(f64, f64)>, HalError>;
    /// The one device write.
    fn set_nominal_sample_rate(&mut self, dev: DeviceId, hz: f64) -> Result<(), HalError>;
    fn buffer_frame_size(&mut self, dev: DeviceId) -> Result<u32, HalError>;
    fn latency(&mut self, dev: DeviceId, dir: Direction) -> Result<Latency, HalError>;
    /// Devices with the same value, other than 0, share a clock.
    fn clock_domain(&mut self, dev: DeviceId) -> Result<u32, HalError>;
    /// The user's answer so far. It shows nothing and asks nothing.
    fn microphone_access(&mut self) -> Result<MicrophoneAccess, HalError>;
    /// The process holding the device exclusively; -1 for none.
    fn hog_mode_owner(&mut self, dev: DeviceId) -> Result<i32, HalError>;
    fn is_alive(&mut self, dev: DeviceId) -> Result<bool, HalError>;
    fn create_io_proc(
        &mut self,
        dev: DeviceId,
        handler: Arc<dyn Handler>,
    ) -> Result<IoProcId, HalError>;
    /// The device's streams in this direction.
    fn streams(&mut self, dev: DeviceId, dir: Direction) -> Result<Vec<u32>, HalError>;
    /// Tells the device that this callback uses none of its `count` streams in this direction. Until told, a device runs
    /// them all, and running an input makes the system ask for the microphone.
    fn switch_off(
        &mut self,
        dev: DeviceId,
        id: IoProcId,
        dir: Direction,
        count: usize,
    ) -> Result<(), HalError>;
    fn start(&mut self, dev: DeviceId, id: IoProcId) -> Result<(), HalError>;
    fn stop(&mut self, dev: DeviceId, id: IoProcId) -> Result<(), HalError>;
    /// Once this returns `Ok`, the handler is not running and is never called again. On an error it is kept alive.
    fn destroy_io_proc(&mut self, dev: DeviceId, id: IoProcId) -> Result<(), HalError>;
    /// Starts counting `dev`'s notices into `count`. The returned id removes it.
    fn add_listener(
        &mut self,
        dev: DeviceId,
        notice: Notice,
        count: Arc<AtomicU64>,
    ) -> Result<ListenerId, HalError>;
    fn remove_listener(&mut self, dev: DeviceId, id: ListenerId) -> Result<(), HalError>;
}

/// The names of output channels 1..=total of `dev`, in channel order. A channel the device does not name is
/// `Output <n>`, with its own number.
pub(crate) fn channel_names(
    hal: &mut dyn Hal,
    dev: DeviceId,
    dir: Direction,
    total: u32,
) -> Result<Vec<String>, HalError> {
    let word = if dir == Direction::Input {
        "Input"
    } else {
        "Output"
    };
    (1..=total)
        .map(|n| {
            let name = hal.channel_name(dev, dir, n)?;
            Ok(if name.is_empty() {
                format!("{word} {n}")
            } else {
                name
            })
        })
        .collect()
}

/// Switches off what `dev` has in the direction a stream does not use. It comes before every start, because running an
/// input can make the system ask for the microphone. Returns those streams, and whether they are off; a stream starts
/// either way, since silence would be worse than a question.
pub(crate) fn use_only(
    hal: &mut dyn Hal,
    dev: DeviceId,
    id: IoProcId,
    direction: Direction,
) -> (Vec<u32>, bool) {
    let unused = other(direction);
    let Ok(streams) = hal.streams(dev, unused) else {
        return (Vec::new(), false);
    };
    let off = streams.is_empty() || hal.switch_off(dev, id, unused, streams.len()).is_ok();
    (streams, off)
}

/// The direction a stream does not use.
pub(crate) fn other(direction: Direction) -> Direction {
    if direction == Direction::Input {
        Direction::Output
    } else {
        Direction::Input
    }
}
