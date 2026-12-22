//! The headless devices: [`FakeHost`] (a scripted host whose streams run on a timer thread, or are driven by the
//! test with [`FakeDriver::tick`]) and [`Offline`] (no device and no thread: a pull on the caller's thread). Every
//! backend's contract test runs on these, on every OS (everything must run headless).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::runner::{Reopen, Runner, RunnerControl, Standing, recreate_or_break};
use crate::{
    Change, Configure, DeviceChoice, DeviceId, DeviceInfo, DeviceSettings, Direction, Event,
    EventSink, Granted, Host, HostError, Interruption, IoTime, LatencyReport, Mode, OpenError,
    OpenRequest, Process, RoleReport, SampleFormat, Stream, ThreadClass, Transport, Want, Watch,
    now_ns,
};

/// What a [`FakeHost`] offers and refuses.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Script {
    /// The devices it lists.
    pub devices: Vec<DeviceInfo>,
    /// The grant for `Any`: rate, period frames, channels.
    pub defaults: (u32, u32, u16),
    /// An exclusive open is refused as busy.
    pub exclusive_busy: bool,
}

impl Default for Script {
    fn default() -> Script {
        let mut out = DeviceInfo::new(
            DeviceId("fake-out".into()),
            "Fake output",
            vec![Direction::Output],
        );
        out.output_channels = Some(2);
        out.rates = vec![44_100, 48_000, 96_000];
        out.is_default = true;
        out.default_for = vec![Direction::Output];
        out.transport = Transport::Virtual;
        let mut inp = DeviceInfo::new(
            DeviceId("fake-in".into()),
            "Fake input",
            vec![Direction::Input],
        );
        inp.input_channels = Some(2);
        inp.rates = vec![44_100, 48_000, 96_000];
        inp.is_default = true;
        inp.default_for = vec![Direction::Input];
        inp.transport = Transport::Virtual;
        Script {
            devices: vec![out, inp],
            defaults: (48_000, 256, 2),
            exclusive_busy: false,
        }
    }
}

impl Script {
    /// The default script with a second output, "fake-speaker" (44.1 and 48 kHz, not the default): the new default
    /// when the default output is lost ([`FakeDriver::lose`]).
    pub fn with_second_output(mut self) -> Script {
        let mut spk = DeviceInfo::new(
            DeviceId("fake-speaker".into()),
            "Fake speaker",
            vec![Direction::Output],
        );
        spk.output_channels = Some(2);
        spk.rates = vec![44_100, 48_000];
        spk.transport = Transport::Virtual;
        self.devices.push(spk);
        self
    }

    /// The default script, with exclusive opens refused as busy (or not).
    pub fn with_exclusive_busy(mut self, busy: bool) -> Script {
        self.exclusive_busy = busy;
        self
    }
}

/// A scripted host. [`Host::open`] runs the stream on a clocked thread (the timer mode, today's dummy device);
/// [`FakeHost::open_manual`] hands the test a [`FakeDriver`] that calls `process` on the test's thread.
#[derive(Debug, Default)]
pub struct FakeHost {
    script: Script,
    sink: Arc<Mutex<Option<EventSink>>>,
}

impl FakeHost {
    /// A host with this script.
    pub fn new(script: Script) -> FakeHost {
        FakeHost {
            script,
            sink: Arc::new(Mutex::new(None)),
        }
    }

    /// Post `e` to the current watcher, as a backend's notifier thread would (a test's hot-plug).
    pub fn post(&self, e: Event) -> bool {
        self.sink
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.post(e))
    }

    fn grant(&self, req: &OpenRequest) -> Result<Granted, OpenError> {
        grant(&self.script, req)
    }

    fn events(&self) -> Option<EventSink> {
        self.sink.lock().unwrap().clone()
    }
}

