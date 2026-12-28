// What the calls take and give: options by name, bodies as JSON.stringify writes them, a
// loop over the stream that is left, a start that fails, and requests handed over that
// can't be answered.

import assert from 'node:assert/strict';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { test } from 'node:test';
import { collect, enrolMachine, idn, startEndpoint, tempDir, waitUntil } from './helpers.mjs';

const listen = (server) => new Promise((done) => server.listen(0, '127.0.0.1', done));

/** What the server on `port` answers to a WebSocket upgrade of `target`: its status, head and body. */
async function upgrade(port, target) {
  const socket = net.connect({ host: '127.0.0.1', port });
  await once(socket, 'connect');
  socket.write(
    `GET ${target} HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n` +
      'Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n',
  );
  let got = '';
  socket.on('data', (d) => (got += d));
  await once(socket, 'close');
  return { status: Number(got.split(' ')[1]), text: got };
}

test('an option a call does not have is refused by name', { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const refused = (start) => (e) =>
    e instanceof idn.IdnError && e.code === 'bad_request' && e.status === 0 && e.message.startsWith(start);
  // (A token minted with it let its machine in without anyone's word.)
  await assert.rejects(ep.mintToken({ wait: true }), refused('mintToken: wait: '));
  assert.deepEqual(await ep.tokens(), []);
  const calls = {
    request: () => ep.request('GET', '/api/health', null, { nope: 1 }),
    events: () => ep.events({ nope: 1 }),
    linkTest: () => ep.linkTest('ab', { nope: 1 }),
    command: () => ep.command('ab', 'x', null, { nope: 1 }),
    answerRequest: () => ep.answerRequest('ab', { nope: 1 }),
    sendDown: () => ep.sendDown('ab', 'x', null, { nope: 1 }),
    getFile: () => ep.getFile('ab', { nope: 1 }),
    putFile: () => ep.putFile('ab', '/x', { nope: 1 }),
    offerFile: () => ep.offerFile('ab', 'x', { nope: 1 }),
    inbox: () => ep.inbox({ nope: 1 }),
    deadLetters: () => ep.deadLetters({ nope: 1 }),
    removeStorageLocation: () => ep.removeStorageLocation('ab', { nope: 1 }),
    setSite: () => ep.setSite({ nope: 1 }),
    setUser: () => ep.setUser({ name: 'viv', nope: 1 }),
    snapshot: () => ep.snapshot('/x', { nope: 1 }),
    audit: () => ep.audit({ nope: 1 }),
    restoreSnapshot: () => idn.restoreSnapshot('/x', '/y', { nope: 1 }),
  };
  for (const [name, call] of Object.entries(calls)) {
    await assert.rejects(call(), refused(`${name}: nope: `), name);
  }
  assert.throws(() => ep.stream({ nope: 1 }), refused('stream: nope: '));
});

test('a number in a path stays one part of it', { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const asked = [];
  ep.request = async (method, path) => void asked.push(`${method} ${path}`);
  for (const [given, sent] of [
    [7, '7'],
    [7n, '7'],
    ['7/../../site?x=1#y', '7%2F..%2F..%2Fsite%3Fx%3D1%23y'],
  ]) {
    await ep.inboxDone(given);
    await ep.inboxReject(given, 'x');
    await ep.deadLetter(given);
    await ep.retryDeadLetter(given);
    await ep.resolveDeadLetter(given);
    assert.deepEqual(asked.splice(0), [
      `POST /api/inbox/${sent}/done`,
      `POST /api/inbox/${sent}/reject`,
      `GET /api/dead-letters/${sent}`,
      `POST /api/dead-letters/${sent}/retry`,
      `POST /api/dead-letters/${sent}/resolve`,
    ]);
  }
});

