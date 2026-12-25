import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { VoiceClient } from '../src/client.js';
import { buildFrame } from '../src/protocol.js';
import { fakeAudio, hello, makeServer, tick, until } from './fake.js';

const URL_WS = 'wss://voice.example.com/voice/ws';

// Every client made is closed after its test, passed or failed (no timers left behind).
const made = [];
afterEach(() => {
  for (const v of made.splice(0)) v.close();
});

function client(server, opts = {}) {
  return track(new VoiceClient({
    url: URL_WS,
    WebSocket: server.WebSocket,
    audio: null,
    reconnectDelay: () => 5,
    ...opts,
  }));
}

function track(v) {
  made.push(v);
  return v;
}

/** Connects: the socket opens, signs in if asked, and the server says hello. */
async function online(voice, server, h = hello()) {
  const p = voice.connect();
  const ws = server.last ?? (await server.next());
  ws.open();
  await tick();
  ws.recv(h);
  await p;
  return ws;
}

// ------------------------------------------------------------------ signing in

test('credential: the auth frame goes first and nothing else before hello', async () => {
  const server = makeServer();
  const voice = client(server, { signIn: { credential: 'idnp1.abc.secret' } });
  const states = [];
  voice.on('state', (s) => states.push(s));
  const p = voice.connect();
  const ws = server.last;
  assert.equal(ws.url, `${URL_WS}?auth=first`);
  // Commands asked for before hello wait.
  const joined = voice.join(3);
  ws.open();
  await tick();
  assert.deepEqual(ws.sent, [{ t: 'auth', credential: 'idnp1.abc.secret' }]);
  await tick(20);
  assert.equal(ws.sent.length, 1, 'nothing else before hello');
  ws.recv(hello());
  const h = await p;
  assert.equal(h.sid, 17);
  assert.deepEqual(ws.texts().slice(1), [{ t: 'join', channel: 3 }]);
  ws.recv({ t: 'joined', channel: 3, may_talk: true });
  assert.equal((await joined).channel, 3);
  assert.deepEqual(states, ['connecting', 'online']);
  assert.equal(voice.state, 'online');
  voice.close();
});

test('credential: a function is asked again at each reconnect', async () => {
  const server = makeServer();
  let n = 0;
  const voice = client(server, { signIn: { credential: async () => `idnp1.k.${++n}` } });
  const ws1 = await online(voice, server);
  assert.deepEqual(ws1.sent[0], { t: 'auth', credential: 'idnp1.k.1' });
  ws1.drop();
  const ws2 = await server.next();
  ws2.open();
  await until(() => ws2.sent.length > 0);
  assert.deepEqual(ws2.sent[0], { t: 'auth', credential: 'idnp1.k.2' });
  voice.close();
});

test('credential: an error answer rejects connect() with its text and nothing is tried again', async () => {
  const server = makeServer();
  const voice = client(server, { signIn: { credential: 'idnp1.bad.x' } });
  const p = voice.connect();
  const ws = server.last;
  ws.open();
  await tick();
  ws.recv({ t: 'error', what: 'auth', error: 'not a credential of this site' });
  await assert.rejects(p, (e) => e.message === 'not a credential of this site' && e.code === 'auth');
  assert.equal(voice.state, 'closed');
  await tick(30);
  assert.equal(server.sockets.length, 1);
  voice.close();
});

test("a fault of the server's own before hello is tried again", async () => {
  const server = makeServer();
  const voice = client(server);
  const p = voice.connect();
  server.last.open();
  server.last.recv(hello());
  await p;
  server.last.drop();
  const ws = await server.next();
  ws.open();
  ws.recv({ t: 'error', what: 'auth', error: "your settings can't be read now; try again", code: 'internal' });
  const again = await server.next();
  again.open();
  again.recv(hello());
  await until(() => voice.state === 'online');
});

test('credential: never sent over plain ws:// to another machine', () => {
  const server = makeServer();
  assert.throws(() => client(server, { url: 'ws://192.168.1.5:8080/voice/ws', signIn: { credential: 'x' } }), /plain/);
});

