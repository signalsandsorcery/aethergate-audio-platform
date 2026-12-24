//! A stream opened with `OnChange::Recreate` on this backend, against a scripted cpal host with two devices (every
//! OS): the device steps `aethergate::runner::recreate_or_break` takes here. The rule itself is the runner's and is
//! tested there; these tests are about what this backend reports to it and how it stops, opens and starts a device.
//!
//! The scripted host has three modes. In the first ([`World::new`]) the default-device handle stays where it is: a stream
//! opened through it is ended (`StreamInvalidated`) as soon as the default moves; a change of a device's format ends the streams opened on it by
//! id (`DeviceNotAvailable`) and leaves those on the default handle playing (the system's stream routing, measured on
//! a real Windows device); a device whose rate changes ends its streams while it stays listed; an unplugged device
//! ends them and leaves the list.
//!
//! In its second mode ([`World::routed`]) it does what cpal's WASAPI host does: all of this, but the system has moved a stream
//! on the default handle to the new default, where it is heard, a moment before cpal ends it.
//!
//! In its third mode ([`World::moving`]) it does what cpal's CoreAudio host does: the system moves the streams on the
//! default handle to the new default and they play on; a stream opened by id is paused and told when its device's rate
//! changes, and ended when the device goes away; an open writes the rate to the device.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use aethergate::contract::{self, Bench, Expect};
use aethergate::{
    AfterLoss, CLOCK_RESET, Change, Configure, DISCONTINUITY, DeviceChoice, DeviceId, Direction,
    Event, EventSink, Granted, Host, Io, OnChange, OpenRequest, Process, RoleReport, Stream,
    ThreadClass, Want,
};
use aethergate_cpal::CpalHost;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// N1 here too: an allocation inside a call's realtime scope, before, across or after a recreate, aborts the test.
#[global_allocator]
static ALLOC: runecraft_rt::alloc_guard::GuardedAlloc = runecraft_rt::alloc_guard::GuardedAlloc;

type OnError = Box<dyn FnMut(cpal::Error) + Send>;

/// One live scripted stream, as the world sees it.
struct Live {
    /// Where it is heard now.
    device: Arc<Mutex<String>>,
    playing: Arc<AtomicBool>,
    via_default: bool,
    dead: Arc<AtomicBool>,
    on_error: OnError,
}

#[derive(Default)]
struct World {
    /// (id, rate, present)
    devices: Mutex<Vec<(String, u32, bool)>>,
    default: Mutex<String>,
    live: Mutex<Vec<Live>>,
    refuse_opens: AtomicBool,
    opens: AtomicU64,
    /// The system moves the default handle by itself, and an open writes the device's rate.
    moves_itself: AtomicBool,
    /// The system moves the default handle by itself, and a moment later cpal ends the stream.
    routes: AtomicBool,
    /// Every start of a stream opened by id is followed by a notice of a new rate, which is the old one.
    echoes: AtomicBool,
    /// The frames that wait for the device as a call begins, once its buffer is full.
    waiting: AtomicU64,
    /// The devices that sound came out of.
    heard: Mutex<BTreeSet<String>>,
}

impl World {
    fn new() -> Arc<World> {
        let w = World::default();
        *w.devices.lock().unwrap() = vec![("a".into(), 48_000, true), ("b".into(), 48_000, true)];
        *w.default.lock().unwrap() = "a".into();
        Arc::new(w)
    }

    fn moving() -> Arc<World> {
        let w = World::new();
        w.moves_itself.store(true, Ordering::Release);
        w
    }

    fn routed() -> Arc<World> {
        let w = World::new();
        w.routes.store(true, Ordering::Release);
        w
    }

