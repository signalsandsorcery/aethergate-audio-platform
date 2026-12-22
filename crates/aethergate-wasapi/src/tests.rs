//! The whole backend on a simulated WASAPI: the generic contract, negotiation, the privacy refusal, losses, silence,
//! formats, splitting, a lost and a stalled endpoint, the device watch, and a stream opened again after a format
//! change, a moved default and a lost default.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aethergate::contract::{self, Expect};
use aethergate::{
    AfterLoss, CLOCK_RESET, Change, DISCONTINUITY, DeviceChoice, DeviceId, Direction, Event,
    EventSink, Granted, Host, Io, LOST_ESTIMATED, Mode, OnChange, OpenError, OpenRequest, Process,
    RoleReport, Stream, Terminal, Transport, Want,
};

use crate::MicrophoneAccess;
use crate::api::{
    Api, ApiError, Capture, Endpoint, FLAG_DISCONTINUITY, FLAG_SILENT, FLAG_TIMESTAMP_ERROR,
    Format, Packet, Shape, Woke,
};
use crate::convert::to_f32;
use crate::host::HostOf;

const MIC: &str = "{0.0.1.00000000}.{mic}";
const USB: &str = "{0.0.1.00000000}.{usb}";

/// One scripted packet.
#[derive(Clone)]
struct Pkt {
    frames: u32,
    flags: u32,
    position: u64,
    data: Vec<u8>,
}

/// The simulated device's state, shared by the host and its captures.
struct Dev {
    endpoints: Mutex<Vec<Endpoint>>,
    default: Mutex<Option<String>>,
    shape: Mutex<Shape>,
    access: Mutex<MicrophoneAccess>,
    /// Scripted packets, delivered first, one per wake.
    script: Mutex<VecDeque<Pkt>>,
    /// After the script: a period of the steady test signal per wake.
    steady: AtomicBool,
    /// After this many packets in all, `next` fails with the queued error, once.
    fail_after: Mutex<Option<(u64, ApiError)>>,
    /// How many times a client was started.
    starts: AtomicU32,
    /// Opening fails with this.
    open_fails: Mutex<Option<ApiError>>,
    opens: AtomicU32,
    packets: AtomicU64,
}

#[derive(Clone)]
struct Sim(Arc<Dev>);

fn f32_bytes(v: f32, samples: usize) -> Vec<u8> {
    std::iter::repeat_n(v.to_le_bytes(), samples)
        .flatten()
        .collect()
}

impl Sim {
    fn new() -> Sim {
        Sim(Arc::new(Dev {
            endpoints: Mutex::new(vec![
                Endpoint {
                    id: MIC.into(),
                    name: "Microphone (Lab)".into(),
                    transport: Transport::BuiltIn,
                    terminal: Terminal::Microphone,
                },
                Endpoint {
                    id: USB.into(),
                    name: "Line (Lab USB)".into(),
                    transport: Transport::Usb,
                    terminal: Terminal::Line,
                },
            ]),
            default: Mutex::new(Some(MIC.into())),
            shape: Mutex::new(Shape {
                rate: 48_000,
                channels: 2,
                format: Format::F32,
                period_frames: 480,
            }),
            access: Mutex::new(MicrophoneAccess::Allowed),
            script: Mutex::new(VecDeque::new()),
            steady: AtomicBool::new(true),
            fail_after: Mutex::new(None),
            starts: AtomicU32::new(0),
            open_fails: Mutex::new(None),
            opens: AtomicU32::new(0),
            packets: AtomicU64::new(0),
        }))
    }

    fn scripted(packets: Vec<Pkt>) -> Sim {
        let s = Sim::new();
        s.0.steady.store(false, Ordering::SeqCst);
        *s.0.script.lock().unwrap() = packets.into();
        s
    }
}

/// How long before it is read a simulated packet was captured: 25 ms.
const AGE_100NS: u64 = 250_000;

struct SimCapture {
    dev: Arc<Dev>,
    shape: Shape,
    buffer: u32,
    running: bool,
    position: u64,
    cur: Vec<u8>,
    ready: bool,
    /// The client has been stopped at least once.
    stopped: bool,
    /// The next steady packet is the first after a restart.
    restarted: bool,
}

/// How far the simulated device's position moves on while its client is stopped.
const STOPPED_FRAMES: u64 = 4_800;

