//! The real iOS: AudioToolbox's RemoteIO unit and AVFAudio's shared session.
//!
//! Safety, for the whole module: the types and signatures are those of `AUComponent.h`, `AudioUnitProperties.h`,
//! `CoreAudioBaseTypes.h` and `AVAudioSession.h`. Every property value is a live Rust value of the size passed with it.
//! Each Objective-C call is cast to its method's own signature, and runs inside an autorelease pool.

use std::ffi::{CStr, c_char, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use crate::os::{Os, OsError, Unit, UnitGrant};
use crate::recreate::{Notices, RouteChangeReason, SessionFormat, SessionNotice};
use crate::slot::{BufferList, CHANNELS, TimeStamp, render};

const fn fourcc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

const SCOPE_GLOBAL: u32 = 0;
const SCOPE_INPUT: u32 = 1;
const SCOPE_OUTPUT: u32 = 2;
const STREAM_FORMAT: u32 = 8;
const MAX_FRAMES: u32 = 14;
const RENDER_CALLBACK: u32 = 23;
const ENABLE_IO: u32 = 2003;
const LINEAR_PCM: u32 = fourcc(b"lpcm");
const FLOAT_PACKED: u32 = 1 | (1 << 3);

#[repr(C)]
struct Description {
    kind: u32,
    sub_type: u32,
    manufacturer: u32,
    flags: u32,
    mask: u32,
}

/// `AudioStreamBasicDescription`.
#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq)]
struct Format {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}
const _: () = assert!(size_of::<Format>() == 40);

type RenderFn =
    unsafe extern "C" fn(*mut c_void, *mut u32, *const TimeStamp, u32, u32, *mut BufferList) -> i32;

#[repr(C)]
struct Callback {
    proc_: RenderFn,
    refcon: *mut c_void,
}

type Raw = *mut c_void;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioComponentFindNext(after: Raw, desc: *const Description) -> Raw;
    fn AudioComponentInstanceNew(component: Raw, out: *mut Raw) -> i32;
    fn AudioComponentInstanceDispose(unit: Raw) -> i32;
    fn AudioUnitInitialize(unit: Raw) -> i32;
    fn AudioUnitUninitialize(unit: Raw) -> i32;
    fn AudioOutputUnitStart(unit: Raw) -> i32;
    fn AudioOutputUnitStop(unit: Raw) -> i32;
    fn AudioUnitSetProperty(
        unit: Raw,
        id: u32,
        scope: u32,
        element: u32,
        data: *const c_void,
        size: u32,
    ) -> i32;
    fn AudioUnitGetProperty(
        unit: Raw,
        id: u32,
        scope: u32,
        element: u32,
        data: *mut c_void,
        size: *mut u32,
    ) -> i32;
}

#[link(name = "AVFAudio", kind = "framework")]
unsafe extern "C" {
    static AVAudioSessionCategoryPlayback: Raw;
    static AVAudioSessionInterruptionNotification: Raw;
    static AVAudioSessionRouteChangeNotification: Raw;
    static AVAudioSessionMediaServicesWereResetNotification: Raw;
    static AVAudioSessionInterruptionTypeKey: Raw;
    static AVAudioSessionInterruptionOptionKey: Raw;
    static AVAudioSessionRouteChangeReasonKey: Raw;
}
unsafe extern "C" {
    /// The class of a block that captures nothing (libSystem).
    static _NSConcreteGlobalBlock: [*const c_void; 32];
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Raw;
    fn sel_registerName(name: *const c_char) -> Raw;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> Raw;
    fn objc_autoreleasePoolPop(pool: Raw);
}

struct Pool(Raw);
impl Pool {
    fn new() -> Pool {
        // SAFETY: popped by the drop, on this thread.
        Pool(unsafe { objc_autoreleasePoolPush() })
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: the pool this value pushed.
        unsafe { objc_autoreleasePoolPop(self.0) }
    }
}

/// Sends `$sel` to `$to` as a method of the given C signature.
macro_rules! send {
    ($to:expr, $sel:literal, ($($arg:expr => $ty:ty),*) -> $ret:ty) => {{
        // SAFETY: `$to` answers `$sel`, whose signature this is (see the module's note).
        unsafe {
            let call: unsafe extern "C" fn(Raw, Raw $(, $ty)*) -> $ret =
                std::mem::transmute(objc_msgSend as *const ());
            let sel: &CStr = $sel;
            call($to, sel_registerName(sel.as_ptr()) $(, $arg)*)
        }
    }};
}