    /// The moment between the system's move of the handle and cpal's end of its stream.
    fn route(&self, to: &str) {
        if self.routes.load(Ordering::Acquire) && !to.is_empty() {
            for l in self.live.lock().unwrap().iter().filter(|l| l.via_default) {
                *l.device.lock().unwrap() = to.into();
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn moves_itself(&self) -> bool {
        self.moves_itself.load(Ordering::Acquire)
    }

    fn was_heard(&self, id: &str) -> bool {
        self.heard.lock().unwrap().contains(id)
    }

    /// cpal's CoreAudio host pauses a stream opened by id, and says so, when its device's rate was set.
    fn rate_notice(&self, id: &str) {
        for l in self.live.lock().unwrap().iter_mut() {
            if !l.via_default && *l.device.lock().unwrap() == id {
                l.playing.store(false, Ordering::Release);
                (l.on_error)(cpal::Error::new(cpal::ErrorKind::StreamInvalidated));
            }
        }
    }

    /// The device leaves the list; the default stays as it is for now.
    fn leave(&self, id: &str) {
        for d in self.devices.lock().unwrap().iter_mut() {
            d.2 &= d.0 != id;
        }
        self.end(cpal::ErrorKind::DeviceNotAvailable, 1, |l| {
            *l.device.lock().unwrap() == id && !(l.via_default && self.moves_itself())
        });
    }

    /// End every live stream `which` picks, with `kind`, the way cpal's stream thread does: it reports and stops.
    fn end(&self, kind: cpal::ErrorKind, times: usize, which: impl Fn(&Live) -> bool) {
        for l in self.live.lock().unwrap().iter_mut().filter(|l| which(l)) {
            l.dead.store(true, Ordering::Release);
            for _ in 0..times {
                (l.on_error)(cpal::Error::new(kind));
            }
        }
    }

    /// The device's rate changes in the system's settings: it stays listed, its streams are invalidated.
    fn set_rate(&self, id: &str, rate: u32) {
        for d in self
            .devices
            .lock()
            .unwrap()
            .iter_mut()
            .filter(|d| d.0 == id)
        {
            d.1 = rate;
        }
        if self.moves_itself() {
            return self.rate_notice(id);
        }
        self.end(cpal::ErrorKind::DeviceNotAvailable, 1, |l| {
            *l.device.lock().unwrap() == id
        });
    }

    /// The device's format changes in the system's settings (its rate stays): the streams opened on it by id are
    /// invalidated; those on the default-device handle play on.
    fn change_format(&self, id: &str) {
        self.end(cpal::ErrorKind::DeviceNotAvailable, 1, |l| {
            *l.device.lock().unwrap() == id && !l.via_default
        });
    }

    /// The system default moves; both devices stay.
    fn move_default(&self, to: &str) {
        *self.default.lock().unwrap() = to.into();
        if self.moves_itself() {
            for l in self.live.lock().unwrap().iter_mut() {
                if l.via_default {
                    *l.device.lock().unwrap() = to.into();
                    (l.on_error)(cpal::Error::new(cpal::ErrorKind::DeviceChanged));
                }
            }
            return;
        }
        self.route(to);
        self.end(cpal::ErrorKind::StreamInvalidated, 1, |l| l.via_default);
    }

    /// The device is pulled out. If it was the default, the other one becomes it.
    fn unplug(&self, id: &str) {
        let mut next = None;
        for d in self.devices.lock().unwrap().iter_mut() {
            if d.0 == id {
                d.2 = false;
            } else if d.2 {
                next = Some(d.0.clone());
            }
        }
        let default = {
            let mut default = self.default.lock().unwrap();
            if *default == id {
                *default = next.unwrap_or_default();
            }
            default.clone()
        };
        self.route(&default);
        self.end(cpal::ErrorKind::DeviceNotAvailable, 1, |l| {
            *l.device.lock().unwrap() == id || l.via_default
        });
    }

    /// The device is pulled out, and the default moves on before the device leaves the list.
    fn unplug_late(&self, id: &str, to: &str, after: Duration) {
        self.move_default(to);
        std::thread::sleep(after);
        self.leave(id);
    }
}

/// The scripted host, and one of its devices (the same type, as cpal's custom host wants one `Clone` type).
#[derive(Clone)]
struct Sim {
    world: Arc<World>,
    id: String,
    via_default: bool,
}

// cpal asks these of a custom host's device.
impl std::fmt::Debug for Sim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Sim({}, via default: {})", self.id, self.via_default)
    }
}
impl std::fmt::Display for Sim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Scripted {}", self.id)
    }
}
impl PartialEq for Sim {
    fn eq(&self, other: &Sim) -> bool {
        self.id == other.id && self.via_default == other.via_default
    }
}
impl Eq for Sim {}
impl std::hash::Hash for Sim {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.id.hash(state);
        self.via_default.hash(state);
    }
}

struct SimStream {
    playing: Arc<AtomicBool>,
    exit: Arc<AtomicBool>,
    dead: Arc<AtomicBool>,
    world: Arc<World>,
    by_id: bool,
    thread: Option<std::thread::JoinHandle<()>>,
}

const SIZES: cpal::SupportedBufferSize = cpal::SupportedBufferSize::Range { min: 64, max: 8192 };

impl HostTrait for Sim {
    type Devices = std::vec::IntoIter<Sim>;
    type Device = Sim;
    fn is_available() -> bool {
        true
    }
    fn devices(&self) -> Result<Self::Devices, cpal::Error> {
        let all: Vec<Sim> = self
            .world
            .devices
            .lock()
            .unwrap()
            .iter()
            .filter(|d| d.2)
            .map(|d| Sim {
                world: self.world.clone(),
                id: d.0.clone(),
                via_default: false,
            })
            .collect();
        Ok(all.into_iter())
    }
    fn default_input_device(&self) -> Option<Sim> {
        None
    }
    fn default_output_device(&self) -> Option<Sim> {
        let id = self.world.default.lock().unwrap().clone();
        (!id.is_empty()).then(|| Sim {
            world: self.world.clone(),
            id,
            via_default: true,
        })
    }
}

impl Sim {
    fn rate(&self) -> Option<u32> {
        self.world
            .devices
            .lock()
            .unwrap()
            .iter()
            .find(|d| d.0 == self.id && d.2)
            .map(|d| d.1)
    }
}

