//! The backend on a simulated device ([`crate::simulator`]). No CoreAudio function is called.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use aethergate::contract::{self, Expect};
use aethergate::runner::install_realtime_panic_hook;
use aethergate::*;

use crate::hal::MicrophoneAccess;
use crate::host::CoreAudioHost;
use crate::simulator::{Drive, SimCall, SimDevice, SimFailure, SimId, SimulatedCoreAudio};

#[global_allocator]
static GUARD: runecraft_rt::alloc_guard::GuardedAlloc = runecraft_rt::alloc_guard::GuardedAlloc;

const SPEAKERS: &str = "sim-41";
const MICROPHONE: &str = "sim-7";

/// A change made to the speakers, and the event it should post.
type Case = (fn(&mut SimDevice), Event);

/// The simulator with the devices every test starts from: built-in stereo speakers (the default output, whose channel
/// 1 is named) and a built-in mono microphone (the default input).
#[derive(Clone)]
struct Fake {
    sim: SimulatedCoreAudio,
    speakers: SimId,
    mic: SimId,
}

impl Fake {
    fn new() -> Fake {
        let sim = SimulatedCoreAudio::default();
        let mut speakers = SimDevice::output(SPEAKERS, "Simulated speakers", 2);
        let mut mic = SimDevice::input(MICROPHONE, "Simulated microphone", 1);
        for d in [&mut speakers, &mut mic] {
            d.transport = *b"bltn";
            (
                d.latency_frames,
                d.safety_offset_frames,
                d.stream_latency_frames,
            ) = (31, 17, 9);
        }
        (speakers.channel_names, speakers.clock_domain) = (vec!["Main L".into()], 5);
        mic.input_terminal = Some(*b"micr");
        let (speakers, mic) = (sim.add(speakers), sim.add(mic));
        sim.set_default(Direction::Output, Some(speakers));
        sim.set_default(Direction::Input, Some(mic));
        Fake { sim, speakers, mic }
    }

    fn host(&self) -> CoreAudioHost {
        CoreAudioHost::simulated(&self.sim)
    }

    fn speakers<T>(&self, f: impl FnOnce(&mut SimDevice) -> T) -> T {
        self.sim.edit(self.speakers, f)
    }

    fn mic<T>(&self, f: impl FnOnce(&mut SimDevice) -> T) -> T {
        self.sim.edit(self.mic, f)
    }

    /// The registrations and removals, in order.
    fn log(&self) -> Vec<&'static str> {
        self.sim
            .calls()
            .iter()
            .filter_map(|c| match c {
                SimCall::CreateIoProc(_) => Some("create"),
                SimCall::SwitchOff(..) => Some("switch off"),
                SimCall::Start(_) => Some("start"),
                SimCall::Stop(_) => Some("stop"),
                SimCall::DestroyIoProc(_) => Some("destroy"),
                SimCall::Listen(_) => Some("listen"),
                SimCall::Unlisten(_) => Some("unlisten"),
                _ => None,
            })
            .collect()
    }

    /// The rates written to the devices, in order.
    fn writes(&self) -> Vec<u32> {
        self.sim
            .calls()
            .iter()
            .filter_map(|c| match c {
                SimCall::SetRate(_, hz) => Some(*hz),
                _ => None,
            })
            .collect()
    }

    /// The speakers' last call's output.
    fn heard(&self) -> Vec<f32> {
        self.sim.heard(self.speakers)
    }

    /// No callback and no overload listener is left registered.
    fn idle(&self) -> bool {
        [self.speakers, self.mic]
            .iter()
            .all(|d| self.sim.io_procs(*d) == 0 && !self.sim.listening(*d))
    }
}

/// Writes 1, 2, 3... on the channels, and keeps the flags it was given.
struct Numbered(Arc<AtomicU64>);

impl Process for Numbered {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        self.0.fetch_or(u64::from(io.time.flags), Ordering::Relaxed);
        for (i, s) in io.output.iter_mut().enumerate() {
            *s = (i % io.channels + 1) as f32;
        }
    }
}

fn numbered() -> Box<dyn Process> {
    Box::new(Numbered(Arc::default()))
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "never reached: {what}"
        );
        thread::sleep(Duration::from_millis(2));
    }
}

fn output() -> OpenRequest {
    OpenRequest::new(Direction::Output)
}

#[test]
fn the_backend_keeps_the_hosts_contract() {
    install_realtime_panic_hook();
    let expect = Expect::new(DeviceChoice::Default, Direction::Output, 12_345, 3, 128);
    contract::all(&Fake::new().host(), &expect);
}

#[test]
fn devices_and_channel_names() {
    let fake = Fake::new();
    fake.speakers(|d| d.outputs = vec![2, 1]);
    let host = fake.host();
    let devices = host.devices().unwrap();
    assert_eq!(devices.len(), 2);
    let mic = &devices[1];
    assert_eq!(mic.directions, [Direction::Input]);
    assert_eq!(
        (mic.output_channels, mic.input_channels, mic.is_default),
        (None, Some(1), true)
    );
    let d = &devices[0];
    assert_eq!(
        (d.output_channels, d.is_default, d.transport),
        (Some(3), true, Transport::BuiltIn)
    );
    assert_eq!(d.rates, [44_100, 48_000]);
    assert_eq!(
        host.output_channel_names(&d.id).unwrap(),
        ["Main L", "Output 2", "Output 3"]
    );
    assert_eq!(
        host.output_channel_names(&DeviceId("none".into())),
        Err(HostError::NoSuchDevice)
    );
}

#[test]
fn a_stream_reports_its_latency_and_closes_in_order() {
    let fake = Fake::new();
    let stream = fake.host().open(&output(), numbered()).unwrap();
    let g = stream.granted();
    assert_eq!((g.rate, g.period_frames, g.channels), (48_000, 128, 2));
    assert!(!g.capture_time, "an output's time is when the call began");
    assert_eq!(
        g.shared_cycle,
        Some(true),
        "one IO cycle for the device's streams"
    );
    let l = g.latency;
    assert_eq!(
        (
            l.output_device_frames,
            l.output_safety_frames,
            l.buffer_frames
        ),
        (Some(31 + 9), Some(17), Some(128))
    );
    stream.close();
    assert_eq!(
        fake.log(),
        ["listen", "create", "start", "stop", "destroy", "unlisten"]
    );
    assert!(
        fake.writes().is_empty(),
        "a plain open writes nothing to the device"
    );
}

#[test]
fn channels_map_across_the_devices_buffers() {
    for (layout, channels, frame) in [
        (vec![2], 2, vec![1.0, 2.0]),
        (vec![1, 1], 2, vec![1.0, 2.0]),
        (vec![1, 3], 2, vec![1.0, 2.0, 0.0, 0.0]),
        (vec![4], 1, vec![1.0, 0.0, 0.0, 0.0]),
        (vec![2, 2], 3, vec![1.0, 2.0, 3.0, 0.0]),
    ] {
        let fake = Fake::new();
        fake.speakers(|d| d.outputs = layout.clone());
        let mut req = output();
        req.channels = Want::Require(channels);
        let stream = fake.host().open(&req, numbered()).unwrap();
        let want: Vec<f32> = layout
            .iter()
            .scan(0, |first, &width| {
                let part = &frame[*first..*first + width as usize];
                *first += width as usize;
                Some(part.repeat(128))
            })
            .flatten()
            .collect();
        wait("the numbered channels", || fake.heard() == want);
        stream.close();
    }
}