impl Capture for SimCapture {
    fn buffer_frames(&self) -> u32 {
        self.buffer
    }
    // The worst a real endpoint may do across a stop the app asked for: its position keeps counting, and the first
    // packet after the restart carries the discontinuity flag (which is undefined there).
    fn start(&mut self) -> Result<(), ApiError> {
        if std::mem::take(&mut self.stopped) {
            self.position += STOPPED_FRAMES;
            self.restarted = true;
        }
        self.running = true;
        self.dev.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn stop(&mut self) -> Result<(), ApiError> {
        self.running = false;
        self.stopped = true;
        Ok(())
    }
    fn wait(&mut self, timeout_ms: u32) -> Result<Woke, ApiError> {
        let period = Duration::from_micros(
            u64::from(self.shape.period_frames) * 1_000_000 / u64::from(self.shape.rate),
        );
        std::thread::sleep(period.min(Duration::from_millis(u64::from(timeout_ms))));
        self.ready = self.running;
        Ok(Woke::Signalled)
    }
    fn next(&mut self) -> Result<Option<Packet<'_>>, ApiError> {
        if !std::mem::take(&mut self.ready) {
            return Ok(None);
        }
        let n = self.dev.packets.load(Ordering::SeqCst);
        let mut fail = self.dev.fail_after.lock().unwrap();
        if let Some((after, _)) = &*fail
            && n >= *after
            && let Some((_, e)) = fail.take()
        {
            return Err(e);
        }
        drop(fail);
        let p = if let Some(p) = self.dev.script.lock().unwrap().pop_front() {
            p
        } else if self.dev.steady.load(Ordering::SeqCst) {
            let frames = self.shape.period_frames;
            let flags = if std::mem::take(&mut self.restarted) {
                FLAG_DISCONTINUITY
            } else {
                0
            };
            Pkt {
                frames,
                flags,
                position: self.position,
                data: f32_bytes(0.25, frames as usize * usize::from(self.shape.channels)),
            }
        } else {
            return Ok(None);
        };
        self.dev.packets.fetch_add(1, Ordering::SeqCst);
        self.position = p.position + u64::from(p.frames);
        self.cur = p.data;
        Ok(Some(Packet {
            data: &self.cur,
            frames: p.frames,
            flags: p.flags,
            device_position: p.position,
            qpc_100ns: p.position * 10_000_000 / u64::from(self.shape.rate),
            age_100ns: AGE_100NS,
        }))
    }
    fn release(&mut self, _frames: u32) -> Result<(), ApiError> {
        Ok(())
    }
}

impl Api for Sim {
    type Capture = SimCapture;
    fn endpoints(&self) -> Result<Vec<Endpoint>, ApiError> {
        Ok(self.0.endpoints.lock().unwrap().clone())
    }
    fn default_endpoint(&self) -> Result<Option<String>, ApiError> {
        Ok(self.0.default.lock().unwrap().clone())
    }
    fn shape(&self, id: &str) -> Result<Shape, ApiError> {
        if self.0.endpoints.lock().unwrap().iter().any(|e| e.id == id) {
            Ok(*self.0.shape.lock().unwrap())
        } else {
            Err(ApiError::NotFound)
        }
    }
    fn microphone_access(&self) -> MicrophoneAccess {
        *self.0.access.lock().unwrap()
    }
    fn open(&self, id: &str, shape: &Shape, buffer_frames: u32) -> Result<SimCapture, ApiError> {
        self.0.opens.fetch_add(1, Ordering::SeqCst);
        if let Some(e) = self.0.open_fails.lock().unwrap().clone() {
            return Err(e);
        }
        self.shape(id)?;
        Ok(SimCapture {
            dev: self.0.clone(),
            shape: *shape,
            buffer: buffer_frames,
            running: false,
            position: 0,
            cur: Vec::new(),
            ready: false,
            stopped: false,
            restarted: false,
        })
    }
}

/// What a test's process saw, in atomics (the callback allocates nothing).
#[derive(Default)]
struct Seen {
    calls: AtomicU64,
    largest: AtomicU64,
    lost: AtomicU64,
    flags: AtomicU32,
    first_sample_bits: AtomicU32,
    last_sample_bits: AtomicU32,
    dropped: AtomicBool,
}

struct Rec(Arc<Seen>);

impl Process for Rec {
    fn prepare(&mut self, _granted: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        let s = &self.0;
        if s.calls.fetch_add(1, Ordering::SeqCst) == 0
            && let Some(x) = io.input.first()
        {
            s.first_sample_bits.store(x.to_bits(), Ordering::SeqCst);
        }
        s.largest.fetch_max(io.frames as u64, Ordering::SeqCst);
        s.lost.fetch_add(io.time.lost_frames, Ordering::SeqCst);
        s.flags.fetch_or(io.time.flags, Ordering::SeqCst);
        if let Some(x) = io.input.first() {
            s.last_sample_bits.store(x.to_bits(), Ordering::SeqCst);
        }
    }
}

impl Drop for Rec {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::SeqCst);
    }
}

fn rec() -> (Box<dyn Process>, Arc<Seen>) {
    let s = Arc::new(Seen::default());
    (Box::new(Rec(s.clone())), s)
}

fn input() -> OpenRequest {
    OpenRequest::new(Direction::Input)
}

fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn pkt(frames: u32, flags: u32, position: u64, value: f32) -> Pkt {
    Pkt {
        frames,
        flags,
        position,
        data: f32_bytes(value, frames as usize * 2),
    }
}

