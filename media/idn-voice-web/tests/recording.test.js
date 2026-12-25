// The multi-track recording player against stand-ins (tests/worklet-fakes.js): a fake
// AudioContext and the real player run block by block. The "server" here makes each
// segment from a function of the recording's sample index, so any sample that lands in
// the wrong place shows.
import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { tick, until } from './fake.js';
import { FakeContext, SR, at, multiFile, runNode, sent } from './worklet-fakes.js';

await import('../src/timeline-worklet.js');
const { RecordingPlayer, RECORDING_DEFAULTS, mixGains } = await import('../src/recording.js');
const { PCM_SCALE, segmentIndex, segmentStart } = await import('../src/recording-engine.js');

const C = Math.SQRT1_2;
const SEG = (10_000 * SR) / 1000;

const made = [];
afterEach(() => {
  for (const p of made.splice(0)) p.close();
});

/** Decoded PCM for a segment, from per-track functions of the sample index (one per channel). */
function pcmFrom(signals) {
  return (id, fromMs, toMs) => {
    const f = signals[id];
    const a = Math.round((fromMs * SR) / 1000);
    const b = Math.round((toMs * SR) / 1000);
    const fs = Array.isArray(f) ? f : [f];
    return { sampleRate: SR, channels: fs.map((fn) => Float32Array.from({ length: b - a }, (_, i) => fn(a + i))) };
  };
}

function player({ signals = {}, sound, options = {} } = {}) {
  const ctx = new FakeContext();
  const calls = [];
  const make = sound || pcmFrom(signals);
  const p = new RecordingPlayer({
    sound: async (id, fromMs, toMs, o) => {
      calls.push({ id, fromMs, toMs, signal: o.signal, index: o.index });
      return make(id, fromMs, toMs, o);
    },
    audioContext: ctx,
    workletUrl: 'timeline-worklet.js',
    options,
  });
  made.push(p);
  return { p, ctx, calls };
}

const run = (h, ms) => runNode(h.ctx, ms, 2);
const maxAbs = (x, from = 0) => x.subarray(from).reduce((m, v) => Math.max(m, Math.abs(v)), 0);
const rms = (x) => Math.sqrt(x.reduce((s, v) => s + v * v, 0) / x.length);
const ready = (h, n) => until(() => h.p.decodedBytes >= n, 2000, `${n} bytes decoded`);

/** Something like music: not periodic over a segment, so a shift of one sample shows. */
const noise = (i) => 0.4 * Math.sin(i * 0.37) * Math.cos(i * 0.0113) + 0.1 * Math.sin(i * 1.91);

// ---------------------------------------------------------------- the mixer's arithmetic

test('mix gains: pan law, balance, gain and master, solo, mute wins, the mix without a pan law', () => {
  const g = mixGains([
    { id: 1, channels: 1 },
    { id: 2, channels: 1, pan: -1 },
    { id: 3, channels: 1, pan: 1, gainDb: -6 },
    { id: 4, channels: 2, pan: 0.5 },
    { id: 5, channels: 2, pan: -1 },
    { id: 6, channels: 1, pan: 7 },
    { id: 7, channels: 1, gainDb: -Infinity },
  ]);
  const near = (a, b) => Math.abs(a - b) < 1e-12;
  assert.ok(near(g[0].gl, C) && near(g[0].gr, C), 'centre: −3 dB a side');
  assert.deepEqual([g[1].gl, g[1].gr], [1, 0], 'hard left');
  assert.ok(g[2].gl === 0 && near(g[2].gr, 10 ** (-6 / 20)), 'hard right at −6 dB');
  assert.deepEqual([g[3].gl, g[3].gr], [0.5, 1], 'a stereo track balanced right');
  assert.deepEqual([g[4].gl, g[4].gr], [1, 0]);
  assert.deepEqual([g[5].gl, g[5].gr], [0, 1], 'pan held to ±1');
  assert.deepEqual([g[6].gl, g[6].gr, g[6].audible], [0, 0, true], '−∞ dB: silent but not muted');
  // Constant power: a mono track sounds as loud wherever it is panned.
  for (const pan of [-1, -0.5, 0, 0.3, 1]) {
    const [x] = mixGains([{ id: 1, channels: 1, pan }]);
    assert.ok(near(x.gl ** 2 + x.gr ** 2, 1), `pan ${pan}`);
  }
  const s = mixGains([{ id: 1, solo: true }, { id: 2 }, { id: 3, solo: true, mute: true }]);
  assert.deepEqual(
    s.map((x) => x.audible),
    [true, false, false],
  );
  const m = mixGains([{ id: 1, channels: 2, gainDb: -6 }], { masterGainDb: 6 });
  assert.deepEqual([m[0].gl, m[0].gr], [1, 1]);
  const mix = mixGains([{ id: 'mix', channels: 1, pan: 1, gainDb: 0 }], { panLaw: false });
  assert.deepEqual([mix[0].gl, mix[0].gr], [1, 1]);
});

