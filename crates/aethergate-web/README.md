# aethergate-web

Browser audio for [Aethergate](../../README.md): an AudioWorklet callback adapter (`src/`), and JavaScript for
the audio thread (`js/`). No bundler is needed.

## `js/engine-worklet.js` and `js/engine.js`: an engine in the worklet, and what is heard

For an engine that renders in time inside the worklet. You write the engine and one function that gives it the page's
messages; this is the rest:

| Piece | Side | What it does |
|---|---|---|
| `EngineProcessor` | worklet | Runs a WebAssembly engine, whatever the browser's quantum and also after its memory has grown. Posts one message for each step, not for each block. |
| `StepAnnouncer` (Rust) | engine | Finds the frame each step begins on, a little ahead of the audio. A step is whatever the page follows: a beat, a note. After a change it announces again what may be wrong. |
| `openEngine` | page | Loads the worklet and hands it the engine and its first messages. An offline rendering waits until the engine is there; without that, its first blocks can be silent. |
| `Engine.heard()` | page | The step at the loudspeaker now. |
| `HeardClock` | page | The frame at the loudspeaker now. A context renders ahead of it, by up to a third of a second with some wireless headphones. |

```js
// worklet.js
import { EngineProcessor } from './engine-worklet.js';
registerProcessor('engine', class extends EngineProcessor {
  take(engine, { tempo }) { return engine.tempo(tempo); }
});

// the page, inside a press: browsers want a person to start sound
const context = new AudioContext();
const engine = await openEngine(context, { worklet: 'worklet.js', wasm, first: [{ tempo: 120 }] });
engine.node.connect(context.destination);
```

- **Example.** [`examples/metronome`](examples/metronome): the engine, its worklet and its page. The top of `lib.rs` says how
  to build and open it. `js/engine-worklet.js` lists the functions an engine exports.
- **Late calls.** The worklet gives `render` the time of each call. An engine that hands it to `WebRunner::render_quantum_at`
  has late calls counted in `Counters::late`. A late call is one that comes more than two of the device's periods after the
  one before. The number says how often calls came late, not how many gaps were heard: after one hold WebKit makes up the
  calls in a burst and then rests, which counts a second time.
- **The period is found from the calls.** Measured on macOS at 48 kHz: 256 frames in Chrome 159, 1,024 with the latency hint
  `playback`, and 128 in WebKit 26 with either. Each is the context's `baseLatency` times its rate. No call was late in 20
  seconds.
- **No special headers.** It needs neither a `SharedArrayBuffer` nor a cross-origin isolated page, only `https` or
  `localhost`.
- **One file.** `ENGINE_WORKLET_JS` and `ENGINE_JS` are the two files as text, for a build that writes a page as one file.
- **Tested.** `cargo test -p aethergate-web --test worklet_allocations` plays a minute of the example under an allocator
  that counts: 0. `node --test crates/aethergate-web/js/engine.test.mjs` tests the scripts with stand-ins for the browser.
  The example has been checked in Chrome 159 and WebKit 26, not on a phone and not in Firefox.

## `js/render-ring.js`: render on a Worker, play in the worklet

Some work takes much longer than a 128-frame quantum (2.67 ms at 48 kHz). Examples are loading an instrument
preset (6–170 ms for Surge XT) and building a large graph. Doing it on the audio thread causes a dropout.
`render-ring.js` moves the rendering onto a Worker, and the worklet only copies samples:

| Piece | Side | What it does |
|---|---|---|
| `AudioRing` | both | Lock-free stereo ring over a `SharedArrayBuffer`, with one writer and one reader. Counts underruns. |
| `EventRing` | both | Lock-free queue of timed 3-byte messages (MIDI 1.0) going to the Worker. |
| `RingRenderer` | Worker | Keeps a ring filled `targetFrames` ahead by calling your `render(left, right, frames)`. It hands due events to your `event()` before each block, and waits with `Atomics.waitAsync`, so the Worker keeps handling messages. |
| `RingCrossfader` | worklet | Plays one ring. It switches to another with an equal-power fade once the new ring is filled, and reports which sources it stopped playing. Allocates nothing per quantum. |

It does not depend on any engine. A glitch-free preset change works like this: a new Worker loads the preset and
fills its own ring, then the worklet fades to that ring. The old Worker keeps playing until the fade ends.

- **Requirements.** The page must be cross-origin isolated (`Cross-Origin-Opener-Policy: same-origin` and
  `Cross-Origin-Embedder-Policy: require-corp`).
- **Latency.** Latency equals the ring target; 512 frames is about 11 ms at 48 kHz.
- **In a worklet.** A worklet cannot use dynamic `import()`, so load the module with
  `audioWorklet.addModule(url)` and use `globalThis.aethergate.ring`.
- **Tested.** `node --test crates/aethergate-web/js/render-ring.test.mjs` runs a real `worker_threads` test: one Worker blocks for 150 ms
  and the ring being heard must not run dry. Grimoire's web instrument host uses this module for Surge XT;
  it has been checked in Chrome.

## A microphone: `WebRunner::with_input`

A browser gives a worklet what comes in and asks for what goes out in the same call. So a runner made with
`WebRunner::with_input` has both, on one clock, and the process finds the frames that came in in `Io::input`.

```js
// in the worklet's process(inputs, outputs), before the engine renders a block
const [microphone] = inputs[0];              // undefined until a source is connected
if (microphone) {
  heardView.set(microphone);                 // a Float32Array over planar_in_channel_mut(0)
  engine.heard(microphone.length);           // the engine calls WebRunner::input_ready
}
engine.render(128);
```

- **One quantum.** `input_ready` counts for the quantum that comes next and for no other. A quantum without it has an
  empty `Io::input`: silence that nobody recorded is not handed on as an input.
- **The page asks.** `navigator.mediaDevices.getUserMedia` asks the person, and the page connects the stream to the worklet
  node. This crate opens no microphone.
- **Latency.** The runner does not know how long the sound takes from the microphone to the callback or from the callback
  to the loudspeaker. The page can read what the browser says and tell the engine: `AudioContext.outputLatency`, an
  estimate in seconds, and the `latency` of the microphone track's `getSettings()`, a target in seconds
  ([MDN](https://developer.mozilla.org/en-US/docs/Web/API/AudioContext/outputLatency),
  [MDN](https://developer.mozilla.org/en-US/docs/Web/API/MediaTrackSettings/latency)). Neither is a measurement.
- **An input that is not connected** has no channels, and a block need not be 128 frames
  ([MDN](https://developer.mozilla.org/en-US/docs/Web/API/AudioWorkletProcessor/process)): take the length from the
  array.
- **Not in `js/engine-worklet.js` yet.** The worklet that comes with this crate gives its engine no input. The lines
  above are what a worklet of your own adds.
- **Tested.** With a made-up input natively: what comes in is what the process gets, to the bit, and a minute of quanta
  with an input allocates nothing. Not with a real microphone, and not in a browser.