#[test]
fn the_generic_contract_holds() {
    let host = HostOf::new(Sim::new());
    let e = Expect::new(DeviceChoice::Default, Direction::Input, 44_100, 3, 480);
    contract::all(&host, &e);
}

/// A packet is placed when it was captured, not when it was read. (`--cfg mutant_wasapi_device_time_is_the_read` fails
/// this.)
#[test]
fn a_packets_first_frame_is_placed_when_it_was_captured() {
    /// The shortest distance seen back from a call to its first frame: a late thread only lengthens it.
    struct Behind(Arc<AtomicU64>, Arc<AtomicU64>);
    impl Process for Behind {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            let at = io.time.device_ns.unwrap_or(0);
            self.0
                .fetch_min(aethergate::now_ns().saturating_sub(at), Ordering::SeqCst);
            self.1.fetch_add(1, Ordering::SeqCst);
        }
    }
    let host = HostOf::new(Sim::new());
    // The packets are 25 ms old: the shared clock must be older.
    aethergate::now_ns();
    std::thread::sleep(Duration::from_millis(50));
    let (behind, calls) = (
        Arc::new(AtomicU64::new(u64::MAX)),
        Arc::new(AtomicU64::new(0)),
    );
    let s = host
        .open(&input(), Box::new(Behind(behind.clone(), calls.clone())))
        .unwrap();
    assert!(s.granted().device_time);
    until("ten calls", || calls.load(Ordering::SeqCst) >= 10);
    s.close();
    let behind = behind.load(Ordering::SeqCst) / 100;
    assert!(
        (AGE_100NS..AGE_100NS + 50_000).contains(&behind),
        "{behind}"
    );
}

/// The simulated endpoints, as the contract's scripted checks drive them.
struct SimBench {
    sim: Sim,
    host: HostOf<Sim>,
}

impl contract::Bench for SimBench {
    type Host = HostOf<Sim>;
    fn host(&self) -> &HostOf<Sim> {
        &self.host
    }
    fn end_while_listed(&self) {
        *self.sim.0.fail_after.lock().unwrap() = Some((0, ApiError::Invalidated));
    }
    fn unplug(&self) {
        self.sim.0.endpoints.lock().unwrap().retain(|e| e.id != MIC);
        *self.sim.0.default.lock().unwrap() = Some(USB.into());
        self.end_while_listed();
    }
    fn starts(&self) -> Option<u64> {
        Some(self.sim.0.starts.load(Ordering::SeqCst).into())
    }
}

/// The contract's checks of a broken stream. (`--cfg mutant_wasapi_invalidated_always_lost` and
/// `--cfg mutant_wasapi_held_captures` each fail it.)
#[test]
fn the_scripted_contract_holds() {
    let e = Expect::new(DeviceChoice::Default, Direction::Input, 44_100, 3, 480);
    let bench = || {
        let sim = Sim::new();
        SimBench {
            host: HostOf::new(sim.clone()),
            sim,
        }
    };
    contract::all_scripted(bench, &e);
}

#[test]
fn output_and_exclusive_mode_are_refused_before_anything_opens() {
    let sim = Sim::new();
    let host = HostOf::new(sim.clone());
    let (p, seen) = rec();
    assert!(matches!(
        host.open(&OpenRequest::new(Direction::Output), p),
        Err(OpenError::Unsupported { .. })
    ));
    assert!(
        seen.dropped.load(Ordering::SeqCst),
        "a refused open keeps nothing"
    );
    let mut r = input();
    r.mode = Mode::Exclusive;
    assert!(matches!(
        host.open(&r, rec().0),
        Err(OpenError::Unsupported { .. })
    ));
    assert_eq!(sim.0.opens.load(Ordering::SeqCst), 0);
    assert!(matches!(
        host.current(&DeviceChoice::Default, Direction::Output),
        Err(aethergate::HostError::Unsupported { .. })
    ));
}

#[test]
fn the_current_settings_describe_the_endpoint_without_opening_it() {
    let sim = Sim::new();
    let host = HostOf::new(sim.clone());
    let now = host
        .current(&DeviceChoice::Default, Direction::Input)
        .unwrap();
    assert_eq!(
        (now.shared_cycle, now.server_mediated),
        (Some(false), Some(true)),
        "enough to describe the endpoint without an open"
    );
    assert_eq!(sim.0.opens.load(Ordering::SeqCst), 0, "nothing was opened");
    let (p, _) = rec();
    let s = host.open(&input(), p).unwrap();
    let g = s.granted();
    assert_eq!(
        (g.shared_cycle, g.server_mediated),
        (now.shared_cycle, now.server_mediated),
        "the same facts as an open"
    );
    s.close();
}