test('the segment grid: whole ms, exact sample starts at 44.1 kHz too', () => {
  assert.equal(segmentStart(3, 10_000, 44_100), 1_323_000);
  assert.equal(segmentStart(1, 333, 44_100), 14_685);
  for (const t of [0, 1, 14_684, 14_685, 14_686, 99_999]) {
    const k = segmentIndex(t, 333, 44_100);
    assert.ok(segmentStart(k, 333, 44_100) <= t && segmentStart(k + 1, 333, 44_100) > t, `${t}`);
  }
});

// ---------------------------------------------------------------- loading

test('load: checks the description, says what it took', () => {
  const h = player();
  assert.throws(() => h.p.load({ mode: 'stems', durationMs: 1000 }), RangeError);
  assert.throws(() => h.p.load({ mode: 'mix', durationMs: 0 }), RangeError);
  assert.throws(() => h.p.load({ mode: 'mix', durationMs: 1000, segmentMs: 2500.5 }), RangeError);
  assert.throws(() => h.p.load({ mode: 'tracks', durationMs: 1000, tracks: [] }), RangeError);
  assert.throws(() => h.p.load({ mode: 'tracks', durationMs: 1000, tracks: [{ id: 1 }, { id: 1 }] }), RangeError);
  assert.throws(() => h.p.load({ mode: 'tracks', durationMs: 1000, tracks: [{ id: 'mix' }] }), RangeError);
  assert.throws(() => h.p.load({ mode: 'tracks', durationMs: 1000, tracks: [{ id: 1, gainDb: 'loud' }] }), TypeError);
  const loaded = [];
  h.p.on('loaded', (i) => loaded.push(i));
  const info = h.p.load({
    mode: 'tracks',
    durationMs: 3_600_000,
    tracks: Array.from({ length: 64 }, (_, i) => ({ id: i, name: `Track ${i + 1}`, channels: i < 8 ? 2 : 1, gainDb: 40 })),
    markers: [{ id: 'b', kind: 'cue', atMs: 2000 }, { id: 'a', kind: 'cue', atMs: 1000 }, { id: 'a', kind: 'cue', atMs: 1000 }],
  });
  assert.deepEqual(info, { mode: 'tracks', durationMs: 3_600_000, segmentMs: RECORDING_DEFAULTS.segmentMs, segments: 360, tracks: 64, markers: 2 });
  assert.deepEqual(loaded, [info]);
  assert.equal(h.p.tracks[0].gainDb, 24, 'gain held to the most allowed');
  assert.equal(h.p.tracks[9].channels, 1);
  assert.deepEqual(h.p.markers.map((m) => m.id), ['a', 'b']);
  assert.equal(h.p.state, 'stopped');
  assert.equal(h.p.mode, 'tracks');
});

