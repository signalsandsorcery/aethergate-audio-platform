//! `aethergate-ios`: iOS `RemoteIO` AudioUnit + `AVAudioSession` backend for [`aethergate`].
//!
//! - **Output only, stereo, at the session's own rate.** The unit is refused if it would resample. The rate changes only when
//!   the request says [`aethergate::Configure::MayConfigure`] and no other stream is open.
//! - **Playback category, microphone off** ([`SessionCategory::Playback`]): sound ignores the Silent switch, and goes on with
//!   the screen locked if the app declares `UIBackgroundModes: ["audio"]`. Calls then carry up to 4096 frames, so
//!   [`aethergate::Granted::max_frames_per_call`] is above the period.
//! - **The session is shared by the whole app.** It is active while a stream is open. One lock serialises every control call, and the
//!   audio thread never takes it.
//! - **A close waits for the callbacks inside.** If a unit cannot be removed, or a callback does not leave, the stream's memory is
//!   kept for the life of the process instead of freed ([`diagnostics`]).
//! - **An open stream follows the session** ([`recreate`]): an interruption pauses and resumes the same unit, Play ends an
//!   interruption the OS left standing, and a route change or a media services reset is a loss or a change of the grant.
//! - **Not yet:** [`Host::watch`] (there is one device, the session's route), choosing the buffer size, input.
//!
//! The control logic is tested on a simulated iOS on any machine. On iOS it has run in the simulator only (`probes/`), never on
//! a device: the simulator shows no real interruption, no suspended app and no route at another rate. Off iOS, every open is
//! refused.
#![deny(missing_docs)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::print_stderr, clippy::print_stdout)]
#![cfg_attr(not(target_os = "ios"), allow(dead_code))]

mod control;
mod os;
pub mod recreate;
mod slot;
#[cfg(target_os = "ios")]
mod sys;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use aethergate::{
    DeviceChoice, DeviceId, DeviceInfo, DeviceSettings, Direction, EventSink, Host, HostError,
    OpenError, OpenRequest, Process, Stream, Watch,
};

use control::Control;
#[cfg(feature = "tap")]
pub use slot::{CallbackCounts, Tap, TapCall};

/// The state of the callback slots, for diagnosis.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Diagnostics {
    /// Slots in use, the quarantined ones included.
    pub slots_in_use: usize,
    /// Streams whose teardown could not be confirmed. Each keeps its slot and memory for the life of the process.
    pub quarantined: u64,
    /// Callbacks that arrived after their stream was gone. They were given silence.
    pub stale_callbacks: u64,
}

/// Reads [`Diagnostics`].
pub fn diagnostics() -> Diagnostics {
    Diagnostics {
        slots_in_use: slot::in_use(),
        quarantined: slot::quarantined(),
        stale_callbacks: slot::stale(),
    }
}

/// `AVAudioSession` category requested by [`IosHost`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionCategory {
    /// Background-capable media playback (`AVAudioSessionCategoryPlayback`).
    #[default]
    Playback,
    /// Simultaneous playback and microphone capture (`AVAudioSessionCategoryPlayAndRecord`).
    PlayAndRecord,
}

/// Configuration for [`IosHost`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IosAudioConfig {
    /// `AVAudioSession` category.
    pub category: SessionCategory,
}

/// iOS `RemoteIO` [`Host`] implementation.
#[derive(Clone)]
pub struct IosHost {
    config: IosAudioConfig,
    /// `None` off iOS.
    control: Option<Arc<Control>>,
}

impl Default for IosHost {
    fn default() -> Self {
        Self::new(IosAudioConfig::default())
    }
}

impl std::fmt::Debug for IosHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IosHost")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The app has one session, so it has one control owner.
#[cfg(target_os = "ios")]
fn shared_control() -> Option<Arc<Control>> {
    static CONTROL: std::sync::OnceLock<Arc<Control>> = std::sync::OnceLock::new();
    let control = CONTROL.get_or_init(|| Arc::new(Control::new(Box::new(sys::Ios))));
    Some(control.clone())
}
#[cfg(not(target_os = "ios"))]
fn shared_control() -> Option<Arc<Control>> {
    None
}

impl IosHost {
    /// Creates an `IosHost` with the given `AVAudioSession` configuration.
    pub fn new(config: IosAudioConfig) -> Self {
        Self {
            config,
            control: shared_control(),
        }
    }

    /// Configured `AVAudioSession` category.
    pub fn category(&self) -> SessionCategory {
        self.config.category
    }

    /// Streams opened from now on report each finished buffer to `tap`, and play silence.
    #[cfg(feature = "tap")]
    pub fn set_tap(&self, tap: Option<Arc<dyn Tap>>) {
        if let Some(c) = &self.control {
            c.set_tap(tap);
        }
    }

    /// The callback counts of the stream closed last, `None` if its teardown could not be confirmed.
    #[cfg(feature = "tap")]
    pub fn last_counts(&self) -> Option<CallbackCounts> {
        self.control.as_ref().and_then(|c| c.last_counts())
    }
}

impl Host for IosHost {
    fn name(&self) -> &str {
        "remoteio"
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        if self.control.is_none() {
            return Ok(Vec::new());
        }
        let id = DeviceId(control::DEVICE.into());
        let mut device = DeviceInfo::new(id, "iOS Audio Session", vec![Direction::Output]);
        device.output_channels = Some(slot::CHANNELS as u16);
        device.is_default = true;
        device.default_for = vec![Direction::Output];
        Ok(vec![device])
    }

    fn watch(&self, _sink: EventSink) -> Result<Watch, HostError> {
        Err(HostError::Unsupported {
            what: "iOS interruption and route events".into(),
        })
    }

    fn current(
        &self,
        device: &DeviceChoice,
        direction: Direction,
    ) -> Result<DeviceSettings, HostError> {
        match device {
            DeviceChoice::Id(id) if id.0 != control::DEVICE => return Err(HostError::NoSuchDevice),
            _ => {}
        }
        match &self.control {
            Some(c) if direction == Direction::Output => c.current(),
            _ => Err(HostError::Unsupported {
                what: "these settings: output on iOS only".into(),
            }),
        }
    }

    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let Some(control) = &self.control else {
            return Err(OpenError::Unsupported {
                what: "iOS RemoteIO is only available on iOS".into(),
            });
        };
        if self.config.category != SessionCategory::Playback {
            return Err(OpenError::Unsupported {
                what: "a category other than playback: this backend keeps the microphone off"
                    .into(),
            });
        }
        control.open(req, process)
    }
}
