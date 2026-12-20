import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Jitter, extendSeq } from '../src/jitter.js';
import { Mixer, StreamPlayer } from '../src/player.js';
import { RatePuller, Resampler } from '../src/resample.js';

const F20 = 960;
const F10 = 480;

/** Pops until something plays; returns how many pops it took. */
function popsUntilPlay(j, most = 1000) {
  for (let i = 1; i <= most; i++) if (j.pop().type === 'play') return i;
  return -1;
}

test('playing starts once the start level waits', () => {
  const j = new Jitter(200, 2000);
  assert.equal(j.targetMs(), 200);
  for (let s = 0; s < 9; s++) j.push(s, s, F20);
  // Nine frames wait (180 ms): still priming; the tenth starts it.
  assert.equal(j.pop().type, 'silence');
  j.push(9, 9, F20);
  const p = j.pop();
  assert.equal(p.type, 'play');
  assert.equal(p.payload, 0);
});

test('a short talk is heard once its first frame has waited the start', () => {
  const j = new Jitter(100, 2000);
  j.push(0, 'a', F20);
  j.push(1, 'b', F20);
  // Five pops (100 ms at 20 ms) and it plays though only two came.
  assert.equal(popsUntilPlay(j), 5);
  assert.equal(j.pop().payload, 'b');
});

test('the start in 10 ms frames counts twice the frames', () => {
  const j = new Jitter(20, 2000);
  j.push(0, 0, F10);
  assert.equal(j.pop().type, 'silence');
  j.push(1, 1, F10);
  assert.equal(j.pop().type, 'play');
});

test('an underrun is a stall: concealed, then the target grows by the wait', () => {
  const j = new Jitter(40, 2000);
  for (let s = 0; s < 2; s++) j.push(s, s, F20);
  assert.equal(j.pop().type, 'play');
  assert.equal(j.pop().type, 'play');
  // Nothing: three stall frames (concealment asked for each).
  assert.deepEqual(j.pop(), { type: 'stall', n: 1 });
  assert.deepEqual(j.pop(), { type: 'stall', n: 2 });
  assert.deepEqual(j.pop(), { type: 'stall', n: 3 });
  j.push(2, 2, F20);
  const p = j.pop();
  assert.equal(p.type, 'play');
  assert.equal(p.payload, 2);
  assert.equal(j.counters.stalls, 1);
  // Grown by the wait (3 frames, 60 ms) from 40 ms.
  assert.equal(j.targetMs(), 100);
});

test('one stall grows the target by 100 ms at most, and never past the maximum', () => {
  const j = new Jitter(40, 120);
  j.push(0, 0, F20);
  j.push(1, 1, F20);
  j.pop();
  j.pop();
  for (let i = 0; i < 20; i++) j.pop(); // 20 frames of wait (400 ms), under the 1 s idle
  j.push(2, 2, F20);
  j.pop();
  assert.equal(j.targetMs(), 120);
  const k = new Jitter(40, 2000);
  k.push(0, 0, F20);
  k.push(1, 1, F20);
  k.pop();
  k.pop();
  for (let i = 0; i < 20; i++) k.pop();
  k.push(2, 2, F20);
  k.pop();
  assert.equal(k.targetMs(), 140);
});

test('quiet for a second is the end of a talk: the target goes halfway back', () => {
  const j = new Jitter(40, 2000);
  j.push(0, 0, F20);
  j.push(1, 1, F20);
  j.pop();
  j.pop();
  for (let i = 0; i < 4; i++) j.pop();
  j.push(2, 2, F20);
  j.pop(); // a stall of 4 frames: 40 + 80 = 120 ms
  assert.equal(j.targetMs(), 120);
  let p;
  for (let i = 0; i < 60; i++) p = j.pop();
  assert.equal(p.type, 'silence');
  assert.ok(j.idle());
  assert.equal(j.targetMs(), 80); // halfway back: 2 of its 4 frames above the start
});