test('the window: the playhead’s segments first, then ahead; a seek drops what is far behind', async () => {
  const h = player({ signals: { a: () => 0.1, b: () => 0.2 }, options: { aheadMs: 15_000, behindMs: 3_000 } });
  const ranges = [];
  h.p.on('ranges', (r) => ranges.push(r));
  h.p.load({ mode: 'tracks', durationMs: 55_000, tracks: [{ id: 'a' }, { id: 'b' }] });
  await ready(h, 4 * SEG * 2);
  assert.deepEqual(
    h.calls.map((c) => [c.id, c.fromMs, c.toMs, c.index]),
    [
      ['a', 0, 10_000, 0],
      ['b', 0, 10_000, 0],
      ['a', 10_000, 20_000, 1],
      ['b', 10_000, 20_000, 1],
    ],
  );
  await tick(5);
  assert.equal(h.calls.length, 4, 'nothing past the window');
  assert.deepEqual(h.p.loadedRanges().playable, [[0, 20_000]]);
  h.p.seek(35_000);
  await until(() => h.calls.length === 8 && h.p.decodedBytes === 4 * SEG * 2, 2000, 'the new window');
  assert.deepEqual(
    h.calls.slice(4).map((c) => [c.id, c.fromMs]),
    [
      ['a', 30_000],
      ['b', 30_000],
      ['a', 40_000],
      ['b', 40_000],
    ],
  );
  assert.deepEqual(
    sent(h.ctx, 'drop')
      .map((m) => `${m.id}${m.k}`)
      .sort(),
    ['a0', 'a1', 'b0', 'b1'],
    'let go in the player too',
  );
  await tick();
  const lr = h.p.loadedRanges();
  assert.deepEqual(lr, {
    playable: [[30_000, 50_000]],
    tracks: [
      { id: 'a', ranges: [[30_000, 50_000]] },
      { id: 'b', ranges: [[30_000, 50_000]] },
    ],
  });
  assert.deepEqual(ranges[ranges.length - 1], lr, 'the last ranges event is the same');
  // On into the last, shorter segment; the one behind within behindMs stays.
  h.p.seek(41_000);
  await until(() => h.calls.length === 10, 2000, 'the last segment');
  assert.deepEqual(h.calls.slice(8).map((c) => [c.id, c.fromMs, c.toMs]), [
    ['a', 50_000, 55_000],
    ['b', 50_000, 55_000],
  ]);
  await ready(h, 6 * SEG * 2 - 2 * (SEG / 2) * 2);
  assert.equal(sent(h.ctx, 'drop').length, 4, 'segment 3 is within behindMs: kept');
});

test('the memory cap: a prefix of what is needed most; the playhead’s own row always; muted tracks go first', async () => {
  // A 10 s mono segment at 8 kHz is 160000 bytes: three fit in 0.5 MiB.
  const h = player({ signals: { a: () => 0.1, b: () => 0.2 }, options: { aheadMs: 30_000, maxDecodedMb: 0.5 } });
  h.p.load({ mode: 'tracks', durationMs: 60_000, tracks: [{ id: 'a' }, { id: 'b' }] });
  await ready(h, 3 * SEG * 2);
  await tick(5);
  assert.deepEqual(h.calls.map((c) => `${c.id}${c.index}`), ['a0', 'b0', 'a1']);
  assert.ok(h.p.decodedBytes <= 0.5 * 1024 * 1024);
  // Muted, a track's segments come after every heard track's: b's window first.
  h.p.setTrackMute('a', true);
  await until(() => h.calls.length === 5, 2000, 'b ahead');
  assert.deepEqual(h.calls.slice(3).map((c) => `${c.id}${c.index}`), ['b1', 'b2']);
  assert.deepEqual(sent(h.ctx, 'drop').map((m) => `${m.id}${m.k}`).sort(), ['a0', 'a1']);
  // Tighter than the playhead's own row: that row comes anyway, so it can play.
  const t = player({ signals: { a: () => 0.1, b: () => 0.2 }, options: { maxDecodedMb: 0.1 } });
  t.p.load({ mode: 'tracks', durationMs: 60_000, tracks: [{ id: 'a' }, { id: 'b' }] });
  await ready(t, 2 * SEG * 2);
  await tick(5);
  assert.deepEqual(t.calls.map((c) => `${c.id}${c.index}`), ['a0', 'b0']);
  // Just before a segment's end the next one comes too, and playing goes on through it.
  t.p.seek(9_900);
  await until(() => t.calls.length === 4, 2000, 'the next row');
  assert.deepEqual(t.calls.slice(2).map((c) => `${c.id}${c.index}`), ['a1', 'b1']);
  await ready(t, 4 * SEG * 2);
  await t.p.play();
  await runNode(t.ctx, 400, 2);
  assert.equal(t.p.state, 'playing');
  assert.ok(t.p.positionMs > 10_200, `${t.p.positionMs}`);
});

