// The browser side's wiring with stand-ins for the browser's APIs: not a browser's real
// sound (that needs a person at a browser, see the README), but every call the library
// makes on them, the order of what it posts, and the worklet's processors driven by hand.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { tick, until } from './fake.js';

// ---------------------------------------------------------------- stand-ins

const registry = {};
class Port {
  constructor() {
    this.posted = [];
    this.onmessage = null;
    this.peer = null;
  }
  postMessage(m) {
    this.posted.push(m);
    if (this.peer && this.peer.onmessage) this.peer.onmessage({ data: m });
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
globalThis.sampleRate = 44100;

const made = { contexts: [], nodes: [], decoders: [], encoders: [], streams: [] };

class FakeNode {
  constructor() {
    this.connected = [];
  }
  connect(n) {
    this.connected.push(n);
    return n;
  }
  disconnect() {}
}
class FakeAudioContext {
  constructor(opts = {}) {
    this.sampleRate = opts.sampleRate ?? 44100;
    this.state = 'suspended';
    this.destination = new FakeNode();
    this.audioWorklet = { modules: [], addModule: async (u) => this.audioWorklet.modules.push(u) };
    made.contexts.push(this);
  }
  resume() {
    this.state = 'running';
    if (this.onstatechange) this.onstatechange();
    return Promise.resolve();
  }
  close() {
    this.state = 'closed';
    return Promise.resolve();
  }
  createMediaStreamSource(stream) {
    const n = new FakeNode();
    n.stream = stream;
    return n;
  }
  createGain() {
    const n = new FakeNode();
    n.gain = { value: 1 };
    return n;
  }
}
class FakeWorkletNode extends FakeNode {
  constructor(ctx, name, opts) {
    super();
    this.ctx = ctx;
    this.name = name;
    this.opts = opts;
    this.port = new Port();
    made.nodes.push(this);
  }
}
class FakeAudioData {
  constructor(init) {
    Object.assign(this, init);
    this.closed = false;
  }
  copyTo(dst, { planeIndex }) {
    dst.set(this.planes[planeIndex]);
  }
  close() {
    this.closed = true;
  }
}
class FakeDecoder {
  static async isConfigSupported(c) {
    return { supported: c.codec === 'opus', config: c };
  }
  constructor({ output, error }) {
    this.output = output;
    this.error = error;
    this.state = 'unconfigured';
    this.chunks = [];
    made.decoders.push(this);
  }
  configure(c) {
    this.config = c;
    this.state = 'configured';
  }
  decode(chunk) {
    this.chunks.push(chunk);
    const n = (chunk.duration / 1e6) * 48000;
    const planes = Array.from({ length: this.config.numberOfChannels }, () => new Float32Array(n).fill(0.25));
    // Outputs come later, in order.
    queueMicrotask(() =>
      this.output(new FakeAudioData({ timestamp: chunk.timestamp, numberOfFrames: n, numberOfChannels: planes.length, planes })),
    );
  }
  close() {
    this.state = 'closed';
  }
}
class FakeEncoder {
  static async isConfigSupported(c) {
    // Like a browser that knows no FEC fields: only the frame length.
    const supported = c.codec === 'opus' && (!c.opus || c.opus.useinbandfec === undefined);
    return { supported, config: c };
  }
  constructor({ output }) {
    this.output = output;
    this.state = 'unconfigured';
    this.configs = [];
    this.frames = [];
    made.encoders.push(this);
  }
  configure(c) {
    this.configs.push(c);
    this.state = 'configured';
  }
  encode(data) {
    this.frames.push(data.numberOfFrames);
    const b = new Uint8Array([data.numberOfFrames === 480 ? 0xf0 : 0xf8, this.frames.length]);
    queueMicrotask(() => this.output({ byteLength: b.length, copyTo: (d) => d.set(b) }));
  }
  close() {
    this.state = 'closed';
  }
}
class FakeChunk {
  constructor(init) {
    Object.assign(this, init);
  }
}
let refuseMic = false;
function installBrowser() {
  globalThis.AudioContext = FakeAudioContext;
  globalThis.AudioWorkletNode = FakeWorkletNode;
  globalThis.AudioDecoder = FakeDecoder;
  globalThis.AudioEncoder = FakeEncoder;
  globalThis.AudioData = FakeAudioData;
  globalThis.EncodedAudioChunk = FakeChunk;
  Object.defineProperty(globalThis, 'navigator', {
    configurable: true,
    value: {
      mediaDevices: {
        getUserMedia: async (c) => {
          if (refuseMic) {
            const e = new Error('denied');
            e.name = 'NotAllowedError';
            throw e;
          }
          const track = { stopped: false, stop() { this.stopped = true; } };
          const s = { constraints: c, active: true, getTracks: () => [track], track };
          made.streams.push(s);
          return s;
        },
      },
    },
  });
}
installBrowser();

const { BrowserAudio, detectCapabilities, encoderConfigs } = await import('../src/audio.js');
await import('../src/worklet.js');
const { buildFrame, parseFrame } = await import('../src/protocol.js');

// ---------------------------------------------------------------- the backend

test('capabilities with every API there, and without WebCodecs', async () => {
  assert.deepEqual(await detectCapabilities(), { talk: true, listen: true });
  const enc = globalThis.AudioEncoder;
  const dec = globalThis.AudioDecoder;
  delete globalThis.AudioEncoder;
  delete globalThis.AudioDecoder;
  try {
    assert.deepEqual(await detectCapabilities(), { talk: false, listen: false });
  } finally {
    globalThis.AudioEncoder = enc;
    globalThis.AudioDecoder = dec;
  }
});

test('the encoder settings: FEC and the frame length first, then fewer', () => {
  const c = encoderConfigs(10);
  assert.equal(c[0].opus.frameDuration, 10000);
  assert.equal(c[0].opus.useinbandfec, true);
  assert.equal(c[0].bitrate, 24000);
  assert.equal(c[0].sampleRate, 48000);
  assert.equal(c[0].numberOfChannels, 1);
  assert.equal(c[2].opus, undefined);
});

test('unlock starts the context at 48 kHz and makes the player; frames are decoded with their seq', async () => {
  const a = new BrowserAudio({ workletUrl: 'https://x/worklet.js' });
  const states = [];
  const stats = [];
  a.attach({ state: (s) => states.push(s), error: (e) => assert.fail(e), stats: (s) => stats.push(s) });
  // Before unlock: dropped.
  a.receive(parseFrame(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 1, packet: [0xf8, 0] })));
  assert.equal(made.decoders.length, 0);
  await a.unlock();
  assert.equal(a.ctx.sampleRate, 48000);
  assert.deepEqual(a.ctx.audioWorklet.modules, ['https://x/worklet.js']);
  assert.deepEqual(states, ['running']);
  const player = made.nodes.find((n) => n.name === 'idn-voice-play');
  assert.deepEqual(player.opts.outputChannelCount, [2]);
  a.setLimits({ startMs: 20, maxMs: 2000 }, new Map([[3, { startMs: 40, maxMs: 1000 }]]));
  a.setVolume(3, 0.5);
  // A 10 ms and a 20 ms packet of one talker, then a stereo IEM frame.
  a.receive(parseFrame(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 7, packet: [0xf0, 0] })));
  a.receive(parseFrame(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 8, packet: [0xf8, 0] })));
  a.receive(parseFrame(buildFrame({ kind: 3, talker: 0, channel: 5, seq: 1, packet: [0xf8, 0] })));
  await tick();
  assert.equal(made.decoders.length, 2, 'one decoder per stream');
  assert.equal(made.decoders[0].chunks[1].timestamp, 10000, 'timestamps advance by each packet');
  assert.equal(made.decoders[1].config.numberOfChannels, 2);
  const frames = player.port.posted.filter((m) => m.type === 'frame');
  assert.deepEqual(
    frames.map((f) => [f.kind, f.talker, f.channel, f.seq, f.planes.length, f.planes[0].length]),
    [
      [1, 9, 3, 7, 1, 480],
      [1, 9, 3, 8, 1, 960],
      [3, 0, 5, 1, 2, 960],
    ],
  );
  assert.ok(player.port.posted.some((m) => m.type === 'limits' && m.channels[0][0] === 3));
  assert.ok(player.port.posted.some((m) => m.type === 'volume' && m.channel === 3 && m.value === 0.5));
  player.port.onmessage({ data: { type: 'stats', stats: { streams: 2 } } });
  assert.deepEqual(stats, [{ streams: 2 }]);
  a.close();
  assert.equal(a.state, 'closed');
});

