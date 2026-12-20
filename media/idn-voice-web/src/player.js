// Playing what was heard, by the native client library's rules: one stream per (kind,
// talker, channel), each with its jitter buffer, mixed at 48 kHz into stereo, each
// channel at its own volume. Pure: no browser API, so it runs in an AudioWorklet and in
// tests alike. Frames come in decoded (the decoder runs where WebCodecs is: the page).
//
// - Concealment: a frame lost, or a stall of up to 100 ms, is filled from the last frame
//   played, mirrored at the joint and fading (there is no decoder here to conceal).
// - Catching up (a burst after a drop, a stall's growth): while frames beyond the target
//   wait, a frame that is near silent is skipped (at most 4 in one go); past 100 ms
//   beyond, two frames are played as one, the first fading into the second, at most one
//   in 4 (about 1.25×).

import { Jitter } from './jitter.js';
import { SAMPLES_PER_MS } from './protocol.js';

/** A stall is concealed this long, then quiet, ms. */
export const STALL_CONCEAL_MS = 100;
/** Speech is sped up past this much beyond the target, ms. */
export const SPLICE_EXCESS_MS = 100;
/** Frames played per splice at most. */
export const SPLICE_EVERY = 4;
/** RMS below which a frame is silent for skipping (about -50 dBFS). */
export const SILENT_RMS = 0.003;
/** Silent frames skipped in one go at most. */
export const SKIP_MAX = 4;
/** Streams decoded at once at most; past it the one quiet longest goes. */
export const MAX_STREAMS = 32;
/** A stream idle this long is let go, ms. */
export const FORGET_MS = 30_000;

function rms(planes) {
  let s = 0;
  let n = 0;
  for (const p of planes) {
    for (let i = 0; i < p.length; i++) s += p[i] * p[i];
    n += p.length;
  }
  return n ? Math.sqrt(s / n) : 0;
}

/** One stream played: its jitter buffer and the frame being played. */
export class StreamPlayer {
  /**
   * @param {{startMs: number, maxMs: number}} limits
   * @param {number} channels 1, or 2 for an IEM channel's stereo
   */
  constructor(limits, channels = 1) {
    this.jitter = new Jitter(limits.startMs, limits.maxMs);
    this.channels = channels;
    this.pcm = null; // Float32Array[] being played
    this.at = 0;
    this.heard = false;
    this.last = null; // the last frame played, for concealment
    this.concealGain = 1;
    this.sinceSplice = SPLICE_EVERY;
    this.idleFor = 0; // samples
    this.skipped = 0;
    this.spliced = 0;
  }

  /** A decoded frame came. */
  push(seq, planes) {
    this.idleFor = 0;
    this.jitter.push(seq, planes, planes[0].length);
  }

  idle() {
    return this.jitter.idle() && this.pcm === null;
  }

  _silence() {
    return Array.from({ length: this.channels }, () => new Float32Array(this.jitter.unit));
  }

  _conceal() {
    if (!this.last) {
      this.heard = false;
      return this._silence();
    }
    // The last frame mirrored (no jump at the joint), fading by half over each frame.
    const g0 = this.concealGain;
    const g1 = g0 / 2;
    this.concealGain = g1;
    const out = this.last.map((p) => {
      const n = p.length;
      const o = new Float32Array(n);
      for (let i = 0; i < n; i++) o[i] = p[n - 1 - i] * (g0 + ((g1 - g0) * i) / n);
      return o;
    });
    this.last = out;
    this.heard = true;
    return out;
  }

  /** What a pop says, as a frame of samples. */
  _frame(p) {
    switch (p.type) {
      case 'play':
        this.heard = true;
        this.concealGain = 1;
        this.last = p.payload;
        return p.payload;
      case 'lost':
        return this._conceal();
      case 'stall':
        if (p.n <= this.jitter.count(STALL_CONCEAL_MS)) return this._conceal();
        this.heard = false;
        this.last = null;
        return this._silence();
      default:
        this.heard = false;
        this.last = null;
        return this._silence();
    }
  }

  _refill() {
    this.at = 0;
    const p = this.jitter.pop();
    this.pcm = this._frame(p);
    if (p.type !== 'play') return;
    this.sinceSplice++;
    if (this.jitter.excess() === 0) return;
    // Behind: silent frames go while more than the target waits.
    let skipped = 0;
    while (rms(this.pcm) < SILENT_RMS && this.jitter.excess() > 0 && skipped < SKIP_MAX) {
      const q = this.jitter.pop();
      this.pcm = this._frame(q);
      skipped++;
      this.skipped++;
      if (q.type !== 'play') return;
    }
    // Further behind: two frames as one, the first fading into the second.
    if (this.jitter.excessMs() >= SPLICE_EXCESS_MS && this.sinceSplice >= SPLICE_EVERY) {
      const q = this.jitter.pop();
      if (q.type === 'play') {
        const b = this._frame(q);
        this.pcm = this.pcm.map((a, c) => {
          const bb = b[Math.min(c, b.length - 1)];
          if (a.length !== bb.length) {
            const o = new Float32Array(a.length + bb.length);
            o.set(a);
            o.set(bb, a.length);
            return o;
          }
          const o = new Float32Array(a.length);
          for (let i = 0; i < a.length; i++) {
            const w = i / a.length;
            o[i] = a[i] * (1 - w) + bb[i] * w;
          }
          return o;
        });
        this.sinceSplice = 0;
        this.spliced++;
      } else {
        this._frame(q);
      }
    }
  }

