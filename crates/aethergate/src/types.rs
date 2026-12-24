//! The portable values: devices, what an open asks for and what it is granted, the callback's buffers and times,
//! the latency report, the events a host posts, and the driver-shaped facts (buffer sizes, clock sources) a backend
//! may or may not have.

/// An opaque, stable device id: a CoreAudio UID, a WASAPI endpoint id, an ALSA PCM name, a PipeWire node name.
/// Meaningful only with the [`crate::Host`] that produced it; how an app stores a choice is the app's format.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId(pub String);

/// Which way audio flows on a device or a stream. Duplex is two streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Direction {
    /// To the device.
    Output,
    /// From the device.
    Input,
}

/// How a device is attached, as a hint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Transport {
    /// Built into the machine.
    BuiltIn,
    /// USB.
    Usb,
    /// Bluetooth.
    Bluetooth,
    /// A virtual device: a sound server's endpoint, a loopback, a null sink.
    Virtual,
    /// Not known.
    Unknown,
}

/// What a device's sound comes out of or goes into, as a hint: tells a built-in speaker from the headphone jack.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Terminal {
    /// A loudspeaker, built in or not.
    Speaker,
    /// Headphones or a headset.
    Headphones,
    /// A line-level connection.
    Line,
    /// A digital connection (S/PDIF, HDMI, DisplayPort).
    Digital,
    /// A microphone.
    Microphone,
    /// Not known: the backend cannot tell.
    Unknown,
}

/// One device, as a host enumerates it. Platform-only facts live in a backend's own extension, never here.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceInfo {
    /// The device's id.
    pub id: DeviceId,
    /// Its display name.
    pub name: String,
    /// The directions it offers.
    pub directions: Vec<Direction>,
    /// Output channels, when known.
    pub output_channels: Option<u16>,
    /// Input channels, when known.
    pub input_channels: Option<u16>,
    /// The rates it offers, when known (empty: not known).
    pub rates: Vec<u32>,
    /// The host's default device (for at least one direction).
    pub is_default: bool,
    /// The directions it is the host's default device for (empty: none, or not known per direction).
    pub default_for: Vec<Direction>,
    /// How it is attached.
    pub transport: Transport,
    /// What its sound comes out of or goes into, for its first direction.
    pub terminal: Terminal,
    /// Whether another process runs audio on it now. `None`: the backend cannot tell. It never says which process.
    pub in_use_elsewhere: Option<bool>,
}

impl DeviceInfo {
    /// A device with these id, name and directions; every other field unknown.
    pub fn new(id: DeviceId, name: impl Into<String>, directions: Vec<Direction>) -> DeviceInfo {
        DeviceInfo {
            id,
            name: name.into(),
            directions,
            output_channels: None,
            input_channels: None,
            rates: Vec::new(),
            is_default: false,
            default_for: Vec::new(),
            transport: Transport::Unknown,
            terminal: Terminal::Unknown,
            in_use_elsewhere: None,
        }
    }
}

/// An open's wish for one setting. The same rules hold in every backend:
/// - `Any`: the device's own value (for the period, at least the floor: [`crate::floor_period_frames`]).
/// - `Prefer(v)`: `v` where the device allows it, otherwise the nearest value it allows (for the period, a wish below
///   the floor becomes the floor period), never a refusal; [`Granted`] shows what was given.
/// - `AtMost(v)`: the device's own value when it is at most `v`; above `v` the open is refused, as for `Require`
///   (channels: the device's first `v` channels when it has more). For a period, a graph built for `v` frames can then
///   run in calls of `v` frames or fewer.
/// - `Require(v)`: exactly `v`, or the open is refused and nothing stays open: [`crate::OpenError::Unsupported`], or
///   [`crate::OpenError::BelowFloor`] for a period under [`crate::FLOOR_PERIOD_NS`]. Under [`Configure::ReadOnly`] a
///   required rate other than the one the device runs at is refused too (meeting it would change a shared setting).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Want<T> {
    /// Whatever the device gives.
    Any,
    /// This, if the device allows it; what was granted is visible in [`Granted`].
    Prefer(T),
    /// This, or the open is refused ([`crate::OpenError::Unsupported`]) and nothing stays open.
    Require(T),
    /// The device's own value when it is at most this; above it, refused as for `Require`.
    AtMost(T),
}

/// Which device an open asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeviceChoice {
    /// The host's default for the direction.
    Default,
    /// This device.
    Id(DeviceId),
}

