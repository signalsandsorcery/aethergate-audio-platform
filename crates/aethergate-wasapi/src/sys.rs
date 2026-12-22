//! Every Windows call in the crate: COM (the endpoint list, the property store, the audio and capture clients), the
//! endpoint's event and its wait, and the registry reads of the microphone privacy setting. The only unsafe code in
//! the crate; each block says why it holds.
//!
//! COM is joined per thread in the multithreaded apartment, once, and left when the thread ends (a thread already in
//! another apartment keeps it: WASAPI's objects work from either). A capture client is created, used and released on
//! the stream's own thread.

use std::ffi::c_void;

use aethergate::{Terminal, Transport};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_EnumeratorName, DEVPKEY_Device_FriendlyName,
};
use windows::Win32::Foundation::{
    E_ACCESSDENIED, ERROR_SUCCESS, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE, Handset, Headset, IAudioCaptureClient,
    IAudioClient, IMMDevice, IMMDeviceEnumerator, LineLevel, MMDeviceEnumerator, Microphone,
    PKEY_AudioEndpoint_FormFactor, SPDIF, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eCapture, eConsole,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::{VT_LPWSTR, VT_UI4};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{HRESULT, PCWSTR, PWSTR};

use crate::MicrophoneAccess;
use crate::api::{Api, ApiError, Capture, Endpoint, Format, Packet, Shape, Woke};

/// `E_NOTFOUND` (`HRESULT_FROM_WIN32(ERROR_NOT_FOUND)`): no default endpoint, or no endpoint with that id.
const E_NOTFOUND: HRESULT = HRESULT(0x8007_0490_u32 as i32);

/// This thread's place in COM.
struct Apartment(HRESULT);

impl Apartment {
    fn join() -> Apartment {
        // SAFETY: no reserved argument; the matching CoUninitialize is in Drop, on this thread, only on success.
        Apartment(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) })
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0.is_ok() {
            // SAFETY: balances this thread's successful CoInitializeEx.
            unsafe { CoUninitialize() };
        }
    }
}

thread_local! {
    static APARTMENT: Apartment = Apartment::join();
}

/// Join COM on this thread (once), or say why not.
fn com() -> Result<(), ApiError> {
    let hr = APARTMENT.with(|a| a.0);
    if hr.is_ok() || hr == RPC_E_CHANGED_MODE {
        Ok(())
    } else {
        Err(ApiError::Failed {
            call: "CoInitializeEx",
            code: hr.0,
        })
    }
}

fn failed(call: &'static str) -> impl Fn(windows::core::Error) -> ApiError {
    move |e| {
        let hr = e.code();
        if hr == AUDCLNT_E_DEVICE_INVALIDATED {
            ApiError::Invalidated
        } else if hr == E_ACCESSDENIED {
            ApiError::Denied
        } else if hr == AUDCLNT_E_DEVICE_IN_USE {
            ApiError::Busy
        } else if hr == E_NOTFOUND {
            ApiError::NotFound
        } else {
            ApiError::Failed { call, code: hr.0 }
        }
    }
}

/// A NUL-terminated UTF-16 copy of `s`.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// A COM-allocated string, copied and freed.
fn take(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: a non-null PWSTR from COM is NUL-terminated; it is freed once, here, after the copy.
    let s = unsafe { p.to_string() }.unwrap_or_default();
    // SAFETY: COM allocated it with CoTaskMemAlloc, and nothing else frees it.
    unsafe { CoTaskMemFree(Some(p.0 as *const c_void)) };
    s
}

fn enumerator() -> Result<IMMDeviceEnumerator, ApiError> {
    com()?;
    // SAFETY: COM is joined on this thread; the class and interface match.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(failed("CoCreateInstance"))
}

fn device(id: &str) -> Result<IMMDevice, ApiError> {
    let w = wide(id);
    // SAFETY: `w` is NUL-terminated and outlives the call.
    unsafe { enumerator()?.GetDevice(PCWSTR(w.as_ptr())) }.map_err(failed("GetDevice"))
}

