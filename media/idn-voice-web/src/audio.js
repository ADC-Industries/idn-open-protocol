// The browser's sound for the Voice client: the microphone through an AudioWorklet into a
// WebCodecs AudioEncoder (Opus, 48 kHz mono, 24 kbit/s, frames of the talk's length);
// what is heard through one WebCodecs AudioDecoder per (kind, talker, channel), each
// packet decoded at its own length, then jitter-buffered and mixed in an AudioWorklet
// (src/worklet.js), each channel at its own volume. Browser only; the client works
// without it (control only).

import { VoiceError } from './error.js';
import { KIND_IEM, opusPacketDurationUs } from './protocol.js';

/** A decoder idle this long is closed, ms. */
const DECODER_IDLE_MS = 30_000;
/** Decoders at most; past it the one idle longest goes. */
const MAX_DECODERS = 32;
/** Frames waiting for their decoder at most, a stream (a decoder that stopped answering). */
const MAX_DECODE_QUEUE = 50;

const g = globalThis;

export function audioContextClass() {
  return g.AudioContext || g.webkitAudioContext || null;
}

/**
 * A new AudioContext (48 kHz, interactive, then `contextOptions`; the browser's own
 * defaults where it refuses those), or null where there is no Web Audio.
 */
export function createAudioContext(contextOptions) {
  const AC = audioContextClass();
  if (!AC) return null;
  try {
    return new AC({ sampleRate: 48000, latencyHint: 'interactive', ...(contextOptions || {}) });
  } catch {
    return new AC();
  }
}

/**
 * Waits for a context's start (`resumed`, the promise of its `resume()`); outside a
 * user's gesture the browser never starts it and never says so, so after `waitMs` it
 * rejects with code `audio-locked` rather than leaving the caller waiting.
 */
export async function awaitStarted(resumed, waitMs = 3000) {
  let timer;
  const started = await Promise.race([
    Promise.resolve(resumed).then(() => true),
    new Promise((done) => {
      timer = setTimeout(() => done(false), waitMs);
    }),
  ]);
  clearTimeout(timer);
  if (!started) {
    throw new VoiceError('the sound output is still locked: call this from a click or a key press', 'audio-locked');
  }
}

/**
 * The encoder settings to try, best first: in-band FEC planned for 10 % loss and the
 * talk's frame length; then the frame length alone; then Opus's defaults (20 ms).
 */
export function encoderConfigs(frameMs) {
  const base = { codec: 'opus', sampleRate: 48000, numberOfChannels: 1, bitrate: 24000 };
  return [
    { ...base, opus: { frameDuration: frameMs * 1000, useinbandfec: true, packetlossperc: 10, format: 'opus' } },
    { ...base, opus: { frameDuration: frameMs * 1000 } },
    base,
  ];
}

async function pickEncoderConfig(frameMs) {
  if (!g.AudioEncoder || typeof g.AudioEncoder.isConfigSupported !== 'function') return null;
  for (const c of encoderConfigs(frameMs)) {
    try {
      const r = await g.AudioEncoder.isConfigSupported(c);
      if (r && r.supported) return r.config || c;
    } catch {
      /* next */
    }
  }
  return null;
}

async function decoderSupported(channels) {
  if (!g.AudioDecoder || typeof g.AudioDecoder.isConfigSupported !== 'function') return false;
  try {
    const r = await g.AudioDecoder.isConfigSupported({ codec: 'opus', sampleRate: 48000, numberOfChannels: channels });
    return !!(r && r.supported);
  } catch {
    return false;
  }
}

/**
 * What this browser can do: `talk` (a microphone, an Opus encoder and an AudioWorklet),
 * `listen` (an Opus decoder and an AudioWorklet). Both need a secure page (https).
 */
export async function detectCapabilities() {
  const worklet = !!audioContextClass() && typeof g.AudioWorkletNode === 'function';
  const secure = g.isSecureContext !== false;
  const listen = worklet && secure && (await decoderSupported(1));
  const mic = !!(g.navigator && g.navigator.mediaDevices && g.navigator.mediaDevices.getUserMedia);
  const talk = worklet && secure && mic && typeof g.AudioData === 'function' && (await pickEncoderConfig(20)) !== null;
  return { talk, listen };
}