test('a seek cancels the fetches the new window does not need; late answers are ignored', async () => {
  const pending = [];
  const make = pcmFrom({ a: () => 0.1, b: () => 0.2 });
  const h = player({
    sound: (id, fromMs, toMs, o) =>
      new Promise((resolve) => {
        pending.push({ id, fromMs, signal: o.signal, go: () => resolve(make(id, fromMs, toMs)) });
      }),
    options: { fetchConcurrency: 4, aheadMs: 15_000 },
  });
  h.p.load({ mode: 'tracks', durationMs: 60_000, tracks: [{ id: 'a' }, { id: 'b' }] });
  await until(() => pending.length === 4, 2000, 'four fetches');
  assert.ok(pending.every((p) => !p.signal.aborted));
  h.p.seek(45_000);
  assert.ok(pending.slice(0, 4).every((p) => p.signal.aborted), 'the old ones aborted');
  await until(() => pending.length === 8, 2000, 'the new ones, not held back by the cancelled');
  assert.deepEqual(
    pending.slice(4).map((p) => `${p.id}${p.fromMs}`),
    ['a40000', 'b40000', 'a50000', 'b50000'],
  );
  // The old answers come anyway: nothing taken.
  for (const p of pending.slice(0, 4)) p.go();
  await tick(5);
  assert.equal(sent(h.ctx, 'seg').length, 0);
  assert.equal(h.p.decodedBytes, 0);
  for (const p of pending.slice(4)) p.go();
  await ready(h, 4 * SEG * 2);
  assert.deepEqual(
    sent(h.ctx, 'seg').map((m) => m.k).sort(),
    [4, 4, 5, 5],
  );
});

test('a segment that never comes is given up after the time limit, its place free for the next', async () => {
  const signals = new Map();
  const make = pcmFrom({ b: () => 0.2 });
  const h = player({
    // (A page that doesn't heed the signal.)
    sound: (id, fromMs, toMs, o) => {
      signals.set(id, o.signal);
      return id === 'b' ? make(id, fromMs, toMs) : new Promise(() => {});
    },
    options: { fetchConcurrency: 1, fetchTimeoutMs: 20 },
  });
  const errors = [];
  h.p.on('error', (e) => errors.push([e.code, e.trackId]));
  h.p.load({ mode: 'tracks', durationMs: 1000, segmentMs: 1000, tracks: [{ id: 'a' }, { id: 'b' }] });
  await ready(h, SR * 2);
  assert.deepEqual(errors, [['fetch-failed', 'a']]);
  assert.deepEqual([signals.get('a').aborted, signals.get('b').aborted], [true, false]);
});

// ---------------------------------------------------------------- playing in step

