//! A CoreAudio backend for [`aethergate`]: output and input streams on macOS, called on the device's own IO thread.
//!
//! - **The device is read and adapted to.** The stream takes the device's own buffer size. Its sample rate changes only
//!   when the request says [`aethergate::Configure::MayConfigure`] and the device offers the rate; other apps then see
//!   the change, and it stays after the stream closes.
//! - **Shared access only.** Another process holding the device exclusively gives [`aethergate::OpenError::Busy`].
//! - **A device that is lost, or changed by someone else, stops the stream** and posts an event within about a tenth of
//!   a second. The app decides whether to reopen, also if it asked for [`aethergate::OnChange::Recreate`]: this crate
//!   does not recreate streams yet.
//! - **[`aethergate::Counters::starved`]** counts the device's processor overloads, which any app on the device can cause.
//! - **An input opens only when the user has already allowed the microphone.** Otherwise the open is refused, with
//!   [`aethergate::OpenError::PermissionNeeded`] or [`aethergate::OpenError::Denied`]. This crate never shows the system's
//!   question; the app does. Nothing is ever written to an input device.
//! - **An input says what it lost:** [`aethergate::IoTime::lost_frames`] is the device's own count. One that stops being
//!   called is lost after a second.
//! - **Not yet:** recreating a stream, choosing the buffer size, workgroups.
//!
//! The logic is portable and tested on a simulated device. `CoreAudioHost::new`, the real one, exists on macOS only.
//! With the `simulator` feature (off by default, for tests only), its `simulator` module scripts devices behind
//! `CoreAudioHost::simulated` on any platform, so an app's tests run this crate's own stream code without hardware.
#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

mod callback;
mod hal;
mod host;
#[cfg(any(test, feature = "simulator"))]
pub mod simulator;
#[cfg(target_os = "macos")]
mod sys;
#[cfg(test)]
mod tests;

#[cfg(any(target_os = "macos", test, feature = "simulator"))]
pub use hal::MicrophoneAccess;
#[cfg(any(target_os = "macos", test, feature = "simulator"))]
pub use host::CoreAudioHost;
