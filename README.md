![Aethergate](docs/images/audio-platform.png)

# Aethergate

**The audio device layer.**

Aethergate is the component that connects an engine to real audio hardware (and to a fake device for tests). It is part of
[Signals & Sorcery](https://signalsandsorcery.com/), a platform for creating and playing interactive music, and one of the open-source audio
components its apps are built from. It works on its own in your application.

**Status: [Ready to use](https://signalsandsorcery.com/components/#what-the-status-means).** Tested automatically on macOS, Windows and Linux; the desktop versions of more than 20 of our [example apps](https://signalsandsorcery.com/examples/) play through it. The portable device interface, the simulated devices, output on macOS, Linux and Windows, and input on
macOS, Windows and Linux are here; input on Linux has not been tried on a real microphone. Releases are on crates.io, and this page can be ahead of the newest one; while the version is 0.x a new one can rename things, and the changelog says what changed.

**Documentation:** [signalsandsorcery.com/components/aethergate-audio-platform](https://signalsandsorcery.com/components/aethergate-audio-platform/) · [all components](https://signalsandsorcery.com/components/) · [for agents](https://signalsandsorcery.com/#for-agents) · [llms.txt](https://signalsandsorcery.com/llms.txt)

[Grimoire](https://github.com/signalsandsorcery/grimoire-daw-engine) is the GitHub entry point for the
ecosystem. [Lab](https://github.com/signalsandsorcery/studio) is the desktop DAW.

## What exists today

| Crate | What it does |
|---|---|
| [`aethergate`](crates/aethergate) | The interface: devices, opening a stream, the audio callback, counters and events. Two ways to run with no hardware: `FakeHost`, a simulated device, and `Offline`, as fast as the computer allows. No unsafe code |
| [`aethergate-coreaudio`](crates/aethergate-coreaudio) | Output and input on macOS, on the device's own audio thread: channel names, latency, overload counts, lost devices. Shared access, at the device's own buffer size. An input opens only when the user has already allowed the microphone, and while a device plays, its inputs are switched off. Its `simulator` feature (tests only) puts the same code over scripted devices, for an app's own tests |
| [`aethergate-wasapi`](crates/aethergate-wasapi) | Input on Windows (WASAPI, shared, event-driven), on the stream's own thread: lost frames from the device's own position, an endpoint that disappears or stops delivering. An input opens only when Windows' privacy settings let this app use the microphone; reading them asks the user nothing |
| [`aethergate-cpal`](crates/aethergate-cpal) | Output and input on Linux (ALSA, and PulseAudio or PipeWire through it; JACK with the `jack` feature) and Windows (WASAPI, shared), over [cpal](https://github.com/RustAudio/cpal). It notices a sound server that dies, and never hangs on close |
| [`aethergate-ios`](crates/aethergate-ios) | Output on iOS through RemoteIO. It has run in the simulator only |
| [`aethergate-android`](crates/aethergate-android) | Output on Android through AAudio, with the `native-aaudio` feature. It has run in the emulator only |
| [`aethergate-web`](crates/aethergate-web) | Drives a `Process` from a browser AudioWorklet |

A panic in your callback silences that stream and is counted; it does not take the app down, in a build that unwinds on panic.
A device that disappears, or that another app changes, stops the stream and posts an event.

**Tested:** every backend runs the same contract checks. CoreAudio, cpal and WASAPI run them against a simulated device. On Linux, cpal also
runs them against a real JACK server, and it was tried against a real PulseAudio that was killed, stopped and frozen. Calls to the
real CoreAudio and WASAPI are not covered by automated tests. **Tried by hand on real output devices in December 2026: macOS (a
Mac mini's built-in speakers) and Windows (a Realtek output, WASAPI shared mode), where streams opened, called back on time, paused
and resumed, and Linux (an onboard Realtek output over ALSA), with silence only. Recording was tried on a real microphone on Windows only. No test has measured the sound against a reference.**
[What has run on a real device](docs/real-devices.md) lists every run. On Linux and Windows, playing never opens an input. The portable crate also builds for the web, Android and iOS.

## Start

You need [Rust](https://rustup.rs) 1.99.1 or later. On Linux, also install a C linker and ALSA's headers (`sudo apt install
build-essential pkg-config libasound2-dev` on Ubuntu). Each example below is a whole `src/main.rs`.

## Try it without a device

```sh
cargo add aethergate --git https://github.com/signalsandsorcery/aethergate-audio-platform
```

Releases are on [crates.io](https://crates.io/crates/aethergate): `cargo add aethergate`. This page describes the main branch, which can be ahead of the
published version.

```rust
use aethergate::{Granted, Io, Offline, Process};

struct Sine {
    phase: f32,
    step: f32,
}

impl Process for Sine {
    // Before the first call: what the device granted.
    fn prepare(&mut self, granted: &Granted) {
        self.step = 440.0 / granted.rate as f32;
    }

    // On the audio thread: no allocation, lock or system call.
    fn process(&mut self, io: &mut Io<'_>) {
        for frame in io.output.chunks_mut(io.channels) {
            frame.fill(0.1 * (self.phase * std::f32::consts::TAU).sin());
            self.phase = (self.phase + self.step).fract();
        }
    }
}

fn main() {
    let sine = Sine {
        phase: 0.0,
        step: 0.0,
    };
    let mut offline = Offline::new(48_000, 2, 512, Box::new(sine));

    let mut second = vec![0.0; 2 * 48_000]; // two channels, interleaved
    for block in second.chunks_mut(2 * 512) {
        offline.render(block);
    }

    let peak = second.iter().fold(0.0_f32, |p, x| p.max(x.abs()));
    println!("rendered one second, peak {peak:.2}");
}
```

## Play a tone on Linux or Windows

```sh
cargo add aethergate aethergate-cpal --git https://github.com/signalsandsorcery/aethergate-audio-platform
```

```rust,no_run
use aethergate::{Direction, Granted, Host, Io, OpenRequest, Process};
use aethergate_cpal::CpalHost;
use std::{error::Error, thread, time::Duration};

struct Sine {
    phase: f32,
    step: f32,
}

impl Process for Sine {
    // Before the first call: what the device granted.
    fn prepare(&mut self, granted: &Granted) {
        self.step = 440.0 / granted.rate as f32;
    }

    // On the audio thread: no allocation, lock or system call.
    fn process(&mut self, io: &mut Io<'_>) {
        for frame in io.output.chunks_mut(io.channels) {
            frame.fill(0.1 * (self.phase * std::f32::consts::TAU).sin());
            self.phase = (self.phase + self.step).fract();
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let sine = Sine {
        phase: 0.0,
        step: 0.0,
    };
    let request = OpenRequest::new(Direction::Output);
    let stream = CpalHost::new().open(&request, Box::new(sine))?;
    println!("playing at {} Hz", stream.granted().rate);
    thread::sleep(Duration::from_secs(2));
    stream.close();
    Ok(())
}
```

On a Mac, use `aethergate_coreaudio::CoreAudioHost` from the `aethergate-coreaudio` crate in place of `CpalHost`. From a clone,
`cargo run -p aethergate-cpal --example tone` plays it. In a test, use `FakeHost`.

## Record on Windows

```sh
cargo add aethergate aethergate-wasapi --git https://github.com/signalsandsorcery/aethergate-audio-platform
```

```rust,ignore
use aethergate::{Direction, Granted, Host, Io, OpenRequest, Process};
use aethergate_wasapi::{MicrophoneAccess, WasapiHost};
use std::sync::{Arc, atomic::{AtomicU32, Ordering}};
use std::{error::Error, thread, time::Duration};

struct Peak(Arc<AtomicU32>);

impl Process for Peak {
    fn prepare(&mut self, _granted: &Granted) {}

    // On the audio thread: no allocation, lock or system call.
    fn process(&mut self, io: &mut Io<'_>) {
        let peak = io.input.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        self.0.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let host = WasapiHost::new();
    // Reading the privacy settings shows nothing; Windows never asks a desktop app.
    if host.microphone_access() == MicrophoneAccess::Denied {
        println!("the microphone is off for this app: Settings > Privacy & security > Microphone");
        return Ok(());
    }
    let peak = Arc::new(AtomicU32::new(0));
    let stream = host.open(&OpenRequest::new(Direction::Input), Box::new(Peak(peak.clone())))?;
    println!("recording at {} Hz", stream.granted().rate);
    for _ in 0..15 {
        thread::sleep(Duration::from_millis(200));
        let level = f32::from_bits(peak.swap(0, Ordering::Relaxed));
        println!("peak {:5.1} dBFS", 20.0 * level.max(1e-6).log10());
    }
    stream.close();
    Ok(())
}
```

The stream gets what Windows runs the microphone at: a `Require` of another rate is refused, a `Prefer` is granted as the
device's own and said in `Granted::fallback`. A lost or silent stretch shows in `IoTime::lost_frames` and the counters, and an
unplugged microphone stops the stream with `Event::Lost`. From a clone, `cargo run -p aethergate-wasapi --example levels` runs
it; it opens the microphone, so Windows shows its indicator.

## What is planned

- **Web.** [WebRunner](crates/aethergate-web) supplies callback transport primitives. [Render rings](crates/aethergate-web/README.md) render on a Worker and crossfade sources in the
  AudioWorklet, so slow work (a preset load) never runs on the audio thread.
- **iOS.** Output plays through RemoteIO. It has run in the iOS simulator only (iPhone 16, iOS 18.2, 2026-12-22), never on a
  phone or tablet. There is no input.
- **Android.** With the `native-aaudio` feature, output plays through AAudio. It has run in the emulator only, never on a
  phone or tablet. Without the feature, opening a device returns `Unsupported`. There is no input.

## Design principles

- **One callback contract.** Every backend calls the same trait with the same timing information, so an engine never
  knows which backend it is on.
- **Realtime safety.** Your callback runs with [Runecraft](https://github.com/signalsandsorcery/runecraft-audio-core)'s floating-point
  mode and allocation guard, and the backend does not allocate during it.
- **Testable without hardware.** The fake device is a first-class backend, not a mock.
- **No global state.** A device is a value you open and drop.
- **Headless.** Nothing here draws.
- **Honest grants.** You ask for a rate or a buffer size, and the stream tells you what it got.

## How it fits

Aethergate is in the "sound and devices" row of Signals & Sorcery. It depends on
[Runecraft](https://github.com/signalsandsorcery/runecraft-audio-core) for the realtime floor.
Above it, [Leyline](https://github.com/signalsandsorcery/leyline-audio-graph) will run its graph inside Aethergate's callback, and
[Grimoire](https://github.com/signalsandsorcery/grimoire-daw-engine) will choose and configure the device.

What Aethergate deliberately doesn't do:

- **No processing.** It moves buffers; the graph fills them.
- **No meters.** [Cantrips](https://github.com/signalsandsorcery/cantrips-audio-dsp) measures levels, and your application sends them to its
  display.
- **No replacing cpal.** cpal stays the portable backend. Aethergate is a thin, testable layer around it with one
  optional native backend.
- **No MIDI hardware.** That is a job for crates such as midir.
- **No file I/O.** Reading and writing audio files belongs to
  [Scriptorium](https://github.com/signalsandsorcery/scriptorium-audio-media).

## The Signals & Sorcery components

Signals & Sorcery is a platform for creating and playing interactive music
([signalsandsorcery.com](https://signalsandsorcery.com)). An artist writes a song in the desktop app and exports one
`.sasplay` file, and a listener chooses a path through it in the Minstrel player. The desktop app ships on the web at [Web Lab](https://signalsandsorceryapi.com/lab/) and on desktop as Lab
(Lab is its planned name) and exports linear audio. Interactive export and the player are in development.

The apps are built from the open-source components below. Each one is useful on its own, and together they make a
complete engine for audio applications and DAWs. Components meet at small published interfaces (traits, plain data
types, a wire protocol and documented file formats), never at each other's internals, so any one of them can be
replaced by another crate or by your own code.

| Component | Repository | Role |
|---|---|---|
| [Runecraft](https://signalsandsorcery.com/components/runecraft-audio-core/) | [runecraft-audio-core](https://github.com/signalsandsorcery/runecraft-audio-core) | Shared contracts, realtime safety, process isolation and realtime-safe logging: the floor every other component stands on |
| [Orrery](https://signalsandsorcery.com/components/orrery-musical-time/) | [orrery-musical-time](https://github.com/signalsandsorcery/orrery-musical-time) | Tempo and meter, transports, bar, beat and sample maths, timed MIDI |
| [Summoner](https://signalsandsorcery.com/components/summoner-plugin-host/) | [summoner-plugin-host](https://github.com/signalsandsorcery/summoner-plugin-host) | Out-of-process VST3 and Audio Unit plugin hosting with crash isolation |
| [Aethergate](https://signalsandsorcery.com/components/aethergate-audio-platform/) | [aethergate-audio-platform](https://github.com/signalsandsorcery/aethergate-audio-platform) | Audio devices: CoreAudio, cpal, WASAPI and simulated devices |
| [Leyline](https://signalsandsorcery.com/components/leyline-audio-graph/) | [leyline-audio-graph](https://github.com/signalsandsorcery/leyline-audio-graph) | A realtime audio graph with delay compensation and frame-timed events |
| [Cantrips](https://signalsandsorcery.com/components/cantrips-audio-dsp/) | [cantrips-audio-dsp](https://github.com/signalsandsorcery/cantrips-audio-dsp) | Effects, a sampler, time-stretch, meters and a synth kit, on plain audio buffers |
| [Scriptorium](https://signalsandsorcery.com/components/scriptorium-audio-media/) | [scriptorium-audio-media](https://github.com/signalsandsorcery/scriptorium-audio-media) | WAV, AIFF, FLAC and MIDI files, crash-safe recording, streaming from disk and a sample store |
| [Tapestry](https://signalsandsorcery.com/components/tapestry-session-model/) | [tapestry-session-model](https://github.com/signalsandsorcery/tapestry-session-model) | A crash-safe project store (tracks, clips, scenes and undo planned) |
| [Procession](https://signalsandsorcery.com/components/procession-timeline-engine/) | [procession-timeline-engine](https://github.com/signalsandsorcery/procession-timeline-engine) | What plays in each block: regions, notes, automation, launches |
| [Grimoire](https://signalsandsorcery.com/components/grimoire-daw-engine/) | [grimoire-daw-engine](https://github.com/signalsandsorcery/grimoire-daw-engine) | The assembled engine and its headless JSON-RPC protocol |
| [Familiar](https://signalsandsorcery.com/components/familiar-plugin-sdk/) | [familiar-plugin-sdk](https://github.com/signalsandsorcery/familiar-plugin-sdk) | Extension SDK: processors, instruments and panel permission checks (next: a panel API) |
| [Glyphwork](https://signalsandsorcery.com/components/glyphwork-audio-ui/) | [glyphwork-audio-ui](https://github.com/signalsandsorcery/glyphwork-audio-ui) | Audio widgets for web pages: knobs, faders, meters, piano keys, a piano roll, waveforms |

The interactive side has its own repositories.
[Wayfinder](https://github.com/signalsandsorcery/wayfinder-interactive-music) chooses and times the change from one
part of a song to the next, [Minstrel](https://github.com/signalsandsorcery/minstrel-audio-player) is the player,
a developer preview, and the [`.sasplay` contract](https://github.com/signalsandsorcery/runepact-contract) defines the file
between them.

Dependencies point down, never up. A component may depend on components in the rows below it, never on one above
it, and most need far less than everything below them.

```text
Extend and display   Familiar, Glyphwork
The engine           Grimoire
Musical structure    Tapestry, Procession
Signal flow          Leyline
Sound and devices    Cantrips, Scriptorium, Aethergate, Summoner
The floor            Runecraft, Orrery
```

## Licence

MIT. See [LICENSE](LICENSE).