test('the target shrinks slowly while steady, not below the start', () => {
  const j = new Jitter(40, 2000);
  j.push(0, 0, F20);
  j.push(1, 1, F20);
  j.pop();
  j.pop();
  for (let i = 0; i < 4; i++) j.pop();
  let s = 2;
  j.push(s++, 0, F20);
  j.pop();
  assert.equal(j.targetMs(), 120);
  // 5 s played without a stall: one frame less (20 ms).
  for (let i = 0; i < 250; i++) {
    j.push(s++, 0, F20);
    assert.equal(j.pop().type, 'play');
  }
  assert.equal(j.targetMs(), 100);
  for (let i = 0; i < 250 * 10; i++) {
    j.push(s++, 0, F20);
    j.pop();
  }
  assert.equal(j.targetMs(), 40);
});

test('a seq gap asks once for concealment and plays on from the next frame', () => {
  const j = new Jitter(20, 2000);
  j.push(0, 'a', F20);
  assert.equal(j.pop().payload, 'a');
  j.push(3, 'd', F20);
  const p = j.pop();
  assert.equal(p.type, 'lost');
  assert.equal(p.next, 'd');
  assert.equal(j.counters.lost, 2);
  assert.equal(j.pop().payload, 'd');
});

test('late frames and duplicates are dropped, counted', () => {
  const j = new Jitter(40, 2000);
  j.push(5, 'f', F20);
  j.push(5, 'f again', F20);
  assert.equal(j.counters.duplicates, 1);
  j.push(6, 'g', F20);
  j.push(7, 'h', F20);
  assert.equal(j.pop().payload, 'f');
  // 4 came after 5 was played: late.
  j.push(4, 'e', F20);
  assert.equal(j.counters.late, 1);
  // 6 again while still waiting: a duplicate.
  j.push(6, 'g again', F20);
  assert.equal(j.counters.duplicates, 2);
  assert.equal(j.pop().payload, 'g');
  assert.equal(j.pop().payload, 'h');
});

test('numbers starting again on a quiet stream start it afresh', () => {
  const j = new Jitter(20, 2000);
  for (let s = 100; s < 103; s++) j.push(s, s, F20);
  for (let i = 0; i < 3; i++) j.pop();
  // Quiet (a stall), then a new talk counting from 0.
  j.pop();
  j.push(0, 'new', F20);
  assert.equal(popsUntilPlay(j), 1);
});

test('seq wraps as serial numbers', () => {
  assert.equal(extendSeq(0, 2 ** 32 + 0xffffffff), 2 ** 33);
  assert.equal(extendSeq(0xffffffff, 2 ** 33), 2 ** 33 - 1);
  const j = new Jitter(20, 2000);
  j.push(0xfffffffe, 'a', F20);
  j.push(0xffffffff, 'b', F20);
  j.push(0, 'c', F20);
  j.push(1, 'd', F20);
  assert.deepEqual([j.pop(), j.pop(), j.pop(), j.pop()].map((p) => p.payload), ['a', 'b', 'c', 'd']);
});

test('a burst is caught up: frames beyond the target are excess', () => {
  const j = new Jitter(100, 2000);
  for (let s = 0; s < 50; s++) j.push(s, s, F20);
  assert.equal(j.excess(), 45);
  assert.equal(j.excessMs(), 900);
});

// ---------------------------------------------------------------- the player

function tone(n, amp) {
  const p = new Float32Array(n);
  for (let i = 0; i < n; i++) p[i] = amp * Math.sin((2 * Math.PI * 440 * i) / 48000);
  return [p];
}

function pullMs(mixer, ms) {
  const out = [new Float32Array(ms * 48), new Float32Array(ms * 48)];
  mixer.pull(out);
  return out;
}

test('a burst after a drop is caught up faster than real time', () => {
  const p = new StreamPlayer({ startMs: 100, maxMs: 2000 });
  // 2 s of sound arrive at once (40 frames), half of it silence.
  for (let s = 0; s < 100; s++) p.push(s, s % 2 ? tone(F20, 0.3) : [new Float32Array(F20)]);
  const out = [new Float32Array(F20), new Float32Array(F20)];
  let pulls = 0;
  while (p.jitter.waiting() > 0 && pulls < 1000) {
    out[0].fill(0);
    out[1].fill(0);
    p.mixInto(out, 1);
    pulls++;
  }
  // 100 frames played in far fewer pulls than 100: silence skipped, speech spliced.
  assert.ok(pulls < 75, `pulls ${pulls}`);
  assert.ok(p.skipped > 0 && p.spliced > 0);
});

