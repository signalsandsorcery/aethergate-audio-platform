//! The contract's scripted checks (`aethergate::contract::all_scripted`), on the fake device: it keeps them, and a
//! backend that breaks one of the rules fails.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aethergate::contract::{self, Bench, Expect};
use aethergate::{
    DeviceChoice, DeviceId, DeviceInfo, Direction, EventSink, FakeDriver, FakeHost, Host,
    HostError, OpenError, OpenRequest, Process, Script, Stream, Watch,
};

/// The fake host with its streams called from a thread, and the driver kept, so a test can break them.
struct Ticked {
    fake: FakeHost,
    driver: Arc<Mutex<Option<FakeDriver>>>,
    exit: Arc<AtomicBool>,
    starts: Arc<AtomicU64>,
}

impl Host for Ticked {
    fn name(&self) -> &str {
        "ticked"
    }
    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        self.fake.devices()
    }
    fn watch(&self, sink: EventSink) -> Result<Watch, HostError> {
        self.fake.watch(sink)
    }
    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let (stream, driver) = self.fake.open_manual(req, process)?;
        *self.driver.lock().unwrap() = Some(driver);
        self.starts.fetch_add(1, Ordering::SeqCst);
        let (driver, exit) = (self.driver.clone(), self.exit.clone());
        std::thread::spawn(move || {
            while !exit.load(Ordering::SeqCst) {
                if let Some(d) = driver.lock().unwrap().as_mut() {
                    d.tick(64, &[]);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Ok(stream)
    }
}

/// How a bench's backend is wrong.
#[derive(Clone, Copy, PartialEq)]
enum Wrong {
    Nowhere,
    /// A stream that ended with its device still listed is reported lost.
    ListedIsLost,
    /// A stream whose device is gone asks for a reset.
    GoneIsReset,
    /// An input's new device is started before the hold is released.
    HeldIsStarted,
}

struct FakeBench {
    host: Ticked,
    wrong: Wrong,
}

impl FakeBench {
    fn new(wrong: Wrong) -> FakeBench {
        let mut script = Script::default().with_second_output();
        let mut second = DeviceInfo::new(
            DeviceId("fake-usb".into()),
            "Fake USB input",
            vec![Direction::Input],
        );
        second.input_channels = Some(2);
        second.rates = vec![48_000];
        script.devices.push(second);
        FakeBench {
            host: Ticked {
                fake: FakeHost::new(script),
                driver: Arc::default(),
                exit: Arc::default(),
                starts: Arc::default(),
            },
            wrong,
        }
    }

    fn drive(&self, f: impl FnOnce(&mut FakeDriver)) {
        f(self.host.driver.lock().unwrap().as_mut().unwrap());
    }
}

impl Bench for FakeBench {
    type Host = Ticked;
    fn host(&self) -> &Ticked {
        &self.host
    }
    fn end_while_listed(&self) {
        self.drive(|d| match self.wrong {
            Wrong::ListedIsLost => d.lose(),
            _ => d.request_reset(),
        });
    }
    fn unplug(&self) {
        if self.wrong == Wrong::HeldIsStarted {
            self.host.starts.fetch_add(1, Ordering::SeqCst);
        }
        self.drive(|d| match self.wrong {
            Wrong::GoneIsReset => d.request_reset(),
            _ => d.lose(),
        });
    }
    fn starts(&self) -> Option<u64> {
        // The fake device has nothing to start: only the wrong backend here is counted.
        (self.wrong == Wrong::HeldIsStarted).then(|| self.host.starts.load(Ordering::SeqCst))
    }
}

impl Drop for FakeBench {
    fn drop(&mut self) {
        self.host.exit.store(true, Ordering::SeqCst);
    }
}

fn expect(direction: Direction) -> Expect {
    Expect::new(DeviceChoice::Default, direction, 22_050, 8, 64)
}

#[test]
fn the_fake_device_keeps_the_scripted_contract() {
    for direction in [Direction::Output, Direction::Input] {
        contract::all_scripted(|| FakeBench::new(Wrong::Nowhere), &expect(direction));
    }
}

#[test]
#[should_panic(expected = "with its device still listed asks for a reset")]
fn a_backend_that_calls_a_listed_device_lost_fails() {
    let e = expect(Direction::Output);
    contract::a_broken_stream_says_why(|| FakeBench::new(Wrong::ListedIsLost), &e);
}

#[test]
#[should_panic(expected = "a device gone from the list is lost")]
fn a_backend_that_asks_for_a_reset_of_a_gone_device_fails() {
    let e = expect(Direction::Output);
    contract::a_broken_stream_says_why(|| FakeBench::new(Wrong::GoneIsReset), &e);
}

#[test]
#[should_panic(expected = "a held input's new device is not started")]
fn a_backend_that_starts_a_held_input_fails() {
    let e = expect(Direction::Input);
    contract::a_held_stream_rests(|| FakeBench::new(Wrong::HeldIsStarted), &e);
}
