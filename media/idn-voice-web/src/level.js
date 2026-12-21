// Loudness matching and waveform summaries for recorded clips (pure).
//
// Level: a simple gated RMS. The clip is cut into blocks (50 ms); blocks quieter than
// `gateDb` are left out (silence between words), then blocks more than `relativeGateDb`
// below the mean of those are left out too (breaths, a far-off background), and the RMS
// of what is left is the clip's level. The gain brings it toward `targetDb`, by at most
// `maxGainDb` up or down, and never so far that the clip's peak passes `ceilingDb`. When
// the server has measured a recording's integrated loudness (LUFS) the caller gives that
// as the level instead; a speech clip's LUFS and its gated RMS in dBFS are close enough
// to share one target.
//
// Waveform: per stretch of time, the lowest and the highest sample (−1..1). A clip's
// summary comes from the server (`peaks` with the entry) or from its decoded sound.

export const LEVEL_DEFAULTS = Object.freeze({
  targetDb: -20,
  maxGainDb: 12,
  ceilingDb: -1,
  gateDb: -50,
  relativeGateDb: -15,
  blockMs: 50,
});

const dbOf = (meanSquare) => 10 * Math.log10(meanSquare);

/**
 * A clip's gated RMS and peak.
 * @param {Float32Array} samples
 * @param {number} sampleRate
 * @param {Partial<typeof LEVEL_DEFAULTS>} [opts]
 * @returns {{rmsDb: number | null, peak: number}} `rmsDb` null: nothing above the gate
 */
export function measureLevel(samples, sampleRate, opts = {}) {
  const o = { ...LEVEL_DEFAULTS, ...opts };
  const size = Math.max(1, Math.round((sampleRate * o.blockMs) / 1000));
  const blocks = [];
  let peak = 0;
  for (let at = 0; at < samples.length; at += size) {
    const end = Math.min(samples.length, at + size);
    let s = 0;
    for (let i = at; i < end; i++) {
      const v = samples[i];
      s += v * v;
      const a = Math.abs(v);
      if (a > peak) peak = a;
    }
    // A short last block counts only if it is at least half a block.
    if (end - at >= size / 2 || at === 0) blocks.push(s / (end - at));
  }
  const loud = blocks.filter((m) => m > 0 && dbOf(m) > o.gateDb);
  if (loud.length === 0) return { rmsDb: null, peak };
  const mean1 = loud.reduce((a, b) => a + b, 0) / loud.length;
  const floor = dbOf(mean1) + o.relativeGateDb;
  const kept = loud.filter((m) => dbOf(m) > floor);
  const mean2 = kept.reduce((a, b) => a + b, 0) / kept.length;
  return { rmsDb: dbOf(mean2), peak };
}

/** The largest magnitude of a block of samples. */
export function peakOf(samples) {
  let peak = 0;
  for (let i = 0; i < samples.length; i++) {
    const a = Math.abs(samples[i]);
    if (a > peak) peak = a;
  }
  return peak;
}

/**
 * The gain (linear) that brings a clip toward the target loudness.
 * @param {{rmsDb: number | null, peak: number}} level
 * @param {Partial<typeof LEVEL_DEFAULTS>} [opts]
 */
export function levelGain(level, opts = {}) {
  const o = { ...LEVEL_DEFAULTS, ...opts };
  if (!level || level.rmsDb === null || !Number.isFinite(level.rmsDb)) return 1;
  const db = Math.min(o.maxGainDb, Math.max(-o.maxGainDb, o.targetDb - level.rmsDb));
  let g = 10 ** (db / 20);
  const ceiling = 10 ** (o.ceilingDb / 20);
  if (level.peak > 0 && level.peak * g > ceiling) g = ceiling / level.peak;
  return g;
}

/**
 * A waveform summary of decoded sound: `perS` (low, high) pairs a second.
 * @param {Float32Array} samples
 * @param {number} sampleRate
 * @param {number} perS
 * @returns {{perS: number, min: Float32Array, max: Float32Array}}
 */
export function summarize(samples, sampleRate, perS) {
  const size = Math.max(1, sampleRate / perS);
  const n = Math.ceil(samples.length / size);
  const min = new Float32Array(n);
  const max = new Float32Array(n);
  for (let k = 0; k < n; k++) {
    const a = Math.floor(k * size);
    const b = Math.min(samples.length, Math.floor((k + 1) * size));
    let lo = 0;
    let hi = 0;
    for (let i = a; i < b; i++) {
      const v = samples[i];
      if (v < lo) lo = v;
      if (v > hi) hi = v;
    }
    min[k] = Math.max(-1, lo);
    max[k] = Math.min(1, hi);
  }
  return { perS, min, max };
}

function base64Bytes(text) {
  if (typeof atob === 'function') {
    const s = atob(text);
    const b = new Uint8Array(s.length);
    for (let i = 0; i < s.length; i++) b[i] = s.charCodeAt(i);
    return b;
  }
  throw new TypeError('no base64 decoder here');
}

/**
 * The server's waveform summary of an entry, in either form:
 * `{per_s, pairs}`: base64 of signed bytes (low0, high0, low1, high1, …; full scale ±127);
 * `{per_s, values}`: magnitudes 0..1 (low = −value, high = value).
 * Null for anything else.
 * @returns {{perS: number, min: Float32Array, max: Float32Array} | null}
 */
export function parsePeaks(peaks) {
  if (!peaks || typeof peaks !== 'object') return null;
  const perS = Number(peaks.per_s);
  if (!(perS > 0)) return null;
  if (typeof peaks.pairs === 'string') {
    let bytes;
    try {
      bytes = base64Bytes(peaks.pairs);
    } catch {
      return null;
    }
    const n = bytes.length >> 1;
    const s = new Int8Array(bytes.buffer, bytes.byteOffset, n * 2);
    const min = new Float32Array(n);
    const max = new Float32Array(n);
    for (let k = 0; k < n; k++) {
      const a = Math.max(-1, s[2 * k] / 127);
      const b = Math.max(-1, s[2 * k + 1] / 127);
      min[k] = Math.min(a, b);
      max[k] = Math.max(a, b);
    }
    return { perS, min, max };
  }
  if (Array.isArray(peaks.values)) {
    const n = peaks.values.length;
    const min = new Float32Array(n);
    const max = new Float32Array(n);
    for (let k = 0; k < n; k++) {
      const v = Math.min(1, Math.abs(Number(peaks.values[k]) || 0));
      min[k] = -v;
      max[k] = v;
    }
    return { perS, min, max };
  }
  return null;
}

/**
 * The lowest and highest of a summary between two times of its clip (ms from the clip's
 * start); a span shorter than one value takes the value it falls in. Past the summary's
 * end: silence.
 */
export function summaryRange(sum, t0, t1) {
  const n = sum.min.length;
  const i0 = Math.max(0, Math.floor((t0 * sum.perS) / 1000));
  const i1 = Math.min(n, Math.max(i0 + 1, Math.ceil((t1 * sum.perS) / 1000)));
  let lo = 0;
  let hi = 0;
  for (let i = i0; i < i1; i++) {
    if (sum.min[i] < lo) lo = sum.min[i];
    if (sum.max[i] > hi) hi = sum.max[i];
  }
  return [lo, hi];
}