impl DeviceTrait for Sim {
    type SupportedInputConfigs = std::iter::Empty<cpal::SupportedStreamConfigRange>;
    type SupportedOutputConfigs = std::iter::Once<cpal::SupportedStreamConfigRange>;
    type Stream = SimStream;
    fn description(&self) -> Result<cpal::DeviceDescription, cpal::Error> {
        Ok(cpal::DeviceDescriptionBuilder::new(format!("Scripted {}", self.id)).build())
    }
    fn id(&self) -> Result<cpal::DeviceId, cpal::Error> {
        Ok(cpal::DeviceId::new(cpal::HostId::Custom, self.id.clone()))
    }
    fn supported_input_configs(&self) -> Result<Self::SupportedInputConfigs, cpal::Error> {
        Ok(std::iter::empty())
    }
    fn supported_output_configs(&self) -> Result<Self::SupportedOutputConfigs, cpal::Error> {
        Ok(std::iter::once(cpal::SupportedStreamConfigRange::new(
            2,
            44_100,
            96_000,
            SIZES,
            cpal::SampleFormat::F32,
        )))
    }
    fn default_input_config(&self) -> Result<cpal::SupportedStreamConfig, cpal::Error> {
        Err(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig))
    }
    fn default_output_config(&self) -> Result<cpal::SupportedStreamConfig, cpal::Error> {
        let rate = self
            .rate()
            .ok_or(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable))?;
        Ok(cpal::SupportedStreamConfig::new(
            2,
            rate,
            SIZES,
            cpal::SampleFormat::F32,
        ))
    }
    fn build_input_stream_raw<D, E>(
        &self,
        _: cpal::StreamConfig,
        _: cpal::SampleFormat,
        _: D,
        _: E,
        _: Option<Duration>,
    ) -> Result<SimStream, cpal::Error>
    where
        D: FnMut(&cpal::Data, &cpal::InputCallbackInfo) + Send + 'static,
        E: FnMut(cpal::Error) + Send + 'static,
    {
        Err(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig))
    }
    fn build_output_stream_raw<D, E>(
        &self,
        config: cpal::StreamConfig,
        _: cpal::SampleFormat,
        mut call: D,
        on_error: E,
        _: Option<Duration>,
    ) -> Result<SimStream, cpal::Error>
    where
        D: FnMut(&mut cpal::Data, &cpal::OutputCallbackInfo) + Send + 'static,
        E: FnMut(cpal::Error) + Send + 'static,
    {
        let cpal::BufferSize::Fixed(frames) = config.buffer_size else {
            return Err(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig));
        };
        self.world.opens.fetch_add(1, Ordering::SeqCst);
        if self.world.refuse_opens.load(Ordering::Acquire) || self.rate().is_none() {
            return Err(cpal::Error::new(cpal::ErrorKind::DeviceNotAvailable));
        }
        let (playing, exit, dead) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        if self.world.moves_itself() {
            // What cpal does there at every open.
            let mut devices = self.world.devices.lock().unwrap();
            let on = devices.iter_mut().find(|d| d.0 == self.id);
            let written = on.is_some_and(|d| {
                std::mem::replace(&mut d.1, config.sample_rate) != config.sample_rate
            });
            drop(devices);
            if written {
                self.world.rate_notice(&self.id);
            }
        }
        let device = Arc::new(Mutex::new(self.id.clone()));
        self.world.live.lock().unwrap().push(Live {
            device: device.clone(),
            playing: playing.clone(),
            via_default: self.via_default,
            dead: dead.clone(),
            on_error: Box::new(on_error),
        });
        let (plays, ended, died) = (playing.clone(), exit.clone(), dead.clone());
        let world = self.world.clone();
        let period = Duration::from_secs_f64(f64::from(frames) / f64::from(config.sample_rate));
        let thread = std::thread::spawn(move || {
            let mut buffer = vec![0.0f32; frames as usize * 2];
            let zero = cpal::StreamInstant::ZERO;
            let mut calls = 0;
            while !ended.load(Ordering::Acquire) {
                if plays.load(Ordering::Acquire) && !died.load(Ordering::Acquire) {
                    // As measured on Windows: the first calls fill the buffer, and then the wait wanders a little.
                    let full = world.waiting.load(Ordering::Acquire) as f64;
                    let wait = if calls < 4 {
                        full * f64::from(calls) / 4.0
                    } else {
                        (full + [0.0, 9.0, -9.0, 20.0, -20.0][calls as usize % 5]).max(0.0)
                    };
                    calls += 1;
                    let info = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
                        callback: zero,
                        playback: zero
                            + Duration::from_secs_f64(wait / f64::from(config.sample_rate)),
                    });
                    let (data, len) = (buffer.as_mut_ptr().cast(), buffer.len());
                    // SAFETY: `data` points at `len` f32 samples that nothing else uses until the call returns.
                    let mut data =
                        unsafe { cpal::Data::from_parts(data, len, cpal::SampleFormat::F32) };
                    call(&mut data, &info);
                    if buffer.iter().any(|s| *s != 0.0) {
                        let on = device.lock().unwrap().clone();
                        world.heard.lock().unwrap().insert(on);
                    }
                }
                std::thread::sleep(period);
            }
        });
        Ok(SimStream {
            playing,
            exit,
            dead,
            world: self.world.clone(),
            by_id: !self.via_default,
            thread: Some(thread),
        })
    }
}

impl StreamTrait for SimStream {
    fn play(&self) -> Result<(), cpal::Error> {
        self.playing.store(true, Ordering::Release);
        if self.by_id && self.world.echoes.load(Ordering::Acquire) {
            let (world, dead) = (self.world.clone(), self.dead.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                let mut live = world.live.lock().unwrap();
                if let Some(l) = live.iter_mut().find(|l| Arc::ptr_eq(&l.dead, &dead)) {
                    l.playing.store(false, Ordering::Release);
                    (l.on_error)(cpal::Error::new(cpal::ErrorKind::StreamInvalidated));
                }
            });
        }
        Ok(())
    }
    fn pause(&self) -> Result<(), cpal::Error> {
        self.playing.store(false, Ordering::Release);
        Ok(())
    }
    fn now(&self) -> cpal::StreamInstant {
        cpal::StreamInstant::ZERO
    }
    fn buffer_size(&self) -> Result<cpal::FrameCount, cpal::Error> {
        Err(cpal::Error::new(cpal::ErrorKind::UnsupportedOperation))
    }
}