/// What the fake device grants `req` under `script`.
fn grant(script: &Script, req: &OpenRequest) -> Result<Granted, OpenError> {
    let dev = match &req.device {
        DeviceChoice::Default => script
            .devices
            .iter()
            .find(|d| d.is_default && d.directions.contains(&req.direction))
            .ok_or(OpenError::NoDevice)?,
        DeviceChoice::Id(id) => script
            .devices
            .iter()
            .find(|d| &d.id == id && d.directions.contains(&req.direction))
            .ok_or(OpenError::NoSuchDevice)?,
    };
    if req.mode == Mode::Exclusive && script.exclusive_busy {
        return Err(OpenError::Busy { pid: None });
    }
    // The fake device runs at its script's default rate (`r0`): another rate changes a shared setting.
    let (r0, p0, c0) = script.defaults;
    let offered = |r: u32| dev.rates.is_empty() || dev.rates.contains(&r);
    let may_configure = req.configure == Configure::MayConfigure;
    let rate = match req.rate {
        Want::Require(r) if !offered(r) => {
            return Err(OpenError::Unsupported {
                what: format!("a rate of {r} Hz"),
            });
        }
        Want::Require(r) if r != r0 && !may_configure => {
            return Err(OpenError::Unsupported {
                what: format!(
                    "a rate of {r} Hz under Configure::ReadOnly (the device runs at {r0} Hz)"
                ),
            });
        }
        Want::Prefer(r) if offered(r) && (r == r0 || may_configure) => r,
        Want::Require(r) => r,
        Want::AtMost(r) if r0 > r => {
            return Err(OpenError::Unsupported {
                what: format!("at most {r} Hz on a device running at {r0} Hz"),
            });
        }
        _ => r0,
    };
    let floor = crate::floor_period_frames(rate);
    let period = match req.period_frames {
        Want::Require(p) if crate::below_floor(p, rate) => {
            let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
            return Err(OpenError::BelowFloor { period_ns });
        }
        Want::Require(p) => p,
        // `--cfg mutant_prefer_below_floor_refused` refuses instead of falling back: the contract's Prefer case
        // fails.
        Want::Prefer(p)
            if crate::below_floor(p, rate) && cfg!(mutant_prefer_below_floor_refused) =>
        {
            return Err(OpenError::BelowFloor { period_ns: 0 });
        }
        Want::Prefer(p) => p.max(floor),
        Want::AtMost(p) if crate::below_floor(p, rate) => {
            let period_ns = u64::from(p) * 1_000_000_000 / u64::from(rate.max(1));
            return Err(OpenError::BelowFloor { period_ns });
        }
        Want::AtMost(p) if p0.max(floor) > p => {
            return Err(OpenError::Unsupported {
                what: format!(
                    "a period of at most {p} frames on a device using {}",
                    p0.max(floor)
                ),
            });
        }
        _ => p0.max(floor),
    };
    let max_ch = match req.direction {
        Direction::Output => dev.output_channels,
        _ => dev.input_channels,
    }
    .unwrap_or(c0);
    let channels = match req.channels {
        Want::Require(c) if c > max_ch || c == 0 => {
            return Err(OpenError::Unsupported {
                what: format!("{c} channels"),
            });
        }
        Want::Require(c) | Want::Prefer(c) => c.min(max_ch).max(1),
        Want::AtMost(0) => {
            return Err(OpenError::Unsupported {
                what: "at most 0 channels".into(),
            });
        }
        Want::AtMost(c) => c0.min(max_ch).min(c),
        _ => c0.min(max_ch),
    };
    Ok(Granted {
        device: dev.id.clone(),
        direction: req.direction,
        rate,
        period_frames: period,
        max_frames_per_call: period,
        channels,
        format: SampleFormat::F32,
        mode: if req.mode == Mode::Exclusive {
            Mode::Exclusive
        } else {
            Mode::Shared
        },
        fallback: (req.mode == Mode::Auto)
            .then(|| "the fake device grants shared for Auto".to_string()),
        role: RoleReport::Degraded {
            reason: match req.role {
                ThreadClass::Normal => "normal priority was asked for".into(),
                _ => "the fake device's thread is not promoted".into(),
            },
        },
        rt_join: None,
        latency: LatencyReport {
            output_queue_frames: (req.direction == Direction::Output).then_some(period),
            output_device_frames: None,
            output_safety_frames: None,
            buffer_frames: Some(period),
            input_device_frames: None,
            input_safety_frames: None,
        },
        server_mediated: Some(false),
        clock_domain: None,
        capture_time: false,
        device_time: true,
        shared_cycle: None,
        generation: 0,
    })
}

