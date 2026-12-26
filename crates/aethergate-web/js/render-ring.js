// Aethergate render rings (MIT): move audio rendered on a Worker into an AudioWorklet without locks or
// allocation on the audio thread, and switch between two sources with a crossfade.
//
// A Worker renders ahead into an AudioRing (a SharedArrayBuffer; needs a cross-origin-isolated page, i.e.
// COOP: same-origin and COEP: require-corp). The worklet reads one quantum at a time. Work that takes far longer
// than a quantum (loading a preset, building an instrument) happens on the Worker, so the audio thread never
// waits for it. Events reach the Worker through an EventRing.
//
// Engine-agnostic: the Worker side takes any `render(left, right, frames)` function. Usable as an ES module from
// a page or a Worker; inside an AudioWorklet (no dynamic import) load it with audioWorklet.addModule() and find
// it at globalThis.aethergate.ring.

const WRITE = 0; // frames written, wrapping u32
const READ = 1; // frames read, wrapping u32
const STATE = 2; // RING_OPEN or RING_CLOSED
const UNDERRUNS = 3; // quanta the reader found short
const WAITERS = 4; // writers waiting in waitForSpace()
const HEADER_INTS = 5;

/** Bytes before the samples in an AudioRing buffer. */
export const RING_HEADER_BYTES = HEADER_INTS * 4;
export const RING_OPEN = 0;
export const RING_CLOSED = 1;

const isPowerOfTwo = (n) => Number.isInteger(n) && n > 0 && (n & (n - 1)) === 0;

/** A SharedArrayBuffer for an AudioRing of `capacityFrames` stereo frames (a power of two). */
export function createAudioRingBuffer(capacityFrames) {
  if (!isPowerOfTwo(capacityFrames)) throw new RangeError(`ring capacity ${capacityFrames} is not a power of two`);
  return new SharedArrayBuffer(RING_HEADER_BYTES + capacityFrames * 2 * 4);
}

/**
 * A single-producer single-consumer stereo ring over a SharedArrayBuffer: planar left then right. One side
 * writes, the other reads; both may construct their own AudioRing over the same buffer.
 */
export class AudioRing {
  constructor(sab) {
    const frames = (sab.byteLength - RING_HEADER_BYTES) / 8;
    if (!isPowerOfTwo(frames)) throw new RangeError("not an AudioRing buffer");
    this.sab = sab;
    this.capacity = frames;
    this.mask = frames - 1;
    this.header = new Int32Array(sab, 0, HEADER_INTS);
    this.left = new Float32Array(sab, RING_HEADER_BYTES, frames);
    this.right = new Float32Array(sab, RING_HEADER_BYTES + frames * 4, frames);
  }

  /** Frames written and not yet read. */
  available() {
    return (Atomics.load(this.header, WRITE) - Atomics.load(this.header, READ)) >>> 0;
  }

  /** Frames the writer may add. */
  space() {
    return this.capacity - this.available();
  }

  /** Total frames written (wrapping u32): the writer's position on the reader's timeline. */
  written() {
    return Atomics.load(this.header, WRITE) >>> 0;
  }

  /** Total frames read (wrapping u32). */
  read() {
    return Atomics.load(this.header, READ) >>> 0;
  }

  underruns() {
    return Atomics.load(this.header, UNDERRUNS);
  }

  closed() {
    return Atomics.load(this.header, STATE) === RING_CLOSED;
  }

  close() {
    Atomics.store(this.header, STATE, RING_CLOSED);
    Atomics.notify(this.header, READ);
  }

  /** Writer: appends `frames` from `left`/`right` (from `offset`). Returns frames written (all or none). */
  write(left, right, frames, offset = 0) {
    if (frames > this.space()) return 0;
    const w = Atomics.load(this.header, WRITE) >>> 0;
    for (let i = 0; i < frames; i++) {
      const at = (w + i) & this.mask;
      this.left[at] = left[offset + i];
      this.right[at] = right[offset + i];
    }
    Atomics.store(this.header, WRITE, (w + frames) | 0);
    return frames;
  }

  /**
   * Reader: adds `gain` × the next `frames` into `outL`/`outR` (from `offset`), or copies them when `mix` is
   * false. Returns false, counting an underrun and leaving the output untouched, if fewer are available.
   * Wakes a Worker waiting in `waitForSpace`. Allocates nothing.
   */
  readInto(outL, outR, frames, offset = 0, gain = 1, mix = false) {
    if (this.available() < frames) {
      Atomics.add(this.header, UNDERRUNS, 1);
      return false;
    }
    const r = Atomics.load(this.header, READ) >>> 0;
    for (let i = 0; i < frames; i++) {
      const at = (r + i) & this.mask;
      if (mix) {
        outL[offset + i] += gain * this.left[at];
        outR[offset + i] += gain * this.right[at];
      } else {
        outL[offset + i] = gain * this.left[at];
        outR[offset + i] = gain * this.right[at];
      }
    }
    Atomics.store(this.header, READ, (r + frames) | 0);
    if (Atomics.load(this.header, WAITERS) > 0) {
      Atomics.notify(this.header, READ);
    }
    return true;
  }