fn client(id: &str) -> Result<IAudioClient, ApiError> {
    // SAFETY: an activation with no parameters, for the interface the call is typed for.
    unsafe { device(id)?.Activate::<IAudioClient>(CLSCTX_ALL, None) }.map_err(failed("Activate"))
}

/// A string property, or `None`.
fn property(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: a read of a key the store may lack; the variant is cleared once, below.
    let mut v = unsafe { store.GetValue(key) }.ok()?;
    // SAFETY: the union is read only as the type its `vt` says.
    let s = unsafe {
        let inner = &v.Anonymous.Anonymous;
        if inner.vt == VT_LPWSTR {
            let p = inner.Anonymous.pwszVal;
            if p.is_null() {
                None
            } else {
                p.to_string().ok()
            }
        } else {
            None
        }
    };
    // SAFETY: clears the variant GetValue filled.
    let _ = unsafe { PropVariantClear(&mut v) };
    s
}

/// A u32 property, or `None`.
fn property_u32(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<u32> {
    // SAFETY: a read of a key the store may lack; the variant is cleared once, below.
    let mut v = unsafe { store.GetValue(key) }.ok()?;
    // SAFETY: the union is read only as the type its `vt` says.
    let n = unsafe {
        let inner = &v.Anonymous.Anonymous;
        (inner.vt == VT_UI4).then(|| inner.Anonymous.ulVal)
    };
    // SAFETY: clears the variant GetValue filled.
    let _ = unsafe { PropVariantClear(&mut v) };
    n
}

/// What the endpoint is, from its form factor (`EndpointFormFactor`).
fn terminal(form: Option<u32>) -> Terminal {
    let Some(f) = form.and_then(|f| i32::try_from(f).ok()) else {
        return Terminal::Unknown;
    };
    if f == Microphone.0 || f == Headset.0 || f == Handset.0 {
        Terminal::Microphone
    } else if f == LineLevel.0 {
        Terminal::Line
    } else if f == SPDIF.0 {
        Terminal::Digital
    } else {
        Terminal::Unknown
    }
}

/// How the endpoint is attached, from the bus that enumerated it.
fn transport(enumerator: Option<&str>) -> Transport {
    match enumerator.map(str::to_ascii_uppercase).as_deref() {
        Some("USB") => Transport::Usb,
        Some(b) if b.starts_with("BTH") => Transport::Bluetooth,
        Some("HDAUDIO" | "INTELAUDIO") => Transport::BuiltIn,
        _ => Transport::Unknown,
    }
}

/// The endpoint's id, name and transport.
fn endpoint(d: &IMMDevice) -> Result<Endpoint, ApiError> {
    // SAFETY: GetId returns a COM string, which `take` frees.
    let id = take(unsafe { d.GetId() }.map_err(failed("GetId"))?);
    // SAFETY: a read-only property store of a live device.
    let store = unsafe { d.OpenPropertyStore(STGM_READ) }.map_err(failed("OpenPropertyStore"))?;
    // SAFETY: a DEVPROPKEY has a PROPERTYKEY's layout (a GUID and a u32).
    let (name_key, bus_key) = unsafe {
        (
            &*(&DEVPKEY_Device_FriendlyName as *const _ as *const PROPERTYKEY),
            &*(&DEVPKEY_Device_EnumeratorName as *const _ as *const PROPERTYKEY),
        )
    };
    let name = property(&store, name_key).unwrap_or_else(|| id.clone());
    let bus = property(&store, bus_key);
    Ok(Endpoint {
        id,
        name,
        transport: transport(bus.as_deref()),
        terminal: terminal(property_u32(&store, &PKEY_AudioEndpoint_FormFactor)),
    })
}

/// The format a `WAVEFORMATEX` describes, or [`ApiError::UnknownFormat`].
///
/// # Safety
/// `p` points to a `WAVEFORMATEX` followed by `cbSize` more bytes.
unsafe fn parse(p: *const WAVEFORMATEX) -> Result<(u32, u16, Format), ApiError> {
    // SAFETY: the contract; the struct is packed, so it is read unaligned.
    let wf = unsafe { std::ptr::read_unaligned(p) };
    let (tag, bits, channels, rate, align) = (
        u32::from(wf.wFormatTag),
        wf.wBitsPerSample,
        wf.nChannels,
        wf.nSamplesPerSec,
        wf.nBlockAlign,
    );
    let format = if tag == WAVE_FORMAT_EXTENSIBLE {
        // The extensible tail is 22 bytes; a shorter one is not read.
        if wf.cbSize < 22 {
            return Err(ApiError::UnknownFormat);
        }
        // SAFETY: the tag says the extensible fields follow, and `cbSize` says all 22 of their bytes are there.
        let ext = unsafe { std::ptr::read_unaligned(p.cast::<WAVEFORMATEXTENSIBLE>()) };
        let sub = ext.SubFormat;
        // SAFETY: every member of this union is a u16.
        let valid = unsafe { ext.Samples.wValidBitsPerSample };
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            Format::F32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match (bits, valid) {
                (16, _) => Format::I16,
                (24, _) => Format::I24Packed,
                (32, 24) => Format::I24In32,
                (32, _) => Format::I32,
                _ => return Err(ApiError::UnknownFormat),
            }
        } else {
            return Err(ApiError::UnknownFormat);
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT && bits == 32 {
        Format::F32
    } else if tag == WAVE_FORMAT_PCM {
        match bits {
            16 => Format::I16,
            24 => Format::I24Packed,
            32 => Format::I32,
            _ => return Err(ApiError::UnknownFormat),
        }
    } else {
        return Err(ApiError::UnknownFormat);
    };
    if channels == 0 || rate == 0 || usize::from(align) != usize::from(channels) * format.bytes() {
        return Err(ApiError::UnknownFormat);
    }
    Ok((rate, channels, format))
}

/// The mix format, freed after reading.
struct MixFormat(*mut WAVEFORMATEX);

impl MixFormat {
    fn of(c: &IAudioClient) -> Result<MixFormat, ApiError> {
        // SAFETY: GetMixFormat returns a CoTaskMemAlloc'd format, owned and freed by MixFormat.
        unsafe { c.GetMixFormat() }
            .map(MixFormat)
            .map_err(failed("GetMixFormat"))
    }
    fn parse(&self) -> Result<(u32, u16, Format), ApiError> {
        // SAFETY: GetMixFormat's format, with its `cbSize` bytes after it.
        unsafe { parse(self.0) }
    }
}

impl Drop for MixFormat {
    fn drop(&mut self) {
        // SAFETY: allocated by COM for this caller; freed once.
        unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) };
    }
}

