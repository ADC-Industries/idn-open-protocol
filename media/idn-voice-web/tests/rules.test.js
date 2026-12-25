// The rules this library and the native client library both keep, from one list of cases
// (core/idn-voice-client/tests/client-rules.json) that the tests of both read: what is
// written twice, once in Rust and once in JavaScript, is checked against the same thing.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { afterEach, test } from 'node:test';
import { VoiceClient } from '../src/client.js';
import { Jitter } from '../src/jitter.js';
import { BACKOFF_RANDOM, BYE_NEW_CREDENTIAL, BYE_RECONNECT, LIVED_MS, SAMPLES_PER_MS, TALK_INTERRUPTED, backoffMs } from '../src/protocol.js';
import { hello, makeServer, tick } from './fake.js';

const RULES = JSON.parse(readFileSync(new URL('../../../core/idn-voice-client/tests/client-rules.json', import.meta.url), 'utf8'));

/** A value of a case for this library: its own where the two libraries differ. */
const browser = (v) => (v !== null && typeof v === 'object' && !Array.isArray(v) ? v.browser : v);

const made = [];
afterEach(() => {
  for (const v of made.splice(0)) v.close();
});

test('shared cases: the reconnect back-off', () => {
  const { lived_ms, random_part, waits } = RULES.backoff;
  assert.equal(LIVED_MS, lived_ms);
  assert.equal(BACKOFF_RANDOM, random_part);
  assert.equal(backoffMs(0), 0, 'at once after a connection that lived');
  for (const w of waits) {
    assert.equal(backoffMs(w.failures, () => 0), w.most_ms);
    assert.equal(backoffMs(w.failures, () => 1), w.least_ms);
  }
});

test('shared cases: which bye connects again', () => {
  const known = new Set(RULES.bye.cases.map((c) => c.why));
  for (const why of [...BYE_RECONNECT, ...BYE_NEW_CREDENTIAL]) assert.ok(known.has(why), `${why}: no case`);
  for (const { why, then } of RULES.bye.cases) {
    const does = BYE_RECONNECT.has(why) ? 'again' : BYE_NEW_CREDENTIAL.has(why) ? 'new credential' : 'end';
    assert.equal(does, browser(then), why);
  }
});

test('shared cases: which end of a talk starts it again', () => {
  const known = new Set(RULES.talk_off.cases.map((c) => c.why));
  for (const why of TALK_INTERRUPTED) assert.ok(known.has(why), `${why}: no case`);
  for (const { why, again } of RULES.talk_off.cases) assert.equal(TALK_INTERRUPTED.has(why), again, why);
});

/** What a pop gave, as the cases write it (a frame's payload here is its seq). */
function said(p) {
  switch (p.type) {
    case 'play':
      return `play ${p.payload}`;
    case 'lost':
      return `lost ${p.next}`;
    case 'stall':
      return `stall ${p.n}`;
    default:
      return p.type;
  }
}

for (const c of RULES.jitter.cases) {
  test(`shared cases: jitter: ${c.name}`, () => {
    const j = new Jitter(c.start_ms, c.max_ms);
    if (c.frame_ms) j.setUnit(c.frame_ms * SAMPLES_PER_MS);
    c.steps.forEach((step, i) => {
      const [[what, v]] = Object.entries(step);
      const at = `step ${i}: ${JSON.stringify(step)}`;
      const run = (f) => {
        for (let n = v[0]; n <= v[1]; n++) f(n);
      };
      switch (what) {
        case 'push':
          for (const s of v) j.push(s, s);
          break;
        case 'push_run':
          run((s) => j.push(s, s));
          break;
        case 'pop':
          for (const want of v) assert.equal(said(j.pop()), want, at);
          break;
        case 'silences':
          for (let n = 0; n < v; n++) assert.equal(said(j.pop()), 'silence', at);
          break;
        case 'plays':
          run((s) => assert.equal(said(j.pop()), `play ${s}`, at));
          break;
        case 'stalls':
          run((n) => assert.equal(said(j.pop()), `stall ${n}`, at));
          break;
        case 'end':
          j.end();
          break;
        case 'limits':
          j.setLimits(v[0], v[1]);
          break;
        case 'target':
          assert.equal(j.target, v, at);
          break;
        case 'excess':
          assert.equal(j.excess(), v, at);
          break;
        case 'waiting':
          assert.equal(j.waiting(), v, at);
          break;
        case 'counters':
          for (const [name, want] of Object.entries(v)) assert.equal(j.counters[name], want, `${name}, ${at}`);
          break;
        default:
          assert.fail(`an unknown step: ${at}`);
      }
    });
  });
}

for (const c of RULES.joins.cases) {
  test(`shared cases: joins: ${c.name}`, async () => {
    const server = makeServer();
    const voice = new VoiceClient({ url: 'wss://voice.example.com/voice/ws', WebSocket: server.WebSocket, audio: null });
    made.push(voice);
    const online = voice.connect();
    const ws = server.last;
    ws.open();
    await tick();
    const channels = [[3, 'Crew'], [4, 'Yard'], [9, 'Gate']].map(([id, name]) => ({ id, name }));
    ws.recv(hello({ channels }));
    await online;
    c.steps.forEach((step, i) => {
      const [[what, v]] = Object.entries(step);
      const at = `step ${i}: ${JSON.stringify(step)}`;
      switch (what) {
        // (One refused, or not answered before the end, rejects.)
        case 'join':
          voice.join(v).catch(() => {});
          break;
        case 'leave':
          voice.leave(v).catch(() => {});
          break;
        case 'server':
          ws.recv(v);
          break;
        case 'remembered':
          assert.deepEqual([...voice._remembered.keys()].sort((a, b) => a - b), browser(v), at);
          break;
        case 'pending':
          assert.deepEqual(voice._outbox.entries.filter((e) => e.msg.t === 'join').map((e) => e.msg.channel), browser(v), at);
          break;
        default:
          assert.fail(`an unknown step: ${at}`);
      }
    });
  });
}
