//! The [`aethergate::Host`] over any [`Api`]: the real one on Windows, a simulated one in tests.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aethergate::runner::Runner;
use aethergate::{
    DeviceChoice, DeviceId, DeviceInfo, DeviceSettings, Direction, Event, EventSink, Host,
    HostError, OnChange, OpenError, OpenRequest, Process, Stream, Watch,
};

use crate::MicrophoneAccess;
use crate::api::{Api, ApiError};
use crate::capture::{Flags, Opened, grant_of, thread};
use crate::plan::{period_of, plan, resolve};

/// How long an open waits for its thread to open the client.
const OPEN_PATIENCE: Duration = Duration::from_secs(10);
/// How often the device watch lists the endpoints.
const WATCH_EVERY: Duration = Duration::from_millis(500);

/// A WASAPI capture host over `A`.
pub(crate) struct HostOf<A: Api> {
    api: Arc<A>,
    /// The newest watch's sink: an open stream's events go there.
    sink: Arc<Mutex<Option<EventSink>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned lock holds only a sink, which is still whole.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn host_error(e: ApiError) -> HostError {
    match e {
        ApiError::Invalidated | ApiError::NotFound => HostError::NoSuchDevice,
        e => HostError::Backend {
            code: e.code(),
            text: e.to_string(),
        },
    }
}

impl<A: Api> HostOf<A> {
    pub(crate) fn new(api: A) -> HostOf<A> {
        HostOf {
            api: Arc::new(api),
            sink: Arc::new(Mutex::new(None)),
        }
    }

    pub(crate) fn microphone_access(&self) -> MicrophoneAccess {
        self.api.microphone_access()
    }
}

/// The ids, and the default, now.
fn snapshot<A: Api>(api: &A) -> Option<(BTreeSet<String>, Option<String>)> {
    let ids = api.endpoints().ok()?.into_iter().map(|e| e.id).collect();
    Some((ids, api.default_endpoint().ok().flatten()))
}

impl<A: Api> Host for HostOf<A> {
    fn name(&self) -> &str {
        "wasapi"
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        let default = self.api.default_endpoint().map_err(host_error)?;
        let mut out = Vec::new();
        for e in self.api.endpoints().map_err(host_error)? {
            // An endpoint that went away between the list and its shape is left out.
            let Ok(shape) = self.api.shape(&e.id) else {
                continue;
            };
            let mut d = DeviceInfo::new(DeviceId(e.id.clone()), e.name, vec![Direction::Input]);
            d.input_channels = Some(shape.channels);
            d.rates = vec![shape.rate];
            d.is_default = default.as_deref() == Some(e.id.as_str());
            d.transport = e.transport;
            d.terminal = e.terminal;
            // WASAPI's shared engine does not say whether another process captures from the endpoint.
            d.in_use_elsewhere = None;
            out.push(d);
        }
        Ok(out)
    }