impl FakeHost {
    /// Open a stream whose calls the test drives with [`FakeDriver::tick`], on the test's thread.
    pub fn open_manual(
        &self,
        req: &OpenRequest,
        process: Box<dyn Process>,
    ) -> Result<(Stream, FakeDriver), OpenError> {
        let granted = self.grant(req)?;
        let runner = Runner::new(process, &granted, self.events());
        let (counters, stopped, poisoned) =
            (runner.counters(), runner.stopped(), runner.poisoned());
        let ended = runner.ended();
        let (control, interrupted) = (runner.control(), runner.interrupted());
        let (current, held) = (runner.current(), runner.held());
        let shared = Arc::new(Mutex::new(Some(runner)));
        let s2 = shared.clone();
        let stream = Stream::new(granted.clone(), counters, stopped, poisoned, move || {
            // Waits for a call in flight (it holds the lock), then drops the runner and the process.
            s2.lock().unwrap().take();
        })
        .reporting_end(ended)
        .watching_interruption(interrupted)
        .regranting(current.clone(), held);
        Ok((
            stream,
            FakeDriver {
                shared: shared.clone(),
                device: Mutex::new(FakeDevice {
                    shared,
                    control: control.clone(),
                    script: self.script.clone(),
                    on: granted.device.clone(),
                    during_next_open: None,
                    notice_during_next_open: None,
                }),
                req: req.clone(),
                control,
                current,
                generation: 0,
                device_frame: 0,
                started: Instant::now(),
                interrupted: false,
            },
        ))
    }
}

/// When the first of a call's `frames` is at the fake device: heard one call's length from now, or captured one ago.
fn at_device(direction: Direction, frames: usize, rate: u32) -> u64 {
    let length = frames as u64 * 1_000_000_000 / u64::from(rate.max(1));
    match direction {
        Direction::Input => now_ns().saturating_sub(length),
        _ => now_ns() + length,
    }
}

impl Host for FakeHost {
    fn name(&self) -> &str {
        "fake"
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        Ok(self.script.devices.clone())
    }

    fn watch(&self, sink: EventSink) -> Result<Watch, HostError> {
        *self.sink.lock().unwrap() = Some(sink);
        let s = self.sink.clone();
        Ok(Watch::new(move || {
            s.lock().unwrap().take();
        }))
    }

    fn current(
        &self,
        device: &DeviceChoice,
        direction: Direction,
    ) -> Result<DeviceSettings, HostError> {
        let mut req = OpenRequest::new(direction);
        req.device = device.clone();
        let g = self.grant(&req).map_err(|_| HostError::NoSuchDevice)?;
        Ok(DeviceSettings::new(g.rate, g.period_frames, g.channels))
    }

    /// The timer mode: a clocked thread calls `process` every period, until the stream is closed.
    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let granted = self.grant(req)?;
        let mut runner = Runner::new(process, &granted, self.events());
        let (counters, stopped, poisoned) =
            (runner.counters(), runner.stopped(), runner.poisoned());
        let ended = runner.ended();
        let control = runner.control();
        let (current, held) = (runner.current(), runner.held());
        let quit = Arc::new(AtomicBool::new(false));
        let q2 = quit.clone();
        let (direction, rate) = (granted.direction, granted.rate);
        let (frames, ch) = (
            granted.period_frames as usize,
            usize::from(granted.channels),
        );
        let period = Duration::from_nanos(
            u64::from(granted.period_frames) * 1_000_000_000 / u64::from(granted.rate),
        );
        let thread = std::thread::Builder::new()
            .name("aethergate-fake".into())
            .spawn(move || {
                let mut out = vec![0.0f32; frames * ch];
                let input = vec![0.0f32; frames * ch];
                runner.prime(&mut out);
                let t0 = Instant::now();
                let mut n: u64 = 0;
                while !q2.load(Ordering::Acquire) {
                    n += 1;
                    // The n-th period, saturating rather than wrapping a 32-bit count.
                    let due = t0 + period.saturating_mul(u32::try_from(n).unwrap_or(u32::MAX));
                    if let Some(wait) = due.checked_duration_since(Instant::now()) {
                        std::thread::sleep(wait);
                    }
                    let time = IoTime {
                        device_frame: (n - 1) * frames as u64,
                        host_ns: t0.elapsed().as_nanos() as u64,
                        device_ns: Some(at_device(direction, frames, rate)),
                        lost_frames: 0,
                        flags: 0,
                    };
                    runner.run(frames, &mut out, &input, time);
                }
                drop(runner);
            })
            .map_err(|e| OpenError::Backend {
                code: 0,
                text: format!("the fake device's thread: {e}"),
            })?;
        Ok(Stream::new(granted, counters, stopped, poisoned, move || {
            quit.store(true, Ordering::Release);
            let _ = thread.join();
        })
        .reporting_end(ended)
        .regranting(current, held)
        .pausing(move |paused| {
            control.set_paused(paused);
            Ok(())
        }))
    }
}