test('the microphone: frames of the talk length go to the encoder, packets come out, the stream is let go later', async () => {
  const a = new BrowserAudio({ workletUrl: 'w.js', releaseMicAfterMs: 20 });
  a.attach({ state: () => {}, error: (e) => assert.fail(e), stats: () => {} });
  await a.unlock();
  const packets = [];
  await a.startMic({ frameMs: 10, onPacket: (p) => packets.push([...p]) });
  const stream = made.streams[made.streams.length - 1];
  assert.equal(stream.constraints.audio.echoCancellation, true);
  assert.equal(stream.constraints.audio.channelCount, 1);
  const enc = made.encoders[made.encoders.length - 1];
  // The first setting (FEC) refused by this stand-in: the frame length alone.
  assert.deepEqual(enc.configs[0].opus, { frameDuration: 10000 });
  const mic = made.nodes.find((n) => n.name === 'idn-voice-mic' && n.ctx === a.ctx);
  assert.deepEqual(mic.port.posted, [
    { type: 'frame_ms', value: 10 },
    { type: 'on', value: true },
  ]);
  // The worklet posts two 10 ms frames.
  mic.port.onmessage({ data: new Float32Array(480) });
  mic.port.onmessage({ data: new Float32Array(480) });
  await tick();
  assert.deepEqual(packets, [
    [0xf0, 1],
    [0xf0, 2],
  ]);
  // The server said 20 ms.
  await a.setFrameMs(20);
  assert.deepEqual(mic.port.posted[2], { type: 'frame_ms', value: 20 });
  a.stopMic();
  mic.port.onmessage({ data: new Float32Array(960) });
  await tick();
  assert.equal(packets.length, 2, 'nothing after the talk');
  await until(() => stream.track.stopped, 500, 'the microphone let go');
  a.close();
});