test('guest: the name in the address, nothing sent before hello', async () => {
  const server = makeServer();
  const voice = client(server, { signIn: { guest: 'Visitor 1' } });
  const p = voice.connect();
  const ws = server.last;
  assert.equal(ws.url, `${URL_WS}?guest=Visitor+1`);
  ws.open();
  await tick(10);
  assert.equal(ws.sent.length, 0);
  ws.recv(hello({ users: [] }));
  await p;
  assert.equal(voice.state, 'online');
  voice.close();
});

test('cookie: the plain address, nothing sent before hello', async () => {
  const server = makeServer();
  const voice = client(server, { signIn: { cookie: true } });
  const p = voice.connect();
  const ws = server.last;
  assert.equal(ws.url, URL_WS);
  ws.open();
  await tick(10);
  assert.equal(ws.sent.length, 0);
  ws.recv(hello());
  await p;
  voice.close();
});

test('a first try that cannot connect rejects connect()', async () => {
  const server = makeServer();
  const voice = client(server);
  const p = voice.connect();
  server.last.drop();
  await assert.rejects(p, (e) => e.code === 'unreachable');
  assert.equal(voice.state, 'closed');
  voice.close();
});

// ------------------------------------------------------------------ the session

test('keep-alive: a ping every hello.link.ping_s, answered by pong', async () => {
  const server = makeServer();
  const voice = client(server);
  const h = hello();
  h.link.ping_s = 0.03;
  const ws = await online(voice, server, h);
  await tick(110);
  const pings = ws.sent.filter((m) => m.t === 'ping').length;
  assert.ok(pings >= 2 && pings <= 5, `pings ${pings}`);
  voice.close();
  assert.deepEqual(ws.sent[ws.sent.length - 1], { t: 'bye' });
});

test('a ping unanswered with nothing else from the server is a dead link', async () => {
  const server = makeServer();
  const voice = client(server);
  const h = hello();
  h.link.ping_s = 0.05;
  h.link.link_connect_ms = 500; // 2 s at the least
  const ws = await online(voice, server, h);
  const t0 = Date.now();
  const ws2 = await server.next();
  const took = Date.now() - t0;
  assert.ok(took >= 1900 && took < 3500, `took ${took}`);
  assert.equal(ws.closedBy, 'client');
  voice.close();
  void ws2;
});

test('reconnect after a drop: the channels are joined again before anything else', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws1 = await online(voice, server);
  const j3 = voice.join(3);
  const j4 = voice.join(4, { password: 'pw' });
  ws1.recv({ t: 'joined', channel: 3, may_talk: true });
  ws1.recv({ t: 'joined', channel: 4, may_talk: true });
  await Promise.all([j3, j4]);
  const states = [];
  const rejoins = [];
  voice.on('state', (s, d) => states.push([s, d.attempt]));
  voice.on('rejoin', (r) => rejoins.push(r.channels));
  // A command asked for while the link is down waits for the new session.
  ws1.drop();
  const msg = voice.sendMessage({ channel: 3 }, 'back soon');
  const ws2 = await server.next();
  ws2.open();
  await tick();
  ws2.recv(hello());
  await until(() => ws2.texts().length >= 3);
  assert.deepEqual(ws2.texts().slice(0, 3), [
    { t: 'join', channel: 3 },
    { t: 'join', channel: 4, password: 'pw' },
    { t: 'message', channel: 3, text: 'back soon' },
  ]);
  assert.deepEqual(rejoins, [[3, 4]]);
  assert.deepEqual(states, [['reconnecting', 1], ['online', undefined]]);
  ws2.recv({ t: 'pong' });
  await msg;
  voice.close();
});

test('a channel the server took the session out of is not joined again', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws1 = await online(voice, server);
  voice.join(3).catch(() => {});
  ws1.recv({ t: 'joined', channel: 3, may_talk: true });
  ws1.recv({ t: 'left', channel: 3, why: 'access changed' });
  ws1.drop();
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await tick(10);
  assert.deepEqual(ws2.texts(), []);
  voice.close();
});

