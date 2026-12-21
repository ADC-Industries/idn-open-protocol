// The time-stretcher, the timeline's two axes, and the level and waveform helpers (pure).
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { LEVEL_DEFAULTS, levelGain, measureLevel, parsePeaks, summarize, summaryRange } from '../src/level.js';
import { Stretcher, clampSpeed, stretch } from '../src/stretch.js';
import { TimeMap, unionIntervals } from '../src/timemap.js';

const SR = 48000;

function sine(freq, seconds, amp = 0.5, sr = SR) {
  const x = new Float32Array(Math.round(sr * seconds));
  for (let i = 0; i < x.length; i++) x[i] = amp * Math.sin((2 * Math.PI * freq * i) / sr);
  return x;
}

/** The frequency from rising zero crossings over the middle 60 %. */
function frequency(y, sr = SR) {
  const a = Math.floor(y.length * 0.2);
  const b = Math.floor(y.length * 0.8);
  let first = -1;
  let last = -1;
  let n = 0;
  for (let i = a + 1; i < b; i++) {
    if (y[i - 1] < 0 && y[i] >= 0) {
      const t = i - 1 + -y[i - 1] / (y[i] - y[i - 1]);
      if (first < 0) first = t;
      last = t;
      n++;
    }
  }
  return ((n - 1) * sr) / (last - first);
}

// ---------------------------------------------------------------- the stretcher

test('stretch: the output length is the input length over the speed, within 1 %', () => {
  const x = sine(220, 2);
  for (const s of [0.5, 0.75, 1.25, 1.5, 2]) {
    const y = stretch(x, s, SR);
    const want = x.length / s;
    assert.ok(Math.abs(y.length - want) / want < 0.01, `speed ${s}: ${y.length} for ${want}`);
  }
});

test('stretch: a 220 Hz sine keeps its frequency within 1 % at 0.5×, 1.5× and 2×', () => {
  const x = sine(220, 2);
  for (const s of [0.5, 1.5, 2]) {
    const f = frequency(stretch(x, s, SR));
    assert.ok(Math.abs(f - 220) / 220 < 0.01, `speed ${s}: ${f.toFixed(2)} Hz`);
  }
});

test('stretch: the level holds (no dips where frames overlap)', () => {
  const y = stretch(sine(220, 1, 0.5), 1.5, SR);
  // RMS of each 10 ms past the first frame stays near a 0.5 sine's (0.354).
  for (let at = 960; at + 480 <= y.length - 960; at += 480) {
    let s = 0;
    for (let i = at; i < at + 480; i++) s += y[i] * y[i];
    const rms = Math.sqrt(s / 480);
    assert.ok(rms > 0.3 && rms < 0.4, `rms ${rms} at ${at}`);
  }
});

test('stretch: speed 1.0 is the input bit for bit', () => {
  const x = new Float32Array(10_000);
  for (let i = 0; i < x.length; i++) x[i] = Math.sin(i * 0.37) * 0.8 + ((i * 7919) % 13) / 100;
  const y = stretch(x, 1, SR);
  assert.notEqual(y, x, 'a copy');
  assert.deepEqual(Buffer.from(y.buffer), Buffer.from(x.buffer));
});

test('stretch: no NaN from silence, noise, a click or a buffer shorter than a frame', () => {
  const noise = new Float32Array(SR);
  let seed = 1;
  for (let i = 0; i < noise.length; i++) {
    seed = (seed * 1103515245 + 12345) & 0x7fffffff;
    noise[i] = seed / 0x7fffffff - 0.5;
  }
  const click = new Float32Array(SR);
  click[1000] = 1;
  for (const x of [new Float32Array(SR), noise, click, new Float32Array(50).fill(0.3), new Float32Array(0)]) {
    for (const s of [0.5, 1.3, 2]) {
      const y = stretch(x, s, SR);
      assert.ok(!y.some((v) => !Number.isFinite(v)), `speed ${s}, ${x.length} samples`);
    }
  }
});

test('the streaming stretcher: speed changes in flight, `heard` follows the input', () => {
  const x = sine(220, 3);
  let at = 0;
  const source = (blk) => {
    const k = Math.max(0, Math.min(blk.length, x.length - at));
    if (k) blk.set(x.subarray(at, at + k));
    at += blk.length;
  };
  const st = new Stretcher(SR, { speed: 1.5 });
  const out = new Float32Array(128);
  for (let i = 0; i < 100; i++) st.pull(out, source);
  assert.ok(Math.abs(st.heard - 12800 * 1.5) < 2, `${st.heard}`);
  st.setSpeed(0.5);
  const before = st.heard;
  const y = new Float32Array(48000);
  st.pull(y, source);
  // A frame at the old speed may still be in the output, then the new speed.
  assert.ok(Math.abs(st.heard - before - 24000) < 480, `${st.heard - before}`);
  assert.ok(Math.abs(frequency(y) - 220) / 220 < 0.01);
  assert.equal(clampSpeed(5), 2);
  assert.equal(clampSpeed(0.1), 0.5);
  assert.equal(clampSpeed('x'), 1);
});

