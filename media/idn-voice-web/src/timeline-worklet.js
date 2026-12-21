// The recording players' AudioWorklet (loaded with audioWorklet.addModule). Two
// processors share it: `idn-voice-timeline` runs the clips timeline's player
// (src/timeline-engine.js) and `idn-voice-recording` the multi-track recording's
// (src/recording-engine.js). The page posts the sound and the commands; the player posts
// back where the playhead is, what it waits for, and the end.

import { RecordingEngine } from './recording-engine.js';
import { TimelineEngine } from './timeline-engine.js';

function processorFor(Engine) {
  return class extends AudioWorkletProcessor {
    constructor(options) {
      super();
      const o = (options && options.processorOptions) || {};
      // `sampleRate` is the context's rate (a global of the worklet's scope).
      const rate = o.sampleRate || (typeof sampleRate === 'number' ? sampleRate : 48000);
      this.engine = new Engine({
        sampleRate: rate,
        settings: o.settings,
        post: (m) => this.port.postMessage(m),
      });
      this.scratch = [];
      this.port.onmessage = (e) => this.engine.handle(e.data);
    }

    process(_inputs, outputs) {
      const out = outputs[0];
      if (!out || !out.length) return !this.engine.closed;
      const ch = this.engine.ch;
      if (out.length >= ch) {
        this.engine.render(Array.prototype.slice.call(out, 0, ch));
        // A mono player on a wider output: the same sound on every channel.
        for (let c = ch; c < out.length; c++) out[c].set(out[ch - 1]);
      } else {
        // An output narrower than the player (a mono destination): the channels averaged.
        const n = out[0].length;
        if (this.scratch.length !== ch || this.scratch[0].length !== n) {
          this.scratch = [];
          for (let c = 0; c < ch; c++) this.scratch.push(new Float32Array(n));
        }
        this.engine.render(this.scratch);
        for (let i = 0; i < n; i++) {
          let v = 0;
          for (let c = 0; c < ch; c++) v += this.scratch[c][i];
          for (const o of out) o[i] = v / ch;
        }
      }
      return !this.engine.closed;
    }
  };
}

registerProcessor('idn-voice-timeline', processorFor(TimelineEngine));
registerProcessor('idn-voice-recording', processorFor(RecordingEngine));