/// The test's handle on a manually driven fake stream. A stream opened with [`crate::OnChange::Recreate`] is
/// recreated by [`FakeDriver::change_rate`], [`FakeDriver::lose`], [`FakeDriver::request_reset`] and
/// [`FakeDriver::move_default`] through the runner's one sequence ([`recreate_or_break`]), on the test's thread.
#[derive(Debug)]
pub struct FakeDriver {
    shared: Arc<Mutex<Option<Runner>>>,
    device: Mutex<FakeDevice>,
    req: OpenRequest,
    control: RunnerControl,
    current: Arc<Mutex<Granted>>,
    /// The grant generation the device clock counts from (a regrant restarts it).
    generation: u32,
    device_frame: u64,
    started: Instant,
    interrupted: bool,
}

/// The fake's device steps for a recreate: its own copy of the script, which the driver's changes edit.
#[derive(Debug)]
struct FakeDevice {
    shared: Arc<Mutex<Option<Runner>>>,
    control: RunnerControl,
    script: Script,
    /// The device it has open.
    on: DeviceId,
    /// A change that arrives while the next open runs (a test of coalescing).
    during_next_open: Option<Change>,
    /// A notice that arrives while the next open runs, after `during_next_open`'s.
    notice_during_next_open: Option<Event>,
}

impl FakeDevice {
    /// The device's settings change to `what` (the fake runs at its script's default rate, period and channels).
    fn apply(&mut self, what: &Change) {
        let d = &mut self.script.defaults;
        match *what {
            Change::Rate(r) => {
                d.0 = r;
                for dev in &mut self.script.devices {
                    if !dev.rates.contains(&r) {
                        dev.rates.push(r);
                    }
                }
            }
            Change::Period(p) => d.1 = p,
            Change::Channels(c) => d.2 = c,
            _ => {}
        }
    }
}

impl Reopen for FakeDevice {
    fn stop(&mut self) -> Option<Runner> {
        // Waits for a tick in flight (it holds the lock).
        self.shared.lock().unwrap().take()
    }

    fn open(&mut self, req: &OpenRequest) -> Result<Granted, OpenError> {
        let granted = grant(&self.script, req);
        if let Some(what) = self.during_next_open.take() {
            // The device changed again while it opened: what the notifier would report now.
            self.apply(&what);
            let id = granted
                .as_ref()
                .map_or_else(|_| DeviceId("fake-out".into()), |g| g.device.clone());
            self.control.defer(Event::Changed { id, what });
        }
        if let Some(notice) = self.notice_during_next_open.take() {
            self.control.defer(notice);
        }
        if let Ok(g) = &granted {
            self.on = g.device.clone();
        }
        granted
    }

    fn discard(&mut self) {}

    fn start(&mut self, runner: Runner) {
        *self.shared.lock().unwrap() = Some(runner);
    }

    fn park(&mut self, runner: Runner) {
        *self.shared.lock().unwrap() = Some(runner);
    }