test('two talkers are mixed, each channel at its volume, muted silences all', () => {
  const m = new Mixer();
  m.setLimits({ startMs: 20, maxMs: 2000 }, new Map());
  m.push(1, 7, 3, 0, tone(F20, 0.2));
  m.push(1, 8, 4, 0, tone(F20, 0.2));
  m.setVolume(4, 0);
  const out = pullMs(m, 20);
  const peak = Math.max(...out[0].map(Math.abs));
  assert.ok(Math.abs(peak - 0.2) < 0.01, `peak ${peak}`);
  assert.deepEqual(out[0], out[1]);
  m.push(1, 7, 3, 1, tone(F20, 0.2));
  m.muted = true;
  const quiet = pullMs(m, 20);
  assert.equal(Math.max(...quiet[0].map(Math.abs)), 0);
  assert.equal(m.stats().streams, 2);
});

test('a stereo stream keeps its two sides', () => {
  const m = new Mixer();
  m.setLimits({ startMs: 20, maxMs: 2000 }, new Map());
  m.push(3, 0, 5, 0, [new Float32Array(F20).fill(0.1), new Float32Array(F20).fill(-0.1)]);
  const out = pullMs(m, 20);
  assert.ok(Math.abs(out[0][100] - 0.1) < 1e-6 && Math.abs(out[1][100] + 0.1) < 1e-6);
});

test('frames of 10 and 20 ms each play for their own length', () => {
  const m = new Mixer();
  m.setLimits({ startMs: 10, maxMs: 2000 }, new Map());
  m.push(1, 1, 1, 0, tone(F10, 0.2));
  m.push(1, 1, 1, 1, tone(F20, 0.2));
  const out = pullMs(m, 30);
  // 30 ms of sound with no hole.
  const rmsOf = (a, b) => Math.sqrt(out[0].slice(a, b).reduce((s, v) => s + v * v, 0) / (b - a));
  assert.ok(rmsOf(0, 480) > 0.1 && rmsOf(480, 1440) > 0.1);
});

test('a lost frame is concealed, not left silent', () => {
  const p = new StreamPlayer({ startMs: 20, maxMs: 2000 });
  p.push(0, tone(F20, 0.3));
  p.push(2, tone(F20, 0.3));
  const out = [new Float32Array(F20 * 3), new Float32Array(F20 * 3)];
  p.mixInto(out, 1);
  const mid = out[0].slice(F20, 2 * F20);
  assert.ok(Math.max(...mid.map(Math.abs)) > 0.05);
  assert.equal(p.jitter.counters.lost, 1);
});

// ---------------------------------------------------------------- rates

test('a 44.1 kHz microphone comes out at 48 kHz', () => {
  const r = new Resampler(44100, 48000);
  let n = 0;
  for (let i = 0; i < 100; i++) n += r.process(new Float32Array(441)).length;
  assert.ok(Math.abs(n - 48000) <= 2, `${n}`);
  const same = new Resampler(48000, 48000);
  const x = new Float32Array([1, 2, 3]);
  assert.equal(same.process(x), x);
});

test('a ramp stays a ramp through the converter', () => {
  const r = new Resampler(24000, 48000);
  const out = [...r.process(Float32Array.from({ length: 10 }, (_, i) => i)), ...r.process(Float32Array.from({ length: 10 }, (_, i) => i + 10))];
  for (let i = 0; i < out.length; i++) assert.ok(Math.abs(out[i] - i / 2) < 1e-6, `${i}: ${out[i]}`);
});

test('a mix at 48 kHz is pulled at 44.1 kHz in blocks of 128', () => {
  let made = 0;
  const p = new RatePuller(48000, 44100, 2, (planes) => {
    for (let i = 0; i < planes[0].length; i++) {
      planes[0][i] = made + i;
      planes[1][i] = -(made + i);
    }
    made += planes[0].length;
  });
  const out = [new Float32Array(128), new Float32Array(128)];
  let last = -1;
  for (let k = 0; k < 345; k++) {
    p.pull(out);
    for (let i = 0; i < 128; i++) {
      assert.ok(out[0][i] > last, 'rising');
      assert.equal(out[1][i], -out[0][i]);
      last = out[0][i];
    }
  }
  // 345 × 128 samples at 44.1 kHz is about 1 s: about 48,000 made.
  assert.ok(Math.abs(made - 48000) < 1000, `${made}`);
});
