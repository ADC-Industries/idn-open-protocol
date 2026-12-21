// What both recording players do on the page's side to get their AudioWorklet going: the
// context (the page's, or one made here and started from a click), the worklet module,
// one player node, messages to it, and letting go of it all. Also the decoding helpers
// they share.

import { awaitStarted, createAudioContext } from './audio.js';
import { VoiceError } from './client.js';

export const errText = (e) => (e && e.message ? e.message : String(e));

/** Bytes as an ArrayBuffer (or a promise of one, for a Blob or a Response). */
export function toArrayBuffer(data) {
  if (data instanceof ArrayBuffer) return data;
  if (ArrayBuffer.isView(data)) return data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength);
  if (data && typeof data.arrayBuffer === 'function') return data.arrayBuffer();
  throw new TypeError('sound() gave neither an ArrayBuffer nor a typed array');
}

/** An encoded file decoded by the context (to the context's rate). */
export function decode(ctx, buf) {
  return new Promise((resolve, reject) => {
    try {
      // The callbacks for browsers whose decodeAudioData gives no promise.
      const p = ctx.decodeAudioData(buf, resolve, reject);
      if (p && typeof p.then === 'function') p.then(resolve, reject);
    } catch (e) {
      reject(e);
    }
  });
}

export class WorkletHost {
  /**
   * @param {{
   *   audioContext?: BaseAudioContext | null,
   *   contextOptions?: object,
   *   destination?: AudioNode | null,
   *   workletUrl: string,
   *   processor: string,
   *   outputChannels: number,
   *   processorOptions?: () => object,
   *   onMessage: (m: any) => void,
   *   onReady: () => void,
   *   onError: (e: VoiceError) => void,
   * }} o
   */
  constructor(o) {
    this.o = o;
    this.ctx = o.audioContext ?? null;
    this.ownCtx = false;
    this.node = null;
    this.started = null;
    this.noAudio = false;
    this.closed = false;
  }

  /** The context made (if none was given) and its start asked for: now, inside a gesture. */
  resumeNow() {
    if (!this.ctx) {
      this.ctx = createAudioContext(this.o.contextOptions);
      this.ownCtx = !!this.ctx;
    }
    if (!this.ctx) return null;
    return this.ctx.state === 'running' ? Promise.resolve() : this.ctx.resume();
  }

  /** The AudioWorklet loaded and the player made (once). */
  start() {
    if (this.started) return this.started;
    this.started = (async () => {
      if (!this.ctx) {
        this.ctx = createAudioContext(this.o.contextOptions);
        this.ownCtx = !!this.ctx;
      }
      const ctx = this.ctx;
      if (!ctx) throw new VoiceError('this browser has no Web Audio', 'no-audio');
      await ctx.audioWorklet.addModule(this.o.workletUrl);
      if (this.closed) return;
      const more = this.o.processorOptions ? this.o.processorOptions() : {};
      const node = new globalThis.AudioWorkletNode(ctx, this.o.processor, {
        numberOfInputs: 0,
        numberOfOutputs: 1,
        outputChannelCount: [this.o.outputChannels],
        processorOptions: { sampleRate: ctx.sampleRate, ...more },
      });
      node.port.onmessage = (e) => this.o.onMessage(e.data);
      node.connect(this.o.destination || ctx.destination);
      this.node = node;
      this.o.onReady();
    })();
    this.started.catch((e) => {
      this.started = null;
      if (e && e.code === 'no-audio') {
        if (this.noAudio) return;
        this.noAudio = true;
      }
      this.o.onError(e instanceof VoiceError ? e : new VoiceError(`the player could not start: ${errText(e)}`, 'engine-failed', { cause: e }));
    });
    return this.started;
  }

  /** From a click: the context started (code `audio-locked` when the browser keeps it stopped), then the player. */
  unlock(timeoutMs) {
    if (this.closed) return Promise.reject(new VoiceError('this player was closed', 'closed'));
    const resumed = this.resumeNow();
    return (async () => {
      if (!this.ctx) throw new VoiceError('this browser has no Web Audio', 'no-audio');
      try {
        await awaitStarted(resumed, timeoutMs);
      } catch (e) {
        throw new VoiceError(e.message, 'audio-locked');
      }
      await this.start();
    })();
  }

  post(m, transfer) {
    if (!this.node) return;
    try {
      if (transfer) this.node.port.postMessage(m, transfer);
      else this.node.port.postMessage(m);
    } catch (e) {
      this.o.onError(new VoiceError(`the player failed: ${errText(e)}`, 'engine-failed', { cause: e }));
    }
  }

  /** The player and a context made here let go of (a context the page gave stays). */
  close() {
    if (this.closed) return;
    this.post({ type: 'close' });
    this.closed = true;
    if (this.node) {
      try {
        this.node.port.onmessage = null;
        this.node.disconnect();
      } catch {
        /* gone */
      }
    }
    this.node = null;
    if (this.ownCtx && this.ctx && typeof this.ctx.close === 'function') this.ctx.close().catch(() => {});
    this.ctx = null;
  }
}