#[test]
fn a_denied_microphone_is_refused_and_nothing_is_opened() {
    let sim = Sim::new();
    *sim.0.access.lock().unwrap() = MicrophoneAccess::Denied;
    let host = HostOf::new(sim.clone());
    assert_eq!(host.microphone_access(), MicrophoneAccess::Denied);
    let (p, seen) = rec();
    assert!(matches!(host.open(&input(), p), Err(OpenError::Denied)));
    assert_eq!(
        sim.0.opens.load(Ordering::SeqCst),
        0,
        "no capture client was opened"
    );
    assert!(seen.dropped.load(Ordering::SeqCst));
}

#[test]
fn an_access_refusal_from_the_device_is_denied_too() {
    let sim = Sim::new();
    *sim.0.open_fails.lock().unwrap() = Some(ApiError::Denied);
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    assert!(matches!(host.open(&input(), p), Err(OpenError::Denied)));
    assert!(
        seen.dropped.load(Ordering::SeqCst),
        "the process of a failed open is dropped"
    );
}

#[test]
fn a_busy_endpoint_and_unknown_ids_are_their_own_refusals() {
    let sim = Sim::new();
    *sim.0.open_fails.lock().unwrap() = Some(ApiError::Busy);
    let host = HostOf::new(sim.clone());
    assert!(matches!(
        host.open(&input(), rec().0),
        Err(OpenError::Busy { pid: None })
    ));
    let mut r = input();
    r.device = DeviceChoice::Id(DeviceId("{nope}".into()));
    assert!(matches!(
        host.open(&r, rec().0),
        Err(OpenError::NoSuchDevice)
    ));
    *sim.0.default.lock().unwrap() = None;
    assert!(matches!(
        host.open(&input(), rec().0),
        Err(OpenError::NoDevice)
    ));
}

#[test]
fn a_prefer_is_granted_as_the_endpoint_runs_and_said() {
    let host = HostOf::new(Sim::new());
    let mut r = input();
    r.rate = Want::Prefer(96_000);
    r.channels = Want::Prefer(1);
    r.period_frames = Want::Prefer(128);
    let s = host.open(&r, rec().0).unwrap();
    let g = s.granted().clone();
    s.close();
    assert_eq!((g.rate, g.channels, g.period_frames), (48_000, 2, 480));
    let why = g.fallback.expect("the fallback is said");
    assert!(
        why.contains("96000") && why.contains("1 channels") && why.contains("128"),
        "{why}"
    );
    assert_eq!(g.direction, Direction::Input);
    assert_eq!(g.server_mediated, Some(true));
    assert!(g.latency.buffer_frames.is_some_and(|b| b >= 480 * 4));
}

#[test]
fn losses_are_counted_from_the_flag_and_the_position_gap() {
    // The first packet's flag is undefined after a start and ignored; then a flagged one, then a 480-frame gap.
    let sim = Sim::scripted(vec![
        pkt(480, FLAG_DISCONTINUITY, 0, 0.5),
        pkt(480, FLAG_DISCONTINUITY, 480, 0.5),
        pkt(480, 0, 1440, 0.5),
        pkt(480, 0, 1920, 0.5),
    ]);
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("four calls", || seen.calls.load(Ordering::SeqCst) >= 4);
    let c = s.counters().read();
    s.close();
    assert_eq!(c.input_discontinuities, 2, "the flagged packet and the gap");
    assert_eq!(
        seen.lost.load(Ordering::SeqCst),
        480,
        "the gap is the device's own count"
    );
    let flags = seen.flags.load(Ordering::SeqCst);
    assert_ne!(flags & DISCONTINUITY, 0);
    assert_eq!(flags & LOST_ESTIMATED, 0, "positions were reliable");
}

#[test]
fn a_timestamp_error_marks_the_loss_as_an_estimate() {
    let sim = Sim::scripted(vec![
        pkt(480, 0, 0, 0.5),
        // The positions are unreliable: no gap is computed from them.
        pkt(480, FLAG_TIMESTAMP_ERROR | FLAG_DISCONTINUITY, 99_999, 0.5),
    ]);
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("two calls", || seen.calls.load(Ordering::SeqCst) >= 2);
    s.close();
    let flags = seen.flags.load(Ordering::SeqCst);
    assert_ne!(flags & LOST_ESTIMATED, 0);
    assert_ne!(flags & DISCONTINUITY, 0);
    assert_eq!(
        seen.lost.load(Ordering::SeqCst),
        0,
        "no count from unreliable positions"
    );
}

#[test]
fn a_silent_packet_is_zeros_and_counts_as_silence() {
    let sim = Sim::scripted(vec![
        pkt(480, FLAG_SILENT, 0, 0.75),
        pkt(480, FLAG_SILENT, 480, 0.75),
    ]);
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("two calls", || seen.calls.load(Ordering::SeqCst) >= 2);
    let c = s.counters().read();
    s.close();
    assert_eq!(
        f32::from_bits(seen.last_sample_bits.load(Ordering::SeqCst)),
        0.0
    );
    assert_eq!(c.input_silent_frames, 960);
}

