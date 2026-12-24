//! The real HAL: Apple's CoreAudio functions behind the [`Hal`] trait.
//!
//! Safety, for the whole module:
//! - The `#[repr(C)]` types and the function signatures are those of Apple's `AudioHardware.h` and `CFString.h`.
//! - Every out-buffer is a live Rust value of at least the byte size passed with it. A reply is read only within the
//!   size CoreAudio returned.
//! - The client data of a callback or a listener is a box that this binding owns. It is freed only after CoreAudio has
//!   confirmed the removal, and leaked if the removal fails.

#![allow(clippy::redundant_allocation)] // a boxed `Arc` gives CoreAudio an address that does not move

use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use aethergate::Direction;

use crate::hal::{
    Cycle, DeviceId, Hal, HalError, Handler, Input, IoProcId, Latency, ListenerId,
    MicrophoneAccess, Notice, Output, RawBuffer, Stamp, fourcc,
};

const SYSTEM_OBJECT: u32 = 1;
const ELEMENT_MAIN: u32 = 0;
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_OUTPUT: u32 = fourcc(b"outp");
const SCOPE_INPUT: u32 = fourcc(b"inpt");
const SCOPE_WILDCARD: u32 = fourcc(b"****");

const HW_DEVICES: u32 = fourcc(b"dev#");
const HW_DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
const HW_DEFAULT_INPUT: u32 = fourcc(b"dIn ");
const OBJ_NAME: u32 = fourcc(b"lnam");
const OBJ_ELEMENT_NAME: u32 = fourcc(b"lchn");
const DEV_UID: u32 = fourcc(b"uid ");
const DEV_TRANSPORT: u32 = fourcc(b"tran");
const DEV_DATA_SOURCE: u32 = fourcc(b"ssrc");
const DEV_RUNNING_SOMEWHERE: u32 = fourcc(b"gone");
const STREAM_TERMINAL: u32 = fourcc(b"term");
const DEV_ALIVE: u32 = fourcc(b"livn");
const DEV_HOG: u32 = fourcc(b"oink");
const DEV_CLOCK_DOMAIN: u32 = fourcc(b"clkd");
const DEV_STREAMS: u32 = fourcc(b"stm#");
const DEV_STREAM_CONFIG: u32 = fourcc(b"slay");
const DEV_STREAM_USAGE: u32 = fourcc(b"suse");
const DEV_NOMINAL_RATE: u32 = fourcc(b"nsrt");
const DEV_AVAILABLE_RATES: u32 = fourcc(b"nsr#");
const DEV_BUFFER_FRAMES: u32 = fourcc(b"fsiz");
/// The device's latency, and, on a stream object, the stream's.
const DEV_LATENCY: u32 = fourcc(b"ltnc");
const DEV_SAFETY_OFFSET: u32 = fourcc(b"saft");
const DEV_PROCESSOR_OVERLOAD: u32 = fourcc(b"over");
const STREAM_VIRTUAL_FORMAT: u32 = fourcc(b"sfmt");
const FORMAT_LINEAR_PCM: u32 = fourcc(b"lpcm");
const FLAG_FLOAT: u32 = 1 << 0;
const FLAG_BIG_ENDIAN: u32 = 1 << 1;
const FLAG_PACKED: u32 = 1 << 3;
const CF_UTF8: u32 = 0x0800_0100;

/// `AudioObjectPropertyAddress`.
#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

/// `AudioStreamBasicDescription`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct StreamFormat {
    sample_rate: f64,
    format_id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

/// `AudioBufferList`, with its first buffer.
#[repr(C)]
struct BufferList {
    count: u32,
    buffers: [RawBuffer; 1],
}

/// `AudioTimeStamp`.
#[repr(C)]
struct TimeStamp {
    sample_time: f64,
    host_time: u64,
    rate_scalar: f64,
    word_clock: u64,
    smpte: [u32; 6],
    flags: u32,
    reserved: u32,
}
const SAMPLE_TIME_VALID: u32 = 1;
const HOST_TIME_VALID: u32 = 2;

const _: () = assert!(size_of::<Address>() == 12);
const _: () = assert!(size_of::<StreamFormat>() == 40);
const _: () =
    assert!(size_of::<RawBuffer>() == 16 && std::mem::offset_of!(BufferList, buffers) == 8);
const _: () = assert!(size_of::<TimeStamp>() == 64 && std::mem::offset_of!(TimeStamp, flags) == 56);

