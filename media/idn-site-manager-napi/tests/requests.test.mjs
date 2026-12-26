// Plain requests handed to an endpoint (handleRequest) whose answer doesn't come whole: the
// client's response ends with it, and the application's server can close.

import assert from 'node:assert/strict';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import { idn, tempDir } from './helpers.mjs';

const listen = (server) => new Promise((done) => server.listen(0, '127.0.0.1', done));

/** An endpoint whose requests go to `engine`, behind the application's server `app`. */
async function behind(t, engine) {
  await listen(engine);
  const ep = await idn.Endpoint.open({
    dataDir: path.join(tempDir(t), 'site'),
    publicUrls: ['wss://requests.example.com/idn/link'],
  });
  const at = { linkHost: '127.0.0.1', linkPort: engine.address().port };
  Object.defineProperty(ep, 'info', { value: () => at });
  const app = http.createServer((req, res) => ep.handleRequest(req, res));
  await listen(app);
  t.after(async () => {
    app.closeAllConnections();
    app.close();
    engine.closeAllConnections();
    engine.close();
    await ep.close();
  });
  return { ep, app };
}

/** Starts a download; `begun` once its first bytes are here, `ended` how it ended. */
function download(app) {
  let begun;
  const first = new Promise((done) => (begun = done));
  const ended = new Promise((done) => {
    const req = http.get({ host: '127.0.0.1', port: app.address().port, path: '/voice/file', agent: false }, (res) => {
      res.once('data', begun);
      res.on('end', () => done('whole'));
      res.on('error', () => done('cut'));
    });
    req.on('error', () => done('cut'));
  });
  return { first, ended };
}

/** `promise`, or a failure naming `what` when it takes longer than 5 s. */
function soon(promise, what) {
  let timer;
  const late = new Promise((_, no) => {
    timer = setTimeout(() => no(new Error(`${what}: still waiting`)), 5000);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(timer));
}

test('an answer cut in the middle cuts the response', { timeout: 30000 }, async (t) => {
  let cut;
  const engine = http.createServer((req, res) => {
    res.writeHead(200, { 'content-length': 1000 });
    res.write('half');
    cut = () => res.destroy();
  });
  const { app } = await behind(t, engine);
  const got = download(app);
  await soon(got.first, 'the first bytes');
  cut();
  assert.equal(await soon(got.ended, 'the response'), 'cut');
});

test('a request nothing answers says whether the endpoint runs', { timeout: 30000 }, async (t) => {
  const engine = http.createServer((req) => req.socket.destroy());
  const { app } = await behind(t, engine);
  const ask = async () => {
    const r = await fetch(`http://127.0.0.1:${app.address().port}/voice/api/me`);
    return [r.status, (await r.json()).code];
  };
  assert.deepEqual(await ask(), [502, 'outside_failed']);
  engine.closeAllConnections();
  await new Promise((done) => engine.close(done));
  assert.deepEqual(await ask(), [503, 'not_running']);
});

test('close() ends the responses under way', { timeout: 30000 }, async (t) => {
  // An answer that never ends by itself.
  const engine = http.createServer((req, res) => {
    res.writeHead(200);
    res.write('some');
  });
  const { ep, app } = await behind(t, engine);
  const got = download(app);
  await soon(got.first, 'the first bytes');
  await ep.close();
  assert.equal(await soon(got.ended, 'the response'), 'cut');
  await soon(new Promise((done) => app.close(done)), "the application's server");
});
