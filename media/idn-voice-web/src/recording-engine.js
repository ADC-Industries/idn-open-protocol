// The multi-track recording's player (pure: no browser API, so it runs in an AudioWorklet,
// src/timeline-worklet.js, and in tests alike). The readers, the stretcher, the fades and
// the reports are src/engine-core.js's; this adds the tracks.
//
// - Every track (or the one mix stream) is cut on the same grid of segments, `segMs`
//   long, and a segment's sound is exactly the samples of its stretch of the grid: track
//   sample t is recording sample t for every track, so summing them keeps them
//   sample-locked whatever was loaded when. The page sends each segment as it is decoded
//   and takes it back when the playhead is far from it.
// - A reader sums the tracks at its position, each at its own left and right gain (the
//   page works out mute, solo, gain, pan and the master gain; a change ramps over
//   `rampMs`). The stretcher, at speeds other than 1.0, runs on that sum, with one search
//   for both channels: every track is stretched the same way.
// - Before each block the player looks at all the input the reader may read for it (the
//   stretcher reads a little ahead): if a track that is heard has no sound there yet, the
//   playhead holds where it is (`buffering`, with the tracks waited for) until every one
//   has come. One clock for all tracks: none plays on while another catches up.
// - A segment whose sound failed comes as silence, so a broken file never holds forever.

import { CORE_DEFAULTS, PlayheadEngine } from './engine-core.js';

/**
 * Decoded sound is kept as 16-bit integers at this scale (full scale is half the range):
 * half the memory of 32-bit floats, with 6 dB of room above full scale for a decoder's
 * overshoot.
 */
export const PCM_SCALE = 16384;
const INV = 1 / PCM_SCALE;

/** The first sample of segment `k` on a grid of `segMs` at `sampleRate`. */
export function segmentStart(k, segMs, sampleRate) {
  return Math.round((k * segMs * sampleRate) / 1000);
}

/** The segment sample `t` falls in. */
export function segmentIndex(t, segMs, sampleRate) {
  let k = Math.max(0, Math.floor((t * 1000) / (segMs * sampleRate)));
  while (k > 0 && segmentStart(k, segMs, sampleRate) > t) k--;
  while (segmentStart(k + 1, segMs, sampleRate) <= t) k++;
  return k;
}

/** A recording's length in samples. */
export function totalSamples(durationMs, sampleRate) {
  return Math.max(0, Math.round((durationMs * sampleRate) / 1000));
}

/** Segment `k`'s length in samples (the last one shorter; past the end, 0). */
export function segmentLength(k, segMs, durationMs, sampleRate) {
  const end = Math.min(segmentStart(k + 1, segMs, sampleRate), totalSamples(durationMs, sampleRate));
  return Math.max(0, end - segmentStart(k, segMs, sampleRate));
}

/** A gain moved toward its target by `count` ramp steps. */
function toward(g, t, step, count) {
  if (g === t) return g;
  return g < t ? Math.min(t, g + step * count) : Math.max(t, g - step * count);
}

export class RecordingEngine extends PlayheadEngine {
  /**
   * @param {{sampleRate: number, post?: (msg: object) => void, settings?: Partial<typeof CORE_DEFAULTS>}} o
   */
  constructor({ sampleRate, post, settings = {} }) {
    super({ sampleRate, post, settings, defaults: CORE_DEFAULTS, channels: 2 });
    /** @type {Array<{id: unknown, ch: number, gl: number, gr: number, hold: boolean, segs: Map<number, Int16Array[] | null>}>} */
    this.tracks = [];
    this.byId = new Map();
    this.segMs = 10_000;
    this.totalN = 0;
  }

  _segStart(k) {
    return segmentStart(k, this.segMs, this.sr);
  }

  _segAt(t) {
    return segmentIndex(t, this.segMs, this.sr);
  }

