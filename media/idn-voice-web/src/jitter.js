// One talker's jitter buffer (docs/VOICE-CLIENT.md §7), the browser library's own (the
// native one plays by time): frames kept by `seq` until their turn, one taken a pop. Its
// clock is the frames it gives (each the stream's frame length: 20 ms, or 10 ms), so it follows
// whoever pops and needs no timer. Settings and limits are times, counted in frames of
// the stream's length (rounded up).
//
// - Start: playing begins once the frames waiting reach the target (the channel's
//   `jitter_start_ms`), or once the first has waited that long (a short talk is still
//   heard).
// - A gap with later frames here: the link is reliable, so a missing frame never comes.
//   Play jumps to the next frame here and asks once for concealment (`lost`).
// - Nothing here (an underrun): late, not lost. Concealed in place (`stall`) without
//   moving on. Frames again within a second: a stall, and the target grows by the wait
//   (100 ms at most a stall), up to `jitter_max_ms`. Nothing for a second: the talk
//   ended; quiet, and the target halfway back to its start.
// - Steady: the target shrinks a frame every 5 s played without a stall, not below the
//   start. Frames beyond the target are for the player to catch up on (`excess`).
// - Duplicates and frames after their turn are dropped, counted. Past 60 s waiting the
//   oldest go.
// - Numbers starting again (a new talk or a replay counting from 0): a frame before the
//   next one's turn while nothing waits and the stream is quiet, after a replay's end,
//   or more than the most that may wait before it, starts the stream afresh.
//
// `seq` is the talker's u32 count, compared as serial numbers (it may wrap): kept as a
// larger count extended from the frame expected next.

import { SAMPLES_PER_MS } from './protocol.js';

/** Quiet this long after an underrun is the end of a talk, not a stall, ms. */
export const IDLE_MS = 1000;
/** One stall grows the target by this much at most, ms. */
export const GROW_MAX_MS = 100;
/** A frame's length until the stream's packets say otherwise: 20 ms at 48 kHz. */
export const DEFAULT_UNIT = 960;
/** Sound waiting at most, ms. */
export const MAX_WAIT_MS = 60_000;
/** The target shrinks a frame per this much played without a stall, ms. */
export const SHRINK_EVERY_MS = 5000;
/** The smallest start and maximum taken from the server, ms. */
export const MIN_LIMIT_MS = 10;

const TWO32 = 4294967296;

/** Milliseconds as frames of `unit` samples at 48 kHz, rounded up (at least one). */
export function framesOf(ms, unit) {
  return Math.max(1, Math.ceil((ms * SAMPLES_PER_MS) / Math.max(1, unit)));
}

/**
 * `seq` (u32) extended next to `reference` (an extended count): the nearest count with
 * those low 32 bits, within 2³¹ either way. With no reference, far from 0.
 */
export function extendSeq(seq, reference) {
  if (reference === null || reference === undefined) return TWO32 + seq;
  const d = ((seq >>> 0) - (reference % TWO32)) | 0;
  return reference + d;
}

export class Jitter {
  /**
   * @param {number} startMs the channel's `jitter_start_ms`
   * @param {number} maxMs the channel's `jitter_max_ms`
   * @param {{maxWaitMs?: number, shrinkEveryMs?: number}} [opts]
   */
  constructor(startMs, maxMs, opts = {}) {
    this.maxWaitMs = opts.maxWaitMs ?? MAX_WAIT_MS;
    this.shrinkEveryMs = opts.shrinkEveryMs ?? SHRINK_EVERY_MS;
    /** @type {Map<number, {payload: unknown, samples: number}>} by extended seq */
    this.q = new Map();
    this.next = null;
    this.last = null;
    this.state = 'idle'; // idle | priming | playing | stalled
    this.waited = 0;
    this.steady = 0;
    this.unit = DEFAULT_UNIT;
    this.ended = false;
    this.counters = { packets: 0, duplicates: 0, late: 0, lost: 0, stalls: 0, dropped: 0 };
    this.startMs = Math.max(MIN_LIMIT_MS, startMs);
    this.maxMs = Math.max(this.startMs, maxMs);
    this.start = this.count(this.startMs);
    this.max = Math.max(this.count(this.maxMs), this.start);
    this.target = this.start;
  }

  /** `ms` as frames of this stream's length. */
  count(ms) {
    return framesOf(ms, this.unit);
  }

  /** New settings (a channel's changed); the target kept within them. */
  setLimits(startMs, maxMs) {
    this.startMs = Math.max(MIN_LIMIT_MS, startMs);
    this.maxMs = Math.max(this.startMs, maxMs);
    this.start = this.count(this.startMs);
    this.max = Math.max(this.count(this.maxMs), this.start);
    this.target = Math.min(Math.max(this.target, this.start), this.max);
  }

  /** The stream's frames are `samples` long: settings and target counted again. */
  setUnit(samples) {
    if (!samples || samples === this.unit) return;
    const targetMs = (this.target * this.unit) / SAMPLES_PER_MS;
    this.unit = samples;
    this.start = this.count(this.startMs);
    this.max = Math.max(this.count(this.maxMs), this.start);
    this.target = Math.min(Math.max(this.count(targetMs), this.start), this.max);
    this.steady = 0;
  }

