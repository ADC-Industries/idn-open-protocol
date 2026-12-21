// The playhead machinery both recording players share (pure: no browser API, so it runs in
// an AudioWorklet, src/timeline-worklet.js, and in tests alike). What is played (clips on
// a timeline, src/timeline-engine.js; the tracks of a recording, src/recording-engine.js)
// is a subclass's: it mixes its content at a reader's position (`_mix`) and decides,
// before each block, whether the playhead must wait or has reached the end (`_steer`).
//
// - A reader plays the content from a position: it asks the subclass for the mix, then,
//   at a speed other than 1.0, sends the mix through the stretcher (src/stretch.js),
//   which asks the reader for input as it needs it. At 1.0 the mix goes out as it is,
//   bit for bit. The stretcher sits after the mix, so everything mixed is stretched the
//   same way and stays in step.
// - Anything that moves the playhead (a seek, a change between 1.0 and another speed, a
//   wait for sound that hasn't come) starts a new reader at the new place and lets the
//   old one fade out while the new one fades in (`rampMs`): no click. Between two speeds
//   other than 1.0 the stretcher just takes the new speed.
// - Pause and play ramp the whole output; a seek while paused may play a short preview.
// - The output is one or more channels (`ch`); a subclass mixes into as many planes.

import { Stretcher } from './stretch.js';

/** Readers fading out at once at most (fast scrubbing); past it the oldest is cut. */
const MAX_FADING = 4;

export const CORE_DEFAULTS = Object.freeze({
  rampMs: 8,
  reportEveryMs: 20,
  stretchFrameMs: 20,
  stretchSearchMs: 7,
});

/** Soft above about −1 dBFS: many sources together don't wrap. */
function softClip(p) {
  for (let i = 0; i < p.length; i++) {
    const v = p[i];
    if (v > 0.9) p[i] = 0.9 + 0.1 * Math.tanh((v - 0.9) / 0.1);
    else if (v < -0.9) p[i] = -0.9 + 0.1 * Math.tanh((v + 0.9) / 0.1);
  }
}

/** One way through the content: a position, its own gains, and a stretcher. */
export class Reader {
  constructor(engine, pos, speed, layout = null) {
    this.e = engine;
    this.layout = layout;
    this.start = pos;
    this.cursor = pos;
    this.st =
      speed === 1
        ? null
        : new Stretcher(engine.sr, {
            speed,
            channels: engine.ch,
            frameMs: engine.settings.stretchFrameMs,
            searchMs: engine.settings.stretchSearchMs,
          });
    /** @type {Map<unknown, any>} each source's gain as this reader has it now */
    this.gains = new Map();
    this.env = 0;
    this.envTarget = 1;
    /** null, `buffer` (sound hasn't come) or `live` (at the newest sound's end) */
    this.held = null;
    this.source = (blks) => {
      engine._mix(this, this.cursor, blks);
      this.cursor += blks[0].length;
    };
  }

  /** The position (samples) of what is heard now. */
  heard() {
    return this.st ? this.start + this.st.heard : this.cursor;
  }

  /** The input position before which all the next `n` output samples may read lies. */
  reach(n) {
    return this.st ? this.start + this.st.reach(n) : this.cursor + n;
  }

  render(outs) {
    for (const o of outs) o.fill(0);
    if (this.held) return;
    if (this.st) this.st.pull(outs, this.source);
    else this.source(outs);
  }
}

export class PlayheadEngine {
  /**
   * @param {{sampleRate: number, post?: (msg: object) => void, settings?: object, defaults?: object, channels?: number}} o
   */
  constructor({ sampleRate, post, settings = {}, defaults = CORE_DEFAULTS, channels = 1 }) {
    if (!(sampleRate > 0)) throw new RangeError('the sample rate is positive');
    this.sr = sampleRate;
    this.post = post || (() => {});
    this.settings = { ...defaults, ...settings };
    this.ch = Math.max(1, channels);
    this.speed = 1;
    this.playing = false;
    this.master = 0;
    this.seq = 0;
    this.gen = 0;
    this.main = new Reader(this, 0, 1);
    this.fading = [];
    this.previews = [];
    this.clock = 0;
    this.sinceReport = 0;
    this.tmp = [];
    this.closed = false;
  }

  get rampN() {
    return Math.max(1, Math.round((this.settings.rampMs * this.sr) / 1000));
  }

  _samples(ms) {
    return Math.round((ms * this.sr) / 1000);
  }

  /** The layout a new reader plays (a subclass's; null when it has none). */
  _layoutNow() {
    return null;
  }

  _reader(pos, speed) {
    return new Reader(this, pos, speed, this._layoutNow());
  }

  /** The playhead moves: a new reader there fades in, the old one fades out. */
  _jump(pos, held = null) {
    const old = this.main;
    old.envTarget = 0;
    if (!old.held && old.env > 0) {
      this.fading.push(old);
      if (this.fading.length > MAX_FADING) this.fading.shift();
    }
    const r = this._reader(Math.max(0, Math.round(pos)), this.speed);
    r.held = held;
    this.main = r;
  }

