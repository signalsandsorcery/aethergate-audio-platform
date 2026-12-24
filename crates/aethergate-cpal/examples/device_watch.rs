//! Print what the system reports while audio devices change: a diagnostic, not a test.
//!
//! It plays a quiet two-note pattern on the default output through two cpal streams (one opened through cpal's
//! default-device handle, one through the same device's id) and one aethergate stream, and prints a line, with the
//! time, for every error a stream gets, every change in the device list, the default device or a device's rate, and
//! every time a stream's calls stop or start. A stream that ended is opened again a second later, and that is
//! printed too.
//!
//! On Windows it also prints every notice Windows itself posts about audio endpoints, under the name Windows gives
//! it (`OnDefaultDeviceChanged` with its flow and role, `OnDeviceStateChanged`, `OnDeviceAdded`, `OnDeviceRemoved`,
//! and `OnPropertyValueChanged` when the key is the device format).
//!
//! Every line carries the time since the start and the time of day (UTC), and is also appended to
//! `device_watch.log` beside the program. It changes no setting and installs nothing.
//!
//! Run it, then plug a device in, make it the default, change a rate, pull it out:
//! `cargo run -p aethergate-cpal --example device_watch -- --seconds 600`

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use aethergate::{
    AfterLoss, Direction, EventSink, Granted, Host, Io, OnChange, OpenRequest, Process,
};
use aethergate_cpal::CpalHost;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SizedSample};

/// Windows: the notices the system posts about audio endpoints, each under its own name.
#[cfg(windows)]
mod windows_notices {
    use windows::Win32::Foundation::PROPERTYKEY;
    use windows::Win32::Media::Audio::{
        DEVICE_STATE, DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT,
        DEVICE_STATE_UNPLUGGED, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient,
        IMMNotificationClient_Impl, MMDeviceEnumerator, eCapture, eCommunications, eConsole,
        eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
    };
    use windows::core::PCWSTR;

    /// `PKEY_AudioEngine_DeviceFormat`: the endpoint's format, changed in the sound settings.
    const DEVICE_FORMAT: u128 = 0xf19f064d_082c_4e27_bc73_6882a1bb8e4c;

    #[windows::core::implement(IMMNotificationClient)]
    struct Notices(Box<dyn Fn(String) + Send + Sync>);

    fn text(id: &PCWSTR) -> String {
        if id.is_null() {
            return "(none)".into();
        }
        // SAFETY: Windows passes a NUL-terminated endpoint id that lives for the call.
        unsafe { id.to_string() }.unwrap_or_else(|_| "(unreadable)".into())
    }

    impl IMMNotificationClient_Impl for Notices_Impl {
        fn OnDeviceStateChanged(
            &self,
            id: &PCWSTR,
            state: DEVICE_STATE,
        ) -> windows::core::Result<()> {
            let name = match state {
                DEVICE_STATE_ACTIVE => "ACTIVE",
                DEVICE_STATE_DISABLED => "DISABLED",
                DEVICE_STATE_NOTPRESENT => "NOTPRESENT",
                DEVICE_STATE_UNPLUGGED => "UNPLUGGED",
                _ => "?",
            };
            (self.0)(format!("OnDeviceStateChanged {} is now {name}", text(id)));
            Ok(())
        }
        fn OnDeviceAdded(&self, id: &PCWSTR) -> windows::core::Result<()> {
            (self.0)(format!("OnDeviceAdded {}", text(id)));
            Ok(())
        }
        fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
            (self.0)(format!("OnDeviceRemoved {}", text(id)));
            Ok(())
        }
        fn OnDefaultDeviceChanged(
            &self,
            flow: EDataFlow,
            role: ERole,
            id: &PCWSTR,
        ) -> windows::core::Result<()> {
            let flow = match flow {
                f if f == eRender => "render",
                f if f == eCapture => "capture",
                _ => "?",
            };
            let role = match role {
                r if r == eConsole => "console",
                r if r == eMultimedia => "multimedia",
                r if r == eCommunications => "communications",
                _ => "?",
            };
            (self.0)(format!(
                "OnDefaultDeviceChanged flow {flow}, role {role}, now {}",
                text(id)
            ));
            Ok(())
        }
        fn OnPropertyValueChanged(
            &self,
            id: &PCWSTR,
            key: &PROPERTYKEY,
        ) -> windows::core::Result<()> {
            if key.fmtid.to_u128() == DEVICE_FORMAT {
                (self.0)(format!(
                    "OnPropertyValueChanged {} device format (pid {})",
                    text(id),
                    key.pid
                ));
            }
            Ok(())
        }
    }

    /// Keeps the registration alive.
    pub struct Registered(IMMDeviceEnumerator, IMMNotificationClient);

    impl Drop for Registered {
        fn drop(&mut self) {
            // SAFETY: the client is the one registered on this enumerator.
            let _ = unsafe { self.0.UnregisterEndpointNotificationCallback(&self.1) };
        }
    }

    /// Print every endpoint notice through `say`. `None` when Windows refuses the registration.
    pub fn register(say: impl Fn(String) + Send + Sync + 'static) -> Option<Registered> {
        // SAFETY: plain COM calls; the enumerator and the client are kept alive by the returned value.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let client: IMMNotificationClient = Notices(Box::new(say)).into();
            enumerator
                .RegisterEndpointNotificationCallback(&client)
                .ok()?;
            Some(Registered(enumerator, client))
        }
    }
}