/// The shape of `c`'s endpoint.
fn shape_of(c: &IAudioClient) -> Result<Shape, ApiError> {
    let (rate, channels, format) = MixFormat::of(c)?.parse()?;
    let mut default = 0i64;
    // SAFETY: an out pointer to a local.
    unsafe { c.GetDevicePeriod(Some(&mut default), None) }.map_err(failed("GetDevicePeriod"))?;
    let period = (u64::try_from(default).unwrap_or(0) * u64::from(rate)).div_ceil(10_000_000);
    Ok(Shape {
        rate,
        channels,
        format,
        period_frames: u32::try_from(period).unwrap_or(u32::MAX).max(1),
    })
}

/// A registry string, or `None`.
fn reg_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = [0u16; 64];
    let mut bytes = (buf.len() * 2) as u32;
    // SAFETY: NUL-terminated names; the buffer and its byte length match.
    let r = unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if r != ERROR_SUCCESS {
        return None;
    }
    let n = (bytes as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n]);
    Some(s.trim_end_matches('\0').to_string())
}

/// A registry DWORD, or `None`.
fn reg_dword(root: HKEY, key: &str, value: &str) -> Option<u32> {
    let (k, v) = (wide(key), wide(value));
    let mut out = 0u32;
    let mut bytes = 4u32;
    // SAFETY: NUL-terminated names; a 4-byte out value.
    let r = unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut out as *mut u32).cast()),
            Some(&mut bytes),
        )
    };
    (r == ERROR_SUCCESS).then_some(out)
}

