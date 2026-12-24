//! `aethergate`: the audio device layer's portable surface.
//!
//! - [`Host`], [`Process`] and [`Stream`]: a backend's devices, the app's callback, an open stream.
//! - The values: [`DeviceInfo`], [`OpenRequest`] (each setting a [`Want`]), [`Granted`], [`Io`] and [`IoTime`],
//!   [`LatencyReport`] (its components, never one blended number), [`Event`], [`Counters`].
//! - Driver-shaped facts, so a driver that dictates them (ASIO) drops in with no API change: [`BufferSizes`],
//!   [`ClockSource`], [`Host::open_control_panel`], [`Event::ResetRequest`], and [`OpenError::Busy`] for a second
//!   open of a one-driver-per-process backend. A backend that lacks one answers `Unsupported`, never a stub.
//! - [`runner::Runner`]: the callback contract, written once for every backend (split calls, the realtime scopes,
//!   panic poisoning, stop on a broken grant, `late`).
//! - [`FakeHost`] and [`Offline`]: headless devices for tests and renders on every OS.
//! - [`contract`]: the checks every backend's tests run against its own host.
//! - [`align`]: for an app that records over what it plays, the input frame that was captured as an output frame was
//!   heard, and the input laid down with silence where frames are missing.
//!
//! - [`Event::Interrupted`] / [`Event::Resumed`]: the OS pausing a stream without breaking its grant (a phone call,
//!   another session, a suspend), modelled before the surface freezes.
//! - [`OnChange::Recreate`]: opt in, and a broken grant on a device that can still be reached (a new rate, a lost
//!   default device) opens the stream again behind the same [`Stream`] and [`Process`]
//!   ([`runner::recreate_or_break`], [`Event::Regranted`], [`Stream::grant`]). Such a stream on the system default
//!   also follows it when it moves. [`OnChange::Stop`], the default, ends the stream as before.
//!
//! No OS code and no unsafe code: the OS backends are their own crates (the default is one over cpal; a native
//! CoreAudio one stays an option on macOS), each implementing [`Host`].
#![deny(missing_docs)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![forbid(unsafe_code)]

pub mod align;
pub mod contract;
mod error;
mod fake;
mod host;
mod rate;
pub mod runner;
mod types;

pub use error::{HostError, OpenError};
pub use fake::{FakeDriver, FakeHost, Offline, Script};
pub use host::{CounterValues, Counters, EventSink, Host, Process, Stream, Watch};
pub use rate::{MeasuredRate, RateMeter, drift_ppm};
pub use types::*;

/// The shortest period an open accepts: 666,666 ns (32 frames at 48 kHz). A shorter one is
/// [`OpenError::BelowFloor`].
pub const FLOOR_PERIOD_NS: u64 = 666_666;

/// The shortest period, in frames, at `rate` that is not below [`FLOOR_PERIOD_NS`] (where a `Prefer` below the floor
/// lands). At least 1.
pub fn floor_period_frames(rate: u32) -> u32 {
    let frames = (FLOOR_PERIOD_NS * u64::from(rate)).div_ceil(1_000_000_000);
    u32::try_from(frames).unwrap_or(u32::MAX).max(1)
}

/// Whether `period` frames at `rate` is below [`FLOOR_PERIOD_NS`] (a zero period or rate is).
pub fn below_floor(period: u32, rate: u32) -> bool {
    rate == 0
        || period == 0
        || u64::from(period) * 1_000_000_000 / u64::from(rate) < FLOOR_PERIOD_NS
}