fn session() -> Raw {
    // SAFETY: AVFAudio is linked, so the class exists.
    let class = unsafe { objc_getClass(c"AVAudioSession".as_ptr()) };
    send!(class, c"sharedInstance", () -> Raw)
}

fn done(call: &'static str, ok: bool, error: Raw) -> Result<(), OsError> {
    if ok {
        return Ok(());
    }
    let code = if error.is_null() {
        0
    } else {
        send!(error, c"code", () -> isize) as i64
    };
    Err(OsError { call, code })
}

fn check(call: &'static str, status: i32) -> Result<(), OsError> {
    if status == 0 {
        Ok(())
    } else {
        let code = status.into();
        Err(OsError { call, code })
    }
}

fn set<T>(unit: Raw, id: u32, scope: u32, element: u32, value: &T) -> i32 {
    // SAFETY: a live `T` and its size.
    unsafe {
        let data = (value as *const T).cast();
        AudioUnitSetProperty(unit, id, scope, element, data, size_of::<T>() as u32)
    }
}

fn get<T: Copy>(unit: Raw, id: u32, scope: u32, element: u32, out: &mut T) -> i32 {
    let mut size = size_of::<T>() as u32;
    // SAFETY: a live plain C value and its size.
    let status = unsafe {
        let data = (out as *mut T).cast();
        AudioUnitGetProperty(unit, id, scope, element, data, &mut size)
    };
    if status == 0 && size as usize != size_of::<T>() {
        return crate::slot::PARAM_ERROR;
    }
    status
}

pub(crate) struct Ios;

impl Os for Ios {
    fn activate(&mut self) -> Result<(), OsError> {
        let _pool = Pool::new();
        let s = session();
        let mut error: Raw = null_mut();
        // SAFETY: a constant of the linked framework.
        let playback = unsafe { AVAudioSessionCategoryPlayback };
        let ok = send!(s, c"setCategory:error:", (playback => Raw, &mut error => *mut Raw) -> bool);
        done("AVAudioSession setCategory", ok, error)?;
        let ok = send!(s, c"setActive:error:", (true => bool, &mut error => *mut Raw) -> bool);
        done("AVAudioSession setActive", ok, error)
    }

    fn deactivate(&mut self) -> Result<(), OsError> {
        let _pool = Pool::new();
        let mut error: Raw = null_mut();
        let ok =
            send!(session(), c"setActive:error:", (false => bool, &mut error => *mut Raw) -> bool);
        done("AVAudioSession setActive", ok, error)
    }

    fn prefer_rate(&mut self, rate: f64) -> Result<(), OsError> {
        let _pool = Pool::new();
        let mut error: Raw = null_mut();
        let ok = send!(session(), c"setPreferredSampleRate:error:", (rate => f64, &mut error => *mut Raw) -> bool);
        done("AVAudioSession setPreferredSampleRate", ok, error)
    }

    fn rate(&mut self) -> f64 {
        let _pool = Pool::new();
        send!(session(), c"sampleRate", () -> f64)
    }

    fn buffer_seconds(&mut self) -> f64 {
        let _pool = Pool::new();
        send!(session(), c"IOBufferDuration", () -> f64)
    }

    fn latency_seconds(&mut self) -> f64 {
        let _pool = Pool::new();
        send!(session(), c"outputLatency", () -> f64)
    }

    fn create(&mut self) -> Result<Unit, OsError> {
        let desc = Description {
            kind: fourcc(b"auou"),
            sub_type: fourcc(b"rioc"),
            manufacturer: fourcc(b"appl"),
            flags: 0,
            mask: 0,
        };
        let mut unit: Raw = null_mut();
        // SAFETY: live values.
        let status = unsafe {
            let component = AudioComponentFindNext(null_mut(), &desc);
            if component.is_null() {
                return check("AudioComponentFindNext", crate::slot::PARAM_ERROR).map(|()| Unit(0));
            }
            AudioComponentInstanceNew(component, &mut unit)
        };
        check("AudioComponentInstanceNew", status)?;
        Ok(Unit(unit as usize))
    }