const CONSENT: &str =
    r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone";
const POLICY: &str = r"SOFTWARE\Policies\Microsoft\Windows\AppPrivacy";

/// The real WASAPI.
pub(crate) struct Com;

impl Api for Com {
    type Capture = ComCapture;

    fn endpoints(&self) -> Result<Vec<Endpoint>, ApiError> {
        let e = enumerator()?;
        // SAFETY: the enumerator is live; the collection is read by index within its count.
        unsafe {
            let all = e
                .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
                .map_err(failed("EnumAudioEndpoints"))?;
            let n = all.GetCount().map_err(failed("GetCount"))?;
            let mut out = Vec::with_capacity(n as usize);
            for i in 0..n {
                // An endpoint that vanishes mid-list is skipped.
                if let Ok(d) = all.Item(i)
                    && let Ok(ep) = endpoint(&d)
                {
                    out.push(ep);
                }
            }
            Ok(out)
        }
    }

    fn default_endpoint(&self) -> Result<Option<String>, ApiError> {
        let e = enumerator()?;
        // SAFETY: the enumerator is live.
        match unsafe { e.GetDefaultAudioEndpoint(eCapture, eConsole) } {
            // SAFETY: GetId returns a COM string, which `take` frees.
            Ok(d) => Ok(Some(take(unsafe { d.GetId() }.map_err(failed("GetId"))?))),
            Err(err) if err.code() == E_NOTFOUND => Ok(None),
            Err(err) => Err(failed("GetDefaultAudioEndpoint")(err)),
        }
    }

    fn shape(&self, id: &str) -> Result<Shape, ApiError> {
        shape_of(&client(id)?)
    }

    fn microphone_access(&self) -> MicrophoneAccess {
        let deny = |s: Option<String>| s.is_some_and(|v| v.eq_ignore_ascii_case("Deny"));
        let denied = deny(reg_string(HKEY_LOCAL_MACHINE, CONSENT, "Value"))
            || deny(reg_string(HKEY_CURRENT_USER, CONSENT, "Value"))
            || deny(reg_string(HKEY_CURRENT_USER, &format!(r"{CONSENT}\NonPackaged"), "Value"))
            // 2: a policy forces a deny for every app.
            || reg_dword(HKEY_LOCAL_MACHINE, POLICY, "LetAppsAccessMicrophone") == Some(2);
        if denied {
            MicrophoneAccess::Denied
        } else {
            MicrophoneAccess::Allowed
        }
    }

    fn open(&self, id: &str, shape: &Shape, buffer_frames: u32) -> Result<ComCapture, ApiError> {
        let client = client(id)?;
        let mix = MixFormat::of(&client)?;
        let (rate, channels, format) = mix.parse()?;
        if (rate, channels, format) != (shape.rate, shape.channels, shape.format) {
            // The endpoint changed between the plan and the open.
            return Err(ApiError::Failed {
                call: "GetMixFormat (changed since the open was planned)",
                code: 0,
            });
        }
        let hns = i64::from(buffer_frames) * 10_000_000 / i64::from(rate.max(1));
        // SAFETY: the mix format is live until `mix` drops, after the call.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                hns,
                0,
                mix.0,
                None,
            )
        }
        .map_err(failed("Initialize"))?;
        drop(mix);
        // SAFETY: an unnamed auto-reset event with default security; closed by `Event`'s drop.
        let event = Event(
            unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
                .map_err(failed("CreateEventW"))?,
        );
        // SAFETY: the event outlives the client: `ComCapture` drops the client first.
        unsafe { client.SetEventHandle(event.0) }.map_err(failed("SetEventHandle"))?;
        // SAFETY: an initialized client.
        let frames = unsafe { client.GetBufferSize() }.map_err(failed("GetBufferSize"))?;
        // SAFETY: an initialized capture-side client offers this service.
        let capture =
            unsafe { client.GetService::<IAudioCaptureClient>() }.map_err(failed("GetService"))?;
        Ok(ComCapture {
            client,
            capture,
            buffer_frames: frames,
            block_align: usize::from(channels) * format.bytes(),
            event,
        })
    }
}