#[test]
fn a_16_bit_endpoint_is_delivered_as_f32() {
    let sim = Sim::scripted(vec![Pkt {
        frames: 480,
        flags: 0,
        position: 0,
        data: std::iter::repeat_n(16_384i16.to_le_bytes(), 960)
            .flatten()
            .collect(),
    }]);
    sim.0.shape.lock().unwrap().format = Format::I16;
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("a call", || seen.calls.load(Ordering::SeqCst) >= 1);
    assert_eq!(s.granted().format, aethergate::SampleFormat::I16);
    s.close();
    assert_eq!(
        f32::from_bits(seen.first_sample_bits.load(Ordering::SeqCst)),
        0.5
    );
}

#[test]
fn at_most_one_channel_is_each_frames_first() {
    // Left 0.25, right 0.75: a one-channel grant hears only the left.
    let data: Vec<u8> = (0..480)
        .flat_map(|_| [0.25f32.to_le_bytes(), 0.75f32.to_le_bytes()])
        .flatten()
        .collect();
    let sim = Sim::scripted(vec![Pkt {
        frames: 480,
        flags: 0,
        position: 0,
        data,
    }]);
    let host = HostOf::new(sim);
    let mut r = input();
    r.channels = Want::AtMost(1);
    let (p, seen) = rec();
    let s = host.open(&r, p).unwrap();
    assert_eq!(s.granted().channels, 1);
    until("a call", || seen.calls.load(Ordering::SeqCst) >= 1);
    s.close();
    assert_eq!(
        f32::from_bits(seen.first_sample_bits.load(Ordering::SeqCst)),
        0.25
    );
    assert_eq!(
        f32::from_bits(seen.last_sample_bits.load(Ordering::SeqCst)),
        0.25
    );
    assert_eq!(seen.largest.load(Ordering::SeqCst), 480);
}

#[test]
fn an_oversized_packet_is_split_to_the_period() {
    let sim = Sim::scripted(vec![pkt(1440, 0, 0, 0.5)]);
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("three calls", || seen.calls.load(Ordering::SeqCst) >= 3);
    let c = s.counters().read();
    s.close();
    assert_eq!(seen.largest.load(Ordering::SeqCst), 480);
    assert_eq!(c.splits, 1);
    assert_eq!(c.frames, 1440);
}

#[test]
fn an_invalidated_endpoint_stops_the_stream_with_lost() {
    let sim = Sim::new();
    let host = HostOf::new(sim.clone());
    let (sink, events) = EventSink::channel(16);
    // The sink of a watch that is closed at once: the stream posts to it, and no device notice is mixed in.
    drop(host.watch(sink).unwrap());
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("three calls", || seen.calls.load(Ordering::SeqCst) >= 3);
    // The endpoint is gone from the list by the time its client fails.
    sim.0.endpoints.lock().unwrap().retain(|e| e.id != MIC);
    *sim.0.fail_after.lock().unwrap() = Some((0, ApiError::Invalidated));
    until("the stop", || s.is_stopped());
    assert!(seen.calls.load(Ordering::SeqCst) >= 3);
    // The capture thread marks the stream stopped first and drops the process as it ends, a moment later.
    until("the thread to end and drop the process", || {
        seen.dropped.load(Ordering::SeqCst)
    });
    let lost = events.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(lost, Event::Lost(DeviceId(MIC.into())));
    s.close();
}

/// A client invalidated while its endpoint is still listed: the endpoint's format changed. A stream that stops on a
/// change ends with the reset request, not as lost. (`--cfg mutant_wasapi_invalidated_always_lost` fails it.)
#[test]
fn an_invalidated_client_on_a_listed_endpoint_is_a_reset_request() {
    let sim = Sim::new();
    *sim.0.fail_after.lock().unwrap() = Some((3, ApiError::Invalidated));
    let host = HostOf::new(sim.clone());
    let (p, _seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("the stop", || s.is_stopped());
    assert_eq!(
        s.ended_by(),
        Some(Event::ResetRequest(DeviceId(MIC.into())))
    );
    assert_eq!(
        sim.0.opens.load(Ordering::SeqCst),
        1,
        "a Stop stream opens once"
    );
    s.close();
}

fn recreating(after: AfterLoss) -> OpenRequest {
    let mut r = input();
    r.on_change = OnChange::Recreate {
        after_lost_default: after,
    };
    r
}

/// The next `Regranted` among the events: (device, rate, generation, cause).
fn regranted(events: &std::sync::mpsc::Receiver<Event>) -> (String, u32, u32, Event) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match events.recv_timeout(Duration::from_millis(50)) {
            Ok(Event::Regranted { id, granted, cause }) => {
                assert_eq!(granted.role, RoleReport::Pending, "known when it captures");
                return (id.0, granted.rate, granted.generation, *cause);
            }
            _ => assert!(Instant::now() < end, "no Regranted"),
        }
    }
}

