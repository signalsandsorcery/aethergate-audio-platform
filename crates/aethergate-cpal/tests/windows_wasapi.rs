//! Windows: the cpal backend over WASAPI shared mode. The default tests open no stream and play nothing: the device
//! list and its ids. (A machine with no audio endpoint, as a CI runner may be, lists none, which is a valid answer.)
//!
//! Three tests are opt-in, because they open the default render endpoint (they play silence):
//! `cargo test -p aethergate-cpal --test windows_wasapi -- --ignored`.
#![cfg(windows)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aethergate::contract::{self, Expect};
use aethergate::{
    AfterLoss, DeviceChoice, Direction, Granted, Host, Io, OnChange, OpenRequest, Process,
    RateMeter,
};
use aethergate_cpal::CpalHost;

/// The clock of [`aethergate::IoTime::device_ns`].
fn now_ns() -> u64 {
    runecraft_rt::clock::ticks_to_ns(runecraft_rt::clock::host_ticks())
}

/// Plays silence.
struct Silent;

impl Process for Silent {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        io.output.fill(0.0);
    }
}

/// The pause rule on a real endpoint: a stream that is paused and resumed gets no call while paused, and its first
/// call after the resume carries no clock flag and no lost frames. 480 frames is one WASAPI shared-mode period at
/// 48 kHz.
#[test]
#[ignore = "opens the default render endpoint and plays silence (opt-in): --ignored"]
fn the_real_output_keeps_the_pause_rule() {
    let host = CpalHost::new();
    let rate = host
        .current(&DeviceChoice::Default, Direction::Output)
        .expect("a default render endpoint")
        .rate;
    // The contract skips the rule on a device that cannot pause. This one can, so the rule is checked.
    let s = host
        .open(&OpenRequest::new(Direction::Output), Box::new(Silent))
        .expect("the default render endpoint opens");
    assert_eq!(s.pause(), Ok(()), "WASAPI pauses a stream");
    s.close();
    let e = Expect::new(
        DeviceChoice::Default,
        Direction::Output,
        12_345,
        64,
        rate / 100,
    );
    contract::pauses_and_resumes(&host, &e);
}

/// The real endpoint's device times keep the contract, and ten seconds of them measure its rate: within 0.1 % of the
/// granted one.
#[test]
#[ignore = "opens the default render endpoint and plays silence (opt-in): --ignored"]
fn the_real_output_places_its_calls() {
    /// Meters the calls; the first call's lead, in nanoseconds.
    struct Metered(Arc<Mutex<(RateMeter, Option<u64>)>>);
    impl Process for Metered {
        fn prepare(&mut self, _: &Granted) {}
        fn process(&mut self, io: &mut Io<'_>) {
            io.output.fill(0.0);
            if let (Ok(mut m), Some(at)) = (self.0.try_lock(), io.time.device_ns) {
                m.0.add(&io.time);
                m.1.get_or_insert(at.saturating_sub(now_ns()));
            }
        }
    }
    let host = CpalHost::new();
    let e = Expect::new(DeviceChoice::Default, Direction::Output, 12_345, 64, 480);
    contract::device_times_are_on_the_hosts_clock(&host, &e, now_ns);
    let seen = Arc::new(Mutex::new((RateMeter::default(), None)));
    let s = host
        .open(
            &OpenRequest::new(Direction::Output),
            Box::new(Metered(seen.clone())),
        )
        .expect("the default render endpoint opens");
    let nominal = f64::from(s.granted().rate);
    std::thread::sleep(Duration::from_secs(10));
    let now = s.grant();
    let waits = now.latency.output_queue_frames;
    println!(
        "calls of {} frames wait {waits:?} for the device",
        now.period_frames
    );
    assert!(waits.is_some_and(|w| w > now.period_frames), "{waits:?}");
    s.close();
    let (meter, lead) = *seen.lock().unwrap();
    let rate = meter.rate().expect("ten seconds of calls");
    println!("granted {nominal} Hz, measured {rate:?}, first call's lead {lead:?} ns");
    assert!((rate.hz / nominal - 1.0).abs() < 1e-3, "{rate:?}");
}

/// A stream that follows the default and is to be held after a loss is opened by its device's id. On a real endpoint it runs
/// for three seconds without being opened again, on the device the system names as the default.
#[test]
#[ignore = "opens the default render endpoint and plays silence (opt-in): --ignored"]
fn a_stream_that_is_to_be_held_runs_on_the_real_default() {
    let host = CpalHost::new();
    let mut request = OpenRequest::new(Direction::Output);
    let s = host.open(&request, Box::new(Silent)).expect("the handle");
    let default = s.granted().device.clone();
    s.close();
    request.on_change = OnChange::Recreate {
        after_lost_default: AfterLoss::Hold,
    };
    let s = host.open(&request, Box::new(Silent)).expect("by id");
    std::thread::sleep(Duration::from_secs(3));
    let (now, calls) = (s.grant(), s.counters().read().callbacks);
    println!(
        "{calls} calls of {} frames at {} Hz",
        now.period_frames, now.rate
    );
    assert_eq!(
        (now.device, now.generation, now.fallback),
        (default, 0, None)
    );
    assert!(!s.is_stopped() && !s.is_held());
    assert!(calls >= 250, "{calls} calls in three seconds");
    s.close();
}

#[test]
fn the_wasapi_endpoints_are_listed_with_unique_ids() {
    let host = CpalHost::new();
    let devices = host.devices().expect("WASAPI enumerates");
    for d in &devices {
        println!(
            "{:?} {:?} out={:?} in={:?} rates={:?}",
            d.id.0, d.name, d.output_channels, d.input_channels, d.rates
        );
        assert!(!d.id.0.is_empty(), "an endpoint with no id: {d:?}");
        assert!(
            !d.directions.is_empty(),
            "an endpoint with no direction: {d:?}"
        );
    }
    let mut ids: Vec<&str> = devices.iter().map(|d| d.id.0.as_str()).collect();
    ids.sort_unstable();
    let n = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), n, "ids are unique");
}
