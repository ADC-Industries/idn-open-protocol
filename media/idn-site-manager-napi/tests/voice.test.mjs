// IDN Voice on an endpoint (option `voice`): served at /voice on the link's loopback port,
// its API in process, through the application's HTTP server, and kept apart per endpoint.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import { Gathered, collect, idn, tempDir } from './helpers.mjs';

/** An endpoint on its own folder, machines told `wss://HOST/idn/link`. */
async function open(t, dir, host, voice) {
  const ep = await idn.Endpoint.open({
    dataDir: path.join(dir, 'site'),
    publicUrls: [`wss://${host}/idn/link`],
    voice,
  });
  t.after(() => ep.close());
  return ep;
}

/** A person's app on the socket, signed in with `credential` as through HTTPS; `got` what it is sent. */
async function signedIn(t, ep, credential) {
  const app = http.createServer((req, res) => res.writeHead(404).end());
  app.on('upgrade', (req, socket, head) => {
    req.headers['x-forwarded-proto'] = 'https';
    ep.handleUpgrade(req, socket, head);
  });
  await new Promise((r) => app.listen(0, '127.0.0.1', r));
  t.after(() => {
    app.closeAllConnections();
    app.close();
  });
  const ws = new WebSocket(`ws://127.0.0.1:${app.address().port}/voice/ws?auth=first`);
  t.after(() => ws.close());
  ws.binaryType = 'arraybuffer';
  ws.got = new Gathered();
  ws.addEventListener('message', (e) => typeof e.data === 'string' && ws.got.push(JSON.parse(e.data)));
  await new Promise((done, failed) => {
    ws.addEventListener('open', done);
    ws.addEventListener('error', failed);
  });
  ws.send(JSON.stringify({ t: 'auth', credential }));
  await ws.got.waitFor((m) => m.t === 'hello', 10000, 'hello');
  return ws;
}

const base = (ep) => `http://127.0.0.1:${ep.info().linkPort}`;