#[test]
fn the_rate_changes_only_when_allowed() {
    let fake = Fake::new();
    let mut req = output();
    req.rate = Want::Require(44_100);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::Unsupported { .. })
    ));
    assert!(fake.writes().is_empty());

    req.configure = Configure::MayConfigure;
    let stream = fake.host().open(&req, numbered()).unwrap();
    assert_eq!(stream.granted().rate, 44_100);
    stream.close();
    assert_eq!(fake.writes(), [44_100]);
}

#[test]
fn a_failed_open_puts_the_rate_back_and_leaves_nothing() {
    for broken in ["rate", "create", "start"] {
        let fake = Fake::new();
        match broken {
            "rate" => fake.speakers(|d| d.rate_fixed = true),
            "create" => fake.sim.fail(SimFailure::CreateIoProc, true),
            _ => fake.sim.fail(SimFailure::Start, true),
        }
        let mut req = output();
        req.rate = Want::Require(44_100);
        req.configure = Configure::MayConfigure;
        assert!(fake.host().open(&req, numbered()).is_err(), "{broken}");
        assert_eq!(fake.writes(), [44_100, 48_000], "{broken}");
        assert!(fake.idle(), "{broken}: {:?}", fake.log());
    }
}

#[test]
fn refusals() {
    let refused = |set: fn(&mut SimDevice), req: &OpenRequest| {
        let fake = Fake::new();
        fake.speakers(set);
        fake.host().open(req, numbered()).unwrap_err()
    };
    assert_eq!(
        refused(|d| d.hog_pid = Some(1), &output()),
        OpenError::Busy { pid: Some(1) }
    );
    assert!(matches!(
        refused(|d| d.float = false, &output()),
        OpenError::Unsupported { .. }
    ));
    assert!(matches!(
        refused(|d| d.block = 16, &output()),
        OpenError::BelowFloor { .. }
    ));
    assert_eq!(
        refused(|d| d.outputs = vec![], &output()),
        OpenError::NoDevice
    );
    let mut req = output();
    req.device = DeviceChoice::Id(DeviceId("none".into()));
    assert_eq!(refused(|_| (), &req), OpenError::NoSuchDevice);
    let mut req = output();
    req.period_frames = Want::Require(256);
    assert!(matches!(
        refused(|_| (), &req),
        OpenError::Unsupported { .. }
    ));
}

#[test]
fn a_lost_or_changed_device_stops_the_stream_and_posts_once() {
    let id = || DeviceId("sim-41".into());
    let cases: [Case; 3] = [
        (|d| d.alive = false, Event::Lost(id())),
        (
            |d| d.rate = 44_100,
            Event::Changed {
                id: id(),
                what: Change::Rate(44_100),
            },
        ),
        (
            |d| d.block = 256,
            Event::Changed {
                id: id(),
                what: Change::Period(256),
            },
        ),
    ];
    for (change, event) in cases {
        let fake = Fake::new();
        let host = fake.host();
        let (sink, events) = EventSink::channel(8);
        let watch = host.watch(sink).unwrap();
        let stream = host.open(&output(), numbered()).unwrap();
        fake.speakers(change);
        assert_eq!(events.recv_timeout(Duration::from_secs(10)).unwrap(), event);
        assert!(stream.is_stopped());
        assert_eq!(
            stream.ended_by(),
            Some(event.clone()),
            "the stream says why"
        );
        assert!(
            events.recv_timeout(Duration::from_millis(250)).is_err(),
            "posted once"
        );
        stream.close();
        drop(watch);
    }
}

#[test]
fn a_new_device_is_posted() {
    let fake = Fake::new();
    let (sink, events) = EventSink::channel(8);
    let _watch = fake.host().watch(sink).unwrap();
    fake.sim
        .add(SimDevice::output("sim-50", "Another output", 2));
    assert_eq!(
        events.recv_timeout(Duration::from_secs(10)).unwrap(),
        Event::Added(DeviceId("sim-50".into()))
    );
}

#[test]
fn overloads_are_counted() {
    let fake = Fake::new();
    let stream = fake.host().open(&output(), numbered()).unwrap();
    let overload = |n| fake.sim.overload(fake.speakers, n);
    overload(3);
    wait("three overloads", || stream.counters().read().starved == 3);
    overload(2);
    wait("five overloads", || stream.counters().read().starved == 5);
    stream.close();
}

#[test]
fn a_skip_in_the_devices_clock_is_flagged() {
    let (fake, flags) = (Fake::new(), Arc::new(AtomicU64::new(0)));
    let stream = fake
        .host()
        .open(&output(), Box::new(Numbered(flags.clone())))
        .unwrap();
    wait("ten calls", || stream.counters().read().callbacks >= 10);
    assert_eq!(
        flags.load(Ordering::Relaxed),
        0,
        "a steady clock has no flag"
    );
    fake.sim.skip(fake.speakers, 64);
    wait("the flag", || {
        flags.load(Ordering::Relaxed) == u64::from(DISCONTINUITY)
    });
    stream.close();
}

#[test]
fn a_pause_rests_the_device_and_is_no_skip() {
    let (fake, flags) = (Fake::new(), Arc::new(AtomicU64::new(0)));
    // A long period (4096 frames, 85 ms): a call is late only after 170 ms, which a busy machine's scheduler does not
    // reach, while the pause below lasts longer than that, so a pause counted as late still shows.
    fake.speakers(|d| d.block = 4096);
    let stream = fake
        .host()
        .open(&output(), Box::new(Numbered(flags.clone())))
        .unwrap();
    let frames = || stream.counters().read().frames;
    wait("the first frames", || frames() > 0);
    stream.pause().unwrap();
    assert!(
        !fake.sim.is_running(fake.speakers),
        "the device has stopped"
    );
    let at = frames();
    // The device's clock moves on while nothing plays.
    fake.sim.skip(fake.speakers, 48_000);
    thread::sleep(Duration::from_millis(400));
    stream.resume().unwrap();
    wait("frames after the pause", || frames() > at);
    assert_eq!(
        flags.load(Ordering::Relaxed),
        0,
        "no skip and no reset is reported"
    );
    assert_eq!(
        stream.counters().read().late,
        0,
        "the pause is not a late call"
    );
    fake.sim.fail(SimFailure::Start, true);
    stream.pause().unwrap();
    assert!(stream.resume().is_err());
    stream.close();
    assert!(fake.idle());
}

