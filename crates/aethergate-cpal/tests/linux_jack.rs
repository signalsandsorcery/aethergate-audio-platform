//! Linux: the JACK endpoints through cpal's JACK host, against a private JACK server (`jackd -d dummy`, its own name).
//!
//! Each test runs one inner test of this same binary (`--ignored --exact`) inside a sandbox (`bwrap`: this machine, with
//! a private `/dev/shm` and IPC namespace), and the inner test starts its own server there. jack2 keeps its per-user
//! server registry, sockets and semaphores in `/dev/shm`, so they live and die with the sandbox: no user's server is
//! seen or touched, and a server that dies with a client attached (the lost-server test; jack2 does not deregister it
//! then) leaves nothing behind. libjack picks the server from `JACK_DEFAULT_SERVER`, set only for the inner run: the
//! environment of the test process itself is never changed.
//!
//! Skipped (said on stderr) when `jackd` or `bwrap` is not installed, unless `AETHERGATE_REQUIRE_JACK` is set.
//! `--cfg mutant_cpal_jack_promoted` must fail `the_server_thread_is_the_servers`.
#![cfg(target_os = "linux")]

use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aethergate::contract::{self, Expect};
use aethergate::{
    DeviceChoice, DeviceId, Direction, Event, Granted, Host, Io, OpenError, OpenRequest, Process,
    RoleReport, ThreadClass, Transport, Want,
};
use aethergate_cpal::CpalHost;

#[global_allocator]
static ALLOC: runecraft_rt::alloc_guard::GuardedAlloc = runecraft_rt::alloc_guard::GuardedAlloc;

const RATE: u32 = 48_000;
const PERIOD: u32 = 256;
const OUT: &str = "jack:output";
/// Set in an inner run (to the server's name, or "none" for a run without a server); the inner tests do nothing
/// without it.
const INNER: &str = "AETHERGATE_JACK_INNER";