fn captures_on(seen: &Seen) {
    let at = seen.calls.load(Ordering::SeqCst);
    until("calls on the new grant", || {
        seen.calls.load(Ordering::SeqCst) >= at + 3
    });
}

fn rests(seen: &Seen) {
    std::thread::sleep(Duration::from_millis(60));
    let at = seen.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(seen.calls.load(Ordering::SeqCst), at, "no call");
}

fn recreate_on(
    sim: &Sim,
    after: AfterLoss,
) -> (Stream, Arc<Seen>, std::sync::mpsc::Receiver<Event>) {
    let host = HostOf::new(sim.clone());
    let (sink, events) = EventSink::channel(64);
    // The sink of a watch that is closed at once: the stream posts to it, and no device notice is mixed in.
    drop(host.watch(sink).unwrap());
    let (p, seen) = rec();
    let s = host.open(&recreating(after), p).unwrap();
    until("the first calls", || seen.calls.load(Ordering::SeqCst) >= 3);
    (s, seen, events)
}

/// The endpoint's format changes under a `Recreate` stream: it is opened again on the same endpoint, on the stream's
/// own thread, behind the same `Stream` and `Process`. (`--cfg mutant_wasapi_invalidated_always_lost` fails it.)
#[test]
fn a_format_change_opens_the_endpoint_again_and_captures_on() {
    let sim = Sim::new();
    let (s, seen, events) = recreate_on(&sim, AfterLoss::Hold);
    assert_eq!(seen.flags.load(Ordering::SeqCst) & CLOCK_RESET, 0);
    sim.0.shape.lock().unwrap().rate = 44_100;
    *sim.0.fail_after.lock().unwrap() = Some((0, ApiError::Invalidated));
    let (on, rate, generation, cause) = regranted(&events);
    assert_eq!((on.as_str(), rate, generation), (MIC, 44_100, 1));
    assert_eq!(cause, Event::ResetRequest(DeviceId(MIC.into())));
    captures_on(&seen);
    assert!(!s.is_held() && !s.is_stopped());
    assert_ne!(
        seen.flags.load(Ordering::SeqCst) & CLOCK_RESET,
        0,
        "the first call on the new grant says the clock started again"
    );
    // The thread's class is announced once it captures again, and the grant says the same.
    let role = loop {
        match events.recv_timeout(Duration::from_secs(5)) {
            Ok(Event::Changed {
                what: Change::Role(role),
                ..
            }) => break role,
            Ok(_) => {}
            Err(e) => panic!("no role announcement: {e}"),
        }
    };
    assert_ne!(role, RoleReport::Pending);
    assert_eq!(s.grant().role, role);
    assert_eq!(s.grant().rate, 44_100);
    assert_eq!(sim.0.opens.load(Ordering::SeqCst), 2);
    assert!(!seen.dropped.load(Ordering::SeqCst), "the same process");
    s.close();
    assert!(seen.dropped.load(Ordering::SeqCst));
}

/// The default moves while the old endpoint is still there: a `Recreate` stream on the default moves with it and is
/// never held. (`--cfg mutant_wasapi_default_move_unseen` fails it.)
#[test]
fn a_moved_default_moves_the_stream_and_never_holds() {
    let sim = Sim::new();
    let (s, seen, events) = recreate_on(&sim, AfterLoss::Hold);
    *sim.0.default.lock().unwrap() = Some(USB.into());
    let (on, _, generation, cause) = regranted(&events);
    assert_eq!((on.as_str(), generation), (USB, 1));
    assert_eq!(
        cause,
        Event::DefaultChanged {
            direction: Direction::Input
        }
    );
    captures_on(&seen);
    assert!(!s.is_held(), "the old endpoint is still there: no hold");
    assert_eq!(s.grant().device, DeviceId(USB.into()));
    std::thread::sleep(Duration::from_millis(1_200));
    assert_eq!(s.grant().generation, 1, "followed once");
    s.close();
}

/// A stream that does not follow the default has no watch of it and stays where it is.
#[test]
fn a_stream_that_does_not_follow_is_left_alone_when_the_default_moves() {
    for by_id in [false, true] {
        let sim = Sim::new();
        let host = HostOf::new(sim.clone());
        let (p, seen) = rec();
        let mut req = if by_id {
            recreating(AfterLoss::Continue)
        } else {
            input()
        };
        if by_id {
            req.device = DeviceChoice::Id(DeviceId(MIC.into()));
        }
        let s = host.open(&req, p).unwrap();
        until("the first calls", || seen.calls.load(Ordering::SeqCst) >= 3);
        *sim.0.default.lock().unwrap() = Some(USB.into());
        std::thread::sleep(Duration::from_millis(1_200));
        assert!(!s.is_stopped());
        assert_eq!(s.grant().device, DeviceId(MIC.into()));
        assert_eq!(sim.0.opens.load(Ordering::SeqCst), 1, "by id: {by_id}");
        captures_on(&seen);
        s.close();
    }
}

