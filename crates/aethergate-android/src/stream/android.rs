use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    slice,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use aethergate::{
    Counters, DeviceChoice, DeviceId, Direction, Granted, Host, HostError, IoTime, Mode, OpenError,
    OpenRequest, Process, SampleFormat, Stream, Want, below_floor, runner::Runner,
};
use ndk_sys as ffi;

use super::callback_slot::CallbackSlot;
use crate::{
    AAudioBackend, AAudioLifecycleAdapter, AAudioStreamHandle, AndroidAudioConfig, PerformanceMode,
};

const CHANNELS: usize = 2;
const MAX_CALLBACK_FRAMES: usize = 65_536;
const START_TIMEOUT: Duration = Duration::from_millis(500);

pub(crate) fn open(
    config: AndroidAudioConfig,
    request: &OpenRequest,
    process: Box<dyn Process>,
) -> Result<Stream, OpenError> {
    AAudioLifecycleAdapter::new(config, NativeBackend).open(request, process)
}

struct NativeBackend;

struct Callback {
    runner: Runner,
    frame: u64,
    counters: Arc<Counters>,
    runner_counters: Arc<Counters>,
    runner_poisoned: Arc<AtomicBool>,
    poisoned: Arc<AtomicBool>,
    first: bool,
    /// When the stream was opened: the origin of each call's time.
    opened: Instant,
}

struct Context {
    callback: CallbackSlot<Option<Callback>>,
    stopped: Arc<AtomicBool>,
}

impl Context {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.callback.close();
    }
}

struct Builder(NonNull<ffi::AAudioStreamBuilder>);

impl Builder {
    fn new() -> Result<Self, OpenError> {
        let mut ptr = ptr::null_mut();
        // SAFETY: AAudio initializes this writable out pointer.
        check("create builder", unsafe {
            ffi::AAudio_createStreamBuilder(&mut ptr)
        })?;
        NonNull::new(ptr)
            .map(Self)
            .ok_or_else(|| unsupported("missing AAudio stream builder"))
    }
}

impl Drop for Builder {
    fn drop(&mut self) {
        // SAFETY: Builder uniquely owns the valid handle.
        unsafe { ffi::AAudioStreamBuilder_delete(self.0.as_ptr()) };
    }
}

struct NativeStream {
    stream: Option<NonNull<ffi::AAudioStream>>,
    context: Option<Box<Context>>,
}

// SAFETY: only the adapter's serialized control owner uses the stream pointer. Native callbacks
// receive the separate stable Context, which synchronizes access to its callback state.
unsafe impl Send for NativeStream {}

impl AAudioBackend for NativeBackend {
    fn open_stream(
        &self,
        request: &OpenRequest,
        mode: PerformanceMode,
        process: Box<dyn Process>,
        counters: Arc<Counters>,
        stopped: Arc<AtomicBool>,
        poisoned: Arc<AtomicBool>,
    ) -> Result<(Granted, Box<dyn AAudioStreamHandle>), OpenError> {
        if request.direction != Direction::Output
            || request.device != DeviceChoice::Default
            || request.mode == Mode::Exclusive
        {
            return Err(unsupported(
                "AAudio slice supports shared default stereo output",
            ));
        }
        let (mut rate, mut period) = (requested(request.rate)?, requested(request.period_frames)?);
        if !allows(request.channels, CHANNELS as u16) {
            return Err(unsupported("AAudio slice requires stereo"));
        }
        // A preference the device cannot meet is dropped, and its own value is taken.
        let (granted, native) = loop {
            match NativeStream::open(request, mode, rate, period, &stopped) {
                Err(OpenError::BelowFloor { .. })
                    if period != 0 && matches!(request.period_frames, Want::Prefer(_)) =>
                {
                    period = 0;
                }
                Err(OpenError::Unsupported { .. })
                    if rate != 0 && matches!(request.rate, Want::Prefer(_)) =>
                {
                    rate = 0;
                }
                opened => break opened?,
            }
            // Closing the refused stream marked it stopped, and the next one shares the mark.
            stopped.store(false, Ordering::Release);
        };
        let runner = Runner::new(process, &granted, None);
        let callback = Callback {
            runner_counters: runner.counters(),
            runner_poisoned: runner.poisoned(),
            runner,
            frame: 0,
            counters,
            poisoned,
            first: true,
            opened: Instant::now(),
        };
        if native
            .context()
            .callback
            .with_state(|slot| *slot = Some(callback))
            .is_none()
        {
            return Err(unsupported("AAudio disconnected during open"));
        }
        Ok((granted, Box::new(native)))
    }
}