#[test]
fn pausing_and_resuming_twice_touch_the_device_once() {
    let fake = Fake::new();
    let stream = fake.host().open(&output(), numbered()).unwrap();
    let count = |what| fake.log().iter().filter(|l| **l == what).count();
    stream.resume().unwrap();
    assert_eq!(
        (count("start"), count("stop")),
        (1, 0),
        "a running stream is not started again"
    );
    stream.pause().unwrap();
    stream.pause().unwrap();
    assert_eq!(
        (count("start"), count("stop")),
        (1, 1),
        "a paused stream is not stopped again"
    );
    stream.resume().unwrap();
    stream.resume().unwrap();
    assert_eq!((count("start"), count("stop")), (2, 1));
    // A device that will not stop plays on, and the next pause tries again.
    fake.sim.fail(SimFailure::Stop, true);
    assert!(stream.pause().is_err());
    let at = stream.counters().read().frames;
    wait("frames after a failed pause", || {
        stream.counters().read().frames > at
    });
    fake.sim.fail(SimFailure::Stop, false);
    stream.pause().unwrap();
    assert_eq!((count("start"), count("stop")), (2, 2));
    stream.close();
}

/// One call's time and samples.
type Block = (IoTime, Vec<f32>);

/// Keeps what an input stream was given.
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Block>>>);

impl Process for Recorder {
    fn prepare(&mut self, _: &Granted) {
        self.0.lock().unwrap().reserve(100_000);
    }
    fn process(&mut self, io: &mut Io<'_>) {
        assert!(io.output.is_empty());
        // Test only: the copy allocates, so it is made outside the realtime scope's rule.
        runecraft_rt::alloc_guard::leave_realtime_for_unwind();
        self.0.lock().unwrap().push((io.time, io.input.to_vec()));
    }
}

fn input() -> OpenRequest {
    OpenRequest::new(Direction::Input)
}

#[test]
fn an_input_keeps_the_hosts_contract() {
    install_realtime_panic_hook();
    let expect = Expect::new(DeviceChoice::Default, Direction::Input, 12_345, 2, 128);
    contract::all(&Fake::new().host(), &expect);
}

#[test]
fn device_times_are_on_the_hosts_clock() {
    for (direction, channels) in [(Direction::Output, 3), (Direction::Input, 2)] {
        let fake = Fake::new();
        fake.speakers(|d| d.on_host_clock = true);
        fake.mic(|d| d.on_host_clock = true);
        let expect = Expect::new(DeviceChoice::Default, direction, 12_345, channels, 128);
        contract::device_times_are_on_the_hosts_clock(&fake.host(), &expect, || {
            runecraft_rt::clock::ticks_to_ns(runecraft_rt::clock::host_ticks())
        });
    }
}

#[test]
fn an_input_opens_only_when_the_microphone_is_allowed() {
    for (access, error) in [
        (MicrophoneAccess::NotAsked, OpenError::PermissionNeeded),
        (MicrophoneAccess::Denied, OpenError::Denied),
        (MicrophoneAccess::Restricted, OpenError::Denied),
    ] {
        let fake = Fake::new();
        fake.sim.set_microphone_access(access);
        assert_eq!(fake.host().microphone_access(), Ok(access));
        assert_eq!(fake.host().open(&input(), numbered()).unwrap_err(), error);
        assert!(
            fake.sim.calls().is_empty(),
            "nothing is opened: {:?}",
            fake.log()
        );
        // Playing needs no microphone.
        fake.host().open(&output(), numbered()).unwrap().close();
    }
}

#[test]
fn an_input_gives_its_channels_times_and_latency() {
    for (layout, channels, first) in [
        (vec![1], 1, vec![1.0]),
        (vec![2], 2, vec![1.0, 2.0]),
        (vec![1, 1], 2, vec![1.0, 2.0]),
        (vec![2, 2], 3, vec![1.0, 2.0, 3.0]),
        (vec![4], 2, vec![1.0, 2.0]),
    ] {
        let (fake, kept) = (Fake::new(), Recorder::default());
        fake.mic(|d| d.inputs = layout);
        let mut req = input();
        req.channels = Want::Require(channels);
        let stream = fake.host().open(&req, Box::new(kept.clone())).unwrap();
        let l = stream.granted().latency;
        assert_eq!(
            (
                l.input_device_frames,
                l.input_safety_frames,
                l.output_device_frames
            ),
            (Some(31 + 9), Some(17), None),
            "device and stream latency, the safety offset apart"
        );
        assert!(
            stream.granted().capture_time,
            "the device's own capture time"
        );
        assert_eq!(stream.granted().clock_domain, None, "0 means unknown");
        wait("three blocks", || kept.0.lock().unwrap().len() >= 3);
        stream.close();
        let blocks = kept.0.lock().unwrap();
        for pair in blocks.windows(2) {
            assert_eq!(pair[1].0.device_frame - pair[0].0.device_frame, 128);
            assert_eq!((pair[1].0.lost_frames, pair[1].0.flags), (0, 0));
        }
        let (time, block) = &blocks[0];
        assert_eq!(
            time.host_ns,
            runecraft_rt::clock::ticks_to_ns(1_000 + time.device_frame),
            "when it was captured"
        );
        assert_eq!(time.device_ns, Some(time.host_ns));
        for (k, frame) in block.chunks(channels.into()).enumerate() {
            let want: Vec<f32> = first.iter().map(|c| c + k as f32 / 1024.0).collect();
            assert_eq!(frame, want);
        }
    }
    let fake = Fake::new();
    let stream = fake.host().open(&output(), numbered()).unwrap();
    assert_eq!(stream.granted().clock_domain, Some(5));
    stream.close();
}

fn lose_input(oversized: Option<usize>) {
    let (fake, kept) = (Fake::new(), Recorder::default());
    fake.mic(|d| d.frames_per_call = oversized);
    let stream = fake.host().open(&input(), Box::new(kept.clone())).unwrap();
    wait("a block", || !kept.0.lock().unwrap().is_empty());
    fake.sim.skip(fake.mic, 777);
    let lost = || {
        kept.0
            .lock()
            .unwrap()
            .iter()
            .map(|b| b.0.lost_frames)
            .collect::<Vec<_>>()
    };
    wait("the loss", || lost().iter().any(|n| *n > 0));
    thread::sleep(Duration::from_millis(20));
    assert_eq!(stream.counters().read().input_discontinuities, 1);
    stream.close();
    assert_eq!(lost().iter().sum::<u64>(), 777);
    assert_eq!(lost().iter().filter(|n| **n > 0).count(), 1);
    for pair in kept.0.lock().unwrap().windows(2) {
        let (a, b) = (&pair[0], &pair[1]);
        let expected = a.0.device_frame + a.1.len() as u64 + b.0.lost_frames;
        assert_eq!(
            b.0.device_frame, expected,
            "no frame is missing or repeated"
        );
    }
}

#[test]
fn lost_input_is_counted_exactly_and_told_once() {
    lose_input(None);
}

#[test]
fn a_loss_before_an_oversized_call_is_told_once() {
    lose_input(Some(20_000));
}

#[test]
fn nothing_is_written_to_an_input_device() {
    let fake = Fake::new();
    let mut req = input();
    req.configure = Configure::MayConfigure;
    req.rate = Want::Prefer(44_100);
    let stream = fake.host().open(&req, numbered()).unwrap();
    assert_eq!(stream.granted().rate, 48_000);
    stream.close();
    req.rate = Want::Require(44_100);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::Unsupported { .. })
    ));
    assert!(fake.writes().is_empty());
}