/// Shared or exclusive access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Beside other clients (a sound server, the OS mixer).
    Shared,
    /// The device alone; refused with [`crate::OpenError::Busy`] while another client holds it.
    Exclusive,
    /// Exclusive when it proves stable, else shared, with the reason in [`Granted::fallback`].
    Auto,
}

/// Whether the open may change a device-wide setting other clients share (its sample rate, a sound server's quantum).
/// `ReadOnly` (the default) adapts to the device: a `Prefer` it would have to reconfigure for falls back to the
/// device's value, and a `Require` it would have to reconfigure for is refused. `MayConfigure` lets the open set it,
/// and other clients then see the change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Configure {
    /// Never: the device is read and adapted to. The default.
    ReadOnly,
    /// It may set the device's rate or a server's quantum, which other clients then see.
    MayConfigure,
}

/// The realtime class the stream's thread is promoted to, where the backend owns the thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThreadClass {
    /// The audio deadline class (SCHED_FIFO, MMCSS "Pro Audio", a time-constraint thread).
    Realtime,
    /// No promotion.
    Normal,
}

/// What a stream does when its grant breaks while the device can still be reached ([`OpenRequest::on_change`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnChange {
    /// The stream stops: every later call is silence, [`crate::Stream::ended_by`] says why, and the app reopens with
    /// a new [`crate::Process`]. The default.
    #[default]
    Stop,
    /// The stream is opened again behind the same [`crate::Stream`] and the same [`crate::Process`]: `prepare` runs
    /// again with the new grant and [`Event::Regranted`] is posted. It covers a new rate, period or channel count, a
    /// driver's reset request, and, for [`DeviceChoice::Default`], a lost device (recreated on the new default, then
    /// as `after_lost_default` says). A lost device chosen by id, a new grant the request refuses (a `Require` the new
    /// device cannot meet, a rate `Configure::ReadOnly` cannot set) or a `prepare` that panics ends the stream as
    /// [`OnChange::Stop`] does, with the original event: never a silent downgrade.
    ///
    /// A stream opened on [`DeviceChoice::Default`] also follows the system default when it moves while the old
    /// device is still there (headphones plugged in, a choice in the system's sound settings): it is opened on the
    /// new default and plays on, never held. A stream on a device chosen by id stays on it, and so does every
    /// [`OnChange::Stop`] stream.
    Recreate {
        /// What follows a lost default device.
        after_lost_default: AfterLoss,
    },
}

impl OnChange {
    /// [`OnChange::Recreate`] that holds after a lost default device ([`AfterLoss::Hold`]).
    pub fn recreate() -> OnChange {
        OnChange::Recreate {
            after_lost_default: AfterLoss::Hold,
        }
    }
}

/// What a recreated stream does after its default device was lost ([`OnChange::Recreate`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AfterLoss {
    /// The stream is granted and prepared on the new default but makes no sound: no `process` call until the app
    /// calls [`crate::Stream::release_hold`]. Taking headphones off must not start the speaker. The default.
    #[default]
    Hold,
    /// The stream plays on the new default at once (a desktop player).
    Continue,
}

/// What an open asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct OpenRequest {
    /// The device.
    pub device: DeviceChoice,
    /// The direction.
    pub direction: Direction,
    /// The sample rate.
    pub rate: Want<u32>,
    /// The period, in frames.
    pub period_frames: Want<u32>,
    /// The channel count.
    pub channels: Want<u16>,
    /// Shared or exclusive.
    pub mode: Mode,
    /// Whether device-wide settings may change.
    pub configure: Configure,
    /// The thread class to promote to.
    pub role: ThreadClass,
    /// What happens when the grant breaks while the device can still be reached.
    pub on_change: OnChange,
}

impl OpenRequest {
    /// The default device in `direction`: anything granted, shared, read-only, realtime.
    pub fn new(direction: Direction) -> OpenRequest {
        OpenRequest {
            device: DeviceChoice::Default,
            direction,
            rate: Want::Any,
            period_frames: Want::Any,
            channels: Want::Any,
            mode: Mode::Shared,
            configure: Configure::ReadOnly,
            role: ThreadClass::Realtime,
            on_change: OnChange::Stop,
        }
    }
}

/// The device-side sample format (information only: the callback is always f32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SampleFormat {
    /// 32-bit float.
    F32,
    /// 32-bit integer.
    I32,
    /// 24-bit integer in 3 bytes.
    I24Packed,
    /// 24-bit integer in a 32-bit container.
    I24In32,
    /// 16-bit integer.
    I16,
}