test('Voice at /voice on the link port only with the option', { timeout: 60000 }, async (t) => {
  const dirOn = tempDir(t);
  const on = await open(t, dirOn, 'voice-a.example.com', true);
  const off = await open(t, tempDir(t), 'plain.example.com');
  assert.equal(on.info().voice, true);
  assert.equal(off.info().voice, false);

  // Voice's own answer to a caller not signed in; a route for administrators refuses.
  const me = await fetch(`${base(on)}/voice/api/me`);
  assert.equal(me.status, 200);
  assert.deepEqual(await me.json(), { name: null });
  assert.equal((await fetch(`${base(on)}/voice/api/channels`)).status, 401);
  // The engine's API stays off the port, Voice or not.
  assert.equal((await fetch(`${base(on)}/api/voice`)).status, 404);
  assert.equal((await fetch(`${base(on)}/voiceover`)).status, 404);
  assert.equal((await fetch(`${base(on)}/healthz`)).status, 200);
  // Without the option: none.
  assert.equal((await fetch(`${base(off)}/voice/api/me`)).status, 404);
  assert.equal((await fetch(`${base(off)}/voice`)).status, 404);

  // Where phones find it: the public address, no HTTPS port of its own, no QUIC (no
  // `quic` option).
  const info = await on.voiceInfo();
  assert.equal(info.enabled, true, JSON.stringify(info));
  assert.ok(info.urls.includes('https://voice-a.example.com/voice'), JSON.stringify(info));
  assert.equal(info.https, undefined, JSON.stringify(info));
  assert.equal(info.cert_sha256, undefined, JSON.stringify(info));
  assert.equal(info.link, undefined, JSON.stringify(info));
  assert.deepEqual(info.features, { voice: true, messaging: true, data: true });
  assert.deepEqual(await off.voiceInfo(), { enabled: false });

  // In the health: nothing wrong with it; null without Voice.
  const { voice } = await on.health();
  assert.deepEqual(voice.problems, [], JSON.stringify(voice));
  assert.deepEqual(voice.features, { voice: true, messaging: true, data: true });
  assert.equal(voice.settings_unread, false);
  assert.equal(voice.store.failing_since_ms, null);
  assert.equal((await off.health()).voice, null);

  // Its API in process, the endpoint's key an administrator there.
  const who = await on.request('GET', '/voice/api/me');
  assert.equal(who.admin, true, JSON.stringify(who));
  assert.ok(Array.isArray(await on.request('GET', '/voice/api/channels')));
  await assert.rejects(off.request('GET', '/voice/api/me'), (e) => e.name === 'IdnError' && e.status === 404);
  await assert.rejects(on.request('GET', '/voice/ws'), /\/voice\/api\//);

  // Its state in the endpoint's own folder.
  assert.ok(fs.existsSync(path.join(dirOn, 'site', 'voice', 'voice.redb')));

  // Closed and opened again on the same folder: Voice starts again (its database let go).
  assert.deepEqual(await on.close(), { closed: true });
  const again = await open(t, dirOn, 'voice-a.example.com', true);
  assert.equal((await again.voiceInfo()).enabled, true);
  assert.equal((await fetch(`${base(again)}/voice/api/me`)).status, 200);
  assert.deepEqual(await again.close(), { closed: true });
  assert.deepEqual(await off.close(), { closed: true });
});

test('voice and messaging as options and while it runs', { timeout: 60000 }, async (t) => {
  const dataDir = path.join(tempDir(t), 'site');
  const start = async (given) => {
    const ep = await idn.Endpoint.open({
      dataDir,
      publicUrls: ['wss://voice-f.example.com/idn/link'],
      ...given,
    });
    t.after(() => ep.close());
    return ep;
  };
  const code = (want) => (e) => e.name === 'IdnError' && e.code === want;

  // Messages alone: Voice runs.
  let ep = await start({ messaging: true });
  assert.equal(ep.info().voice, true);
  assert.deepEqual((await ep.voiceInfo()).features, { voice: false, messaging: true, data: true });
  // Pages of another origin: only those listed, until the list is another.
  const fromPage = async () => {
    const r = await fetch(`${base(ep)}/voice/api/login`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'x-idn-voice': '1', origin: 'https://app.example.com' },
      body: JSON.stringify({ user: 'nobody', password: 'wrong' }),
    });
    return (await r.json()).error;
  };
  assert.match(await fromPage(), /another site/);
  assert.equal(await ep.setVoiceOrigins(['https://app.example.com']), undefined);
  assert.match(await fromPage(), /wrong name or password/);
  await assert.rejects(ep.setVoiceOrigins(['https://b.example.com', 'app']), code('bad_request'));
  await assert.rejects(ep.setVoiceOrigins('https://b.example.com'), code('bad_request'));
  assert.match(await fromPage(), /wrong name or password/);
  await ep.setVoiceOrigins([]);
  assert.match(await fromPage(), /another site/);
  // One left out stays; both off, Voice runs on.
  assert.deepEqual(await ep.setFeatures({ voice: true }), { voice: true, messaging: true, data: true });
  assert.deepEqual(await ep.setFeatures({ messaging: false }), { voice: true, messaging: false, data: true });
  assert.deepEqual(await ep.setFeatures({ voice: false }), { voice: false, messaging: false, data: true });
  assert.deepEqual(await ep.setFeatures({}), { voice: false, messaging: false, data: true });
  assert.equal((await ep.voiceInfo()).enabled, true);
  // App data by itself, with the other two off.
  assert.deepEqual(await ep.setFeatures({ data: false }), { voice: false, messaging: false, data: false });
  await assert.rejects(ep.sendData(['person:U1'], 'orders', 'x'), code('turned_off'));
  assert.deepEqual(await ep.setFeatures({ data: true }), { voice: false, messaging: false, data: true });
  const nobody = await ep.sendData(['person:U1'], 'orders', 'x');
  assert.deepEqual({ ...nobody, push: 0 }, { sessions: 0, push: 0, kept: 0 });
  assert.deepEqual(await ep.dataState(nobody.push), []);
  await assert.rejects(ep.dataState(1), code('not_found'));
  await assert.rejects(ep.dataState(-1), code('bad_request'));
  assert.deepEqual(await ep.voiceSessions(), []);
  await assert.rejects(ep.sendData('person:U1', 'orders', 'x'), code('bad_request'));
  await assert.rejects(ep.answerData(1, 'ok'), code('not_found'));
  await assert.rejects(ep.answerData(-1, 'ok'), code('bad_request'));
  await assert.rejects(ep.setFeatures({ mesaging: true }), code('bad_request'));
  await assert.rejects(ep.setFeatures({ voice: 'on' }), code('bad_request'));
  for (const none of [undefined, null, 'voice', 1, []]) {
    await assert.rejects(ep.setFeatures(none), code('bad_request'), String(none));
  }
  assert.deepEqual(await ep.close(), { closed: true });
  await assert.rejects(ep.setFeatures({ voice: true }), code('not_running'));

  // The same options again: as it was left.
  ep = await start({ messaging: true });
  assert.deepEqual((await ep.voiceInfo()).features, { voice: false, messaging: false, data: true });
  assert.deepEqual(await ep.close(), { closed: true });

  // Both off: no Voice here.
  ep = await start({ voice: false, messaging: false });
  assert.equal(ep.info().voice, false);
  assert.deepEqual(await ep.voiceInfo(), { enabled: false });
  await assert.rejects(ep.setFeatures({ voice: true }), code('not_running'));
  await assert.rejects(ep.setVoiceOrigins([]), code('not_running'));
  await assert.rejects(ep.answerData(1, 'ok'), code('not_running'));
  await assert.rejects(ep.sendData(['person:U1'], 'orders', 'x'), code('not_running'));
  await assert.rejects(ep.voiceSessions(), code('not_running'));
  assert.deepEqual(await ep.close(), { closed: true });
});

