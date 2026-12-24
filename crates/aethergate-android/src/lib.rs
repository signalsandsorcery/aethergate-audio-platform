//! `aethergate-android`: Android AAudio backend for [`aethergate`].
//!
//! Designed for both interactive low-latency playback (screen on) and battery-efficient passive listening
//! (screen off inside a `foregroundServiceType="mediaPlayback"` service):
//! - [`PerformanceMode::LowLatency`] maps to `AAUDIO_PERFORMANCE_MODE_LOW_LATENCY`.
//! - [`PerformanceMode::PowerSaving`] maps to `AAUDIO_PERFORMANCE_MODE_POWER_SAVING` for larger hardware bursts.
//! - Stream disconnects (`AAUDIO_ERROR_DISCONNECTED`, e.g. Bluetooth route switches) trigger clean callback
//!   recreation without dropping the host [`aethergate::Host`] contract.
#![deny(missing_docs)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aethergate::runner::{Runner, RunnerControl};
use aethergate::{
    Counters, DeviceInfo, EventSink, Granted, Host, HostError, IoTime, OpenError, OpenRequest,
    Process, Stream, Watch,
};

#[cfg(target_os = "android")]
#[allow(dead_code)]
mod ffi {
    //! Isolated target-only NDK `libaaudio.so` FFI boundary (API 26+/28+).
    //! Remains unlinked on host targets while [`super::AndroidHost::open`] returns [`super::OpenError::Unsupported`].
    use std::ffi::c_void;

    #[repr(C)]
    pub struct AAudioStreamBuilder {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AAudioStream {
        _private: [u8; 0],
    }

    pub type AAudioResult = i32;
    pub type AAudioDataCallbackResult = i32;
    pub const AAUDIO_CALLBACK_RESULT_CONTINUE: AAudioDataCallbackResult = 0;
    pub const AAUDIO_CALLBACK_RESULT_STOP: AAudioDataCallbackResult = 1;

    pub type AAudioDataCallback = Option<
        unsafe extern "C" fn(
            stream: *mut AAudioStream,
            user_data: *mut c_void,
            audio_data: *mut c_void,
            num_frames: i32,
        ) -> AAudioDataCallbackResult,
    >;
    pub type AAudioErrorCallback = Option<
        unsafe extern "C" fn(
            stream: *mut AAudioStream,
            user_data: *mut c_void,
            error: AAudioResult,
        ),
    >;
}

/// AAudio performance mode mapped to Android's `AAudioStreamBuilder_setPerformanceMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PerformanceMode {
    /// Minimum latency for interactive touch/trigger playback (`AAUDIO_PERFORMANCE_MODE_LOW_LATENCY`).
    #[default]
    LowLatency,
    /// Larger hardware bursts for screen-off pocket listening (`AAUDIO_PERFORMANCE_MODE_POWER_SAVING`).
    PowerSaving,
}

/// Configuration for [`AndroidHost`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AndroidAudioConfig {
    /// Requested AAudio performance mode.
    pub performance_mode: PerformanceMode,
}

mod stream;

/// Android `AAudio` [`Host`] implementation.
#[derive(Clone, Debug, Default)]
pub struct AndroidHost {
    config: AndroidAudioConfig,
}

impl AndroidHost {
    /// Creates an `AndroidHost` with default low-latency settings.
    pub fn new(config: AndroidAudioConfig) -> Self {
        Self { config }
    }

    /// Configured AAudio performance mode.
    pub fn performance_mode(&self) -> PerformanceMode {
        self.config.performance_mode
    }
}

impl Host for AndroidHost {
    fn name(&self) -> &str {
        "aaudio"
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        #[cfg(target_os = "android")]
        {
            use aethergate::{DeviceId, Direction};
            Ok(vec![DeviceInfo::new(
                DeviceId("aaudio:default".into()),
                "Android AAudio Default",
                vec![Direction::Output, Direction::Input],
            )])
        }
        #[cfg(not(target_os = "android"))]
        {
            Ok(Vec::new())
        }
    }

    fn watch(&self, _sink: EventSink) -> Result<Watch, HostError> {
        Err(HostError::Unsupported {
            what: "AAudio device hot-plug watch".into(),
        })
    }

    fn open(&self, req: &OpenRequest, process: Box<dyn Process>) -> Result<Stream, OpenError> {
        stream::open(self.config, req, process)
    }
}

/// Native/fake AAudio stream handle driven by [`AAudioLifecycleAdapter`].
pub trait AAudioStreamHandle: Send {
    /// Starts or resumes the underlying AAudio stream (`AAudioStream_requestStart`).
    fn start(&mut self) -> Result<(), HostError>;
    /// Pauses the underlying AAudio stream (`AAudioStream_requestPause`).
    fn pause(&mut self) -> Result<(), HostError>;
    /// Stops and closes the underlying AAudio stream (`AAudioStream_requestStop` + `AAudioStream_close`).
    fn stop_and_close(&mut self);
}

/// Low-level AAudio backend factory for [`AAudioLifecycleAdapter`].
pub trait AAudioBackend: Send + Sync {
    /// Opens an AAudio stream matching `req` and `mode`, returning the granted format and stream handle.
    fn open_stream(
        &self,
        req: &OpenRequest,
        mode: PerformanceMode,
        process: Box<dyn Process>,
        counters: Arc<Counters>,
        stopped: Arc<AtomicBool>,
        poisoned: Arc<AtomicBool>,
    ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError>;
}

/// Typed callback-ownership seam binding an [`aethergate::runner::Runner`] to an AAudio stream's lifecycle.
///
/// Enforces:
/// - `Process::prepare` runs on the opening thread during construction.
/// - Realtime callbacks via [`Self::render_callback`] stop executing `Process::process` and write silence
///   as soon as [`Self::signal_shutdown`] is triggered.
/// - Callback shutdown precedes releasing/dropping the owned `Runner` and `Box<dyn Process>`.
pub struct AAudioCallbackOwner {
    runner: Runner,
    channels: usize,
    shutdown_started: Arc<AtomicBool>,
    stream_counters: Option<Arc<Counters>>,
}

impl AAudioCallbackOwner {
    /// Creates an [`AAudioCallbackOwner`] over `process` for `granted`, calling `Process::prepare` here.
    pub fn new(process: Box<dyn Process>, granted: &Granted) -> Self {
        Self {
            runner: Runner::new(process, granted, None),
            channels: usize::from(granted.channels),
            shutdown_started: Arc::new(AtomicBool::new(false)),
            stream_counters: None,
        }
    }

