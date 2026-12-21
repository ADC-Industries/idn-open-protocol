// A recordings timeline's two axes (pure): real time (Unix ms) and the playback position
// (ms from the window's start, as played). In the `real` mode they differ by the window's
// start. In the `packed` mode every stretch of silence (before the first clip, between
// clips, after the last) is shortened to at most `gapMs`, and the clips keep their own
// lengths, so clips that overlapped in real time still overlap by as much.
//
// The mapping is piecewise linear and never decreasing: a list of knots (real, position).
// Outside the knots it goes on at one to one. A silence shortened to nothing (`gapMs` 0)
// has no playback length: a position there is the real time where the next clip starts.

/**
 * Overlapping or touching intervals merged, in order.
 * @param {Array<[number, number]>} intervals [start, end] pairs, any order
 * @returns {Array<[number, number]>}
 */
export function unionIntervals(intervals) {
  const xs = intervals
    .filter(([a, b]) => Number.isFinite(a) && Number.isFinite(b))
    .map(([a, b]) => (b < a ? [a, a] : [a, b]))
    .sort((x, y) => x[0] - y[0]);
  const out = [];
  for (const [a, b] of xs) {
    const last = out[out.length - 1];
    if (last && a <= last[1]) last[1] = Math.max(last[1], b);
    else out.push([a, b]);
  }
  return out;
}

export class TimeMap {
  /**
   * @param {ArrayLike<number>} real knots' real times, increasing
   * @param {ArrayLike<number>} pos knots' playback positions, never decreasing
   */
  constructor(real, pos) {
    if (real.length !== pos.length || real.length === 0) throw new RangeError('a time map needs matching knots');
    this.real = Float64Array.from(real);
    this.pos = Float64Array.from(pos);
  }

  /**
   * The map of a window.
   * @param {{intervals?: Array<[number, number]>, sinceMs: number, untilMs: number, gapMs?: number}} o
   *   `gapMs`: the longest silence kept (Infinity, the default: the real mode)
   */
  static build({ intervals = [], sinceMs, untilMs, gapMs = Infinity }) {
    if (!Number.isFinite(sinceMs) || !Number.isFinite(untilMs)) throw new RangeError('a window needs finite times');
    const gap = Math.max(0, gapMs);
    const R = [sinceMs];
    const P = [0];
    let r = sinceMs;
    let p = 0;
    const push = (rr, pp) => {
      if (rr > r) {
        R.push(rr);
        P.push(pp);
        r = rr;
        p = pp;
      }
    };
    if (gap !== Infinity) {
      for (const [a0, b] of unionIntervals(intervals)) {
        if (b <= r) continue;
        const a = Math.max(a0, r);
        if (a > r) push(a, p + Math.min(a - r, gap));
        push(b, p + (b - r));
      }
      if (untilMs > r) push(untilMs, p + Math.min(untilMs - r, gap));
    } else if (untilMs > r) {
      push(untilMs, p + (untilMs - r));
    }
    return new TimeMap(R, P);
  }

  /** A map sent as its knots (from another thread). */
  static from(k) {
    return new TimeMap(k.real, k.pos);
  }

  /** The knots, to send to another thread. */
  knots() {
    return { real: Array.from(this.real), pos: Array.from(this.pos) };
  }

  get sinceMs() {
    return this.real[0];
  }

  /** The last knot's real time (the window's end, or the last clip's end past it). */
  get untilMs() {
    return this.real[this.real.length - 1];
  }

  /** The window's playback length, ms. */
  get durationMs() {
    return this.pos[this.pos.length - 1];
  }

  /** The playback position of a real time. */
  toPlayback(ms) {
    const R = this.real;
    const P = this.pos;
    const n = R.length;
    if (ms <= R[0]) return P[0] + (ms - R[0]);
    if (ms >= R[n - 1]) return P[n - 1] + (ms - R[n - 1]);
    // The last knot at or before `ms`.
    let lo = 0;
    let hi = n - 1;
    while (hi - lo > 1) {
      const mid = (lo + hi) >> 1;
      if (R[mid] <= ms) lo = mid;
      else hi = mid;
    }
    const dr = R[lo + 1] - R[lo];
    return P[lo] + ((ms - R[lo]) * (P[lo + 1] - P[lo])) / dr;
  }

  /** The real time of a playback position. */
  toReal(pos) {
    const R = this.real;
    const P = this.pos;
    const n = R.length;
    if (pos < P[0]) return R[0] + (pos - P[0]);
    if (pos >= P[n - 1]) return R[n - 1] + (pos - P[n - 1]);
    // The last knot at or before `pos`: past a silence shortened to nothing.
    let lo = 0;
    let hi = n - 1;
    while (hi - lo > 1) {
      const mid = (lo + hi) >> 1;
      if (P[mid] <= pos) lo = mid;
      else hi = mid;
    }
    const dp = P[lo + 1] - P[lo];
    if (dp <= 0) return R[lo + 1];
    return R[lo] + ((pos - P[lo]) * (R[lo + 1] - R[lo])) / dp;
  }
}
