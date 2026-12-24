// Worker for render-ring.test.mjs: renders a constant level into a ring, after blocking for `busyMs` (a stand-in
// for loading a preset).
import { parentPort, workerData } from "node:worker_threads";
import { AudioRing, RingRenderer } from "./render-ring.js";

const { sab, level, busyMs } = workerData;
const until = Date.now() + busyMs;
while (Date.now() < until) {
  // Busy, as a synchronous preset load would be.
}
const ring = new AudioRing(sab);
const renderer = new RingRenderer({
  ring,
  blockFrames: 32,
  targetFrames: 1024,
  render: (l, r, n) => {
    l.fill(level, 0, n);
    r.fill(level, 0, n);
  },
});
renderer.fill();
parentPort.postMessage("ready");
renderer.run();
