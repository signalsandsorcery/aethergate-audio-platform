//! A CoreAudio backend for [`aethergate`]: output and input streams on macOS, called on the device's own IO thread.
//!
//! - **The device is read and adapted to.** The stream takes the device's own buffer size. Its sample rate changes only
//!   when the request says [`aethergate::Configure::MayConfigure`] and the device offers the rate; other apps then see
//!   the change, and it stays after the stream closes.
//! - **Shared access only.** Another process holding the device exclusively gives [`aethergate::OpenError::Busy`].
//! - **A device that is lost, or changed by someone else, stops the stream** and posts an event within about a tenth of
//!   a second, and the app decides whether to reopen. With [`aethergate::OnChange::Recreate`] the stream is opened again
//!   instead, behind the same [`aethergate::Stream`], and one on the system's default device follows it. A held stream's
//!   device, output or input, is not started before [`aethergate::Stream::release_hold`], and then within about a tenth
//!   of a second.
//! - **Headphones that are pulled out do not start the speakers** under [`aethergate::AfterLoss::Hold`], whether they
//!   leave the list or lose the default first: when the default moves, the stream plays on where it is for 0.2 s, to see
//!   whether its device goes. Where a Mac's headphone socket and its speaker are one device, the pulled plug counts as a loss
//!   for such a stream: it is silent from the system's notice on. Every other stream plays on from the speaker.
//! - **A rate is not fought over.** A stream opened again writes the rate it prefers at most once in two seconds. If another
//!   app changes it again in that time, the stream takes the device's rate and says so in
//!   [`aethergate::Granted::fallback`]; one that requires its rate ends.
//! - **[`aethergate::Counters::starved`]** counts the device's processor overloads, which any app on the device can cause.
//! - **An input opens only when the user has already allowed the microphone.** Otherwise the open is refused, with
//!   [`aethergate::OpenError::PermissionNeeded`] or [`aethergate::OpenError::Denied`]. This crate never shows the system's
//!   question; the app does. Nothing is ever written to an input device.
//! - **An input says what it lost:** [`aethergate::IoTime::lost_frames`] is the device's own count. One that stops being
//!   called is lost after a second; the first call after a start may take thirty.
//! - **Not yet:** choosing the buffer size, workgroups, a lock for each device. While a device that died does not come back
//!   from being stopped, every other call into the same host waits for it, and so does closing its stream. The stream
//!   itself has ended as lost by then.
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
mod stream;
#[cfg(target_os = "macos")]
mod sys;
#[cfg(test)]
mod tests;

#[cfg(any(target_os = "macos", test, feature = "simulator"))]
pub use hal::MicrophoneAccess;
#[cfg(any(target_os = "macos", test, feature = "simulator"))]
pub use host::CoreAudioHost;