  /** Reader: drops up to `frames` without reading them (to realign a ring that fell behind). */
  skip(frames) {
    const n = Math.min(frames, this.available());
    Atomics.store(this.header, READ, (Atomics.load(this.header, READ) + n) | 0);
    if (Atomics.load(this.header, WAITERS) > 0) {
      Atomics.notify(this.header, READ);
    }
    return n;
  }

  /**
   * Writer: resolves once the reader has moved or `timeoutMs` passed. Uses Atomics.waitAsync where it exists
   * (so the Worker keeps handling messages), raced with a timer, which also keeps a Node worker alive (a
   * pending waitAsync does not).
   */
  waitForSpace(timeoutMs) {
    if (typeof Atomics.waitAsync === "function") {
      Atomics.add(this.header, WAITERS, 1);
      const seen = Atomics.load(this.header, READ);
      let timer;
      const timeout = new Promise((resolve) => {
        timer = setTimeout(resolve, timeoutMs, "timed-out");
      });
      const res = Atomics.waitAsync(this.header, READ, seen, timeoutMs);
      if (!res.async) {
        clearTimeout(timer);
        Atomics.sub(this.header, WAITERS, 1);
        return Promise.resolve(res.value);
      }
      return Promise.race([res.value, timeout]).finally(() => {
        clearTimeout(timer);
        Atomics.sub(this.header, WAITERS, 1);
      });
    }
    return new Promise((resolve) => {
      setTimeout(resolve, timeoutMs, "timed-out");
    });
  }
}

const EV_WRITE = 0;
const EV_READ = 1;
const EV_HEADER_INTS = 2;
const EV_INTS = 4; // frame, status, data1, data2

/** A SharedArrayBuffer for an EventRing of `capacity` events (a power of two). */
export function createEventRingBuffer(capacity = 1024) {
  if (!isPowerOfTwo(capacity)) throw new RangeError(`event capacity ${capacity} is not a power of two`);
  return new SharedArrayBuffer((EV_HEADER_INTS + capacity * EV_INTS) * 4);
}

/** Frame value meaning "as soon as possible". */
export const ASAP = -1;

/**
 * A single-producer single-consumer queue of timed 3-byte messages (MIDI 1.0) over a SharedArrayBuffer. A frame
 * is a position on the reader's AudioRing timeline (AudioRing.read() of the worklet), or ASAP.
 */
export class EventRing {
  constructor(sab) {
    const capacity = sab.byteLength / 4 / EV_INTS - EV_HEADER_INTS / EV_INTS;
    this.capacity = Math.floor(capacity);
    if (!isPowerOfTwo(this.capacity)) throw new RangeError("not an EventRing buffer");
    this.mask = this.capacity - 1;
    this.sab = sab;
    this.header = new Int32Array(sab, 0, EV_HEADER_INTS);
    this.slots = new Int32Array(sab, EV_HEADER_INTS * 4, this.capacity * EV_INTS);
  }

  size() {
    return (Atomics.load(this.header, EV_WRITE) - Atomics.load(this.header, EV_READ)) >>> 0;
  }

  /** Producer: queues one message. Returns false when full. */
  push(frame, status, data1, data2) {
    if (this.size() >= this.capacity) return false;
    const w = Atomics.load(this.header, EV_WRITE) >>> 0;
    const at = (w & this.mask) * EV_INTS;
    this.slots[at] = frame;
    this.slots[at + 1] = status & 0xff;
    this.slots[at + 2] = data1 & 0x7f;
    this.slots[at + 3] = data2 & 0x7f;
    Atomics.store(this.header, EV_WRITE, (w + 1) | 0);
    return true;
  }

  /**
   * Consumer: calls `f(status, data1, data2)` for each queued message due before `untilFrame` (ASAP messages are
   * always due), in order; stops at the first one not yet due. Returns how many it delivered.
   */
  drainDue(untilFrame, f) {
    let r = Atomics.load(this.header, EV_READ) >>> 0;
    const w = Atomics.load(this.header, EV_WRITE) >>> 0;
    let n = 0;
    while (r !== w) {
      const at = (r & this.mask) * EV_INTS;
      const frame = this.slots[at];
      if (frame !== ASAP && ((frame - untilFrame) | 0) >= 0) break;
      f(this.slots[at + 1], this.slots[at + 2], this.slots[at + 3]);
      r = (r + 1) >>> 0;
      n++;
    }
    Atomics.store(this.header, EV_READ, r | 0);
    return n;
  }
}