fn requested(value: Want<u32>) -> Result<i32, OpenError> {
    match value {
        Want::Require(value) if value > 0 => {
            i32::try_from(value).map_err(|_| unsupported("AAudio request exceeds i32"))
        }
        Want::Require(_) => Err(unsupported("zero is not a concrete AAudio requirement")),
        Want::Prefer(value) => Ok(i32::try_from(value).unwrap_or(0)),
        _ => Ok(0),
    }
}

fn allows<T: Ord>(want: Want<T>, value: T) -> bool {
    match want {
        Want::Require(required) => value == required,
        Want::AtMost(max) => value <= max,
        _ => true,
    }
}

fn granted(
    request: &OpenRequest,
    stream: NonNull<ffi::AAudioStream>,
) -> Result<Granted, OpenError> {
    let ptr = stream.as_ptr();
    // SAFETY: the control owner has a live stream and has not started it yet.
    let (rate, frames, channels, format, sharing) = unsafe {
        let mut frames = ffi::AAudioStream_getFramesPerDataCallback(ptr);
        if frames == 0 {
            frames = ffi::AAudioStream_getFramesPerBurst(ptr);
        }
        (
            ffi::AAudioStream_getSampleRate(ptr),
            frames,
            ffi::AAudioStream_getChannelCount(ptr),
            ffi::AAudioStream_getFormat(ptr),
            ffi::AAudioStream_getSharingMode(ptr),
        )
    };
    if rate > 0
        && let Want::Require(period) | Want::AtMost(period) = request.period_frames
        && below_floor(period, rate as u32)
    {
        return Err(OpenError::BelowFloor {
            period_ns: u64::from(period) * 1_000_000_000 / rate as u64,
        });
    }
    if rate <= 0
        || frames <= 0
        || frames as usize > MAX_CALLBACK_FRAMES
        || channels as usize != CHANNELS
        || format != ffi::AAUDIO_FORMAT_PCM_FLOAT
        || sharing != ffi::AAUDIO_SHARING_MODE_SHARED as i32
        || !allows(request.rate, rate as u32)
        || !allows(request.period_frames, frames as u32)
    {
        return Err(unsupported(
            "AAudio grant does not match the stereo f32 request",
        ));
    }
    if below_floor(frames as u32, rate as u32) {
        return Err(OpenError::BelowFloor {
            period_ns: frames as u64 * 1_000_000_000 / rate as u64,
        });
    }
    Ok(Granted::new(
        DeviceId("aaudio:default".into()),
        Direction::Output,
        rate as u32,
        frames as u32,
        CHANNELS as u16,
        SampleFormat::F32,
    ))
}

