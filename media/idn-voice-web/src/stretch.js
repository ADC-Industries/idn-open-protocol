// Playing sound faster or slower with its pitch kept (pure; Float32Array blocks, one or
// more channels): overlap-add with a search for the most similar waveform.
//
// The output is made of frames of `frameMs` (20 ms), each shaped by a Hann window and
// laid half a frame after the one before, so the windows add up to exactly one. Frame k
// nominally takes the input at k × half a frame × speed: faster speeds step through the
// input in bigger hops. Taken exactly there, the frames' waveforms would not line up
// where they overlap and the pitch would warble; so each frame's start is moved by up to
// `searchMs` (7 ms, more than half the period of a low voice) to where its first half
// looks most like what the previous frame's input went on to (the input just after the
// previous frame's first half). Only the overlapping half is compared, by normalised
// cross-correlation, first on every `decimate`-th sample and position, then exactly
// around the best. Silence scores the same everywhere and keeps the nominal place.
//
// With several channels the search runs once, on their sum, and every channel's frame is
// taken from the same place: the channels keep their timing to each other exactly, so a
// stereo image or tracks summed before the stretcher stay phase-locked.
//
// The time kept is exact on average: output sample t stands for input sample
// t × speed (`heard`), whatever the search moved, because each frame's nominal start
// moves on by exactly half a frame × speed. At speed 1.0 a caller bypasses this (and
// `stretch` copies the input): the samples come out bit for bit.

/** The speeds allowed. */
export const SPEED_MIN = 0.5;
export const SPEED_MAX = 2;

/** A speed held to the range allowed; a non-number is 1. */
export function clampSpeed(x) {
  const v = Number(x);
  if (!Number.isFinite(v)) return 1;
  return Math.min(SPEED_MAX, Math.max(SPEED_MIN, v));
}

export class Stretcher {
  /**
   * @param {number} sampleRate
   * @param {{speed?: number, frameMs?: number, searchMs?: number, block?: number, channels?: number}} [opts]
   *   `block`: input samples asked of the source at a time; `channels`: 1 (the default) or more
   */
  constructor(sampleRate, opts = {}) {
    if (!(sampleRate > 0)) throw new RangeError('the sample rate is positive');
    const frameMs = opts.frameMs ?? 20;
    const searchMs = opts.searchMs ?? 7;
    this.sampleRate = sampleRate;
    this.channels = Math.max(1, Math.floor(opts.channels ?? 1));
    this.N = 2 * Math.max(8, Math.round((sampleRate * frameMs) / 2000));
    this.H = this.N / 2;
    this.D = Math.max(1, Math.round((sampleRate * searchMs) / 1000));
    this.decimate = Math.max(1, Math.round(sampleRate / 12000));
    this.block = Math.max(16, opts.block ?? 256);
    this.speed = clampSpeed(opts.speed ?? 1);
    // A periodic Hann window: at half-frame hops the windows add up to exactly one.
    this.win = new Float32Array(this.N);
    for (let i = 0; i < this.N; i++) this.win[i] = 0.5 - 0.5 * Math.cos((2 * Math.PI * i) / this.N);
    // The input kept, one plane a channel: bufs[c][0] is input sample `bufStart`. The
    // search looks at `sbuf`, the channels' sum (the only plane when there is one).
    const size = 4 * this.N + 4 * this.D + 2 * this.block;
    this.bufs = [];
    for (let c = 0; c < this.channels; c++) this.bufs.push(new Float32Array(size));
    this.sbuf = this.channels === 1 ? this.bufs[0] : new Float32Array(size);
    this.bufStart = 0;
    this.bufLen = 0;
    // The next frame: its nominal input start, and the previous frame's actual start.
    this.a = 0;
    this.prev = -1;
    // The previous frame's second half, waiting for the next frame's first.
    this.tails = this.bufs.map(() => new Float32Array(this.H));
    // Output ready: a half frame, standing for the input from `chunkIn` at `chunkRate`.
    this.readys = this.bufs.map(() => new Float32Array(this.H));
    this.readyAt = this.H;
    this.chunkIn = 0;
    this.chunkRate = this.speed;
    /** The input sample (from this stretcher's start) the next output sample stands for. */
    this.heard = 0;
  }

  /** A new speed, from the next frame on (no jump: the frames go on overlapping). */
  setSpeed(x) {
    this.speed = clampSpeed(x);
  }

  /**
   * The input sample (from this stretcher's start) before which every sample the next
   * `n` output samples may read lies: a caller that must have its input ready (sound
   * still loading) checks up to here.
   */
  reach(n) {
    return Math.max(this.bufStart + this.bufLen, Math.ceil(this.heard + (n + this.H) * this.speed) + this.D + this.N + this.block);
  }

  /**
   * Fills `out` with the next output samples. `out` is one Float32Array (one channel) or
   * an array of them, one a channel; `source(block)` gets zeroed blocks in the same shape
   * and fills them with the next input samples (zeros past the end of the input).
   * @param {Float32Array | Float32Array[]} out
   * @param {(block: any) => void} source
   */
  pull(out, source) {
    const many = Array.isArray(out);
    const outs = many ? out : [out];
    if (outs.length !== this.channels) throw new RangeError(`the stretcher has ${this.channels} channel(s)`);
    const src = many ? source : (blks) => source(blks[0]);
    const n = outs[0].length;
    let k = 0;
    while (k < n) {
      if (this.readyAt >= this.H) this._frame(src);
      const len = Math.min(n - k, this.H - this.readyAt);
      for (let c = 0; c < this.channels; c++) outs[c].set(this.readys[c].subarray(this.readyAt, this.readyAt + len), k);
      this.readyAt += len;
      k += len;
      this.heard = this.chunkIn + this.readyAt * this.chunkRate;
    }
  }

