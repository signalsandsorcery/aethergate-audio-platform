// Reader for render-ring.test.mjs: stands in for the audio thread. Reads one 128-frame quantum per
// 128/48000 s through a RingCrossfader, on its own thread as a worklet would be; switches to a ring the main
// thread sends once it is filled.
import { parentPort, workerData } from "node:worker_threads";
import { AudioRing, RingCrossfader } from "./render-ring.js";

const { sabA, quanta } = workerData;
const a = new AudioRing(sabA);
const xf = new RingCrossfader({ fadeFrames: 128, minStartFrames: 512 });
xf.switchTo(a, "a");
let pendingB = null;
parentPort.on("message", (sab) => {
  pendingB = new AudioRing(sab);
});
const l = new Float32Array(128);
const r = new Float32Array(128);
const quantumMs = (128 / 48000) * 1000;
const heard = [];
const start = performance.now();
let late = 0;
for (let q = 0; q < quanta; q++) {
  while (performance.now() - start < q * quantumMs) await new Promise((res) => setImmediate(res));
  late = Math.max(late, performance.now() - start - q * quantumMs);
  if (pendingB) {
    xf.switchTo(pendingB, "b");
    pendingB = null;
  }
  xf.render(l, r);
  heard.push(l[64]);
  for (const id of xf.takeRetired()) if (id === "a") a.close();
}
parentPort.postMessage({ heard, underrunsA: a.underruns(), maxLateMs: late });
