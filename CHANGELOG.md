# Changelog

## 0.2.0 (2026-12-24)

What behaves differently from 0.1.0:

- A stream whose device changes but is still there ends with `Event::ResetRequest`. It was `Event::Lost`, which now means
  that the device is gone.
- `Io::input` of a web output stream is empty. It was a buffer of zeros.

What is new for an app that plays:

- **A stream can go on after a change.** With `OnChange::Recreate` a new rate or a lost default device opens it again behind
  the same `Stream`. `OnChange::Stop` stays the default.
- **Headphones that are pulled out do not start the speakers.** `AfterLoss::Hold` holds such a stream, silent, until the app
  calls `Stream::release_hold`. `aethergate-cpal` does so on macOS and on Windows. On both it opens such an output by its
  device's id, so another rate in the system's settings opens it again on the same device, with `Event::Regranted`.
- **A Mac's headphone socket** can be one device with its speaker. `aethergate-coreaudio` holds there too.
  `aethergate-cpal` does not see such a plug.
- **`CpalHost::errors_end_streams`** is for a cpal host of your own whose streams are dead after an error, as WASAPI's are.

Everything that has changed:

- `aethergate-cpal` measures how long the sound of a call waits for the device, and `Stream::grant` has it as
  `LatencyReport::output_queue_frames` within a second of the start; until then, and in `Stream::granted`, it is `None`. On
  Windows a call of 480 frames was seen to wait about 1650, where `buffer_frames` says 480. It is found once and does not
  change until a regrant. A backend gives its own through the new `Stream::measuring_queue`.
- `aethergate::align`, for an app that records over what it plays. `align` finds the input frame that was captured as an
  output frame was heard, from the calls of both streams on one clock and the latencies of their grants; it says how
  many calls it used and how far they were spread. `Laid` lays the input down by its device frames, with silence of the
  same length where frames are missing, each gap counted and listed with its cause, in room that is made once and that
  `Laid::clear` empties for the next recording. Plain arithmetic: no device and no thread. It does not use
  `IoTime::device_ns` yet, and it does not correct two clocks that drift apart during a long recording.
- `aethergate::align::heard_at`, for an app that takes notes played by hand against what sounds: the output frame
  that was heard at a moment, from the output's calls and its latency, with how many calls it used and how far they
  were spread. Where the platform says which frame is at the device at a time, as a browser's
  `AudioContext.getOutputTimestamp()` does, that pair is handed over as one call with `StreamFacts::at_the_device`.
  The module text says what in the answer is counted and what is an estimate. `AlignError` has one more case,
  `BeforeTheOutput`, and `NoOutputCall` now reads "no output call within a second of it".
- `aethergate-web`: an input. `WebRunner::with_input` makes a runner whose process also gets what the page records:
  the worklet writes the frames that came in through `planar_in_channel_mut` and says how many with `input_ready`, and
  the next quantum has them in `Io::input`. A quantum without that call has an empty input, as before a microphone is
  connected. A runner made with `new` is unchanged. The page asks for the microphone; `js/engine-worklet.js` does not
  pass an input yet.
- Fixed: `aethergate-web` gave the process of an output stream an `Io::input` full of zeros. It is empty now, as the type says,
  and `Counters::input_silent_frames` no longer rises in an app that records nothing.
- `aethergate-web`: calls that come late are counted in a browser. `WebRunner::render_quantum_at` takes the time of the call,
  finds the device's period from the calls, and `Counters::late` rises as it does elsewhere; one hold can count twice in
  WebKit, which rests after it has caught up. `render_quantum` is unchanged: it makes its time from the frames, and by that
  no call is late. `js/engine-worklet.js` gives the engine's `render` the
  time as a second argument, which an engine can leave out. `WebRunner::counters` gives the counters out, and
  `WebRunner::period_frames` the period.
- Fixed in `aethergate-cpal`: headphones that are pulled out could start the speakers. When the system moved the default
  before the device left its list, a stream with `AfterLoss::Hold` read it as a chosen move and played on. Such a stream
  now looks for up to 0.2 s whether the device goes, and is held if it does. A default that is moved by hand is
  followed that much later, by these streams only.
- `aethergate-coreaudio` opens a stream again under `OnChange::Recreate`, as the other backends do; before, it stopped the
  stream. It runs `contract::all_scripted` on its simulated device, for output and input. When the default moves, a stream
  with `AfterLoss::Hold` plays on where it is for 0.2 s, to see whether its device goes away. A preferred rate that another
  app keeps changing is written again at most once in two seconds. An input that was paused has thirty seconds for its first
  call after the pause, as after an open; it had one. New in its `simulator`: `SimDevice::stop_takes`.
