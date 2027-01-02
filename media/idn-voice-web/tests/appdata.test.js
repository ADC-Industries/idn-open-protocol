// App data: requests and answers, refusals, pushes, and long messages in pieces.
import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { PieceJoiner, PushesHad, cutPieces, utf8Length } from '../src/appdata.js';
import { VoiceClient } from '../src/client.js';
import { hello, makeServer, tick, until } from './fake.js';

const made = [];
afterEach(() => {
  for (const v of made.splice(0)) v.close();
});

async function online(h = hello(), server = makeServer()) {
  const voice = new VoiceClient({ url: 'wss://voice.example.com/voice/ws', WebSocket: server.WebSocket, audio: null, reconnectDelay: () => 5 });
  made.push(voice);
  const p = voice.connect();
  server.last.open();
  server.last.recv(h);
  await p;
  return { voice, ws: server.last, server };
}

const requests = (ws) => ws.sent.filter((m) => m.t === 'data');
const parts = (ws) => ws.sent.filter((m) => m.t === 'data_part');
const small = () => hello({ link: { ...hello().link, data_piece_bytes: 1024 } });
const code = (c) => (e) => e.code === c;

test('a request is answered by its id, with or without a payload', async () => {
  const { voice, ws } = await online();
  const one = voice.requestData('a/one', 'x');
  const two = voice.requestData('a.two', '');
  const [r1, r2] = requests(ws);
  assert.deepEqual(r1, { t: 'data', id: r1.id, topic: 'a/one', payload: 'x' });
  assert.notEqual(r1.id, r2.id);
  ws.recv({ t: 'data_answer', id: r2.id, status: 'ok' });
  ws.recv({ t: 'data_answer', id: r1.id, status: 'no_such', payload: 'y' });
  assert.deepEqual(await one, { status: 'no_such', payload: 'y' });
  assert.deepEqual(await two, { status: 'ok', payload: null });
});

test('a page loaded again makes other ids than the one before', async () => {
  const ids = [];
  for (let i = 0; i < 2; i++) {
    const { voice, ws } = await online();
    voice.requestData('t', 'x').catch(() => {});
    voice.requestData('t', 'x').catch(() => {});
    const [a, b] = requests(ws).map((m) => m.id);
    assert.ok(Number.isSafeInteger(a) && a > 0);
    assert.equal(b, a + 1);
    ids.push(a);
  }
  assert.notEqual(ids[0], ids[1]);
});

test("the application's own id goes on the wire, once at a time, and again for a retry", async () => {
  const { voice, ws } = await online();
  const first = voice.requestData('t', 'x', { id: 'order-7', timeoutMs: 10 });
  await assert.rejects(voice.requestData('t', 'x', { id: 'order-7' }), code('bad_request'));
  for (const id of ['', 'é'.repeat(33), 7]) await assert.rejects(voice.requestData('t', 'x', { id }), code('bad_request'));
  await assert.rejects(first, code('timeout'));
  const again = voice.requestData('t', 'x', { id: 'order-7' });
  assert.deepEqual(requests(ws).map((m) => m.id), ['order-7', 'order-7']);
  ws.recv({ t: 'data_answer', id: 'order-7', status: 'ok' });
  assert.equal((await again).status, 'ok');
});

test("a refusal rejects the request its ref names, with the server's code, and no command", async () => {
  const { voice, ws } = await online();
  voice._dataId = 0;
  const sent = voice.sendMessage({ channel: 3 }, 'one'); // its ref is 1, as the request's id
  const asked = voice.requestData('t', 'x');
  const errors = [];
  voice.on('error', (m) => errors.push(m.code));
  ws.recv({ t: 'error', what: 'data', error: 'no program is listening', code: 'not_running', ref: requests(ws)[0].id });
  await assert.rejects(asked, (e) => e.code === 'not_running' && e.what === 'data');
  ws.recv({ t: 'pong' });
  await sent;
  assert.deepEqual(errors, ['not_running']);
});