/// The thread class a stream's thread actually got, and how.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoleReport {
    /// Realtime, granted by the named mechanism ("SCHED_FIFO", "rtkit", "MMCSS", "the OS's own thread").
    Realtime {
        /// The mechanism.
        by: String,
    },
    /// The audio server owns and schedules this thread (a JACK server's process thread): the stream does not change
    /// its class, and the server's own realtime setting applies.
    Host {
        /// The server.
        by: String,
    },
    /// Not realtime: denied or not asked, with the reason. The stream runs, degraded and visible.
    Degraded {
        /// Why.
        reason: String,
    },
    /// Not known yet: the stream's thread has not made its first call, where its class is settled. Never a guess at
    /// what the class will be. An [`Event::Changed`] with [`Change::Role`] follows, once, when it is known.
    Pending,
}

/// An opaque token other realtime threads can use to join the device's realtime group (an IO workgroup), where the
/// OS has one. It carries no OS type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtJoinToken(pub Vec<u8>);

/// The latency report: its components, never one blended number. A term the API doesn't report is `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LatencyReport {
    /// Measured: frames written minus the device clock's position, as a call begins (the audio queued between callback
    /// and device). Where there is one, from the callback to the speaker is this and [`Self::output_device_frames`].
    /// A device can hold far more than one period: several on Windows.
    ///
    /// A backend whose device time already lies at the speaker counts the device's own latency in here and leaves
    /// [`Self::output_device_frames`] empty, so that the sum of the two is right either way. `aethergate-cpal` does so on
    /// macOS.
    ///
    /// It can be measured only while the stream runs, so it is not in the grant of the open
    /// ([`crate::Stream::granted`]): [`crate::Stream::grant`] has it once it has settled, within a second, and it does
    /// not change again until a regrant.
    pub output_queue_frames: Option<u32>,
    /// Reported by the device: the time from a block's device position ([`IoTime::device_frame`]) to the speaker, which
    /// no host can measure. It does not include the safety offset.
    pub output_device_frames: Option<u32>,
    /// Reported by the device: how far ahead of its position it wants audio delivered (its safety offset). From the
    /// callback to the speaker is this, [`Self::buffer_frames`] and [`Self::output_device_frames`] together, where
    /// [`Self::output_queue_frames`] is not measured.
    pub output_safety_frames: Option<u32>,
    /// The period the callback renders ahead.
    pub buffer_frames: Option<u32>,
    /// Reported by the device for input (input has no measured latency): from the sound reaching the device to the
    /// sample in the callback. It does not include the safety offset.
    pub input_device_frames: Option<u32>,
    /// Reported by the device for input: its safety offset, beside [`Self::input_device_frames`].
    pub input_safety_frames: Option<u32>,
}

/// What a device runs at now, read without opening it ([`crate::Host::current`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceSettings {
    /// The sample rate.
    pub rate: u32,
    /// The period, in frames, that a plain open would be granted.
    pub period_frames: u32,
    /// The channels, in the direction asked about.
    pub channels: u16,
    /// The latency report, as an open would be granted it (`buffer_frames` the period). Empty from a backend that
    /// reports it only at open.
    pub latency: LatencyReport,
    /// Its clock domain ([`Granted::clock_domain`]), when known without opening.
    pub clock_domain: Option<u32>,
    /// Whether its input and output run in one IO cycle ([`Granted::shared_cycle`]), when known without opening.
    pub shared_cycle: Option<bool>,
    /// Whether a sound server stands between a stream and the device ([`Granted::server_mediated`]), when known
    /// without opening.
    pub server_mediated: Option<bool>,
}

impl DeviceSettings {
    /// These settings.
    pub fn new(rate: u32, period_frames: u32, channels: u16) -> DeviceSettings {
        DeviceSettings {
            rate,
            period_frames,
            channels,
            latency: LatencyReport::default(),
            clock_domain: None,
            shared_cycle: None,
            server_mediated: None,
        }
    }
}