- `aethergate-coreaudio`: where a Mac's headphone socket and its speaker are one device, a plug that is pulled out is a loss
  for an output with `AfterLoss::Hold`. It is silent from the system's notice on, and is held. `aethergate-cpal` does not
  see such a plug.
- Fixed in `aethergate-cpal` on macOS: headphones that are pulled out could be heard on the speakers for up to half a second,
  because the system moves cpal's default handle by itself. An output with `AfterLoss::Hold` is now opened by its device's
  id, so a change of that device's rate opens it again (`Event::Regranted`), where macOS converted the rate unseen before.
  Every other output keeps the handle. `CpalHost::default_moves_by_itself` says the same of a host made some other way.
- Fixed in `aethergate-cpal` on Windows: the same, for the moment between the system's move of the default handle and cpal's
  end of the stream. An output with `AfterLoss::Hold` is opened by its device's id there too. A change of the device's format
  or rate in the system's settings now opens it again on the same device (`Event::Regranted`, never held), where it played
  through before. New: `CpalHost::errors_end_streams`, for a host whose streams are dead after an error, as WASAPI's are.
- `aethergate-cpal`: a stream whose default device went away waits up to a second for the system to name the next default. It
  ended before if it looked too early.
- `aethergate-cpal`: example `unplug`, for a test by hand that no automated one can make (`docs/real-devices.md`).
- `Granted::device_time`: whether a backend's calls carry `IoTime::device_ns` (`aethergate-cpal`, `aethergate-coreaudio` and
  `aethergate-wasapi`), and `contract::device_times_are_on_the_hosts_clock`, which a backend's tests call with the host's
  clock. `RateMeter` and `drift_ppm` measure from those times how far two devices drift apart, such as a microphone and a
  loudspeaker. Nothing is resampled.
- `aethergate-coreaudio`'s `simulator`: `SimDevice::on_host_clock` gives a scripted device's calls times on the computer's own
  clock, so the device-time check runs on it too.
- `Runner::set_late_period`: the period that `Counters::late` goes by, for a host that learns it after the open.
- `aethergate-web`: a ready AudioWorklet for an engine compiled to WebAssembly (`js/engine-worklet.js`), and the page's side
  of it (`js/engine.js`): `openEngine`, and `heard()` for the step that is at the loudspeaker now. `StepAnnouncer` finds the
  frame each step begins on. `ENGINE_WORKLET_JS` and `ENGINE_JS` are the scripts as text. Example `metronome`. No step is
  heard before the browser knows its loudspeaker: until then it says 0 for the delay, and a light would run early by all
  of it.
- `IoTime::device_ns`: when a call's first frame is played or was captured, on the host's clock, where the device or its
  driver says. `aethergate-cpal` hands over the driver's queue, which it dropped before; `aethergate-coreaudio` and
  `aethergate-wasapi` the device's own time. `None` elsewhere. `host_ns` and `Granted::capture_time` are unchanged.
- `aethergate-cpal`: a recording that lost sound says how much. After an overrun the next call's `IoTime::lost_frames` is the
  time that is missing, marked `LOST_ESTIMATED`, `device_frame` moves on by it, and `Counters::input_discontinuities` counts
  it. Before, only `DISCONTINUITY` was set and the frame counter went on as if nothing were missing.
- `aethergate-ios`: `Counters::starved` counts the times the device's clock went on past the frames it was given. It was
  always 0 before.
- Fixed: a panic in `process` was counted before the stream was marked poisoned, so a reader that saw
  `Counters::panics` rise could still read `Stream::is_poisoned() == false` for a moment. The flag is now set and the
  rest of the block zeroed before the panic is counted.
- `OpenRequest::on_change`: `OnChange::Stop` (the default, unchanged) or `OnChange::Recreate`, where a broken grant on
  a device that can still be reached (a new rate, period or channel count, a reset request, a lost default device)
  opens the stream again behind the same `Stream` and `Process`: `prepare` runs again with the new grant,
  `Event::Regranted` carries it and its cause, `Stream::grant` reads it, and `Granted::generation` counts it. The first
  call after carries `CLOCK_RESET | DISCONTINUITY`. A lost default device holds the stream (`AfterLoss::Hold`, no
  `process` call until `Stream::release_hold`) or plays on (`AfterLoss::Continue`). A refused open, a lost device chosen
  by id or a `prepare` that panics ends the stream with the original event. A change during a recreate opens once more
  for the latest state, at most `runner::MAX_RECREATE_OPENS` opens. The sequence is `runner::recreate_or_break`, the same
  for every backend, over its `runner::Reopen` steps; counters `regrants` and `recreates_coalesced`. The fake host
  recreates; the OS backends are wired one by one.