test('a body goes as JSON.stringify writes it, a BigInt as its number', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'json-1');
  const at = new Date(1_760_000_000_123);
  const given = { at, ms: at.getTime(), big: 9007199254740993n, own: { toJSON: () => 'mine' }, none: undefined };
  const pending = ep.command(fingerprint, 'test.json', given, { timeoutS: 15 });
  const cmd = await m.waitFor((e) => e.event === 'command' && e.type === 'test.json', 15000, 'the command');
  assert.equal(cmd.payload.at, at.toJSON());
  assert.equal(cmd.payload.ms, at.getTime());
  // (JSON.parse here rounds it: a number, and not a text.)
  assert.equal(cmd.payload.big, Number(9007199254740993n));
  assert.equal(cmd.payload.own, 'mine');
  assert.equal('none' in cmd.payload, false);
  m.write({ answer: { id: cmd.id, ok: true, payload: {} } });
  await pending;
  const round = {};
  round.round = round;
  await assert.rejects(ep.request('PUT', '/api/site', round), { code: 'bad_request' });
  await m.stop();
});

test('leaving the loop over a stream closes it', { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const stream = ep.stream();
  for await (const m of stream) {
    assert.equal(m.msg, 'hello');
    break;
  }
  await waitUntil('no stream connected', async () => !(await ep.health()).stream_connected);
  while ((await stream.next()) !== null);
});

test('a stream told to end says why', { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const first = collect(ep.stream());
  await first.waitFor((m) => m.msg === 'hello');
  const second = collect(ep.stream());
  assert.equal((await first.waitFor((m) => m.msg === 'closing')).cause, 'taken_over');
  await second.waitFor((m) => m.msg === 'hello');
  await ep.close();
  await second.ended;
  const last = second.messages.at(-1);
  if (last.msg === 'closing') assert.equal(last.cause, 'stopping');
});

test('Endpoint.open() that fails holds nothing, and start() says to make another', { timeout: 60000 }, async (t) => {
  const taken = net.createServer();
  await listen(taken);
  const options = {
    dataDir: path.join(tempDir(t), 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    link: `127.0.0.1:${taken.address().port}`,
  };
  const close = t.mock.method(idn.Endpoint.prototype, 'close');
  await assert.rejects(idn.Endpoint.open(options), { code: 'in_use' });
  assert.equal(close.mock.callCount(), 1);
  close.mock.restore();

  const ep = new idn.Endpoint(options);
  await assert.rejects(ep.start(), { code: 'in_use' });
  await new Promise((done) => taken.close(done));
  await assert.rejects(ep.start(), (e) => e.code === 'not_running' && /make another/.test(e.message));
  await ep.close();
  await (await idn.Endpoint.open(options)).close();
});

test("the loopback port serves a screen session's WebSocket and no other of the API", { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const app = http.createServer();
  app.on('upgrade', (req, socket, head) => ep.handleUpgrade(req, socket, head));
  await listen(app);
  t.after(() => app.close());
  const { port } = app.address();
  // The route's own answer: no such ticket.
  const known = await upgrade(port, '/api/screen/ab12/ws?ticket=none');
  assert.equal(known.status, 401, known.text);
  for (const other of ['/api/stream', '/api/screen/ab12/stop', '/api/screen/ab/12/ws', '/api/screen//ws']) {
    assert.equal((await upgrade(port, other)).status, 404, other);
  }
  await ep.close();
  const stopped = await upgrade(port, '/idn/link');
  assert.equal(stopped.status, 503);
  assert.match(stopped.text, /"code":"not_running"/);
});

test('a request whose body was read already is answered at once', { timeout: 30000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const app = http.createServer(async (req, res) => {
    for await (const _ of req);
    ep.handleRequest(req, res);
  });
  await listen(app);
  t.after(() => app.close());
  const answer = await fetch(`http://127.0.0.1:${app.address().port}/voice/api/channels`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: '{"name":"Crew"}',
  });
  assert.equal(answer.status, 500);
  assert.match((await answer.json()).error, /body parser/);
});

test('snapshot() says what it wrote', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const into = path.join(dir, 'snapshots');
  fs.mkdirSync(into);
  const { ep } = await startEndpoint(t, dir, { snapshotDirs: [into] });
  const made = await ep.snapshot(path.join(into, 'one'), { voiceRecordings: false });
  assert.equal(made.path, path.join(fs.realpathSync(into), 'one'));
  assert.equal(made.voice_recordings, false);
});