type IoProcFn = unsafe extern "C" fn(
    u32,
    *const TimeStamp,
    *const BufferList,
    *const TimeStamp,
    *mut BufferList,
    *const TimeStamp,
    *mut c_void,
) -> i32;
type ListenerFn = unsafe extern "C" fn(u32, u32, *const Address, *mut c_void) -> i32;

type GetSizeFn = unsafe extern "C" fn(u32, *const Address, u32, *const c_void, *mut u32) -> i32;
type GetDataFn =
    unsafe extern "C" fn(u32, *const Address, u32, *const c_void, *mut u32, *mut c_void) -> i32;
type SetDataFn =
    unsafe extern "C" fn(u32, *const Address, u32, *const c_void, u32, *const c_void) -> i32;
type ChangeListenerFn = unsafe extern "C" fn(u32, *const Address, ListenerFn, *mut c_void) -> i32;
type CreateFn = unsafe extern "C" fn(u32, IoProcFn, *mut c_void, *mut Option<IoProcFn>) -> i32;
type ControlFn = unsafe extern "C" fn(u32, IoProcFn) -> i32;
type CStringFn = unsafe extern "C" fn(*const c_void, *mut c_char, isize, u32) -> u8;
type ReleaseFn = unsafe extern "C" fn(*const c_void);

const COREAUDIO: &CStr = c"/System/Library/Frameworks/CoreAudio.framework/CoreAudio";
const COREFOUNDATION: &CStr = c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation";
const RTLD_LAZY: c_int = 1;
const RTLD_LOCAL: c_int = 4;

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
}

/// Apple's functions, loaded the first time one is needed: a program that never asks for a device never loads CoreAudio.
#[derive(Clone, Copy)]
struct Api {
    get_size: GetSizeFn,
    get_data: GetDataFn,
    set_data: SetDataFn,
    add_listener: ChangeListenerFn,
    remove_listener: ChangeListenerFn,
    create: CreateFn,
    destroy: ControlFn,
    start: ControlFn,
    stop: ControlFn,
    cstring: CStringFn,
    release: ReleaseFn,
}

fn api() -> Result<&'static Api, HalError> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref().ok_or(HalError::NotLoaded)
}

fn load() -> Option<Api> {
    // SAFETY: system libraries, by full path, which stay loaded.
    let (audio, foundation) = unsafe {
        let open = |path: &CStr| dlopen(path.as_ptr(), RTLD_LAZY | RTLD_LOCAL);
        (open(COREAUDIO), open(COREFOUNDATION))
    };
    if audio.is_null() || foundation.is_null() {
        return None;
    }
    macro_rules! symbol {
        ($library:expr, $name:literal as $type:ty) => {{
            // SAFETY: `$name` is a function of that library, and `$type` is its signature in Apple's headers.
            let found = unsafe { dlsym($library, $name.as_ptr()) };
            if found.is_null() {
                return None;
            }
            unsafe { std::mem::transmute::<*mut c_void, $type>(found) }
        }};
    }
    Some(Api {
        get_size: symbol!(audio, c"AudioObjectGetPropertyDataSize" as GetSizeFn),
        get_data: symbol!(audio, c"AudioObjectGetPropertyData" as GetDataFn),
        set_data: symbol!(audio, c"AudioObjectSetPropertyData" as SetDataFn),
        add_listener: symbol!(audio, c"AudioObjectAddPropertyListener" as ChangeListenerFn),
        remove_listener: symbol!(
            audio,
            c"AudioObjectRemovePropertyListener" as ChangeListenerFn
        ),
        create: symbol!(audio, c"AudioDeviceCreateIOProcID" as CreateFn),
        destroy: symbol!(audio, c"AudioDeviceDestroyIOProcID" as ControlFn),
        start: symbol!(audio, c"AudioDeviceStart" as ControlFn),
        stop: symbol!(audio, c"AudioDeviceStop" as ControlFn),
        cstring: symbol!(foundation, c"CFStringGetCString" as CStringFn),
        release: symbol!(foundation, c"CFRelease" as ReleaseFn),
    })
}

/// Whether CoreAudio is loaded in this process. It loads nothing.
#[cfg(test)]
pub(crate) fn coreaudio_is_loaded() -> bool {
    const RTLD_NOLOAD: c_int = 0x10;
    // SAFETY: asks about a system library by its path.
    !unsafe { dlopen(COREAUDIO.as_ptr(), RTLD_LAZY | RTLD_NOLOAD) }.is_null()
}