#[test]
fn silence_is_counted_from_the_start_and_after_sound_stops() {
    let fake = Fake::new();
    fake.mic(|d| d.input_silent = true);
    let stream = fake.host().open(&input(), numbered()).unwrap();
    let silent = || stream.counters().read().input_silent_frames;
    wait("silence from the start", || silent() > 1_000);
    fake.mic(|d| d.input_silent = false);
    wait("sound", || silent() == 0);
    fake.mic(|d| d.input_silent = true);
    wait("silence after sound", || silent() > 1_000);
    stream.close();
}

#[test]
fn an_input_that_stops_being_called_is_lost_but_a_paused_one_is_not() {
    let fake = Fake::new();
    let host = fake.host();
    let (sink, events) = EventSink::channel(8);
    let _watch = host.watch(sink).unwrap();
    let stream = host.open(&input(), numbered()).unwrap();
    wait("a call", || stream.counters().read().callbacks > 2);
    stream.pause().unwrap();
    assert!(
        events.recv_timeout(Duration::from_millis(1_500)).is_err(),
        "a pause is not a loss"
    );
    let at = stream.counters().read().callbacks;
    stream.resume().unwrap();
    wait("a call after the pause", || {
        stream.counters().read().callbacks > at
    });
    assert!(!stream.is_stopped());
    fake.mic(|d| d.stalled = true);
    assert_eq!(
        events.recv_timeout(Duration::from_secs(10)).unwrap(),
        Event::Lost(DeviceId("sim-7".into()))
    );
    assert!(stream.is_stopped());
    stream.close();
}

const REFUSES: [MicrophoneAccess; 3] = [
    MicrophoneAccess::NotAsked,
    MicrophoneAccess::Denied,
    MicrophoneAccess::Restricted,
];

#[test]
fn playing_switches_the_devices_inputs_off() {
    for access in REFUSES {
        let fake = Fake::new();
        fake.sim.set_microphone_access(access);
        fake.speakers(|d| d.inputs = vec![2, 1]);
        let stream = fake.host().open(&output(), numbered()).unwrap();
        wait("sound", || fake.heard().contains(&1.0));
        stream.pause().unwrap();
        // The device changed during the pause: its new streams are on.
        fake.speakers(|d| d.inputs = vec![2, 2, 2]);
        stream.resume().unwrap();
        assert!(
            fake.sim.is_running(fake.speakers)
                && fake.sim.switched_off(fake.speakers) == 3
                && !fake.sim.microphone_prompted()
        );
        stream.close();
    }
}

#[test]
fn an_input_leaves_the_devices_outputs_off() {
    let (fake, kept) = (Fake::new(), Recorder::default());
    fake.mic(|d| d.outputs = vec![2]);
    let stream = fake.host().open(&input(), Box::new(kept.clone())).unwrap();
    wait("a block", || !kept.0.lock().unwrap().is_empty());
    assert_eq!(fake.sim.switched_off(fake.mic), 1);
    stream.close();
    // Outputs that stay on ask nobody for anything, so they do not stop a recording.
    fake.sim.fail(SimFailure::SwitchOff, true);
    fake.host().open(&input(), numbered()).unwrap().close();
}

#[test]
fn a_device_without_the_other_direction_is_told_nothing() {
    let fake = Fake::new();
    fake.host().open(&output(), numbered()).unwrap().close();
    fake.host().open(&input(), numbered()).unwrap().close();
    assert!(!fake.log().contains(&"switch off"));
}

#[test]
fn an_output_plays_even_if_its_inputs_stay_on() {
    for access in REFUSES {
        let fake = Fake::new();
        fake.sim.set_microphone_access(access);
        fake.speakers(|d| d.inputs = vec![2]);
        fake.sim.fail(SimFailure::SwitchOff, true);
        let host = fake.host();
        let (sink, events) = EventSink::channel(8);
        let _watch = host.watch(sink).unwrap();
        let stream = host.open(&output(), numbered()).unwrap();
        let told = stream.granted().fallback.clone().unwrap();
        assert!(told.contains("inputs could not be switched off"), "{told}");
        assert!(
            fake.sim.microphone_prompted(),
            "on a real Mac, the system would ask"
        );
        wait("sound", || fake.heard().contains(&1.0));
        stream.pause().unwrap();
        stream.resume().unwrap();
        fake.speakers(|d| d.inputs = vec![2, 2]);
        assert!(
            events.recv_timeout(Duration::from_millis(300)).is_err(),
            "told once"
        );
        assert!(!stream.is_stopped());
        stream.close();
    }
}

#[test]
fn inputs_that_appear_while_playing_are_switched_off_or_told_once() {
    let fake = Fake::new();
    fake.sim.set_microphone_access(MicrophoneAccess::NotAsked);
    let host = fake.host();
    let (sink, events) = EventSink::channel(8);
    let _watch = host.watch(sink).unwrap();
    let stream = host.open(&output(), numbered()).unwrap();
    assert_eq!(stream.granted().fallback, None);
    fake.speakers(|d| d.inputs = vec![2]);
    wait("the new input to be off", || {
        fake.sim.switched_off(fake.speakers) == 1
    });
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        fake.log().iter().filter(|l| **l == "switch off").count(),
        1,
        "once for each change"
    );
    fake.speakers(|d| d.inputs = vec![2, 2]);
    fake.sim.fail(SimFailure::SwitchOff, true);
    let event = events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        matches!(&event, Event::Changed { what: Change::Other(w), .. } if w.contains("microphone")),
        "{event:?}"
    );
    assert_eq!(
        fake.sim.switched_off(fake.speakers),
        0,
        "the device's new streams are on"
    );
    fake.speakers(|d| d.inputs = vec![2, 2, 2]);
    assert!(
        events.recv_timeout(Duration::from_millis(300)).is_err(),
        "told once"
    );
    assert!(
        !stream.is_stopped() && fake.sim.is_running(fake.speakers),
        "it plays on"
    );
    stream.close();
}

fn speakers(host: &CoreAudioHost) -> aethergate::DeviceInfo {
    let devices = host.devices().unwrap();
    devices.into_iter().find(|d| d.id.0 == SPEAKERS).unwrap()
}

#[test]
fn a_device_says_what_its_sound_comes_out_of() {
    for (terminal, source, want) in [
        (Some(*b"spkr"), None, Terminal::Speaker),
        (Some(*b"hdph"), Some(*b"ispk"), Terminal::Headphones),
        (None, Some(*b"ispk"), Terminal::Speaker),
        (None, Some(*b"hdpn"), Terminal::Headphones),
        (Some(*b"hdmi"), None, Terminal::Digital),
        (None, None, Terminal::Unknown),
        (Some(*b"what"), Some(*b"what"), Terminal::Unknown),
    ] {
        let fake = Fake::new();
        fake.speakers(|d| (d.output_terminal, d.output_source) = (terminal, source));
        assert_eq!(speakers(&fake.host()).terminal, want);
    }
    let fake = Fake::new();
    let mic = fake
        .host()
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.id.0 == MICROPHONE);
    assert_eq!(mic.unwrap().terminal, Terminal::Microphone);
}