test('no answer in time is timeout; a late answer is ignored', async () => {
  const { voice, ws } = await online();
  await assert.rejects(voice.requestData('t', 'x', { timeoutMs: 10 }), code('timeout'));
  ws.recv({ t: 'data_answer', id: requests(ws)[0].id, status: 'ok' });
});

test('a dropped link rejects with machine_offline and nothing is sent again', async () => {
  const { voice, ws, server } = await online();
  const asked = voice.requestData('t', 'x');
  ws.drop();
  await assert.rejects(asked, code('machine_offline'));
  await assert.rejects(voice.requestData('t', 'x'), code('machine_offline'));
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await tick(10);
  assert.deepEqual(requests(ws2), []);
});

test('closing rejects what waits', async () => {
  const { voice } = await online();
  const asked = voice.requestData('t', 'x');
  voice.close();
  await assert.rejects(asked, code('closed'));
});

test('refused here: switched off, too large, a bad topic or payload', async () => {
  const { voice, ws } = await online(hello({ features: { voice: true, messaging: true, data: false } }));
  await assert.rejects(voice.requestData('t', 'x'), code('turned_off'));
  const told = [];
  voice.on('features', (f) => told.push(f.data));
  ws.recv({ t: 'features', voice: true, messaging: true, data: true });
  assert.deepEqual(told, [true]);
  for (const topic of ['', 'a b', 'a'.repeat(65), 7]) await assert.rejects(voice.requestData(topic, 'x'), code('bad_request'));
  await assert.rejects(voice.requestData('t', { a: 1 }), code('bad_request'));
  await assert.rejects(voice.requestData('t', '\ud800'), code('bad_request'));
  await assert.rejects(voice.requestData('t', 'é'.repeat(8193)), code('too_large'));
  assert.throws(() => voice.send({ t: 'data' }), TypeError);
  assert.deepEqual(requests(ws), []);
});

test('the limit the server tells is the one kept', async () => {
  const { voice, ws } = await online(hello({ link: { ...hello().link, data_max_bytes: 1024 } }));
  await assert.rejects(voice.requestData('t', 'a'.repeat(1025)), code('too_large'));
  voice.requestData('t', 'a'.repeat(1024)).catch(() => {});
  assert.equal(requests(ws).length, 1);
});

test('a push comes to onData and as the data event', async () => {
  const { voice, ws } = await online();
  const seen = [];
  const events = [];
  const off = voice.onData((topic, payload) => seen.push([topic, payload]));
  voice.on('data', (d) => events.push(d));
  ws.recv({ t: 'data', topic: 'n', payload: 'p' });
  off();
  ws.recv({ t: 'data', topic: 'n', payload: 'q' });
  assert.deepEqual(seen, [['n', 'p']]);
  assert.deepEqual(events, [{ topic: 'n', payload: 'p' }, { topic: 'n', payload: 'q' }]);
});

test('a numbered push is told once and acknowledged each time it comes', async () => {
  const { voice, ws, server } = await online(hello({ data_from: 'stream-1' }));
  const seen = [];
  voice.onData((topic, payload) => seen.push(payload));
  const acks = (of) => of.sent.filter((m) => m.t === 'data_ack').map((m) => m.seq);
  const push = (to, seq, payload) => to.recv({ t: 'data', seq, topic: 't', payload });
  push(ws, 1, 'a');
  push(ws, 2, 'b');
  push(ws, 1, 'a');
  ws.recv({ t: 'data', topic: 't', payload: 'plain' });
  await until(() => acks(ws).length > 0);
  assert.deepEqual(acks(ws), [[1, 2, 1]], 'together, and none for the one without a number');
  assert.deepEqual(seen, ['a', 'b', 'plain']);
  assert.throws(() => voice.send({ t: 'data_ack', seq: [9] }), TypeError);

  // The link lost: the next connection names the stream, and what comes again is no news.
  const next = server.next();
  ws.drop();
  const ws2 = await next;
  assert.equal(new URL(ws2.url).searchParams.get('data_ack'), '1');
  assert.equal(new URL(ws2.url).searchParams.get('data_from'), 'stream-1');
  ws2.open();
  ws2.recv(hello({ data_from: 'stream-1' }));
  push(ws2, 2, 'b');
  push(ws2, 3, 'c');
  await until(() => acks(ws2).length > 0);
  assert.deepEqual(acks(ws2), [[2, 3]]);
  assert.deepEqual(seen, ['a', 'b', 'plain', 'c']);

  // A server that has forgotten the stream: another, from its start.
  const last = server.next();
  ws2.drop();
  const ws3 = await last;
  ws3.open();
  ws3.recv(hello({ data_from: 'stream-2' }));
  push(ws3, 1, 'new');
  assert.equal(seen.at(-1), 'new');
});