impl NativeStream {
    /// Opens and checks a stream without starting it. A rate or period of 0 is the device's own.
    fn open(
        request: &OpenRequest,
        mode: PerformanceMode,
        rate: i32,
        period: i32,
        stopped: &Arc<AtomicBool>,
    ) -> Result<(Granted, Self), OpenError> {
        let builder = Builder::new()?;
        let context = Box::new(Context {
            callback: CallbackSlot::new(None),
            stopped: Arc::clone(stopped),
        });
        let context_ptr = ptr::from_ref(context.as_ref()).cast_mut().cast::<c_void>();
        let mode = match mode {
            PerformanceMode::LowLatency => ffi::AAUDIO_PERFORMANCE_MODE_LOW_LATENCY,
            PerformanceMode::PowerSaving => ffi::AAUDIO_PERFORMANCE_MODE_POWER_SAVING,
        };
        let builder = builder.0.as_ptr();
        let mut stream = ptr::null_mut();
        // SAFETY: all calls use the live builder. The callback pointer has stable Box storage.
        let result = unsafe {
            ffi::AAudioStreamBuilder_setDirection(builder, ffi::AAUDIO_DIRECTION_OUTPUT as i32);
            ffi::AAudioStreamBuilder_setSharingMode(
                builder,
                ffi::AAUDIO_SHARING_MODE_SHARED as i32,
            );
            ffi::AAudioStreamBuilder_setFormat(builder, ffi::AAUDIO_FORMAT_PCM_FLOAT);
            ffi::AAudioStreamBuilder_setChannelCount(builder, CHANNELS as i32);
            ffi::AAudioStreamBuilder_setPerformanceMode(builder, mode as i32);
            if rate > 0 {
                ffi::AAudioStreamBuilder_setSampleRate(builder, rate);
            }
            if period > 0 {
                ffi::AAudioStreamBuilder_setFramesPerDataCallback(builder, period);
            }
            ffi::AAudioStreamBuilder_setDataCallback(builder, Some(data_callback), context_ptr);
            ffi::AAudioStreamBuilder_setErrorCallback(builder, Some(error_callback), context_ptr);
            ffi::AAudioStreamBuilder_openStream(builder, &mut stream)
        };
        let native = Self {
            stream: NonNull::new(stream),
            context: Some(context),
        };
        if [
            ffi::AAUDIO_ERROR_INVALID_RATE,
            ffi::AAUDIO_ERROR_OUT_OF_RANGE,
        ]
        .contains(&result)
        {
            return Err(unsupported("the device refused the rate or the period"));
        }
        check("open", result)?;
        let stream = native
            .stream
            .ok_or_else(|| unsupported("missing AAudio stream handle"))?;
        Ok((granted(request, stream)?, native))
    }

    fn context(&self) -> &Context {
        self.context
            .as_deref()
            .expect("context lives until native close")
    }

    fn transition(
        &self,
        action: &'static str,
        command: unsafe extern "C" fn(*mut ffi::AAudioStream) -> i32,
        expected: i32,
    ) -> Result<(), HostError> {
        let Some(stream) = self.stream else {
            return Err(host_error(action, ffi::AAUDIO_ERROR_INVALID_STATE));
        };
        let stream = stream.as_ptr();
        // SAFETY: this is the live stream's control thread and the command belongs to AAudio.
        let result = unsafe { command(stream) };
        if result != 0 {
            return Err(host_error(action, result));
        }
        let deadline = Instant::now() + START_TIMEOUT;
        // SAFETY: only the serialized control owner can close the stream.
        let mut state = unsafe { ffi::AAudioStream_getState(stream) };
        loop {
            if self.context().stopped.load(Ordering::Acquire)
                || state == ffi::AAUDIO_STREAM_STATE_DISCONNECTED as i32
            {
                return Err(host_error(action, ffi::AAUDIO_ERROR_DISCONNECTED));
            }
            if state == expected {
                return Ok(());
            }
            let timeout = deadline
                .saturating_duration_since(Instant::now())
                .as_nanos() as i64;
            if timeout == 0 {
                return Err(host_error(action, ffi::AAUDIO_ERROR_TIMEOUT));
            }
            let mut next = state;
            // SAFETY: stream is live, next is writable, and this wait is on the control queue.
            let result =
                unsafe { ffi::AAudioStream_waitForStateChange(stream, state, &mut next, timeout) };
            if result != 0 {
                return Err(host_error(action, result));
            }
            state = next;
        }
    }
}

impl AAudioStreamHandle for NativeStream {
    fn start(&mut self) -> Result<(), HostError> {
        self.transition(
            "start",
            ffi::AAudioStream_requestStart,
            ffi::AAUDIO_STREAM_STATE_STARTED as i32,
        )
    }

    fn pause(&mut self) -> Result<(), HostError> {
        self.transition(
            "pause",
            ffi::AAudioStream_requestPause,
            ffi::AAUDIO_STREAM_STATE_PAUSED as i32,
        )
    }