test('a join refused is not remembered, and its promise rejects', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws = await online(voice, server);
  const j = voice.join(4, { password: 'wrong' });
  ws.recv({ t: 'error', what: 'join', error: 'wrong password' });
  await assert.rejects(j, /wrong password/);
  ws.drop();
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await tick(10);
  assert.deepEqual(ws2.texts(), []);
  voice.close();
});

test('commands are kept until a pong confirms them, and sent again after a drop if not', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws1 = await online(voice, server);
  const a = voice.sendMessage({ channel: 3 }, 'one');
  ws1.recv({ t: 'pong' }); // confirms "one"
  await a;
  voice.sendMessage({ user: 'user-b' }, 'two').catch(() => {});
  ws1.drop(); // "two" never confirmed
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await until(() => ws2.texts().length >= 1);
  assert.deepEqual(ws2.texts(), [{ t: 'message', user: 'user-b', text: 'two' }]);
  voice.close();
});

test('a second hello replaces what the client knew of itself', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws = await online(voice, server, hello({ joined: [{ channel: 3, may_talk: true }] }));
  assert.equal(voice.me.name, 'user-a');
  assert.deepEqual([...voice.joined.keys()], [3]);
  const seen = [];
  voice.on('hello', (h) => seen.push(h.me.name));
  ws.recv(
    hello({
      me: { name: 'Driver One', key: 'driver:D1042', roles: ['driver'], talk_default: 4 },
      channels: [hello().channels[1]],
      joined: [{ channel: 4, may_talk: false }],
    }),
  );
  assert.deepEqual(seen, ['Driver One']);
  assert.equal(voice.me.key, 'driver:D1042');
  assert.deepEqual([...voice.joined.entries()], [[4, { may_talk: false }]]);
  assert.deepEqual(voice.channels.map((c) => c.id), [4]);
  assert.equal(voice.talkDefault, 4);
  assert.equal(voice.state, 'online');
  voice.close();
});

test('settings come in two shapes: an answer, and the site-wide one', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const p = voice.setInstantFrom('dispatch');
  assert.deepEqual(ws.texts().pop(), { t: 'settings', settings: { instant_from: 'dispatch' } });
  // The site-wide shape first: not the answer.
  ws.recv({ t: 'settings', latency: 'low', frame_ms: 10, link: { ping_s: 5, jitter_start_ms: 20, jitter_max_ms: 1500 } });
  assert.equal(voice.latency, 'low');
  assert.equal(voice.frameMs, 10);
  assert.equal(voice.link.ping_s, 5);
  assert.deepEqual(audio.limits.site, { startMs: 20, maxMs: 1500 });
  assert.equal(voice.instantFrom, 'anyone');
  ws.recv({ t: 'settings', settings: { instant_from: 'dispatch' } });
  const answer = await p;
  assert.equal(answer.settings.instant_from, 'dispatch');
  assert.equal(voice.instantFrom, 'dispatch');
  voice.close();
});

test('sos and its acknowledgement', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws = await online(voice, server);
  const sent = voice.sos({ position: { lat: 53.3498, lon: -6.2603 }, text: 'slid off the road' });
  assert.deepEqual(ws.texts().pop(), { t: 'sos', position: { lat: 53.3498, lon: -6.2603 }, text: 'slid off the road' });
  ws.recv({ t: 'sos_sent', id: 4 });
  assert.equal((await sent).id, 4);
  const alerts = [];
  voice.on('sos', (m) => alerts.push(m));
  ws.recv({ t: 'sos', sos: { id: 4, from: 'Driver One', count: 1 }, realert: false });
  assert.equal(alerts[0].sos.id, 4);
  const ack = voice.ackSos(4);
  assert.deepEqual(ws.texts().pop(), { t: 'sos_ack', id: 4 });
  ws.recv({ t: 'sos_ack', id: 4, by: 'user-a', time_ms: 1 });
  assert.equal((await ack).by, 'user-a');
  voice.close();
});