test('tracks stay sample-locked: one waits for another, then through seeks and speed changes', async () => {
  // b is minus a: summed in step they cancel exactly; one sample apart they do not.
  let letB;
  const bGate = new Promise((r) => {
    letB = r;
  });
  const make = pcmFrom({ a: noise, b: (i) => -noise(i) });
  const h = player({
    sound: async (id, fromMs, toMs) => {
      if (id === 'b') await bGate;
      return make(id, fromMs, toMs);
    },
    options: { segmentMs: 2000, aheadMs: 3000, behindMs: 500 },
  });
  const states = [];
  h.p.on('state', (s, d) => states.push([s, d.waiting]));
  h.p.load({ mode: 'tracks', durationMs: 30_000, tracks: [{ id: 'a' }, { id: 'b' }] });
  await until(() => h.p.loadedRanges().tracks[0].ranges.length > 0, 2000, 'a');
  await h.p.play();
  const w = await run(h, 300);
  assert.equal(h.p.state, 'buffering');
  assert.deepEqual(h.p.waiting, ['b']);
  assert.equal(h.p.positionMs, 0, 'a does not play on alone');
  assert.equal(maxAbs(w[0]), 0);
  letB();
  await until(() => h.p.loadedRanges().playable.length > 0, 2000, 'b');
  const tol = 3 / PCM_SCALE;
  let out = await run(h, 2500);
  assert.equal(h.p.state, 'playing');
  assert.deepEqual(states, [
    ['playing', undefined],
    ['buffering', ['b']],
    ['playing', undefined],
  ]);
  assert.ok(h.p.positionMs > 2000, `${h.p.positionMs}`);
  assert.ok(maxAbs(out[0]) < tol && maxAbs(out[1]) < tol, `in step across a segment boundary: ${maxAbs(out[0])}`);
  h.p.seek(5_321);
  out = await run(h, 600);
  assert.ok(maxAbs(out[0]) < tol, `after a seek: ${maxAbs(out[0])}`);
  for (const speed of [1.5, 0.75, 2, 1]) {
    const p0 = h.p.positionMs;
    h.p.setSpeed(speed);
    out = await run(h, 1000);
    assert.ok(maxAbs(out[0]) < tol && maxAbs(out[1]) < tol, `at ${speed}×: ${maxAbs(out[0])}`);
    assert.ok(Math.abs(h.p.positionMs - p0 - 1000 * speed) < 120, `${speed}×: moved ${h.p.positionMs - p0}`);
  }
  // The test means something: one alone is loud.
  h.p.setTrackMute('b', true);
  out = await run(h, 500);
  assert.ok(rms(out[0].subarray(SR / 10)) > 0.1);
});

test('buffering: a segment that comes late holds every track where it ends, then all go on together', async () => {
  let letGo;
  const gate = new Promise((r) => {
    letGo = r;
  });
  const make = pcmFrom({ a: () => 0.25 });
  const h = player({
    sound: async (id, fromMs, toMs) => {
      if (fromMs === 10_000) await gate;
      return make(id, fromMs, toMs);
    },
    options: { aheadMs: 500, behindMs: 0 },
  });
  h.p.load({ mode: 'tracks', durationMs: 30_000, tracks: [{ id: 'a' }] });
  h.p.seek(9_500);
  await until(() => h.p.loadedRanges().playable.length === 1, 2000, 'segment 0');
  const states = [];
  h.p.on('state', (s, d) => states.push([s, d.waiting]));
  await h.p.play();
  const a = await run(h, 900);
  assert.equal(h.p.state, 'buffering');
  assert.deepEqual(h.p.waiting, ['a']);
  assert.ok(h.p.positionMs > 9_980 && h.p.positionMs <= 10_000, `${h.p.positionMs}`);
  assert.ok(Math.abs(at(a[0], 300) - 0.25 * C) < 1e-3, 'played up to there');
  assert.equal(at(a[0], 800), 0, 'then waits in silence');
  letGo();
  await until(() => h.p.loadedRanges().playable[0][1] === 20_000, 2000, 'segment 1');
  const b = await run(h, 300);
  assert.equal(h.p.state, 'playing');
  assert.ok(h.p.positionMs > 10_200, `${h.p.positionMs}`);
  assert.ok(Math.abs(at(b[0], 200) - 0.25 * C) < 1e-3);
  assert.deepEqual(states, [
    ['playing', undefined],
    ['buffering', ['a']],
    ['playing', undefined],
  ]);
});