  /** Frames waiting at most. */
  maxFrames() {
    return this.count(this.maxWaitMs);
  }

  _extend(seq) {
    return extendSeq(seq, this.next ?? this.last);
  }

  _reset() {
    this.q.clear();
    this.next = null;
    this.last = null;
    this.state = 'idle';
    this.waited = 0;
    this.ended = false;
  }

  /** A replay's last frame came: the next frame may count from 0 again. */
  end() {
    this.ended = true;
  }

  _firstKey() {
    let k = null;
    for (const x of this.q.keys()) if (k === null || x < k) k = x;
    return k;
  }

  /**
   * A frame came.
   * @param {number} seq the frame's u32 seq
   * @param {unknown} payload kept and given back by `pop`
   * @param {number} [samples] its length at 48 kHz (the stream's unit follows it)
   */
  push(seq, payload, samples) {
    if (samples) this.setUnit(samples);
    if (this.ended && this.q.size === 0) this._reset();
    let s = this._extend(seq);
    if (this.next !== null && s < this.next) {
      const quiet = this.q.size === 0 && (this.state === 'idle' || this.state === 'stalled');
      if (quiet || this.next - s > this.maxFrames()) {
        this._reset();
        s = this._extend(seq);
      } else {
        this.counters.late++;
        return;
      }
    }
    if (this.q.has(s)) {
      this.counters.duplicates++;
      return;
    }
    this.counters.packets++;
    this.q.set(s, { payload, samples: samples || this.unit });
    this.last = this.last === null ? s : Math.max(this.last, s);
    const most = this.maxFrames();
    while (this.q.size > most) {
      const k = this._firstKey();
      this.q.delete(k);
      this.counters.dropped++;
      if (this.next !== null && this.next <= k) this.next = k + 1;
    }
    if (this.state === 'idle') {
      this.state = 'priming';
      this.waited = 0;
    }
  }

  /**
   * The next frame's turn:
   * - `{type: 'silence'}`: nothing (not started, or the talk ended);
   * - `{type: 'play', payload, samples}`: this frame;
   * - `{type: 'lost', next}`: a frame lost; conceal it (`next` is the frame played after
   *   it, for decoders that can use its redundancy);
   * - `{type: 'stall', n}`: nothing yet; conceal while the player allows (the `n`th frame
   *   of this wait); play waits.
   */
  pop() {
    switch (this.state) {
      case 'idle':
        return { type: 'silence' };
      case 'priming': {
        this.waited++;
        if (this.q.size >= this.target || this.waited >= this.target) {
          this.next = this._firstKey();
          this.state = 'playing';
          return this._play();
        }
        return { type: 'silence' };
      }
      case 'playing':
        return this._play();
      case 'stalled': {
        const first = this._firstKey();
        if (first === null) {
          this.waited++;
          if (this.waited > this.count(IDLE_MS)) {
            // The talk ended: quiet, the target halfway back to its start.
            this.state = 'idle';
            this.next = null;
            this.last = null;
            this.target = this.start + Math.floor((this.target - this.start) / 2);
            return { type: 'silence' };
          }
          return { type: 'stall', n: this.waited };
        }
        // Frames again within the second: a stall. Play on from the first that came.
        this.counters.stalls++;
        const grow = Math.min(this.waited, this.count(GROW_MAX_MS));
        this.target = Math.min(this.target + grow, this.max);
        this.steady = 0;
        if (this.next !== null && first > this.next) this.counters.lost += first - this.next;
        this.next = first;
        this.state = 'playing';
        return this._play();
      }
      default:
        return { type: 'silence' };
    }
  }

  _play() {
    if (this.next === null) {
      this.state = 'idle';
      return { type: 'silence' };
    }
    const f = this.q.get(this.next);
    if (f) {
      this.q.delete(this.next);
      this.next++;
      this.steady++;
      if (this.steady >= this.count(this.shrinkEveryMs)) {
        this.steady = 0;
        this.target = Math.max(this.target - 1, this.start);
      }
      return { type: 'play', payload: f.payload, samples: f.samples };
    }
    const k = this._firstKey();
    if (k !== null) {
      // A gap: jumped, concealed once.
      this.counters.lost += k - this.next;
      this.next = k;
      return { type: 'lost', next: this.q.get(k).payload };
    }
    this.state = 'stalled';
    this.waited = 1;
    return { type: 'stall', n: 1 };
  }

  /** Frames waiting beyond the target (to catch up on). */
  excess() {
    return Math.max(0, this.q.size - this.target);
  }

  /** Frames waiting. */
  waiting() {
    return this.q.size;
  }

  waitingMs() {
    return (this.q.size * this.unit) / SAMPLES_PER_MS;
  }

  targetMs() {
    return (this.target * this.unit) / SAMPLES_PER_MS;
  }

  excessMs() {
    return (this.excess() * this.unit) / SAMPLES_PER_MS;
  }

  /** Nothing waiting and not playing. */
  idle() {
    return this.state === 'idle';
  }
}