fn check(call: &'static str, status: i32) -> Result<(), HalError> {
    if status == 0 {
        Ok(())
    } else {
        Err(HalError::Status { call, status })
    }
}

struct Registered {
    id: IoProcId,
    dev: DeviceId,
    proc_id: IoProcFn,
    handler: Box<Arc<dyn Handler>>,
}

/// The HAL of this Mac.
pub(crate) struct CoreAudio {
    procs: Vec<Registered>,
    listeners: Vec<(ListenerId, DeviceId, Box<Arc<AtomicU64>>, Notice)>,
    next: u64,
}

impl CoreAudio {
    pub(crate) fn new() -> CoreAudio {
        CoreAudio {
            procs: Vec::new(),
            listeners: Vec::new(),
            next: 1,
        }
    }

    fn get_at<T: Copy>(
        &self,
        obj: u32,
        selector: u32,
        scope: u32,
        element: u32,
        out: &mut T,
    ) -> Result<(), HalError> {
        let address = Address {
            selector,
            scope,
            element,
        };
        let mut n = size_of::<T>() as u32;
        // SAFETY: `out` is a live `T` of `n` bytes, and `T` is a plain C value.
        let status = unsafe {
            (api()?.get_data)(
                obj,
                &address,
                0,
                std::ptr::null(),
                &mut n,
                (out as *mut T).cast(),
            )
        };
        check("AudioObjectGetPropertyData", status)?;
        if n as usize == size_of::<T>() {
            Ok(())
        } else {
            Err(HalError::Malformed)
        }
    }

    fn get<T: Copy>(
        &self,
        obj: u32,
        selector: u32,
        scope: u32,
        out: &mut T,
    ) -> Result<(), HalError> {
        self.get_at(obj, selector, scope, ELEMENT_MAIN, out)
    }

    fn get_u32(&self, obj: u32, selector: u32, scope: u32) -> Result<u32, HalError> {
        let mut value = 0u32;
        self.get(obj, selector, scope, &mut value)?;
        Ok(value)
    }

    /// A property of any size, as 8-byte words, and its length in bytes.
    fn get_bytes(
        &self,
        obj: u32,
        selector: u32,
        scope: u32,
    ) -> Result<(Vec<u64>, usize), HalError> {
        let address = Address {
            selector,
            scope,
            element: ELEMENT_MAIN,
        };
        let mut n = 0u32;
        // SAFETY: `n` is live.
        let status = unsafe { (api()?.get_size)(obj, &address, 0, std::ptr::null(), &mut n) };
        check("AudioObjectGetPropertyDataSize", status)?;
        let mut words = vec![0u64; (n as usize).div_ceil(8).max(1)];
        let mut got = n;
        // SAFETY: `words` holds at least `n` bytes.
        let status = unsafe {
            (api()?.get_data)(
                obj,
                &address,
                0,
                std::ptr::null(),
                &mut got,
                words.as_mut_ptr().cast(),
            )
        };
        check("AudioObjectGetPropertyData", status)?;
        Ok((words, got.min(n) as usize))
    }

    fn get_u32_list(&self, obj: u32, selector: u32, scope: u32) -> Result<Vec<u32>, HalError> {
        let (words, len) = self.get_bytes(obj, selector, scope)?;
        let halves = words.iter().flat_map(|w| {
            let [a, b, c, d, e, f, g, h] = w.to_ne_bytes();
            [
                u32::from_ne_bytes([a, b, c, d]),
                u32::from_ne_bytes([e, f, g, h]),
            ]
        });
        Ok(halves.take(len / 4).collect())
    }

    fn get_string_at(
        &self,
        obj: u32,
        selector: u32,
        scope: u32,
        element: u32,
    ) -> Result<String, HalError> {
        let mut s: *const c_void = std::ptr::null();
        self.get_at(obj, selector, scope, element, &mut s)?;
        if s.is_null() {
            return Ok(String::new());
        }
        let mut text = [0 as c_char; 1024];
        // SAFETY: `s` is the string CoreAudio returned, which the caller owns: copied out, then released once.
        let copied = unsafe {
            let copied = (api()?.cstring)(s, text.as_mut_ptr(), text.len() as isize, CF_UTF8);
            (api()?.release)(s);
            copied
        };
        if copied == 0 {
            return Ok(String::new());
        }
        // SAFETY: on success `text` holds a string that ends in NUL.
        Ok(unsafe { CStr::from_ptr(text.as_ptr()) }
            .to_string_lossy()
            .into_owned())
    }

