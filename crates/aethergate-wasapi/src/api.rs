//! What the backend needs from WASAPI, as two traits, so that the whole backend runs on a simulated device in tests.
//! [`crate::sys`] implements them over COM on Windows; nothing else in the crate touches the OS.

use std::fmt;

use aethergate::{Terminal, Transport};

use crate::MicrophoneAccess;

/// A capture endpoint as the device list has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    /// The endpoint's id string (stable across restarts).
    pub id: String,
    /// Its friendly name.
    pub name: String,
    /// How it is attached, where the OS says.
    pub transport: Transport,
    /// What it is, from its form factor.
    pub terminal: Terminal,
}

/// A sample layout the shared engine can hand a capture client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    /// 32-bit float.
    F32,
    /// 16-bit integer.
    I16,
    /// 24-bit integer in 3 bytes.
    I24Packed,
    /// 24 valid bits in a 32-bit container (the high bits).
    I24In32,
    /// 32-bit integer.
    I32,
}

impl Format {
    /// Bytes per sample.
    pub(crate) fn bytes(self) -> usize {
        match self {
            Format::I16 => 2,
            Format::I24Packed => 3,
            Format::F32 | Format::I24In32 | Format::I32 => 4,
        }
    }

    /// The grant's name for it.
    pub(crate) fn sample_format(self) -> aethergate::SampleFormat {
        match self {
            Format::F32 => aethergate::SampleFormat::F32,
            Format::I16 => aethergate::SampleFormat::I16,
            Format::I24Packed => aethergate::SampleFormat::I24Packed,
            Format::I24In32 => aethergate::SampleFormat::I24In32,
            Format::I32 => aethergate::SampleFormat::I32,
        }
    }
}

/// What the shared engine runs an endpoint at (its mix format) and how often it wakes a client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
    /// Frames per second.
    pub rate: u32,
    /// Interleaved channels.
    pub channels: u16,
    /// The sample layout.
    pub format: Format,
    /// The engine's default period, in frames at `rate`.
    pub period_frames: u32,
}

/// A WASAPI call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ApiError {
    /// The endpoint went away or was disabled (`AUDCLNT_E_DEVICE_INVALIDATED`).
    Invalidated,
    /// The OS refused access (`E_ACCESSDENIED`: the microphone privacy setting).
    Denied,
    /// Another client holds the endpoint exclusively (`AUDCLNT_E_DEVICE_IN_USE`).
    Busy,
    /// No endpoint has that id.
    NotFound,
    /// The mix format is one this backend cannot read.
    UnknownFormat,
    /// Any other failure: the call and its HRESULT.
    Failed {
        /// The call.
        call: &'static str,
        /// Its HRESULT.
        code: i32,
    },
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Invalidated => f.write_str("the endpoint is gone"),
            ApiError::Denied => f.write_str("access denied"),
            ApiError::Busy => f.write_str("the endpoint is held exclusively"),
            ApiError::NotFound => f.write_str("no such endpoint"),
            ApiError::UnknownFormat => f.write_str("a mix format this backend cannot read"),
            ApiError::Failed { call, code } => {
                write!(f, "{call} failed with 0x{:08x}", *code as u32)
            }
        }
    }
}

impl ApiError {
    /// The HRESULT, for the typed errors' `code`.
    pub(crate) fn code(&self) -> i64 {
        match self {
            ApiError::Failed { code, .. } => i64::from(*code),
            _ => 0,
        }
    }
}

/// `AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY`: the engine dropped data before this packet.
pub(crate) const FLAG_DISCONTINUITY: u32 = 0x1;
/// `AUDCLNT_BUFFERFLAGS_SILENT`: treat the packet as silence, whatever its bytes.
pub(crate) const FLAG_SILENT: u32 = 0x2;
/// `AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR`: the packet's positions are not reliable.
pub(crate) const FLAG_TIMESTAMP_ERROR: u32 = 0x4;

/// One captured packet, borrowed from the engine's buffer until [`Capture::release`].
pub(crate) struct Packet<'a> {
    /// `frames × channels` samples in the stream's [`Format`], little-endian, possibly unaligned.
    pub data: &'a [u8],
    /// Its frames.
    pub frames: u32,
    /// The `FLAG_*` bits.
    pub flags: u32,
    /// The device position of its first frame, in frames.
    pub device_position: u64,
    /// The performance counter at its first frame, in 100 ns units.
    pub qpc_100ns: u64,
    /// How long ago that was when the packet was read, in 100 ns units.
    pub age_100ns: u64,
}

/// Whether the endpoint signalled before the wait's timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Woke {
    /// Data may be ready.
    Signalled,
    /// The timeout passed.
    TimedOut,
}

/// An initialized, event-driven, shared-mode capture client. Created, used and dropped on the stream's own thread.
pub(crate) trait Capture {
    /// The engine's buffer, in frames: no packet is larger.
    fn buffer_frames(&self) -> u32;
    /// Start capturing.
    fn start(&mut self) -> Result<(), ApiError>;
    /// Stop capturing (the position is kept; a later start continues it).
    fn stop(&mut self) -> Result<(), ApiError>;
    /// Wait for the endpoint's event, at most `timeout_ms`.
    fn wait(&mut self, timeout_ms: u32) -> Result<Woke, ApiError>;
    /// The next packet, or `None` when none is ready.
    fn next(&mut self) -> Result<Option<Packet<'_>>, ApiError>;
    /// Give back the packet `next` returned.
    fn release(&mut self, frames: u32) -> Result<(), ApiError>;
}

/// The device side of WASAPI: the capture endpoints, their shapes, the privacy setting, and opening a client.
pub(crate) trait Api: Send + Sync + 'static {
    /// A capture client.
    type Capture: Capture;
    /// The active capture endpoints.
    fn endpoints(&self) -> Result<Vec<Endpoint>, ApiError>;
    /// The default capture endpoint's id, if there is one.
    fn default_endpoint(&self) -> Result<Option<String>, ApiError>;
    /// What the shared engine runs the endpoint at.
    fn shape(&self, id: &str) -> Result<Shape, ApiError>;
    /// The microphone privacy setting, read without asking anything.
    fn microphone_access(&self) -> MicrophoneAccess;
    /// Open a client on `id` at `shape` with an engine buffer of `buffer_frames`. Called on the thread that will use it.
    fn open(&self, id: &str, shape: &Shape, buffer_frames: u32) -> Result<Self::Capture, ApiError>;
}
