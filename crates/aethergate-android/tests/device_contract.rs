//! The generic host contract on a real AAudio output: a device or an emulator.
//! `cargo test --target x86_64-linux-android --features native-aaudio --test device_contract`, with a runner that
//! pushes the test to the device. It plays silence.
#![cfg(all(target_os = "android", feature = "native-aaudio"))]

use aethergate::contract::{self, Expect};
use aethergate::{DeviceChoice, Direction, Host, OpenRequest, Process};
use aethergate_android::{AndroidAudioConfig, AndroidHost, PerformanceMode};

struct Quiet;

impl Process for Quiet {
    fn prepare(&mut self, _: &aethergate::Granted) {}
    fn process(&mut self, io: &mut aethergate::Io<'_>) {
        io.output.fill(0.0);
    }
}

fn host(performance_mode: PerformanceMode) -> AndroidHost {
    AndroidHost::new(AndroidAudioConfig { performance_mode })
}

/// Four of the device's own periods: every device takes that as asked.
fn expect(host: &AndroidHost) -> Expect {
    let plain = host
        .open(&OpenRequest::new(Direction::Output), Box::new(Quiet))
        .expect("a plain open");
    let granted = plain.granted().clone();
    plain.close();
    println!("{granted:?}");
    let period = (granted.period_frames * 4).max(480);
    Expect::new(
        DeviceChoice::Default,
        Direction::Output,
        5_000_000,
        3,
        period,
    )
}

fn low() -> (AndroidHost, Expect) {
    let host = host(PerformanceMode::LowLatency);
    let e = expect(&host);
    (host, e)
}

#[test]
fn negotiation() {
    let (host, e) = low();
    contract::negotiation(&host, &e);
}

#[test]
fn plays_and_closes() {
    let (host, e) = low();
    contract::plays_and_closes(&host, &e);
}

#[test]
fn a_panic_poisons() {
    let (host, e) = low();
    contract::a_panic_poisons(&host, &e);
}

#[test]
fn pauses_and_resumes() {
    let (host, e) = low();
    contract::pauses_and_resumes(&host, &e);
}

#[test]
fn current_matches_an_open() {
    let (host, e) = low();
    contract::current_matches_an_open(&host, &e);
}

#[test]
fn the_whole_contract_in_power_saving_mode() {
    let host = host(PerformanceMode::PowerSaving);
    let e = expect(&host);
    contract::all(&host, &e);
}
