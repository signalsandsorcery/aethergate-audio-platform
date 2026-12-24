import { EngineProcessor } from '../../js/engine-worklet.js';

registerProcessor('engine', class extends EngineProcessor {
  take(engine, { tempo, play }) {
    if (play !== undefined) engine.play(play);
    return tempo === undefined || engine.tempo(tempo);
  }
});
