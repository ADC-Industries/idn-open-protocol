// The rules this library and the native client library both keep, from one list of cases
// (core/idn-voice-client/tests/client-rules.json) that the tests of both read: what is
// written twice, once in Rust and once in JavaScript, is checked against the same thing.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { afterEach, test } from 'node:test';
import { PieceJoiner, cutPieces, validId, validTopic } from '../src/appdata.js';
import { VoiceClient, rejoinDelayMs } from '../src/client.js';
import { Jitter } from '../src/jitter.js';
import { Outbox } from '../src/outbox.js';
import {
  BACKOFF_RANDOM,
  BYE_NEW_CREDENTIAL,
  BYE_RECONNECT,
  HEADER,
  LINK_SETTINGS,
  LIVED_MS,
  MAX_PACKET,
  SAMPLES_PER_MS,
  TALK_INTERRUPTED,
  Uplink,
  backoffMs,
  deadAt,
  defaultLink,
  frameMsOf,
  learnLink,
} from '../src/protocol.js';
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

for (const c of RULES.dead_link.cases) {
  test(`shared cases: a dead link: ${c.name}`, () => {
    const start = 50_000;
    const uplink = new Uplink(start);
    const pings = [];
    let heard = start;
    c.steps.forEach((step, i) => {
      const [[what, v]] = Object.entries(step);
      const at = `step ${i}: ${JSON.stringify(step)}`;
      switch (what) {
        case 'talk': {
          const [first, every, count, bytes] = v;
          for (let n = 0; n < count; n++) uplink.wrote(bytes, start + first + n * every);
          break;
        }
        case 'ping':
          pings.push(uplink.ping(start + v));
          break;
        case 'pong':
          heard = start + v;
          uplink.pong(pings.shift(), start + v);
          break;
        case 'heard':
          heard = start + v;
          break;
        case 'dead': {
          const dead = pings.length ? deadAt(pings[0], uplink, heard, c.connect_ms) - start : null;
          assert.equal(dead, v, at);
          break;
        }
        default:
          assert.fail(`an unknown step: ${at}`);
      }
    });
  });
}

test('shared cases: how long and how many commands wait', () => {
  const o = new Outbox();
  for (const [t, s] of Object.entries(RULES.commands.holds_s)) assert.equal(o.hold({ t }), s * 1000, t);
  for (const t of ['join', 'leave']) assert.equal(o.hold({ t }), Infinity, t);
  assert.equal(o.max, RULES.commands.most);
});

for (const c of RULES.commands.cases) {
  test(`shared cases: commands: ${c.name}`, () => {
    const o = new Outbox({ max: c.most });
    let conn = 1;
    let pings = 0;
    let pongs = 0;
    let dropped = [];
    c.steps.forEach((step, i) => {
      const [[what, v]] = Object.entries(step);
      const at = `step ${i}: ${JSON.stringify(step)}`;
      switch (what) {
        case 'add':
          dropped.push(...o.add({ t: v[0], id: v[1] }, 0).dropped);
          break;
        case 'joins':
          for (let n = 0; n < v; n++) dropped.push(...o.add({ t: 'join', channel: n }, 0).dropped);
          break;
        case 'send':
          pings++;
          for (const e of o.toSend(conn)) o.sent(e, conn, pings);
          break;
        case 'pong':
          o.pong(++pongs);
          break;
        case 'drop':
          dropped.push(...o.dropped());
          conn++;
          break;
        case 'waiting':
          assert.deepEqual(o.entries.filter((e) => e.conn === null && e.msg.t !== 'join').map((e) => e.msg.id), v, at);
          break;
        case 'dropped':
          assert.deepEqual(dropped.map((e) => e.msg.t), v, at);
          dropped = [];
          break;
        default:
          assert.fail(`an unknown step: ${at}`);
      }
    });
  });
}

test('shared cases: the wait before joining a channel again', () => {
  for (const { code, refused, least_ms } of RULES.rejoin_wait.cases) {
    const at = `${code}, ${refused}`;
    assert.equal(rejoinDelayMs(refused, code, () => 0), least_ms, at);
    assert.equal(rejoinDelayMs(refused, code, () => 1), least_ms && least_ms * 2, at);
  }
});

for (const c of RULES.sign_in.cases) {
  test(`shared cases: a sign-in refused: ${c.error}`, async () => {
    const server = makeServer();
    const voice = new VoiceClient({
      url: 'wss://voice.example.com/voice/ws',
      signIn: { credential: 'idnp1.a.b' },
      WebSocket: server.WebSocket,
      audio: null,
      reconnectDelay: () => 0,
    });
    made.push(voice);
    const online = voice.connect();
    server.last.open();
    await tick();
    server.last.recv(hello());
    await online;
    // Back after a drop, and refused.
    server.last.drop();
    const ws = await server.next();
    ws.open();
    await tick();
    ws.recv({ t: 'error', what: 'auth', error: c.error, code: c.code });
    assert.equal(voice.state, browser(c.then) === 'end' ? 'closed' : 'reconnecting');
  });
}

test('shared cases: the values of hello.link', () => {
  const mine = RULES.link_settings.cases.filter((c) => c.only !== 'native');
  assert.deepEqual(mine.map((c) => c.name).sort(), Object.keys(LINK_SETTINGS).sort());
  for (const { name, default: d, least, most } of mine) {
    const given = (v) => learnLink(defaultLink(), { [name]: v })[name];
    assert.equal(defaultLink()[name], d, name);
    assert.equal(given(least - 1), least, name);
    assert.equal(given(least), least, name);
    assert.equal(given(most), most, name);
    assert.equal(given(most + 1), most, name);
    // No number, or not given: as it was.
    assert.equal(given('x'), d, name);
    assert.equal(learnLink(defaultLink(), {})[name], d, name);
  }
  // (What isn't one of these is kept as sent.)
  assert.equal(learnLink(defaultLink(), { resume_s: 120 }).resume_s, 120);
});

test('shared cases: app data', () => {
  const { topics, ids, cuts, joins } = RULES.data;
  for (const t of topics.good) assert.ok(validTopic(t), t);
  for (const t of topics.bad) assert.ok(!validTopic(t), t);
  for (const id of ids.good) assert.ok(validId(id), id);
  for (const id of ids.bad) assert.ok(!validId(id), id);
  for (const { text, size, pieces } of cuts) assert.deepEqual(cutPieces(text, size), pieces, text);
  for (const { name, pieces, whole } of joins) {
    const j = new PieceJoiner();
    assert.deepEqual(pieces.map(([n, i, of, s]) => j.add({ n, i, of, s })), whole, name);
  }
});

test('shared cases: numbers', () => {
  const { packet_max, frame_header, frame_ms } = RULES.numbers;
  assert.equal(MAX_PACKET, packet_max);
  assert.equal(HEADER, frame_header);
  for (const { given, used } of frame_ms) assert.equal(frameMsOf(given), used);
});