impl Drop for SimStream {
    fn drop(&mut self) {
        self.exit.store(true, Ordering::Release);
        let _ = self.thread.take().map(|t| t.join());
        self.world
            .live
            .lock()
            .unwrap()
            .retain(|l| !Arc::ptr_eq(&l.dead, &self.dead));
    }
}

fn host(world: &Arc<World>) -> CpalHost {
    let (world, moves_itself) = (world.clone(), world.moves_itself());
    let routes = world.routes.load(Ordering::Acquire);
    let host = CpalHost::from_factory(move || {
        cpal::platform::CustomHost::from_host(Sim {
            world: world.clone(),
            id: String::new(),
            via_default: false,
        })
        .into()
    });
    if moves_itself {
        host.default_moves_by_itself()
    } else if routes {
        host.default_moves_by_itself().errors_end_streams()
    } else {
        host
    }
}

/// What the process saw.
#[derive(Default)]
struct Seen {
    calls: AtomicU64,
    /// Each `prepare`: (device, rate, generation).
    prepares: Mutex<Vec<(String, u32, u32)>>,
    /// The flags of the first call after each `prepare`, kept in an atomic (the call allocates nothing).
    first_flags: AtomicU64,
    armed: AtomicBool,
    dropped: AtomicU64,
}

struct Rec(Arc<Seen>);

impl Process for Rec {
    fn prepare(&mut self, g: &Granted) {
        self.0
            .prepares
            .lock()
            .unwrap()
            .push((g.device.0.clone(), g.rate, g.generation));
        self.0.armed.store(true, Ordering::SeqCst);
    }
    fn process(&mut self, io: &mut Io<'_>) {
        if self.0.armed.swap(false, Ordering::SeqCst) {
            self.0
                .first_flags
                .store(u64::from(io.time.flags), Ordering::SeqCst);
        }
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        io.output.fill(0.25);
    }
}

impl Drop for Rec {
    fn drop(&mut self) {
        self.0.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

fn request(device: DeviceChoice, on_change: OnChange) -> OpenRequest {
    let mut r = OpenRequest::new(Direction::Output);
    r.device = device;
    r.on_change = on_change;
    r.role = ThreadClass::Normal;
    r.period_frames = Want::Require(256);
    r
}

fn recreate(after: AfterLoss) -> OnChange {
    OnChange::Recreate {
        after_lost_default: after,
    }
}

struct Opened {
    stream: Stream,
    seen: Arc<Seen>,
    events: mpsc::Receiver<Event>,
    _watch: aethergate::Watch,
}

fn open(world: &Arc<World>, device: DeviceChoice, on_change: OnChange) -> Opened {
    open_with(world, request(device, on_change))
}

fn open_with(world: &Arc<World>, request: OpenRequest) -> Opened {
    let host = host(world);
    let (sink, events) = EventSink::channel(64);
    let watch = host.watch(sink).unwrap();
    let seen = Arc::new(Seen::default());
    let stream = host.open(&request, Box::new(Rec(seen.clone()))).unwrap();
    until("the first calls", || seen.calls.load(Ordering::SeqCst) >= 3);
    Opened {
        stream,
        seen,
        events,
        _watch: watch,
    }
}

fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn id(s: &str) -> DeviceId {
    DeviceId(format!("custom:{s}"))
}

/// The next `Regranted` among the stream's events: (device, rate, generation, cause).
fn regranted(o: &Opened) -> (DeviceId, u32, u32, Event) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match o.events.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::Regranted { id, granted, cause }) => {
                assert_eq!(granted.role, RoleReport::Pending, "known only after a call");
                return (id, granted.rate, granted.generation, *cause);
            }
            _ => assert!(Instant::now() < end, "no Regranted"),
        }
    }
}

/// The stream's calls go on: at least three more from now.
fn plays_on(o: &Opened) {
    let at = o.seen.calls.load(Ordering::SeqCst);
    until("calls on the new grant", || {
        o.seen.calls.load(Ordering::SeqCst) >= at + 3
    });
}

/// No call for a while.
fn rests(o: &Opened) {
    std::thread::sleep(Duration::from_millis(60));
    let at = o.seen.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(o.seen.calls.load(Ordering::SeqCst), at, "no call");
}

/// The device's rate changes while it stays there: the stream is opened again on it, behind the same `Stream` and
/// `Process`, and plays on. (`--cfg mutant_cpal_broke_always_lost` fails it: a rate change is not a loss.)
#[test]
fn a_rate_change_opens_the_same_device_again_and_plays_on() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    assert_eq!(o.stream.grant().generation, 0);
    world.set_rate("a", 44_100);
    let (on, rate, generation, cause) = regranted(&o);
    assert_eq!((on, rate, generation), (id("a"), 44_100, 1));
    assert_eq!(
        cause,
        Event::ResetRequest(id("a")),
        "still listed: not a loss"
    );
    plays_on(&o);
    assert!(!o.stream.is_held(), "a rate change never holds");
    assert!(!o.stream.is_stopped());
    assert_eq!(
        *o.seen.prepares.lock().unwrap(),
        vec![
            ("custom:a".to_string(), 48_000, 0),
            ("custom:a".to_string(), 44_100, 1)
        ],
        "the same Process, prepared again"
    );
    assert_eq!(
        o.seen.first_flags.load(Ordering::SeqCst),
        u64::from(CLOCK_RESET | DISCONTINUITY),
        "the first call on the new grant says the clock started again"
    );
    // The thread's class is announced once the new thread has made its first call, and the grant says the same.
    let role = until_role(&o);
    assert_eq!(o.stream.grant().role, role);
    assert_ne!(role, RoleReport::Pending);
    assert_eq!(o.stream.grant().rate, 44_100);
    o.stream.close();
    assert_eq!(o.seen.dropped.load(Ordering::SeqCst), 1, "dropped once");
}

