//! The traits a backend implements and an app calls, the stream handle, the event channel and the counters.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use crate::{
    BufferSizes, ClockSource, DeviceChoice, DeviceId, DeviceInfo, DeviceSettings, Direction, Event,
    Granted, HostError, Io, OpenError, OpenRequest,
};

/// The app's audio callback. `prepare` runs on the opening thread and may allocate; `process` runs on the stream's
/// realtime thread and must not allocate, lock or make a syscall, and must return within the period.
pub trait Process: Send + 'static {
    /// Before the first call, with what was granted. On a stream opened with [`crate::OnChange::Recreate`], again
    /// after each regrant, on the thread that recreates the stream, with the new grant (its rate, period and channels
    /// may all differ). Never while `process` runs: no call is in flight from the old grant, and none starts on the
    /// new one before this returns.
    fn prepare(&mut self, granted: &Granted);
    /// One callback.
    fn process(&mut self, io: &mut Io<'_>);
}

/// One backend's device host.
pub trait Host {
    /// The backend's name ("fake", "alsa", "pipewire", "coreaudio", "wasapi").
    fn name(&self) -> &str;
    /// The devices now.
    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError>;
    /// Post device events to `sink` until the returned [`Watch`] is dropped.
    fn watch(&self, sink: EventSink) -> Result<Watch, HostError>;
    /// Open a stream. On `Err` nothing stays open.
    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError>;
    /// What a device runs at now, without opening it. A stream opened later can still find it changed.
    fn current(
        &self,
        device: &DeviceChoice,
        direction: Direction,
    ) -> Result<DeviceSettings, HostError> {
        let _ = (device, direction);
        Err(HostError::Unsupported {
            what: "reading a device's current settings".into(),
        })
    }
    /// The names of a device's channels in one direction, in order. A channel the backend cannot name is
    /// `Output <n>` or `Input <n>`, counted from 1.
    fn channel_names(&self, id: &DeviceId, direction: Direction) -> Result<Vec<String>, HostError> {
        let devices = self.devices()?;
        let dev = devices
            .iter()
            .find(|d| &d.id == id)
            .ok_or(HostError::NoSuchDevice)?;
        let (count, word) = match direction {
            Direction::Input => (dev.input_channels, "Input"),
            _ => (dev.output_channels, "Output"),
        };
        Ok((1..=count.unwrap_or(0))
            .map(|n| format!("{word} {n}"))
            .collect())
    }
    /// The buffer sizes a device allows (a driver that dictates them, as ASIO does).
    fn buffer_sizes(&self, id: &DeviceId) -> Result<BufferSizes, HostError> {
        let _ = id;
        Err(HostError::Unsupported {
            what: "buffer-size negotiation".into(),
        })
    }
    /// A device's clock sources.
    fn clock_sources(&self, id: &DeviceId) -> Result<Vec<ClockSource>, HostError> {
        let _ = id;
        Err(HostError::Unsupported {
            what: "clock sources".into(),
        })
    }
    /// Open the driver's own control panel.
    fn open_control_panel(&self, id: &DeviceId) -> Result<(), HostError> {
        let _ = id;
        Err(HostError::Unsupported {
            what: "a driver control panel".into(),
        })
    }
}

/// The sending side of a watcher's bounded channel. A post never blocks: on a full channel the sticky resync flag is
/// set instead, which [`EventSink::take_resync`] reads and clears (the watcher then re-enumerates), so nothing is lost
/// silently.
///
/// **Not realtime-safe.** A post may wake the receiving thread (a futex), and an [`Event`] can own a heap string (its
/// [`DeviceId`]), so it is made only from a host's notifier thread, a stream's error thread or a control thread,
/// never from inside [`Process::process`] or a backend's callback. A backend that learns of a change on its callback
/// thread flags it there (an atomic) and posts from elsewhere.
#[derive(Clone, Debug)]
pub struct EventSink {
    tx: mpsc::SyncSender<Event>,
    resync: Arc<AtomicBool>,
}

