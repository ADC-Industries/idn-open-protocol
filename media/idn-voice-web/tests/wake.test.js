// A page back from a sleep: the link asked at once, and replaced when it is dead.
import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { VoiceClient } from '../src/client.js';
import { watchWake } from '../src/wake.js';
import { hello, makeServer, tick, until } from './fake.js';

const made = [];
afterEach(() => {
  for (const v of made.splice(0)) v.close();
});

function page() {
  const document = Object.assign(new EventTarget(), { visibilityState: 'visible' });
  return { document, window: new EventTarget() };
}

async function online(server, targets, opts = {}) {
  const voice = new VoiceClient({
    url: 'wss://voice.example.com/voice/ws',
    WebSocket: server.WebSocket,
    audio: null,
    wakeTargets: targets,
    wakePongMs: 40,
    ...opts,
  });
  made.push(voice);
  const p = voice.connect();
  server.last.open();
  server.last.recv(hello());
  await p;
  return { voice, ws: server.last };
}

const pings = (ws) => ws.sent.filter((m) => m.t === 'ping').length;

test('watchWake: seen again, shown again, a network again; not when hidden, not once stopped', () => {
  const t = page();
  const woke = [];
  const stop = watchWake((r) => woke.push(r), t);
  t.document.visibilityState = 'hidden';
  t.document.dispatchEvent(new Event('visibilitychange'));
  t.document.visibilityState = 'visible';
  t.document.dispatchEvent(new Event('visibilitychange'));
  t.window.dispatchEvent(new Event('pageshow'));
  t.window.dispatchEvent(new Event('online'));
  stop();
  t.window.dispatchEvent(new Event('online'));
  assert.deepEqual(woke, ['visibilitychange', 'pageshow', 'online']);
});

test('woken with a good link: one ping, and the session stays', async () => {
  const server = makeServer();
  const t = page();
  const { voice, ws } = await online(server, t);
  t.document.dispatchEvent(new Event('visibilitychange'));
  t.window.dispatchEvent(new Event('pageshow'));
  t.window.dispatchEvent(new Event('online'));
  assert.equal(pings(ws), 1);
  ws.recv({ t: 'pong' });
  await tick(80);
  assert.equal(voice.state, 'online');
  assert.equal(server.sockets.length, 1);
});

test('woken with a dead link: a new connection at once, though something old still came', async () => {
  const server = makeServer();
  const t = page();
  const { voice, ws } = await online(server, t);
  const next = server.next();
  t.window.dispatchEvent(new Event('online'));
  ws.recv({ t: 'presence', users: [] }); // from before the sleep
  const ws2 = await next;
  assert.equal(ws.closedBy, 'client');
  ws2.open();
  ws2.recv(hello());
  await until(() => voice.state === 'online');
});

test('woken while waiting for the next try: tried now', async () => {
  const server = makeServer();
  const t = page();
  const { voice, ws } = await online(server, t, { reconnectDelay: () => 60_000 });
  ws.drop();
  assert.equal(voice.state, 'reconnecting');
  t.document.dispatchEvent(new Event('visibilitychange'));
  assert.equal(server.sockets.length, 2);
  // While that try is under way another event starts none.
  t.window.dispatchEvent(new Event('online'));
  assert.equal(server.sockets.length, 2);
});

test('wake: false, and a closed client, listen to nothing', async () => {
  const server = makeServer();
  const t = page();
  const { ws } = await online(server, t, { wake: false });
  t.window.dispatchEvent(new Event('online'));
  assert.equal(pings(ws), 0);
  const second = makeServer();
  const b = await online(second, t);
  b.voice.close();
  t.window.dispatchEvent(new Event('online'));
  assert.equal(pings(b.ws), 0);
  assert.equal(second.sockets.length, 1);
});
