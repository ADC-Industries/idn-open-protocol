// What the application hands over too late or not at all: a socket or a response whose
// client has gone, and a file's path left out.

import assert from 'node:assert/strict';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import path from 'node:path';
import { test } from 'node:test';
import { startEndpoint, tempDir } from './helpers.mjs';

test('a socket or a response closed before it is handed over is left alone', { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const socket = new net.Socket();
  socket.destroy();
  await once(socket, 'close');
  const connect = t.mock.method(net, 'connect');
  ep.handleUpgrade({ method: 'GET', url: '/idn/link', headers: {}, rawHeaders: [], socket: {} }, socket, Buffer.alloc(0));
  assert.equal(connect.mock.callCount(), 0);
  connect.mock.restore();

  let handed;
  const got = new Promise((done) => (handed = done));
  const app = http.createServer((req, res) => handed({ req, res }));
  await new Promise((up) => app.listen(0, '127.0.0.1', up));
  t.after(() => {
    app.closeAllConnections();
    app.close();
  });
  const client = http.get({ host: '127.0.0.1', port: app.address().port, path: '/voice/x', agent: false });
  client.on('error', () => {});
  const { req, res } = await got;
  client.destroy();
  await once(res, 'close');
  const request = t.mock.method(http, 'request');
  ep.handleRequest(req, res);
  assert.equal(request.mock.callCount(), 0);
});

test('putFile and addRelease with no file are refused, and the kept file stays', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const file = path.join(dir, 'menu.txt');
  fs.writeFileSync(file, 'soup');
  await ep.putFile('menu', file);
  for (const none of [undefined, null, '']) {
    await assert.rejects(ep.putFile('menu', none), { code: 'bad_request' });
    await assert.rejects(ep.addRelease(none), { code: 'bad_request' });
  }
  for (const none of [null, '']) {
    await assert.rejects(ep.request('PUT', '/api/files/menu', null, { file: none }), { code: 'bad_request' });
  }
  // A key passed with nothing in it is no file: the request as without it.
  assert.ok(Array.isArray(await ep.request('GET', '/api/files', undefined, { file: undefined })));
  assert.equal((await ep.getFile('menu')).toString(), 'soup');
});