test('the stretcher with two channels: one search for both, so they stay locked to each other', () => {
  // Left a 220 Hz sine, right the same at half the level plus a 330 Hz one: each keeps its
  // own pitch, and the right's 220 Hz part stays exactly half the left (same frames, same places).
  const l = sine(220, 2);
  const extra = sine(330, 2, 0.2);
  const r = new Float32Array(l.length);
  for (let i = 0; i < l.length; i++) r[i] = 0.5 * l[i] + extra[i];
  const run = (planes, speed) => {
    const st = new Stretcher(SR, { speed, channels: planes.length });
    let at = 0;
    const source = (blks) => {
      const k = Math.max(0, Math.min(blks[0].length, planes[0].length - at));
      if (k) blks.forEach((b, c) => b.set(planes[c].subarray(at, at + k)));
      at += blks[0].length;
    };
    const outs = planes.map(() => new Float32Array(Math.ceil(planes[0].length / speed)));
    st.pull(outs, source);
    return { outs, st };
  };
  for (const speed of [0.5, 1.5, 2]) {
    const { outs } = run([l, r], speed);
    assert.ok(Math.abs(frequency(outs[0]) - 220) / 220 < 0.01, `left at ${speed}`);
    // The same input in both channels: identical output, sample for sample.
    const same = run([l, l], speed).outs;
    assert.deepEqual(Buffer.from(same[0].buffer), Buffer.from(same[1].buffer), `identical at ${speed}`);
    // A channel that is minus the other comes out minus the other.
    const neg = Float32Array.from(l, (v) => -v);
    const opp = run([l, neg], speed).outs;
    let worst = 0;
    for (let i = 0; i < opp[0].length; i++) worst = Math.max(worst, Math.abs(opp[0][i] + opp[1][i]));
    assert.ok(worst < 1e-6, `opposite at ${speed}: ${worst}`);
  }
  assert.throws(() => new Stretcher(SR, { channels: 2 }).pull(new Float32Array(8), () => {}), RangeError);
});

test('the stretcher says how far ahead it may read', () => {
  const st = new Stretcher(SR, { speed: 2 });
  let read = 0;
  const source = (blk) => {
    read += blk.length;
  };
  const before = st.reach(128);
  st.pull(new Float32Array(128), source);
  assert.ok(read <= before, `read ${read}, said ${before}`);
  for (let i = 0; i < 50; i++) {
    const r = st.reach(128);
    st.pull(new Float32Array(128), source);
    assert.ok(read <= r, `read ${read}, said ${r}`);
  }
});

// ---------------------------------------------------------------- the axes

test('intervals: overlapping and touching ones merge', () => {
  assert.deepEqual(unionIntervals([[5, 7], [0, 2], [1, 3], [3, 4], [10, 9]]), [[0, 4], [5, 7], [10, 10]]);
});

test('the real axis: the window start is position 0, one to one', () => {
  const m = TimeMap.build({ intervals: [[1000, 2000]], sinceMs: 0, untilMs: 10_000 });
  assert.equal(m.durationMs, 10_000);
  assert.equal(m.toPlayback(1500), 1500);
  assert.equal(m.toReal(7000), 7000);
});

test('the packed axis: silence shortened, clips keep their lengths and their overlaps', () => {
  // Window 0–60 s; clips 10–12 s, 11–14 s (overlap 1 s), 30–31 s; silence at most 250 ms.
  const m = TimeMap.build({
    intervals: [
      [10_000, 12_000],
      [11_000, 14_000],
      [30_000, 31_000],
    ],
    sinceMs: 0,
    untilMs: 60_000,
    gapMs: 250,
  });
  assert.equal(m.toPlayback(0), 0);
  assert.equal(m.toPlayback(10_000), 250);
  assert.equal(m.toPlayback(11_000), 1250);
  // The two that overlapped still overlap by 1 s: the second starts 1 s after the first.
  assert.equal(m.toPlayback(11_000) - m.toPlayback(10_000), 1000);
  assert.equal(m.toPlayback(14_000), 4250);
  assert.equal(m.toPlayback(30_000), 4500);
  assert.equal(m.toPlayback(31_000), 5500);
  assert.equal(m.durationMs, 5750);
  // Within a shortened silence: linear.
  assert.equal(m.toPlayback(22_000), 4250 + 125);
  // And back.
  for (const t of [0, 5000, 10_000, 10_500, 11_000, 13_999, 22_000, 30_500, 60_000]) {
    assert.ok(Math.abs(m.toReal(m.toPlayback(t)) - t) < 1e-6, `${t}`);
  }
  // Knots travel to another thread and come back the same.
  const m2 = TimeMap.from(m.knots());
  assert.equal(m2.toPlayback(30_500), m.toPlayback(30_500));
  // Short silences are kept whole.
  const k = TimeMap.build({ intervals: [[100, 200], [300, 400]], sinceMs: 0, untilMs: 400, gapMs: 250 });
  assert.equal(k.toPlayback(300), 300);
});