/// The performance counter now, in the units of a packet's time.
fn performance_counter_100ns() -> u64 {
    // Constant from boot; read once.
    static FREQUENCY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let hz = *FREQUENCY.get_or_init(|| {
        let mut hz = 0;
        // SAFETY: writes one integer; it cannot fail on a supported Windows.
        let _ = unsafe { QueryPerformanceFrequency(&mut hz) };
        hz.max(1)
    });
    let mut ticks = 0;
    // SAFETY: writes one integer; it cannot fail on a supported Windows.
    let _ = unsafe { QueryPerformanceCounter(&mut ticks) };
    (ticks.max(0) as u128 * 10_000_000 / hz as u128) as u64
}

/// An owned event handle.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: a handle this crate created and closes once.
        let _ = unsafe { windows::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// An initialized capture client on the stream's thread. Field order is drop order: the clients go before the event
/// they signal.
pub(crate) struct ComCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    buffer_frames: u32,
    block_align: usize,
    event: Event,
}

impl Capture for ComCapture {
    fn buffer_frames(&self) -> u32 {
        self.buffer_frames
    }

    fn start(&mut self) -> Result<(), ApiError> {
        // SAFETY: an initialized client.
        unsafe { self.client.Start() }.map_err(failed("Start"))
    }

    fn stop(&mut self) -> Result<(), ApiError> {
        // SAFETY: an initialized client; stopping a stopped one is a success.
        unsafe { self.client.Stop() }.map_err(failed("Stop"))
    }

    fn wait(&mut self, timeout_ms: u32) -> Result<Woke, ApiError> {
        // SAFETY: the event is live for `self`.
        let r = unsafe { WaitForSingleObject(self.event.0, timeout_ms) };
        if r == WAIT_OBJECT_0 {
            Ok(Woke::Signalled)
        } else if r == WAIT_TIMEOUT {
            Ok(Woke::TimedOut)
        } else {
            Err(ApiError::Failed {
                call: "WaitForSingleObject",
                code: r.0 as i32,
            })
        }
    }

    fn next(&mut self) -> Result<Option<Packet<'_>>, ApiError> {
        let mut data: *mut u8 = std::ptr::null_mut();
        let (mut frames, mut flags, mut position, mut qpc) = (0u32, 0u32, 0u64, 0u64);
        // SAFETY: out pointers to locals. On success the buffer is the engine's until ReleaseBuffer, which `release`
        // calls with the frames given here before the next `next` (the packet borrows `self`).
        unsafe {
            self.capture.GetBuffer(
                &mut data,
                &mut frames,
                &mut flags,
                Some(&mut position),
                Some(&mut qpc),
            )
        }
        .map_err(failed("GetBuffer"))?;
        if frames == 0 {
            // AUDCLNT_S_BUFFER_EMPTY: nothing to release.
            return Ok(None);
        }
        let bytes = frames as usize * self.block_align;
        let data: &[u8] = if data.is_null() {
            &[]
        } else {
            // SAFETY: the engine's buffer holds `frames × block_align` bytes until the release.
            unsafe { std::slice::from_raw_parts(data, bytes) }
        };
        Ok(Some(Packet {
            data,
            frames,
            flags,
            device_position: position,
            qpc_100ns: qpc,
            age_100ns: performance_counter_100ns().saturating_sub(qpc),
        }))
    }

    fn release(&mut self, frames: u32) -> Result<(), ApiError> {
        // SAFETY: gives back the packet the last `next` returned.
        unsafe { self.capture.ReleaseBuffer(frames) }.map_err(failed("ReleaseBuffer"))
    }
}

impl Drop for ComCapture {
    fn drop(&mut self) {
        // SAFETY: an initialized client; a stopped one stops again harmlessly.
        let _ = unsafe { self.client.Stop() };
    }
}
