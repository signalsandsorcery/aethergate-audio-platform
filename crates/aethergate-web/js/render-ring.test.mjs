// Tests for render-ring.js. Run: node --test crates/aethergate-web/js/render-ring.test.mjs
import { test } from "node:test";
import assert from "node:assert/strict";
import { Worker } from "node:worker_threads";
import { fileURLToPath } from "node:url";

import {
  ASAP,
  AudioRing,
  EventRing,
  RingCrossfader,
  RingRenderer,
  createAudioRingBuffer,
  createEventRingBuffer,
} from "./render-ring.js";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

test("a ring carries frames across its wrap point, all or none per write", () => {
  const ring = new AudioRing(createAudioRingBuffer(8));
  const outL = new Float32Array(3);
  const outR = new Float32Array(3);
  for (let round = 0; round < 10; round++) {
    const l = Float32Array.of(round, round + 0.25, round + 0.5);
    const r = Float32Array.of(-round, -round - 0.25, -round - 0.5);
    assert.equal(ring.write(l, r, 3), 3);
    assert.ok(ring.readInto(outL, outR, 3));
    assert.deepEqual([...outL], [...l]);
    assert.deepEqual([...outR], [...r]);
  }
  assert.equal(ring.write(new Float32Array(9), new Float32Array(9), 9), 0, "more than the capacity is refused");
  assert.equal(ring.available(), 0);
  assert.equal(ring.readInto(outL, outR, 3), false);
  assert.equal(ring.underruns(), 1);
  assert.throws(() => createAudioRingBuffer(100), RangeError);
});

test("a ring's counters survive u32 wrap-around", () => {
  const ring = new AudioRing(createAudioRingBuffer(16));
  ring.header[0] = -5; // 0xFFFFFFFB written
  ring.header[1] = -5;
  const one = new Float32Array(4).fill(1);
  assert.equal(ring.write(one, one, 4), 4);
  assert.equal(ring.write(one, one, 4), 4);
  assert.equal(ring.available(), 8);
  const out = new Float32Array(8);
  assert.ok(ring.readInto(out, out, 8));
  assert.equal(ring.available(), 0);
});

test("readInto can mix with a gain", () => {
  const ring = new AudioRing(createAudioRingBuffer(4));
  ring.write(Float32Array.of(1, 1), Float32Array.of(2, 2), 2);
  const l = Float32Array.of(0.5, 0.5);
  const r = Float32Array.of(0, 0);
  ring.readInto(l, r, 2, 0, 0.5, true);
  assert.deepEqual([...l], [1, 1]);
  assert.deepEqual([...r], [1, 1]);
});

test("events are delivered in order once due; ASAP ones at once", () => {
  const ev = new EventRing(createEventRingBuffer(4));
  assert.equal(ev.capacity, 4);
  assert.ok(ev.push(100, 0x90, 60, 100));
  assert.ok(ev.push(ASAP, 0x80, 60, 0));
  assert.ok(ev.push(300, 0x90, 64, 90));
  assert.ok(ev.push(400, 0x90, 67, 90));
  assert.equal(ev.push(500, 0x90, 1, 1), false, "full");
  const got = [];
  ev.drainDue(64, (s, d1, d2) => got.push([s, d1, d2]));
  assert.deepEqual(got, []);
  ev.drainDue(128, (s, d1, d2) => got.push([s, d1, d2]));
  assert.deepEqual(got, [
    [0x90, 60, 100],
    [0x80, 60, 0],
  ]);
  ev.drainDue(1000, (s, d1) => got.push([s, d1]));
  assert.equal(got.length, 4);
  assert.equal(ev.size(), 0);
});

