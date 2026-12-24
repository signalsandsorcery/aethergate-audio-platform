//! A WASAPI input backend for [`aethergate`]: capture streams on Windows, on the stream's own thread.
//!
//! - **Input only.** An output open is [`aethergate::OpenError::Unsupported`]; `aethergate-cpal` plays output.
//! - **Shared mode, event-driven.** The stream gets what the Windows audio engine runs the endpoint at (its mix
//!   format): a `Require` of another rate, channel count or period is refused, a `Prefer` is granted as the endpoint's
//!   value and said in [`aethergate::Granted::fallback`]. Nothing is resampled here. Exclusive mode is not offered yet.
//! - **Samples** are converted to interleaved f32 on the capture thread (32-bit float, 16, 24 and 32-bit integer
//!   formats), into a buffer made before the first packet.
//! - **An input says what it lost.** WASAPI's own discontinuity flag counts
//!   [`aethergate::Counters::input_discontinuities`]; [`aethergate::IoTime::lost_frames`] is the gap in the device
//!   position. When WASAPI flags a packet's timestamps as unreliable, no gap is computed and the time carries
//!   [`aethergate::LOST_ESTIMATED`]. A packet flagged silent is delivered as zeros.
//! - **A broken stream ends or is opened again**, as [`aethergate::OnChange`] says. A client invalidated while its
//!   endpoint is gone from the list, any other client error, or no packet for a second (five before the first, as
//!   some wireless devices are slow to start) is a lost endpoint, [`aethergate::Event::Lost`]. A client invalidated
//!   while its endpoint is still listed is a format change, [`aethergate::Event::ResetRequest`]. An
//!   [`aethergate::OnChange::Recreate`] stream is opened again on the capture thread itself, outside the capture
//!   loop, by the sequence every backend shares; one on the system default follows the default, which its own
//!   watch looks at every half second. The privacy setting is read again at every open.
//! - **A held stream captures nothing.** After a lost default under [`aethergate::AfterLoss::Hold`] the stream is
//!   open on the new default and not started: that microphone is not captured until
//!   [`aethergate::Stream::release_hold`].
//! - **The microphone privacy setting is read first, and nothing is ever asked.** When Windows denies this app the
//!   microphone, an input open is [`aethergate::OpenError::Denied`] and no capture is started; an access refusal from
//!   the device itself is the same. Windows never prompts a desktop app, so the app points its user at the privacy
//!   settings. `WasapiHost::microphone_access` gives the current answer.
//! - **The device watch** lists the endpoints every half second and posts `Added`, `Removed` and `DefaultChanged`.
//!
//! Every Windows call is in one module (`sys`), the only unsafe code in the crate. The rest is portable and tested on a
//! simulated device; `WasapiHost`, the real one, exists on Windows only.
#![deny(missing_docs)]
#![deny(unsafe_code)]
#![deny(clippy::print_stdout, clippy::print_stderr)]
#![cfg_attr(not(windows), allow(dead_code))]

mod api;
mod capture;
mod convert;
mod host;
mod plan;
#[cfg(windows)]
#[allow(unsafe_code)]
mod sys;
#[cfg(test)]
mod tests;

/// Whether Windows lets this app use the microphone, as its privacy settings have it now. Reading it shows nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicrophoneAccess {
    /// Nothing in the settings denies it.
    Allowed,
    /// A setting denies it: the device, all apps, desktop apps, or a policy.
    Denied,
}

/// The WASAPI capture host.
#[cfg(windows)]
pub struct WasapiHost(host::HostOf<sys::Com>);

#[cfg(windows)]
impl WasapiHost {
    /// A host. Nothing is opened until a stream is.
    pub fn new() -> WasapiHost {
        WasapiHost(host::HostOf::new(sys::Com))
    }

    /// Whether this app may use the microphone now. It shows nothing and asks nothing; an input opens only when this
    /// is [`MicrophoneAccess::Allowed`].
    pub fn microphone_access(&self) -> MicrophoneAccess {
        self.0.microphone_access()
    }
}

#[cfg(windows)]
impl Default for WasapiHost {
    fn default() -> WasapiHost {
        WasapiHost::new()
    }
}

#[cfg(windows)]
impl aethergate::Host for WasapiHost {
    fn name(&self) -> &str {
        self.0.name()
    }
    fn devices(&self) -> Result<Vec<aethergate::DeviceInfo>, aethergate::HostError> {
        self.0.devices()
    }
    fn watch(
        &self,
        sink: aethergate::EventSink,
    ) -> Result<aethergate::Watch, aethergate::HostError> {
        self.0.watch(sink)
    }
    fn open(
        &self,
        req: &aethergate::OpenRequest,
        process: Box<dyn aethergate::Process>,
    ) -> Result<aethergate::Stream, aethergate::OpenError> {
        self.0.open(req, process)
    }
    fn current(
        &self,
        device: &aethergate::DeviceChoice,
        direction: aethergate::Direction,
    ) -> Result<aethergate::DeviceSettings, aethergate::HostError> {
        self.0.current(device, direction)
    }
}