test('with a credential the first message tells of app data', async () => {
  const server = makeServer();
  const voice = new VoiceClient({ url: 'wss://voice.example.com/voice/ws', signIn: { credential: 'c' }, WebSocket: server.WebSocket, audio: null, reconnectDelay: () => 5 });
  made.push(voice);
  const p = voice.connect();
  server.last.open();
  await until(() => server.last.sent.length > 0);
  assert.deepEqual(server.last.sent[0], { t: 'auth', credential: 'c', data_ack: 1 });
  server.last.recv(hello({ data_from: 's' }));
  await p;
  const next = server.next();
  server.last.drop();
  const ws = await next;
  assert.equal(new URL(ws.url).searchParams.get('data_from'), null, 'never in the address');
  ws.open();
  await until(() => ws.sent.length > 0);
  assert.deepEqual(ws.sent[0], { t: 'auth', credential: 'c', data_ack: 1, data_from: 's' });
});

test('pushes had are known by their numbers, a window back', () => {
  const had = new PushesHad();
  had.stream('a', true);
  assert.deepEqual([1, 3, 2, 1, 3].map((n) => had.fresh(n)), [true, true, true, false, false]);
  had.stream(undefined, false);
  assert.equal(had.from, 'a', 'a later hello may leave it out');
  assert.equal(had.fresh(2), false);
  assert.equal(had.fresh(5000), true);
  assert.equal(had.fresh(3976), false, 'too old: had');
  assert.equal(had.fresh(3977), true);
  had.stream(undefined, true);
  assert.equal(had.from, null);
  assert.equal(had.fresh(1), true);
});

test('pieces are cut between characters, within their size in UTF-8 bytes', () => {
  const text = `a${'é€😀'.repeat(400)}z`;
  for (const max of [4, 5, 1024]) {
    const pieces = cutPieces(text, max);
    assert.equal(pieces.join(''), text);
    for (const p of pieces) {
      assert.ok(utf8Length(p) <= max);
      assert.ok(!/\p{Surrogate}/u.test(p), 'no half of a pair');
    }
  }
  assert.equal(utf8Length(text), Buffer.byteLength(text));
});

test('a long request goes in pieces with an SOS between them, the next one after it', async () => {
  const { voice, ws } = await online(small());
  const payload = 'é😀'.repeat(1000);
  const long = voice.requestData('long', payload);
  const next = voice.requestData('next', 'x');
  voice.sos().catch(() => {});
  await until(() => requests(ws).length === 1);
  const sent = ws.sent.filter((m) => ['data', 'data_part', 'sos'].includes(m.t));
  const got = parts(ws);
  assert.ok(got.length > 5);
  assert.deepEqual(sent.map((m) => m.t).slice(0, 3), ['data_part', 'sos', 'data_part']);
  assert.equal(sent.at(-1).topic, 'next', 'it waited its turn');
  got.forEach((p, i) => {
    assert.deepEqual([p.n, p.i, p.of], [got[0].n, i, got.length]);
    assert.ok(utf8Length(p.s) <= 1024);
  });
  const whole = JSON.parse(got.map((p) => p.s).join(''));
  assert.deepEqual(whole, { t: 'data', id: whole.id, topic: 'long', payload });
  ws.recv({ t: 'data_answer', id: whole.id, status: 'ok' });
  ws.recv({ t: 'data_answer', id: requests(ws)[0].id, status: 'ok' });
  await long;
  await next;
  // The counter goes on for the connection.
  voice.requestData('again', payload).catch(() => {});
  assert.equal(parts(ws).at(-1).n, got[0].n + 1);
});