export class BrowserAudio {
  /**
   * @param {import('../index').BrowserAudioOptions} [opts]
   */
  constructor(opts = {}) {
    this.opts = {
      workletUrl: new URL('./worklet.js', import.meta.url).href,
      releaseMicAfterMs: 30_000,
      ...opts,
    };
    this.ctx = null;
    this.ready = null; // the worklet loaded and the player made
    this.player = null;
    this.state = 'locked';
    this.hooks = { state: () => {}, error: () => {}, stats: () => {} };
    this.decoders = new Map();
    this.limits = null;
    this.volumes = new Map();
    this.muted = false;
    this.mic = null; // {stream, ctx, source, node, sink}
    this.encoder = null;
    this.encoderFrameMs = 0;
    this.onPacket = null;
    this.micTs = 0;
    this.releaseTimer = null;
    this.sweep = null;
    this.lastStats = null;
  }

  /** The client's callbacks. */
  attach(hooks) {
    this.hooks = { ...this.hooks, ...hooks };
  }

  capabilities() {
    return detectCapabilities();
  }

  _setState(s) {
    if (this.state === s) return;
    this.state = s;
    this.hooks.state(s);
  }

  /** The context made and its start asked for, now (inside a user's gesture). */
  resumeNow() {
    if (this.state === 'closed') return null;
    if (!this.ctx) {
      this.ctx = createAudioContext(this.opts.contextOptions);
      if (!this.ctx) {
        this._setState('unavailable');
        return null;
      }
      this.ctx.onstatechange = () => {
        const s = this.ctx && this.ctx.state;
        if (s === 'running' && this.player) this._setState('running');
        else if (s === 'suspended' || s === 'interrupted') this._setState('locked');
      };
      if (this.opts.sinkId && this.ctx.setSinkId) this.ctx.setSinkId(this.opts.sinkId).catch(() => {});
    }
    return this.ctx.state === 'running' ? Promise.resolve() : this.ctx.resume();
  }

  /** From a user's gesture: starts the sound output; `{microphone: true}` asks for the microphone too. */
  unlock(opts = {}) {
    const resumed = this.resumeNow();
    const mic = opts.microphone ? this._getMic() : null;
    return (async () => {
      if (!this.ctx) throw new Error('this browser has no Web Audio');
      // Outside a user's gesture the browser never starts it, and never says so: after
      // a while it is told as still locked, not left waiting.
      try {
        await awaitStarted(resumed, this.opts.unlockTimeoutMs ?? 3000);
      } catch (e) {
        if (mic) mic.catch(() => {});
        throw e;
      }
      await this._ensurePlayer();
      if (mic) this._keepMicStream(await mic);
      if (this.ctx.state === 'running') this._setState('running');
    })();
  }

  async _ensurePlayer() {
    if (!this.ready) {
      this.ready = (async () => {
        await this.ctx.audioWorklet.addModule(this.opts.workletUrl);
        const node = new g.AudioWorkletNode(this.ctx, 'idn-voice-play', {
          numberOfInputs: 0,
          numberOfOutputs: 1,
          outputChannelCount: [2],
        });
        node.connect(this.ctx.destination);
        node.port.onmessage = (e) => {
          if (e.data && e.data.type === 'stats') {
            this.lastStats = e.data.stats;
            this.hooks.stats(e.data.stats);
          }
        };
        this.player = node;
        if (this.limits) node.port.postMessage({ type: 'limits', ...this.limits });
        for (const [channel, value] of this.volumes) node.port.postMessage({ type: 'volume', channel, value });
        node.port.postMessage({ type: 'muted', value: this.muted });
        this.sweep = setInterval(() => this._sweep(), 10_000);
        if (this.ctx.state === 'running') this._setState('running');
      })();
      this.ready.catch((e) => {
        this.ready = null;
        this.hooks.error(e);
      });
    }
    return this.ready;
  }

  // -------------------------------------------------------------- hearing

  /** A sound frame from the server. Dropped while the output isn't running. */
  receive(f) {
    if (this.state !== 'running' || !this.player || !g.AudioDecoder) return;
    const key = `${f.kind}:${f.talker}:${f.channel}`;
    let d = this.decoders.get(key);
    if (!d) {
      d = this._decoder(key, f);
      if (!d) return;
    }
    d.used = Date.now();
    if (d.pending.length >= MAX_DECODE_QUEUE) return;
    const dur = opusPacketDurationUs(f.packet) ?? 20_000;
    const ts = d.ts;
    d.ts += dur;
    d.pending.push([ts, f.seq]);
    try {
      d.dec.decode(new g.EncodedAudioChunk({ type: 'key', timestamp: ts, duration: dur, data: f.packet }));
    } catch {
      d.pending.pop();
    }
  }