    fn watch(&self, sink: EventSink) -> Result<Watch, HostError> {
        *lock(&self.sink) = Some(sink.clone());
        let (mut ids, mut default) = snapshot(&*self.api).ok_or_else(|| HostError::Backend {
            code: 0,
            text: "the endpoints could not be listed".into(),
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let api = self.api.clone();
        let halt = stop.clone();
        let t = std::thread::Builder::new()
            .name("aethergate-wasapi-watch".into())
            .spawn(move || {
                while !halt.load(Ordering::Acquire) {
                    std::thread::sleep(WATCH_EVERY);
                    let Some((now, now_default)) = snapshot(&*api) else {
                        continue;
                    };
                    let resync = sink.take_resync();
                    for id in now.difference(&ids) {
                        sink.post(Event::Added(DeviceId(id.clone())));
                    }
                    for id in ids.difference(&now) {
                        sink.post(Event::Removed(DeviceId(id.clone())));
                    }
                    if now_default != default || resync {
                        sink.post(Event::DefaultChanged {
                            direction: Direction::Input,
                        });
                    }
                    ids = now;
                    default = now_default;
                }
            })
            .map_err(|e| HostError::Backend {
                code: 0,
                text: format!("the watch thread: {e}"),
            })?;
        Ok(Watch::new(move || {
            stop.store(true, Ordering::Release);
            let _ = t.join();
        }))
    }

    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let plan = plan(&*self.api, req)?;
        let flags = Arc::new(Flags::default());
        let (ready_tx, ready_rx) = sync_channel::<Result<Opened, OpenError>>(1);
        let (go_tx, go_rx) = sync_channel::<Option<Runner>>(1);
        let t = {
            let (api, plan, flags, req) =
                (self.api.clone(), plan.clone(), flags.clone(), req.clone());
            std::thread::Builder::new()
                .name("aethergate-wasapi-capture".into())
                .spawn(move || thread(api, plan, req, flags, ready_tx, go_rx))
                .map_err(|e| OpenError::Backend {
                    code: 0,
                    text: format!("the capture thread: {e}"),
                })?
        };
        let opened = match ready_rx.recv_timeout(OPEN_PATIENCE) {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let _ = t.join();
                return Err(e);
            }
            Err(RecvTimeoutError::Timeout) => {
                // The thread is told to give up when it answers; it is not waited for.
                drop(go_tx);
                return Err(OpenError::Backend {
                    code: 0,
                    text: "the endpoint did not open in time".into(),
                });
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = t.join();
                return Err(OpenError::Backend {
                    code: 0,
                    text: "the capture thread ended before opening".into(),
                });
            }
        };
        let granted = grant_of(&plan, opened.buffer_frames, opened.role);
        let runner = Runner::new(process, &granted, lock(&self.sink).clone());
        let (counters, stopped, poisoned, control) = (
            runner.counters(),
            runner.stopped(),
            runner.poisoned(),
            runner.control(),
        );
        let ended = runner.ended();
        let (runner_current, runner_held) = (runner.current(), runner.held());
        if go_tx.send(Some(runner)).is_err() {
            let _ = t.join();
            return Err(OpenError::Backend {
                code: 0,
                text: "the capture thread ended before starting".into(),
            });
        }
        let (current, held) = (runner_current, runner_held);
        // A stream that follows the system default has its own look at it, as often as the device watch: the capture
        // loop reads one flag and never asks the system anything.
        let follows = matches!(req.on_change, OnChange::Recreate { .. })
            && req.device == DeviceChoice::Default;
        let (quit_tx, quit_rx) = sync_channel::<()>(1);
        let default_watch = if follows {
            let (api, flags, mut seen) = (self.api.clone(), flags.clone(), Some(plan.id.clone()));
            std::thread::Builder::new()
                .name("aethergate-wasapi-default".into())
                .spawn(move || {
                    while quit_rx.recv_timeout(WATCH_EVERY) == Err(RecvTimeoutError::Timeout) {
                        let Ok(now) = api.default_endpoint() else {
                            continue;
                        };
                        if now != seen {
                            flags.moved.store(true, Ordering::Release);
                            seen = now;
                        }
                    }
                })
                .ok()
        } else {
            None
        };
        let pause_flags = flags.clone();
        Ok(Stream::new(granted, counters, stopped, poisoned, move || {
            flags.stop.store(true, Ordering::Release);
            drop(quit_tx);
            let _ = t.join();
            if let Some(w) = default_watch {
                let _ = w.join();
            }
        })
        .reporting_end(ended)
        .regranting(current, held)
        .pausing(move |paused| {
            control.set_paused(paused);
            pause_flags.paused.store(paused, Ordering::Release);
            Ok(())
        }))
    }

    fn current(
        &self,
        device: &DeviceChoice,
        direction: Direction,
    ) -> Result<DeviceSettings, HostError> {
        if direction == Direction::Output {
            return Err(HostError::Unsupported {
                what: "output: this backend captures only".into(),
            });
        }
        let id = resolve(&*self.api, device).map_err(|e| match e {
            OpenError::NoSuchDevice | OpenError::NoDevice => HostError::NoSuchDevice,
            e => HostError::Backend {
                code: 0,
                text: e.to_string(),
            },
        })?;
        let shape = self.api.shape(&id).map_err(host_error)?;
        // Said without opening, so a caller can describe the endpoint from this alone and never start the
        // microphone to learn it: the same facts an open grants.
        let mut s = DeviceSettings::new(shape.rate, period_of(&shape), shape.channels);
        s.shared_cycle = Some(false);
        s.server_mediated = Some(true);
        Ok(s)
    }
}