#[test]
fn another_process_on_a_device_is_seen_but_never_named_and_ours_is_not_counted() {
    let fake = Fake::new();
    let host = fake.host();
    assert_eq!(speakers(&host).in_use_elsewhere, Some(false));
    fake.speakers(|d| d.running_elsewhere = true);
    assert_eq!(speakers(&host).in_use_elsewhere, Some(true));
    fake.speakers(|d| d.running_elsewhere = false);
    // With a stream of ours open, the device's flag cannot tell ours from another's.
    let stream = host.open(&output(), numbered()).unwrap();
    assert_eq!(speakers(&host).in_use_elsewhere, None);
    stream.close();
    assert_eq!(speakers(&host).in_use_elsewhere, Some(false));
}

#[test]
fn channels_are_named_by_the_device_or_numbered() {
    let fake = Fake::new();
    fake.speakers(|d| d.outputs = vec![4]);
    let host = fake.host();
    let id = DeviceId(SPEAKERS.into());
    let names = host.channel_names(&id, Direction::Output).unwrap();
    assert_eq!(names, ["Main L", "Output 2", "Output 3", "Output 4"]);
    let mic = DeviceId(MICROPHONE.into());
    assert_eq!(
        host.channel_names(&mic, Direction::Input).unwrap(),
        ["Input 1"]
    );
    fake.mic(|d| (d.inputs, d.input_channel_names) = (vec![2], vec!["Front".into()]));
    assert_eq!(
        host.channel_names(&mic, Direction::Input).unwrap(),
        ["Front", "Input 2"],
        "the device's own input names, numbered where it has none"
    );
    let none = DeviceId("sim-none".into());
    assert!(matches!(
        host.channel_names(&none, Direction::Output),
        Err(HostError::NoSuchDevice)
    ));
}

#[test]
fn at_most_takes_the_devices_own_value_or_refuses_above_it() {
    let fake = Fake::new();
    let mut req = output();
    req.period_frames = Want::AtMost(512);
    let stream = fake.host().open(&req, numbered()).unwrap();
    assert_eq!(
        stream.granted().period_frames,
        128,
        "the device's own block"
    );
    stream.close();
    req.period_frames = Want::AtMost(64);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::Unsupported { .. })
    ));
    req.period_frames = Want::AtMost(16);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::BelowFloor { .. })
    ));
    req.period_frames = Want::Any;
    req.rate = Want::AtMost(96_000);
    let stream = fake.host().open(&req, numbered()).unwrap();
    assert_eq!(stream.granted().rate, 48_000);
    stream.close();
    req.rate = Want::AtMost(44_100);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::Unsupported { .. })
    ));
    req.rate = Want::Any;
    req.channels = Want::AtMost(1);
    let stream = fake.host().open(&req, numbered()).unwrap();
    assert_eq!(stream.granted().channels, 1);
    stream.close();
    req.channels = Want::AtMost(0);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::Unsupported { .. })
    ));
    assert!(fake.writes().is_empty(), "nothing is written to the device");
}

#[test]
fn each_device_says_which_directions_it_is_the_default_for() {
    let fake = Fake::new();
    let mut duplex = SimDevice::output("duplex", "Simulated duplex", 2);
    duplex.inputs = vec![2];
    let duplex = fake.sim.add(duplex);
    let host = fake.host();
    let by = |id: &str| {
        host.devices()
            .unwrap()
            .into_iter()
            .find(|d| d.id.0 == id)
            .unwrap()
    };
    assert_eq!(by(SPEAKERS).default_for, [Direction::Output]);
    assert_eq!(by(MICROPHONE).default_for, [Direction::Input]);
    assert!(by("duplex").default_for.is_empty() && !by("duplex").is_default);
    fake.sim.set_default(Direction::Output, Some(duplex));
    // The default output, with inputs, beside another default input: told apart.
    assert_eq!(by("duplex").default_for, [Direction::Output]);
    assert_eq!(by(MICROPHONE).default_for, [Direction::Input]);
    fake.sim.set_default(Direction::Input, Some(duplex));
    assert_eq!(
        by("duplex").default_for,
        [Direction::Output, Direction::Input]
    );
}

#[test]
fn current_reads_the_latency_and_clock_domain_without_opening() {
    let fake = Fake::new();
    let host = fake.host();
    let out = host
        .current(&DeviceChoice::Default, Direction::Output)
        .unwrap();
    let l = out.latency;
    assert_eq!(
        (
            l.output_device_frames,
            l.output_safety_frames,
            l.buffer_frames,
            out.clock_domain
        ),
        (Some(31 + 9), Some(17), Some(128), Some(5))
    );
    let mic = host
        .current(&DeviceChoice::Default, Direction::Input)
        .unwrap();
    let l = mic.latency;
    assert_eq!(
        (
            l.input_device_frames,
            l.input_safety_frames,
            mic.clock_domain
        ),
        (Some(31 + 9), Some(17), None),
        "0 is an unknown domain"
    );
    assert_eq!(
        (mic.shared_cycle, mic.server_mediated),
        (Some(true), Some(false)),
        "as an open would grant them"
    );
    assert!(
        fake.sim.calls().is_empty(),
        "nothing was opened: {:?}",
        fake.sim.calls()
    );
}

/// Events until `want`, or a panic after ten seconds.
fn until(events: &std::sync::mpsc::Receiver<Event>, want: &Event) {
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(10) {
        if events.recv_timeout(Duration::from_secs(10)).as_ref() == Ok(want) {
            return;
        }
    }
    panic!("never posted: {want:?}");
}

#[test]
fn a_manual_device_calls_its_stream_only_when_told() {
    let sim = SimulatedCoreAudio::new(Drive::Manual);
    let speakers = sim.add(SimDevice::builtin_speakers("speakers"));
    sim.set_default(Direction::Output, Some(speakers));
    let stream = CoreAudioHost::simulated(&sim)
        .open(&output(), numbered())
        .unwrap();
    thread::sleep(Duration::from_millis(30));
    assert_eq!(stream.counters().read().frames, 0, "no call untold");
    // The first call on a new IO thread is the priming call: silence, before the stream's callback runs.
    assert!(sim.cycle(speakers));
    assert_eq!(sim.heard(speakers), [0.0; 256]);
    assert!(sim.cycle(speakers));
    assert_eq!(sim.heard(speakers), [1.0, 2.0].repeat(128));
    assert!(stream.counters().read().frames >= 128);
    stream.close();
    assert!(!sim.cycle(speakers), "a closed stream is not called");
}