/// The role announcement that follows a regrant.
fn until_role(o: &Opened) -> RoleReport {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match o.events.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::Changed {
                what: Change::Role(role),
                ..
            }) => return role,
            _ => assert!(Instant::now() < end, "no role announcement"),
        }
    }
}

/// The default moves while the old device is still there: a `Recreate` stream on the default moves with it and plays
/// on, whatever `after_lost_default` says.
#[test]
fn a_moved_default_moves_the_stream_and_never_holds() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    world.move_default("b");
    let (on, _, generation, cause) = regranted(&o);
    assert_eq!((on, generation), (id("b"), 1));
    // The move ended the stream on the default handle, and the move is what the new grant reports as its cause.
    assert_eq!(
        cause,
        Event::DefaultChanged {
            direction: Direction::Output
        }
    );
    plays_on(&o);
    assert!(
        !o.stream.is_held(),
        "the old device is still there: no hold"
    );
    assert_eq!(o.stream.grant().device, id("b"));
    // The move is followed once: the look that follows finds the stream on the default.
    std::thread::sleep(Duration::from_millis(1_200));
    assert_eq!(o.stream.grant().generation, 1);
    o.stream.close();
}

/// A stream that does not follow the default ends when the default moves, with `ResetRequest`: its device is still
/// there, and opening the default again gives the new one. Nothing is opened for it.
#[test]
fn a_stream_that_does_not_follow_ends_with_a_reset_request_when_the_default_moves() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, OnChange::Stop);
    world.move_default("b");
    until("the end", || o.stream.is_stopped());
    assert_eq!(o.stream.ended_by(), Some(Event::ResetRequest(id("a"))));
    assert_eq!(
        world.opens.load(Ordering::SeqCst),
        1,
        "nothing was opened again"
    );
    o.stream.close();
}

/// The real device check, a row per stream: the format of the default device is changed while three streams play on
/// it. A stream on the default, following it or not, plays on through it untouched (the system's stream routing);
/// a stream opened on the device by id is ended, with `ResetRequest` (or, set to recreate, opened again on it).
/// (`--cfg mutant_cpal_default_by_id` fails it: the default streams are ended or reopened too.)
#[test]
fn a_format_change_leaves_default_streams_playing_and_ends_one_opened_by_id() {
    let world = World::new();
    let a = open(&world, DeviceChoice::Default, OnChange::Stop);
    let b = open(&world, DeviceChoice::Id(id("a")), OnChange::Stop);
    let c = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    let d = open(&world, DeviceChoice::Id(id("a")), recreate(AfterLoss::Hold));
    assert_eq!(world.opens.load(Ordering::SeqCst), 4);
    world.change_format("a");
    until("the stream opened by id ends", || b.stream.is_stopped());
    assert_eq!(b.stream.ended_by(), Some(Event::ResetRequest(id("a"))));
    let (on, _, generation, cause) = regranted(&d);
    assert_eq!(
        (on, generation, cause),
        (id("a"), 1, Event::ResetRequest(id("a")))
    );
    plays_on(&d);
    std::thread::sleep(Duration::from_millis(600));
    for (row, o) in [
        ("A, Stop on the default", &a),
        ("C, Recreate on the default", &c),
    ] {
        assert!(!o.stream.is_stopped(), "{row}: not ended");
        assert_eq!(o.stream.grant().generation, 0, "{row}: not opened again");
        plays_on(o);
    }
    assert_eq!(
        world.opens.load(Ordering::SeqCst),
        5,
        "only the recreating stream opened by id was opened again"
    );
    for o in [a, b, c, d] {
        o.stream.close();
    }
}

/// The same change under a stream that follows the default and is to be held after a loss, on a system that moves the
/// default handle by itself and ends streams: it was opened by id, so the change ends it. It is opened again on the same
/// device, is not held, and the speakers stay silent. The other streams on the default do not notice.
/// (`--cfg mutant_cpal_dead_stream_goes_on` fails it.)
#[test]
fn a_new_format_opens_a_stream_that_is_to_be_held_again_on_its_device() {
    let world = World::routed();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    let others = [OnChange::Stop, recreate(AfterLoss::Continue)]
        .map(|on_change| open(&world, DeviceChoice::Default, on_change));
    for generation in 1..=2 {
        world.change_format("a");
        let (on, rate, now, cause) = regranted(&o);
        assert_eq!((on, rate, now), (id("a"), 48_000, generation));
        assert_eq!(cause, Event::ResetRequest(id("a")));
        assert!(!o.stream.is_held(), "a new format is not a loss");
        plays_on(&o);
    }
    world.set_rate("a", 44_100);
    let (on, rate, ..) = regranted(&o);
    assert_eq!((on, rate), (id("a"), 44_100));
    assert!(!o.stream.is_held());
    plays_on(&o);
    assert!(!world.was_heard("b"));
    // Its own device pulled out after all that: held, as ever.
    world.unplug_late("a", "b", Duration::from_millis(80));
    let (on, _, _, cause) = regranted(&o);
    assert_eq!((on, cause), (id("b"), Event::Lost(id("a"))));
    assert!(o.stream.is_held());
    o.stream.close();
    for o in others {
        o.stream.close();
    }
}