/// The default endpoint is pulled out: the stream is opened on the new default, then held or not as asked. A held
/// stream does not start its new endpoint (`--cfg mutant_wasapi_held_captures` fails that). The default's move, seen
/// after the loss, changes nothing more: the same client captures on.
#[test]
fn a_lost_default_is_held_or_captures_on_as_asked() {
    for after in [AfterLoss::Hold, AfterLoss::Continue] {
        let sim = Sim::new();
        let (s, seen, events) = recreate_on(&sim, after);
        sim.0.endpoints.lock().unwrap().retain(|e| e.id != MIC);
        *sim.0.default.lock().unwrap() = Some(USB.into());
        *sim.0.fail_after.lock().unwrap() = Some((0, ApiError::Invalidated));
        let (on, _, generation, cause) = regranted(&events);
        assert_eq!((on.as_str(), generation), (USB, 1), "{after:?}");
        assert_eq!(cause, Event::Lost(DeviceId(MIC.into())), "{after:?}");
        if after == AfterLoss::Hold {
            assert!(s.is_held());
            rests(&seen);
            // Held: the endpoint the stream was moved to is open and not started. No microphone is captured until
            // the app says so.
            assert_eq!(
                sim.0.starts.load(Ordering::SeqCst),
                1,
                "not started while held"
            );
            s.release_hold();
        }
        assert!(!s.is_held());
        captures_on(&seen);
        std::thread::sleep(Duration::from_millis(1_200));
        assert_eq!(s.grant().generation, 1, "{after:?}");
        assert_eq!(sim.0.opens.load(Ordering::SeqCst), 2, "{after:?}");
        assert_eq!(
            sim.0.starts.load(Ordering::SeqCst),
            2,
            "the client that captures is not started a second time: {after:?}"
        );
        captures_on(&seen);
        s.close();
    }
}

/// The endpoint cannot be opened again: the stream ends with the event that broke it, and its process is kept until
/// the close.
#[test]
fn a_refused_reopen_ends_with_the_original_event() {
    let sim = Sim::new();
    let (s, seen, _events) = recreate_on(&sim, AfterLoss::Continue);
    *sim.0.open_fails.lock().unwrap() = Some(ApiError::Busy);
    *sim.0.fail_after.lock().unwrap() = Some((0, ApiError::Invalidated));
    until("the end", || s.is_stopped());
    assert_eq!(
        s.ended_by(),
        Some(Event::ResetRequest(DeviceId(MIC.into())))
    );
    assert_eq!(s.grant().generation, 0);
    std::thread::sleep(Duration::from_millis(100));
    assert!(!seen.dropped.load(Ordering::SeqCst), "kept until the close");
    s.close();
    assert!(seen.dropped.load(Ordering::SeqCst));
}

/// A stream the app paused stays paused on its new endpoint: the new client is not started until the resume.
#[test]
fn a_paused_stream_stays_paused_on_its_new_endpoint() {
    let sim = Sim::new();
    let (s, seen, events) = recreate_on(&sim, AfterLoss::Continue);
    assert_eq!(s.pause(), Ok(()));
    rests(&seen);
    let starts = sim.0.starts.load(Ordering::SeqCst);
    *sim.0.default.lock().unwrap() = Some(USB.into());
    let (on, _, generation, _) = regranted(&events);
    assert_eq!((on.as_str(), generation), (USB, 1));
    rests(&seen);
    assert_eq!(
        sim.0.starts.load(Ordering::SeqCst),
        starts,
        "the new client is not started while paused"
    );
    assert_eq!(s.resume(), Ok(()));
    captures_on(&seen);
    assert_eq!(sim.0.starts.load(Ordering::SeqCst), starts + 1);
    s.close();
}

#[test]
fn an_endpoint_that_stops_delivering_is_lost_after_a_second() {
    let sim = Sim::scripted(vec![pkt(480, 0, 0, 0.5), pkt(480, 0, 480, 0.5)]);
    let host = HostOf::new(sim);
    let (sink, events) = EventSink::channel(16);
    let _w = host.watch(sink).unwrap();
    let (p, seen) = rec();
    let t0 = Instant::now();
    let s = host.open(&input(), p).unwrap();
    until("two calls", || seen.calls.load(Ordering::SeqCst) >= 2);
    until("the stall", || s.is_stopped());
    let took = t0.elapsed();
    assert!(took >= crate::capture::STALL_AFTER_FIRST, "{took:?}");
    assert_eq!(
        events.recv_timeout(Duration::from_secs(5)).unwrap(),
        Event::Lost(DeviceId(MIC.into()))
    );
    s.close();
}