test('a refused microphone rejects with the browser error', async () => {
  const a = new BrowserAudio({ workletUrl: 'w.js' });
  a.attach({ state: () => {}, error: () => {}, stats: () => {} });
  refuseMic = true;
  try {
    await assert.rejects(a.startMic({ frameMs: 20, onPacket: () => {} }), (e) => e.name === 'NotAllowedError');
  } finally {
    refuseMic = false;
    a.close();
  }
});

test('the client and the backend together: unlock, hear, talk', async (t) => {
  const { VoiceClient } = await import('../src/client.js');
  const { makeServer, hello } = await import('./fake.js');
  const server = makeServer();
  const voice = new VoiceClient({ url: 'wss://h/voice/ws', WebSocket: server.WebSocket, audioOptions: { workletUrl: 'w.js' } });
  t.after(() => voice.close());
  assert.equal(voice.audio, null, 'no sound before the server says voice is on');
  const p = voice.connect();
  server.last.open();
  server.last.recv(hello());
  await p;
  assert.ok(voice.audio instanceof BrowserAudio, 'the browser backend by default');
  assert.deepEqual(voice.capabilities, { talk: true, listen: true });
  await voice.unlockAudio();
  assert.equal(voice.audioState, 'running');
  const talk = voice.startTalk({ channel: 3 });
  await until(() => server.last.texts().length === 1);
  server.last.recv({ t: 'talking', on: true, n: 1, latency: 'standard', frame_ms: 20 });
  await talk;
  const mic = made.nodes.filter((n) => n.name === 'idn-voice-mic').pop();
  mic.port.onmessage({ data: new Float32Array(960) });
  await until(() => server.last.binaries().length === 1);
  assert.deepEqual(server.last.binaries()[0], [1, 0xf8, 1]);
  voice.close();
});

// ---------------------------------------------------------------- the worklet

test('the play processor mixes what it is sent and plays it at the context rate', () => {
  const P = registry['idn-voice-play'];
  const p = new P();
  p.port.onmessage({ data: { type: 'limits', site: { startMs: 20, maxMs: 2000 }, channels: [] } });
  for (let s = 0; s < 3; s++) {
    p.port.onmessage({ data: { type: 'frame', kind: 1, talker: 1, channel: 3, seq: s, planes: [new Float32Array(960).fill(0.25)] } });
  }
  p.port.onmessage({ data: { type: 'volume', channel: 3, value: 0.5 } });
  const out = [[new Float32Array(128), new Float32Array(128)]];
  let peak = 0;
  for (let k = 0; k < 10; k++) {
    p.process([], out);
    peak = Math.max(peak, ...out[0][0]);
  }
  assert.ok(Math.abs(peak - 0.125) < 1e-6, `peak ${peak}`);
  p.port.onmessage({ data: { type: 'muted', value: true } });
  // (What the rate converter already holds, under 10 ms, plays out first.)
  for (let k = 0; k < 5; k++) p.process([], out);
  assert.equal(Math.max(...out[0][0].map(Math.abs)), 0);
});

test('the microphone processor cuts 48 kHz frames from the context rate', () => {
  const M = registry['idn-voice-mic'];
  const m = new M();
  m.port.onmessage({ data: { type: 'frame_ms', value: 20 } });
  m.port.onmessage({ data: { type: 'on', value: true } });
  // One second at 44.1 kHz in blocks of 128: about fifty 20 ms frames.
  for (let i = 0; i < 345; i++) m.process([[new Float32Array(128).fill(0.1)]]);
  const frames = m.port.posted;
  assert.ok(frames.length >= 49 && frames.length <= 51, `${frames.length}`);
  assert.ok(frames.every((f) => f.length === 960));
  m.port.onmessage({ data: { type: 'on', value: false } });
  m.process([[new Float32Array(128)]]);
  assert.equal(m.port.posted.length, frames.length);
});

test('unlock outside a gesture is told as still locked, not left waiting', async () => {
  const a = new BrowserAudio({ workletUrl: 'https://x/worklet.js', unlockTimeoutMs: 20 });
  a.attach({ state: () => {}, error: (e) => assert.fail(e), stats: () => {} });
  // The browser's answer outside a gesture: a start that never settles.
  const resume = FakeAudioContext.prototype.resume;
  FakeAudioContext.prototype.resume = () => new Promise(() => {});
  try {
    await assert.rejects(a.unlock(), (e) => e.code === 'audio-locked');
    assert.equal(a.state, 'locked');
  } finally {
    FakeAudioContext.prototype.resume = resume;
  }
  // From a click it starts.
  await a.unlock();
  assert.equal(a.state, 'running');
  a.close();
});