fn installed(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Runs `test` (an inner test of this binary) in the sandbox; with `server`, the inner test starts its own server.
/// Panics with the inner run's output if it failed.
fn isolated(test: &str, server: bool) {
    for program in ["jackd", "bwrap"] {
        if !installed(program) {
            assert!(
                std::env::var_os("AETHERGATE_REQUIRE_JACK").is_none(),
                "AETHERGATE_REQUIRE_JACK is set but {program} is not installed"
            );
            eprintln!("skipped: {program} is not installed");
            return;
        }
    }
    let name = format!("aethergate-{test}-{}", std::process::id());
    let out = Command::new("bwrap")
        .args([
            "--dev-bind",
            "/",
            "/",
            "--tmpfs",
            "/dev/shm",
            "--unshare-ipc",
            "--die-with-parent",
            "--",
        ])
        .arg(std::env::current_exe().unwrap())
        .args([
            test,
            "--exact",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("JACK_DEFAULT_SERVER", &name)
        .env("JACK_NO_START_SERVER", "1")
        .env(INNER, if server { name.as_str() } else { "none" })
        .output()
        .expect("the sandboxed inner run starts");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success() && text.contains("1 passed"),
        "{test}:\n{text}"
    );
}

/// The inner run's private JACK server (inside the sandbox): the dummy driver at RATE / PERIOD, no realtime request,
/// the name the outer run chose. Stopped by the pid it started when dropped (SIGTERM, then SIGKILL after 5 s).
struct Server {
    child: Child,
}

impl Server {
    fn start(name: &str) -> Server {
        let child = Command::new("jackd")
            .args(["--no-realtime", "-n", name, "-d", "dummy", "-r"])
            .arg(RATE.to_string())
            .args(["-p", &PERIOD.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("jackd starts");
        let mut s = Server { child };
        let t0 = Instant::now();
        while !answers() {
            if let Ok(Some(status)) = s.child.try_wait() {
                panic!("the private JACK server exited before it answered: {status}");
            }
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "the private JACK server never answered"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        s
    }

    /// Stops the server now (the lost-server test), by the pid this run started.
    fn stop_now(&mut self) {
        assert!(
            Command::new("kill")
                .arg(self.child.id().to_string())
                .status()
                .is_ok_and(|s| s.success()),
            "the server is stopped"
        );
    }
}

/// The server named by `JACK_DEFAULT_SERVER` answers.
fn answers() -> bool {
    Command::new("jack_lsp")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = Command::new("kill")
                .arg(self.child.id().to_string())
                .status();
            let t0 = Instant::now();
            while let Ok(None) = self.child.try_wait() {
                if t0.elapsed() > Duration::from_secs(5) {
                    let _ = self.child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let _ = self.child.wait();
    }
}

/// In an inner run: the realtime panic hook, and the run's server when it has one. `None` outside an inner run.
fn inner() -> Option<Option<Server>> {
    let name = std::env::var(INNER).ok()?;
    aethergate::runner::install_realtime_panic_hook();
    Some((name != "none").then(|| Server::start(&name)))
}

fn output(device: &str) -> OpenRequest {
    let mut r = OpenRequest::new(Direction::Output);
    r.device = DeviceChoice::Id(DeviceId(device.into()));
    r.role = ThreadClass::Realtime;
    r
}

/// A ramp, one step per frame on every channel (exactly representable in f32), from a known start.
struct Ramp {
    next: u32,
    played: Arc<AtomicU64>,
}
impl Process for Ramp {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        for frame in io.output.chunks_mut(io.channels) {
            frame.fill(ramp(self.next));
            self.next = self.next.wrapping_add(1);
        }
        self.played.fetch_add(io.frames as u64, Ordering::Relaxed);
    }
}

/// The ramp's value at step `n`: a 16-bit step pattern scaled into [0, 1), exact in f32.
fn ramp(n: u32) -> f32 {
    (n % 65_536) as f32 / 65_536.0
}

fn wait_for(what: &str, patience: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < patience, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn jack_endpoints_are_listed_and_keep_the_generic_contract() {
    isolated("inner_listed", true);
    isolated("inner_contract", true);
}

#[test]
fn the_server_thread_is_the_servers() {
    isolated("inner_role_and_rate", true);
}

#[test]
fn what_the_stream_plays_reaches_a_jack_client_bit_exact() {
    isolated("inner_bit_exact", true);
}

#[test]
fn a_lost_server_is_a_lost_device() {
    isolated("inner_lost", true);
}

#[test]
fn without_a_server_no_jack_endpoint_is_listed_or_opened() {
    // No server runs in the sandbox: the probe finds nothing and nothing is started.
    isolated("inner_absent", false);
}

#[test]
#[ignore = "a child run of the tests above"]
fn inner_listed() {
    let Some(_server) = inner() else {
        return;
    };
    let host = CpalHost::new();
    let list = host.devices().expect("the list");
    let out = list
        .iter()
        .find(|d| d.id.0 == OUT)
        .expect("jack:output is listed");
    assert_eq!(out.transport, Transport::Virtual);
    assert!(out.directions.contains(&Direction::Output));
    assert_eq!(out.rates, vec![RATE], "the server's rate only");
    assert!(
        !out.is_default,
        "the default device stays the default host's"
    );
    assert_eq!(
        out.output_channels,
        Some(64),
        "a JACK client takes 1 to 64 ports"
    );
    assert!(list.iter().any(|d| d.id.0 == "jack:input"));
}

#[test]
#[ignore = "a child run of the tests above"]
fn inner_contract() {
    let Some(_server) = inner() else {
        return;
    };
    let host = CpalHost::new();
    let e = Expect::new(
        DeviceChoice::Id(DeviceId(OUT.into())),
        Direction::Output,
        44_100,
        // A JACK client registers as many ports as asked: cpal's JACK host offers 1 to 64 channels.
        65,
        PERIOD,
    );
    contract::all(&host, &e);
}

#[test]
#[ignore = "a child run of the tests above"]
fn inner_role_and_rate() {
    let Some(_server) = inner() else {
        return;
    };
    let host = CpalHost::new();
    let played = Arc::new(AtomicU64::new(0));
    let s = host
        .open(
            &output(OUT),
            Box::new(Ramp {
                next: 0,
                played: played.clone(),
            }),
        )
        .expect("jack:output opens");
    assert_eq!(
        (s.granted().rate, s.granted().period_frames),
        (RATE, PERIOD),
        "the server's rate and period"
    );
    wait_for("calls", Duration::from_secs(5), || {
        played.load(Ordering::Relaxed) >= u64::from(RATE) / 4
    });
    assert_eq!(
        s.granted().role,
        RoleReport::Host {
            by: "the JACK server".into()
        },
        "the server's thread is never promoted"
    );
    s.close();
    let mut r = output(OUT);
    r.rate = Want::Require(44_100);
    let refused = host.open(&r, Box::new(Ramp { next: 0, played })).err();
    assert!(
        matches!(refused, Some(OpenError::Unsupported { .. })),
        "a rate the server does not run at is refused: {refused:?}"
    );
}

#[test]
#[ignore = "a child run of the tests above"]
fn inner_bit_exact() {
    let Some(_server) = inner() else {
        return;
    };
    // A plain JACK client with one input port, kept apart from the stream under test; it records what it receives.
    let (client, _) = jack::Client::new("aethergate-capture", jack::ClientOptions::NO_START_SERVER)
        .expect("a client");
    let port = client
        .register_port("in", jack::AudioIn::default())
        .expect("a port");
    let kept = Arc::new(Mutex::new(Vec::<f32>::with_capacity(RATE as usize)));
    // How much is there, for the wait below: a wait that took the lock would now and then make the callback miss a period.
    let have = Arc::new(AtomicU64::new(0));
    let (k, h) = (kept.clone(), have.clone());
    let handler = jack::contrib::ClosureProcessHandler::new(
        move |_: &jack::Client, ps: &jack::ProcessScope| {
            if let Ok(mut v) = k.try_lock() {
                let room = v.capacity() - v.len();
                v.extend(port.as_slice(ps).iter().take(room));
                h.store(v.len() as u64, Ordering::Release);
            }
            jack::Control::Continue
        },
    );
    let active = client
        .activate_async((), handler)
        .expect("the capture client runs");

    let host = CpalHost::new();
    let played = Arc::new(AtomicU64::new(0));
    let s = host
        .open(
            &output(OUT),
            Box::new(Ramp {
                next: 0,
                played: played.clone(),
            }),
        )
        .expect("jack:output opens");
    // The stream's first output port, by name, connected to the capture client.
    let ours = active
        .as_client()
        .ports(Some("^cpal_client_"), None, jack::PortFlags::IS_OUTPUT)
        .into_iter()
        .next()
        .expect("the stream's output port");
    active
        .as_client()
        .connect_ports_by_name(&ours, "aethergate-capture:in")
        .expect("connected");
    wait_for("the capture", Duration::from_secs(10), || {
        have.load(Ordering::Acquire) >= RATE as u64
    });
    s.close();
    let got = kept.lock().unwrap().clone();
    let _ = active.deactivate();
    // The capture starts mid-stream: find where the ramp is, then every later sample must be the next step exactly.
    let start = got
        .iter()
        .position(|v| *v != 0.0)
        .expect("the ramp arrived");
    let n0 = (got[start] * 65_536.0) as u32;
    let tail = &got[start..];
    assert!(
        tail.len() > RATE as usize / 2,
        "enough was captured: {}",
        tail.len()
    );
    for (i, v) in tail.iter().enumerate() {
        assert_eq!(
            v.to_bits(),
            ramp(n0 + i as u32).to_bits(),
            "sample {i} after the ramp's first is not bit-exact"
        );
    }
}

#[test]
#[ignore = "a child run of the tests above"]
fn inner_lost() {
    let Some(Some(mut server)) = inner() else {
        return;
    };
    let host = CpalHost::new();
    let (sink, rx) = aethergate::EventSink::channel(64);
    let _watch = host.watch(sink).ok();
    let played = Arc::new(AtomicU64::new(0));
    let s = host
        .open(
            &output(OUT),
            Box::new(Ramp {
                next: 0,
                played: played.clone(),
            }),
        )
        .expect("jack:output opens");
    wait_for("calls", Duration::from_secs(5), || {
        played.load(Ordering::Relaxed) > 0
    });
    server.stop_now();
    let lost = DeviceId(OUT.into());
    let t0 = Instant::now();
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Lost(id)) if id == lost => break,
            _ => assert!(
                t0.elapsed() < Duration::from_secs(10),
                "no Lost event after the server stopped"
            ),
        }
    }
    s.close();
}

#[test]
#[ignore = "a child run of the tests above"]
fn inner_absent() {
    let Some(_server) = inner() else {
        return;
    };
    let host = CpalHost::new();
    let list = host.devices().expect("the list");
    assert!(
        !list.iter().any(|d| d.id.0.starts_with("jack:")),
        "{list:?}"
    );
    let refused = host
        .open(
            &output(OUT),
            Box::new(Ramp {
                next: 0,
                played: Arc::new(AtomicU64::new(0)),
            }),
        )
        .err();
    assert!(
        matches!(refused, Some(OpenError::NoSuchDevice)),
        "{refused:?}"
    );
}