test('a backed-up socket holds the next piece', async () => {
  const { voice, ws } = await online(small());
  ws.bufferedAmount = 5000;
  voice.requestData('t', 'a'.repeat(3000)).catch(() => {});
  await tick(15);
  assert.equal(parts(ws).length, 0);
  ws.bufferedAmount = 0;
  await until(() => parts(ws).length === 3);
});

test('a request given up stops its pieces, and a retry goes once', async () => {
  const { voice, ws } = await online(small());
  ws.bufferedAmount = 5000;
  const long = voice.requestData('t', 'a'.repeat(3000), { id: 'k', timeoutMs: 10 });
  await assert.rejects(long, code('timeout'));
  voice.requestData('t', 'b', { id: 'k' }).catch(() => {});
  ws.bufferedAmount = 0;
  await until(() => requests(ws).length === 1);
  await tick(15);
  assert.equal(requests(ws).length, 1);
  assert.equal(parts(ws).length, 0);
});

test('a drop in the middle of the pieces ends them', async () => {
  const { voice, ws, server } = await online(small());
  const long = voice.requestData('t', 'a'.repeat(3000));
  ws.drop();
  await assert.rejects(long, code('machine_offline'));
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(small());
  await tick(10);
  assert.deepEqual(parts(ws2), []);
  voice.requestData('t', 'a'.repeat(3000)).catch(() => {});
  await until(() => parts(ws2).length === 3);
  assert.equal(parts(ws2)[0].n, 1, 'a new connection counts from the start');
});

function inPieces(ws, n, message, max = 7) {
  const pieces = cutPieces(JSON.stringify(message), max);
  return pieces.map((s, i) => () => ws.recv({ t: 'data_part', n, i, of: pieces.length, s }));
}

test('incoming pieces are joined, for a push and for an answer', async () => {
  const { voice, ws } = await online();
  const seen = [];
  voice.onData((topic, payload) => seen.push(payload));
  for (const send of inPieces(ws, 1, { t: 'data', topic: 'n', payload: 'é€😀'.repeat(20) })) send();
  assert.deepEqual(seen, ['é€😀'.repeat(20)]);
  const asked = voice.requestData('t', 'x');
  for (const send of inPieces(ws, 2, { t: 'data_answer', id: requests(ws)[0].id, status: 'ok', payload: 'long'.repeat(20) })) send();
  assert.equal((await asked).payload, 'long'.repeat(20));
});

test('an unfinished set is dropped by a new one or a piece out of order', async () => {
  const { voice, ws } = await online();
  const seen = [];
  voice.onData((topic) => seen.push(topic));
  const push = (topic) => ({ t: 'data', topic, payload: 'a'.repeat(30) });
  const a = inPieces(ws, 1, push('a'));
  const b = inPieces(ws, 2, push('b'));
  a[0]();
  for (const send of b) send();
  for (const send of a.slice(1)) send();
  const c = inPieces(ws, 3, push('c'));
  c[0]();
  c[2]();
  for (const send of c.slice(1)) send();
  for (const send of inPieces(ws, 4, push('d'))) send();
  assert.deepEqual(seen, ['b', 'd']);
  assert.equal(new PieceJoiner().add({ n: 1, i: 1, of: 2, s: 'x' }), null);
});

test('only app data comes in pieces', async () => {
  const { voice, ws } = await online();
  for (const send of inPieces(ws, 1, { t: 'bye', why: 'no' })) send();
  assert.equal(voice.state, 'online');
});