    /// Creates an [`AAudioCallbackOwner`] sharing the returned [`Stream`]'s `counters`.
    pub fn new_with_stream_counters(
        process: Box<dyn Process>,
        granted: &Granted,
        stream_counters: Arc<Counters>,
    ) -> Self {
        Self {
            runner: Runner::new(process, granted, None),
            channels: usize::from(granted.channels),
            shutdown_started: Arc::new(AtomicBool::new(false)),
            stream_counters: Some(stream_counters),
        }
    }

    /// Returns a [`RunnerControl`] handle for the underlying [`Runner`].
    pub fn control(&self) -> RunnerControl {
        self.runner.control()
    }

    /// Returns the shared [`Counters`] from the underlying [`Runner`].
    pub fn counters(&self) -> Arc<Counters> {
        self.runner.counters()
    }

    /// Returns the shared shutdown flag; becomes `true` before the owner is dropped.
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown_started)
    }

    /// Marks callback shutdown so subsequent [`Self::render_callback`] calls return `false` (`STOP`) with silence.
    pub fn signal_shutdown(&self) {
        self.shutdown_started.store(true, Ordering::Release);
        self.runner.stopped().store(true, Ordering::Release);
    }

    /// Executes one realtime audio callback; returns `true` (`CONTINUE`) or `false` (`STOP`) after shutdown.
    pub fn render_callback(
        &mut self,
        frames: usize,
        output: &mut [f32],
        input: &[f32],
        host_ns: u64,
    ) -> bool {
        if self.shutdown_started.load(Ordering::Acquire)
            || self.runner.stopped().load(Ordering::Acquire)
        {
            output.fill(0.0);
            return false;
        }
        if frames == 0 || self.channels == 0 || frames.saturating_mul(self.channels) > output.len()
        {
            output.fill(0.0);
            return true;
        }
        self.runner
            .run(frames, output, input, IoTime::new(0, host_ns, 0));
        if let Some(stream_counters) = &self.stream_counters {
            let rc = self.runner.counters();
            stream_counters
                .callbacks
                .store(rc.callbacks.load(Ordering::Relaxed), Ordering::Relaxed);
            stream_counters
                .frames
                .store(rc.frames.load(Ordering::Relaxed), Ordering::Relaxed);
            stream_counters
                .late
                .store(rc.late.load(Ordering::Relaxed), Ordering::Relaxed);
            stream_counters
                .panics
                .store(rc.panics.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        !self.shutdown_started.load(Ordering::Acquire)
            && !self.runner.stopped().load(Ordering::Acquire)
    }
}

impl Drop for AAudioCallbackOwner {
    fn drop(&mut self) {
        self.signal_shutdown();
    }
}

/// Host-testable Android AAudio lifecycle adapter wrapping an [`AAudioBackend`].
///
/// The Android feature and generated host fakes share the same open, start, pause and close
/// boundary. The pinned host without the Android feature reports typed Unsupported.
#[derive(Debug)]
pub struct AAudioLifecycleAdapter<B> {
    config: AndroidAudioConfig,
    backend: B,
}

impl<B: AAudioBackend> AAudioLifecycleAdapter<B> {
    /// Creates an [`AAudioLifecycleAdapter`] with `config` and `backend`.
    pub fn new(config: AndroidAudioConfig, backend: B) -> Self {
        Self { config, backend }
    }
}

impl<B: AAudioBackend> Host for AAudioLifecycleAdapter<B> {
    fn name(&self) -> &str {
        "aaudio"
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>, HostError> {
        Ok(Vec::new())
    }

    fn watch(&self, _sink: EventSink) -> Result<Watch, HostError> {
        Err(HostError::Unsupported {
            what: "AAudio device hot-plug watch".into(),
        })
    }

    fn open(&self, req: &OpenRequest, mut process: Box<dyn Process>) -> Result<Stream, OpenError> {
        let counters = Arc::new(Counters::default());
        let stopped = Arc::new(AtomicBool::new(false));
        let poisoned = Arc::new(AtomicBool::new(false));

        // Prepare runs on the opening thread before handing ownership to the stream handle.
        struct DeferredPrepare(Option<Box<dyn Process>>);
        impl Process for DeferredPrepare {
            fn prepare(&mut self, granted: &Granted) {
                if let Some(p) = self.0.as_mut() {
                    p.prepare(granted);
                }
            }
            fn process(&mut self, io: &mut aethergate::Io<'_>) {
                if let Some(p) = self.0.as_mut() {
                    p.process(io);
                }
            }
        }
        let _ = &mut process;
        let (granted, mut handle) = self.backend.open_stream(
            req,
            self.config.performance_mode,
            Box::new(DeferredPrepare(Some(process))),
            Arc::clone(&counters),
            Arc::clone(&stopped),
            Arc::clone(&poisoned),
        )?;
        // A process that panics in its first calls poisons the stream; the stream itself opened.
        if let Err(err) = handle.start()
            && !poisoned.load(Ordering::Acquire)
        {
            handle.stop_and_close();
            return Err(match err {
                HostError::Unsupported { what } => OpenError::Unsupported { what },
                HostError::NoSuchDevice => OpenError::NoSuchDevice,
                HostError::Backend { code, text } => OpenError::Backend { code, text },
                other => OpenError::Unsupported {
                    what: format!("AAudio start failed: {other}"),
                },
            });
        }

        let shared_handle = Arc::new(Mutex::new(Some(handle)));
        let pause_handle = Arc::clone(&shared_handle);
        let close_handle = Arc::clone(&shared_handle);
        let close_stopped = Arc::clone(&stopped);
        let is_paused = Arc::new(AtomicBool::new(false));

        Ok(Stream::new(granted, counters, stopped, poisoned, move || {
            close_stopped.store(true, Ordering::Release);
            if let Ok(mut guard) = close_handle.lock()
                && let Some(mut h) = guard.take()
            {
                h.stop_and_close();
            }
        })
        .pausing(move |pause| {
            let Ok(mut guard) = pause_handle.lock() else {
                return Err(HostError::Backend {
                    code: -1,
                    text: "AAudio stream handle poisoned".into(),
                });
            };
            let Some(h) = guard.as_mut() else {
                return Err(HostError::Backend {
                    code: -899,
                    text: "AAudio stream already closed".into(),
                });
            };
            if is_paused.load(Ordering::Acquire) == pause {
                return Ok(());
            }
            let res = if pause { h.pause() } else { h.start() };
            if res.is_ok() {
                is_paused.store(pause, Ordering::Release);
            }
            res
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aethergate::{DeviceId, Direction, Io, SampleFormat};

    #[derive(Default)]
    struct FakeLog {
        events: Mutex<Vec<&'static str>>,
        prepared_rate: Mutex<Option<u32>>,
        fail_pause: bool,
    }

    struct FakeBackend {
        log: Arc<FakeLog>,
    }

    struct FakeHandle {
        log: Arc<FakeLog>,
        process: Option<Box<dyn Process>>,
    }

    impl AAudioStreamHandle for FakeHandle {
        fn start(&mut self) -> Result<(), HostError> {
            self.log.events.lock().unwrap().push("start");
            Ok(())
        }
        fn pause(&mut self) -> Result<(), HostError> {
            if self.log.fail_pause {
                return Err(HostError::Backend {
                    code: -899,
                    text: "AAUDIO_ERROR_DISCONNECTED".into(),
                });
            }
            self.log.events.lock().unwrap().push("pause");
            Ok(())
        }
        fn stop_and_close(&mut self) {
            self.log.events.lock().unwrap().push("stop_and_close");
            drop(self.process.take());
        }
    }

    impl AAudioBackend for FakeBackend {
        fn open_stream(
            &self,
            req: &OpenRequest,
            mode: PerformanceMode,
            mut process: Box<dyn Process>,
            _counters: Arc<Counters>,
            _stopped: Arc<AtomicBool>,
            _poisoned: Arc<AtomicBool>,
        ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
            assert_eq!(mode, PerformanceMode::LowLatency);
            let _ = req;
            let granted = Granted::new(
                DeviceId("aaudio:default".into()),
                Direction::Output,
                44_100,
                512,
                2,
                SampleFormat::F32,
            );
            process.prepare(&granted);
            *self.log.prepared_rate.lock().unwrap() = Some(granted.rate);
            self.log.events.lock().unwrap().push("open_stream");
            Ok((
                granted,
                Box::new(FakeHandle {
                    log: Arc::clone(&self.log),
                    process: Some(process),
                }),
            ))
        }
    }

    struct DummyProcess(Arc<FakeLog>);
    impl Process for DummyProcess {
        fn prepare(&mut self, _granted: &Granted) {
            self.0.events.lock().unwrap().push("prepare");
        }
        fn process(&mut self, io: &mut Io<'_>) {
            io.output.fill(0.0);
        }
    }

    #[test]
    fn android_host_preserves_real_unsupported_behavior() {
        let host = AndroidHost::default();
        let log = Arc::new(FakeLog::default());
        let err = host
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(DummyProcess(log)),
            )
            .expect_err("AndroidHost must stay Unsupported on non-NDK host");
        assert!(matches!(err, OpenError::Unsupported { .. }));
    }

    #[test]
    fn aaudio_lifecycle_adapter_open_pause_resume_close_and_disconnect() {
        let log = Arc::new(FakeLog::default());
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            FakeBackend {
                log: Arc::clone(&log),
            },
        );
        let stream = adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(DummyProcess(Arc::clone(&log))),
            )
            .expect("fake AAudio open succeeds");
        assert_eq!(stream.granted().rate, 44_100);
        assert_eq!(stream.granted().period_frames, 512);
        assert_eq!(*log.prepared_rate.lock().unwrap(), Some(44_100));

        stream.pause().expect("pause succeeds");
        stream.resume().expect("resume succeeds");
        stream.close();

        assert_eq!(
            *log.events.lock().unwrap(),
            vec![
                "prepare",
                "open_stream",
                "start",
                "pause",
                "start",
                "stop_and_close"
            ]
        );

        // Disconnect error on pause propagates cleanly and still closes on drop
        let disconn_log = Arc::new(FakeLog {
            fail_pause: true,
            ..Default::default()
        });
        let disconn_adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            FakeBackend {
                log: Arc::clone(&disconn_log),
            },
        );
        let stream2 = disconn_adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(DummyProcess(Arc::clone(&disconn_log))),
            )
            .expect("open succeeds");
        assert_eq!(
            stream2.pause(),
            Err(HostError::Backend {
                code: -899,
                text: "AAUDIO_ERROR_DISCONNECTED".into(),
            })
        );
        drop(stream2);
        assert!(
            disconn_log
                .events
                .lock()
                .unwrap()
                .ends_with(&["stop_and_close"])
        );
    }

    #[test]
    fn aaudio_ownership_and_teardown_on_grant_fail_start_fail_and_double_stop() {
        use std::sync::atomic::AtomicUsize;

        struct WitnessProcess {
            drops: Arc<AtomicUsize>,
            calls: Arc<AtomicUsize>,
        }
        impl Process for WitnessProcess {
            fn prepare(&mut self, _granted: &Granted) {}
            fn process(&mut self, io: &mut Io<'_>) {
                self.calls.fetch_add(1, Ordering::Relaxed);
                io.output.fill(0.25);
            }
        }
        impl Drop for WitnessProcess {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
            }
        }

        enum FailMode {
            GrantFail,
            StartFail,
            Ok,
        }
        struct EdgeBackend {
            mode: FailMode,
            stops: Arc<AtomicUsize>,
        }
        struct EdgeHandle {
            process: Option<Box<dyn Process>>,
            stops: Arc<AtomicUsize>,
            fail_start: bool,
        }
        impl AAudioStreamHandle for EdgeHandle {
            fn start(&mut self) -> Result<(), HostError> {
                if self.fail_start {
                    Err(HostError::Backend {
                        code: -895,
                        text: "AAUDIO_ERROR_UNAVAILABLE".into(),
                    })
                } else {
                    Ok(())
                }
            }
            fn pause(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn stop_and_close(&mut self) {
                self.stops.fetch_add(1, Ordering::Relaxed);
                drop(self.process.take());
            }
        }
        impl AAudioBackend for EdgeBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                mut process: Box<dyn Process>,
                _counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                if matches!(self.mode, FailMode::GrantFail) {
                    return Err(OpenError::Unsupported {
                        what: "requested 96000 Hz rejected by device grant".into(),
                    });
                }
                let granted = Granted::new(
                    DeviceId("aaudio:default".into()),
                    Direction::Output,
                    48_000,
                    256,
                    2,
                    SampleFormat::F32,
                );
                process.prepare(&granted);
                Ok((
                    granted,
                    Box::new(EdgeHandle {
                        process: Some(process),
                        stops: Arc::clone(&self.stops),
                        fail_start: matches!(self.mode, FailMode::StartFail),
                    }),
                ))
            }
        }

        // 1) Device grant fails inside open_stream -> Process is dropped once, stream never opened
        let drops1 = Arc::new(AtomicUsize::new(0));
        let adapter1 = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            EdgeBackend {
                mode: FailMode::GrantFail,
                stops: Arc::new(AtomicUsize::new(0)),
            },
        );
        let res1 = adapter1.open(
            &OpenRequest::new(Direction::Output),
            Box::new(WitnessProcess {
                drops: Arc::clone(&drops1),
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        );
        assert!(matches!(res1, Err(OpenError::Unsupported { .. })));
        assert_eq!(drops1.load(Ordering::Relaxed), 1);

        // 2) start() fails after open_stream -> stop_and_close runs and Process drops once
        let drops2 = Arc::new(AtomicUsize::new(0));
        let stops2 = Arc::new(AtomicUsize::new(0));
        let adapter2 = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            EdgeBackend {
                mode: FailMode::StartFail,
                stops: Arc::clone(&stops2),
            },
        );
        let res2 = adapter2.open(
            &OpenRequest::new(Direction::Output),
            Box::new(WitnessProcess {
                drops: Arc::clone(&drops2),
                calls: Arc::new(AtomicUsize::new(0)),
            }),
        );
        assert!(matches!(res2, Err(OpenError::Backend { code: -895, .. })));
        assert_eq!(stops2.load(Ordering::Relaxed), 1);
        assert_eq!(drops2.load(Ordering::Relaxed), 1);

        // 3) Double stop_and_close() on handle is idempotent and drops Process exactly once
        let drops3 = Arc::new(AtomicUsize::new(0));
        let stops3 = Arc::new(AtomicUsize::new(0));
        let backend3 = EdgeBackend {
            mode: FailMode::Ok,
            stops: Arc::clone(&stops3),
        };
        let (_g, mut handle) = backend3
            .open_stream(
                &OpenRequest::new(Direction::Output),
                PerformanceMode::LowLatency,
                Box::new(WitnessProcess {
                    drops: Arc::clone(&drops3),
                    calls: Arc::new(AtomicUsize::new(0)),
                }),
                Arc::new(Counters::default()),
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(false)),
            )
            .expect("open_stream succeeds");
        handle.stop_and_close();
        handle.stop_and_close();
        assert_eq!(stops3.load(Ordering::Relaxed), 2);
        assert_eq!(drops3.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn aaudio_repeat_pause_resume_is_idempotent_and_stop_reopen_drops_cleanly() {
        let log = Arc::new(FakeLog::default());
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            FakeBackend {
                log: Arc::clone(&log),
            },
        );
        let stream1 = adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(DummyProcess(Arc::clone(&log))),
            )
            .expect("first open succeeds");
        stream1.resume().expect("resume while running is no-op");
        stream1.pause().expect("first pause transitions");
        stream1.pause().expect("repeat pause is idempotent no-op");
        stream1
            .resume()
            .expect("resume transitions back to running");
        stream1.resume().expect("repeat resume is idempotent no-op");
        stream1.close();

        // Reopen on same adapter after close
        let stream2 = adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(DummyProcess(Arc::clone(&log))),
            )
            .expect("reopen after close succeeds");
        stream2.close();

        assert_eq!(
            *log.events.lock().unwrap(),
            vec![
                "prepare",
                "open_stream",
                "start",
                "pause",
                "start",
                "stop_and_close",
                "prepare",
                "open_stream",
                "start",
                "stop_and_close",
            ]
        );
    }

    #[test]
    fn aaudio_callback_shutdown_precedes_owner_release_and_cleans_open_start_failure() {
        use std::sync::atomic::AtomicUsize;

        struct TraceProcess {
            events: Arc<Mutex<Vec<&'static str>>>,
            calls: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
        }
        impl Process for TraceProcess {
            fn prepare(&mut self, _granted: &Granted) {
                self.events.lock().unwrap().push("prepare");
            }
            fn process(&mut self, io: &mut Io<'_>) {
                self.calls.fetch_add(1, Ordering::Relaxed);
                io.output.fill(0.5);
            }
        }
        impl Drop for TraceProcess {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
                self.events.lock().unwrap().push("process_drop");
            }
        }

        struct OwnerStreamHandle {
            owner: Arc<Mutex<Option<AAudioCallbackOwner>>>,
            events: Arc<Mutex<Vec<&'static str>>>,
            fail_start: bool,
        }
        impl AAudioStreamHandle for OwnerStreamHandle {
            fn start(&mut self) -> Result<(), HostError> {
                if self.fail_start {
                    self.events.lock().unwrap().push("start_fail");
                    Err(HostError::Backend {
                        code: -895,
                        text: "AAUDIO_ERROR_UNAVAILABLE".into(),
                    })
                } else {
                    self.events.lock().unwrap().push("start");
                    Ok(())
                }
            }
            fn pause(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn stop_and_close(&mut self) {
                let mut guard = self.owner.lock().unwrap();
                if let Some(owner) = guard.as_ref() {
                    owner.signal_shutdown();
                    self.events.lock().unwrap().push("callback_shutdown");
                }
                if guard.take().is_some() {
                    self.events.lock().unwrap().push("owner_released");
                }
            }
        }

        struct OwnerBackend {
            fail_open: bool,
            fail_start: bool,
            events: Arc<Mutex<Vec<&'static str>>>,
            active_owner: Mutex<Option<Arc<Mutex<Option<AAudioCallbackOwner>>>>>,
        }
        impl AAudioBackend for OwnerBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                process: Box<dyn Process>,
                _counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                if self.fail_open {
                    self.events.lock().unwrap().push("open_fail");
                    return Err(OpenError::Unsupported {
                        what: "AAudio open rejected".into(),
                    });
                }
                let granted = Granted::new(
                    DeviceId("aaudio:default".into()),
                    Direction::Output,
                    48_000,
                    512,
                    2,
                    SampleFormat::F32,
                );
                let owner = Arc::new(Mutex::new(Some(AAudioCallbackOwner::new(
                    process, &granted,
                ))));
                *self.active_owner.lock().unwrap() = Some(Arc::clone(&owner));
                Ok((
                    granted,
                    Box::new(OwnerStreamHandle {
                        owner,
                        events: Arc::clone(&self.events),
                        fail_start: self.fail_start,
                    }),
                ))
            }
        }

        // 1) Open failure releases Process immediately with zero prepare/callbacks
        let events1 = Arc::new(Mutex::new(Vec::new()));
        let calls1 = Arc::new(AtomicUsize::new(0));
        let drops1 = Arc::new(AtomicUsize::new(0));
        let adapter1 = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            OwnerBackend {
                fail_open: true,
                fail_start: false,
                events: Arc::clone(&events1),
                active_owner: Mutex::new(None),
            },
        );
        let res1 = adapter1.open(
            &OpenRequest::new(Direction::Output),
            Box::new(TraceProcess {
                events: Arc::clone(&events1),
                calls: Arc::clone(&calls1),
                drops: Arc::clone(&drops1),
            }),
        );
        assert!(matches!(res1, Err(OpenError::Unsupported { .. })));
        assert_eq!(calls1.load(Ordering::Relaxed), 0);
        assert_eq!(drops1.load(Ordering::Relaxed), 1);
        assert_eq!(*events1.lock().unwrap(), vec!["open_fail", "process_drop"]);

        // 2) Start failure triggers callback shutdown before owner/process release
        let events2 = Arc::new(Mutex::new(Vec::new()));
        let calls2 = Arc::new(AtomicUsize::new(0));
        let drops2 = Arc::new(AtomicUsize::new(0));
        let adapter2 = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            OwnerBackend {
                fail_open: false,
                fail_start: true,
                events: Arc::clone(&events2),
                active_owner: Mutex::new(None),
            },
        );
        let res2 = adapter2.open(
            &OpenRequest::new(Direction::Output),
            Box::new(TraceProcess {
                events: Arc::clone(&events2),
                calls: Arc::clone(&calls2),
                drops: Arc::clone(&drops2),
            }),
        );
        assert!(matches!(res2, Err(OpenError::Backend { code: -895, .. })));
        assert_eq!(calls2.load(Ordering::Relaxed), 0);
        assert_eq!(drops2.load(Ordering::Relaxed), 1);
        assert_eq!(
            *events2.lock().unwrap(),
            vec![
                "prepare",
                "start_fail",
                "callback_shutdown",
                "process_drop",
                "owner_released",
            ]
        );

        // 3) Active callback renders, then close() shuts down callbacks before owner drop
        let events3 = Arc::new(Mutex::new(Vec::new()));
        let calls3 = Arc::new(AtomicUsize::new(0));
        let drops3 = Arc::new(AtomicUsize::new(0));
        let backend3 = OwnerBackend {
            fail_open: false,
            fail_start: false,
            events: Arc::clone(&events3),
            active_owner: Mutex::new(None),
        };
        let adapter3 = AAudioLifecycleAdapter::new(AndroidAudioConfig::default(), backend3);
        let stream3 = adapter3
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(TraceProcess {
                    events: Arc::clone(&events3),
                    calls: Arc::clone(&calls3),
                    drops: Arc::clone(&drops3),
                }),
            )
            .expect("open succeeds");

        let owner_arc = adapter3
            .backend
            .active_owner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        let mut out = vec![0.0f32; 512 * 2];
        assert!(owner_arc.lock().unwrap().as_mut().unwrap().render_callback(
            512,
            &mut out,
            &[],
            1_000_000
        ));
        assert!(out.iter().all(|&s| (s - 0.5).abs() < 1e-6));
        assert_eq!(calls3.load(Ordering::Relaxed), 1);

        // Signal shutdown before close/drop: late callback writes silence and does not invoke Process
        owner_arc
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .signal_shutdown();
        out.fill(1.0);
        assert!(
            !owner_arc.lock().unwrap().as_mut().unwrap().render_callback(
                512,
                &mut out,
                &[],
                2_000_000
            )
        );
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(calls3.load(Ordering::Relaxed), 1);

        stream3.close();
        assert_eq!(drops3.load(Ordering::Relaxed), 1);
        assert_eq!(
            *events3.lock().unwrap(),
            vec![
                "prepare",
                "start",
                "callback_shutdown",
                "process_drop",
                "owner_released",
            ]
        );
    }

    #[test]
    fn aaudio_disconnect_then_reconnect_and_post_close_resume_refusal() {
        use std::sync::atomic::AtomicUsize;

        struct ToggleBackend {
            fail_pause: Arc<AtomicBool>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }
        struct ToggleHandle {
            fail_pause: Arc<AtomicBool>,
            events: Arc<Mutex<Vec<&'static str>>>,
            process: Option<Box<dyn Process>>,
        }
        impl AAudioStreamHandle for ToggleHandle {
            fn start(&mut self) -> Result<(), HostError> {
                self.events.lock().unwrap().push("start");
                Ok(())
            }
            fn pause(&mut self) -> Result<(), HostError> {
                if self.fail_pause.load(Ordering::Acquire) {
                    return Err(HostError::Backend {
                        code: -899,
                        text: "AAUDIO_ERROR_DISCONNECTED".into(),
                    });
                }
                self.events.lock().unwrap().push("pause");
                Ok(())
            }
            fn stop_and_close(&mut self) {
                self.events.lock().unwrap().push("stop_and_close");
                drop(self.process.take());
            }
        }
        impl AAudioBackend for ToggleBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                mut process: Box<dyn Process>,
                _counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                let granted = Granted::new(
                    DeviceId("aaudio:default".into()),
                    Direction::Output,
                    48_000,
                    512,
                    2,
                    SampleFormat::F32,
                );
                process.prepare(&granted);
                self.events.lock().unwrap().push("open_stream");
                Ok((
                    granted,
                    Box::new(ToggleHandle {
                        fail_pause: Arc::clone(&self.fail_pause),
                        events: Arc::clone(&self.events),
                        process: Some(process),
                    }),
                ))
            }
        }
        struct CountDropProcess(Arc<AtomicUsize>);
        impl Process for CountDropProcess {
            fn prepare(&mut self, _granted: &Granted) {}
            fn process(&mut self, io: &mut Io<'_>) {
                io.output.fill(0.0);
            }
        }
        impl Drop for CountDropProcess {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let fail_pause = Arc::new(AtomicBool::new(true));
        let events = Arc::new(Mutex::new(Vec::new()));
        let drops = Arc::new(AtomicUsize::new(0));
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            ToggleBackend {
                fail_pause: Arc::clone(&fail_pause),
                events: Arc::clone(&events),
            },
        );

        // 1) Pause fails with disconnect (-899); close() then refuses post-close pause/resume
        let stream1 = adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(CountDropProcess(Arc::clone(&drops))),
            )
            .expect("first open succeeds");
        assert_eq!(
            stream1.pause(),
            Err(HostError::Backend {
                code: -899,
                text: "AAUDIO_ERROR_DISCONNECTED".into(),
            })
        );
        stream1
            .resume()
            .expect("resume while unpaused remains no-op");
        stream1.close();
        assert_eq!(drops.load(Ordering::Relaxed), 1);

        // 2) Route recovers -> reconnect on same adapter succeeds and pause/resume/close work cleanly
        fail_pause.store(false, Ordering::Release);
        let stream2 = adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(CountDropProcess(Arc::clone(&drops))),
            )
            .expect("reconnect after disconnect succeeds");
        stream2.pause().expect("pause succeeds after reconnect");
        stream2.resume().expect("resume succeeds after reconnect");
        stream2.close();
        assert_eq!(drops.load(Ordering::Relaxed), 2);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "open_stream",
                "start",
                "stop_and_close",
                "open_stream",
                "start",
                "pause",
                "start",
                "stop_and_close",
            ]
        );
    }

    #[test]
    fn aaudio_stream_shares_counters_with_callback_owner_and_preserves_teardown() {
        use std::sync::atomic::AtomicUsize;

        struct CountProcess {
            events: Arc<Mutex<Vec<&'static str>>>,
            calls: Arc<AtomicUsize>,
            drops: Arc<AtomicUsize>,
        }
        impl Process for CountProcess {
            fn prepare(&mut self, _granted: &Granted) {
                self.events.lock().unwrap().push("prepare");
            }
            fn process(&mut self, io: &mut Io<'_>) {
                self.calls.fetch_add(1, Ordering::Relaxed);
                io.output.fill(0.5);
            }
        }
        impl Drop for CountProcess {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::Relaxed);
                self.events.lock().unwrap().push("process_drop");
            }
        }

        struct SharedHandle {
            owner: Arc<Mutex<Option<AAudioCallbackOwner>>>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }
        impl AAudioStreamHandle for SharedHandle {
            fn start(&mut self) -> Result<(), HostError> {
                self.events.lock().unwrap().push("start");
                Ok(())
            }
            fn pause(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn stop_and_close(&mut self) {
                let mut guard = self.owner.lock().unwrap();
                if let Some(owner) = guard.as_ref() {
                    owner.signal_shutdown();
                    self.events.lock().unwrap().push("callback_shutdown");
                }
                if guard.take().is_some() {
                    self.events.lock().unwrap().push("owner_released");
                }
            }
        }

        struct SharedBackend {
            events: Arc<Mutex<Vec<&'static str>>>,
            active_owner: Mutex<Option<Arc<Mutex<Option<AAudioCallbackOwner>>>>>,
        }
        impl AAudioBackend for SharedBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                process: Box<dyn Process>,
                counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                let granted = Granted::new(
                    DeviceId("aaudio:default".into()),
                    Direction::Output,
                    48_000,
                    512,
                    2,
                    SampleFormat::F32,
                );
                let owner = Arc::new(Mutex::new(Some(
                    AAudioCallbackOwner::new_with_stream_counters(process, &granted, counters),
                )));
                *self.active_owner.lock().unwrap() = Some(Arc::clone(&owner));
                Ok((
                    granted,
                    Box::new(SharedHandle {
                        owner,
                        events: Arc::clone(&self.events),
                    }),
                ))
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            SharedBackend {
                events: Arc::clone(&events),
                active_owner: Mutex::new(None),
            },
        );
        let stream = adapter
            .open(
                &OpenRequest::new(Direction::Output),
                Box::new(CountProcess {
                    events: Arc::clone(&events),
                    calls: Arc::clone(&calls),
                    drops: Arc::clone(&drops),
                }),
            )
            .expect("open succeeds");

        let owner_arc = adapter
            .backend
            .active_owner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .clone();
        let mut out = vec![0.0f32; 512 * 2];

        assert!(owner_arc.lock().unwrap().as_mut().unwrap().render_callback(
            512,
            &mut out,
            &[],
            1_000_000
        ));
        assert!(out.iter().all(|&s| (s - 0.5).abs() < 1e-6));
        assert_eq!(stream.counters().callbacks.load(Ordering::Relaxed), 1);
        assert_eq!(stream.counters().frames.load(Ordering::Relaxed), 512);

        assert!(owner_arc.lock().unwrap().as_mut().unwrap().render_callback(
            512,
            &mut out,
            &[],
            2_000_000
        ));
        assert_eq!(stream.counters().callbacks.load(Ordering::Relaxed), 2);
        assert_eq!(stream.counters().frames.load(Ordering::Relaxed), 1024);
        assert_eq!(calls.load(Ordering::Relaxed), 2);

        stream.close();
        assert_eq!(drops.load(Ordering::Relaxed), 1);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "prepare",
                "start",
                "callback_shutdown",
                "process_drop",
                "owner_released",
            ]
        );
    }

    #[test]
    fn aaudio_callback_rt_zero_fill_on_zero_frames_and_post_shutdown() {
        struct ToneProcess;
        impl Process for ToneProcess {
            fn prepare(&mut self, _granted: &Granted) {}
            fn process(&mut self, io: &mut aethergate::Io<'_>) {
                io.output.fill(0.25);
            }
        }

        let granted = Granted::new(
            aethergate::DeviceId("aaudio:rt-audit".into()),
            aethergate::Direction::Output,
            48_000,
            256,
            2,
            aethergate::SampleFormat::F32,
        );
        let mut owner = AAudioCallbackOwner::new(Box::new(ToneProcess), &granted);
        let mut out = vec![0.9f32; 512];

        // 0-frame callback must not panic and must not poison counters.panics.
        assert!(owner.render_callback(0, &mut [], &[], 0));
        assert_eq!(owner.counters().panics.load(Ordering::Relaxed), 0);

        // Normal callback renders audio cleanly.
        assert!(owner.render_callback(256, &mut out, &[], 5_333_333));
        assert!(out.iter().all(|&s| (s - 0.25).abs() < 1e-6));

        // Post-shutdown callback must return false and zero-fill stale buffer deterministically.
        owner.signal_shutdown();
        out.fill(0.75);
        assert!(!owner.render_callback(256, &mut out, &[], 10_666_666));
        assert!(out.iter().all(|&s| s == 0.0));
        assert_eq!(owner.counters().panics.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn route_change_100_cycle_storm_and_lifecycle_stress() {
        use std::sync::Mutex;
        use std::sync::atomic::AtomicUsize;

        type SharedOwner = Arc<Mutex<Option<AAudioCallbackOwner>>>;

        struct StormProc {
            amp: f32,
        }
        impl Process for StormProc {
            fn prepare(&mut self, _granted: &Granted) {}
            fn process(&mut self, io: &mut aethergate::Io<'_>) {
                io.output.fill(self.amp);
            }
        }

        struct StormHandle {
            owner: SharedOwner,
            closes: Arc<AtomicUsize>,
        }
        impl AAudioStreamHandle for StormHandle {
            fn start(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn pause(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn stop_and_close(&mut self) {
                self.closes.fetch_add(1, Ordering::SeqCst);
                if let Some(owner) = self.owner.lock().unwrap().as_ref() {
                    owner.signal_shutdown();
                }
            }
        }

        struct StormBackend {
            opens: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
            last_owner: Arc<Mutex<Option<SharedOwner>>>,
        }
        impl AAudioBackend for StormBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                mut process: Box<dyn Process>,
                counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                let granted = Granted::new(
                    DeviceId("aaudio:bluetooth-route".into()),
                    Direction::Output,
                    48_000,
                    256,
                    2,
                    SampleFormat::F32,
                );
                process.prepare(&granted);
                let owner = Arc::new(Mutex::new(Some(
                    AAudioCallbackOwner::new_with_stream_counters(process, &granted, counters),
                )));
                *self.last_owner.lock().unwrap() = Some(Arc::clone(&owner));
                Ok((
                    granted,
                    Box::new(StormHandle {
                        owner,
                        closes: Arc::clone(&self.closes),
                    }),
                ))
            }
        }

        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let last_owner = Arc::new(Mutex::new(None));
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            StormBackend {
                opens: Arc::clone(&opens),
                closes: Arc::clone(&closes),
                last_owner: Arc::clone(&last_owner),
            },
        );

        let mut total_callbacks = 0u64;
        let mut total_frames = 0u64;
        let mut buf = vec![0.0f32; 256 * 2];

        for cycle in 0..100usize {
            let amp = if cycle % 2 == 0 { 0.25 } else { 0.5 };
            let stream = adapter
                .open(
                    &OpenRequest::new(Direction::Output),
                    Box::new(StormProc { amp }),
                )
                .expect("storm open");
            let owner = Arc::clone(last_owner.lock().unwrap().as_ref().unwrap());

            for cb in 0..4usize {
                let ns = (cb as u64) * 5_333_333;
                assert!(owner.lock().unwrap().as_mut().unwrap().render_callback(
                    256,
                    &mut buf,
                    &[],
                    ns,
                ));
                assert!(buf.iter().all(|&s| (s - amp).abs() < 1e-6));
            }

            let cbs = stream.counters().callbacks.load(Ordering::Relaxed);
            let frms = stream.counters().frames.load(Ordering::Relaxed);
            assert_eq!(cbs, 4);
            assert_eq!(frms, 4 * 256);
            assert_eq!(stream.counters().panics.load(Ordering::Relaxed), 0);
            total_callbacks += cbs;
            total_frames += frms;

            // Route disconnect / teardown
            drop(stream);

            // Stale callback after disconnect must return false and zero-fill deterministically
            buf.fill(0.9);
            assert!(!owner.lock().unwrap().as_mut().unwrap().render_callback(
                256,
                &mut buf,
                &[],
                99_000_000,
            ));
            assert!(buf.iter().all(|&s| s == 0.0));
        }

        assert_eq!(opens.load(Ordering::SeqCst), 100);
        assert_eq!(closes.load(Ordering::SeqCst), 100);
        assert_eq!(total_callbacks, 400);
        assert_eq!(total_frames, 102_400);
    }

    #[test]
    fn device_disconnect_burst_stale_generation_and_frame_bounds_gate() {
        use std::sync::atomic::AtomicUsize;

        struct BurstProc;
        impl Process for BurstProc {
            fn prepare(&mut self, _granted: &Granted) {}
            fn process(&mut self, io: &mut Io<'_>) {
                io.output.fill(0.25);
            }
        }

        type SharedOwner = Arc<Mutex<Option<AAudioCallbackOwner>>>;

        struct BurstHandle {
            owner: SharedOwner,
            closes: Arc<AtomicUsize>,
            closed: bool,
            fail_pause: bool,
        }
        impl AAudioStreamHandle for BurstHandle {
            fn start(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn pause(&mut self) -> Result<(), HostError> {
                if self.fail_pause {
                    Err(HostError::Backend {
                        code: -899,
                        text: "AAUDIO_ERROR_DISCONNECTED".into(),
                    })
                } else {
                    Ok(())
                }
            }
            fn stop_and_close(&mut self) {
                if let Some(owner) = self.owner.lock().unwrap().as_ref() {
                    owner.signal_shutdown();
                }
                if !self.closed {
                    self.closed = true;
                    self.closes.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        struct BurstBackend {
            opens: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
            last_owner: Arc<Mutex<Option<SharedOwner>>>,
        }
        impl AAudioBackend for BurstBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                mut process: Box<dyn Process>,
                counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                let idx = self.opens.fetch_add(1, Ordering::SeqCst);
                let granted = Granted::new(
                    DeviceId("aaudio:disconnect-burst".into()),
                    Direction::Output,
                    48_000,
                    256,
                    2,
                    SampleFormat::F32,
                );
                process.prepare(&granted);
                let owner = Arc::new(Mutex::new(Some(
                    AAudioCallbackOwner::new_with_stream_counters(process, &granted, counters),
                )));
                *self.last_owner.lock().unwrap() = Some(Arc::clone(&owner));
                Ok((
                    granted,
                    Box::new(BurstHandle {
                        owner,
                        closes: Arc::clone(&self.closes),
                        closed: false,
                        fail_pause: idx.is_multiple_of(3),
                    }),
                ))
            }
        }

        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let last_owner = Arc::new(Mutex::new(None));
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            BurstBackend {
                opens: Arc::clone(&opens),
                closes: Arc::clone(&closes),
                last_owner: Arc::clone(&last_owner),
            },
        );

        let mut stale_owners: Vec<SharedOwner> = Vec::new();
        let mut buf = vec![0.0f32; 256 * 2];
        let mut oversize_buf = vec![0.9f32; 4096 * 2];

        for burst in 0..30usize {
            let stream = adapter
                .open(&OpenRequest::new(Direction::Output), Box::new(BurstProc))
                .expect("burst open");
            let owner = Arc::clone(last_owner.lock().unwrap().as_ref().unwrap());

            // 1. Zero-frame and oversized-frame callback bounds never panic
            {
                let mut g = owner.lock().unwrap();
                let cb = g.as_mut().unwrap();
                cb.render_callback(0, &mut buf, &[], 0);
                buf.fill(0.9);
                // Oversized frame request beyond output slice len must zero-fill/clamp safely
                cb.render_callback(4096, &mut buf, &[], 1_000_000);
                // Valid 256-frame callback
                assert!(cb.render_callback(256, &mut buf, &[], 2_000_000));
                assert!(buf.iter().all(|&s| (s - 0.25).abs() < 1e-6));
            }

            // 2. Interleaved pause (disconnect error on every 3rd) + resume/close
            let _ = stream.pause();
            if burst.is_multiple_of(2) {
                let _ = stream.resume();
            }
            drop(stream);

            // 3. Stale-generation callback after disconnect/close must fail closed & zero-fill
            oversize_buf.fill(0.9);
            assert!(!owner.lock().unwrap().as_mut().unwrap().render_callback(
                256,
                &mut oversize_buf[..512],
                &[],
                99_000_000,
            ));
            assert!(oversize_buf[..512].iter().all(|&s| s == 0.0));
            stale_owners.push(owner);
        }

        // Replay all stale generation owners at end -> all must still reject & zero-fill
        for stale in stale_owners {
            buf.fill(0.8);
            assert!(!stale.lock().unwrap().as_mut().unwrap().render_callback(
                256,
                &mut buf,
                &[],
                123_000_000,
            ));
            assert!(buf.iter().all(|&s| s == 0.0));
        }

        assert_eq!(opens.load(Ordering::SeqCst), 30);
        assert_eq!(closes.load(Ordering::SeqCst), 30);
    }

    #[test]
    fn overflow_odd_buffer_bounds_and_concurrent_stop_reopen_race_gate() {
        use std::sync::atomic::AtomicUsize;

        struct RaceProc;
        impl Process for RaceProc {
            fn prepare(&mut self, _granted: &Granted) {}
            fn process(&mut self, io: &mut Io<'_>) {
                io.output.fill(0.15);
            }
        }

        type SharedOwner = Arc<Mutex<Option<AAudioCallbackOwner>>>;

        struct RaceHandle {
            owner: SharedOwner,
            closes: Arc<AtomicUsize>,
            closed: bool,
        }
        impl AAudioStreamHandle for RaceHandle {
            fn start(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn pause(&mut self) -> Result<(), HostError> {
                Ok(())
            }
            fn stop_and_close(&mut self) {
                if let Some(owner) = self.owner.lock().unwrap().as_ref() {
                    owner.signal_shutdown();
                }
                if !self.closed {
                    self.closed = true;
                    self.closes.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        struct RaceBackend {
            opens: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
            current_owner: Arc<Mutex<Option<SharedOwner>>>,
        }
        impl AAudioBackend for RaceBackend {
            fn open_stream(
                &self,
                _req: &OpenRequest,
                _mode: PerformanceMode,
                mut process: Box<dyn Process>,
                counters: Arc<Counters>,
                _stopped: Arc<AtomicBool>,
                _poisoned: Arc<AtomicBool>,
            ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
                self.opens.fetch_add(1, Ordering::SeqCst);
                let granted = Granted::new(
                    DeviceId("aaudio:race".into()),
                    Direction::Output,
                    48_000,
                    256,
                    2,
                    SampleFormat::F32,
                );
                process.prepare(&granted);
                let owner = Arc::new(Mutex::new(Some(
                    AAudioCallbackOwner::new_with_stream_counters(process, &granted, counters),
                )));
                *self.current_owner.lock().unwrap() = Some(Arc::clone(&owner));
                Ok((
                    granted,
                    Box::new(RaceHandle {
                        owner,
                        closes: Arc::clone(&self.closes),
                        closed: false,
                    }),
                ))
            }
        }

        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        let current_owner: Arc<Mutex<Option<SharedOwner>>> = Arc::new(Mutex::new(None));
        let adapter = AAudioLifecycleAdapter::new(
            AndroidAudioConfig::default(),
            RaceBackend {
                opens: Arc::clone(&opens),
                closes: Arc::clone(&closes),
                current_owner: Arc::clone(&current_owner),
            },
        );

        // 1. Extreme overflow & odd-slice bounds on active owner
        let probe_stream = adapter
            .open(&OpenRequest::new(Direction::Output), Box::new(RaceProc))
            .expect("probe open");
        let probe_owner = Arc::clone(current_owner.lock().unwrap().as_ref().unwrap());
        {
            let mut g = probe_owner.lock().unwrap();
            let cb = g.as_mut().unwrap();

            // Empty output slice
            let empty: &mut [f32] = &mut [];
            cb.render_callback(0, empty, &[], 0);
            cb.render_callback(256, empty, &[], 1);

            // usize::MAX and usize::MAX / 2 overflow checks
            let mut buf = vec![0.9f32; 512];
            cb.render_callback(usize::MAX, &mut buf, &[], 2);
            assert!(buf.iter().all(|&s| s == 0.0));
            buf.fill(0.9);
            cb.render_callback(usize::MAX / 2, &mut buf, &[], 3);
            assert!(buf.iter().all(|&s| s == 0.0));

            // Odd-length slice not divisible by channels (511 < 256 * 2)
            let mut odd = vec![0.9f32; 511];
            cb.render_callback(256, &mut odd, &[], 4);
            assert!(odd.iter().all(|&s| s == 0.0));

            // Valid 256-frame callback still works cleanly afterwards
            assert!(cb.render_callback(256, &mut buf, &[], 5));
            assert!(buf.iter().all(|&s| (s - 0.15).abs() < 1e-6));
        }
        drop(probe_stream);

        // 2. 500-iteration concurrent reopen/pause/resume/close vs render_callback race
        let done = Arc::new(AtomicBool::new(false));
        let done_cb = Arc::clone(&done);
        let owner_cb_ref = Arc::clone(&current_owner);

        // The race starts once the callback's thread runs: on a busy machine the opens could be over before it had a turn.
        let (running, started) = std::sync::mpsc::channel();
        let cb_thread = std::thread::spawn(move || {
            let mut buf = vec![0.0f32; 256 * 2];
            let mut iters = 0u64;
            running.send(()).expect("the test waits");
            while !done_cb.load(Ordering::Acquire) {
                if let Some(shared) = owner_cb_ref.lock().unwrap().as_ref().cloned()
                    && let Ok(mut g) = shared.lock()
                    && let Some(cb) = g.as_mut()
                {
                    let active = cb.render_callback(256, &mut buf, &[], iters * 1000);
                    if !active {
                        assert!(buf.iter().all(|&s| s == 0.0));
                    } else {
                        assert!(buf.iter().all(|&s| s.is_finite() && s.abs() <= 1.0));
                    }
                }
                iters += 1;
                std::thread::yield_now();
            }
        });
        started.recv().expect("the callback's thread runs");

        for i in 0..500usize {
            let s = adapter
                .open(&OpenRequest::new(Direction::Output), Box::new(RaceProc))
                .expect("race open");
            if i.is_multiple_of(3) {
                let _ = s.pause();
                let _ = s.resume();
            }
            if i.is_multiple_of(50) {
                std::thread::yield_now();
            }
            drop(s);
        }

        done.store(true, Ordering::Release);
        cb_thread.join().expect("callback race thread panicked");

        assert_eq!(opens.load(Ordering::SeqCst), 501);
        assert_eq!(closes.load(Ordering::SeqCst), 501);
    }
}