impl EventSink {
    /// A bounded channel of `capacity` events: the sink and the receiver.
    ///
    /// # Panics
    /// When `capacity` is 0: such a channel is a rendezvous, where every post would find it "full" and only set the
    /// resync flag.
    pub fn channel(capacity: usize) -> (EventSink, mpsc::Receiver<Event>) {
        assert!(
            capacity > 0,
            "an event channel needs room for at least one event"
        );
        let (tx, rx) = mpsc::sync_channel(capacity);
        (
            EventSink {
                tx,
                resync: Arc::new(AtomicBool::new(false)),
            },
            rx,
        )
    }

    /// Post without blocking. False when the channel was full (the resync flag is then set) or closed.
    pub fn post(&self, e: Event) -> bool {
        match self.tx.try_send(e) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                self.resync.store(true, Ordering::Release);
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }

    /// Whether events were dropped since the last call (and clear it).
    pub fn take_resync(&self) -> bool {
        self.resync.swap(false, Ordering::AcqRel)
    }
}

/// A running device watch: the host posts [`Event`]s about its devices (hot-plug, default changes, a device's
/// settings) to the watch's [`EventSink`] from its notifier thread until this is dropped; dropping it stops the
/// notifier. Events about an open stream (its loss, an interruption) go to the sink the stream's host had when it was
/// opened.
pub struct Watch {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl Watch {
    /// A watch whose drop runs `stop`.
    pub fn new(stop: impl FnOnce() + Send + 'static) -> Watch {
        Watch {
            stop: Some(Box::new(stop)),
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            s();
        }
    }
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Watch")
    }
}

/// A stream's counters: atomics, readable by control at any time.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Counters {
    /// Callback calls (wakes).
    pub callbacks: AtomicU64,
    /// Frames delivered.
    pub frames: AtomicU64,
    /// The device ran dry (the backend's authoritative underrun signal).
    pub starved: AtomicU64,
    /// Calls that started more than 2 periods after the previous one.
    pub late: AtomicU64,
    /// Wakes where the frames written were at or behind the device's position.
    pub behind_clock: AtomicU64,
    /// Input discontinuities (overruns, stamp jumps).
    pub input_discontinuities: AtomicU64,
    /// How many frames of exact silence the input has ended with so far: 0 as soon as any sample is not zero. A
    /// microphone always has some noise, so a long run means that no sound is arriving.
    pub input_silent_frames: AtomicU64,
    /// Panics caught in `process`.
    pub panics: AtomicU64,
    /// Priming calls.
    pub primes: AtomicU64,
    /// Calls split because the device delivered more than `max_frames_per_call`.
    pub splits: AtomicU64,
    /// Times the realtime thread was found no longer realtime (a demotion).
    pub role_lost: AtomicU64,
    /// Times a stream opened with [`crate::OnChange::Recreate`] was granted again and prepared.
    pub regrants: AtomicU64,
    /// Opens discarded during a recreate because a newer change arrived first (each led to one more open, within the
    /// bound).
    pub recreates_coalesced: AtomicU64,
}

/// A plain copy of a stream's [`Counters`], read at one moment ([`Counters::read`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CounterValues {
    /// See [`Counters::callbacks`].
    pub callbacks: u64,
    /// See [`Counters::frames`].
    pub frames: u64,
    /// See [`Counters::starved`].
    pub starved: u64,
    /// See [`Counters::late`].
    pub late: u64,
    /// See [`Counters::behind_clock`].
    pub behind_clock: u64,
    /// See [`Counters::input_discontinuities`].
    pub input_discontinuities: u64,
    /// See [`Counters::input_silent_frames`].
    pub input_silent_frames: u64,
    /// See [`Counters::panics`].
    pub panics: u64,
    /// See [`Counters::primes`].
    pub primes: u64,
    /// See [`Counters::splits`].
    pub splits: u64,
    /// See [`Counters::role_lost`].
    pub role_lost: u64,
    /// See [`Counters::regrants`].
    pub regrants: u64,
    /// See [`Counters::recreates_coalesced`].
    pub recreates_coalesced: u64,
}