test('a final bye closes; too far behind reconnects', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws1 = await online(voice, server);
  ws1.recv({ t: 'bye', why: 'too far behind' });
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await until(() => voice.state === 'online');
  const closed = new Promise((r) => voice.on('state', (s, d) => s === 'closed' && r(d.why)));
  ws2.recv({ t: 'bye', why: 'your account was removed' });
  assert.equal(await closed, 'your account was removed');
  await tick(20);
  assert.equal(server.sockets.length, 2);
  voice.close();
});

test('sound frames go to the audio backend when listening, not otherwise', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  ws.recvBinary(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 5, packet: [0xf8, 1] }));
  assert.equal(audio.received.length, 1);
  assert.equal(audio.received[0].seq, 5);
  voice.close();
  const server2 = makeServer();
  const audio2 = fakeAudio();
  const deaf = client(server2, { audio: audio2, listen: false });
  const ws2 = await online(deaf, server2);
  ws2.recvBinary(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 5, packet: [0xf8, 1] }));
  assert.equal(audio2.received.length, 0);
  deaf.close();
});

test('history, missed and replay resolve with their answers', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const h = voice.history({ channel: 3 });
  const m = voice.missed(1764140000000);
  const r = voice.replay(77);
  assert.deepEqual(ws.texts().slice(-3), [
    { t: 'history', channel: 3 },
    { t: 'missed', since_ms: 1764140000000 },
    { t: 'replay', id: 77 },
  ]);
  ws.recv({ t: 'history', to: { channel: 3 }, messages: [{ seq: 1, text: 'hi' }] });
  ws.recv({ t: 'missed', transmissions: [{ id: 77 }] });
  ws.recv({ t: 'replay_end', id: 77 });
  assert.equal((await h).messages[0].text, 'hi');
  assert.equal((await m).transmissions[0].id, 77);
  assert.equal((await r).id, 77);
  assert.equal(audio.replayEnds, 1);
  voice.close();
});

// ------------------------------------------------------------------ talk

test('a talk: the start with its number, sound only after talking on, then off', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const talks = [];
  voice.on('talk', (t) => talks.push([t.on, t.why]));
  const p = voice.startTalk({ channel: 4 });
  await until(() => ws.texts().length === 1, 500, 'the talk start');
  assert.deepEqual(ws.texts()[0], { t: 'talk', on: true, channel: 4, n: 1 });
  assert.equal(audio.micFrameMs, 10, "the channel's frame length");
  // Before the server's talking on: held, not sent.
  audio.packet(0xf0, 1);
  audio.packet(0xf0, 2);
  assert.equal(ws.binaries().length, 0);
  ws.recv({ t: 'talking', on: true, n: 1, latency: 'standard', frame_ms: 20 });
  const on = await p;
  assert.deepEqual(on, { n: 1, latency: 'standard', frame_ms: 20 });
  assert.deepEqual(audio.frameMs, [20], 'the server said 20 ms: the encoder follows');
  await until(() => ws.binaries().length === 2, 500, 'the held packets');
  audio.packet(0xf8, 3);
  assert.deepEqual(ws.binaries(), [
    [1, 0xf0, 1],
    [1, 0xf0, 2],
    [1, 0xf8, 3],
  ]);
  voice.stopTalk();
  assert.deepEqual(ws.texts().pop(), { t: 'talk', on: false });
  assert.equal(audio.stopped, 1);
  ws.recv({ t: 'talking', on: false, why: 'released', n: 1 });
  assert.deepEqual(talks, [
    [true, undefined],
    [false, 'released'],
  ]);
  // The next start has a new number.
  voice.startTalk({ user: 'user-b' }).catch(() => {});
  await until(() => ws.texts().length === 3);
  assert.deepEqual(ws.texts()[2], { t: 'talk', on: true, user: 'user-b', n: 2 });
  voice.close();
});

