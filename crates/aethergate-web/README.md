# aethergate-web

Browser audio for [Aethergate](../../README.md): an AudioWorklet callback adapter (`src/`), and JavaScript for
the audio thread (`js/`). No bundler is needed.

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