test('the mixer in the player: pan, balance, gain, master, solo and mute, each ramped', async () => {
  const h = player({ signals: { m: () => 0.5, s: [() => 0.2, () => -0.4] } });
  const changes = [];
  h.p.on('track', (e) => changes.push(e));
  h.p.load({ mode: 'tracks', durationMs: 20_000, tracks: [{ id: 'm' }, { id: 's', channels: 2 }] });
  await until(() => h.p.loadedRanges().playable.length > 0, 2000, 'sound');
  await h.p.play();
  const check = async (l, r, what) => {
    await tick();
    const [L, R] = await run(h, 100);
    assert.ok(Math.abs(at(L, 80) - l) < 1e-3 && Math.abs(at(R, 80) - r) < 1e-3, `${what}: ${at(L, 80)}, ${at(R, 80)} for ${l}, ${r}`);
    let jump = 0;
    for (let i = 1; i < L.length; i++) jump = Math.max(jump, Math.abs(L[i] - L[i - 1]));
    assert.ok(jump < 0.05, `${what}: ramped, not stepped (${jump})`);
  };
  await run(h, 100);
  await check(0.5 * C + 0.2, 0.5 * C - 0.4, 'centre');
  h.p.setTrackPan('m', -1);
  await check(0.5 + 0.2, -0.4, 'mono hard left');
  h.p.setTrackPan('s', 0.5);
  await check(0.5 + 0.1, -0.4, 'stereo balanced right');
  h.p.setTrackGain('m', -6);
  const g6 = 10 ** (-6 / 20);
  await check(0.5 * g6 + 0.1, -0.4, 'gain −6 dB');
  h.p.setMasterGain(3);
  const m3 = 10 ** (3 / 20);
  await check((0.5 * g6 + 0.1) * m3, -0.4 * m3, 'master +3 dB');
  h.p.setTrackSolo('s', true);
  await check(0.1 * m3, -0.4 * m3, 'solo');
  h.p.setTrackMute('s', true);
  await check(0, 0, 'the soloed one muted: nothing');
  h.p.setTrackSolo('s', false);
  await check(0.5 * g6 * m3, 0, 'm again, alone');
  const last = changes[changes.length - 1];
  assert.equal(last.track.id, 's');
  assert.deepEqual(
    last.tracks.map((t) => [t.id, t.audible, t.mute, t.solo]),
    [
      ['m', true, false, false],
      ['s', false, true, false],
    ],
  );
  assert.equal(last.masterGainDb, 3);
  assert.throws(() => h.p.setTrackGain('nope', 0), RangeError);
});

test('fetchInaudible off: a muted track is not fetched; unmuted, the playhead waits for it', async () => {
  const h = player({ signals: { a: () => 0.1, b: () => 0.2 }, options: { fetchInaudible: false, aheadMs: 5000 } });
  h.p.load({ mode: 'tracks', durationMs: 30_000, tracks: [{ id: 'a' }, { id: 'b', mute: true }] });
  await ready(h, SEG * 2);
  await tick(5);
  assert.deepEqual(h.calls.map((c) => c.id), ['a']);
  await h.p.play();
  await run(h, 200);
  assert.equal(h.p.state, 'playing');
  h.p.setTrackMute('b', false);
  // The player hears of it before the fetch is answered.
  await tick();
  assert.equal(h.p.state, 'buffering');
  assert.deepEqual(h.p.waiting, ['b']);
  await until(() => h.calls.length === 2, 2000, 'b fetched');
  const out = await run(h, 300);
  assert.equal(h.p.state, 'playing');
  assert.ok(Math.abs(at(out[0], 250) - 0.3 * C) < 1e-3);
});

// ---------------------------------------------------------------- one mix stream