test('busy: the start is refused, the microphone stops', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const busy = [];
  voice.on('busy', (m) => busy.push(m.by));
  const p = voice.startTalk({ channel: 3 });
  await until(() => ws.texts().length === 1);
  audio.packet(0xf8, 1);
  ws.recv({ t: 'busy', channel: 3, by: 'user-b' });
  await assert.rejects(p, (e) => e.code === 'busy' && e.by === 'user-b');
  assert.deepEqual(busy, ['user-b']);
  assert.equal(audio.stopped, 1);
  assert.equal(ws.binaries().length, 0);
  assert.equal(voice.talk, null);
  voice.close();
});

test('taken: dispatch took the floor, the talk ends', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const p = voice.startTalk({ channel: 3 });
  await until(() => ws.texts().length === 1);
  ws.recv({ t: 'talking', on: true, n: 1, latency: 'standard', frame_ms: 20 });
  await p;
  const ends = [];
  const taken = [];
  voice.on('taken', (m) => taken.push(m.by));
  voice.on('talk', (t) => ends.push(t.why));
  ws.recv({ t: 'taken', channel: 3, by: 'dispatch' });
  ws.recv({ t: 'talking', on: false, why: 'taken', n: 1 });
  assert.deepEqual(taken, ['dispatch']);
  assert.deepEqual(ends, ['taken']);
  assert.equal(voice.talk, null);
  audio.packet(0xf8, 9);
  assert.equal(ws.binaries().length, 0);
  voice.close();
});

test('a talk held through a drop starts again on the new session after the joins, with a new number', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws1 = await online(voice, server);
  voice.join(3).catch(() => {});
  ws1.recv({ t: 'joined', channel: 3, may_talk: true });
  const p = voice.startTalk({ channel: 3 });
  await until(() => ws1.texts().some((m) => m.t === 'talk'));
  ws1.recv({ t: 'talking', on: true, n: 1, latency: 'standard', frame_ms: 20 });
  await p;
  ws1.drop();
  // Spoken while the link is down: held.
  audio.packet(0xf8, 7);
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await until(() => ws2.texts().length >= 2);
  assert.deepEqual(ws2.texts().slice(0, 2), [
    { t: 'join', channel: 3 },
    { t: 'talk', on: true, channel: 3, n: 2 },
  ]);
  assert.equal(ws2.binaries().length, 0);
  ws2.recv({ t: 'talking', on: true, n: 2, latency: 'standard', frame_ms: 20 });
  await until(() => ws2.binaries().length === 1);
  assert.deepEqual(ws2.binaries()[0], [1, 0xf8, 7]);
  voice.close();
});

test('startTalk with no target uses talk_default; with none it says so', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server, hello({ me: { name: 'user-a', key: 'user-a', talk_default: 3 } }));
  voice.startTalk().catch(() => {});
  await until(() => ws.texts().length === 1);
  assert.deepEqual(ws.texts()[0], { t: 'talk', on: true, channel: 3, n: 1 });
  voice.close();
  const server2 = makeServer();
  const v2 = client(server2, { audio: fakeAudio() });
  await online(v2, server2);
  await assert.rejects(v2.startTalk(), (e) => e.code === 'no-target');
  await assert.rejects(v2.startTalk({ channel: 3, user: '' }), (e) => e.code === 'bad-target');
  v2.close();
});

test('a refused microphone fails startTalk clearly and sends nothing', async () => {
  const server = makeServer();
  const voice = client(server, { audio: fakeAudio({ refuse: true }) });
  const ws = await online(voice, server);
  await assert.rejects(voice.startTalk({ channel: 3 }), (e) => e.code === 'mic-refused' && /microphone was refused/.test(e.message));
  assert.deepEqual(ws.texts(), []);
  voice.close();
});

test('without audio the control side works and a talk says it cannot', async () => {
  const server = makeServer();
  const voice = client(server);
  await online(voice, server);
  assert.deepEqual(await voice.checkCapabilities(), { talk: false, listen: false });
  await assert.rejects(voice.startTalk({ channel: 3 }), (e) => e.code === 'no-audio');
  voice.close();
});