#[test]
fn a_paused_stream_stops_its_client_and_resumes_on_the_same_grant() {
    let host = HostOf::new(Sim::new());
    let (p, seen) = rec();
    let s = host.open(&input(), p).unwrap();
    until("a call", || seen.calls.load(Ordering::SeqCst) >= 1);
    s.pause().unwrap();
    std::thread::sleep(Duration::from_millis(60));
    let at = seen.calls.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(seen.calls.load(Ordering::SeqCst), at);
    s.resume().unwrap();
    until("a call after resuming", || {
        seen.calls.load(Ordering::SeqCst) > at
    });
    // A resume restarts the position check: the frames the paused client never captured are not a loss, though the
    // simulated device's position moved on and its first packet back is flagged.
    assert_eq!(seen.lost.load(Ordering::SeqCst), 0);
    s.close();
}

#[test]
fn the_device_list_and_the_watch() {
    let sim = Sim::new();
    let host = HostOf::new(sim.clone());
    let d = host.devices().unwrap();
    assert_eq!(d.len(), 2);
    assert_eq!(d[0].id.0, MIC);
    assert!(d[0].is_default && !d[1].is_default);
    assert_eq!(
        (d[0].input_channels, d[0].rates.clone()),
        (Some(2), vec![48_000])
    );
    assert_eq!(d[1].transport, Transport::Usb);
    assert_eq!(
        (d[0].terminal, d[1].terminal),
        (Terminal::Microphone, Terminal::Line)
    );
    assert_eq!(d[0].in_use_elsewhere, None);
    assert_eq!(d[0].directions, vec![Direction::Input]);

    let (sink, events) = EventSink::channel(16);
    let _w = host.watch(sink).unwrap();
    sim.0.endpoints.lock().unwrap().retain(|e| e.id != USB);
    *sim.0.default.lock().unwrap() = None;
    let mut got = Vec::new();
    let end = Instant::now() + Duration::from_secs(5);
    while got.len() < 2 && Instant::now() < end {
        if let Ok(e) = events.recv_timeout(Duration::from_millis(100)) {
            got.push(e);
        }
    }
    assert!(
        got.contains(&Event::Removed(DeviceId(USB.into()))),
        "{got:?}"
    );
    assert!(
        got.contains(&Event::DefaultChanged {
            direction: Direction::Input
        }),
        "{got:?}"
    );
}

#[test]
fn an_endpoint_that_never_delivers_is_lost_after_five_seconds() {
    let sim = Sim::scripted(vec![]);
    let host = HostOf::new(sim);
    let (p, seen) = rec();
    let t0 = Instant::now();
    let s = host.open(&input(), p).unwrap();
    until("the stall", || s.is_stopped());
    let took = t0.elapsed();
    assert!(took >= crate::capture::STALL_BEFORE_FIRST, "{took:?}");
    assert_eq!(seen.calls.load(Ordering::SeqCst), 0);
    s.close();
}

#[test]
fn the_stall_rule_has_two_limits() {
    use crate::capture::{STALL_AFTER_FIRST, STALL_BEFORE_FIRST};
    // The rule as timings: before a first packet the limit is long, after one it is short.
    assert!(STALL_BEFORE_FIRST > STALL_AFTER_FIRST);
    assert_eq!(STALL_AFTER_FIRST, Duration::from_secs(1));
    assert_eq!(STALL_BEFORE_FIRST, Duration::from_secs(5));
}

#[test]
fn every_format_converts_at_full_scale() {
    let mut out = [9.0f32; 2];
    to_f32(
        Format::F32,
        &[0.5f32.to_le_bytes(), (-1.0f32).to_le_bytes()].concat(),
        &mut out,
    );
    assert_eq!(out, [0.5, -1.0]);
    to_f32(
        Format::I16,
        &[i16::MIN.to_le_bytes(), 16_384i16.to_le_bytes()].concat(),
        &mut out,
    );
    assert_eq!(out, [-1.0, 0.5]);
    // 24-bit packed: -2^23 and 2^22.
    to_f32(
        Format::I24Packed,
        &[0x00, 0x00, 0x80, 0x00, 0x00, 0x40],
        &mut out,
    );
    assert_eq!(out, [-1.0, 0.5]);
    // 24 in 32 (high bits) and 32-bit: the same full scale.
    to_f32(
        Format::I24In32,
        &[(i32::MIN).to_le_bytes(), (0x4000_0000i32).to_le_bytes()].concat(),
        &mut out,
    );
    assert_eq!(out, [-1.0, 0.5]);
    to_f32(
        Format::I32,
        &[(i32::MIN).to_le_bytes(), (0x4000_0000i32).to_le_bytes()].concat(),
        &mut out,
    );
    assert_eq!(out, [-1.0, 0.5]);
    // Too few bytes: the rest is silence.
    let mut out = [9.0f32; 3];
    to_f32(Format::I16, &1i16.to_le_bytes(), &mut out);
    assert_eq!(&out[1..], &[0.0, 0.0]);
    // Unaligned input reads the same.
    let mut buf = vec![0u8];
    buf.extend_from_slice(&0.25f32.to_le_bytes());
    let mut one = [0.0f32];
    to_f32(Format::F32, &buf[1..], &mut one);
    assert_eq!(one, [0.25]);
}