- A `Recreate` stream opened on `DeviceChoice::Default` follows the system default when it moves while the old device
  is still there: it is opened on the new default and plays on, never held. A stream on a device chosen by id, a
  stream of the other direction and every `Stop` stream are not touched. A backend reports `Event::DefaultChanged` to
  `runner::recreate_or_break` and answers `runner::Reopen::standing` (`runner::Standing`: the stream's device is the
  default, is still there, or went away). Several notices of one move make one recreate. A notice that arrives before
  the loss of the device that caused it is read as that loss, so `AfterLoss::Hold` holds whichever notice the OS posts
  first.
- `aethergate-ios`: the recreate wiring, in `aethergate_ios::recreate`. `action_for` reads an `AVAudioSession` notice
  for a stream: a route whose device went away, or a media services reset, is `Event::Lost`; any other route change is
  an `Event::Changed` when the rate, channel count or IO buffer differs from the grant, and nothing when they are the
  same; an interruption pauses and resumes the same unit and is never a recreate. `recreate::open` runs a stream over a
  `RemoteIo` (the `AudioUnit` and session calls a binding supplies), with `Notices::post` for the binding's
  notification observers, which never blocks the thread a notice arrives on. A change that arrives during an
  interruption waits for the resume. Each start of a unit gets its own `Render`, so a late call from a unit that was
  stopped, replaced or closed is given silence and counted (`Opened::stale_calls`).
- `aethergate-ios` plays: `IosHost::open` opens a `RemoteIO` output unit under an `AVAudioSession` in the playback
  category, and every stream runs through `recreate::open`. Output only, stereo, at the session's own rate: a unit
  that would resample is refused before a callback is admitted. The callback takes no lock and allocates nothing; a
  close waits for the callbacks inside. The session's interruption, route change and media services reset
  notifications reach every open stream; `Stream::resume` (Play) also ends an interruption the OS left standing, and
  a start after a pause or an interruption carries no clock flag. `Host::watch`, input and choosing the buffer size
  are not there yet; off iOS every open is refused. Two probes build an app around it (`probes/ios-output` runs
  `contract::all`; `probes/ios-lifecycle` runs pause, resume and another app taking the session). Run in the iOS
  simulator only (iPhone 16, iOS 18.2, on 2026-12-22), never on a device.
- `aethergate-coreaudio`: the example `silent_check` runs `contract::all`, two seconds of callback cadence, pause and
  resume, close and 20 open and close cycles on the real default output and writes only zeros, so nothing is heard.
- `runner::RunnerControl::defer` is public, so a backend's notification thread can hand a change to a recreate that is
  already running without blocking.
- `aethergate-cpal` recreates: an `OnChange::Recreate` stream whose device is still listed after cpal ended its
  stream (a rate or format change) is opened again on it, and one on the system default follows the default when it
  moves or its device is lost, by `runner::recreate_or_break`. The device is stopped, looked up, negotiated and opened
  again on the stream's control thread; the audio callback takes the stream's runner on its first call and does
  nothing new after. A stream cpal ended while its device is still listed now ends an `OnChange::Stop` stream with
  `Event::ResetRequest` (it was `Event::Lost`). A custom cpal host whose streams are to be recreated is given through
  `CpalHost::from_factory`.
- `aethergate-cpal`: an `OnChange::Recreate` stream on the system default follows the default when it moves, which
  it also looks at every 500 ms. The default is still opened through cpal's default-device handle, which on Windows
  keeps the stream playing through a change of the device's format (a stream opened by id ends there). On Windows a
  default move ends a stream on the handle: an `OnChange::Stop` stream now ends with `Event::ResetRequest` (it was
  `Event::Lost`; its device is still there). A limit on macOS: the system itself moves an output on the handle to the
  new default, so an `OnChange::Stop` stream plays on there, and one that is to be held can be heard until the next look.