test('a talk released before the server answered still sends what was said, then off', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  voice.startTalk({ channel: 3 }).catch(() => {});
  await until(() => ws.texts().length === 1);
  audio.packet(0xf8, 1);
  voice.stopTalk();
  assert.equal(ws.texts().length, 1, 'no off before the start is answered');
  ws.recv({ t: 'talking', on: true, n: 1, latency: 'standard', frame_ms: 20 });
  await until(() => ws.texts().length === 2);
  assert.deepEqual(ws.binaries(), [[1, 0xf8, 1]]);
  assert.deepEqual(ws.texts()[1], { t: 'talk', on: false });
  voice.close();
});

test('close signs off, rejects what waits and ends the talk', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const h = voice.history({ user: 'user-b' });
  const states = [];
  voice.on('state', (s) => states.push(s));
  voice.close();
  await assert.rejects(h, (e) => e.code === 'closed');
  assert.deepEqual(ws.sent[ws.sent.length - 1], { t: 'bye' });
  assert.deepEqual(states, ['closed']);
  assert.ok(audio.closed);
  await assert.rejects(voice.connect(), (e) => e.code === 'closed');
});

test('an expired sign-in with a credential function reconnects with a fresh one; with a text it ends', async () => {
  const server = makeServer();
  let n = 0;
  const voice = client(server, { signIn: { credential: () => `idnp1.k.${++n}` } });
  const ws1 = await online(voice, server);
  ws1.recv({ t: 'bye', why: 'your sign-in expired' });
  const ws2 = await server.next();
  ws2.open();
  await until(() => ws2.sent.length > 0);
  assert.deepEqual(ws2.sent[0], { t: 'auth', credential: 'idnp1.k.2' });
  voice.close();
  const server2 = makeServer();
  const fixed = client(server2, { signIn: { credential: 'idnp1.k.x' } });
  const w = await online(fixed, server2);
  w.recv({ t: 'bye', why: 'your sign-in expired' });
  await until(() => fixed.state === 'closed');
  await tick(20);
  assert.equal(server2.sockets.length, 1);
});

test('the default talk channel follows channels messages', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws = await online(voice, server, hello({ me: { name: 'user-a', key: 'person:U17', person: { id: 'U17', name: 'user-a' }, talk_default: 3 } }));
  assert.equal(voice.talkDefault, 3);
  ws.recv({ t: 'channels', channels: hello().channels, talk_default: null });
  assert.equal(voice.talkDefault, null);
  ws.recv({ t: 'channels', channels: hello().channels, talk_default: 4 });
  assert.equal(voice.talkDefault, 4);
});

test('instant_fixed is read from hello and the settings answer', async () => {
  const server = makeServer();
  const voice = client(server);
  await online(voice, server, hello({ settings: { instant_from: 'dispatch', instant_fixed: true } }));
  assert.equal(voice.instantFrom, 'dispatch');
  assert.equal(voice.instantFixed, true);
});

test('a refused command rejects its promise and comes as an error event', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws = await online(voice, server);
  const errors = [];
  voice.on('error', (m) => errors.push(m.error));
  const c = voice.call('driver:D1');
  ws.recv({ t: 'error', what: 'call', error: 'not allowed to call them' });
  await assert.rejects(c, (e) => e.code === 'refused' && e.what === 'call');
  assert.deepEqual(errors, ['not allowed to call them']);
});

test("the server's error on a talk start refuses the talk", async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const t = voice.startTalk({ user: 'driver:D1' });
  await until(() => ws.texts().length === 1);
  ws.recv({ t: 'error', what: 'talk', error: 'not allowed to talk to them directly' });
  await assert.rejects(t, (e) => e.code === 'refused' && /not allowed/.test(e.message));
  assert.equal(audio.stopped, 1);
  assert.equal(voice.talk, null);
});