  /** The input up to (not including) sample `end` kept. */
  _need(end, source) {
    while (this.bufStart + this.bufLen < end) {
      if (this.bufLen + this.block > this.bufs[0].length) {
        const size = Math.max(this.bufs[0].length * 2, this.bufLen + this.block);
        const grow = (old) => {
          const b = new Float32Array(size);
          b.set(old.subarray(0, this.bufLen));
          return b;
        };
        this.bufs = this.bufs.map(grow);
        this.sbuf = this.channels === 1 ? this.bufs[0] : grow(this.sbuf);
      }
      const at = this.bufLen;
      const blks = this.bufs.map((b) => b.subarray(at, at + this.block));
      for (const b of blks) b.fill(0);
      source(blks);
      if (this.channels > 1) {
        const s = this.sbuf;
        for (let i = 0; i < this.block; i++) {
          let v = 0;
          for (let c = 0; c < this.channels; c++) v += blks[c][i];
          s[at + i] = v;
        }
      }
      this.bufLen += this.block;
    }
  }

  /** The input before sample `from` let go. */
  _forget(from) {
    const k = Math.min(this.bufLen, Math.max(0, Math.floor(from) - this.bufStart));
    if (k <= 0) return;
    for (const b of this.bufs) b.copyWithin(0, k, this.bufLen);
    if (this.channels > 1) this.sbuf.copyWithin(0, k, this.bufLen);
    this.bufStart += k;
    this.bufLen -= k;
  }

  /** The similarity of the input at `q` to the target (normalised cross-correlation). */
  _score(q, t, step) {
    const x = this.sbuf;
    const qo = q - this.bufStart;
    const to = t - this.bufStart;
    let xy = 0;
    let xx = 1e-12;
    for (let i = 0; i < this.H; i += step) {
      const v = x[qo + i];
      xy += v * x[to + i];
      xx += v * v;
    }
    return xy / Math.sqrt(xx);
  }

  /** Where the next frame starts: near its nominal place, most like the target. */
  _search(nominal, source) {
    const target = this.prev + this.H;
    const lo = Math.max(this.bufStart, nominal - this.D);
    const hi = nominal + this.D;
    this._need(Math.max(hi + this.N, target + this.H), source);
    let best = Math.max(lo, nominal);
    let bestScore = this._score(best, target, this.decimate);
    const step = this.decimate;
    for (let q = lo; q <= hi; q += step) {
      const s = this._score(q, target, step);
      if (s > bestScore) {
        bestScore = s;
        best = q;
      }
    }
    if (step > 1) {
      const center = best;
      bestScore = this._score(center, target, 1);
      for (let q = Math.max(lo, center - step + 1); q <= Math.min(hi, center + step - 1); q++) {
        if (q === center) continue;
        const s = this._score(q, target, 1);
        if (s > bestScore) {
          bestScore = s;
          best = q;
        }
      }
    }
    return best;
  }

  _frame(source) {
    const H = this.H;
    const hop = H * this.speed;
    const nominal = Math.round(this.a);
    const p = this.prev < 0 ? nominal : this._search(nominal, source);
    this._need(p + this.N, source);
    const po = p - this.bufStart;
    const w = this.win;
    for (let c = 0; c < this.channels; c++) {
      const x = this.bufs[c];
      const ready = this.readys[c];
      const tail = this.tails[c];
      for (let i = 0; i < H; i++) ready[i] = tail[i] + w[i] * x[po + i];
      for (let i = 0; i < H; i++) tail[i] = w[H + i] * x[po + H + i];
    }
    this.readyAt = 0;
    this.chunkIn = this.a;
    this.chunkRate = this.speed;
    this.prev = p;
    this.a += hop;
    // What the next frame may still read: its target and its search range.
    this._forget(Math.min(p + H, Math.round(this.a) - this.D));
  }
}

/**
 * A whole buffer played at `speed` with its pitch kept: about `input.length / speed`
 * samples. Speed 1.0 is a copy, bit for bit.
 * @param {Float32Array} input
 * @param {number} speed 0.5–2.0
 * @param {number} sampleRate
 * @param {{frameMs?: number, searchMs?: number}} [opts]
 * @returns {Float32Array}
 */
export function stretch(input, speed, sampleRate, opts = {}) {
  const s = clampSpeed(speed);
  if (s === 1) return Float32Array.from(input);
  const st = new Stretcher(sampleRate, { ...opts, speed: s });
  let at = 0;
  const source = (blk) => {
    const k = Math.max(0, Math.min(blk.length, input.length - at));
    if (k > 0) blk.set(input.subarray(at, at + k));
    at += blk.length;
  };
  const out = new Float32Array(Math.ceil(input.length / s));
  st.pull(out, source);
  return out;
}
