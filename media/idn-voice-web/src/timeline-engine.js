// The recordings timeline's player (pure: no browser API, so it runs in an AudioWorklet,
// src/timeline-worklet.js, and in tests alike). The page sends it the clips (their times,
// whether each is heard, its level gain), each clip's decoded sound when it has it, and
// the commands; the audio thread pulls the mix, so no clip's start waits for a timer.
// The readers, the stretcher, the fades and the reports are src/engine-core.js's; this
// adds the clips.
//
// - A reader plays the timeline from a position on one axis (real or packed): it mixes
//   the clips under it at their gains (mono).
// - A change of mode starts a new reader at the same real time (a crossfade, no click).
// - Muting a clip, or a new level gain, ramps that clip's gain over `rampMs`.
// - A clip that is heard and whose sound hasn't come holds the playhead where it starts
//   (`buffering`) until it comes or fails; a failed clip is silence.
// - Following the live end (`follow`): at the newest sound's end the playhead waits;
//   while near it (`live`) a silence longer than `gapMs` ahead is skipped.

import { CORE_DEFAULTS, PlayheadEngine } from './engine-core.js';
import { TimeMap } from './timemap.js';

export const ENGINE_DEFAULTS = Object.freeze({
  ...CORE_DEFAULTS,
  listenedAfterMs: 1000,
  gapMs: 250,
});

function emptyKnots() {
  return { real: [0], pos: [0] };
}