    fn standing(&mut self) -> Standing {
        match self.script.devices.iter().find(|d| d.id == self.on) {
            None => Standing::Gone,
            Some(d) if d.is_default => Standing::Default,
            Some(_) => Standing::Other,
        }
    }
}

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Runner")
    }
}

impl FakeDriver {
    /// One device wake of `frames` frames (it may exceed `max_frames_per_call`: the runner splits it), with `input`
    /// for an input stream. Returns the output written; empty once the stream is closed.
    pub fn tick(&mut self, frames: usize, input: &[f32]) -> Vec<f32> {
        let (ch, generation) = {
            let g = self.current.lock().unwrap();
            (usize::from(g.channels), g.generation)
        };
        if generation != self.generation {
            // A regrant: the new device's clock starts again.
            self.generation = generation;
            self.device_frame = 0;
        }
        let mut out = vec![0.0f32; frames * ch];
        // Interrupted: the device clock stands still (the runner's gate keeps `process` out and writes silence).
        if self.interrupted {
            let mut g = self.shared.lock().unwrap();
            if let Some(r) = g.as_mut() {
                let time = IoTime::new(
                    self.device_frame,
                    self.started.elapsed().as_nanos() as u64,
                    0,
                );
                r.run(frames, &mut out, input, time);
            }
            return out;
        }
        let rate = self.current.lock().unwrap().rate;
        let mut g = self.shared.lock().unwrap();
        let Some(r) = g.as_mut() else {
            return Vec::new();
        };
        let time = IoTime {
            device_frame: self.device_frame,
            host_ns: self.started.elapsed().as_nanos() as u64,
            device_ns: Some(at_device(self.req.direction, frames, rate)),
            lost_frames: 0,
            flags: 0,
        };
        r.run(frames, &mut out, input, time);
        self.device_frame += frames as u64;
        out
    }

    /// The device changed its rate mid-stream. Under [`crate::OnChange::Stop`] the grant broke (silence, stopped,
    /// `Changed` posted); under `Recreate` the stream is opened again at `rate`, or ends if the request refuses it.
    pub fn change_rate(&mut self, rate: u32) {
        self.change(Change::Rate(rate));
    }

    /// The device's `what` changed mid-stream ([`FakeDriver::change_rate`] for any [`Change`]).
    pub fn change(&mut self, what: Change) {
        let id = self.device_id();
        self.device.lock().unwrap().apply(&what);
        self.report(Event::Changed { id, what });
    }

    /// The device went away. Under `Stop`, or for a device chosen by id: the grant broke (silence, stopped, `Lost`
    /// posted). Under `Recreate` on the default device: the next output or input of the script becomes the default
    /// and the stream is opened on it.
    pub fn lose(&mut self) {
        let id = self.unplug();
        self.report(Event::Lost(id));
    }

    /// The device went away and the OS says "the default moved" before it says "the device is lost" (the order is
    /// not fixed on any OS). The stream must end up exactly as after [`FakeDriver::lose`].
    pub fn lose_default_notice_first(&mut self) {
        let id = self.unplug();
        self.default_notice(self.req.direction);
        // A backend reports a loss only for the device its stream has open; the stream has moved by now.
        if self.device_id() == id {
            self.report(Event::Lost(id));
        }
    }

    /// The stream's device leaves the script and the next device of its direction becomes the default.
    fn unplug(&mut self) -> DeviceId {
        let id = self.device_id();
        let mut d = self.device.lock().unwrap();
        let dir = self.req.direction;
        d.script.devices.retain(|x| x.id != id);
        if let Some(next) = d
            .script
            .devices
            .iter_mut()
            .find(|x| x.directions.contains(&dir))
        {
            next.is_default = true;
            next.default_for = vec![dir];
        }
        id
    }

    /// The system default for `to`'s directions moves to `to` while every device stays (headphones plugged in, a
    /// choice in the system's sound settings), and the OS says so once. Under [`crate::OnChange::Recreate`] a
    /// stream opened on [`DeviceChoice::Default`] in that direction is opened on `to` and plays on; any other
    /// stream is not touched.
    pub fn move_default(&mut self, to: &DeviceId) {
        let directions = {
            let mut d = self.device.lock().unwrap();
            let Some(target) = d.script.devices.iter().find(|x| &x.id == to) else {
                return;
            };
            let directions = target.directions.clone();
            for x in &mut d.script.devices {
                if x.directions.iter().any(|dir| directions.contains(dir)) {
                    x.is_default = &x.id == to;
                    x.default_for = if x.is_default {
                        directions.clone()
                    } else {
                        Vec::new()
                    };
                }
            }
            directions
        };
        for direction in directions {
            self.default_notice(direction);
        }
    }

