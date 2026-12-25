// Aethergate engine, the page's half (MIT): opens an engine that runs in an AudioWorklet (engine-worklet.js) and says what
// is heard now.
//
//   const context = new AudioContext();                         // inside a press: browsers want a person to start sound
//   const engine = await openEngine(context, { worklet: 'my-worklet.js', wasm });
//   engine.node.connect(context.destination);
//   engine.send({ tempo: 120 });                                // to take() in your worklet
//   const step = engine.heard();                                // in requestAnimationFrame: the step to show, if it changed

/** How far back HeardClock looks, in milliseconds. */
const WINDOW_MS = 500;

/**
 * The clock of what is heard. A context renders ahead of the loudspeaker, by up to a third of a second with some wireless
 * headphones, so a light that followed `context.currentTime` would run early.
 */
export class HeardClock {
  /** `now` is the page's clock in milliseconds; only a test needs to give one. */
  constructor(context, now = () => performance.now()) {
    this.context = context;
    this.now = now;
    this.readings = [];
  }

  /** The context's frame at the loudspeaker now, or -1 as long as nothing is heard. Call it once for each picture. */
  frame() {
    const now = this.now();
    this.readings = this.readings.filter(({ at }) => now - at < WINDOW_MS);
    const reading = this.reading(now);
    if (reading !== undefined) this.readings.push({ at: now, ahead: reading });
    if (!this.readings.length) return -1;
    // Single readings jump by some milliseconds when the computer is busy. The one that runs latest is used: a light may
    // then be a few milliseconds behind, but not ahead.
    const ahead = Math.min(...this.readings.map((reading) => reading.ahead));
    return (ahead + now / 1000) * this.context.sampleRate;
  }

  // The context's time at the loudspeaker less the page's clock, in seconds. Undefined as long as nothing is heard.
  reading(now) {
    const { context } = this;
    const said = context.getOutputTimestamp?.();
    const known = said?.contextTime > 0 && said.performanceTime > 0;
    // A context that has just started says 0 until the first sound is out, and says 0 for the loudspeaker's delay as well:
    // a light that believed it would run early by all of that delay. A browser that still says 0 after three seconds has no
    // better answer to give.
    if (said && !known && context.currentTime < 3) return undefined;
    const reckoned = context.currentTime - (context.outputLatency || context.baseLatency || 0) - now / 1000;
    // Not every browser takes the loudspeaker's delay into its answer, so the later of the two is used.
    return known ? Math.min(said.contextTime - said.performanceTime / 1000, reckoned) : reckoned;
  }
}

/** An engine that runs in a context. openEngine() makes one. */
export class Engine {
  constructor(node, clock, { onmessage, onerror } = {}) {
    /** The AudioWorkletNode. Connect it. */
    this.node = node;
    this.clock = clock;
    /** Steps that the engine has announced and that are not heard yet. */
    this.coming = [];
    /** Settles when the engine runs. Rejected if it cannot. */
    this.ready = new Promise((resolve, reject) => {
      node.onprocessorerror = () => {
        const error = new Error('the engine stopped');
        reject(error);
        onerror?.(error);
      };
      node.port.onmessage = ({ data }) => {
        if (data.type === 'ready') resolve();
        else if (data.type === 'step') this.coming.push(data);
        else if (data.type === 'back') this.coming = this.coming.filter(({ frame }) => frame < data.frame);
        else onmessage?.(data);
      };
    });
    this.ready.catch(() => {}); // onerror tells it to a page that does not wait
  }

  /** Give the engine a message: your worklet's take() gets it. A refused one comes back as `{ type: 'refused', message }`. */
  send(message) {
    this.node.port.postMessage(message);
  }

  /**
   * The step that is heard now, if another one began since the last call: `{ step, frame }` and what your worklet's
   * about() added. Call it once for each picture.
   */
  heard() {
    const now = this.clock.frame();
    let next;
    while (this.coming.length && this.coming[0].frame <= now) next = this.coming.shift();
    return next;
  }
}

const waiting = new WeakMap(); // an offline context and its engines that must be there before it renders

// A browser may begin an offline rendering before the worklet is there, and then the first blocks are silent. Chrome makes
// the worklet only once the rendering has begun, so the context stands at its first frame until the engine answers.
async function hold(context, engine) {
  const others = waiting.get(context);
  if (others) {
    others.push(engine.ready);
    return;
  }
  waiting.set(context, [engine.ready]);
  if (context.suspend) {
    context.suspend(0).then(async () => {
      await Promise.allSettled(waiting.get(context));
      context.resume();
    });
  } else {
    // It cannot stand still, so wait here, but not for ever: it may make the worklet later.
    await Promise.race([engine.ready, new Promise((done) => setTimeout(done, 2000))]);
  }
}

/**
 * Load `worklet`, a module that registers a processor made from EngineProcessor, and run the engine `wasm` in it.
 *
 * - `wasm`: the module's bytes as an ArrayBuffer, or a WebAssembly.Module
 * - `processor`: the name it is registered under
 * - `first`: messages it takes before its first block
 * - `channels`: of its output
 * - `onmessage(message)`: messages that are not about steps, among them the refused ones
 * - `onerror(error)`: the engine cannot start, or it stopped
 *
 * In an OfflineAudioContext the first frame rendered is the engine's first. Open the engine before startRendering().
 */
export async function openEngine(context, options) {
  const { worklet, wasm, processor = 'engine', first = [], channels = 2 } = options;
  await context.audioWorklet.addModule(worklet);
  const node = new AudioWorkletNode(context, processor, {
    numberOfInputs: 0,
    outputChannelCount: [channels],
    processorOptions: { wasm, first },
  });
  const engine = new Engine(node, new HeardClock(context), options);
  if (globalThis.OfflineAudioContext && context instanceof OfflineAudioContext) await hold(context, engine);
  return engine;
}

// For a page whose own script cannot import this file, because both are written into it.
(globalThis.aethergate ??= {}).engine = { openEngine, Engine, HeardClock };