impl Counters {
    /// Every counter's value now (each read on its own, `Relaxed`: a consistent set is not promised).
    pub fn read(&self) -> CounterValues {
        CounterValues {
            callbacks: self.callbacks.load(Ordering::Relaxed),
            frames: self.frames.load(Ordering::Relaxed),
            starved: self.starved.load(Ordering::Relaxed),
            late: self.late.load(Ordering::Relaxed),
            behind_clock: self.behind_clock.load(Ordering::Relaxed),
            input_discontinuities: self.input_discontinuities.load(Ordering::Relaxed),
            input_silent_frames: self.input_silent_frames.load(Ordering::Relaxed),
            // Acquire, with the runner's Release: a reader that sees the count sees the poisoned flag too.
            panics: self.panics.load(Ordering::Acquire),
            primes: self.primes.load(Ordering::Relaxed),
            splits: self.splits.load(Ordering::Relaxed),
            role_lost: self.role_lost.load(Ordering::Relaxed),
            regrants: self.regrants.load(Ordering::Relaxed),
            recreates_coalesced: self.recreates_coalesced.load(Ordering::Relaxed),
        }
    }
}

impl Counters {
    /// Add 1 to a counter (Relaxed: counters are read for reports, not for synchronisation).
    pub fn bump(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

/// How a backend pauses (true) and resumes (false) its stream.
type Pause = Box<dyn Fn(bool) -> Result<(), HostError> + Send>;

/// An open stream. [`Stream::close`] (or the drop) returns only once no call is in flight and none can start, and
/// only then is the [`Process`] dropped. Close is infallible.
pub struct Stream {
    granted: Granted,
    counters: Arc<Counters>,
    stopped: Arc<AtomicBool>,
    poisoned: Arc<AtomicBool>,
    interrupted: Option<Arc<AtomicBool>>,
    ended: Option<Arc<Mutex<Option<Event>>>>,
    current: Option<Arc<Mutex<Granted>>>,
    held: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
    queue: Option<Arc<AtomicU32>>,
    pause: Option<Pause>,
    close: Option<Box<dyn FnOnce() + Send>>,
}

impl Stream {
    /// A stream: what was granted, its shared state, and the backend's close (which must stop the thread and drop
    /// the process).
    pub fn new(
        granted: Granted,
        counters: Arc<Counters>,
        stopped: Arc<AtomicBool>,
        poisoned: Arc<AtomicBool>,
        close: impl FnOnce() + Send + 'static,
    ) -> Stream {
        Stream {
            granted,
            counters,
            stopped,
            poisoned,
            interrupted: None,
            ended: None,
            current: None,
            held: None,
            queue: None,
            pause: None,
            close: Some(Box::new(close)),
        }
    }

    /// Let the stream pause: `pause(true)` stops the device's calls and `pause(false)` starts them again. Each is called
    /// from a control thread, in any order and more than once.
    pub fn pausing(
        mut self,
        pause: impl Fn(bool) -> Result<(), HostError> + Send + 'static,
    ) -> Stream {
        self.pause = Some(Box::new(pause));
        self
    }

    /// Stop calling [`Process::process`] and let the device rest, keeping the grant. A call already running when this
    /// returns may still finish; no other starts before [`Stream::resume`]. Pausing a paused stream does nothing.
    ///
    /// On an error the stream plays on: [`HostError::Unsupported`] from a backend that cannot pause.
    pub fn pause(&self) -> Result<(), HostError> {
        self.set_paused(true)
    }

    /// Start the calls of a paused stream again. The device's clock may have moved meanwhile. On an error the stream
    /// stays paused.
    pub fn resume(&self) -> Result<(), HostError> {
        self.set_paused(false)
    }

    fn set_paused(&self, paused: bool) -> Result<(), HostError> {
        match &self.pause {
            Some(pause) => pause(paused),
            None => Err(HostError::Unsupported {
                what: "pausing".into(),
            }),
        }
    }

    /// Report the stream's interruption state through [`Stream::is_interrupted`] (the runner's
    /// [`crate::runner::Runner::interrupted`] flag).
    pub fn watching_interruption(mut self, flag: Arc<AtomicBool>) -> Stream {
        self.interrupted = Some(flag);
        self
    }

    /// Whether the OS has the stream paused now (between [`crate::Event::Interrupted`] and [`crate::Event::Resumed`]);
    /// false for a backend that reports no interruptions.
    pub fn is_interrupted(&self) -> bool {
        self.interrupted
            .as_ref()
            .is_some_and(|f| f.load(Ordering::Acquire))
    }

    /// What was granted at open. A stream opened with [`crate::OnChange::Recreate`] may run on a newer grant since:
    /// [`Stream::grant`].
    pub fn granted(&self) -> &Granted {
        &self.granted
    }

    /// Report the stream's current grant through [`Stream::grant`] (the runner's
    /// [`crate::runner::Runner::current`] slot), and its hold through [`Stream::is_held`] and
    /// [`Stream::release_hold`] (the runner's [`crate::runner::Runner::held`] flags).
    pub fn regranting(
        mut self,
        current: Arc<Mutex<Granted>>,
        held: (Arc<AtomicBool>, Arc<AtomicBool>),
    ) -> Stream {
        self.current = Some(current);
        self.held = Some(held);
        self
    }

    /// Report how many frames wait between the callback and the device through [`Stream::grant`]
    /// ([`crate::LatencyReport::output_queue_frames`]). The callback writes `frames` once it knows; 0 is not known yet, or
    /// not any more after a regrant.
    pub fn measuring_queue(mut self, frames: Arc<AtomicU32>) -> Stream {
        self.queue = Some(frames);
        self
    }

    /// The grant the stream runs on now: the opening grant, or the last regrant's ([`crate::Event::Regranted`]), with
    /// what was measured since ([`crate::LatencyReport::output_queue_frames`]).
    pub fn grant(&self) -> Granted {
        let mut now = match &self.current {
            Some(c) => c.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            None => self.granted.clone(),
        };
        if let Some(frames) = self.queue.as_ref().map(|q| q.load(Ordering::Acquire))
            && frames > 0
        {
            now.latency.output_queue_frames = Some(frames);
        }
        now
    }

    /// The stream was recreated on a new default device after its device was lost, under [`crate::AfterLoss::Hold`]:
    /// it is granted and prepared but `process` is not called until [`Stream::release_hold`].
    pub fn is_held(&self) -> bool {
        self.held
            .as_ref()
            .is_some_and(|(h, _)| h.load(Ordering::Acquire))
    }

    /// End a hold ([`Stream::is_held`]): calls reach `process` again from the next wake. The gap is not counted
    /// `late`. Nothing happens on a stream that is not held.
    pub fn release_hold(&self) {
        if let Some((held, rested)) = &self.held
            && held.load(Ordering::Acquire)
        {
            // Rested first, so the first call after the hold is not counted late.
            rested.store(true, Ordering::Release);
            held.store(false, Ordering::Release);
        }
    }

    /// The counters.
    pub fn counters(&self) -> &Counters {
        &self.counters
    }

    /// The stream stopped itself after a break of its grant (a lost device, a changed rate): `process` is no longer
    /// entered. The app decides whether to reopen.
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    /// Report why the grant broke through [`Stream::ended_by`] (the runner's [`crate::runner::Runner::ended`] slot).
    pub fn reporting_end(mut self, ended: Arc<Mutex<Option<Event>>>) -> Stream {
        self.ended = Some(ended);
        self
    }

    /// Why the stream stopped: the event that broke its grant ([`Event::Lost`], [`Event::Changed`]...), recorded
    /// before [`Stream::is_stopped`] turns true, so an app that finds the stream stopped can read the cause at once,
    /// without waiting for the event on its sink. `None` while the grant holds, or from a backend that does not report
    /// it.
    pub fn ended_by(&self) -> Option<Event> {
        let slot = self.ended.as_ref()?;
        slot.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// A panic in `process` poisoned the stream: every call writes silence until it is closed.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(Ordering::Acquire)
    }

    /// Close: returns once no call is in flight, then drops the process.
    pub fn close(mut self) {
        self.close_now();
    }

    fn close_now(&mut self) {
        if let Some(c) = self.close.take() {
            c();
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.close_now();
    }
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stream")
            .field("granted", &self.granted)
            .finish_non_exhaustive()
    }
}