- `aethergate-wasapi` recreates: an `OnChange::Recreate` input whose client was invalidated while its endpoint is
  still listed (a format change) is opened again on it, and one on the system default follows the default when it
  moves or its endpoint is lost. The capture thread does it itself, outside the capture loop, which gains two flag
  reads per wake. A stream held after a lost default is open on the new default and not started: no microphone is
  captured until `Stream::release_hold`. An invalidated client on an endpoint still listed now ends an
  `OnChange::Stop` stream with `Event::ResetRequest` (it was `Event::Lost`).
- `contract::Bench` and `contract::all_scripted`: two checks no real device can be asked for, run on a backend's scripted
  device. A stream that ends with its device still listed asks for a reset and one whose device is gone is lost; a stream
  held after a lost default is not called, and a held input's new device is not started, until the hold is released.
- `RoleReport::Pending` and `Change::Role`: a grant reported before its thread's first call says `Pending`, never a
  guess (every `Event::Regranted` of the cpal and WASAPI backends, and a cpal open whose first call is late). When the
  first call has settled the thread's class, `Stream::grant` reads it and one `Event::Changed` with `Change::Role` announces it
  (`runner::RunnerControl::settle_role`).
- `DeviceInfo::default_for`: the directions a device is the host's default for (CoreAudio and the fake host), so a
  duplex device that is the default output beside another default input is told apart without opening anything.
- `DeviceSettings::shared_cycle` and `DeviceSettings::server_mediated`, read without opening (CoreAudio and WASAPI), so
  an input can be probed with `Host::current` and never started. WASAPI says `shared_cycle: Some(false)` (a shared-mode
  capture client runs on its own period) and `server_mediated: Some(true)`, in its current settings and its grant.
- Input facts: `LatencyReport::input_safety_frames`, and `input_device_frames` no longer includes the safety offset (as
  for output); `Granted::capture_time`, true where an input call's `IoTime::host_ns` is the device's own capture time
  (CoreAudio); `DeviceSettings` carries the latency report and clock domain, read without opening (CoreAudio); and
  CoreAudio names input channels as the device does. `Granted::shared_cycle`: `Some(true)` where an input and an output
  on one device run in its one IO cycle (CoreAudio).
- `Stream::ended_by`: the event that broke a stream's grant (a lost or changed device), recorded before the stream
  stops, so an app that finds the stream stopped reads the cause at once, even if the event itself was dropped.
- `OpenError::RateNotSet`: an open that may configure the device could not write its sample rate (CoreAudio), so an app
  can tell that from a rate the device did not take (`Unsupported`) or another failure.
- `aethergate-coreaudio`'s `simulator` feature, off by default and for tests only: `SimulatedCoreAudio` scripts devices
  in CoreAudio's terms (stream layouts, rates, block, terminal and data source codes, hog mode, another process's IO,
  unplugging, overloads, failing calls), and `CoreAudioHost::simulated` puts a real `CoreAudioHost` over them, on any
  platform. An app's tests then run this crate's own stream code without hardware. The crate's own tests use it too.
- `aethergate-wasapi`: input on Windows, shared and event-driven, on the stream's own thread. Lost frames come from the device's
  own position, and are marked as estimated when Windows flags the timestamps; an endpoint that disappears, fails or stops
  delivering stops the stream with `Event::Lost`. An input opens only when the privacy settings let the app use the
  microphone (`WasapiHost::microphone_access` reads them and asks nothing).
- `DeviceInfo::terminal` (a speaker, headphones, line, digital, a microphone) and `DeviceInfo::in_use_elsewhere` (another process
  runs audio on the device; it never says which), `Want::AtMost` (the device's own value up to a limit), and
  `Host::channel_names`. Backends that cannot tell say `Unknown` or `None`.
- While a Mac device plays, its inputs are switched off.
- Input on macOS: opened only when the user has allowed the microphone, with the device's own count of lost frames, its capture
  time and its clock domain. `Counters::input_silent_frames` shows when no sound is arriving.
- `Stream::pause` and `Stream::resume`, for backends that can stop the device between sounds.
- `Host::current`: a device's rate, period and channels, without opening it.
- `LatencyReport` has `output_safety_frames`, and `output_device_frames` no longer includes the safety offset.
- `aethergate` depends on `runecraft-core` alone, the part of Runecraft that needs no operating system.
- `aethergate-coreaudio` loads CoreAudio the first time a device is asked for.

## 0.1.0

- `aethergate`: the portable device interface, the shared callback runner, the simulated and offline devices, and the contract checks.
- `aethergate-coreaudio`: output streams on macOS.