  /**
   * Adds the next `n` samples into `out` (stereo planes), times `gain`.
   * @param {Float32Array[]} out
   * @param {number} gain
   */
  mixInto(out, gain) {
    const n = out[0].length;
    let k = 0;
    while (k < n) {
      if (this.pcm === null || this.at >= this.pcm[0].length) {
        if (this.jitter.idle()) {
          this.pcm = null;
          this.idleFor += n - k;
          return;
        }
        this._refill();
      }
      const len = Math.min(n - k, this.pcm[0].length - this.at);
      if (this.heard && gain !== 0) {
        for (let c = 0; c < out.length; c++) {
          const src = this.pcm[Math.min(c, this.pcm.length - 1)];
          const dst = out[c];
          for (let i = 0; i < len; i++) dst[k + i] += src[this.at + i] * gain;
        }
      }
      this.at += len;
      k += len;
    }
  }
}

/** Every stream heard, mixed. */
export class Mixer {
  constructor() {
    /** @type {Map<string, {player: StreamPlayer, channel: number}>} */
    this.streams = new Map();
    this.site = { startMs: 200, maxMs: 2000 };
    /** @type {Map<number, {startMs: number, maxMs: number}>} */
    this.channelLimits = new Map();
    /** @type {Map<number, number>} */
    this.volumes = new Map();
    this.muted = false;
    this.volume = 1;
  }

  limits(channel) {
    return this.channelLimits.get(channel) ?? this.site;
  }

  /** The site's jitter settings and each channel's. */
  setLimits(site, channels) {
    if (site) this.site = { startMs: site.startMs, maxMs: site.maxMs };
    if (channels) this.channelLimits = new Map(channels);
    for (const s of this.streams.values()) {
      const l = this.limits(s.channel);
      s.player.jitter.setLimits(l.startMs, l.maxMs);
    }
  }

  setVolume(channel, v) {
    if (Number.isFinite(v)) this.volumes.set(channel, Math.min(4, Math.max(0, v)));
  }

  /** A replay ended: its stream's next frames may count from 0 again. */
  replayEnded() {
    for (const [k, s] of this.streams) if (k.startsWith('2:')) s.player.jitter.end();
  }

  /** A decoded frame of a stream. */
  push(kind, talker, channel, seq, planes) {
    const key = `${kind}:${talker}:${channel}`;
    let s = this.streams.get(key);
    if (!s) {
      if (this.streams.size >= MAX_STREAMS) {
        let worst = null;
        for (const [k, x] of this.streams) {
          const score = (x.player.jitter.idle() ? 1e12 : 0) + x.player.idleFor;
          if (worst === null || score > worst.score) worst = { k, score };
        }
        if (worst) this.streams.delete(worst.k);
      }
      s = { player: new StreamPlayer(this.limits(channel), kind === 3 ? 2 : 1), channel };
      this.streams.set(key, s);
    }
    s.player.push(seq, planes);
  }

  /** The next samples of the mix into `out` (planes, 48 kHz), held under full scale. */
  pull(out) {
    for (const p of out) p.fill(0);
    for (const [k, s] of this.streams) {
      const gain = this.muted ? 0 : this.volume * (this.volumes.get(s.channel) ?? 1);
      s.player.mixInto(out, gain);
      if (s.player.idle() && s.player.idleFor > FORGET_MS * SAMPLES_PER_MS) this.streams.delete(k);
    }
    for (const p of out) {
      for (let i = 0; i < p.length; i++) {
        const v = p[i];
        // Soft above about -1 dBFS: talkers together don't wrap.
        if (v > 0.9) p[i] = 0.9 + 0.1 * Math.tanh((v - 0.9) / 0.1);
        else if (v < -0.9) p[i] = -0.9 + 0.1 * Math.tanh((v + 0.9) / 0.1);
      }
    }
  }

  /** What the mixer reports: streams, and the most waiting in any, with its target. */
  stats() {
    const st = { streams: this.streams.size, bufferedMs: 0, targetMs: 0, lost: 0, stalls: 0, late: 0, duplicates: 0, dropped: 0, skipped: 0, spliced: 0 };
    for (const s of this.streams.values()) {
      const j = s.player.jitter;
      st.lost += j.counters.lost;
      st.stalls += j.counters.stalls;
      st.late += j.counters.late;
      st.duplicates += j.counters.duplicates;
      st.dropped += j.counters.dropped;
      st.skipped += s.player.skipped;
      st.spliced += s.player.spliced;
      if (j.waitingMs() >= st.bufferedMs) {
        st.bufferedMs = j.waitingMs();
        st.targetMs = j.targetMs();
      }
    }
    return st;
  }
}