    fn proc_at(&self, dev: DeviceId, id: IoProcId) -> Result<usize, HalError> {
        self.procs
            .iter()
            .position(|p| p.id == id && p.dev == dev)
            .ok_or(HalError::NoSuchProc)
    }
}

/// A list's buffers; none for a null list.
///
/// # Safety
/// `list` is null, or a list CoreAudio keeps valid for `'a`.
unsafe fn buffers<'a>(list: *const BufferList) -> &'a [RawBuffer] {
    if list.is_null() {
        return &[];
    }
    // SAFETY: the caller's. The array is reached through the list's own pointer, so it covers every buffer and not only
    // the first.
    unsafe {
        let first = std::ptr::addr_of!((*list).buffers).cast::<RawBuffer>();
        std::slice::from_raw_parts(first, (*list).count as usize)
    }
}

fn stamp(time: Option<&TimeStamp>) -> Stamp {
    let valid = |flag| time.filter(|t| t.flags & flag != 0);
    Stamp {
        sample_time: valid(SAMPLE_TIME_VALID).map(|t| t.sample_time),
        host_ticks: valid(HOST_TIME_VALID).map(|t| t.host_time),
    }
}

/// The IO callback CoreAudio calls.
///
/// # Safety
/// Called by CoreAudio only, with `client` the registered handler's box, and the cycle's buffers and times.
unsafe extern "C" fn io_proc(
    _dev: u32,
    _now: *const TimeStamp,
    input: *const BufferList,
    input_time: *const TimeStamp,
    output: *mut BufferList,
    output_time: *const TimeStamp,
    client: *mut c_void,
) -> i32 {
    if client.is_null() {
        return 0;
    }
    // SAFETY: the buffers, the times and the handler are valid for the call. CoreAudio writes neither list meanwhile.
    let (mut cycle, handler) = unsafe {
        let cycle = Cycle {
            input: Input::new(buffers(input)),
            input_time: stamp(input_time.as_ref()),
            output: Output::new(buffers(output)),
            output_time: stamp(output_time.as_ref()),
        };
        (cycle, &*client.cast_const().cast::<Arc<dyn Handler>>())
    };
    // The runner already contains the app's panics. This keeps any other from unwinding into CoreAudio.
    if catch_unwind(AssertUnwindSafe(|| handler.io(&mut cycle))).is_err() {
        cycle.output.silence();
    }
    0
}

/// Asks AVFoundation for the user's answer about the microphone. It is loaded here, the first time.
fn microphone_access() -> Option<MicrophoneAccess> {
    type GetClass = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type Selector = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type AskStatus = unsafe extern "C" fn(*mut c_void, *mut c_void, *const c_void) -> isize;
    type PoolPush = unsafe extern "C" fn() -> *mut c_void;
    type PoolPop = unsafe extern "C" fn(*mut c_void);
    type MakeString = unsafe extern "C" fn(*const c_void, *const c_char, u32) -> *const c_void;

    const AVFOUNDATION: &CStr = c"/System/Library/Frameworks/AVFoundation.framework/AVFoundation";
    const OBJC: &CStr = c"/usr/lib/libobjc.A.dylib";
    // SAFETY: system libraries by full path, which stay loaded, and their documented functions. The message is
    // `+[AVCaptureDevice authorizationStatusForMediaType:]`, which takes a string and returns an integer. The string is
    // made here and released once; a CFString is an NSString.
    unsafe {
        let open = |path: &CStr| dlopen(path.as_ptr(), RTLD_LAZY | RTLD_LOCAL);
        let (av, objc, foundation) = (open(AVFOUNDATION), open(OBJC), open(COREFOUNDATION));
        if av.is_null() || objc.is_null() || foundation.is_null() {
            return None;
        }
        let find =
            |library, name: &CStr| Some(dlsym(library, name.as_ptr())).filter(|f| !f.is_null());
        let get_class: GetClass = std::mem::transmute(find(objc, c"objc_getClass")?);
        let selector: Selector = std::mem::transmute(find(objc, c"sel_registerName")?);
        let ask: AskStatus = std::mem::transmute(find(objc, c"objc_msgSend")?);
        let push: PoolPush = std::mem::transmute(find(objc, c"objc_autoreleasePoolPush")?);
        let pop: PoolPop = std::mem::transmute(find(objc, c"objc_autoreleasePoolPop")?);
        let make_string: MakeString =
            std::mem::transmute(find(foundation, c"CFStringCreateWithCString")?);
        let release: ReleaseFn = std::mem::transmute(find(foundation, c"CFRelease")?);

        let class = get_class(c"AVCaptureDevice".as_ptr());
        let audio = make_string(std::ptr::null(), c"soun".as_ptr(), CF_UTF8);
        if class.is_null() || audio.is_null() {
            return None;
        }
        let pool = push();
        let status = ask(
            class,
            selector(c"authorizationStatusForMediaType:".as_ptr()),
            audio,
        );
        pop(pool);
        release(audio);
        match status {
            0 => Some(MicrophoneAccess::NotAsked),
            1 => Some(MicrophoneAccess::Restricted),
            2 => Some(MicrophoneAccess::Denied),
            3 => Some(MicrophoneAccess::Allowed),
            _ => None,
        }
    }
}