test('app data over the socket: asked, answered, pushed, sessions told', { timeout: 60000, skip: typeof WebSocket !== 'function' && 'no WebSocket in this Node' }, async (t) => {
  const ep = await open(t, tempDir(t), 'voice-d.example.com', true);
  const code = (want) => (e) => e.name === 'IdnError' && e.code === want;
  const { credential } = await ep.request('POST', '/voice/api/person', {
    person: { id: 'U17', name: 'Lee Ann', channels: [] },
  });
  const ws = await signedIn(t, ep, credential);
  const ask = (id) => ws.send(JSON.stringify({ t: 'data', id, topic: 'orders/new', payload: `p-${id}` }));

  // Nobody reads the stream: refused at once.
  ask('a');
  const refused = await ws.got.waitFor((m) => m.t === 'error' && m.ref === 'a');
  assert.equal(refused.what, 'data');
  assert.equal(refused.code, 'not_running');

  const s = collect(ep.stream());
  await s.waitFor((m) => m.msg === 'hello');
  const [me] = await ep.voiceSessions();
  assert.deepEqual({ ...me, session: 0 }, { key: 'person:U17', session: 0, name: 'Lee Ann', connected: true });
  // Who asks is the engine's word, whatever the app says.
  ws.send(JSON.stringify({ t: 'data', id: 'b', topic: 'orders/new', payload: 'p-b', from: { key: 'person:other' } }));
  const { body } = await s.waitFor((m) => m.type === 'voice.data');
  assert.equal(body.id, 'b');
  assert.equal(body.topic, 'orders/new');
  assert.equal(body.payload, 'p-b');
  assert.deepEqual(body.from, { key: 'person:U17', session: me.session, name: 'Lee Ann' });
  await ep.answerData(body.request, 'ok', 'taken');
  const answer = await ws.got.waitFor((m) => m.t === 'data_answer' && m.id === 'b');
  assert.equal(answer.status, 'ok');
  assert.equal(answer.payload, 'taken');
  await assert.rejects(ep.answerData(body.request, 'ok'), code('not_found'));

  const sent = await ep.sendData(['person:U17', 'person:U18'], 'orders/due', 'now');
  assert.deepEqual({ ...sent, push: 0 }, { sessions: 1, push: 0, kept: 0 });
  const pushed = await ws.got.waitFor((m) => m.t === 'data');
  assert.deepEqual([pushed.topic, pushed.payload], ['orders/due', 'now']);
  // (This socket said nothing of acknowledging.)
  const became = await s.waitFor((m) => m.type === 'voice.data_delivered');
  assert.deepEqual(became.body, { push: sent.push, key: 'person:U17', session: me.session, state: 'no_ack' });
  assert.deepEqual(await ep.dataState(sent.push), [became.body]);

  // Withdrawn: its session ends, and the application is told.
  await ep.request('DELETE', '/voice/api/person/U17');
  const ended = await s.waitFor((m) => m.type === 'voice.session' && m.body.what === 'ended');
  assert.deepEqual(ended.body, { what: 'ended', key: 'person:U17', session: me.session, name: 'Lee Ann' });
  s.stream.close();
  await s.ended;
  assert.deepEqual(await ep.close(), { closed: true });
});