    fn initialize(
        &mut self,
        unit: Unit,
        rate: f64,
        max_frames: u32,
        token: usize,
    ) -> Result<UnitGrant, OsError> {
        let unit = unit.0 as Raw;
        check("EnableIO", set(unit, ENABLE_IO, SCOPE_INPUT, 1, &0u32))?;
        check(
            "MaximumFramesPerSlice",
            set(unit, MAX_FRAMES, SCOPE_GLOBAL, 0, &max_frames),
        )?;
        let frame = (CHANNELS * size_of::<f32>()) as u32;
        let asked = Format {
            rate,
            id: LINEAR_PCM,
            flags: FLOAT_PACKED,
            bytes_per_packet: frame,
            frames_per_packet: 1,
            bytes_per_frame: frame,
            channels: CHANNELS as u32,
            bits: 32,
            reserved: 0,
        };
        check(
            "StreamFormat",
            set(unit, STREAM_FORMAT, SCOPE_INPUT, 0, &asked),
        )?;
        let callback = Callback {
            proc_: render,
            refcon: token as Raw,
        };
        check(
            "SetRenderCallback",
            set(unit, RENDER_CALLBACK, SCOPE_INPUT, 0, &callback),
        )?;
        // SAFETY: a unit this value created.
        check("AudioUnitInitialize", unsafe { AudioUnitInitialize(unit) })?;
        let (mut ours, mut device, mut max) = (Format::default(), Format::default(), 0u32);
        let read = check(
            "read StreamFormat",
            get(unit, STREAM_FORMAT, SCOPE_INPUT, 0, &mut ours),
        )
        .and_then(|()| {
            check(
                "read device format",
                get(unit, STREAM_FORMAT, SCOPE_OUTPUT, 0, &mut device),
            )
        })
        .and_then(|()| {
            check(
                "read MaximumFramesPerSlice",
                get(unit, MAX_FRAMES, SCOPE_GLOBAL, 0, &mut max),
            )
        });
        if let Err(e) = read {
            // SAFETY: as above. The caller gets a unit that is not initialised, as promised.
            unsafe { AudioUnitUninitialize(unit) };
            return Err(e);
        }
        Ok(UnitGrant {
            rate: ours.rate,
            device_rate: device.rate,
            max_frames: max,
            format_kept: Format { rate, ..ours } == asked,
        })
    }

