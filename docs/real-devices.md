# What has run on a real audio device

The automated tests use simulated devices. This page lists the runs on real ones, so nobody has to guess what a passing
test means. A row is added only when somebody ran the named check on the named device. "None yet" means nobody has.

## Playing

| Backend | Device | Date | Check | Result |
| --- | --- | --- | --- | --- |
| CoreAudio | Mac mini (M1, 2020) built-in speakers, macOS 14.8.3, 48 kHz, 512 frames, 2 channels | 2026-12-22 | `silent_check` at `c5c3086a`, 3 runs | Passed 3 of 3: the contract checks, a 2 s stream, pause and resume, no call after close, 20 opens and closes. 0 late, 0 starved. Open to first call: 24 to 33 ms |
| WASAPI, shared (through `aethergate-cpal`) | Realtek speakers, Windows 11 Pro (build 26300), 48 kHz, 480 frames, 2 channels | 2026-12-22 | The opt-in test `the_real_output_keeps_the_pause_rule` at `c4f238d8` | Passed. It writes silence |
| WASAPI, shared (through `aethergate-cpal`) | The same speakers | 2026-12-22 | A click track from an example app, by ear | Played. 431 calls, 0 late, 0 starved |
| WASAPI, exclusive | None yet | | | |
| ASIO | None yet | | | |
| ALSA, hardware device (through `aethergate-cpal`) | Onboard Realtek ALC662, Ubuntu 22.04 | 2026-12-02 | By hand, with an engine built on `aethergate-cpal` | Opened and ran at realtime priority. The engine wrote silence |
| PipeWire, PulseAudio | None yet. On virtual outputs only, 2 s of playback matched an offline render bit for bit (2026-12-02) | | | |
| JACK | None yet. The tests run against a real JACK server, not a sound card | | | |
| iOS (RemoteIO) | None yet. It has run in the iOS simulator only | | | |
| Android (AAudio) | None yet. It has run in the emulator only | | | |
| Web | None yet | | | |

`silent_check` writes only zeros. It shows that the device opens, calls on time, pauses and closes. It does not show that
the right sound leaves the device. No run on a real device has measured that.

## Recording

| Backend | Device | Date | Check | Result |
| --- | --- | --- | --- | --- |
| WASAPI, shared (through `aethergate-wasapi`) | Realtek microphone, Windows 11 Pro (build 26300), 48 kHz, 480 frames, 2 channels | 2026-12-22 | The `levels` example at `d6b6124e`, 3 s | 15 level readings from -64.5 to -46.0 dBFS, no gaps |
| WASAPI, shared (through `aethergate-cpal`) | The same microphone | 2026-12-22 | A 2 s take from an example app | 442 calls, 0 frames dropped or lost. Peak -21.7 dBFS |
| Every other backend | None yet | | | |

## Add a row

On a Mac, run `cargo run -p aethergate-coreaudio --example silent_check`. It makes no sound and ends with `PASS`. Send the
output with the Mac's model, the macOS version and the output device. A failed run is worth a row too.

## Pull the headphones out

No automated test can pull a plug. This takes two minutes, on any system, with headphones that are a device of their own:
USB or Bluetooth ones, or a headphone socket that the sound settings list beside the speakers.

1. Make the headphones the system's output and run `cargo run -p aethergate-cpal --example unplug`. A quiet tone plays in the
   headphones, and the program prints `Playing on` with their name.
2. Pull the headphones out, or switch them off. Nothing may come out of the speakers, not even a click. The program prints
   `HELD on` with the speakers' name. `MOVED to` is a fault here: the loss was taken for a choice.
3. Press Enter. The tone plays from the speakers. Connect the headphones and choose them in the sound settings: the tone goes
   over to them within a second, and the program prints `MOVED to` with their name.

If the program prints a line that begins with `Note:`, please send that too. Send what it printed, what you heard, the
computer's model, the system's version and the headphones. Nobody has done this yet.