/// An `AudioHardwareIOProcStreamUsage` as 8-byte words: the callback's id, then 32-bit values, which are the number of
/// streams and a flag for each. Returned with its length in bytes.
fn stream_usage(id: IoProcFn, count: usize, on: u32) -> (Vec<u64>, u32) {
    let mut values = vec![count as u32];
    values.resize(1 + count, on);
    let len = 8 + 4 * values.len();
    let mut words = vec![id as usize as u64];
    words.extend(values.chunks(2).map(|pair| {
        let [a, b, c, d] = pair[0].to_ne_bytes();
        let [e, f, g, h] = pair.get(1).copied().unwrap_or(0).to_ne_bytes();
        u64::from_ne_bytes([a, b, c, d, e, f, g, h])
    }));
    (words, len as u32)
}

#[cfg(test)]
#[test]
fn stream_usage_has_the_layout_of_the_c_struct() {
    for count in 1..6 {
        let (words, len) = stream_usage(io_proc, count, 7);
        assert_eq!(len as usize, 12 + 4 * count);
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        assert!(bytes.len() >= len as usize);
        let at = |i: usize| u32::from_ne_bytes(bytes[i..i + 4].try_into().unwrap());
        assert_eq!(words[0], io_proc as IoProcFn as usize as u64);
        assert_eq!(at(8), count as u32);
        assert!((0..count).all(|i| at(12 + 4 * i) == 7));
    }
}

fn scope(dir: Direction) -> u32 {
    if dir == Direction::Input {
        SCOPE_INPUT
    } else {
        SCOPE_OUTPUT
    }
}

/// The one property a listener is registered for, and removed with.
fn notice_address(notice: Notice) -> Address {
    let (selector, scope) = match notice {
        Notice::Overload => (DEV_PROCESSOR_OVERLOAD, SCOPE_GLOBAL),
        Notice::OutputSource => (DEV_DATA_SOURCE, SCOPE_OUTPUT),
    };
    Address {
        selector,
        scope,
        element: ELEMENT_MAIN,
    }
}

/// The client data the HAL holds for a boxed counter: the box's heap address,
/// which stays the same when the box itself is moved.
#[allow(clippy::borrowed_box)]
fn counter_client(counter: &Box<Arc<AtomicU64>>) -> *mut c_void {
    let target: *const Arc<AtomicU64> = &**counter;
    target.cast_mut().cast()
}

/// The HAL's property-listener callback (`AudioObjectPropertyListenerProc`): `n` changed addresses.
///
/// Runs on the HAL's notification thread: it only reads the addresses and does one atomic add.
///
/// # Safety
/// If non-null, `addrs` must point to `n` addresses, and `client` must be the
/// pointer from `counter_client` for a counter that is still alive.
unsafe extern "C" fn notice_listener(
    _obj: u32,
    n: u32,
    addrs: *const Address,
    client: *mut c_void,
) -> i32 {
    if addrs.is_null() || client.is_null() {
        return 0;
    }
    // SAFETY: both are non-null, and valid by this function's contract.
    let (changed, counter) = unsafe {
        (
            std::slice::from_raw_parts(addrs, n as usize),
            &*client.cast_const().cast::<Arc<AtomicU64>>(),
        )
    };
    // Scope and element are deliberately not compared. A counter is registered for one property only.
    let notices = changed
        .iter()
        .filter(|a| [DEV_PROCESSOR_OVERLOAD, DEV_DATA_SOURCE].contains(&a.selector))
        .count();
    counter.fetch_add(notices as u64, Ordering::Relaxed);
    0
}