#[test]
fn a_named_device_opens_and_an_unplugged_one_is_lost_and_gone() {
    let fake = Fake::new();
    let usb = fake
        .sim
        .add(SimDevice::output("usb", "Simulated interface", 4));
    let host = fake.host();
    let (sink, events) = EventSink::channel(8);
    let _watch = host.watch(sink).unwrap();
    let mut req = output();
    req.device = DeviceChoice::Id(DeviceId("usb".into()));
    let stream = host.open(&req, numbered()).unwrap();
    let g = stream.granted();
    assert_eq!((g.device.0.as_str(), g.channels), ("usb", 4));
    wait("its sound", || fake.sim.heard(usb).contains(&4.0));
    assert!(fake.heard().is_empty(), "the default plays nothing");
    fake.sim.unplug(usb);
    until(&events, &Event::Lost(DeviceId("usb".into())));
    assert!(stream.is_stopped());
    stream.close();
    let listed = host.devices().unwrap();
    assert!(listed.iter().all(|d| d.id.0 != "usb"), "{listed:?}");
}

#[test]
fn moving_the_default_output_is_posted() {
    let fake = Fake::new();
    let usb = fake
        .sim
        .add(SimDevice::output("usb", "Simulated interface", 2));
    let host = fake.host();
    let (sink, events) = EventSink::channel(8);
    let _watch = host.watch(sink).unwrap();
    fake.sim.set_default(Direction::Output, Some(usb));
    until(
        &events,
        &Event::DefaultChanged {
            direction: Direction::Output,
        },
    );
    let default = host
        .devices()
        .unwrap()
        .into_iter()
        .find(|d| d.is_default && d.output_channels.is_some());
    assert_eq!(default.unwrap().id.0, "usb");
}

#[test]
fn a_failed_rate_write_refuses_the_open_once() {
    let fake = Fake::new();
    let mut req = output();
    req.rate = Want::Require(44_100);
    req.configure = Configure::MayConfigure;
    fake.sim.fail_once(SimFailure::SetRate);
    assert!(matches!(
        fake.host().open(&req, numbered()),
        Err(OpenError::RateNotSet { rate: 44_100, .. })
    ));
    assert_eq!(fake.speakers(|d| d.rate), 48_000, "the rate did not move");
    assert!(fake.idle());
    let stream = fake.host().open(&req, numbered()).unwrap();
    assert_eq!(stream.granted().rate, 44_100);
    stream.close();
    assert_eq!(fake.writes()[0], 44_100);
}

/// A host alone, and every other test here, loads nothing.
#[cfg(target_os = "macos")]
#[test]
fn coreaudio_is_loaded_only_when_a_device_is_asked_for() {
    let _host = CoreAudioHost::new();
    assert!(!crate::sys::coreaudio_is_loaded());
}

/// The simulated devices, as the contract's scripted checks drive them: the default one in a direction, and another
/// that takes its place.
struct SimBench {
    fake: Fake,
    host: CoreAudioHost,
    dir: Direction,
    other: SimId,
}

impl SimBench {
    fn new(dir: Direction) -> SimBench {
        let fake = Fake::new();
        let other = fake.sim.add(if dir == Direction::Input {
            SimDevice::input("sim-8", "Simulated headset", 1)
        } else {
            SimDevice::output("sim-8", "Simulated headphones", 2)
        });
        let host = fake.host();
        SimBench {
            fake,
            host,
            dir,
            other,
        }
    }

    fn first(&self) -> SimId {
        if self.dir == Direction::Input {
            self.fake.mic
        } else {
            self.fake.speakers
        }
    }
}

impl contract::Bench for SimBench {
    type Host = CoreAudioHost;
    fn host(&self) -> &CoreAudioHost {
        &self.host
    }
    fn end_while_listed(&self) {
        self.fake.sim.edit(self.first(), |d| d.rate = 44_100);
    }
    fn unplug(&self) {
        self.fake.sim.unplug(self.first());
        self.fake.sim.set_default(self.dir, Some(self.other));
    }
    fn starts(&self) -> Option<u64> {
        let calls = self.fake.sim.calls();
        let starts = calls.iter().filter(|c| matches!(c, SimCall::Start(_)));
        Some(starts.count() as u64)
    }
}

/// The contract's checks on a scripted device: why a broken stream ended, and that a held one rests.
#[test]
fn a_changed_device_keeps_the_contract() {
    for (dir, channels) in [(Direction::Output, 3), (Direction::Input, 2)] {
        let expect = Expect::new(DeviceChoice::Default, dir, 22_050, channels, 512);
        contract::all_scripted(|| SimBench::new(dir), &expect);
    }
}

/// A stream on the first default of a bench, opened to be recreated, and the events of its host.
struct Following {
    bench: SimBench,
    stream: Stream,
    events: std::sync::mpsc::Receiver<Event>,
    flags: Arc<AtomicU64>,
    _watch: Watch,
}

impl Following {
    fn with(
        dir: Direction,
        after: AfterLoss,
        ask: impl FnOnce(&SimBench, &mut OpenRequest),
    ) -> Following {
        let bench = SimBench::new(dir);
        let (sink, events) = EventSink::channel(64);
        let watch = bench.host.watch(sink).unwrap();
        let mut request = OpenRequest::new(dir);
        request.on_change = OnChange::Recreate {
            after_lost_default: after,
        };
        ask(&bench, &mut request);
        let flags = Arc::new(AtomicU64::new(0));
        let process = Box::new(Numbered(flags.clone()));
        let stream = bench.host.open(&request, process).unwrap();
        let f = Following {
            bench,
            stream,
            events,
            flags,
            _watch: watch,
        };
        f.plays_on("the first calls");
        f
    }

    fn new(dir: Direction, after: AfterLoss) -> Following {
        Following::with(dir, after, |_, _| {})
    }

    fn sim(&self) -> &SimulatedCoreAudio {
        &self.bench.fake.sim
    }

    fn plays_on(&self, what: &str) {
        let at = self.stream.counters().read().frames;
        wait(what, || self.stream.counters().read().frames > at);
    }

    /// The next new grant and its cause.
    fn regranted(&self) -> (Granted, Event) {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left).expect("a new grant") {
                Event::Regranted { granted, cause, .. } => return (*granted, *cause),
                _ => assert!(!self.stream.is_stopped(), "the stream ended"),
            }
        }
    }

    /// No other new grant and no end within `time`.
    fn stays_as_it_is(&self, time: Duration) {
        thread::sleep(time);
        assert_eq!(self.stream.ended_by(), None);
        let more = |e: &Event| matches!(e, Event::Regranted { .. });
        assert!(!self.events.try_iter().any(|e| more(&e)), "opened again");
    }

    fn lost(&self) -> Event {
        Event::Lost(self.stream.granted().device.clone())
    }

    fn close(self) {
        let sim = self.sim().clone();
        self.stream.close();
        assert!(self.bench.fake.idle());
        assert_eq!(sim.io_procs(self.bench.other), 0);
        assert!(!sim.listening(self.bench.other));
    }
}

#[test]
fn a_changed_rate_opens_the_stream_again() {
    let f = Following::new(Direction::Output, AfterLoss::Hold);
    f.bench.fake.speakers(|d| d.rate = 44_100);
    let (granted, cause) = f.regranted();
    let rate = Change::Rate(44_100);
    assert!(matches!(cause, Event::Changed { what, .. } if what == rate));
    assert_eq!((granted.rate, granted.generation), (44_100, 1));
    assert_eq!(f.stream.grant(), granted);
    assert_eq!(f.stream.granted().rate, 48_000, "the first grant is kept");
    assert!(!f.stream.is_held());
    f.plays_on("calls at the new rate");
    let flags = u64::from(CLOCK_RESET | DISCONTINUITY);
    assert_eq!(f.flags.load(Ordering::Relaxed), flags);
    f.close();
}