test('the packed axis with silence shortened to nothing; outside the window: one to one', () => {
  const m = TimeMap.build({ intervals: [[1000, 2000], [5000, 6000]], sinceMs: 0, untilMs: 8000, gapMs: 0 });
  assert.equal(m.durationMs, 2000);
  assert.equal(m.toPlayback(3000), 1000);
  // A position at a silence: the next clip's start.
  assert.equal(m.toReal(1000), 5000);
  assert.equal(m.toReal(0), 1000);
  assert.equal(m.toPlayback(9000), 3000);
  assert.equal(m.toPlayback(-500), -500);
  assert.equal(m.toReal(2500), 8500);
});

// ---------------------------------------------------------------- level and waveform

test('level match: a quiet clip brought up to −20 dBFS, a loud one down', () => {
  // A sine at 0.05 peak: RMS 0.0354, −29 dBFS: up by 9 dB.
  const quiet = measureLevel(sine(300, 1, 0.05), SR);
  assert.ok(Math.abs(quiet.rmsDb - 20 * Math.log10(0.05 / Math.SQRT2)) < 0.01);
  const gq = levelGain(quiet);
  assert.ok(Math.abs(20 * Math.log10(gq) - (-20 - quiet.rmsDb)) < 0.01, `${20 * Math.log10(gq)}`);
  // A sine at 0.5: −9 dBFS: down by 11 dB.
  const g = levelGain(measureLevel(sine(300, 1, 0.5), SR));
  assert.ok(Math.abs(20 * Math.log10(g) + 11) < 0.1);
});

test('level match: at most ±12 dB, and the peak never past −1 dBFS', () => {
  // Very quiet: −50 dBFS RMS would want +30 dB; held to +12.
  const g = levelGain({ rmsDb: -50, peak: 0.005 });
  assert.ok(Math.abs(20 * Math.log10(g) - 12) < 1e-9);
  // Very loud: held to −12 dB.
  assert.ok(Math.abs(20 * Math.log10(levelGain({ rmsDb: 0, peak: 1 })) + 12) < 1e-9);
  // Quiet on average with a loud click: the ceiling wins.
  const c = levelGain({ rmsDb: -30, peak: 0.6 });
  assert.ok(Math.abs(0.6 * c - 10 ** (-1 / 20)) < 1e-9, `${0.6 * c}`);
  // Silence: left alone.
  assert.equal(levelGain(measureLevel(new Float32Array(SR), SR)), 1);
  assert.equal(levelGain({ rmsDb: -30, peak: 0.1 }, { maxGainDb: 3 }), 10 ** (3 / 20));
  assert.equal(LEVEL_DEFAULTS.targetDb, -20);
});

test('level match: the gate leaves silence between words out', () => {
  // Half a second of speech-like sine, then 1.5 s of silence: the level is the sine's.
  const x = new Float32Array(2 * SR);
  x.set(sine(300, 0.5, 0.1));
  const l = measureLevel(x, SR);
  assert.ok(Math.abs(l.rmsDb - 20 * Math.log10(0.1 / Math.SQRT2)) < 0.2, `${l.rmsDb}`);
});

test('peaks: the server pairs (signed bytes, low then high) and magnitudes', () => {
  const bytes = new Int8Array([-127, 127, -64, 32, 0, 0, 10, -10]);
  const pairs = Buffer.from(bytes.buffer).toString('base64');
  const p = parsePeaks({ per_s: 4, pairs });
  assert.equal(p.perS, 4);
  assert.deepEqual([...p.min].map((v) => +v.toFixed(3)), [-1, -0.504, 0, -0.079]);
  assert.deepEqual([...p.max].map((v) => +v.toFixed(3)), [1, 0.252, 0, 0.079]);
  const v = parsePeaks({ per_s: 2, values: [0.5, 1.5, -0.25] });
  assert.deepEqual([...v.min], [-0.5, -1, -0.25]);
  assert.deepEqual([...v.max], [0.5, 1, 0.25]);
  assert.equal(parsePeaks(null), null);
  assert.equal(parsePeaks({ per_s: 0, values: [] }), null);
  assert.equal(parsePeaks('AAAA'), null);
  // A range of a summary: lowest and highest of the values it covers.
  assert.deepEqual(summaryRange(p, 0, 500).map((x) => +x.toFixed(3)), [-1, 1]);
  assert.deepEqual(summaryRange(p, 250, 260).map((x) => +x.toFixed(3)), [-0.504, 0.252]);
  assert.deepEqual(summaryRange(p, 5000, 6000), [0, 0]);
});

test('peaks from decoded sound: lowest and highest per stretch', () => {
  const x = new Float32Array(1000);
  x[10] = 0.5;
  x[20] = -0.25;
  x[600] = 2;
  const s = summarize(x, 1000, 2);
  assert.deepEqual([...s.max], [0.5, 1]);
  assert.deepEqual([...s.min], [-0.25, 0]);
});