/// What a stream's callbacks leave for the main thread.
#[derive(Default)]
struct Seen {
    calls: AtomicU64,
    ended: AtomicBool,
}

fn id_of(d: &cpal::Device) -> String {
    d.id().map_or_else(|_| "?".into(), |i| i.to_string())
}

fn name_of(d: &cpal::Device) -> String {
    d.description()
        .map_or_else(|_| "?".into(), |x| x.name().to_string())
}

fn rate_of(d: &cpal::Device) -> Option<u32> {
    d.default_output_config().ok().map(|c| c.sample_rate())
}

/// One note for half of every second: `first` plays the first half, the other stream the second.
fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    hz: f32,
    first: bool,
    seen: Arc<Seen>,
    say: impl Fn(String) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32> + Send + 'static,
{
    let (rate, ch) = (config.sample_rate as f32, usize::from(config.channels));
    let mine = id_of(device);
    let mut n = 0u64;
    let calls = seen.clone();
    device.build_output_stream(
        config,
        move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
            calls.calls.fetch_add(1, Ordering::Relaxed);
            for frame in data.chunks_mut(ch.max(1)) {
                let t = n as f32 / rate;
                let on = (t.fract() < 0.5) == first && t.fract() % 0.5 < 0.2;
                let v = if on {
                    0.04 * (t * hz * std::f32::consts::TAU).sin()
                } else {
                    0.0
                };
                frame.fill(T::from_sample(v));
                n += 1;
            }
        },
        move |e: cpal::Error| {
            // Where the device stands at the moment of the error, and again a little later: which comes first, the
            // error or the change in the device list?
            let look = || {
                let h = cpal::default_host();
                let listed = h
                    .devices()
                    .map(|mut d| d.any(|x| id_of(&x) == mine))
                    .unwrap_or(false);
                let rate = h
                    .devices()
                    .ok()
                    .and_then(|mut d| d.find(|x| id_of(x) == mine))
                    .and_then(|x| rate_of(&x));
                format!(
                    "its device is {}, rate {rate:?}; the default output is {:?}",
                    if listed { "listed" } else { "NOT listed" },
                    h.default_output_device().map(|d| id_of(&d))
                )
            };
            say(format!("cpal error {:?}: {e}", e.kind()));
            say(format!("  at the error: {}", look()));
            std::thread::sleep(Duration::from_millis(200));
            say(format!("  200 ms later: {}", look()));
            if matches!(
                e.kind(),
                cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated
            ) {
                seen.ended.store(true, Ordering::Release);
            }
        },
        None,
    )
}

fn open(
    device: &cpal::Device,
    hz: f32,
    first: bool,
    seen: Arc<Seen>,
    say: impl Fn(String) + Send + 'static,
) -> Result<(cpal::Stream, String), String> {
    let c = device.default_output_config().map_err(|e| e.to_string())?;
    let config = cpal::StreamConfig {
        channels: c.channels(),
        sample_rate: c.sample_rate(),
        buffer_size: cpal::BufferSize::Default,
    };
    let what = format!(
        "{} ({}) at {} Hz, {} channels, {:?}",
        name_of(device),
        id_of(device),
        c.sample_rate(),
        c.channels(),
        c.sample_format()
    );
    let stream = match c.sample_format() {
        cpal::SampleFormat::I16 => build::<i16>(device, config, hz, first, seen, say),
        cpal::SampleFormat::I32 => build::<i32>(device, config, hz, first, seen, say),
        _ => build::<f32>(device, config, hz, first, seen, say),
    }
    .map_err(|e| format!("{:?}: {e}", e.kind()))?;
    stream.play().map_err(|e| format!("{:?}: {e}", e.kind()))?;
    Ok((stream, what))
}