/// A Mac whose headphone socket and speaker are one device: the plug is in the socket.
fn in_the_socket(bench: &SimBench) {
    bench.fake.speakers(|d| d.output_source = Some(*b"hdpn"));
}

#[test]
fn a_plug_pulled_out_of_the_speakers_own_device_is_a_loss() {
    let ask = |bench: &SimBench, _: &mut OpenRequest| in_the_socket(bench);
    let f = Following::with(Direction::Output, AfterLoss::Hold, ask);
    let frames = || f.stream.counters().read().frames;
    f.bench.fake.speakers(|d| d.output_source = Some(*b"ispk"));
    let pulled = frames();
    let (granted, cause) = f.regranted();
    assert_eq!(cause, f.lost());
    assert_eq!(granted.device, f.stream.granted().device, "the same device");
    assert!(f.stream.is_held());
    thread::sleep(Duration::from_millis(50));
    // A call that was under way when the plug came out may end.
    let heard = frames() - pulled;
    assert!(heard <= 128, "{heard} frames for the speaker");
    f.stream.release_hold();
    f.plays_on("the speaker, once the app wants it");
    // The plug goes back in.
    in_the_socket(&f.bench);
    f.stays_as_it_is(Duration::from_millis(250));
    f.plays_on("the headphones");
    f.close();
}

#[test]
fn a_pulled_plug_is_a_loss_for_a_held_stream_only() {
    let ask = |bench: &SimBench, _: &mut OpenRequest| in_the_socket(bench);
    for (after, now) in [(AfterLoss::Continue, b"ispk"), (AfterLoss::Hold, b"line")] {
        let f = Following::with(Direction::Output, after, ask);
        f.bench.fake.speakers(|d| d.output_source = Some(*now));
        f.stays_as_it_is(Duration::from_millis(250));
        assert!(!f.stream.is_held());
        f.plays_on("calls with another source");
        f.close();
    }
}

#[test]
fn a_stream_takes_another_apps_rate_when_they_would_change_it_for_ever() {
    let ask = |_: &SimBench, r: &mut OpenRequest| {
        (r.rate, r.configure) = (Want::Prefer(48_000), Configure::MayConfigure);
    };
    let f = Following::with(Direction::Output, AfterLoss::Hold, ask);
    let others = || f.bench.fake.speakers(|d| d.rate = 44_100);
    others();
    assert_eq!(f.regranted().0.rate, 48_000, "its own rate once more");
    others();
    let (granted, _) = f.regranted();
    assert_eq!(granted.rate, 44_100, "the other app's");
    assert!(granted.fallback.unwrap().contains("44100 Hz is taken"));
    assert_eq!(f.bench.fake.writes(), [48_000]);
    f.plays_on("calls at the other app's rate");
    // Much later it is no longer a quarrel.
    thread::sleep(Duration::from_millis(2_100));
    f.bench.fake.speakers(|d| d.rate = 48_000);
    assert_eq!(f.regranted().0.rate, 48_000);
    others();
    assert_eq!(f.regranted().0.rate, 48_000);
    assert_eq!(f.bench.fake.writes(), [48_000, 48_000]);
    f.close();
}

#[test]
fn a_required_rate_that_another_app_keeps_changing_ends_the_stream() {
    let ask = |_: &SimBench, r: &mut OpenRequest| {
        (r.rate, r.configure) = (Want::Require(48_000), Configure::MayConfigure);
    };
    let f = Following::with(Direction::Output, AfterLoss::Hold, ask);
    f.bench.fake.speakers(|d| d.rate = 44_100);
    assert_eq!(f.regranted().0.rate, 48_000);
    f.bench.fake.speakers(|d| d.rate = 44_100);
    wait("the end of the stream", || f.stream.is_stopped());
    let why = f.stream.ended_by();
    assert!(matches!(why, Some(Event::Changed { what, .. }) if what == Change::Rate(44_100)));
    f.close();
}

#[test]
fn a_paused_stream_stays_paused_on_its_new_device() {
    for dir in [Direction::Output, Direction::Input] {
        let f = Following::new(dir, AfterLoss::Hold);
        f.stream.pause().unwrap();
        let starts = contract::Bench::starts(&f.bench);
        f.sim().set_default(dir, Some(f.bench.other));
        let (granted, cause) = f.regranted();
        assert_eq!(granted.device, DeviceId("sim-8".into()));
        assert_eq!(cause, Event::DefaultChanged { direction: dir });
        f.stays_as_it_is(Duration::from_millis(300));
        assert_eq!(contract::Bench::starts(&f.bench), starts, "started");
        f.stream.resume().unwrap();
        f.plays_on("calls after the pause");
        assert_eq!(contract::Bench::starts(&f.bench), starts.map(|n| n + 1));
        assert!(f.sim().is_running(f.bench.other));
        f.close();
    }
}

/// The default moves first, and the device goes away a moment later: headphones that are pulled out.
#[test]
fn a_device_that_leaves_after_the_default_moved_is_lost() {
    for dir in [Direction::Output, Direction::Input] {
        let f = Following::new(dir, AfterLoss::Hold);
        f.sim().set_default(dir, Some(f.bench.other));
        thread::sleep(Duration::from_millis(120));
        f.sim().unplug(f.bench.first());
        assert_eq!(f.regranted().1, f.lost());
        assert!(f.stream.is_held());
        f.stays_as_it_is(Duration::from_millis(300));
        assert!(
            !f.sim().is_running(f.bench.other),
            "nothing starts by itself"
        );
        f.stream.release_hold();
        f.plays_on("calls after the hold");
        f.close();
    }
}

#[test]
fn a_moved_default_is_followed_and_never_held() {
    for after in [AfterLoss::Hold, AfterLoss::Continue] {
        let f = Following::new(Direction::Output, after);
        f.sim().set_default(Direction::Output, Some(f.bench.other));
        let direction = Direction::Output;
        assert_eq!(f.regranted().1, Event::DefaultChanged { direction });
        assert!(!f.stream.is_held());
        f.plays_on("calls on the new default");
        assert!(f.sim().is_running(f.bench.other));
        f.stays_as_it_is(Duration::from_millis(300));
        f.close();
    }
}

/// The device goes away first, and the system names another default a moment later.
#[test]
fn a_lost_device_waits_for_the_next_default() {
    for after in [AfterLoss::Hold, AfterLoss::Continue] {
        let f = Following::new(Direction::Output, after);
        f.sim().unplug(f.bench.fake.speakers);
        thread::sleep(Duration::from_millis(300));
        f.sim().set_default(Direction::Output, Some(f.bench.other));
        assert_eq!(f.regranted().1, f.lost());
        assert_eq!(f.stream.is_held(), after == AfterLoss::Hold);
        f.stream.release_hold();
        f.plays_on("calls on the next default");
        f.close();
    }
}