test('mix mode: one encoded stream, seek, speed, markers, its waveform, the end', async () => {
  // Segment k is a level of 0.1 × (k + 1), as raw samples the fake decoder reads.
  const h = player({
    sound: (id, fromMs, toMs) => {
      const n = Math.round(((toMs - fromMs) * SR) / 1000);
      return new Float32Array(n).fill(0.1 * (fromMs / 10_000 + 1)).buffer;
    },
  });
  const pairs = Buffer.from(Int8Array.from({ length: 50 }, (_, i) => (i % 2 ? 100 : -100)).buffer).toString('base64');
  h.p.load({
    mode: 'mix',
    durationMs: 25_000,
    mix: { channels: 1, peaks: { per_s: 1, pairs } },
    markers: [
      { id: 1, kind: 'cue', atMs: 1000 },
      { id: 2, kind: 'verse', atMs: 2400, endMs: 9000 },
    ],
  });
  const marks = [];
  h.p.on('marker', (m) => marks.push(m.id));
  await until(() => h.p.loadedRanges().playable.length > 0, 2000, 'sound');
  assert.ok(h.ctx.decoded >= 1, 'decoded by the context');
  assert.deepEqual(h.ctx.nodes[0].opts.outputChannelCount, [2]);
  assert.equal(h.ctx.nodes[0].name, 'idn-voice-recording');
  await h.p.play();
  let [L, R] = await run(h, 1500);
  assert.ok(Math.abs(at(L, 1000) - 0.1) < 1e-4, 'a mono mix at its own level, no pan law');
  assert.deepEqual(L, R, 'the same on both sides');
  assert.deepEqual(marks, [1]);
  assert.deepEqual(h.p.markersIn(2000, 3000).map((m) => m.id), [2]);
  assert.deepEqual(h.p.markersIn(5000, 6000).map((m) => m.id), [2], 'spanning into the range');
  h.p.seek(9_900);
  await tick();
  [L] = await run(h, 300);
  assert.ok(Math.abs(at(L, 50) - 0.1) < 1e-4 && Math.abs(at(L, 250) - 0.2) < 1e-4, 'across a segment boundary');
  h.p.setSpeed(2);
  const p0 = h.p.positionMs;
  await run(h, 500);
  assert.ok(Math.abs(h.p.positionMs - p0 - 1000) < 80, `${h.p.positionMs - p0}`);
  h.p.setSpeed(1);
  h.p.seek(24_500);
  await run(h, 1000);
  assert.equal(h.p.state, 'paused');
  assert.equal(h.p.positionMs, 25_000);
  const w = h.p.waveform('mix', 0, 25_000, 5);
  assert.deepEqual(w.known, [true, true, true, true, true]);
  assert.ok(w.max.every((v) => Math.abs(v - 100 / 127) < 1e-6));
  await h.p.play();
  assert.equal(h.p.positionMs, 0, 'from the start again');
});

// ---------------------------------------------------------------- what sound() may give

test('sound(): encoded with pre-roll, PCM at another rate, stereo to mono, null, failures', async () => {
  const errors = [];
  const fail = new Float32Array(10).fill(NaN).buffer;
  const h = player({
    sound: (id, fromMs, toMs) => {
      const n = Math.round(((toMs - fromMs) * SR) / 1000);
      switch (id) {
        case 'pre': {
          // 50 ms of pre-roll (the decoder's warm-up) at 0.9, then the segment at 0.3.
          const f = new Float32Array(n + 400).fill(0.3);
          f.fill(0.9, 0, 400);
          return { data: f.buffer, prerollMs: 50 };
        }
        case 'rate':
          return { sampleRate: 2 * SR, channels: [new Float32Array(2 * n).fill(0.25)] };
        case 'st':
          return multiFile([new Float32Array(n).fill(0.2), new Float32Array(n).fill(0.4)]);
        case 'short':
          // A decoder that gives 3 samples too few: padded, never shifted.
          return new Float32Array(n - 3).fill(0.05).buffer;
        case 'none':
          return null;
        case 'bad':
          throw new Error('503');
        default:
          return fail;
      }
    },
  });
  h.p.on('error', (e) => errors.push([e.code, e.trackId, e.fromMs, e.toMs]));
  const ids = ['pre', 'rate', 'st', 'short', 'none', 'bad', 'nan'];
  h.p.load({ mode: 'tracks', durationMs: 2000, segmentMs: 1000, tracks: ids.map((id) => ({ id })) });
  await until(() => h.calls.length === 14 && h.p.loadedRanges().playable.length === 1, 2000, 'all tried');
  const engine = h.ctx.nodes[0].proc.engine;
  const plane = (id, k) => engine.byId.get(id).segs.get(k);
  await until(() => plane('nan', 1) !== undefined, 2000, 'the player has them');
  const q = (v) => Math.round(v * PCM_SCALE);
  assert.equal(plane('pre', 0)[0].length, SR);
  assert.equal(plane('pre', 0)[0][0], q(0.3), 'the pre-roll dropped');
  assert.equal(plane('rate', 0)[0].length, SR, 'resampled to the grid');
  assert.equal(plane('rate', 0)[0][100], q(0.25));
  assert.equal(plane('st', 0)[0][5], q(0.3), 'stereo into a mono track: averaged');
  assert.equal(plane('short', 0)[0].length, SR);
  assert.deepEqual([plane('short', 0)[0][SR - 4], plane('short', 0)[0][SR - 1]], [q(0.05), 0]);
  assert.equal(plane('none', 0), null, 'nothing there: silence');
  assert.equal(plane('bad', 0), null, 'failed: silence');
  assert.deepEqual(errors.sort(), [
    ['decode-failed', 'nan', 0, 1000],
    ['decode-failed', 'nan', 1000, 2000],
    ['fetch-failed', 'bad', 0, 1000],
    ['fetch-failed', 'bad', 1000, 2000],
  ]);
  await h.p.play();
  const [L] = await run(h, 500);
  assert.equal(h.p.state, 'playing', 'failed segments do not hold the playhead');
  assert.ok(Math.abs(at(L, 400) - (0.3 + 0.25 + 0.3 + 0.05) * C) < 2e-3, `${at(L, 400)}`);
});

