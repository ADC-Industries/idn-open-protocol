// A machine's tags, its version's compatibility on the stream, the inbox's depth in
// health(), the proxies an endpoint trusts and the name its log lines carry.

import assert from 'node:assert/strict';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import {
  FakeMachine,
  collect,
  enrolMachine,
  freePort,
  idn,
  startEndpoint,
  tempDir,
  waitUntil,
} from './helpers.mjs';

test('new tags show in machines() at once', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'tagged', { plant: 'PD' });
  const tagsNow = async () => (await ep.machines()).find((x) => x.fingerprint === fingerprint).tags;
  assert.deepEqual(await tagsNow(), { plant: 'PD' });
  await ep.setTags(fingerprint, { plant: 'KC', line: '2' });
  // The very next call, no wait.
  assert.deepEqual(await tagsNow(), { plant: 'KC', line: '2' });
  await ep.setTags(fingerprint, {});
  assert.deepEqual(await tagsNow(), {});
  await m.stop();
  await ep.close();
});

test('a machine waits with a waiting token until it is let in', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const { id } = await ep.mintToken({ name: 'press', tags: { room: 'Booth' }, waiting: true });
  assert.equal((await ep.tokens()).find((x) => x.id === id).waiting, true);
  // Nobody asked with it yet.
  assert.deepEqual(await ep.waiting(), []);
  await assert.rejects(ep.admitMachine(id), (e) => e.status === 404 && e.code === 'not_found');
  await assert.rejects(ep.stopUpdate(), (e) => e.status === 409 && e.code === 'conflict');
  // An option it doesn't know isn't dropped: the update would go to every machine.
  await assert.rejects(
    ep.offerUpdate({ product: 'p', version: '1.0.0', scope: 'machine:ab' }),
    (e) => e.status === 0 && e.code === 'bad_request' && /scope/.test(e.message),
  );
  for (const none of [undefined, null, 'p']) {
    const refused = (e) => e instanceof idn.IdnError && e.status === 0 && e.code === 'bad_request';
    await assert.rejects(ep.offerUpdate(none), refused, String(none));
    await assert.rejects(ep.setUser(none), refused, String(none));
  }
  await ep.setUser({ name: 'viv', password: 'a-long-password', role: 'viewer' });
  assert.ok((await ep.users()).some((u) => u.name === 'viv' && u.role === 'viewer'));
  await ep.removeUser('viv');
  await ep.close();
});

test('health() tells the inbox depth, in all and by machine', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const before = await ep.health();
  assert.equal(before.inbox_waiting, 0);
  assert.equal(before.inbox_oldest_age_ms, null);
  assert.deepEqual(before.inbox_by_machine, []);

  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'depth-1');
  await m.send({ send: { type: 'test.depth', payload: { k: 1 } } });
  await m.send({ send: { type: 'test.depth', payload: { k: 2 } } });
  const h = await waitUntil('two items waiting', async () => {
    const h = await ep.health();
    return h.inbox_waiting === 2 ? h : null;
  });
  assert.ok(h.inbox_oldest_age_ms >= 0);
  assert.equal(h.inbox_by_machine.length, 1);
  const mine = h.inbox_by_machine[0];
  assert.equal(mine.fingerprint, fingerprint);
  assert.equal(mine.name, 'depth-1');
  assert.equal(mine.waiting, 2);
  assert.ok(mine.bytes > 0);
  assert.ok(mine.oldest_age_ms >= 0);

  // Acknowledged: gone from both.
  const s = collect(ep.stream());
  const items = [];
  await waitUntil('both items', () => {
    items.splice(0, items.length, ...s.messages.filter((x) => x.msg === 'item'));
    return items.length >= 2;
  });
  await s.stream.ack(items.map((x) => x.seq));
  const after = await ep.health();
  assert.equal(after.inbox_waiting, 0);
  assert.equal(after.inbox_oldest_age_ms, null);
  assert.deepEqual(after.inbox_by_machine, []);
  await m.stop();
  s.stream.close();
  await ep.close();
});

test('a machine linking again at the same version tells no compat_changed', { timeout: 90000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const s = collect(ep.stream());
  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'compat-1');
  const told = (event) => (x) => x.msg === 'event' && x.event === event && x.fingerprint === fingerprint;
  const online = told('online');
  await s.waitFor(online, 20000, 'online');
  assert.equal((await ep.machines()).find((x) => x.fingerprint === fingerprint).compat.status, 'ok');

  // Its link again, as it was, once its `offline` is told: a machine back within a second of
  // its WebSocket's end has neither event, though machines() shows it away meanwhile.
  await m.stop();
  await s.waitFor(told('offline'), 20000, 'offline');
  const again = FakeMachine.start(t, { state: path.join(dir, 'compat-1'), name: 'compat-1' });
  // (A change of its compatibility is told before the `online` of the same link.)
  await waitUntil('its second online event', () => s.messages.filter(online).length >= 2);
  assert.equal(s.messages.filter((x) => x.msg === 'event' && x.event === 'compat_changed').length, 0);
  await again.stop();
  s.stream.close();
  await ep.close();
});

test("a proxy in trustProxy: the machine's address is the client's it forwarded", { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  let ep = null;
  const app = http.createServer((req, res) => {
    res.writeHead(404).end();
  });
  // As if two proxies stood in front: the client, then the proxy that reached the app.
  app.on('upgrade', (req, socket, head) => {
    // (In both places Node keeps a request's headers, as a header that had come has.)
    req.rawHeaders.push('X-Forwarded-For', '203.0.113.9, 192.0.2.1');
    req.headers['x-forwarded-for'] = '203.0.113.9, 192.0.2.1';
    if (ep) ep.handleUpgrade(req, socket, head);
    else socket.destroy();
  });
  await new Promise((r) => app.listen(0, '127.0.0.1', r));
  t.after(() => app.close());
  const linkPort = await freePort();
  ep = await idn.Endpoint.open({
    dataDir: path.join(dir, 'site'),
    publicUrls: [`ws://127.0.0.1:${app.address().port}/idn/link`],
    link: `127.0.0.1:${linkPort}`,
    trustProxy: ['192.0.2.1'],
  });
  t.after(() => ep.close());
  await ep.applyRevocations([]);
  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'behind-proxies');
  const machine = (await ep.machines()).find((x) => x.fingerprint === fingerprint);
  assert.match(machine.link.online.address, /203\.0\.113\.9/);
  await m.stop();
  await ep.close();
});

test('trustProxy takes IP addresses only', () => {
  assert.throws(
    () =>
      new idn.Endpoint({
        dataDir: '/nonexistent/idn-napi-trust',
        publicUrls: ['ws://127.0.0.1:1/idn/link'],
        trustProxy: ['proxy.example.com'],
      }),
    /trustProxy/,
  );
});

test("an endpoint's name: as given, else its folder's", { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const named = new idn.Endpoint({
    dataDir: path.join(dir, 'tenant-a'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    name: 'acme',
  });
  assert.equal(named.info().name, 'acme');
  const unnamed = new idn.Endpoint({
    dataDir: path.join(dir, 'tenant-b'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
  });
  assert.equal(unnamed.info().name, 'tenant-b');
  await named.close();
  await unnamed.close();
});