/// A format that changes again and again within two seconds: the stream goes back to the handle, and the grant says so.
#[test]
fn a_format_that_keeps_changing_puts_the_stream_on_the_handle() {
    let world = World::routed();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    for _ in 0..3 {
        world.change_format("a");
        regranted(&o);
        assert!(!o.stream.is_held());
    }
    let why = o.stream.grant().fallback.expect("a reason");
    assert!(why.contains("for a moment before it is held"), "{why}");
    world.change_format("a");
    plays_on(&o);
    assert_eq!(o.stream.grant().generation, 3, "the handle stays");
    o.stream.close();
}

/// The default device is pulled out: the stream is opened on the new default, then held or not as asked.
#[test]
fn a_lost_default_is_held_or_plays_on_as_asked() {
    for after in [AfterLoss::Hold, AfterLoss::Continue] {
        let world = World::new();
        let o = open(&world, DeviceChoice::Default, recreate(after));
        world.unplug("a");
        let (on, _, generation, cause) = regranted(&o);
        assert_eq!((on, generation), (id("b"), 1), "{after:?}");
        assert_eq!(cause, Event::Lost(id("a")), "{after:?}");
        if after == AfterLoss::Hold {
            assert!(o.stream.is_held());
            rests(&o);
            o.stream.release_hold();
        }
        assert!(!o.stream.is_held());
        plays_on(&o);
        // The default's move, seen after the loss, moves nothing more.
        std::thread::sleep(Duration::from_millis(1_200));
        assert_eq!(o.stream.grant().generation, 1, "{after:?}");
        o.stream.close();
    }
}

/// The same, with the two notices the other way round: the default moves first, and a moment later the device leaves
/// the list. Taking headphones off must not start the speakers in this order either. (`--cfg mutant_cpal_moves_at_once`
/// fails it.)
#[test]
fn a_default_that_moves_before_its_device_leaves_is_a_loss() {
    for after in [AfterLoss::Hold, AfterLoss::Continue] {
        let world = World::new();
        let o = open(&world, DeviceChoice::Default, recreate(after));
        let at = o.seen.calls.load(Ordering::SeqCst);
        world.unplug_late("a", "b", Duration::from_millis(80));
        let (on, _, generation, cause) = regranted(&o);
        assert_eq!((on, generation), (id("b"), 1), "{after:?}");
        if after == AfterLoss::Hold {
            assert_eq!(cause, Event::Lost(id("a")));
            assert!(o.stream.is_held());
            rests(&o);
            // A call that was under way as the device went may still have ended; none came on the speakers.
            assert!(o.seen.calls.load(Ordering::SeqCst) <= at + 2);
            o.stream.release_hold();
        }
        assert!(!o.stream.is_held());
        plays_on(&o);
        std::thread::sleep(Duration::from_millis(1_200));
        assert_eq!(o.stream.grant().generation, 1, "{after:?}");
        o.stream.close();
    }
}

/// A stream on a device chosen by id stays on it when the default moves, and ends when its device is lost.
#[test]
fn a_chosen_device_is_kept_until_it_is_lost() {
    let world = World::new();
    let o = open(
        &world,
        DeviceChoice::Id(id("a")),
        recreate(AfterLoss::Continue),
    );
    world.move_default("b");
    std::thread::sleep(Duration::from_millis(1_200));
    assert_eq!(o.stream.grant().device, id("a"));
    assert_eq!(o.stream.grant().generation, 0);
    plays_on(&o);
    world.unplug("a");
    until("the end", || o.stream.is_stopped());
    assert_eq!(o.stream.ended_by(), Some(Event::Lost(id("a"))));
    o.stream.close();
    assert_eq!(o.seen.dropped.load(Ordering::SeqCst), 1);
}

/// The device cannot be opened again: the stream ends with the event that broke it, never a silent downgrade, and
/// its `Process` is dropped once, at the close.
#[test]
fn a_refused_reopen_ends_with_the_original_event() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Continue));
    world.refuse_opens.store(true, Ordering::Release);
    world.set_rate("a", 44_100);
    until("the end", || o.stream.is_stopped());
    assert_eq!(o.stream.ended_by(), Some(Event::ResetRequest(id("a"))));
    assert_eq!(o.stream.grant().generation, 0);
    assert_eq!(
        o.seen.dropped.load(Ordering::SeqCst),
        0,
        "kept until the close"
    );
    o.stream.close();
    assert_eq!(o.seen.dropped.load(Ordering::SeqCst), 1);
}

/// One dead cpal stream may report more than once. The second report is about a stream already replaced and opens
/// nothing. (`--cfg mutant_cpal_stale_error_kept` fails it.)
#[test]
fn two_errors_from_one_dead_stream_recreate_once() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Continue));
    for d in world
        .devices
        .lock()
        .unwrap()
        .iter_mut()
        .filter(|d| d.0 == "a")
    {
        d.1 = 44_100;
    }
    world.end(cpal::ErrorKind::DeviceNotAvailable, 2, |l| {
        *l.device.lock().unwrap() == "a"
    });
    let (_, rate, generation, _) = regranted(&o);
    assert_eq!((rate, generation), (44_100, 1));
    plays_on(&o);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(o.stream.grant().generation, 1, "opened again once");
    assert_eq!(world.opens.load(Ordering::SeqCst), 2);
    o.stream.close();
}