test('a talk into a call ends with the call: the microphone stops', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const on = voice.startTalk({ call: 9 });
  await until(() => ws.texts().some((m) => m.t === 'talk'));
  const { n } = ws.texts().find((m) => m.t === 'talk');
  ws.recv({ t: 'talking', on: true, n, latency: 'standard', frame_ms: 20 });
  await on;
  const ends = [];
  voice.on('talk', (t) => ends.push(t.why));
  ws.recv({ t: 'talking', on: false, n, why: 'call ended' });
  ws.recv({ t: 'call', call: 9, state: 'ended', why: 'hung up', with: 'bob', missed: false });
  assert.deepEqual(ends, ['call ended']);
  assert.equal(audio.stopped, 1);
  assert.equal(voice.talk, null);
});

test('a dispatch line: one driver answered, talked and written to by channel and key', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const voice = client(server, { audio });
  const ws = await online(voice, server);
  const on = voice.startTalk({ channel: 3, user: 'driver:D1' });
  await until(() => ws.texts().some((m) => m.t === 'talk'));
  const start = ws.texts().find((m) => m.t === 'talk');
  assert.deepEqual(start, { t: 'talk', on: true, channel: 3, user: 'driver:D1', n: start.n });
  ws.recv({ t: 'talking', on: true, n: start.n, latency: 'standard', frame_ms: 20, conversation: 'driver:D1', conversation_name: 'Dan' });
  await on;
  assert.deepEqual(voice.talk.target, { channel: 3, user: 'driver:D1' });
  const ends = [];
  voice.on('talk', (t) => ends.push(t.why));
  ws.recv({ t: 'talking', on: false, n: start.n, why: 'driver left', conversation: 'driver:D1', conversation_name: 'Dan' });
  assert.deepEqual(ends, ['driver left']);
  assert.equal(voice.talk, null);

  voice.sendMessage({ channel: 3, user: 'driver:D1' }, 'gate 2').catch(() => {});
  assert.deepEqual(ws.texts().at(-1), { t: 'message', channel: 3, user: 'driver:D1', text: 'gate 2' });
  // The history of one conversation is not taken for the whole line's.
  let whole = null;
  const one = voice.history({ channel: 3, user: 'driver:D1' });
  const all = voice.history({ channel: 3 }).then((h) => (whole = h));
  ws.recv({ t: 'history', to: { channel: 3, user: 'driver:D1' }, messages: [] });
  assert.equal((await one).to.user, 'driver:D1');
  assert.equal(whole, null);
  ws.recv({ t: 'history', to: { channel: 3, user: null }, messages: [] });
  await all;
  assert.throws(() => voice.sendMessage({ channel: 3, user: 7 }, 'x'), TypeError);
});

test('lastDriver: the driver who talked last in a dispatch line, not who answered', async () => {
  const server = makeServer();
  const voice = client(server);
  const ws = await online(voice, server);
  const talker = (sid, key, conversation) => ({ sid, name: key, key, conversation, conversation_name: conversation && `name of ${conversation}` });
  const talkers = (...list) => ws.recv({ t: 'talkers', channel: 3, talkers: list });
  assert.equal(voice.lastDriver(3), null);
  const [d1, d2] = [talker(5, 'driver:D1', 'driver:D1'), talker(6, 'driver:D2', 'driver:D2')];
  talkers(d1);
  assert.deepEqual(voice.lastDriver(3), { key: 'driver:D1', name: 'name of driver:D1' });
  // Both at once: the one who started last, whatever the order they are listed in.
  talkers(d2, d1);
  assert.equal(voice.lastDriver(3).key, 'driver:D2');
  talkers(d1);
  assert.equal(voice.lastDriver(3).key, 'driver:D2');
  // A dispatcher's answer and an announcement change nothing; nor does another channel.
  talkers(talker(7, 'desk', 'driver:D1'), talker(8, 'desk-2', null));
  ws.recv({ t: 'talkers', channel: 4, talkers: [{ sid: 9, name: 'x', key: 'x' }] });
  assert.equal(voice.lastDriver(3).key, 'driver:D2');
  assert.equal(voice.lastDriver(4), null);
  talkers();
  talkers(d1);
  assert.equal(voice.lastDriver(3).key, 'driver:D1');
  ws.recv({ t: 'left', channel: 3, why: 'access changed' });
  assert.equal(voice.lastDriver(3), null);
});