  _decoder(key, f) {
    if (this.decoders.size >= MAX_DECODERS) {
      let oldest = null;
      for (const [k, x] of this.decoders) if (!oldest || x.used < oldest[1].used) oldest = [k, x];
      if (oldest) this._closeDecoder(oldest[0]);
    }
    const stereo = f.kind === KIND_IEM;
    const d = { dec: null, ts: 0, pending: [], used: Date.now() };
    try {
      d.dec = new g.AudioDecoder({
        output: (data) => this._decoded(f.kind, f.talker, f.channel, d, data),
        error: (e) => {
          this.decoders.delete(key);
          this.hooks.error(e);
        },
      });
      d.dec.configure({ codec: 'opus', sampleRate: 48000, numberOfChannels: stereo ? 2 : 1 });
    } catch (e) {
      this.hooks.error(e);
      return null;
    }
    this.decoders.set(key, d);
    return d;
  }

  _decoded(kind, talker, channel, d, data) {
    // Its seq: the pending entry with its timestamp (outputs come in order).
    let seq = null;
    while (d.pending.length) {
      const [ts, s] = d.pending.shift();
      if (ts >= data.timestamp) {
        seq = s;
        break;
      }
    }
    try {
      if (seq === null || !this.player) return;
      const chans = Math.min(kind === KIND_IEM ? 2 : 1, data.numberOfChannels);
      const planes = [];
      for (let c = 0; c < chans; c++) {
        const p = new Float32Array(data.numberOfFrames);
        data.copyTo(p, { planeIndex: c, format: 'f32-planar' });
        planes.push(p);
      }
      this.player.port.postMessage(
        { type: 'frame', kind, talker, channel, seq, planes },
        planes.map((p) => p.buffer),
      );
    } finally {
      data.close();
    }
  }

  _closeDecoder(key) {
    const d = this.decoders.get(key);
    this.decoders.delete(key);
    if (d && d.dec && d.dec.state !== 'closed') {
      try {
        d.dec.close();
      } catch {
        /* closed */
      }
    }
  }

  _sweep() {
    const now = Date.now();
    for (const [k, d] of this.decoders) if (now - d.used > DECODER_IDLE_MS) this._closeDecoder(k);
  }

  replayEnded() {
    for (const [k] of this.decoders) if (k.startsWith('2:')) this._closeDecoder(k);
    if (this.player) this.player.port.postMessage({ type: 'replay_end' });
  }

  /** The site's jitter settings and each channel's: `{startMs, maxMs}`. */
  setLimits(site, channels) {
    this.limits = { site, channels: [...channels] };
    if (this.player) this.player.port.postMessage({ type: 'limits', ...this.limits });
  }

  setVolume(channel, value) {
    this.volumes.set(channel, value);
    if (this.player) this.player.port.postMessage({ type: 'volume', channel, value });
  }

  setMuted(value) {
    this.muted = value;
    if (this.player) this.player.port.postMessage({ type: 'muted', value });
  }

  // -------------------------------------------------------------- the microphone

  _getMic() {
    const md = g.navigator && g.navigator.mediaDevices;
    if (!md || !md.getUserMedia) {
      const e = new Error('no microphone access in this browser (a secure page is needed)');
      e.name = 'NotFoundError';
      return Promise.reject(e);
    }
    return md.getUserMedia({
      audio: {
        echoCancellation: true,
        noiseSuppression: true,
        autoGainControl: true,
        channelCount: 1,
        ...(this.opts.microphone || {}),
      },
    });
  }

  _keepMicStream(stream) {
    if (this.mic && this.mic.stream === stream) return;
    if (this.mic) this._releaseMic();
    this.mic = { stream, ctx: null, source: null, node: null, sink: null };
  }

  /**
   * Starts the microphone for a talk: `onPacket(bytes)` gets each Opus packet. Rejects
   * with the browser's error (NotAllowedError when refused).
   */
  async startMic({ frameMs, onPacket }) {
    clearTimeout(this.releaseTimer);
    this.releaseTimer = null;
    this.onPacket = onPacket;
    if (!g.AudioEncoder || !g.AudioData) {
      const e = new Error('this browser cannot code Opus (WebCodecs AudioEncoder)');
      e.name = 'NotSupportedError';
      throw e;
    }
    this.resumeNow();
    if (!this.ctx) throw new Error('this browser has no Web Audio');
    await this._ensurePlayer();
    if (!this.mic || !this.mic.stream.active) this._keepMicStream(await this._getMic());
    await this._ensureEncoder(frameMs);
    if (!this.mic.node) await this._wireMic();
    this.mic.node.port.postMessage({ type: 'frame_ms', value: this.encoderFrameMs });
    this.mic.node.port.postMessage({ type: 'on', value: true });
  }

