// Aethergate engine worklet (MIT): runs an engine compiled to WebAssembly on the browser's audio thread. engine.js is its
// other half, on the page.
//
// Your own worklet module imports EngineProcessor, extends it with take() and registers it:
//
//   import { EngineProcessor } from './engine-worklet.js';
//   registerProcessor('engine', class extends EngineProcessor {
//     take(engine, { tempo }) { return engine.set_tempo(tempo); }
//   });
//
// The engine is a module without imports. It exports
//   memory
//   start(sampleRate)   build it; 0 if it cannot run at that rate
//   render(frames, ms)  make the next `frames` frames, at most 128. `ms` is Date.now(), for WebRunner::render_quantum_at;
//                       an engine that does not count late calls leaves it out
//   output(channel)     where that channel's rendered frames are, as f32; 0 if there is no such channel
// and, if the page is to show what is heard, the three that aethergate_web::StepAnnouncer answers
//   next_step()         go to the next step that is about to begin; 0 if there is none
//   step()              the step announced last
//   step_frame()        the frame it begins on, counted from the first frame rendered
//
// process() is the audio callback. It allocates nothing of its own; it posts one message for each step, not for each
// block. Everything else happens in the constructor or in a message, between two callbacks.

export class EngineProcessor extends AudioWorkletProcessor {
  constructor(options) {
    super();
    const { wasm, first = [] } = options.processorOptions;
    const module = wasm instanceof WebAssembly.Module ? wasm : new WebAssembly.Module(wasm);
    this.engine = new WebAssembly.Instance(module).exports;
    if (!this.engine.start(sampleRate)) throw new Error(`the engine cannot run at ${sampleRate} Hz`);
    this.announces = typeof this.engine.next_step === 'function';
    this.block = 128; // the most frames the engine makes at once
    this.channels = options.outputChannelCount?.[0] ?? 2;
    this.look();
    this.rendered = 0; // frames, as the engine counts them
    this.lead = 0; // how far the context's count is ahead of that
    for (const message of first) this.receive(message);
    this.port.onmessage = ({ data }) => this.receive(data);
    // The page waits for this before it renders offline.
    this.port.postMessage({ type: 'ready' });
  }

  /** Give a message from the page to the engine. Return whether the engine took it. */
  take(_engine, _message) {
    return false;
  }

  /** What else the page should know about the step announced last, as an object. */
  about(_engine) {
    return undefined;
  }

  // Views of the engine's output. They are made again only when its memory has grown, which a message can cause.
  look() {
    const { memory, output } = this.engine;
    this.memory = memory.buffer;
    this.views = [];
    for (let channel = 0; channel < this.channels; channel++) {
      const at = output(channel);
      if (at) this.views.push(new Float32Array(this.memory, at, this.block));
    }
  }

  receive(message) {
    const { engine, announces } = this;
    const step = announces && engine.step();
    const frame = announces && engine.step_frame();
    if (!this.take(engine, message)) this.port.postMessage({ type: 'refused', message });
    // The engine went back: what it announced from this frame on may be wrong now. It announces it again.
    if (announces && (engine.step() !== step || engine.step_frame() !== frame)) {
      this.port.postMessage({ type: 'back', frame: this.lead + engine.step_frame() });
    }
  }

  process(_inputs, outputs) {
    const { engine, block } = this;
    const output = outputs[0];
    const length = output[0].length;
    const now = Date.now(); // a worklet has no finer clock in every browser
    for (let done = 0; done < length; done += block) {
      const frames = Math.min(block, length - done);
      // Taken again each time: the context goes on counting while a node is not connected and is not asked for frames.
      this.lead = currentFrame + done - this.rendered;
      engine.render(frames, now);
      if (this.memory !== engine.memory.buffer) this.look();
      for (let channel = 0; channel < output.length && channel < this.views.length; channel++) {
        const view = this.views[channel];
        if (frames === block) output[channel].set(view, done);
        else for (let i = 0; i < frames; i++) output[channel][done + i] = view[i];
      }
      this.rendered += frames;
      while (this.announces && engine.next_step()) {
        const frame = this.lead + engine.step_frame();
        this.port.postMessage({ ...this.about(engine), type: 'step', step: engine.step(), frame });
      }
    }
    return true;
  }
}

(globalThis.aethergate ??= {}).EngineProcessor = EngineProcessor;