/// A stream the app paused stays paused on its new device, and its resume starts it there.
/// (`--cfg mutant_cpal_reopen_unpauses` fails it.)
#[test]
fn a_paused_stream_stays_paused_on_its_new_device() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Continue));
    assert_eq!(o.stream.pause(), Ok(()));
    rests(&o);
    world.set_rate("a", 96_000);
    let (_, rate, generation, _) = regranted(&o);
    assert_eq!((rate, generation), (96_000, 1));
    rests(&o);
    // The device itself rests, not only the app's process: no call reaches the stream at all.
    let device_calls = || {
        let c = o.stream.counters().read();
        c.callbacks + c.primes
    };
    let at = device_calls();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(device_calls(), at, "the new device was not started");
    assert_eq!(o.stream.resume(), Ok(()));
    plays_on(&o);
    o.stream.close();
}

/// Headphones are pulled out on a system that moves the default handle by itself, with the notices in every order. A stream
/// that is to be held is not heard on the speakers, not even for a moment, until the app releases it.
/// (`--cfg mutant_cpal_follows_the_handle` and `--cfg mutant_cpal_moves_at_once` fail it.)
#[test]
fn pulled_out_headphones_are_never_heard_on_speakers_the_system_moves_to() {
    type Order = fn(&World);
    let orders: [(&str, Order); 4] = [
        ("at once", |w| w.unplug("a")),
        ("the default first", |w| {
            w.unplug_late("a", "b", Duration::from_millis(120));
        }),
        ("the device first", |w| {
            w.leave("a");
            std::thread::sleep(Duration::from_millis(120));
            w.move_default("b");
        }),
        ("no default in between", |w| {
            *w.default.lock().unwrap() = String::new();
            std::thread::sleep(Duration::from_millis(250));
            w.leave("a");
            std::thread::sleep(Duration::from_millis(250));
            w.move_default("b");
        }),
    ];
    for ((order, pull_out), make) in orders
        .into_iter()
        .flat_map(|o| [(o, World::moving as fn() -> Arc<World>), (o, World::routed)])
    {
        let world = make();
        let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
        until("sound", || world.was_heard("a"));
        pull_out(&world);
        let (on, _, generation, cause) = regranted(&o);
        assert_eq!((on, generation), (id("b"), 1), "{order}");
        assert_eq!(cause, Event::Lost(id("a")), "{order}");
        assert!(o.stream.is_held(), "{order}");
        rests(&o);
        assert!(!world.was_heard("b"), "{order}: heard on the speakers");
        o.stream.release_hold();
        plays_on(&o);
        until("sound on the new device", || world.was_heard("b"));
        o.stream.close();
    }
}

/// The system names no default for a while, and then the same one again: the stream plays on, and nothing is opened.
#[test]
fn no_default_for_a_while_opens_nothing() {
    for after in [AfterLoss::Hold, AfterLoss::Continue] {
        let world = World::moving();
        let o = open(&world, DeviceChoice::Default, recreate(after));
        *world.default.lock().unwrap() = String::new();
        std::thread::sleep(Duration::from_millis(700));
        world.move_default("a");
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(world.opens.load(Ordering::SeqCst), 1, "{after:?}");
        assert!(!o.stream.is_stopped());
        plays_on(&o);
        o.stream.close();
    }
}

/// The device goes away, and the system names the next default only later. (`--cfg mutant_cpal_default_not_awaited` fails
/// it.)
#[test]
fn a_lost_device_waits_for_the_next_default() {
    for world in [World::new(), World::routed(), World::moving()] {
        let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
        world.leave("a");
        std::thread::sleep(Duration::from_millis(400));
        world.move_default("b");
        let (on, _, _, cause) = regranted(&o);
        assert_eq!((on, cause), (id("b"), Event::Lost(id("a"))));
        assert!(o.stream.is_held());
        o.stream.close();
    }
}

/// Without another device there is nothing to wait for: the stream ends as lost.
#[test]
fn a_lost_device_with_no_other_ends_the_stream() {
    for world in [World::routed(), World::moving()] {
        let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
        world.leave("a");
        until("the end", || o.stream.is_stopped());
        assert_eq!(o.stream.ended_by(), Some(Event::Lost(id("a"))));
        o.stream.close();
    }
}

/// A default moved by hand is followed there too. A stream that is not to be held stays on the handle, and the system moves
/// it. On Windows cpal then ends it, and it is opened again.
#[test]
fn a_default_the_system_moves_by_hand_is_followed() {
    for (after, world) in [
        (AfterLoss::Hold, World::moving()),
        (AfterLoss::Continue, World::moving()),
        (AfterLoss::Hold, World::routed()),
        (AfterLoss::Continue, World::routed()),
    ] {
        let o = open(&world, DeviceChoice::Default, recreate(after));
        let by_id = world.live.lock().unwrap().iter().all(|l| !l.via_default);
        assert_eq!(by_id, after == AfterLoss::Hold);
        world.move_default("b");
        let (on, _, _, cause) = regranted(&o);
        let direction = Direction::Output;
        assert_eq!((on, cause), (id("b"), Event::DefaultChanged { direction }));
        assert!(!o.stream.is_held());
        plays_on(&o);
        until("sound on the new device", || world.was_heard("b"));
        o.stream.close();
    }
}