    fn start(&mut self, unit: Unit) -> Result<(), OsError> {
        // SAFETY: a unit this value created, not disposed (the same for the three below).
        check("AudioOutputUnitStart", unsafe {
            AudioOutputUnitStart(unit.0 as Raw)
        })
    }
    fn stop(&mut self, unit: Unit) -> Result<(), OsError> {
        // SAFETY: see `start`.
        check("AudioOutputUnitStop", unsafe {
            AudioOutputUnitStop(unit.0 as Raw)
        })
    }
    fn uninitialize(&mut self, unit: Unit) -> Result<(), OsError> {
        // SAFETY: see `start`.
        check("AudioUnitUninitialize", unsafe {
            AudioUnitUninitialize(unit.0 as Raw)
        })
    }
    fn dispose(&mut self, unit: Unit) -> Result<(), OsError> {
        // SAFETY: see `start`.
        check("AudioComponentInstanceDispose", unsafe {
            AudioComponentInstanceDispose(unit.0 as Raw)
        })
    }
    fn observe(&mut self, notices: Notices) -> u64 {
        register();
        let id = NEXT_OBSERVER.fetch_add(1, Relaxed);
        observers().push((id, notices));
        id
    }
    fn unobserve(&mut self, observer: u64) {
        observers().retain(|(id, _)| *id != observer);
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The session's notifications. Three observers are added once and stay for the life of the app; each reads its
// notification and posts one `SessionNotice` to every open stream.

/// Where the open streams take their notices.
static OBSERVERS: Mutex<Vec<(u64, Notices)>> = Mutex::new(Vec::new());
static NEXT_OBSERVER: AtomicU64 = AtomicU64::new(1);

fn observers() -> MutexGuard<'static, Vec<(u64, Notices)>> {
    OBSERVERS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn post(notice: SessionNotice) {
    // Cloned out: a post never runs under the list's lock.
    let to: Vec<Notices> = observers().iter().map(|(_, n)| n.clone()).collect();
    for notices in to {
        notices.post(&notice);
    }
}

/// The unsigned number under `key` in a notification's `userInfo`.
fn number(info: Raw, key: Raw) -> Option<u64> {
    if info.is_null() {
        return None;
    }
    let value = send!(info, c"objectForKey:", (key => Raw) -> Raw);
    (!value.is_null()).then(|| send!(value, c"unsignedIntegerValue", () -> usize) as u64)
}

/// The layout of an Objective-C block that captures nothing (`Block_private.h`).
#[repr(C)]
struct Block {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: Invoke,
    descriptor: *const BlockDescriptor,
}
#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}
type Invoke = unsafe extern "C" fn(*const Block, Raw);
const BLOCK_IS_GLOBAL: i32 = 1 << 28;

/// Runs `f` for a notification. Nothing unwinds into the notification center.
fn observed(f: impl FnOnce()) {
    let _pool = Pool::new();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
}

/// # Safety
/// Called by the notification center with a live `NSNotification` (the same for the two below).
unsafe extern "C" fn on_interruption(_: *const Block, note: Raw) {
    observed(|| {
        let info = send!(note, c"userInfo", () -> Raw);
        // SAFETY: constants of the linked framework.
        let (kind, option) = unsafe {
            (
                AVAudioSessionInterruptionTypeKey,
                AVAudioSessionInterruptionOptionKey,
            )
        };
        match number(info, kind) {
            // AVAudioSessionInterruptionTypeBegan.
            Some(1) => post(SessionNotice::InterruptionBegan),
            // Ended. Bit 0 of the options: AVAudioSessionInterruptionOptionShouldResume.
            Some(0) => post(SessionNotice::InterruptionEnded {
                should_resume: number(info, option).unwrap_or(0) & 1 != 0,
            }),
            _ => {}
        }
    });
}

/// # Safety
/// See [`on_interruption`].
unsafe extern "C" fn on_route(_: *const Block, note: Raw) {
    observed(|| {
        let info = send!(note, c"userInfo", () -> Raw);
        // SAFETY: a constant of the linked framework.
        let key = unsafe { AVAudioSessionRouteChangeReasonKey };
        let reason = RouteChangeReason::from_raw(number(info, key).unwrap_or(0));
        let s = session();
        let rate = send!(s, c"sampleRate", () -> f64);
        let seconds = send!(s, c"IOBufferDuration", () -> f64);
        let now = SessionFormat {
            rate: rate as u32,
            period_frames: (seconds * rate).round() as u32,
            // The unit's own side is always stereo, whatever the route has.
            channels: CHANNELS as u16,
        };
        post(SessionNotice::RouteChanged { reason, now });
    });
}

/// # Safety
/// See [`on_interruption`].
unsafe extern "C" fn on_reset(_: *const Block, _: Raw) {
    observed(|| post(SessionNotice::MediaServicesReset));
}

/// Adds the three observers, once.
fn register() {
    static ONCE: Once = Once::new();
    static DESCRIPTOR: BlockDescriptor = BlockDescriptor {
        reserved: 0,
        size: size_of::<Block>(),
    };
    ONCE.call_once(|| {
        let _pool = Pool::new();
        // SAFETY: Foundation is linked, so the class exists.
        let class = unsafe { objc_getClass(c"NSNotificationCenter".as_ptr()) };
        let center = send!(class, c"defaultCenter", () -> Raw);
        // SAFETY: constants of the linked framework.
        let names: [(Raw, Invoke); 3] = unsafe {
            [
                (AVAudioSessionInterruptionNotification, on_interruption),
                (AVAudioSessionRouteChangeNotification, on_route),
                (AVAudioSessionMediaServicesWereResetNotification, on_reset),
            ]
        };
        for (name, invoke) in names {
            // A global block: it captures nothing and is never copied or freed. Kept for the life of the app, as
            // its observer is.
            let block: &'static Block = Box::leak(Box::new(Block {
                isa: (&raw const _NSConcreteGlobalBlock).cast(),
                flags: BLOCK_IS_GLOBAL,
                reserved: 0,
                invoke,
                descriptor: &DESCRIPTOR,
            }));
            // On the posting thread (no queue): `Notices::post` never blocks it. The center keeps the observer.
            let _ = send!(center, c"addObserverForName:object:queue:usingBlock:",
                (name => Raw, null_mut() => Raw, null_mut() => Raw, block as *const Block => *const Block) -> Raw);
        }
    });
}
