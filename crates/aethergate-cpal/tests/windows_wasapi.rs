//! Windows: the cpal backend over WASAPI shared mode. The default tests open no stream and play nothing: the device
//! list and its ids. (A machine with no audio endpoint, as a CI runner may be, lists none, which is a valid answer.)
//!
//! One test is opt-in, because it opens the default render endpoint (it plays silence):
//! `cargo test -p aethergate-cpal --test windows_wasapi -- --ignored`.
#![cfg(windows)]

use aethergate::contract::{self, Expect};
use aethergate::{DeviceChoice, Direction, Granted, Host, Io, OpenRequest, Process};
use aethergate_cpal::CpalHost;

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