/// What an open was granted.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Granted {
    /// The device opened.
    pub device: DeviceId,
    /// The direction.
    pub direction: Direction,
    /// The sample rate.
    pub rate: u32,
    /// The period, in frames.
    pub period_frames: u32,
    /// The most frames one [`crate::Process::process`] call carries.
    pub max_frames_per_call: u32,
    /// The channel count the callback sees.
    pub channels: u16,
    /// The device-side format.
    pub format: SampleFormat,
    /// The mode granted.
    pub mode: Mode,
    /// What the stream could not have: why an [`Mode::Auto`] open fell back to shared, or why a device's unused inputs
    /// are still on.
    pub fallback: Option<String>,
    /// The thread class the stream's thread got.
    pub role: RoleReport,
    /// A token for joining the device's realtime group, where the OS has one.
    pub rt_join: Option<RtJoinToken>,
    /// The latency report at open.
    pub latency: LatencyReport,
    /// `Some(true)` when a sound server stands between the stream and the device and may resample, so `rate` is the
    /// server's, not necessarily the device's; `Some(false)` for direct access; `None` when not known.
    pub server_mediated: Option<bool>,
    /// Streams with the same value run on one hardware clock and do not drift apart. `None` when not known.
    pub clock_domain: Option<u32>,
    /// On an input stream: each call's [`IoTime::host_ns`] is when the device captured its first frame, on the host's
    /// monotonic clock, as the device reports it (for a call the device gives no time for, when the call began).
    /// `false`: the backend cannot say, and `host_ns` may be when the call began.
    pub capture_time: bool,
    /// Calls carry [`IoTime::device_ns`], when their first frame is at the device (all but a call the device gives no
    /// time for). `false`: it is always `None`.
    pub device_time: bool,
    /// `Some(true)` when an input and an output stream on this one device are called in the same IO cycle, on the
    /// device's one IO thread, one after the other, so they share one rate, one period and one time budget; `None`
    /// when not known (separate streams, each with its own cycle).
    pub shared_cycle: Option<bool>,
    /// 0 at open, one more at each regrant of a stream opened with [`OnChange::Recreate`].
    pub generation: u32,
}

impl Granted {
    /// A grant of these values, for a backend to fill in: `max_frames_per_call` = the period, shared mode, a degraded
    /// role until the backend promotes its thread, no realtime-join token, an empty latency report, and
    /// `server_mediated` unknown.
    pub fn new(
        device: DeviceId,
        direction: Direction,
        rate: u32,
        period_frames: u32,
        channels: u16,
        format: SampleFormat,
    ) -> Granted {
        Granted {
            device,
            direction,
            rate,
            period_frames,
            max_frames_per_call: period_frames,
            channels,
            format,
            mode: Mode::Shared,
            fallback: None,
            role: RoleReport::Degraded {
                reason: "not promoted".into(),
            },
            rt_join: None,
            latency: LatencyReport::default(),
            server_mediated: None,
            clock_domain: None,
            capture_time: false,
            device_time: false,
            shared_cycle: None,
            generation: 0,
        }
    }
}

/// `IoTime::flags`: the device's clock jumped (an xrun recovery, a dropout) before this call.
pub const DISCONTINUITY: u32 = 1 << 0;
/// `IoTime::flags`: the device's clock restarted.
pub const CLOCK_RESET: u32 = 1 << 1;
/// `IoTime::flags`: [`IoTime::lost_frames`] is an estimate, not the device's own count.
pub const LOST_ESTIMATED: u32 = 1 << 2;

/// When a callback's audio is: the device's own frame counter and a monotonic time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct IoTime {
    /// The device's sample counter at the call's first frame.
    pub device_frame: u64,
    /// A monotonic time, in nanoseconds: on an input stream, when the call's first frame was captured, where the device
    /// says; otherwise when the call began.
    pub host_ns: u64,
    /// When the call's first frame is at the device, in nanoseconds of the host's monotonic clock
    /// (`runecraft_rt::clock`), where the device or its driver says: on an output stream, when it will be played; on an
    /// input stream, when it was captured. `None`: not reported, and `host_ns` is the nearest there is.
    ///
    /// CoreAudio's time leaves the device's own latency out ([`Granted::latency`]). Other systems may count some of it
    /// in, so compare times of one device, not of two.
    ///
    /// It can lie several periods after the call, and the distance is not the same for every call: the first calls of an
    /// output fill the device's buffer, and each waits longer than the one before; after that it wanders by about a
    /// millisecond. So take each call's own time, or the settled wait ([`LatencyReport::output_queue_frames`]), never the
    /// first call's distance and never one period.
    ///
    /// On Windows, cpal's time for an output is the sound that is waiting in the stream's buffer plus the latency that
    /// the system names for the stream. Many drivers name 0, so what the driver and the converter add themselves is not
    /// in it. Only a recording of the output through a cable or a microphone shows that part.
    pub device_ns: Option<u64>,
    /// Input frames lost since the previous call.
    pub lost_frames: u64,
    /// [`DISCONTINUITY`], [`CLOCK_RESET`] and [`LOST_ESTIMATED`].
    pub flags: u32,
}