  async _wireMic() {
    const m = this.mic;
    let ctx = this.ctx;
    let source;
    try {
      source = ctx.createMediaStreamSource(m.stream);
    } catch (e) {
      // A browser that can't join a microphone at another rate to this context: a
      // context of the microphone's own for capture, converted to 48 kHz in the worklet.
      if (!e || e.name !== 'NotSupportedError') throw e;
      const AC = audioContextClass();
      ctx = new AC();
      await ctx.resume().catch(() => {});
      await ctx.audioWorklet.addModule(this.opts.workletUrl);
      source = ctx.createMediaStreamSource(m.stream);
      m.ctx = ctx;
    }
    const node = new g.AudioWorkletNode(ctx, 'idn-voice-mic', { numberOfInputs: 1, numberOfOutputs: 1, outputChannelCount: [1] });
    // Pulled through a silent gain to the output, so every browser runs it.
    const sink = ctx.createGain();
    sink.gain.value = 0;
    source.connect(node);
    node.connect(sink);
    sink.connect(ctx.destination);
    node.port.onmessage = (e) => this._micFrame(e.data);
    m.source = source;
    m.node = node;
    m.sink = sink;
  }

  async _ensureEncoder(frameMs) {
    if (this.encoder && this.encoder.state !== 'closed' && this.encoderFrameMs === frameMs) return;
    const cfg = await pickEncoderConfig(frameMs);
    if (!cfg) {
      const e = new Error('this browser cannot code Opus (WebCodecs AudioEncoder)');
      e.name = 'NotSupportedError';
      throw e;
    }
    if (!this.encoder || this.encoder.state === 'closed') {
      this.encoder = new g.AudioEncoder({
        output: (chunk) => {
          const b = new Uint8Array(chunk.byteLength);
          chunk.copyTo(b);
          if (this.onPacket) this.onPacket(b);
        },
        error: (e) => {
          this.encoder = null;
          this.hooks.error(e);
        },
      });
    }
    this.encoder.configure(cfg);
    // Opus's own default where the browser takes no frame length.
    this.encoderFrameMs = cfg.opus && cfg.opus.frameDuration ? cfg.opus.frameDuration / 1000 : 20;
  }

  _micFrame(samples) {
    if (!this.encoder || this.encoder.state !== 'configured' || !this.onPacket) return;
    const data = new g.AudioData({
      format: 'f32-planar',
      sampleRate: 48000,
      numberOfFrames: samples.length,
      numberOfChannels: 1,
      timestamp: this.micTs,
      data: samples,
    });
    this.micTs += Math.round((samples.length * 1e6) / 48000);
    try {
      this.encoder.encode(data);
    } finally {
      data.close();
    }
  }

  /** The talk's frame length changed (the server's `talking` said another). */
  async setFrameMs(frameMs) {
    try {
      await this._ensureEncoder(frameMs);
      if (this.mic && this.mic.node) this.mic.node.port.postMessage({ type: 'frame_ms', value: this.encoderFrameMs });
    } catch (e) {
      this.hooks.error(e);
    }
  }

  /** The talk ended: nothing more is coded; the microphone is let go a while later. */
  stopMic() {
    this.onPacket = null;
    if (this.mic && this.mic.node) this.mic.node.port.postMessage({ type: 'on', value: false });
    clearTimeout(this.releaseTimer);
    this.releaseTimer = setTimeout(() => this._releaseMic(), this.opts.releaseMicAfterMs);
  }

  _releaseMic() {
    clearTimeout(this.releaseTimer);
    this.releaseTimer = null;
    const m = this.mic;
    this.mic = null;
    if (!m) return;
    try {
      if (m.source) m.source.disconnect();
      if (m.node) m.node.disconnect();
      if (m.sink) m.sink.disconnect();
    } catch {
      /* gone */
    }
    for (const t of m.stream.getTracks()) t.stop();
    if (m.ctx) m.ctx.close().catch(() => {});
  }

  close() {
    this.onPacket = null;
    this._releaseMic();
    clearInterval(this.sweep);
    for (const k of [...this.decoders.keys()]) this._closeDecoder(k);
    if (this.encoder && this.encoder.state !== 'closed') {
      try {
        this.encoder.close();
      } catch {
        /* closed */
      }
    }
    this.encoder = null;
    if (this.player) this.player.disconnect();
    this.player = null;
    if (this.ctx) this.ctx.close().catch(() => {});
    this.ctx = null;
    this._setState('closed');
  }
}

/** The browser's audio backend, or null where there is no Web Audio (Node.js, a worker). */
export function createBrowserAudio(opts) {
  return audioContextClass() ? new BrowserAudio(opts) : null;
}
