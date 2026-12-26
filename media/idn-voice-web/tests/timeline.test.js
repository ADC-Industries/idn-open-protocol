// The recordings timeline against stand-ins (tests/worklet-fakes.js): a fake AudioContext
// whose decodeAudioData reads raw samples, and an AudioWorkletNode that runs the real
// player driven by hand, block by block.
import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { tick, until } from './fake.js';
import { FakeContext, SR, at, runNode } from './worklet-fakes.js';

await import('../src/timeline-worklet.js');
const { RecordingTimeline, markersQuery, recordingsQuery } = await import('../src/timeline.js');

// ---------------------------------------------------------------- helpers

function entry(id, startMs, endMs, extra = {}) {
  return {
    id,
    channel: 1,
    from: 'Truck 1',
    from_id: 'driver:1',
    start_ms: startMs,
    end_ms: endMs,
    duration_ms: endMs - startMs,
    frames: Math.round((endMs - startMs) / 20),
    level: 0.1,
    ...extra,
  };
}

/** The "Ogg Opus file" of a test entry: raw samples the fake context decodes. */
function soundOf(e) {
  if (e.fail) throw new Error('404 not found');
  const n = Math.round(((e.end_ms - e.start_ms) * SR) / 1000);
  const f = new Float32Array(n);
  for (let i = 0; i < n; i++) {
    if (e.shape === 'ramp') f[i] = (0.5 * i) / n;
    else if (e.shape === 'sine') f[i] = e.level * Math.sin((2 * Math.PI * 200 * i) / SR);
    else f[i] = e.level;
  }
  if (e.corrupt) f.fill(NaN);
  return f.buffer;
}

/** The server's paging: the newest `limit` oldest first; with beforeId, newest first. */
function lister(get) {
  return async ({ sinceMs, untilMs, beforeId, limit }) => {
    const xs = get().filter((e) => e.start_ms >= sinceMs && e.start_ms < untilMs);
    if (beforeId !== undefined) return xs.filter((e) => e.id < beforeId).sort((a, b) => b.id - a.id).slice(0, limit);
    return xs.sort((a, b) => a.id - b.id).slice(-limit);
  };
}

const made = [];
afterEach(() => {
  for (const h of made.splice(0)) h.tl.close();
});

function timeline({ entries = [], markers, options = {}, onListened, sound = soundOf, now } = {}) {
  const ctx = new FakeContext();
  const get = typeof entries === 'function' ? entries : () => entries;
  const calls = { list: [], sound: [] };
  const list = lister(get);
  const tl = new RecordingTimeline({
    list: (q) => {
      calls.list.push(q);
      return list(q);
    },
    sound: async (e, o) => {
      calls.sound.push(e.id);
      return sound(e, o);
    },
    markers,
    onListened,
    audioContext: ctx,
    workletUrl: 'timeline-worklet.js',
    now,
    options: { levelMatch: false, ...options },
  });
  const h = { tl, ctx, calls };
  made.push(h);
  return h;
}

/** The engine's processor run for `ms` of audio, the page's side let run between. */
async function run(h, ms) {
  return (await runNode(h.ctx, ms, 1))[0];
}

const sent = (h, type) => h.ctx.nodes[0].port.posted.filter((m) => m.type === type);

// ---------------------------------------------------------------- loading

test('load pages through list, sorts by start, keeps the filter, loads markers', async () => {
  const entries = [];
  for (let i = 1; i <= 1200; i++) entries.push(entry(i, 1_000_000 + (1201 - i) * 100, 1_000_000 + (1201 - i) * 100 + 50));
  const marks = [{ id: 'm1', kind: 'sos', atMs: 1_050_000, from: 'Truck 1' }];
  const h = timeline({
    entries,
    markers: async () => marks,
    options: { pageLimit: 500 },
  });
  const loaded = [];
  h.tl.on('loaded', (i) => loaded.push(i));
  const info = await h.tl.load({ sinceMs: 1_000_000, untilMs: 2_000_000, filter: (e) => e.id !== 7 });
  assert.equal(h.calls.list.length, 3, 'three pages');
  assert.equal(h.calls.list[1].beforeId, 701);
  assert.equal(info.count, 1199);
  assert.equal(info.markers, 1);
  assert.equal(loaded[0].reason, 'load');
  const clips = h.tl.clips;
  assert.ok(clips.every((c, i) => i === 0 || c.start_ms >= clips[i - 1].start_ms), 'sorted by start');
  assert.ok(!clips.some((c) => c.id === 7), 'filtered');
  assert.ok(clips.every((c) => c.state === 'idle' || c.state === 'loading' || c.state === 'ready'));
  assert.equal(h.tl.positionMs, 1_000_000);
  assert.equal(h.tl.durationMs, 1_000_000);
  assert.deepEqual(h.tl.markersIn({ sinceMs: 1_040_000, untilMs: 1_060_000 }), marks);
  assert.deepEqual(h.tl.markersIn({ sinceMs: 1_060_000, untilMs: 1_070_000 }), []);
  await assert.rejects(h.tl.load({ sinceMs: 5, untilMs: 5 }), RangeError);
});