/**
 * Worker side: keeps an AudioRing filled `targetFrames` ahead of its reader by calling
 * `render(left, right, blockFrames)`, and delivers due events to `event(status, data1, data2)` before each block.
 * Event frames are on the ring's timeline (frames written so far).
 */
export class RingRenderer {
  constructor({ ring, events = null, blockFrames, targetFrames, render, event = () => {} }) {
    if (!(targetFrames >= blockFrames && targetFrames <= ring.capacity)) {
      throw new RangeError(`target ${targetFrames} must be between the block (${blockFrames}) and the capacity`);
    }
    this.ring = ring;
    this.events = events;
    this.block = blockFrames;
    this.target = targetFrames;
    this.render = render;
    this.event = event;
    this.left = new Float32Array(blockFrames);
    this.right = new Float32Array(blockFrames);
    this.running = false;
    this.paused = false;
  }

  /** Renders blocks until the ring holds the target. Returns blocks rendered. */
  fill() {
    let blocks = 0;
    while (!this.paused && this.ring.available() + this.block <= this.target) {
      const pos = this.ring.written();
      if (this.events) this.events.drainDue((pos + this.block) | 0, this.event);
      this.render(this.left, this.right, this.block);
      this.ring.write(this.left, this.right, this.block);
      blocks++;
    }
    return blocks;
  }

  /** Fills, then waits for the reader, until stop() or the ring is closed. */
  async run() {
    this.running = true;
    while (this.running && !this.ring.closed()) {
      this.fill();
      await this.ring.waitForSpace(5);
    }
    this.running = false;
  }

  stop() {
    this.running = false;
  }
}

/**
 * Worklet side: plays one AudioRing and switches to another with an equal-power crossfade. A source that is not
 * yet filled to `minStartFrames` keeps the switch pending; a quantum the current source cannot supply is
 * silence (counted by the ring). Allocates nothing in render().
 */
export class RingCrossfader {
  constructor({ fadeFrames = 128, minStartFrames = 128, quantumFrames = 128 } = {}) {
    this.fadeFrames = fadeFrames;
    this.minStart = minStartFrames;
    this.current = null;
    this.next = null;
    this.fadePos = 0;
    this.retired = [];
    this.scratchL = new Float32Array(quantumFrames);
    this.scratchR = new Float32Array(quantumFrames);
  }

  /** Queues `ring` (an AudioRing) to take over, tagged with `id`. A pending switch it replaces is retired. */
  switchTo(ring, id) {
    if (this.next) this.retired.push(this.next.id);
    this.next = { ring, id };
    this.fadePos = 0;
  }

  /** Ids of sources that stopped being heard since the last call (empty most of the time). */
  takeRetired() {
    if (this.retired.length === 0) return EMPTY;
    const out = this.retired;
    this.retired = [];
    return out;
  }

  render(outL, outR) {
    const frames = outL.length;
    if (this.scratchL.length < frames) {
      // Only if the quantum is larger than constructed for; it is fixed after that.
      this.scratchL = new Float32Array(frames);
      this.scratchR = new Float32Array(frames);
    }
    if (this.next && !this.current) {
      if (this.next.ring.available() >= this.minStart) {
        this.current = this.next;
        this.next = null;
      }
    }
    if (!this.current || !this.current.ring.readInto(outL, outR, frames)) {
      outL.fill(0);
      outR.fill(0);
    }
    if (this.next && (this.fadePos > 0 || this.next.ring.available() >= Math.max(this.minStart, frames))) {
      const sL = this.scratchL;
      const sR = this.scratchR;
      const got = this.next.ring.readInto(sL, sR, frames);
      for (let i = 0; i < frames; i++) {
        const t = Math.min(1, (this.fadePos + i) / this.fadeFrames);
        const gOut = Math.cos((t * Math.PI) / 2);
        const gIn = got ? Math.sin((t * Math.PI) / 2) : 0;
        outL[i] = outL[i] * gOut + sL[i] * gIn;
        outR[i] = outR[i] * gOut + sR[i] * gIn;
      }
      this.fadePos += frames;
      if (this.fadePos >= this.fadeFrames) {
        if (this.current) this.retired.push(this.current.id);
        this.current = this.next;
        this.next = null;
        this.fadePos = 0;
      }
    }
  }
}

const EMPTY = Object.freeze([]);

const api = {
  RING_HEADER_BYTES,
  RING_OPEN,
  RING_CLOSED,
  ASAP,
  createAudioRingBuffer,
  createEventRingBuffer,
  AudioRing,
  EventRing,
  RingRenderer,
  RingCrossfader,
};
(globalThis.aethergate ??= {}).ring = api;
export default api;