impl Hal for CoreAudio {
    fn devices(&mut self) -> Result<Vec<DeviceId>, HalError> {
        self.get_u32_list(SYSTEM_OBJECT, HW_DEVICES, SCOPE_GLOBAL)
    }

    fn default_device(&mut self, dir: Direction) -> Result<DeviceId, HalError> {
        let which = if dir == Direction::Input {
            HW_DEFAULT_INPUT
        } else {
            HW_DEFAULT_OUTPUT
        };
        self.get_u32(SYSTEM_OBJECT, which, SCOPE_GLOBAL)
    }

    fn clock_domain(&mut self, dev: DeviceId) -> Result<u32, HalError> {
        self.get_u32(dev, DEV_CLOCK_DOMAIN, SCOPE_GLOBAL)
    }

    fn microphone_access(&mut self) -> Result<MicrophoneAccess, HalError> {
        microphone_access().ok_or(HalError::NotLoaded)
    }

    fn uid(&mut self, dev: DeviceId) -> Result<String, HalError> {
        self.get_string_at(dev, DEV_UID, SCOPE_GLOBAL, ELEMENT_MAIN)
    }

    fn name(&mut self, dev: DeviceId) -> Result<String, HalError> {
        self.get_string_at(dev, OBJ_NAME, SCOPE_GLOBAL, ELEMENT_MAIN)
    }

    fn terminal_type(&mut self, dev: DeviceId, dir: Direction) -> Result<u32, HalError> {
        let Some(&stream) = self.get_u32_list(dev, DEV_STREAMS, scope(dir))?.first() else {
            return Ok(0);
        };
        self.get_u32(stream, STREAM_TERMINAL, SCOPE_GLOBAL)
    }

    fn data_source(&mut self, dev: DeviceId, dir: Direction) -> Result<Option<u32>, HalError> {
        // A device without the property answers an error: it has no data source, which is an ordinary answer.
        Ok(self.get_u32(dev, DEV_DATA_SOURCE, scope(dir)).ok())
    }

    fn running_somewhere(&mut self, dev: DeviceId) -> Result<bool, HalError> {
        Ok(self.get_u32(dev, DEV_RUNNING_SOMEWHERE, SCOPE_GLOBAL)? != 0)
    }

    fn transport_type(&mut self, dev: DeviceId) -> Result<u32, HalError> {
        self.get_u32(dev, DEV_TRANSPORT, SCOPE_GLOBAL)
    }

    fn layout(&mut self, dev: DeviceId, dir: Direction) -> Result<Vec<u32>, HalError> {
        // An `AudioBufferList`: the count and padding in the first word, then two words for each buffer, the first
        // of which starts with the channel count.
        let (words, len) = self.get_bytes(dev, DEV_STREAM_CONFIG, scope(dir))?;
        let first_half = |w: u64| {
            let [a, b, c, d, ..] = w.to_ne_bytes();
            u32::from_ne_bytes([a, b, c, d])
        };
        let words = &words[..(len / 8).min(words.len())];
        let Some((&head, buffers)) = words.split_first() else {
            return Ok(Vec::new());
        };
        let (buffers, _) = buffers.as_chunks::<2>();
        Ok(buffers
            .iter()
            .take(first_half(head) as usize)
            .map(|b| first_half(b[0]))
            .collect())
    }