test("Voice through the application's HTTP server", { timeout: 60000 }, async (t) => {
  const ep = await open(t, tempDir(t), 'voice-b.example.com', true);
  const app = http.createServer((req, res) => {
    if (new URL(req.url, 'http://x').pathname.startsWith('/voice/')) ep.handleRequest(req, res);
    else res.writeHead(404).end();
  });
  await new Promise((r) => app.listen(0, '127.0.0.1', r));
  t.after(() => {
    app.closeAllConnections();
    app.close();
  });
  const appBase = `http://127.0.0.1:${app.address().port}`;

  const me = await fetch(`${appBase}/voice/api/me`);
  assert.equal(me.status, 200);
  assert.deepEqual(await me.json(), { name: null });
  // A handset's credential crosses only HTTPS: over plain HTTP refused; said to have come
  // by HTTPS (the application's proxy in front), it is looked at (and isn't enrolled).
  const handset = { authorization: 'Bearer idnv1.not-enrolled' };
  assert.equal((await fetch(`${appBase}/voice/api/me`, { headers: handset })).status, 403);
  const viaHttps = await fetch(`${appBase}/voice/api/me`, {
    headers: { ...handset, 'x-forwarded-proto': 'https' },
  });
  assert.equal(viaHttps.status, 401);
  // A body goes through (a login refused for a user that doesn't exist).
  const login = await fetch(`${appBase}/voice/api/login`, {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-idn-voice': '1' },
    body: JSON.stringify({ user: 'nobody', password: 'wrong' }),
  });
  assert.equal(login.status, 403, `login: ${login.status}`);
  assert.match((await login.json()).error, /wrong name or password/);

  assert.deepEqual(await ep.close(), { closed: true });
  // Closed: the application's server answers for it.
  assert.equal((await fetch(`${appBase}/voice/api/me`)).status, 503);
});

test('two endpoints with Voice in one process stay apart', { timeout: 60000 }, async (t) => {
  const dirA = tempDir(t);
  const dirB = tempDir(t);
  const a = await open(t, dirA, 'tenant-a.example.com', true);
  const b = await open(t, dirB, 'tenant-b.example.com', true);
  assert.notEqual(a.info().linkPort, b.info().linkPort);
  assert.equal((await fetch(`${base(a)}/voice/api/me`)).status, 200);
  assert.equal((await fetch(`${base(b)}/voice/api/me`)).status, 200);

  const ia = await a.voiceInfo();
  const ib = await b.voiceInfo();
  assert.equal(ia.enabled, true);
  assert.equal(ib.enabled, true);
  assert.ok(ia.urls.includes('https://tenant-a.example.com/voice'), JSON.stringify(ia));
  assert.ok(!ia.urls.includes('https://tenant-b.example.com/voice'), JSON.stringify(ia));
  assert.ok(ib.urls.includes('https://tenant-b.example.com/voice'), JSON.stringify(ib));

  // A channel made in A's Voice isn't in B's.
  await a.request('POST', '/voice/api/channels', { name: 'Only A', kind: 'walkie', access: 'open' });
  const names = async (ep) => (await ep.request('GET', '/voice/api/channels')).map((c) => c.name);
  assert.ok((await names(a)).includes('Only A'));
  assert.ok(!(await names(b)).includes('Only A'));
  assert.ok(fs.existsSync(path.join(dirA, 'site', 'voice', 'voice.redb')));
  assert.ok(fs.existsSync(path.join(dirB, 'site', 'voice', 'voice.redb')));

  // One closed, the other's Voice runs on.
  assert.deepEqual(await a.close(), { closed: true });
  assert.equal((await fetch(`${base(b)}/voice/api/me`)).status, 200);
  await b.request('POST', '/voice/api/channels', { name: 'Only B', kind: 'walkie', access: 'open' });
  assert.ok((await names(b)).includes('Only B'));
  assert.deepEqual(await b.close(), { closed: true });
});

