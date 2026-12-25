// Tests for engine.js and engine-worklet.js, with stand-ins for the browser. Run:
// node --test crates/aethergate-web/js/engine.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";

import { Engine, HeardClock, openEngine } from "./engine.js";

// --- The worklet, on a scope and an engine made here. The engine's sample n is n, and a step begins every 300 frames.

let posted;
globalThis.sampleRate = 48000;
globalThis.currentFrame = 0;
globalThis.AudioWorkletProcessor = class {
  port = { postMessage: (message) => posted.push(message) };
};
const { EngineProcessor } = await import("./engine-worklet.js");

const EMPTY = new WebAssembly.Module(Uint8Array.of(0, 0x61, 0x73, 0x6d, 1, 0, 0, 0));

function exportsOf(length) {
  const engine = {
    memory: new WebAssembly.Memory({ initial: 1 }),
    now: 0,
    announced: -1,
    at: 0,
    start: () => 1,
    output: (channel) => (channel < 2 ? 1024 * (channel + 1) : 0),
    times: [],
    render(frames, ms) {
      engine.times.push(ms);
      for (const [channel, sign] of [[0, 1], [1, -1]]) {
        const out = new Float32Array(engine.memory.buffer, engine.output(channel), 128);
        for (let i = 0; i < frames; i++) out[i] = sign * (engine.now + i);
      }
      engine.now += frames;
    },
    next_step() {
      if ((engine.announced + 1) * length >= engine.now + 400) return 0;
      engine.announced += 1;
      engine.at = engine.announced * length;
      return 1;
    },
    step: () => engine.announced,
    step_frame: () => engine.at,
  };
  return engine;
}

class Player extends EngineProcessor {
  take(engine, { back, grow }) {
    if (grow) engine.memory.grow(1); // the old views are now empty
    if (back) [engine.announced, engine.at] = [0, engine.now];
    return !!(back || grow);
  }
}

function processor(engine, Kind = Player) {
  posted = [];
  const real = WebAssembly.Instance;
  WebAssembly.Instance = class { exports = engine; };
  try {
    return new Kind({ outputChannelCount: [2], processorOptions: { wasm: EMPTY } });
  } finally {
    WebAssembly.Instance = real;
  }
}

function play(worklet, quantum) {
  const output = [new Float32Array(quantum), new Float32Array(quantum)];
  assert.equal(worklet.process([], [output]), true);
  globalThis.currentFrame += quantum;
  return output;
}

test("the worklet plays every frame once, whatever the quantum, and after the memory has grown", () => {
  globalThis.currentFrame = 0;
  const engine = exportsOf(300);
  const worklet = processor(engine);
  let frame = 0;
  for (const quantum of [128, 64, 256, 200, 128]) {
    if (quantum === 200) worklet.port.onmessage({ data: { grow: true } });
    const [left, right] = play(worklet, quantum);
    for (let i = 0; i < quantum; i++, frame++) {
      assert.equal(left[i], frame);
      assert.equal(right[i], frame === 0 ? -0 : -frame);
    }
  }
});

test("the engine gets the time of the browser's call, the same for all its blocks", () => {
  const engine = exportsOf(300);
  const worklet = processor(engine);
  const before = Date.now();
  play(worklet, 256);
  assert.equal(engine.times.length, 2);
  assert.equal(engine.times[0], engine.times[1]);
  assert.ok(engine.times[0] >= before && engine.times[0] <= Date.now());
});

test("steps come once, in the context's frames, and are taken back after a change", () => {
  globalThis.currentFrame = 5000; // the node was connected late
  const worklet = processor(exportsOf(300));
  play(worklet, 128);
  assert.deepEqual(posted, [
    { type: "ready" },
    { type: "step", step: 0, frame: 5000 },
    { type: "step", step: 1, frame: 5300 },
  ]);
  posted = [];
  worklet.port.onmessage({ data: { grow: true } });
  assert.deepEqual(posted, [], "a message that changes no step takes none back");
  worklet.port.onmessage({ data: { back: true } });
  assert.deepEqual(posted, [{ type: "back", frame: 5128 }]);
  posted = [];
  worklet.port.onmessage({ data: { wrong: 1 } });
  assert.deepEqual(posted, [{ type: "refused", message: { wrong: 1 } }]);
});

test("an engine without steps needs no step functions", () => {
  const { next_step, step, step_frame, ...engine } = exportsOf(300);
  play(processor(engine), 128);
  assert.deepEqual(posted, [{ type: "ready" }]);
});