  /** A new channel count: the readers start again at once (the content changed anyway). */
  _setChannels(ch) {
    const c = Math.max(1, ch);
    if (c === this.ch) return;
    this.ch = c;
    this.fading = [];
    this.previews = [];
    this.tmp = [];
    this.main = this._reader(0, this.speed);
  }

  _envelope(r, srcs, outs, rampN) {
    const step = 1 / rampN;
    const t = r.envTarget;
    let env = r.env;
    const n = outs[0].length;
    for (let i = 0; i < n; i++) {
      if (env !== t) env = env < t ? Math.min(t, env + step) : Math.max(t, env - step);
      for (let c = 0; c < outs.length; c++) outs[c][i] += srcs[c][i] * env;
    }
    r.env = env;
  }

  /** Scratch planes of `n` samples, made again only when the size or the channels change (no garbage per block). */
  _scratch(n) {
    if (this.tmp.length !== this.ch || this.tmp[0].length !== n) {
      this.tmp = [];
      for (let c = 0; c < this.ch; c++) this.tmp.push(new Float32Array(n));
    }
    return this.tmp;
  }

  /**
   * The next block of the output, one plane a channel (`ch` of them).
   * @param {Float32Array[]} outs
   */
  render(outs) {
    const n = outs[0].length;
    for (const o of outs) o.fill(0);
    if (this.closed) return;
    const tmp = this._scratch(n);
    const rampN = this.rampN;
    if (this.playing || this.master > 0) {
      if (this.playing) this._steer(n);
      for (const r of [this.main, ...this.fading]) {
        if (r.held) continue;
        r.render(tmp);
        this._envelope(r, tmp, outs, rampN);
      }
      this.fading = this.fading.filter((r) => r.env > 0);
      let m = this.master;
      const mt = this.playing ? 1 : 0;
      const step = 1 / rampN;
      for (let i = 0; i < n; i++) {
        if (m !== mt) m = m < mt ? Math.min(mt, m + step) : Math.max(mt, m - step);
        for (const o of outs) o[i] *= m;
      }
      this.master = m;
      this.sinceReport += n;
    } else {
      this.fading = [];
    }
    for (const p of this.previews) {
      p.r.envTarget = p.left > rampN ? 1 : 0;
      p.r.render(tmp);
      this._envelope(p.r, tmp, outs, rampN);
      p.left -= n;
    }
    this.previews = this.previews.filter((p) => p.left > 0 || p.r.env > 0);
    for (const o of outs) softClip(o);
    this.clock += n;
    if (this.sinceReport >= this._samples(this.settings.reportEveryMs)) {
      this.sinceReport = 0;
      this._report();
    }
  }

  /** What a subclass adds to a position report. */
  _reportMore() {
    return {};
  }

  _report() {
    const r = this.main;
    const posMs = (r.heard() * 1000) / this.sr;
    this.post({
      type: 'pos',
      seq: this.seq,
      gen: this.gen,
      posMs,
      playing: this.playing,
      holding: r.held,
      clockMs: (this.clock * 1000) / this.sr,
      ...this._reportMore(r, posMs),
    });
  }

  /** Waits and the content's end, before each block (a subclass's). */
  _steer() {}

  /** A message from the page. */
  handle(m) {
    if (!m || this.closed) return;
    if (m.seq !== undefined) this.seq = m.seq;
    if (this._apply(m)) {
      // Sound missing where the playhead now is: said at once, not a block later.
      if (this.playing) this._steer(1);
      this._report();
    }
  }

  /** Applies a message; true when the playhead may have moved (a report goes). */
  _apply(m) {
    switch (m.type) {
      case 'settings':
        Object.assign(this.settings, m.settings || {});
        return false;
      case 'play':
        this.playing = true;
        return true;
      case 'pause':
        this.playing = false;
        return true;
      case 'seek':
        this._jump(this._samples(m.posMs));
        if (m.previewMs > 0 && !this.playing) {
          const r = this._reader(this.main.start, 1);
          this.previews.push({ r, left: this._samples(m.previewMs) });
          if (this.previews.length > 2) this.previews.shift();
        }
        return true;
      case 'speed': {
        const s = m.speed;
        if (!Number.isFinite(s) || s === this.speed) return true;
        const was = this.speed;
        this.speed = s;
        if ((was === 1) !== (s === 1)) this._jump(this.main.heard(), this.main.held);
        else if (this.main.st) this.main.st.setSpeed(s);
        return true;
      }
      case 'close':
        this.closed = true;
        this.fading = [];
        this.previews = [];
        this._closed();
        return false;
      default:
        return false;
    }
  }

  /** What a subclass lets go of at close. */
  _closed() {}
}