/// A stream opened by id is told of a new rate and opened again with it. If the rate is the one it has, it only goes on.
/// (`--cfg mutant_cpal_same_rate_reopened` fails it.)
#[test]
fn a_notice_of_the_same_rate_opens_nothing() {
    let world = World::moving();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    world.set_rate("a", 48_000);
    plays_on(&o);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(world.opens.load(Ordering::SeqCst), 1);
    world.set_rate("a", 44_100);
    let (on, rate, generation, cause) = regranted(&o);
    assert_eq!((on, rate, generation), (id("a"), 44_100, 1));
    assert_eq!(cause, Event::ResetRequest(id("a")));
    plays_on(&o);
    o.stream.close();
}

/// A device that ends a stream opened by id again and again gets it back on the default handle, and the grant says so.
/// (`--cfg mutant_cpal_same_grant_for_ever` fails it.)
#[test]
fn a_device_that_keeps_ending_a_stream_opened_by_id_gets_it_on_the_handle() {
    let world = World::moving();
    world.echoes.store(true, Ordering::Release);
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Hold));
    regranted(&o);
    let why = o.stream.grant().fallback.expect("a reason");
    assert!(why.contains("for a moment before it is held"), "{why}");
    let on_handle = world.live.lock().unwrap().iter().all(|l| l.via_default);
    assert!(on_handle);
    plays_on(&o);
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(o.stream.grant().generation, 1, "and it stays there");
    plays_on(&o);
    o.stream.close();
}

/// Two apps that each want their own rate do not change it back and forth for ever. (`--cfg mutant_cpal_rate_war` fails it.)
#[test]
fn another_apps_rate_is_taken_when_it_comes_back_at_once() {
    let asks = |rate| {
        let mut r = request(DeviceChoice::Default, recreate(AfterLoss::Hold));
        (r.rate, r.configure) = (rate, Configure::MayConfigure);
        r
    };
    let world = World::moving();
    let o = open_with(&world, asks(Want::Prefer(48_000)));
    world.set_rate("a", 44_100);
    assert_eq!(regranted(&o).1, 48_000, "its own rate once more");
    world.set_rate("a", 44_100);
    assert_eq!(regranted(&o).1, 44_100, "the other app's");
    let why = o.stream.grant().fallback.expect("a reason");
    assert!(why.contains("44100 Hz is taken"), "{why}");
    plays_on(&o);
    o.stream.close();
    // A rate that is required is never given up quietly.
    let world = World::moving();
    let o = open_with(&world, asks(Want::Require(48_000)));
    world.set_rate("a", 44_100);
    assert_eq!(regranted(&o).1, 48_000);
    world.set_rate("a", 44_100);
    until("the end", || o.stream.is_stopped());
    assert_eq!(o.stream.ended_by(), Some(Event::ResetRequest(id("a"))));
    o.stream.close();
}

struct WorldBench {
    world: Arc<World>,
    host: CpalHost,
}

impl Bench for WorldBench {
    type Host = CpalHost;
    fn host(&self) -> &CpalHost {
        &self.host
    }
    fn end_while_listed(&self) {
        self.world.end(cpal::ErrorKind::DeviceNotAvailable, 1, |l| {
            *l.device.lock().unwrap() == "a"
        });
    }
    fn unplug(&self) {
        self.world.unplug("a");
    }
    fn starts(&self) -> Option<u64> {
        None
    }
}

/// How long a call's sound waits for the device is measured, once, and stands in the stream's running grant; the grant of
/// the open stays what it was. A device that the stream moves to is measured anew.
#[test]
fn a_device_that_holds_more_than_a_period_says_so_in_the_running_grant() {
    let world = World::new();
    let o = open(&world, DeviceChoice::Default, recreate(AfterLoss::Continue));
    let period = o.stream.granted().period_frames;
    let holds = |more: u32| {
        world
            .waiting
            .store(u64::from(period + more), Ordering::Release);
    };
    let waits = || o.stream.grant().latency.output_queue_frames;
    // The scripted device says 0 until now, which is no answer.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(waits(), None);
    holds(576);
    world.move_default("b");
    until("the first move", || o.stream.grant().generation == 1);
    until("the wait is found", || waits().is_some());
    let near = |found: Option<u32>, frames: u32| found.is_some_and(|f| f.abs_diff(frames) <= 1);
    assert!(near(waits(), period + 576), "{:?}", waits());
    assert_eq!(o.stream.granted().latency.output_queue_frames, None);
    assert_eq!(o.stream.grant().latency.buffer_frames, Some(period));
    // It does not follow the device from call to call.
    let once = waits();
    holds(700);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(waits(), once);
    world.move_default("a");
    until("the second move", || o.stream.grant().generation == 2);
    assert_ne!(waits(), once, "the old device's");
    until("the wait is found again", || waits().is_some());
    assert!(near(waits(), period + 700), "{:?}", waits());
}

/// The contract's checks of a broken stream. (`--cfg mutant_cpal_broke_always_lost` fails it.)
#[test]
fn the_scripted_contract_holds() {
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 22_050, 8, 480);
    let bench = || {
        let world = World::new();
        WorldBench {
            host: host(&world),
            world,
        }
    };
    contract::all_scripted(bench, &e);
    let routed = || {
        let world = World::routed();
        WorldBench {
            host: host(&world),
            world,
        }
    };
    contract::all_scripted(routed, &e);
    let moving = || {
        let world = World::moving();
        WorldBench {
            host: host(&world),
            world,
        }
    };
    contract::a_held_stream_rests(moving, &e);
}