// --- The page's half.

const node = () => ({ port: { postMessage() {} } });

test("the clock follows the loudspeaker and not the context", () => {
  let now = 1000;
  const context = { sampleRate: 48000, currentTime: 1, outputLatency: 0.2 };
  const clock = new HeardClock(context, () => now);
  assert.equal(Math.round(clock.frame()), 48000 * 0.8);
  // One reading jumps ahead by 10 ms: the light does not.
  now += 16;
  context.currentTime = 1.026;
  assert.equal(Math.round(clock.frame()), 48000 * 0.816);
  // A browser that says less than its own latency is not believed.
  context.getOutputTimestamp = () => ({ contextTime: 1.1, performanceTime: now });
  assert.equal(Math.round(clock.frame()), 48000 * 0.816);
  // The sound moved to a loudspeaker with no delay: half a second later the clock is right again.
  now += 600;
  context.currentTime = 1.616;
  context.outputLatency = 0;
  context.getOutputTimestamp = undefined;
  assert.equal(Math.round(clock.frame()), 48000 * 1.616);
});

test("nothing is heard before the browser knows its loudspeaker, unless it never does", () => {
  let now = 1000;
  // As a browser shows it for the first pictures: the context counts, and all the rest is still 0.
  let said = { contextTime: 0, performanceTime: 0 };
  const context = { sampleRate: 48000, currentTime: 0.05, outputLatency: 0, baseLatency: 0, getOutputTimestamp: () => said };
  const engine = new Engine(node(), new HeardClock(context, () => now));
  engine.node.port.onmessage({ data: { type: "step", step: 0, frame: 0 } });
  assert.equal(engine.clock.frame(), -1);
  assert.equal(engine.heard(), undefined);
  // The first sound comes out of a wireless headphone, a quarter of a second after it was made.
  now += 250;
  context.currentTime = 0.3;
  context.outputLatency = 0.25;
  said = { contextTime: 0.05, performanceTime: now };
  assert.equal(Math.round(engine.clock.frame()), 48000 * 0.05);
  assert.equal(engine.heard().step, 0);
  // A browser that goes on saying 0 is reckoned with after three seconds.
  said = { contextTime: 0, performanceTime: 0 };
  context.currentTime = 4;
  assert.equal(Math.round(new HeardClock(context, () => now).frame()), 48000 * 3.75);
});

test("a step is heard when the clock reaches it, the last one if several passed", () => {
  const clock = { at: 0, frame() { return this.at; } };
  const seen = [];
  const engine = new Engine(node(), clock, { onmessage: (message) => seen.push(message) });
  const tell = (data) => engine.node.port.onmessage({ data });
  for (const step of [0, 1, 2, 3]) tell({ type: "step", step, frame: step * 100 });
  assert.equal(engine.heard().step, 0);
  assert.equal(engine.heard(), undefined);
  clock.at = 250;
  assert.equal(engine.heard().step, 2);
  tell({ type: "back", frame: 260 });
  tell({ type: "step", step: 9, frame: 270 });
  clock.at = 400;
  assert.equal(engine.heard().step, 9);
  tell({ type: "refused", message: 5 });
  assert.deepEqual(seen, [{ type: "refused", message: 5 }]);
});

test("an offline rendering stands at its first frame until every engine is there", async () => {
  const nodes = [];
  globalThis.AudioWorkletNode = class { constructor() { nodes.push(Object.assign(this, node())); } };
  globalThis.OfflineAudioContext = class {
    audioWorklet = { addModule: async () => {} };
    resumed = false;
    suspend(at) {
      assert.equal(at, 0);
      assert.ok(!this.held, "a browser refuses a second stop on the same frame");
      this.held = true;
      return new Promise((begin) => { this.startRendering = begin; });
    }
    resume() { this.resumed = true; }
  };
  const settle = () => new Promise((done) => setTimeout(done, 5));
  const context = new OfflineAudioContext();
  await openEngine(context, { worklet: "w.js", wasm: EMPTY });
  await openEngine(context, { worklet: "w.js", wasm: EMPTY });
  context.startRendering();
  nodes[0].port.onmessage({ data: { type: "ready" } });
  await settle();
  assert.equal(context.resumed, false);
  nodes[1].onprocessorerror(); // one that cannot start does not hold up the rest
  await settle();
  assert.equal(context.resumed, true);
});