  /** The tracks' mix at a reader's position into `blks` (zeroed planes, one a channel). */
  _mix(reader, c0, blks) {
    const n = blks[0].length;
    const c1 = Math.min(c0 + n, this.totalN);
    if (c1 <= c0 || this.tracks.length === 0) return;
    const L = blks[0];
    const R = this.ch > 1 ? blks[1] : null;
    const rampN = this.rampN;
    const k0 = this._segAt(c0);
    for (const t of this.tracks) {
      let g = reader.gains.get(t.id);
      if (!g) {
        g = [t.gl, t.gr];
        reader.gains.set(t.id, g);
      }
      let gl = g[0];
      let gr = g[1];
      const tl = t.gl;
      const tr = t.gr;
      if (gl === 0 && gr === 0 && tl === 0 && tr === 0) continue;
      const sl = Math.max(1, gl, tl) / rampN;
      const sr = Math.max(1, gr, tr) / rampN;
      let k = k0;
      let at = c0;
      while (at < c1) {
        const s = this._segStart(k);
        const e = Math.min(c1, this._segStart(k + 1));
        const planes = t.segs.get(k);
        if (planes) {
          const a = planes[0];
          const b = planes.length > 1 ? planes[1] : a;
          const lim = Math.max(at, Math.min(e, s + a.length));
          let i = at;
          // While a gain moves: sample by sample.
          for (; i < lim && (gl !== tl || gr !== tr); i++) {
            if (gl !== tl) gl = gl < tl ? Math.min(tl, gl + sl) : Math.max(tl, gl - sl);
            if (gr !== tr) gr = gr < tr ? Math.min(tr, gr + sr) : Math.max(tr, gr - sr);
            const j = i - s;
            if (R) {
              L[i - c0] += a[j] * gl * INV;
              R[i - c0] += b[j] * gr * INV;
            } else {
              L[i - c0] += a[j] * gl * INV;
            }
          }
          // Steady: the plain sum.
          const kl = gl * INV;
          const kr = gr * INV;
          if (R) {
            for (; i < lim; i++) {
              const j = i - s;
              L[i - c0] += a[j] * kl;
              R[i - c0] += b[j] * kr;
            }
          } else {
            for (; i < lim; i++) L[i - c0] += a[i - s] * kl;
          }
          // A plane shorter than its segment: silence there, the ramp goes on.
          if (e > lim) {
            gl = toward(gl, tl, sl, e - lim);
            gr = toward(gr, tr, sr, e - lim);
          }
        } else {
          gl = toward(gl, tl, sl, e - at);
          gr = toward(gr, tr, sr, e - at);
        }
        at = e;
        k++;
      }
      g[0] = gl;
      g[1] = gr;
    }
  }

  /** The tracks heard whose sound in [a, b) hasn't come (their ids), or null. */
  _pending(a, b) {
    const end = Math.min(b, this.totalN);
    if (a >= end) return null;
    const k0 = this._segAt(a);
    const k1 = this._segAt(end - 1);
    let out = null;
    for (const t of this.tracks) {
      if (!t.hold) continue;
      for (let k = k0; k <= k1; k++) {
        if (!t.segs.has(k)) {
          (out || (out = [])).push(t.id);
          break;
        }
      }
    }
    return out;
  }

  /** Waits for sound, and the recording's end, before each block. */
  _steer(n) {
    const m = this.main;
    const h = m.heard();
    if (m.held === 'buffer') {
      if (this._pending(h, m.reach(n)) === null) m.held = null;
      return;
    }
    if (h >= this.totalN) {
      this.playing = false;
      this.post({ type: 'end', seq: this.seq, gen: this.gen });
      this._report();
      return;
    }
    // Held where it is now, before any track could be read past where its sound ends.
    if (this._pending(h, m.reach(n)) !== null) this._jump(h, 'buffer');
  }

  _reportMore(r) {
    if (r.held !== 'buffer') return {};
    return { waiting: this._pending(r.heard(), r.reach(128)) || [] };
  }

  _closed() {
    this.tracks = [];
    this.byId = new Map();
  }

  _setGains(list) {
    for (const x of list || []) {
      const t = this.byId.get(x.id);
      if (!t) continue;
      t.gl = Number.isFinite(x.gl) ? x.gl : 0;
      t.gr = Number.isFinite(x.gr) ? x.gr : 0;
      t.hold = !!x.hold;
    }
  }

  _apply(m) {
    switch (m.type) {
      case 'reset': {
        this.gen = m.gen;
        this.segMs = m.segMs > 0 ? m.segMs : 10_000;
        this.totalN = totalSamples(m.durationMs || 0, this.sr);
        this.tracks = (m.tracks || []).map((t) => ({ id: t.id, ch: t.channels === 2 ? 2 : 1, gl: 0, gr: 0, hold: false, segs: new Map() }));
        this.byId = new Map(this.tracks.map((t) => [t.id, t]));
        this._setGains(m.tracks);
        const ch = m.channels === 1 ? 1 : 2;
        if (ch !== this.ch) this._setChannels(ch);
        else this._jump(0);
        this.previews = [];
        return true;
      }
      case 'mixer':
        if (m.gen === this.gen) this._setGains(m.tracks);
        // A track now heard may have no sound at the playhead: the check runs at once.
        return true;
      case 'seg': {
        const t = m.gen === this.gen && this.byId.get(m.id);
        if (t) t.segs.set(m.k, m.planes || null);
        return false;
      }
      case 'drop': {
        const t = m.gen === this.gen && this.byId.get(m.id);
        if (t) t.segs.delete(m.k);
        return false;
      }
      default:
        return super._apply(m);
    }
  }
}