    fn is_f32(&mut self, dev: DeviceId, dir: Direction) -> Result<bool, HalError> {
        for stream in self.get_u32_list(dev, DEV_STREAMS, scope(dir))? {
            let mut f = StreamFormat::default();
            self.get(stream, STREAM_VIRTUAL_FORMAT, SCOPE_GLOBAL, &mut f)?;
            let kind = f.flags & (FLAG_FLOAT | FLAG_BIG_ENDIAN | FLAG_PACKED);
            if f.format_id != FORMAT_LINEAR_PCM
                || f.bits_per_channel != 32
                || kind != FLAG_FLOAT | FLAG_PACKED
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn channel_name(
        &mut self,
        dev: DeviceId,
        dir: Direction,
        channel: u32,
    ) -> Result<String, HalError> {
        // Element 0 is the main element, so channel `n` is element `n`.
        match self.get_string_at(dev, OBJ_ELEMENT_NAME, scope(dir), channel) {
            // The device has no name for this channel: an ordinary answer, not an error.
            Err(HalError::Status { .. }) => Ok(String::new()),
            answer => answer,
        }
    }

    fn nominal_sample_rate(&mut self, dev: DeviceId) -> Result<f64, HalError> {
        let mut hz = 0f64;
        self.get(dev, DEV_NOMINAL_RATE, SCOPE_GLOBAL, &mut hz)?;
        Ok(hz)
    }

    #[allow(clippy::chunks_exact_to_as_chunks)]
    fn available_nominal_sample_rates(
        &mut self,
        dev: DeviceId,
    ) -> Result<Vec<(f64, f64)>, HalError> {
        let (words, byte_len) = self.get_bytes(dev, DEV_AVAILABLE_RATES, SCOPE_WILDCARD)?;

        // An AudioValueRange is two Float64s, so each word holds one bound. Only words the HAL
        // filled count, and `chunks_exact` drops a trailing half range.
        let filled = words.len().min(byte_len / size_of::<f64>());
        Ok(words[..filled]
            .chunks_exact(2)
            .map(|bounds| (f64::from_bits(bounds[0]), f64::from_bits(bounds[1])))
            .collect())
    }

    fn set_nominal_sample_rate(&mut self, dev: DeviceId, hz: f64) -> Result<(), HalError> {
        let address = Address {
            selector: DEV_NOMINAL_RATE,
            scope: SCOPE_GLOBAL,
            element: ELEMENT_MAIN,
        };
        // SAFETY: `address` and `hz` outlive the call, the data size is that of `hz`, and a null qualifier goes
        // with size 0.
        let status = unsafe {
            (api()?.set_data)(
                dev,
                &address,
                0,
                std::ptr::null(),
                size_of::<f64>() as u32,
                (&hz as *const f64).cast(),
            )
        };
        check("AudioObjectSetPropertyData", status)
    }

    fn buffer_frame_size(&mut self, dev: DeviceId) -> Result<u32, HalError> {
        self.get_u32(dev, DEV_BUFFER_FRAMES, SCOPE_GLOBAL)
    }

    /// Always `Ok`: a term whose read fails is 0.
    fn latency(&mut self, dev: DeviceId, dir: Direction) -> Result<Latency, HalError> {
        let read_frames = |obj: u32, sel: u32| -> u32 {
            let mut value = 0u32;
            match self.get(obj, sel, scope(dir), &mut value) {
                Ok(()) => value,
                // Not `value`: a failed read may have left something in it.
                Err(_) => 0,
            }
        };

        let first_stream = self
            .get_u32_list(dev, DEV_STREAMS, scope(dir))
            .ok()
            .and_then(|streams| streams.first().copied());

        Ok(Latency {
            device: read_frames(dev, DEV_LATENCY),
            safety_offset: read_frames(dev, DEV_SAFETY_OFFSET),
            // kAudioStreamPropertyLatency has the same selector value as DEV_LATENCY.
            stream: first_stream.map_or(0, |stream| read_frames(stream, DEV_LATENCY)),
        })
    }

    fn streams(&mut self, dev: DeviceId, dir: Direction) -> Result<Vec<u32>, HalError> {
        self.get_u32_list(dev, DEV_STREAMS, scope(dir))
    }

    fn switch_off(
        &mut self,
        dev: DeviceId,
        id: IoProcId,
        dir: Direction,
        count: usize,
    ) -> Result<(), HalError> {
        let proc_id = self.procs[self.proc_at(dev, id)?].proc_id;
        let address = Address {
            selector: DEV_STREAM_USAGE,
            scope: scope(dir),
            element: ELEMENT_MAIN,
        };
        let (off, len) = stream_usage(proc_id, count, 0);
        // SAFETY: `off` holds `len` bytes in the property's layout, and outlives the call.
        let status = unsafe {
            (api()?.set_data)(dev, &address, 0, std::ptr::null(), len, off.as_ptr().cast())
        };
        check("AudioObjectSetPropertyData", status)?;
        // Read it back, starting from "on". A device that does not answer is taken at its word.
        let (mut now, mut got) = (stream_usage(proc_id, count, 1).0, len);
        // SAFETY: `now` holds `len` bytes, which start with the callback's id as the property asks.
        let status = unsafe {
            (api()?.get_data)(
                dev,
                &address,
                0,
                std::ptr::null(),
                &mut got,
                now.as_mut_ptr().cast(),
            )
        };
        if status == 0 && now[1..] != off[1..] {
            return Err(HalError::Malformed);
        }
        Ok(())
    }

    fn hog_mode_owner(&mut self, dev: DeviceId) -> Result<i32, HalError> {
        let mut pid = -1i32;
        self.get(dev, DEV_HOG, SCOPE_GLOBAL, &mut pid)?;
        Ok(pid)
    }

    fn is_alive(&mut self, dev: DeviceId) -> Result<bool, HalError> {
        Ok(self.get_u32(dev, DEV_ALIVE, SCOPE_GLOBAL)? != 0)
    }

    fn create_io_proc(
        &mut self,
        dev: DeviceId,
        handler: Arc<dyn Handler>,
    ) -> Result<IoProcId, HalError> {
        let handler = Box::new(handler);
        let client: *const Arc<dyn Handler> = &*handler;
        let mut proc_id = None;
        // SAFETY: the box stays in `procs` until the callback is destroyed.
        let status =
            unsafe { (api()?.create)(dev, io_proc, client.cast_mut().cast(), &mut proc_id) };
        check("AudioDeviceCreateIOProcID", status)?;
        let proc_id = proc_id.ok_or(HalError::Malformed)?;
        let id = IoProcId(self.next);
        self.next += 1;
        self.procs.push(Registered {
            id,
            dev,
            proc_id,
            handler,
        });
        Ok(id)
    }

    fn start(&mut self, dev: DeviceId, id: IoProcId) -> Result<(), HalError> {
        let at = self.proc_at(dev, id)?;
        // SAFETY: a registered callback's id.
        check("AudioDeviceStart", unsafe {
            (api()?.start)(dev, self.procs[at].proc_id)
        })
    }

    fn stop(&mut self, dev: DeviceId, id: IoProcId) -> Result<(), HalError> {
        let at = self.proc_at(dev, id)?;
        // SAFETY: a registered callback's id.
        check("AudioDeviceStop", unsafe {
            (api()?.stop)(dev, self.procs[at].proc_id)
        })
    }

    fn destroy_io_proc(&mut self, dev: DeviceId, id: IoProcId) -> Result<(), HalError> {
        let at = self.proc_at(dev, id)?;
        // SAFETY: a registered callback's id; its handler is still held during the call.
        let status = unsafe { (api()?.destroy)(dev, self.procs[at].proc_id) };
        check("AudioDeviceDestroyIOProcID", status)?;
        drop(self.procs.remove(at));
        Ok(())
    }

    fn add_listener(
        &mut self,
        dev: DeviceId,
        notice: Notice,
        count: Arc<AtomicU64>,
    ) -> Result<ListenerId, HalError> {
        let counter = Box::new(count);
        // SAFETY: the address outlives the call. The counter is kept in `listeners`
        // until a matching remove has succeeded.
        let status = unsafe {
            (api()?.add_listener)(
                dev,
                &notice_address(notice),
                notice_listener,
                counter_client(&counter),
            )
        };
        // On an error nothing is registered, so the HAL holds no pointer to the box dropped here.
        check("AudioObjectAddPropertyListener", status)?;
        let raw = self.next;
        self.next += 1;
        self.listeners.push((ListenerId(raw), dev, counter, notice));
        Ok(ListenerId(raw))
    }

    fn remove_listener(&mut self, dev: DeviceId, id: ListenerId) -> Result<(), HalError> {
        let at = self
            .listeners
            .iter()
            .position(|(held, on, ..)| held.0 == id.0 && *on == dev)
            .ok_or(HalError::NoSuchListener)?;

        // SAFETY: the same device, address, callback and client as at registration.
        let status = unsafe {
            (api()?.remove_listener)(
                dev,
                &notice_address(self.listeners[at].3),
                notice_listener,
                counter_client(&self.listeners[at].2),
            )
        };
        // On an error the HAL may still call the listener: the entry and its counter are kept.
        check("AudioObjectRemovePropertyListener", status)?;
        drop(self.listeners.remove(at));
        Ok(())
    }
}

impl Drop for CoreAudio {
    /// Only registrations whose removal failed are still here. CoreAudio may still use their boxes, so they are leaked.
    fn drop(&mut self) {
        for p in self.procs.drain(..) {
            std::mem::forget(p.handler);
        }
        for l in self.listeners.drain(..) {
            std::mem::forget(l.2);
        }
    }
}