    /// The OS says the default for `direction` moved, and nothing in the script changes: a notice for the other
    /// direction, or one more notice of a move already made (Windows posts one per role).
    pub fn default_notice(&mut self, direction: Direction) {
        self.report(Event::DefaultChanged { direction });
    }

    /// One more notice of a default move will arrive while the next recreate opens the device.
    pub fn default_notice_during_next_open(&mut self, direction: Direction) {
        self.device.lock().unwrap().notice_during_next_open =
            Some(Event::DefaultChanged { direction });
    }

    /// The driver asks for a reset (ASIO's reset request). Under `Stop` the grant broke (silence, stopped,
    /// `ResetRequest`); under `Recreate` the stream is opened again.
    pub fn request_reset(&mut self) {
        let id = self.device_id();
        self.report(Event::ResetRequest(id));
    }

    /// The device will change `what` while the next recreate opens it (between "stop the old calls" and "start the
    /// new"): the recreate must open once more for the latest state.
    pub fn change_during_next_open(&mut self, what: Change) {
        self.device.lock().unwrap().during_next_open = Some(what);
    }

    fn device_id(&self) -> DeviceId {
        self.current.lock().unwrap().device.clone()
    }

    fn report(&mut self, e: Event) {
        // As a backend's notifier thread does: the runner's one rule decides break or recreate.
        recreate_or_break(&self.control, &self.device, &self.req, e);
    }

    /// The OS paused the stream (`Interrupted` posted): ticks write silence without calling `process` and without
    /// advancing the device clock, until [`FakeDriver::resume`]. The grant holds; nothing is stopped.
    pub fn interrupt(&mut self, why: Interruption) {
        self.interrupted = true;
        self.control.interrupt(self.device_id(), why);
    }

    /// The interrupted stream runs again on the same grant (`Resumed` posted).
    pub fn resume(&mut self) {
        self.interrupted = false;
        self.control.resume(self.device_id());
    }
}

/// No device and no thread: [`Offline::render`] runs `process` once per call on the caller's thread (bounces,
/// renders).
#[derive(Debug)]
pub struct Offline {
    runner: Runner,
    granted: Granted,
    frame: u64,
}

impl Offline {
    /// An offline renderer at `rate` Hz, `channels` wide, at most `max_frames` per call.
    pub fn new(rate: u32, channels: u16, max_frames: u32, process: Box<dyn Process>) -> Offline {
        let granted = Granted {
            device: DeviceId("offline".into()),
            direction: Direction::Output,
            rate,
            period_frames: max_frames,
            max_frames_per_call: max_frames,
            channels,
            format: SampleFormat::F32,
            mode: Mode::Exclusive,
            fallback: None,
            role: RoleReport::Degraded {
                reason: "offline: the caller's thread".into(),
            },
            rt_join: None,
            latency: LatencyReport::default(),
            server_mediated: Some(false),
            clock_domain: None,
            capture_time: false,
            device_time: false,
            shared_cycle: None,
            generation: 0,
        };
        Offline {
            runner: Runner::new(process, &granted, None),
            granted,
            frame: 0,
        }
    }

    /// What the renderer grants.
    pub fn granted(&self) -> &Granted {
        &self.granted
    }

    /// Render `out.len() / channels` frames into `out`.
    pub fn render(&mut self, out: &mut [f32]) {
        let frames = out.len() / usize::from(self.granted.channels.max(1));
        let time = IoTime {
            device_frame: self.frame,
            host_ns: 0,
            device_ns: None,
            lost_frames: 0,
            flags: 0,
        };
        self.runner.run(frames, out, &[], time);
        self.frame += frames as u64;
    }
}