test("Voice's QUIC on the endpoint's QUIC port", { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const ep = await idn.Endpoint.open({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['wss://voice-q.example.com/idn/link'],
    quic: '127.0.0.1:0',
    voice: true,
  });
  t.after(() => ep.close());
  // No HTTPS port of its own, and its QUIC served all the same: the port, the addresses
  // (the public host at that port), the certificate to pin.
  const info = await ep.voiceInfo();
  assert.equal(info.enabled, true, JSON.stringify(info));
  assert.equal(info.https, undefined, JSON.stringify(info));
  assert.equal(info.cert_sha256, undefined, JSON.stringify(info));
  assert.ok(Number.isInteger(info.link?.port) && info.link.port > 0, JSON.stringify(info));
  assert.match(info.link.cert_sha256.replaceAll(':', ''), /^[0-9A-Fa-f]{64}$/);
  assert.ok(info.link.addrs.includes(`voice-q.example.com:${info.link.port}`), JSON.stringify(info));
  // Without `quic`: no QUIC for Voice.
  const plain = await open(t, tempDir(t), 'voice-r.example.com', true);
  const none = await plain.voiceInfo();
  assert.equal(none.enabled, true, JSON.stringify(none));
  assert.equal(none.link, undefined, JSON.stringify(none));

  // The same certificate after a restart on the same folder.
  const pin = info.link.cert_sha256;
  assert.deepEqual(await ep.close(), { closed: true });
  const again = await idn.Endpoint.open({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['wss://voice-q.example.com/idn/link'],
    quic: '127.0.0.1:0',
    voice: true,
  });
  t.after(() => again.close());
  assert.equal((await again.voiceInfo()).link?.cert_sha256, pin);
  assert.deepEqual(await again.close(), { closed: true });
  assert.deepEqual(await plain.close(), { closed: true });
});

test('a refused upgrade ends the connection and nothing more reaches the engine', { timeout: 60000 }, async (t) => {
  const net = await import('node:net');
  const ep = await open(t, tempDir(t), 'voice-r.example.com', true);
  let seen = 0;
  const server = http.createServer((req, res) => {
    seen += 1;
    res.writeHead(418).end();
  });
  server.on('upgrade', (req, socket, head) => ep.handleUpgrade(req, socket, head));
  await new Promise((done) => server.listen(0, '127.0.0.1', done));
  t.after(() => server.close());

  // An upgrade with no sign-in is refused; a second request written on the same
  // connection (with it, and after it) is never answered by the engine.
  const got = await new Promise((done, fail) => {
    const s = net.connect(server.address().port, '127.0.0.1');
    let text = '';
    s.on('data', (d) => (text += d));
    s.on('close', () => done(text));
    s.on('error', fail);
    s.write(
      'GET /voice/ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n' +
        'Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n' +
        'GET /voice/api/me HTTP/1.1\r\nHost: x\r\n\r\n',
    );
    setTimeout(() => s.destroyed || s.write('GET /voice/api/me HTTP/1.1\r\nHost: x\r\n\r\n'), 100);
  });
  assert.match(got, /^HTTP\/1\.1 4\d\d /, got);
  assert.match(got, /\r\nConnection: close\r\n/i, got);
  assert.equal(got.match(/HTTP\/1\.1 /g).length, 1, got);
  assert.doesNotMatch(got, /"name"/, got);
  assert.equal(seen, 0);

  // A handset's credential is made in process (no network in between).
  const made = await ep.request('POST', '/voice/api/handsets', { name: 'Truck 1', issue: 'credential' });
  assert.ok(made.credential, JSON.stringify(made));
});