test('a page asked for longer than the server gives is asked for as long as it gives', async () => {
  const entries = [];
  for (let i = 1; i <= 2300; i++) entries.push(entry(i, 1_000_000 + i * 100, 1_000_000 + i * 100 + 50));
  const h = timeline({ entries, options: { pageLimit: 5000 } });
  const info = await h.tl.load({ sinceMs: 1_000_000, untilMs: 2_000_000 });
  assert.ok(h.calls.list.every((q) => q.limit === 1000), 'never more than 1000');
  assert.equal(h.calls.list.length, 3);
  assert.equal(info.count, 2300);
});

test('sound is fetched lazily near the playhead and let go far from it', async () => {
  const entries = [];
  for (let i = 0; i < 20; i++) entries.push(entry(i + 1, i * 10_000, i * 10_000 + 1000));
  const h = timeline({ entries, options: { aheadMs: 25_000, keepDecodedMs: 30_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 200_000 });
  await until(() => h.tl.clips.filter((c) => c.state === 'ready').length === 3, 1000, 'three clips');
  await tick(5);
  assert.deepEqual(h.calls.sound.sort((a, b) => a - b), [1, 2, 3], 'only what the next 25 s needs');
  h.tl.seek(100_000);
  await until(() => h.tl.clips.filter((c) => c.state === 'ready').length === 3 && h.calls.sound.length === 6, 1000, 'the new window');
  const ready = h.tl.clips.filter((c) => c.state === 'ready').map((c) => c.id);
  assert.deepEqual(ready, [11, 12, 13]);
  assert.deepEqual(sent(h, 'drop').map((m) => m.id).sort((a, b) => a - b), [1, 2, 3], 'the far ones let go in the player too');
});

test('decoded sound is held under maxDecodedMb: the least recently near goes first', async () => {
  const entries = [entry(1, 0, 1000), entry(2, 10_000, 11_000), entry(3, 20_000, 21_000)];
  // One second at 8 kHz is 32000 bytes; room for two.
  const h = timeline({ entries, options: { aheadMs: 2000, keepDecodedMs: 1e9, maxDecodedMb: 70_000 / 1048576 } });
  await h.tl.load({ sinceMs: 0, untilMs: 30_000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'clip 1');
  h.tl.seek(10_000);
  await until(() => h.tl.clips[1].state === 'ready', 1000, 'clip 2');
  h.tl.seek(20_000);
  await until(() => h.tl.clips[2].state === 'ready', 1000, 'clip 3');
  assert.deepEqual(h.tl.clips.map((c) => c.state), ['idle', 'ready', 'ready']);
  assert.deepEqual(sent(h, 'drop').map((m) => m.id), [1]);
  // Back to the first: fetched again.
  h.tl.seek(0);
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'clip 1 again');
  assert.equal(h.calls.sound.filter((id) => id === 1).length, 2);
});

// ---------------------------------------------------------------- playing

test('seek into a clip plays from inside it, without a click', async () => {
  const h = timeline({ entries: [entry(1, 0, 2000, { shape: 'ramp' }), entry(2, 3000, 4000, { level: -0.5 })] });
  await h.tl.load({ sinceMs: 0, untilMs: 5000 });
  await h.tl.play();
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  h.tl.seek(1000);
  await tick();
  const a = await run(h, 100);
  // At 50 ms after the seek: the ramp at 1050 ms of 2000 (0.5 × 1050 / 2000).
  assert.ok(Math.abs(at(a, 50) - 0.2625) < 0.005, `${at(a, 50)}`);
  assert.ok(Math.abs(h.tl.positionMs - 1100) < 40, `${h.tl.positionMs}`);
  // From +0.26 to −0.5 by a seek: ramps, no jump.
  h.tl.seek(3200);
  await tick();
  const b = await run(h, 100);
  const both = new Float32Array([...a.subarray(-200), ...b]);
  let jump = 0;
  for (let i = 1; i < both.length; i++) jump = Math.max(jump, Math.abs(both[i] - both[i - 1]));
  assert.ok(jump < 0.05, `largest step ${jump}`);
  assert.ok(Math.abs(at(b, 60) + 0.5) < 1e-6, `${at(b, 60)}`);
});

test('real and packed: overlaps mixed, silence shortened, the mode switched while playing keeps the real time', async () => {
  const entries = [entry(1, 0, 1000, { level: 0.1 }), entry(2, 500, 1500, { level: 0.2, channel: 2 }), entry(3, 10_000, 11_000, { level: 0.3 })];
  const h = timeline({ entries, options: { mode: 'packed', aheadMs: 60_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 12_000 });
  assert.equal(h.tl.durationOf('real'), 12_000);
  assert.equal(h.tl.durationOf('packed'), 1500 + 250 + 1000 + 250);
  assert.equal(h.tl.toPlayback(10_000), 1750);
  assert.equal(h.tl.toReal(1750), 10_000);
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  await h.tl.play();
  const a = await run(h, 2000);
  assert.ok(Math.abs(at(a, 300) - 0.1) < 1e-6, 'one clip');
  assert.ok(Math.abs(at(a, 700) - 0.3) < 1e-6, 'two clips mixed as heard');
  assert.ok(Math.abs(at(a, 1200) - 0.2) < 1e-6);
  assert.equal(at(a, 1600), 0, 'the shortened silence');
  assert.ok(Math.abs(at(a, 1900) - 0.3) < 1e-6, 'the clip ten seconds later, 250 ms later');
  const real = h.tl.positionMs;
  assert.ok(Math.abs(real - 10_250) < 40, `${real}`);
  h.tl.setMode('real');
  assert.equal(h.tl.mode, 'real');
  assert.equal(h.tl.positionMs, real);
  await tick();
  const b = await run(h, 200);
  assert.ok(Math.abs(h.tl.positionMs - (real + 200)) < 40, `${h.tl.positionMs}`);
  assert.ok(Math.abs(at(b, 100) - 0.3) < 1e-6);
  // In the real mode the silence is real: from 1.5 s, nothing until 10 s.
  h.tl.seek(1400);
  await tick();
  const c = await run(h, 1000);
  assert.equal(at(c, 500), 0);
  assert.ok(Math.abs(h.tl.positionMs - 2400) < 40);
});

test('speed: the playhead moves at the speed; 1.0 is the clips bit for bit', async () => {
  const h = timeline({ entries: [entry(1, 0, 3000, { shape: 'sine', level: 0.5 })] });
  await h.tl.load({ sinceMs: 0, untilMs: 4000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  await h.tl.play();
  const a = await run(h, 300);
  // Past the fade-in, the output is the clip's samples exactly.
  const pcm = new Float32Array(soundOf(entry(1, 0, 3000, { shape: 'sine', level: 0.5 })));
  const start = Math.round(0.1 * SR);
  for (let i = start; i < start + 800; i++) assert.equal(a[i], pcm[i], `sample ${i}`);
  h.tl.setSpeed(2);
  assert.equal(h.tl.speed, 2);
  const p0 = h.tl.positionMs;
  const b = await run(h, 500);
  assert.ok(Math.abs(h.tl.positionMs - p0 - 1000) < 60, `${h.tl.positionMs - p0}`);
  assert.ok(!b.some((v) => !Number.isFinite(v)));
  h.tl.setSpeed(0.5);
  const p1 = h.tl.positionMs;
  await run(h, 400);
  assert.ok(Math.abs(h.tl.positionMs - p1 - 200) < 60, `${h.tl.positionMs - p1}`);
  h.tl.setSpeed(9);
  assert.equal(h.tl.speed, 2, 'held to the range');
});

test('mute and solo: applied at once, next and previous skip what is not heard', async () => {
  const entries = [
    entry(1, 0, 1000, { channel: 1, from_id: 'driver:1', level: 0.1 }),
    entry(2, 2000, 3000, { channel: 2, from_id: 'driver:2', level: 0.2 }),
    entry(3, 4000, 5000, { channel: 1, from_id: 'driver:2', from: 'Dan', level: 0.3 }),
  ];
  const h = timeline({ entries, options: { aheadMs: 60_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 6000 });
  h.tl.setMuted({ channels: [2] });
  assert.equal(h.tl.next().id, 3, 'the muted channel skipped');
  assert.equal(h.tl.positionMs, 4000);
  assert.equal(h.tl.previous().id, 1);
  h.tl.setMuted({});
  assert.equal(h.tl.next().id, 2);
  h.tl.setSolo({ people: ['Dan'] });
  assert.equal(h.tl.next().id, 3);
  h.tl.seek(4500);
  assert.equal(h.tl.previous(), null, 'nothing heard before');
  h.tl.seek(5900);
  assert.equal(h.tl.previous().id, 3, 'past the grace: its own start');
  h.tl.setSolo({});
  // In the player: channel 1 muted while it plays: ramped down, the rest heard.
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  h.tl.setMode('real');
  h.tl.seek(0);
  await h.tl.play();
  const a = await run(h, 300);
  assert.ok(Math.abs(at(a, 250) - 0.1) < 1e-6);
  h.tl.setMuted({ channels: ['1'] });
  await tick();
  const b = await run(h, 100);
  assert.equal(at(b, 50), 0, 'muted at once (after a short ramp)');
  let jump = 0;
  for (let i = 1; i < b.length; i++) jump = Math.max(jump, Math.abs(b[i] - b[i - 1]));
  assert.ok(jump < 0.01, `a ramp, not a step (${jump})`);
  h.tl.seek(2100);
  await tick();
  const c = await run(h, 100);
  assert.ok(Math.abs(at(c, 50) - 0.2) < 1e-6, 'the other channel heard');
});

test('level match: quiet clips brought toward −20 dBFS in the player; off: as recorded', async () => {
  const h = timeline({ entries: [entry(1, 0, 3000, { shape: 'sine', level: 0.02 })], options: { levelMatch: true } });
  await h.tl.load({ sinceMs: 0, untilMs: 4000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  await h.tl.play();
  const rms = (x) => Math.sqrt(x.reduce((s, v) => s + v * v, 0) / x.length);
  const a = await run(h, 1000);
  // 0.02 peak is −37 dBFS RMS: up by the most allowed, 12 dB.
  const db = 20 * Math.log10(rms(a.subarray(SR / 2)));
  assert.ok(Math.abs(db - (20 * Math.log10(0.02 / Math.SQRT2) + 12)) < 0.2, `${db}`);
  h.tl.setLevelMatch(false);
  await tick();
  const b = await run(h, 1000);
  const db2 = 20 * Math.log10(rms(b.subarray(SR / 2)));
  assert.ok(Math.abs(db2 - 20 * Math.log10(0.02 / Math.SQRT2)) < 0.2, `${db2}`);
});

// ---------------------------------------------------------------- waveform, markers

test('waveform: from the server peaks (both forms), from decoded sound, unknown before', async () => {
  const pairs = Buffer.from(new Int8Array([-127, 127, -64, 64]).buffer).toString('base64');
  const entries = [
    // 0–1 s: pairs at 2 a second.
    entry(1, 0, 1000, { peaks: { per_s: 2, pairs } }),
    // 500–1500: magnitudes, overlapping the first.
    entry(2, 500, 1500, { peaks: { per_s: 1, values: [0.75] } }),
    // 5–6 s: none from the server; decoded later.
    entry(3, 5000, 6000, { level: 0.25 }),
  ];
  const h = timeline({ entries, options: { aheadMs: 100 } });
  await h.tl.load({ sinceMs: 0, untilMs: 10_000 });
  const w = h.tl.waveform({ sinceMs: 0, untilMs: 10_000, buckets: 20 });
  assert.equal(w.axis, 'real');
  // Bucket 0 (0–500 ms): the first pair; bucket 1 (500–1000): the second pair and 0.75: the widest.
  assert.deepEqual([w.min[0], w.max[0]], [-1, 1]);
  assert.deepEqual([w.min[1], w.max[1]], [-0.75, 0.75]);
  assert.deepEqual([w.min[2], w.max[2]], [-0.75, 0.75]);
  assert.deepEqual([w.min[4], w.max[4], w.known[4]], [0, 0, true], 'silence is known');
  assert.equal(w.known[10], false, 'no peaks, not decoded');
  assert.deepEqual(h.tl.clipWaveform(3, 4).known, false);
  // The page plays there: decoded, then known.
  h.tl.seek(5000);
  await until(() => h.tl.clips[2].state === 'ready', 1000, 'clip 3');
  const w2 = h.tl.waveform({ sinceMs: 0, untilMs: 10_000, buckets: 20 });
  assert.equal(w2.known[10], true);
  assert.ok(Math.abs(w2.max[10] - 0.25) < 1e-6);
  const cw = h.tl.clipWaveform(3, 4);
  assert.equal(cw.known, true);
  assert.ok(cw.max.every((v) => Math.abs(v - 0.25) < 1e-6));
  // On the packed axis: the silence between is 250 ms at most.
  const p = h.tl.waveform({ sinceMs: 0, untilMs: 10_000, buckets: 4, axis: 'packed' });
  assert.equal(p.axis, 'packed');
  // 0–1500 clips, 250 silence, 1000 clip, 250 silence: 3000 ms in 4 buckets of 750.
  assert.ok(p.max[0] === 1 && p.max[1] === 0.75 && Math.abs(p.max[2] - 0.25) < 1e-6 && Math.abs(p.max[3] - 0.25) < 1e-6, `${p.max}`);
  assert.equal(h.tl.clipWaveform(99, 4), null);
});

test('markers: an event as the playhead crosses one, none for a seek past it', async () => {
  const marks = [
    { id: 1, kind: 'sos', atMs: 300, from: 'Truck 1' },
    { id: 2, kind: 'message', atMs: 700, text: 'on my way' },
    { id: 3, kind: 'message', atMs: 2500 },
  ];
  const h = timeline({ entries: [entry(1, 0, 1000)], markers: async () => marks });
  await h.tl.load({ sinceMs: 0, untilMs: 3000 });
  const got = [];
  h.tl.on('marker', (m) => got.push(m.id));
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  await h.tl.play();
  await run(h, 1000);
  assert.deepEqual(got, [1, 2]);
  h.tl.seek(2800);
  await tick();
  await run(h, 100);
  assert.deepEqual(got, [1, 2], 'jumped over, not crossed');
});

test('markers: taken as the API writes them too; one without a time is told once a load', async () => {
  const good = [
    { id: 'sos:1', kind: 'sos', at_ms: 300, end_ms: 900, from: 'Truck 1' },
    { id: 'msg:2', kind: 'message', at_ms: 700, end_ms: null, text: 'on my way' },
    { id: 'mine', kind: 'note', atMs: 500, endMs: 600 },
  ];
  const bad = [{ id: 'x', kind: 'note', time: 400 }, null, { id: 'y', kind: 'note', at_ms: '400' }];
  let marks = good;
  const h = timeline({ markers: async () => marks, now: () => 3000, options: { followPollMs: 5 } });
  const errors = [];
  h.tl.on('error', (e) => errors.push(e));
  const info = await h.tl.load({ sinceMs: 0, untilMs: 3000 });
  assert.equal(info.markers, 3);
  assert.deepEqual(h.tl.markers.map((m) => [m.id, m.atMs, m.endMs]), [['sos:1', 300, 900], ['mine', 500, 600], ['msg:2', 700, undefined]]);
  assert.equal(h.tl.markers[1], good[2], 'one already in the library names is left as it is');
  assert.deepEqual(h.tl.markersIn({ sinceMs: 800, untilMs: 1000 }).map((m) => m.id), ['sos:1'], 'its end reaches in');
  assert.equal(errors.length, 0);

  marks = [...good, ...bad];
  await h.tl.load({ sinceMs: 0, untilMs: 3000 });
  assert.equal(h.tl.markers.length, 3);
  let polls = 0;
  h.tl.on('loaded', (i) => i.reason === 'follow' && polls++);
  h.tl.follow(true);
  await until(() => polls >= 2, 1000, 'two polls');
  h.tl.follow(false);
  assert.deepEqual(errors.map((e) => [e.code, e.count, e.marker]), [['marker-ignored', 3, bad[0]]]);
});

test('the queries carry the API names', () => {
  assert.equal(recordingsQuery({ sinceMs: 1.5, untilMs: 9.5, limit: 500 }).toString(), 'since_ms=1&until_ms=10&limit=500');
  assert.equal(recordingsQuery({ sinceMs: 0, untilMs: 9, limit: 5, beforeId: 70 }).toString(), 'since_ms=0&until_ms=9&limit=5&before_id=70');
  assert.equal(markersQuery({ sinceMs: 1, untilMs: 9 }).toString(), 'since_ms=1&until_ms=9');
  assert.equal(markersQuery({ sinceMs: 1, untilMs: 9, limit: 10000 }).get('limit'), '10000');
});

// ---------------------------------------------------------------- live, listened, failures

test('live follow: new clips are appended and played at the live edge; scrubbing back leaves live', async () => {
  let now = 10_000;
  const entries = [entry(1, 8000, 9000, { level: 0.1 })];
  const h = timeline({ entries: () => entries, now: () => now, options: { followPollMs: 20, aheadMs: 60_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 10_000 });
  const lives = [];
  h.tl.on('live', (l) => lives.push(l.live));
  const loaded = [];
  h.tl.on('loaded', (i) => loaded.push(i));
  h.tl.follow(true);
  h.tl.goLive();
  assert.equal(h.tl.positionMs, 9000);
  assert.equal(h.tl.live, true);
  await h.tl.play();
  await run(h, 300);
  assert.equal(h.tl.positionMs, 9000, 'waits at the newest sound end');
  assert.equal(h.tl.state, 'playing');
  // A new talk is recorded.
  now = 12_000;
  entries.push(entry(2, 10_500, 11_500, { level: 0.2 }));
  await until(() => loaded.some((i) => i.reason === 'follow' && i.added === 1), 1000, 'the poll');
  assert.equal(h.tl.window.untilMs, 12_000);
  await until(() => h.tl.clips[1].state === 'ready', 1000, 'its sound');
  const a = await run(h, 600);
  assert.ok(a.some((v) => Math.abs(v - 0.2) < 1e-6), 'the new clip heard');
  assert.ok(h.tl.positionMs > 10_500 && h.tl.positionMs < 11_500, `${h.tl.positionMs}`);
  await run(h, 1000);
  assert.equal(h.tl.positionMs, 11_500, 'waits at the new edge');
  assert.equal(h.tl.live, true);
  // Back in time: not live; nothing lost.
  h.tl.seek(8000);
  assert.equal(h.tl.live, false);
  assert.deepEqual(lives, [true, false]);
  assert.equal(h.tl.clips.length, 2);
  h.tl.follow(false);
  assert.equal(h.tl.following, false);
});

test('live follow: a long talk that ends after later, shorter ones is added when it is listed', async () => {
  let now = 1_000_000;
  const entries = [entry(5, 990_000, 992_000)];
  const h = timeline({ entries: () => entries, now: () => now, options: { followPollMs: 5, followLookBackEveryMs: 1000 } });
  await h.tl.load({ sinceMs: 500_000, untilMs: now });
  let polls = 0;
  h.tl.on('loaded', (i) => i.reason === 'follow' && polls++);
  const ids = () => h.tl.clips.map((c) => c.id);
  h.tl.follow(true);
  await until(() => polls >= 1, 1000, 'the first poll');
  // Began within the last minute before the newest seen: at the next poll.
  entries.push(entry(4, 940_000, 1_000_000));
  await until(() => ids().includes(4), 1000, 'the overlap');
  // Began minutes before it: once it is time to look back as far as a talk may last.
  entries.push(entry(3, 510_000, 1_000_000), entry(2, 400_000, 1_000_000));
  const seen = polls;
  await until(() => polls >= seen + 3, 1000, 'polls with a short look back');
  assert.deepEqual(ids(), [4, 5]);
  now += 1000;
  await until(() => ids().includes(3), 1000, 'the long look back');
  assert.deepEqual(ids(), [3, 4, 5], 'each once; none from before the window');
  assert.ok(h.calls.list.every((q) => q.sinceMs >= 500_000));
  h.tl.follow(false);
});

test('live follow: an entry whose bytes change as it moves to the bucket is not fetched again', async () => {
  const entries = [entry(1, 1000, 3000, { bytes: 900 })];
  const h = timeline({ entries: () => entries, now: () => 10_000, options: { followPollMs: 5, aheadMs: 60_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 10_000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  h.tl.follow(true);
  entries[0] = { ...entries[0], bytes: 700 };
  await until(() => h.tl.clips[0].bytes === 700, 1000, 'the poll');
  await tick(20);
  assert.equal(h.tl.clips[0].state, 'ready');
  assert.deepEqual(h.calls.sound, [1]);
  h.tl.follow(false);
});

test('listened: reported once per clip per load, after listenedAfterMs or a short clip whole', async () => {
  const heard = [];
  const h = timeline({
    entries: [entry(1, 0, 2000), entry(2, 2500, 2800)],
    onListened: (e, d) => heard.push([e.id, d.ms]),
    options: { listenedAfterMs: 1000 },
  });
  await h.tl.load({ sinceMs: 0, untilMs: 3000 });
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  await h.tl.play();
  await run(h, 800);
  assert.deepEqual(heard, [], 'not yet a second');
  await run(h, 400);
  assert.equal(heard.length, 1);
  assert.equal(heard[0][0], 1);
  assert.ok(heard[0][1] >= 1000);
  await run(h, 1700);
  assert.deepEqual(heard.map((x) => x[0]), [1, 2], 'the short one when heard whole');
  h.tl.seek(0);
  await tick();
  await run(h, 1500);
  assert.equal(heard.length, 2, 'once per load');
  await h.tl.load({ sinceMs: 0, untilMs: 3000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  await h.tl.play();
  await run(h, 1200);
  assert.equal(heard.length, 3, 'again after a new load');
});

test('a clip whose sound fails: an error names it, it is marked failed, playback goes on', async () => {
  const entries = [entry(1, 0, 500, { fail: true }), entry(2, 600, 900, { corrupt: true }), entry(3, 1000, 1500, { level: 0.2 })];
  const h = timeline({ entries });
  const errors = [];
  h.tl.on('error', (e) => errors.push([e.code, e.entry && e.entry.id]));
  await h.tl.load({ sinceMs: 0, untilMs: 2000 });
  await h.tl.play();
  await until(() => h.tl.clips.every((c) => c.state !== 'idle' && c.state !== 'loading'), 1000, 'all tried');
  const a = await run(h, 1300);
  assert.deepEqual(errors.sort(), [
    ['decode-failed', 2],
    ['fetch-failed', 1],
  ]);
  assert.deepEqual(h.tl.clips.map((c) => c.state), ['failed', 'failed', 'ready']);
  assert.ok(Math.abs(at(a, 1200) - 0.2) < 1e-6, 'the good clip plays');
  assert.equal(h.tl.next(), null, 'failed clips skipped');
});

test('a sound that never comes is given up after the time limit, its place free for the next', async () => {
  const signals = new Map();
  const h = timeline({
    entries: [entry(1, 0, 500), entry(2, 600, 900), entry(3, 1000, 1500, { level: 0.2 })],
    // (A page that doesn't heed the signal.)
    sound: (e, { signal }) => {
      signals.set(e.id, signal);
      return e.id === 3 ? soundOf(e) : new Promise(() => {});
    },
    options: { fetchConcurrency: 1, fetchTimeoutMs: 20 },
  });
  const errors = [];
  h.tl.on('error', (e) => errors.push([e.code, e.entry.id]));
  await h.tl.load({ sinceMs: 0, untilMs: 2000 });
  await until(() => h.tl.clips[2].state === 'ready', 1000, 'the clip after them');
  assert.deepEqual(h.tl.clips.map((c) => c.state), ['failed', 'failed', 'ready']);
  assert.match(h.tl.clips[0].error, /no answer in 0\.02 s/);
  assert.deepEqual(errors, [['fetch-failed', 1], ['fetch-failed', 2]]);
  assert.deepEqual([1, 2, 3].map((id) => signals.get(id).aborted), [true, true, false]);
});

test('a load of another window and a close give up the sounds on their way', async () => {
  const asked = [];
  const h = timeline({
    entries: [entry(1, 0, 1000), entry(2, 100_000, 101_000)],
    sound: (e, { signal }) => new Promise((resolve) => asked.push({ id: e.id, signal, go: () => resolve(soundOf(e)) })),
    options: { fetchConcurrency: 1 },
  });
  const errors = [];
  h.tl.on('error', (e) => errors.push(e));
  await h.tl.load({ sinceMs: 0, untilMs: 10_000 });
  await until(() => asked.length === 1, 1000, 'the first');
  await h.tl.load({ sinceMs: 100_000, untilMs: 110_000 });
  assert.equal(asked[0].signal.aborted, true);
  await until(() => asked.length === 2, 1000, 'the second, not held back by the first');
  assert.equal(asked[1].id, 2);
  // The old answer comes anyway: nothing taken.
  asked[0].go();
  await tick(5);
  assert.deepEqual(sent(h, 'pcm'), []);
  assert.deepEqual(h.tl.clips.map((c) => [c.id, c.state]), [[2, 'loading']]);
  h.tl.close();
  assert.equal(asked[1].signal.aborted, true);
  asked[1].go();
  await tick(5);
  assert.deepEqual(sent(h, 'pcm'), []);
  assert.deepEqual(errors, []);
});

test('the live edge follows what is heard: a failed or muted newest clip does not count', async () => {
  const entries = [entry(1, 0, 1000), entry(2, 2000, 3000, { channel: 2 }), entry(3, 4000, 5000, { fail: true })];
  const h = timeline({ entries, now: () => 6000, options: { followPollMs: 10_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 6000 });
  await until(() => h.tl.clips[2].state === 'failed', 1000, 'the newest failed');
  h.tl.goLive();
  assert.equal(h.tl.positionMs, 3000);
  h.tl.setMuted({ channels: [2] });
  h.tl.goLive();
  assert.equal(h.tl.positionMs, 1000);
  h.tl.setMuted({});
  h.tl.goLive();
  assert.equal(h.tl.positionMs, 3000);
  h.tl.follow(false);
});

test('buffering: a clip whose sound is late holds the playhead at its start', async () => {
  let release;
  const gate = new Promise((r) => {
    release = r;
  });
  const h = timeline({
    entries: [entry(1, 0, 1000, { level: 0.3 })],
    sound: async (e) => {
      await gate;
      return soundOf(e);
    },
  });
  const states = [];
  const clips = [];
  h.tl.on('state', (s) => states.push(s));
  h.tl.on('clip', (c) => clips.push([c.entry.id, c.on]));
  await h.tl.load({ sinceMs: 0, untilMs: 2000 });
  await h.tl.play();
  await run(h, 300);
  assert.equal(h.tl.state, 'buffering');
  assert.equal(h.tl.positionMs, 0);
  assert.deepEqual(h.tl.active, []);
  release();
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  const a = await run(h, 300);
  assert.equal(h.tl.state, 'playing');
  assert.deepEqual(states, ['playing', 'buffering', 'playing']);
  assert.ok(h.tl.positionMs > 200);
  assert.ok(Math.abs(at(a, 200) - 0.3) < 1e-6, 'from its start');
  assert.deepEqual(clips, [[1, true]]);
  assert.equal(h.tl.active[0].id, 1);
  await run(h, 1000);
  assert.deepEqual(clips, [
    [1, true],
    [1, false],
  ]);
  // The window's end: paused there.
  await run(h, 1000);
  assert.equal(h.tl.state, 'paused');
});

test('scrub preview while paused; pause and play ramp; stop goes back; close lets go of everything', async () => {
  const h = timeline({ entries: [entry(1, 0, 2000, { level: 0.4 })], options: { scrubPreviewMs: 100, followPollMs: 10 } });
  await h.tl.load({ sinceMs: 0, untilMs: 3000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  h.tl.seek(500);
  await tick();
  const a = await run(h, 300);
  assert.ok(Math.abs(at(a, 50) - 0.4) < 1e-6, 'a short blip');
  assert.equal(at(a, 200), 0, 'then quiet');
  assert.equal(h.tl.positionMs, 500, 'the playhead stays');
  await h.tl.play();
  const b = await run(h, 200);
  assert.ok(b[0] < 0.1, 'ramped in');
  h.tl.pause();
  await tick();
  const c = await run(h, 100);
  assert.ok(c[0] > 0 && c[0] < 0.4 && at(c, 50) === 0, 'ramped out');
  h.tl.stop();
  assert.equal(h.tl.state, 'stopped');
  assert.equal(h.tl.positionMs, 0);
  h.tl.follow(true);
  const node = h.ctx.nodes[0];
  h.tl.close();
  assert.equal(node.disconnected, true);
  assert.equal(h.ctx.state, 'running', "a context it was given isn't closed");
  assert.deepEqual(h.tl.clips, []);
  assert.throws(() => h.tl.seek(0), (e) => e.code === 'closed');
  await assert.rejects(h.tl.play(), (e) => e.code === 'closed');
  const polls = h.calls.list.length;
  await tick(40);
  assert.equal(h.calls.list.length, polls, 'no more polls');
});

test('the player gets its own context through the unlock path when none is given', async () => {
  const before = globalThis.AudioContext;
  globalThis.AudioContext = FakeContext;
  try {
    const tl = new RecordingTimeline({ list: async () => [], sound: async () => new ArrayBuffer(0), workletUrl: 'tw.js' });
    await tl.unlock();
    assert.equal(tl.audioContext.modules[0], 'tw.js');
    const node = tl.audioContext.nodes[0];
    assert.equal(node.name, 'idn-voice-timeline');
    assert.deepEqual(node.opts.outputChannelCount, [1]);
    const ctx = tl.audioContext;
    tl.close();
    assert.equal(ctx.state, 'closed', 'a context it made is closed');
  } finally {
    globalThis.AudioContext = before;
  }
});

test('packed: muting a channel while playing shortens the axis, the playhead keeps its real time', async () => {
  const entries = [entry(1, 0, 1000, { channel: 2, level: 0.1 }), entry(2, 5000, 7000, { channel: 1, level: 0.2 }), entry(3, 9000, 9500, { channel: 2 })];
  const h = timeline({ entries, options: { mode: 'packed', aheadMs: 60_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 10_000 });
  const loaded = [];
  h.tl.on('loaded', (i) => loaded.push(i.reason));
  assert.equal(h.tl.durationMs, 1000 + 250 + 2000 + 250 + 500 + 250);
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  h.tl.seek(6000);
  await h.tl.play();
  await run(h, 200);
  const real = h.tl.positionMs;
  h.tl.setMuted({ channels: [2] });
  assert.deepEqual(loaded, ['audible']);
  assert.equal(h.tl.durationMs, 250 + 2000 + 250);
  assert.equal(h.tl.toPlayback(real), 250 + (real - 5000));
  await tick();
  const a = await run(h, 200);
  assert.ok(Math.abs(h.tl.positionMs - (real + 200)) < 40, `${h.tl.positionMs} from ${real}`);
  assert.ok(Math.abs(at(a, 100) - 0.2) < 1e-6, 'the same clip goes on');
});

test('level match: the server loudness (loudness_db) is used when the entry has it, else the measurement', async () => {
  // A 0.2 sine: −17 dBFS RMS, so measured it is turned down 3 dB; said to be −40 LUFS it is turned up the most, 12 dB.
  const entries = [
    entry(1, 0, 2000, { shape: 'sine', level: 0.2, loudness_db: -40 }),
    entry(2, 3000, 5000, { shape: 'sine', level: 0.2, loudness_db: null }),
  ];
  const h = timeline({ entries, options: { levelMatch: true } });
  await h.tl.load({ sinceMs: 0, untilMs: 6000 });
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  const [a, b] = h.tl.clips;
  assert.equal(a.levelFrom, 'server');
  assert.equal(a.levelDb, -40);
  assert.ok(Math.abs(a.gainDb - 12) < 1e-9, `${a.gainDb}`);
  assert.equal(b.levelFrom, 'measured');
  assert.ok(Math.abs(b.gainDb - (-20 - 20 * Math.log10(0.2 / Math.SQRT2))) < 0.05, `${b.gainDb}`);
  await h.tl.play();
  const rms = (x) => Math.sqrt(x.reduce((s, v) => s + v * v, 0) / x.length);
  const out = await run(h, 4500);
  const one = 20 * Math.log10(rms(out.subarray(SR / 2, SR + SR / 2)));
  assert.ok(Math.abs(one - (20 * Math.log10(0.2 / Math.SQRT2) + 12)) < 0.3, `the server's loudness: ${one}`);
  const two = 20 * Math.log10(rms(out.subarray(3.5 * SR, 4.4 * SR)));
  assert.ok(Math.abs(two + 20) < 0.3, `measured: ${two}`);
});

test('level match: loudness_db that comes after the sound (a later poll) changes the gain in the player', async () => {
  let now = 10_000;
  const entries = [entry(1, 1000, 3000, { shape: 'sine', level: 0.2 })];
  const h = timeline({ entries: () => entries, now: () => now, options: { levelMatch: true, followPollMs: 20, aheadMs: 60_000 } });
  await h.tl.load({ sinceMs: 0, untilMs: 10_000 });
  await until(() => h.tl.clips[0].state === 'ready', 1000, 'sound');
  assert.equal(h.tl.clips[0].levelFrom, 'measured');
  h.tl.follow(true);
  entries[0] = { ...entries[0], loudness_db: -30 };
  now = 10_500;
  await until(() => h.tl.clips[0].levelFrom === 'server', 1000, 'the poll');
  assert.ok(Math.abs(h.tl.clips[0].gainDb - 10) < 1e-9);
  const g = sent(h, 'gain');
  assert.equal(g.length, 1);
  assert.ok(Math.abs(g[0].level - 10 ** (10 / 20)) < 1e-9);
  assert.equal(h.calls.sound.length, 1, 'not fetched again');
  h.tl.follow(false);
});

test('mute and solo by channel: the id or the channel_name of an entry, either matches', async () => {
  const entries = [
    entry(1, 0, 1000, { channel: 3, channel_name: 'Dispatch', level: 0.1 }),
    entry(2, 2000, 3000, { channel: 4, channel_name: 'Yard', level: 0.2 }),
    // Talk without a channel id (the backend names it only).
    entry(3, 4000, 5000, { channel: undefined, channel_name: 'Yard', level: 0.3 }),
  ];
  const h = timeline({ entries, options: { aheadMs: 60_000, mode: 'packed' } });
  await h.tl.load({ sinceMs: 0, untilMs: 6000 });
  h.tl.setMuted({ channels: ['Yard'] });
  assert.equal(h.tl.next(), null, 'both Yard clips muted by name');
  assert.equal(h.tl.durationMs, 1000 + 250, 'and left out of the packed axis');
  h.tl.setMuted({ channels: [4] });
  assert.equal(h.tl.next().id, 3, 'by id: only the clip with that id');
  h.tl.seek(0);
  h.tl.setMuted({});
  h.tl.setSolo({ channels: ['Dispatch'] });
  assert.equal(h.tl.next(), null, 'solo by name: only Dispatch heard');
  h.tl.setSolo({ channels: ['Yard', 3] });
  h.tl.seek(0);
  assert.deepEqual([h.tl.next().id, h.tl.next().id, h.tl.next()], [2, 3, null], 'a name and an id together');
  // In the player too.
  h.tl.setSolo({});
  h.tl.setMuted({ channels: ['Dispatch'] });
  h.tl.setMode('real');
  await until(() => h.tl.clips.every((c) => c.state === 'ready'), 1000, 'sound');
  h.tl.seek(0);
  await h.tl.play();
  const a = await run(h, 2500);
  assert.equal(at(a, 500), 0, 'Dispatch muted by name');
  assert.ok(Math.abs(at(a, 2300) - 0.2) < 1e-6, 'Yard heard');
});
