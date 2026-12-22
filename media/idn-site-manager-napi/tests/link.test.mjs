// The machines' link through the application's own HTTP server (handleUpgrade), and the
// loopback port serving the link alone.

import assert from 'node:assert/strict';
import http from 'node:http';
import net from 'node:net';
import { test } from 'node:test';
import { collect, enrolMachine, freePort, startEndpoint, tempDir } from './helpers.mjs';

test("a machine links through the application's HTTP server", { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  // The application's server, as a Fastify app's `server.on('upgrade')` would be.
  let ep = null;
  const app = http.createServer((req, res) => {
    res.writeHead(404).end();
  });
  app.on('upgrade', (req, socket, head) => {
    if (ep && new URL(req.url, 'http://x').pathname === '/idn/link') ep.handleUpgrade(req, socket, head);
    else socket.destroy();
  });
  await new Promise((r) => app.listen(0, '127.0.0.1', r));
  t.after(() => app.close());
  const publicPort = app.address().port;
  const linkPort = await freePort();
  ({ ep } = await startEndpoint(t, dir, { port: linkPort, publicPort }));

  const s = collect(ep.stream());
  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'via-app');
  const machine = (await ep.machines()).find((x) => x.fingerprint === fingerprint);
  assert.equal(machine.online, true);
  assert.deepEqual(machine.connections, ['link']);
  assert.equal(machine.link.online.transport, 'websocket');
  // The client's address as the application's server saw it (X-Forwarded-For).
  assert.match(machine.link.online.address, /127\.0\.0\.1/);
  const sent = await m.send({ send: { type: 'test.app', payload: { ok: true } } });
  const item = await s.waitFor((x) => x.msg === 'item' && x.id === sent.id, 20000, 'the item');
  await s.stream.ack([item.seq]);

  // The loopback port serves the link and /healthz, never the API.
  const base = `http://127.0.0.1:${ep.linkAddress.port}`;
  assert.equal((await fetch(`${base}/healthz`)).status, 200);
  assert.equal((await fetch(`${base}/api/health`)).status, 404);
  assert.equal((await fetch(`${base}/api/machines`)).status, 404);

  await m.stop();
  s.stream.close();
  await ep.close();
});

test("close() leaves no handed-over socket for the application's server to wait on", { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  let ep = null;
  const app = http.createServer((req, res) => {
    res.writeHead(404).end();
  });
  app.on('upgrade', (req, socket, head) => {
    if (ep) ep.handleUpgrade(req, socket, head);
    else socket.destroy();
  });
  await new Promise((r) => app.listen(0, '127.0.0.1', r));
  const publicPort = app.address().port;
  const linkPort = await freePort();
  ({ ep } = await startEndpoint(t, dir, { port: linkPort, publicPort }));

  // A client that never closes its side, whatever the server does: its upgrade is
  // handed to the endpoint, answered, and the connection left open.
  const client = net.connect({ host: '127.0.0.1', port: publicPort, allowHalfOpen: true });
  t.after(() => client.destroy());
  await new Promise((r) => client.once('connect', r));
  client.write(
    'GET /idn/link HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n' +
      'Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n',
  );
  await new Promise((r) => client.once('data', r));

  await ep.close();
  // The application's server has nothing left to wait for.
  const began = Date.now();
  await new Promise((r) => app.close(r));
  assert.ok(Date.now() - began < 2000, `the server closed after ${Date.now() - began} ms`);
});
