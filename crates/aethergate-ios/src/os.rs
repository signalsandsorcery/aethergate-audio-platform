//! What the host needs from iOS, as a trait, so that the control logic runs on a simulated iOS in tests on any machine.

use crate::recreate::Notices;

/// An iOS call failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OsError {
    pub call: &'static str,
    pub code: i64,
}

/// What a unit runs with, read back after it was initialised.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UnitGrant {
    /// The rate it asks its callback for.
    pub rate: f64,
    /// The rate of its device side. A different one means that the unit resamples.
    pub device_rate: f64,
    pub max_frames: u32,
    /// Interleaved stereo f32, exactly as asked.
    pub format_kept: bool,
}

/// One output unit. The value is the OS's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Unit(pub usize);

/// Called by the control owner only, one call at a time, never from the audio thread.
pub(crate) trait Os: Send {
    /// Playback category, microphone off, session active.
    fn activate(&mut self) -> Result<(), OsError>;
    fn deactivate(&mut self) -> Result<(), OsError>;
    /// Ask for a session rate.
    fn prefer_rate(&mut self, rate: f64) -> Result<(), OsError>;
    fn rate(&mut self) -> f64;
    fn buffer_seconds(&mut self) -> f64;
    fn latency_seconds(&mut self) -> f64;
    fn create(&mut self) -> Result<Unit, OsError>;
    /// Output only, stereo f32 at `rate`, slices of up to `max_frames`, the callback on `token`; then initialise.
    /// On an error the unit exists still, not initialised.
    fn initialize(
        &mut self,
        unit: Unit,
        rate: f64,
        max_frames: u32,
        token: usize,
    ) -> Result<UnitGrant, OsError>;
    fn start(&mut self, unit: Unit) -> Result<(), OsError>;
    fn stop(&mut self, unit: Unit) -> Result<(), OsError>;
    fn uninitialize(&mut self, unit: Unit) -> Result<(), OsError>;
    fn dispose(&mut self, unit: Unit) -> Result<(), OsError>;
    /// From now on every interruption, route change and media services reset of the session is posted to `notices`,
    /// on the thread the OS reports it on. Returns what [`Os::unobserve`] takes.
    fn observe(&mut self, notices: Notices) -> u64;
    fn unobserve(&mut self, observer: u64);
}