/** The first index whose value is at or past `x` (`strict`: past). */
function bound(arr, x, strict) {
  let lo = 0;
  let hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (strict ? arr[mid] <= x : arr[mid] < x) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

export class TimelineEngine extends PlayheadEngine {
  /**
   * @param {{sampleRate: number, post?: (msg: object) => void, settings?: Partial<typeof ENGINE_DEFAULTS>}} o
   */
  constructor({ sampleRate, post, settings = {} }) {
    super({ sampleRate, post, settings, defaults: ENGINE_DEFAULTS, channels: 1 });
    /** @type {Map<unknown, {id: unknown, startMs: number, endMs: number, audible: boolean, failed: boolean, pcm: Float32Array | null, level: number, heardN: number, listened: boolean}>} */
    this.clips = new Map();
    this.maxLen = 0;
    this.ver = 0;
    this.layouts = { real: this._layout(emptyKnots()), packed: this._layout(emptyKnots()) };
    this.mode = 'real';
    this.levelMatch = true;
    this.follow = false;
    this.live = false;
    this.main.layout = this.layouts.real;
  }

  _layoutNow() {
    return this.layouts[this.mode];
  }

  _len(c) {
    return c.pcm ? c.pcm.length : Math.max(0, this._samples(c.endMs - c.startMs));
  }

  _target(c) {
    if (!c.audible || c.failed) return 0;
    return this.levelMatch ? c.level : 1;
  }

  _layout(knots) {
    const map = TimeMap.from(knots);
    const clips = [...this.clips.values()];
    const start = new Float64Array(clips.length);
    clips.forEach((c, i) => {
      start[i] = this._samples(map.toPlayback(c.startMs));
    });
    // The table comes in start order; keep it so even if two starts round together.
    for (let i = 1; i < start.length; i++) if (start[i] < start[i - 1]) start[i] = start[i - 1];
    return { map, clips, start, edgeVer: -1, edge: 0 };
  }

  /** Calls `fn(clip, start, end)` for each clip sounding in [c0, c1) of a layout. */
  _each(L, c0, c1, fn) {
    const st = L.start;
    for (let i = bound(st, c1, false) - 1; i >= 0 && st[i] > c0 - this.maxLen - 1; i--) {
      const c = L.clips[i];
      const e = st[i] + this._len(c);
      if (e > c0) fn(c, st[i], e);
    }
  }

  /** The clips' mix at a reader's position into `blks` (one zeroed plane). */
  _mix(reader, c0, blks) {
    const blk = blks[0];
    const c1 = c0 + blk.length;
    const rampN = this.rampN;
    this._each(reader.layout, c0, c1, (c, s, e) => {
      if (!c.pcm) return;
      const target = this._target(c);
      let g = reader.gains.has(c.id) ? reader.gains.get(c.id) : target;
      if (g === 0 && target === 0) {
        reader.gains.set(c.id, 0);
        return;
      }
      const i0 = Math.max(c0, s);
      const i1 = Math.min(c1, e);
      const step = Math.max(1, g, target) / rampN;
      const pcm = c.pcm;
      for (let t = i0; t < i1; t++) {
        if (g !== target) g = g < target ? Math.min(target, g + step) : Math.max(target, g - step);
        blk[t - c0] += pcm[t - s] * g;
      }
      reader.gains.set(c.id, g);
      if (reader === this.main && this.playing && target > 0) this._heard(c, i1 - i0);
    });
  }

  _heard(c, n) {
    if (c.listened || n <= 0) return;
    c.heardN += n;
    const need = Math.min(this._samples(this.settings.listenedAfterMs), this._len(c));
    if (c.heardN >= need) {
      c.listened = true;
      this.post({ type: 'listened', gen: this.gen, id: c.id, ms: Math.round((c.heardN * 1000) / this.sr) });
    }
  }

  /** The start of the first heard clip in [c0, c1) whose sound hasn't come, or null. */
  _pendingAt(L, c0, c1) {
    let first = null;
    this._each(L, c0, c1, (c, s) => {
      if (c.audible && !c.failed && !c.pcm && (first === null || s < first)) first = s;
    });
    return first;
  }

  _soundingAt(L, c0, c1) {
    let any = false;
    this._each(L, c0, c1, (c) => {
      if (c.audible && !c.failed) any = true;
    });
    return any;
  }

  /** The next heard clip's start after `h`, or null. */
  _nextStart(L, h) {
    for (let i = bound(L.start, h, true); i < L.start.length; i++) {
      const c = L.clips[i];
      if (c.audible && !c.failed) return L.start[i];
    }
    return null;
  }

  /** The newest heard sound's end on a layout. */
  _edge(L) {
    if (L.edgeVer !== this.ver) {
      let e = 0;
      L.clips.forEach((c, i) => {
        if (c.audible && !c.failed) e = Math.max(e, L.start[i] + this._len(c));
      });
      L.edge = e;
      L.edgeVer = this.ver;
    }
    return L.edge;
  }

  /** Holds, the live end and the window's end, before each block. */
  _steer(n) {
    const m = this.main;
    const L = m.layout;
    const h = m.heard();
    const gapN = this._samples(this.settings.gapMs);
    if (m.held === 'buffer') {
      if (this._pendingAt(L, h, h + n) === null) m.held = null;
      return;
    }
    if (m.held === 'live') {
      if (!this.follow || this._soundingAt(L, h, h + n)) {
        m.held = null;
        return;
      }
      const s = this._nextStart(L, h);
      if (s !== null) {
        if (s - h > gapN) this._jump(s);
        else m.held = null;
      }
      return;
    }
    const p = this._pendingAt(L, h, h + n);
    if (p !== null) {
      this._jump(Math.max(h, p), 'buffer');
      return;
    }
    if (this.follow) {
      if (this._soundingAt(L, h, h + n)) return;
      const s = this._nextStart(L, h);
      if (s === null) {
        const edge = this._edge(L);
        if (h >= edge) this._jump(edge, 'live');
      } else if (this.live && s - h > gapN) {
        this._jump(s);
      }
      return;
    }
    if (h >= this._samples(L.map.durationMs)) {
      this.playing = false;
      this.post({ type: 'end', seq: this.seq, gen: this.gen });
      this._report();
    }
  }

  _reportMore(r, posMs) {
    return { realMs: r.layout.map.toReal(posMs) };
  }

  /** The clips' table changed: the playhead keeps its real time. */
  _table(m) {
    const next = new Map();
    for (const t of m.clips) {
      const c = this.clips.get(t.id) || { id: t.id, pcm: null, level: 1, heardN: 0, listened: false };
      c.startMs = t.startMs;
      c.endMs = t.endMs;
      c.audible = !!t.audible;
      c.failed = !!t.failed;
      if (c.failed) c.pcm = null;
      next.set(t.id, c);
    }
    this.clips = next;
    this.maxLen = 0;
    for (const c of next.values()) this.maxLen = Math.max(this.maxLen, this._len(c));
    this.ver++;
    const old = this.main;
    this.layouts = { real: this._layout(m.real), packed: this._layout(m.packed) };
    const L = this.layouts[this.mode];
    const conv = (x) => this._samples(L.map.toPlayback(old.layout.map.toReal((x * 1000) / this.sr)));
    const h = old.heard();
    if (Math.abs(conv(h) - h) <= 1 && Math.abs(conv(old.cursor) - old.cursor) <= 1) old.layout = L;
    else this._jump(conv(h), old.held);
  }

  _closed() {
    this.clips = new Map();
  }

  _apply(m) {
    switch (m.type) {
      case 'reset':
        this.gen = m.gen;
        this.clips = new Map();
        this.maxLen = 0;
        this.ver++;
        this.layouts = { real: this._layout(emptyKnots()), packed: this._layout(emptyKnots()) };
        this._jump(0);
        this.previews = [];
        return true;
      case 'table':
        if (m.gen === this.gen) this._table(m);
        return true;
      case 'pcm': {
        const c = m.gen === this.gen && this.clips.get(m.id);
        if (c && !c.failed) {
          c.pcm = m.pcm;
          c.level = Number.isFinite(m.level) ? m.level : 1;
          this.maxLen = Math.max(this.maxLen, c.pcm.length);
          this.ver++;
        }
        return false;
      }
      case 'gain': {
        // A new level gain for a clip already here: its mix ramps to it.
        const c = m.gen === this.gen && this.clips.get(m.id);
        if (c && Number.isFinite(m.level)) c.level = m.level;
        return false;
      }
      case 'drop': {
        const c = m.gen === this.gen && this.clips.get(m.id);
        if (c) {
          c.pcm = null;
          this.ver++;
        }
        return false;
      }
      case 'failed': {
        const c = m.gen === this.gen && this.clips.get(m.id);
        if (c) {
          c.failed = true;
          c.pcm = null;
          this.ver++;
        }
        return false;
      }
      case 'levelMatch':
        this.levelMatch = !!m.on;
        return false;
      case 'mode': {
        if (m.mode !== 'real' && m.mode !== 'packed') return false;
        const old = this.main;
        const real = old.layout.map.toReal((old.heard() * 1000) / this.sr);
        this.mode = m.mode;
        this._jump(this._samples(this.layouts[this.mode].map.toPlayback(real)), old.held);
        return true;
      }
      case 'follow':
        this.follow = !!m.on;
        return false;
      case 'live':
        this.live = !!m.on;
        return false;
      default:
        return super._apply(m);
    }
  }
}