    fn stop_and_close(&mut self) {
        let Some(context) = self.context.take() else {
            return;
        };
        context.stop();
        let result = self.stream.take().map_or(0, |stream| {
            // SAFETY: the serialized owner closes this stream exactly once, outside callbacks.
            unsafe {
                ffi::AAudioStream_requestStop(stream.as_ptr());
                ffi::AAudioStream_close(stream.as_ptr())
            }
        });
        drop(context.callback.drain());
        if result != 0 {
            // A failed close cannot establish that native code has discarded its user pointer.
            // Preserve the empty, permanently closed context, while releasing the Rust Process.
            Box::leak(context);
        }
    }
}

impl Drop for NativeStream {
    fn drop(&mut self) {
        self.stop_and_close();
    }
}

unsafe extern "C" fn error_callback(
    _stream: *mut ffi::AAudioStream,
    user: *mut c_void,
    _error: i32,
) {
    // SAFETY: AAudio received this stable Context during open and we keep it until close.
    if let Some(context) = unsafe { user.cast::<Context>().as_ref() } {
        context.stop();
    }
}

unsafe extern "C" fn data_callback(
    stream: *mut ffi::AAudioStream,
    user: *mut c_void,
    data: *mut c_void,
    frames: i32,
) -> i32 {
    let stop = ffi::AAUDIO_CALLBACK_RESULT_STOP as i32;
    // SAFETY: this is the registered stable user pointer kept alive until native close.
    let Some(context) = (unsafe { user.cast::<Context>().as_ref() }) else {
        return stop;
    };
    if frames <= 0 || data.is_null() {
        context.stop();
        return stop;
    }
    let frames = frames as usize;
    if frames > MAX_CALLBACK_FRAMES {
        context.stop();
        return stop;
    }
    // SAFETY: only the validated f32 stereo output grant is started. AAudio provides
    // frames × channels writable samples for this call.
    let output = unsafe { slice::from_raw_parts_mut(data.cast::<f32>(), frames * CHANNELS) };
    if !context.stopped.load(Ordering::Acquire) {
        let rendered = context.callback.with_state(|slot| {
            let Some(callback) = slot.as_mut() else {
                return false;
            };
            if callback.first {
                callback.runner.prime(output);
                callback.first = false;
            }
            // When the call began, so that the runner can tell a late one.
            let now = callback.opened.elapsed().as_nanos() as u64;
            callback
                .runner
                .run(frames, output, &[], IoTime::new(callback.frame, now, 0));
            callback.frame = callback.frame.saturating_add(frames as u64);
            for (to, from) in [
                (
                    &callback.counters.callbacks,
                    &callback.runner_counters.callbacks,
                ),
                (&callback.counters.frames, &callback.runner_counters.frames),
                (&callback.counters.late, &callback.runner_counters.late),
                (&callback.counters.panics, &callback.runner_counters.panics),
                (&callback.counters.primes, &callback.runner_counters.primes),
            ] {
                to.store(from.load(Ordering::Relaxed), Ordering::Relaxed);
            }
            // SAFETY: the stream of this call; the documentation allows this read inside a callback.
            let ran_dry = unsafe { ffi::AAudioStream_getXRunCount(stream) };
            callback
                .counters
                .starved
                .store(ran_dry.max(0) as u64, Ordering::Relaxed);
            !callback.runner_poisoned.load(Ordering::Acquire) || {
                callback.poisoned.store(true, Ordering::Release);
                false
            }
        });
        if rendered == Some(true) && !context.stopped.load(Ordering::Acquire) {
            return ffi::AAUDIO_CALLBACK_RESULT_CONTINUE as i32;
        }
    }
    output.fill(0.0);
    context.stop();
    stop
}

fn check(action: &str, result: i32) -> Result<(), OpenError> {
    if result == 0 {
        Ok(())
    } else {
        Err(OpenError::Backend {
            code: i64::from(result),
            text: format!("AAudio {action}"),
        })
    }
}

fn host_error(action: &str, result: i32) -> HostError {
    HostError::Backend {
        code: i64::from(result),
        text: format!("AAudio {action}"),
    }
}

fn unsupported(what: &str) -> OpenError {
    OpenError::Unsupported { what: what.into() }
}