test("the renderer fills to its target and applies events at the block they fall in", () => {
  const ring = new AudioRing(createAudioRingBuffer(256));
  const events = new EventRing(createEventRingBuffer(16));
  let level = 0;
  const r = new RingRenderer({
    ring,
    events,
    blockFrames: 32,
    targetFrames: 128,
    render: (l, rr, n) => {
      l.fill(level, 0, n);
      rr.fill(-level, 0, n);
    },
    event: (status, d1) => {
      if (status === 0x90) level = d1;
    },
  });
  events.push(70, 0x90, 5, 1); // falls in the third block (64..96)
  assert.equal(r.fill(), 4);
  assert.equal(ring.available(), 128);
  assert.equal(r.fill(), 0, "already at the target");
  const l = new Float32Array(128);
  const rr = new Float32Array(128);
  ring.readInto(l, rr, 128);
  assert.equal(l[63], 0);
  assert.equal(l[64], 5);
  assert.equal(rr[127], -5);
});

function ringOf(level, frames) {
  const ring = new AudioRing(createAudioRingBuffer(1024));
  const buf = new Float32Array(frames).fill(level);
  ring.write(buf, buf, frames);
  return ring;
}

test("the crossfader switches with an equal-power fade and retires the old source", () => {
  const xf = new RingCrossfader({ fadeFrames: 128 });
  const a = ringOf(1, 1024);
  xf.switchTo(a, "a");
  const l = new Float32Array(128);
  const r = new Float32Array(128);
  xf.render(l, r);
  assert.ok(l.every((v) => v === 1));
  const b = ringOf(1, 1024);
  xf.switchTo(b, "b");
  xf.render(l, r);
  // Two equal, correlated signals: cos + sin peaks at sqrt(2) mid-fade and is continuous at both ends.
  assert.ok(Math.abs(l[0] - 1) < 0.02);
  assert.ok(Math.max(...l) < Math.SQRT2 + 1e-6);
  assert.deepEqual(xf.takeRetired(), ["a"]);
  xf.render(l, r);
  assert.ok(l.every((v) => v === 1));
  assert.equal(xf.takeRetired().length, 0);
});

test("a switch waits until the new source is filled", () => {
  const xf = new RingCrossfader({ fadeFrames: 128, minStartFrames: 256 });
  const a = ringOf(1, 1024);
  xf.switchTo(a, "a");
  const l = new Float32Array(128);
  const r = new Float32Array(128);
  xf.render(l, r);
  const b = ringOf(0.5, 128); // not yet at minStart
  xf.switchTo(b, "b");
  xf.render(l, r);
  assert.ok(l.every((v) => v === 1), "still only a");
  const more = new Float32Array(256).fill(0.5);
  b.write(more, more, 256);
  xf.render(l, r);
  assert.deepEqual(xf.takeRetired(), ["a"]);
  xf.render(l, r);
  assert.ok(l.every((v) => v === 0.5));
});

test("a Worker busy for 150 ms on a new source does not starve the source being heard", async () => {
  const here = (f) => fileURLToPath(new URL(f, import.meta.url));
  const spawn = (level, busyMs) => {
    const sab = createAudioRingBuffer(4096);
    const w = new Worker(here("./render-ring.test-worker.mjs"), { workerData: { sab, level, busyMs } });
    const ready = new Promise((res) => w.once("message", res));
    return { sab, ring: new AudioRing(sab), w, ready };
  };
  const a = spawn(0.25, 0);
  await a.ready;
  const reader = new Worker(here("./render-ring.test-reader.mjs"), { workerData: { sabA: a.sab, quanta: 300 } });
  const done = new Promise((res) => reader.once("message", res));
  await sleep(50);
  const b = spawn(0.75, 150); // its "preset load" blocks its own Worker for 150 ms
  await b.ready; // filled to its target: hand it to the audio thread
  reader.postMessage(b.sab);
  const { heard, underrunsA, maxLateMs } = await done;
  b.ring.close();
  await Promise.all([a.w.terminate(), b.w.terminate(), reader.terminate()]);
  assert.equal(underrunsA, 0, `the heard source ran dry while the other Worker was busy (reader late by ${maxLateMs} ms)`);
  assert.equal(b.ring.underruns(), 0);
  assert.ok(heard.slice(-10).every((v) => Math.abs(v - 0.75) < 1e-6), "b is heard at the end");
  assert.ok(heard.slice(0, 10).every((v) => Math.abs(v - 0.25) < 1e-6), "a is heard first");
});