/// The aethergate stream's process: silence, counted.
struct Quiet(Arc<Seen>);

impl Process for Quiet {
    fn prepare(&mut self, _: &Granted) {}
    fn process(&mut self, io: &mut Io<'_>) {
        self.0.calls.fetch_add(1, Ordering::Relaxed);
        io.output.fill(0.0);
    }
}

/// Every listed output or input device (id, name, output rate) and the default output's id.
type Snapshot = (Vec<(String, String, Option<u32>)>, Option<String>);

/// The devices, the default output and each device's rate, as one comparable value.
fn snapshot(host: &cpal::Host) -> Snapshot {
    let mut all: Vec<_> = host
        .devices()
        .map(|d| d.map(|x| (id_of(&x), name_of(&x), rate_of(&x))).collect())
        .unwrap_or_default();
    all.sort();
    (all, host.default_output_device().map(|d| id_of(&d)))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let seconds = args
        .iter()
        .position(|a| a == "--seconds")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(600);
    let t0 = Instant::now();
    let log_path = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("device_watch.log")));
    let log = Arc::new(std::sync::Mutex::new(log_path.as_ref().and_then(|p| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .ok()
    })));
    let say = move |who: &'static str, what: String| {
        let day = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() % 86_400_000);
        let line = format!(
            "{:9.3} s  {:02}:{:02}:{:02}.{:03}Z  {who:<11} {what}",
            t0.elapsed().as_secs_f64(),
            day / 3_600_000,
            day / 60_000 % 60,
            day / 1000 % 60,
            day % 1000
        );
        println!("{line}");
        if let Ok(mut file) = log.lock()
            && let Some(file) = file.as_mut()
        {
            use std::io::Write;
            let _ = writeln!(file, "{line}");
        }
    };
    say("start", format!("log file: {log_path:?}"));
    #[cfg(windows)]
    let _notices = windows_notices::register({
        let say = say.clone();
        move |what| say("Windows", what)
    });
    let host = cpal::default_host();
    let mut last = snapshot(&host);
    for (id, name, rate) in &last.0 {
        say("device", format!("{name} ({id}) rate {rate:?}"));
    }
    say("default", format!("output is {:?}", last.1));

    // A: through cpal's default-device handle. B: the same device, by its id.
    let (seen_a, seen_b, seen_c) = (
        Arc::new(Seen::default()),
        Arc::new(Seen::default()),
        Arc::new(Seen::default()),
    );
    let open_a = |seen: &Arc<Seen>| {
        let d = host
            .default_output_device()
            .ok_or("no default output".to_string())?;
        let say = say.clone();
        open(&d, 440.0, true, seen.clone(), move |s| {
            say("A (default)", s)
        })
    };
    let open_b = |seen: &Arc<Seen>, id: &str| {
        let d = host
            .devices()
            .map_err(|e| e.to_string())?
            .find(|d| id_of(d) == id)
            .ok_or(format!("{id} is not listed"))?;
        let say = say.clone();
        open(&d, 660.0, false, seen.clone(), move |s| say("B (by id)", s))
    };
    let mut a = open_a(&seen_a)
        .map(|(s, what)| {
            say("A (default)", format!("opened on {what}"));
            s
        })
        .map_err(|e| say("A (default)", format!("could not open: {e}")))
        .ok();
    let mut b_id = last.1.clone().unwrap_or_default();
    let mut b = open_b(&seen_b, &b_id)
        .map(|(s, what)| {
            say("B (by id)", format!("opened on {what}"));
            s
        })
        .map_err(|e| say("B (by id)", format!("could not open: {e}")))
        .ok();

    // C: an aethergate stream on the default output, asked to be recreated; and the host's watch.
    let gate = CpalHost::new();
    let (sink, events) = EventSink::channel(256);
    let _watch = gate.watch(sink);
    let mut req = OpenRequest::new(Direction::Output);
    req.on_change = OnChange::Recreate {
        after_lost_default: AfterLoss::Continue,
    };
    let c = gate.open(&req, Box::new(Quiet(seen_c.clone())));
    match &c {
        Ok(s) => {
            let g = s.grant();
            say(
                "C (gate)",
                format!(
                    "opened on {} at {} Hz, period {}, generation {}",
                    g.device.0, g.rate, g.period_frames, g.generation
                ),
            );
        }
        Err(e) => say("C (gate)", format!("could not open: {e}")),
    }
    let mut c_ended = false;
    let mut c_grant = c.as_ref().ok().map(|s| s.grant());

    let mut counts = [0u64; 3];
    let mut running = [true; 3];
    let mut tick = 0u64;
    let mut reopen_at: [Option<Instant>; 2] = [None, None];
    while t0.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(250));
        tick += 1;
        while let Ok(e) = events.try_recv() {
            say("gate event", format!("{e:?}"));
        }
        if let Ok(s) = &c {
            if s.is_stopped() && !c_ended {
                c_ended = true;
                say("C (gate)", format!("ended by {:?}", s.ended_by()));
            }
            let g = s.grant();
            if Some(&g) != c_grant.as_ref() {
                say(
                    "C (gate)",
                    format!(
                        "grant is now {} at {} Hz, period {}, generation {}, role {:?}",
                        g.device.0, g.rate, g.period_frames, g.generation, g.role
                    ),
                );
                c_grant = Some(g);
            }
        }
        let now = snapshot(&host);
        if now != last {
            for d in now.0.iter().filter(|d| !last.0.iter().any(|l| l.0 == d.0)) {
                say("device", format!("added {} ({}) rate {:?}", d.1, d.0, d.2));
            }
            for d in last.0.iter().filter(|d| !now.0.iter().any(|n| n.0 == d.0)) {
                say("device", format!("removed {} ({})", d.1, d.0));
            }
            for d in &now.0 {
                if let Some(l) = last.0.iter().find(|l| l.0 == d.0)
                    && l.2 != d.2
                {
                    say(
                        "device",
                        format!("rate of {} is now {:?} (was {:?})", d.1, d.2, l.2),
                    );
                }
            }
            if now.1 != last.1 {
                say("default", format!("output is now {:?}", now.1));
            }
            last = now;
        }
        // Once a second: did each stream's calls stop or start?
        if tick.is_multiple_of(4) {
            for (i, (seen, who)) in [
                (&seen_a, "A (default)"),
                (&seen_b, "B (by id)"),
                (&seen_c, "C (gate)"),
            ]
            .into_iter()
            .enumerate()
            {
                let n = seen.calls.load(Ordering::Relaxed);
                let goes = n != counts[i];
                if goes != running[i] {
                    let per = n - counts[i];
                    say(
                        who,
                        if goes {
                            format!("its calls run again ({per} in the last second)")
                        } else {
                            "its calls have stopped".into()
                        },
                    );
                    running[i] = goes;
                }
                counts[i] = n;
            }
        }
        // A cpal stream that ended is opened again a second later, the way it was first opened.
        for (i, seen) in [&seen_a, &seen_b].into_iter().enumerate() {
            if seen.ended.swap(false, Ordering::AcqRel) {
                if i == 0 {
                    a = None;
                } else {
                    b = None;
                }
                reopen_at[i] = Some(Instant::now() + Duration::from_secs(1));
            }
            if reopen_at[i].is_some_and(|t| Instant::now() >= t) {
                reopen_at[i] = None;
                if i == 0 {
                    match open_a(seen) {
                        Ok((s, what)) => {
                            say("A (default)", format!("opened again on {what}"));
                            a = Some(s);
                        }
                        Err(e) => {
                            say("A (default)", format!("could not open again: {e}"));
                            reopen_at[i] = Some(Instant::now() + Duration::from_secs(2));
                        }
                    }
                } else {
                    // The same device while it is listed; the default once it is gone.
                    if !last.0.iter().any(|d| d.0 == b_id) {
                        b_id = last.1.clone().unwrap_or_default();
                    }
                    match open_b(seen, &b_id) {
                        Ok((s, what)) => {
                            say("B (by id)", format!("opened again on {what}"));
                            b = Some(s);
                        }
                        Err(e) => {
                            say("B (by id)", format!("could not open again: {e}"));
                            reopen_at[i] = Some(Instant::now() + Duration::from_secs(2));
                        }
                    }
                }
            }
        }
    }
    say("done", format!("{seconds} s"));
    drop((a, b));
    if let Ok(s) = c {
        s.close();
    }
}
