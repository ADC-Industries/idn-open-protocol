// The machines' link through the application's own HTTP server (handleUpgrade), and the
// loopback port serving the link alone.

import assert from 'node:assert/strict';
import http from 'node:http';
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