#[test]
fn without_another_device_the_stream_ends_as_lost() {
    let f = Following::new(Direction::Output, AfterLoss::Hold);
    f.sim().unplug(f.bench.fake.speakers);
    f.sim().set_default(Direction::Output, None);
    wait("the end of the stream", || f.stream.is_stopped());
    assert_eq!(f.stream.ended_by(), Some(f.lost()));
    f.close();
}

/// Only the rate had changed when the stream began to leave its device, which then goes away before it has stopped.
#[test]
fn a_device_lost_while_its_stream_is_opened_again_holds_it() {
    let f = Following::new(Direction::Output, AfterLoss::Hold);
    f.bench.fake.speakers(|d| {
        d.stop_takes = Duration::from_millis(500);
        d.rate = 44_100;
    });
    let stops = |c: &SimCall| matches!(c, SimCall::Stop(_));
    wait("the stop", || f.sim().calls().iter().any(stops));
    contract::Bench::unplug(&f.bench);
    assert_eq!(f.regranted().1, f.lost());
    assert!(f.stream.is_held());
    f.stays_as_it_is(Duration::from_millis(300));
    assert!(!f.sim().is_running(f.bench.other));
    f.close();
}

#[test]
fn a_device_that_will_not_stop_ends_its_stream() {
    let f = Following::new(Direction::Output, AfterLoss::Continue);
    f.bench.fake.speakers(|d| {
        d.stop_takes = Duration::from_secs(4);
        d.rate = 44_100;
    });
    let stops = |c: &SimCall| matches!(c, SimCall::Stop(_));
    wait("the stop", || f.sim().calls().iter().any(stops));
    let began = Instant::now();
    wait("the end of the stream", || f.stream.is_stopped());
    let took = began.elapsed();
    assert!(took < Duration::from_secs(3), "looked alive for {took:?}");
    assert_eq!(f.stream.ended_by(), Some(f.lost()));
    f.close();
}

#[test]
fn an_input_at_rest_is_not_a_lost_one() {
    let f = Following::new(Direction::Input, AfterLoss::Hold);
    contract::Bench::unplug(&f.bench);
    f.regranted();
    f.stays_as_it_is(Duration::from_millis(1_600));
    assert!(f.stream.is_held());
    f.stream.release_hold();
    f.plays_on("calls after the hold");
    f.close();
}

/// Some wireless microphones need many seconds for their first call, also when a stream moves to them.
#[test]
fn a_reopened_input_may_start_as_slowly_as_the_first() {
    let slow = |b: &SimBench, _: &mut OpenRequest| {
        b.fake.sim.edit(b.other, |d| d.stalled = true);
    };
    let f = Following::with(Direction::Input, AfterLoss::Continue, slow);
    contract::Bench::unplug(&f.bench);
    f.regranted();
    f.stays_as_it_is(Duration::from_millis(1_600));
    f.sim().edit(f.bench.other, |d| d.stalled = false);
    f.plays_on("calls from the slow microphone");
    f.close();
}

/// Takes some of every call's time, so that a stop often meets a call.
struct Busy(Arc<AtomicU64>);

impl Process for Busy {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(3) {
            std::hint::spin_loop();
        }
        io.output.fill(1.0);
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// The device is called without a pause from a thread that nothing stops, so a call is under way at nearly every stop, and
/// goes on after it. The allocation guard watches each whole call.
#[test]
fn a_stream_is_opened_again_while_its_callback_runs() {
    let sim = SimulatedCoreAudio::new(Drive::Manual);
    let dev = sim.add(SimDevice::output("sim-1", "Simulated speakers", 2));
    sim.set_default(Direction::Output, Some(dev));
    let host = CoreAudioHost::simulated(&sim);
    let (sink, events) = EventSink::channel(64);
    let _watch = host.watch(sink).unwrap();
    let calls = Arc::new(AtomicU64::new(0));
    let mut request = output();
    request.on_change = OnChange::recreate();
    let process = Box::new(Busy(calls.clone()));
    let stream = host.open(&request, process).unwrap();
    let done = Arc::new(AtomicU64::new(0));
    let (ends, called) = (done.clone(), sim.clone());
    let device = thread::spawn(move || {
        while ends.load(Ordering::Relaxed) == 0 {
            if !called.cycle(dev) {
                thread::yield_now();
            }
        }
    });
    for n in 1..=40 {
        let rate = if n % 2 == 0 { 48_000 } else { 44_100 };
        sim.edit(dev, |d| d.rate = rate);
        let new = |e| matches!(e, Event::Regranted { granted, .. } if granted.generation == n);
        let wait_for = Duration::from_secs(10);
        while !new(events.recv_timeout(wait_for).expect("a new grant")) {
            assert!(!stream.is_stopped(), "ended at the {n}th change");
        }
        let at = calls.load(Ordering::Relaxed);
        wait("calls on the new grant", || {
            calls.load(Ordering::Relaxed) > at
        });
    }
    let read = stream.counters().read();
    assert_eq!((read.regrants, read.panics), (40, 0));
    stream.close();
    done.store(1, Ordering::Relaxed);
    device.join().unwrap();
    assert_eq!(sim.io_procs(dev), 0);
}

/// Asks the host something in `prepare`.
struct Asks(Arc<CoreAudioHost>, Arc<AtomicU64>);

impl Process for Asks {
    fn prepare(&mut self, _: &Granted) {
        let default = DeviceChoice::Default;
        assert!(self.0.current(&default, Direction::Output).is_ok());
        self.1.fetch_add(1, Ordering::Relaxed);
    }
    fn process(&mut self, io: &mut Io<'_>) {
        io.output.fill(0.0);
    }
}

#[test]
fn an_app_may_ask_the_host_while_it_prepares() {
    let fake = Fake::new();
    let host = Arc::new(fake.host());
    let prepared = Arc::new(AtomicU64::new(0));
    let mut request = output();
    request.on_change = OnChange::recreate();
    let process = Box::new(Asks(host.clone(), prepared.clone()));
    let stream = host.open(&request, process).unwrap();
    fake.speakers(|d| d.rate = 44_100);
    wait("the second prepare", || {
        prepared.load(Ordering::Relaxed) == 2
    });
    stream.close();
    assert!(fake.idle());
}

struct Refuses;

impl Process for Refuses {
    fn prepare(&mut self, _: &Granted) {
        panic!("this app cannot be prepared");
    }
    fn process(&mut self, _: &mut Io<'_>) {}
}

#[test]
fn an_open_whose_prepare_panics_leaves_nothing() {
    let fake = Fake::new();
    let host = fake.host();
    let mut request = output();
    (request.rate, request.configure) = (Want::Prefer(44_100), Configure::MayConfigure);
    let open = std::panic::AssertUnwindSafe(|| host.open(&request, Box::new(Refuses)));
    assert!(std::panic::catch_unwind(open).is_err());
    assert!(fake.idle());
    assert_eq!(fake.writes(), [44_100, 48_000], "the rate is put back");
    host.open(&output(), numbered()).unwrap().close();
}
