// The AudioWorklet side (loaded with audioWorklet.addModule): `idn-voice-play` mixes the
// decoded frames the page sends it and plays them at the context's rate; `idn-voice-mic`
// cuts the microphone into frames of the talk's length at 48 kHz for the page's encoder.
// Nothing here waits for the network: the page posts, the audio thread pulls.

import { Mixer } from './player.js';
import { RatePuller, Resampler } from './resample.js';

const RATE = 48000;

class PlayProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.mixer = new Mixer();
    // `sampleRate` is the context's rate (a global of the worklet's scope).
    this.puller = new RatePuller(RATE, sampleRate, 2, (planes) => this.mixer.pull(planes));
    this.statsEvery = Math.round(sampleRate); // about once a second
    this.sinceStats = 0;
    this.port.onmessage = (e) => this.onMessage(e.data);
  }

  onMessage(m) {
    switch (m.type) {
      case 'frame':
        this.mixer.push(m.kind, m.talker, m.channel, m.seq, m.planes);
        break;
      case 'limits':
        this.mixer.setLimits(m.site, m.channels);
        break;
      case 'volume':
        this.mixer.setVolume(m.channel, m.value);
        break;
      case 'muted':
        this.mixer.muted = !!m.value;
        break;
      case 'replay_end':
        this.mixer.replayEnded();
        break;
      default:
        break;
    }
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    if (out && out.length) {
      const planes = out.length >= 2 ? [out[0], out[1]] : [out[0], new Float32Array(out[0].length)];
      this.puller.pull(planes);
      this.sinceStats += out[0].length;
      if (this.sinceStats >= this.statsEvery) {
        this.sinceStats = 0;
        this.port.postMessage({ type: 'stats', stats: this.mixer.stats() });
      }
    }
    return true;
  }
}

class MicProcessor extends AudioWorkletProcessor {
  constructor() {
    super();
    this.resampler = new Resampler(sampleRate, RATE);
    this.frame = 960;
    this.buf = new Float32Array(this.frame);
    this.n = 0;
    this.on = false;
    this.port.onmessage = (e) => {
      const m = e.data;
      if (m.type === 'frame_ms') {
        this.frame = Math.round(m.value * 48);
        this.buf = new Float32Array(this.frame);
        this.n = 0;
      } else if (m.type === 'on') {
        this.on = !!m.value;
        this.n = 0;
      }
    };
  }

  process(inputs) {
    const input = inputs[0];
    if (!this.on || !input || !input.length) return true;
    // Mono: the first channel (the browser mixes a stereo microphone's down when asked
    // for one channel).
    const x = this.resampler.process(input[0]);
    let i = 0;
    while (i < x.length) {
      const k = Math.min(this.frame - this.n, x.length - i);
      this.buf.set(x.subarray(i, i + k), this.n);
      this.n += k;
      i += k;
      if (this.n === this.frame) {
        this.port.postMessage(this.buf, [this.buf.buffer]);
        this.buf = new Float32Array(this.frame);
        this.n = 0;
      }
    }
    return true;
  }
}

registerProcessor('idn-voice-play', PlayProcessor);
registerProcessor('idn-voice-mic', MicProcessor);