// ---------------------------------------------------------------- waveforms

test('waveforms: from the peaks given, else from decoded segments; the mix as the widest of the tracks', async () => {
  const pairs = Buffer.from(Int8Array.from({ length: 40 }, (_, i) => (i % 2 ? i >> 1 : -(i >> 1))).buffer).toString('base64');
  const h = player({ signals: { a: () => 0, b: (i) => (i % 2 ? 0.5 : -0.25) }, options: { aheadMs: 5000, behindMs: 0 } });
  h.p.load({
    mode: 'tracks',
    durationMs: 20_000,
    tracks: [
      { id: 'a', peaks: { per_s: 1, pairs } },
      { id: 'b', channels: 2 },
    ],
  });
  await until(() => h.p.loadedRanges().playable.length === 1, 2000, 'segment 0');
  const a = h.p.waveform('a', 0, 20_000, 4);
  assert.deepEqual(a.known, [true, true, true, true]);
  assert.deepEqual(
    a.max.map((v) => Math.round(v * 127)),
    [4, 9, 14, 19],
  );
  const b = h.p.waveform('b', 0, 20_000, 2);
  assert.deepEqual(b.known, [true, false], 'decoded only where held');
  assert.deepEqual([b.min[0], b.max[0]], [-0.25, 0.5]);
  const mix = h.p.waveform('mix', 0, 20_000, 2);
  assert.deepEqual(mix.known, [true, false]);
  assert.equal(mix.max[0], 0.5);
  assert.equal(mix.min[0], -0.25);
  assert.equal(h.p.waveform('mix', 0, 10_000, 1).min[0], -0.25);
  assert.ok(Math.abs(h.p.waveform('a', 0, 10_000, 1).min[0] + 9 / 127) < 1e-6);
  h.p.setPeaks('b', { per_s: 1, values: new Array(20).fill(0.75) });
  assert.deepEqual(h.p.waveform('b', 0, 20_000, 2).known, [true, true]);
  h.p.setPeaks('mix', { per_s: 1, values: new Array(20).fill(0.6) });
  assert.deepEqual(h.p.waveform('mix', 0, 20_000, 2).max, [Math.fround(0.6), Math.fround(0.6)]);
  assert.throws(() => h.p.waveform('c', 0, 1000, 2), RangeError);
});

// ---------------------------------------------------------------- the end

test('close: fetches aborted, the player let go of, nothing more', async () => {
  const pending = [];
  const h = player({ sound: (id, f, t, o) => new Promise(() => pending.push(o.signal)) });
  h.p.load({ mode: 'tracks', durationMs: 60_000, tracks: [{ id: 'a' }] });
  await until(() => pending.length === 2, 2000, 'fetches');
  const node = h.ctx.nodes[0];
  const states = [];
  h.p.on('state', (s, d) => states.push([s, d.why]));
  await h.p.play();
  h.p.close();
  assert.ok(pending.every((s) => s.aborted));
  assert.equal(node.disconnected, true);
  assert.equal(h.ctx.state, 'running', "a context it was given isn't closed");
  assert.deepEqual(states[states.length - 1], ['stopped', 'closed']);
  assert.throws(() => h.p.seek(0), (e) => e.code === 'closed');
  assert.throws(() => h.p.setTrackMute('a', true), (e) => e.code === 'closed');
  await assert.rejects(h.p.play(), (e) => e.code === 'closed');
  assert.deepEqual(h.p.tracks, []);
});
