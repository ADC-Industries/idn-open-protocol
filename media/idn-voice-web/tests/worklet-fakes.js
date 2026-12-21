// Stand-ins for the recording players' browser side: a fake AudioContext whose
// decodeAudioData reads raw samples, and an AudioWorkletNode that runs the real player
// (src/timeline-worklet.js) driven by hand, block by block. Messages between the page and
// the player go later (a microtask), as a browser's do. Import this before the worklet.

import { tick, until } from './fake.js';

export const SR = 8000;

const registry = {};
export class Port {
  constructor() {
    this.onmessage = null;
    this.peer = null;
    this.posted = [];
  }
  postMessage(m) {
    this.posted.push(m);
    const peer = this.peer;
    queueMicrotask(() => peer && peer.onmessage && peer.onmessage({ data: m }));
  }
}
globalThis.AudioWorkletProcessor = class {
  constructor() {
    this.port = new Port();
  }
};
globalThis.registerProcessor = (name, cls) => {
  registry[name] = cls;
};

export class FakeNode {
  connect(n) {
    this.connected = n;
    return n;
  }
  disconnect() {
    this.disconnected = true;
  }
}
class FakeWorkletNode extends FakeNode {
  constructor(ctx, name, opts) {
    super();
    this.name = name;
    this.opts = opts;
    this.port = new Port();
    this.proc = new registry[name](opts);
    this.port.peer = this.proc.port;
    this.proc.port.peer = this.port;
    ctx.nodes.push(this);
  }
}
globalThis.AudioWorkletNode = FakeWorkletNode;

/** A marker that a fake file holds several channels: [MULTI, channels, rate, ...planes one after the other]. */
export const MULTI = 1e9;

export class FakeContext {
  constructor() {
    this.sampleRate = SR;
    this.state = 'running';
    this.destination = new FakeNode();
    this.nodes = [];
    this.modules = [];
    this.decoded = 0;
    this.audioWorklet = { addModule: async (u) => this.modules.push(u) };
  }
  resume() {
    this.state = 'running';
    return Promise.resolve();
  }
  close() {
    this.state = 'closed';
    return Promise.resolve();
  }
  decodeAudioData(buf) {
    this.decoded++;
    const f = new Float32Array(buf);
    if (f.length && Number.isNaN(f[0])) return Promise.reject(new Error('not Ogg Opus'));
    if (f.length >= 3 && f[0] === MULTI) {
      const ch = f[1];
      const n = (f.length - 3) / ch;
      const planes = [];
      for (let c = 0; c < ch; c++) planes.push(f.slice(3 + c * n, 3 + (c + 1) * n));
      return Promise.resolve({ numberOfChannels: ch, length: n, sampleRate: f[2], getChannelData: (c) => planes[c] });
    }
    return Promise.resolve({ numberOfChannels: 1, length: f.length, sampleRate: SR, getChannelData: () => f });
  }
}

/** A fake encoded file of several planes (all one length). */
export function multiFile(planes, rate = SR) {
  const n = planes[0].length;
  const f = new Float32Array(3 + n * planes.length);
  f[0] = MULTI;
  f[1] = planes.length;
  f[2] = rate;
  planes.forEach((p, c) => f.set(p, 3 + c * n));
  return f.buffer;
}

/**
 * The player's processor run for `ms` of audio, the page's side let run between; the
 * output's planes (`channels` of them).
 */
export async function runNode(ctx, ms, channels = 1) {
  await until(() => ctx.nodes.length === 1, 1000, 'the player');
  const node = ctx.nodes[0];
  const blocks = Math.ceil((ms * SR) / 1000 / 128);
  const all = Array.from({ length: channels }, () => new Float32Array(blocks * 128));
  const out = [Array.from({ length: channels }, () => new Float32Array(128))];
  for (let k = 0; k < blocks; k++) {
    node.proc.process([], out);
    for (let c = 0; c < channels; c++) all[c].set(out[0][c], k * 128);
    if (k % 4 === 3) await tick();
  }
  await tick();
  return all;
}

/** A sample of a run at a time (ms from the run's start). */
export const at = (buf, ms) => buf[Math.round((ms * SR) / 1000)];

/** The messages of a type the page sent the player. */
export const sent = (ctx, type) => ctx.nodes[0].port.posted.filter((m) => m.type === type);