impl IoTime {
    /// A call's time: the device's sample counter at its first frame, a monotonic time in nanoseconds, and its flags.
    pub fn new(device_frame: u64, host_ns: u64, flags: u32) -> IoTime {
        IoTime {
            device_frame,
            host_ns,
            device_ns: None,
            lost_frames: 0,
            flags,
        }
    }

    /// The same time, with the moment the first frame is at the device ([`IoTime::device_ns`]).
    pub fn at_device(mut self, ns: Option<u64>) -> IoTime {
        self.device_ns = ns;
        self
    }

    /// The same time, after `frames` lost input frames.
    pub fn after_losing(mut self, frames: u64) -> IoTime {
        self.lost_frames = frames;
        self
    }
}

/// One callback's buffers: interleaved f32, `frames × channels`. The backend owns the device layout.
#[derive(Debug)]
#[non_exhaustive]
pub struct Io<'a> {
    /// Frames in this call (at most [`Granted::max_frames_per_call`]).
    pub frames: usize,
    /// The channel count.
    pub channels: usize,
    /// The interleaved output to fill (empty on an input stream).
    pub output: &'a mut [f32],
    /// The interleaved input (empty on an output stream).
    pub input: &'a [f32],
    /// The call's time.
    pub time: IoTime,
}

/// The buffer sizes a device or driver allows (ASIO-shaped, so a driver that dictates sizes needs no API change).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BufferSizes {
    /// A range, stepped by `granularity` frames (0: any size in range), with the driver's preferred size.
    Range {
        /// The smallest.
        min: u32,
        /// The largest.
        max: u32,
        /// The driver's preferred size.
        preferred: u32,
        /// The step (0: any size in range).
        granularity: u32,
    },
    /// Exactly these sizes.
    List(Vec<u32>),
}

/// One clock source of a device (internal, word clock, S/PDIF, ...).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClockSource {
    /// The source's index on the device.
    pub index: u32,
    /// Its name.
    pub name: String,
    /// Whether it is the selected source.
    pub selected: bool,
}

impl ClockSource {
    /// A clock source: its index on the device, its name, whether it is selected.
    pub fn new(index: u32, name: impl Into<String>, selected: bool) -> ClockSource {
        ClockSource {
            index,
            name: name.into(),
            selected,
        }
    }
}

/// What changed, in a [`Event::Changed`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Change {
    /// The rate.
    Rate(u32),
    /// The period or buffer size.
    Period(u32),
    /// The channel count.
    Channels(u16),
    /// The clock source or its lock.
    Clock,
    /// The class of the stream's thread, settled after a grant that said [`RoleReport::Pending`]. It reports;
    /// nothing broke, and [`crate::Stream::grant`] says the same from now on.
    Role(RoleReport),
    /// Something else, named.
    Other(String),
}

/// Why the OS paused a stream without breaking its grant, in an [`Event::Interrupted`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Interruption {
    /// Another session took the audio (a phone call, another app with priority).
    Session,
    /// The system suspended audio (sleep, the app sent to the background).
    Suspended,
    /// Something else, named.
    Other(String),
}

/// What a host posts to a watcher, from its notifier thread or a stream's thread (never blocking it).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A device appeared.
    Added(DeviceId),
    /// A device went away.
    Removed(DeviceId),
    /// The default device changed.
    DefaultChanged {
        /// For which direction.
        direction: Direction,
    },
    /// A device's setting changed; an open stream on it stopped if its grant broke.
    Changed {
        /// The device.
        id: DeviceId,
        /// What changed.
        what: Change,
    },
    /// The driver asks the host to reset (reopen) its streams (ASIO's reset request).
    ResetRequest(DeviceId),
    /// An open device is gone; its stream stopped.
    Lost(DeviceId),
    /// The OS paused an open stream without breaking its grant: [`crate::Process::process`] is not called and the
    /// device clock does not advance until [`Event::Resumed`]. Nothing is stopped or reopened.
    Interrupted {
        /// The device.
        id: DeviceId,
        /// Why.
        why: Interruption,
    },
    /// An interrupted stream runs again, on the same grant.
    Resumed(DeviceId),
    /// A stream opened with [`OnChange::Recreate`] was opened again behind the same [`crate::Stream`]: `prepare` has
    /// returned with `granted`. Posted, not awaited: a call on the new grant may come before the app reads this.
    Regranted {
        /// The device the stream now runs on.
        id: DeviceId,
        /// The new grant (its `generation` is one more than the last).
        granted: Box<Granted>,
        /// The event that broke the old grant (a [`Event::Changed`], [`Event::Lost`] or [`Event::ResetRequest`]), or
        /// the [`Event::DefaultChanged`] the stream followed.
        cause: Box<Event>,
    },
}
