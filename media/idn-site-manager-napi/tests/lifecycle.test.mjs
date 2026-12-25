// The endpoint's life: closing one that has started or is still starting, and the link
// address it takes.

import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import { idn, tempDir } from './helpers.mjs';

/**
 * `close()` is only done once the engine is stopped and the state folder let go, which
 * the next open of the same folder proves (the database refuses a second opener). It
 * holds whether the endpoint was running, was still starting, or had never started.
 */
test('close() lets the state folder go, started or still starting', { timeout: 90000 }, async (t) => {
  const dir = tempDir(t);
  const dataDir = path.join(dir, 'site');
  const options = { dataDir, publicUrls: ['ws://127.0.0.1:1/idn/link'] };
  const opened = [];
  t.after(async () => {
    for (const ep of opened) await ep.close().catch(() => {});
  });
  const openAgain = async (what) => {
    const again = await idn.Endpoint.open(options);
    opened.push(again);
    assert.equal(again.info().running, true, what);
    assert.equal(again.info().dataDir, dataDir, what);
    assert.deepEqual(await again.close(), { closed: true }, what);
    opened.pop();
  };

  // Started, then closed: the database is closed by the time close() resolves.
  const ep = await idn.Endpoint.open(options);
  opened.push(ep);
  assert.deepEqual(await ep.close(), { closed: true });
  opened.pop();
  assert.equal(ep.info().running, false);
  // Closing again is the same answer, not an error.
  assert.deepEqual(await ep.close(), { closed: true });
  await openAgain('after a close of a running endpoint');

  // Closed while it starts: start() either wins the race (and is then stopped by
  // close()) or never runs. Either way nothing is left holding the folder.
  const reasons = [];
  for (const wait_ms of [0, 2, 10, 25]) {
    const racing = new idn.Endpoint(options);
    const starting = racing.start();
    if (wait_ms) await new Promise((r) => setTimeout(r, wait_ms));
    const closing = racing.close();
    await starting.then(
      () => reasons.push('started'),
      (e) => reasons.push(String(e)),
    );
    const closed = await closing;
    assert.equal(closed.closed, true, `${wait_ms} ms`);
    assert.equal(racing.info().running, false, `${wait_ms} ms`);
    // A start that never ran can't be run now.
    await assert.rejects(racing.start(), /closed/, `${wait_ms} ms`);
    await openAgain(`after a close during a start (${wait_ms} ms)`);
  }
  // Whichever way each race went, every outcome is one of the two it may be.
  for (const r of reasons) {
    assert.ok(
      r === 'started' || /the endpoint is closed|closed while it started/.test(r),
      `unexpected outcome: ${r}`,
    );
  }
});

/** The store option is checked by the constructor; the URL is never repeated (§J.2). */
test('a store that is not a Postgres database, or a bad schema, is refused', async (t) => {
  const dir = tempDir(t);
  const options = (store) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    store,
  });
  assert.throws(
    () => new idn.Endpoint(options({ url: 'mysql://u:secret@db/x' })),
    (e) => /store\.url/.test(e.message) && !/secret/.test(e.message),
  );
  for (const schema of ['Tenant', '1st', 'a__b', '']) {
    assert.throws(
      () => new idn.Endpoint(options({ url: 'postgres://u:secret@db/x', schema })),
      (e) => /store\.schema/.test(e.message) && !/secret/.test(e.message),
      schema,
    );
  }
  // A key that isn't 32 bytes of hex: refused, and not repeated.
  for (const [name, bad] of [['key', 'not-a-key'], ['key', 'ab'.repeat(31)], ['keyOld', 'zz'.repeat(32)]]) {
    assert.throws(
      () => new idn.Endpoint(options({ url: 'postgres://u:secret@db/x', [name]: bad })),
      (e) => new RegExp(`store\\.${name}`).test(e.message) && !e.message.includes(bad),
      name,
    );
  }
  const withKeys = new idn.Endpoint(
    options({ url: 'postgres://u:secret@db/x', key: 'ab'.repeat(32), keyOld: 'cd'.repeat(32) }),
  );
  await withKeys.close();
  // Well formed: made without complaint (nothing connects before start()).
  const ep = new idn.Endpoint(
    options({ url: 'postgres://u:secret@db/x', schema: 'tenant_a', ca: '/etc/ca.pem', migrate: true }),
  );
  await ep.close();
});

/** The limits objects: a key they don't know is refused by the constructor, a value out of range by start(). */
test('inbox, files and linkLimits are checked: unknown keys at once, ranges at the start', async (t) => {
  const dir = tempDir(t);
  const options = (extra) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    ...extra,
  });
  for (const [name, bad] of [
    ['inbox', { max_item: 5 }],
    ['files', { max_gb: 1, nope: true }],
    ['linkLimits', { per_address: 'many' }],
  ]) {
    assert.throws(() => new idn.Endpoint(options({ [name]: bad })), new RegExp(name), name);
  }
  for (const name of ['inbox', 'files', 'linkLimits']) {
    assert.throws(() => new idn.Endpoint(options({ [name]: [1] })), new RegExp(`${name}.*an object`), name);
  }
  // A range the engine refuses, naming the field, when the endpoint starts.
  const ep = new idn.Endpoint(options({ inbox: { max_items: 0 } }));
  await assert.rejects(ep.start(), /inbox\.max_items/);
  await ep.close();
  // Values in range, every key: it starts.
  const set = await idn.Endpoint.open(
    options({
      inbox: {
        max_items: 50,
        max_mb: 8,
        dead_max_per_machine: 20,
        dead_max_days: 7,
        downlink_retry_s: 5,
        downlink_tries: 3,
        tokens_kept_days: 2,
      },
      files: { max_gb: 2, store_max_gb: 10, rate: 10_000_000, fetches: 2 },
      linkLimits: {
        per_address: 8,
        ipv6_block: 56,
        sample_s: 20,
        test_mb: 16,
        test_ms: 2000,
        test_busy_kbps: 500,
        stream_max: 8,
        stream_idle_s: 60,
      },
    }),
  );
  assert.equal(set.info().running, true);
  await set.close();
});

/** An option it doesn't have, or an address no machine could use, is refused by name. */
test('unknown options and unusable publicUrls are refused', async (t) => {
  const dir = tempDir(t);
  const options = (extra) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    ...extra,
  });
  const refused = (start) => (e) =>
    e instanceof idn.IdnError && e.code === 'bad_request' && e.status === 0 && e.message.startsWith(start);
  assert.throws(() => new idn.Endpoint(options({ nope: 1 })), refused('nope: '));
  await assert.rejects(idn.Endpoint.open(options({ publicUrl: 'x' })), refused('publicUrl: '));
  const store = { url: 'postgres://u@db/x', shema: 'a' };
  assert.throws(() => new idn.Endpoint(options({ store })), refused('store.shema: '));
  await assert.rejects(idn.markRestored(store), refused('store.shema: '));
  await assert.rejects(idn.openDoor('127.0.0.1:0', { stunn: [] }), refused('openDoor: stunn: '));
  // No options at all, or no object: refused the same way.
  for (const none of [undefined, null, 'x', []]) {
    assert.throws(() => new idn.Endpoint(none), refused('EndpointOptions: '), String(none));
    await assert.rejects(idn.markRestored(none), refused('StoreOptions: '), String(none));
  }
  assert.throws(() => new idn.Endpoint(options({ store: 'x' })), refused('StoreOptions: '));
  await assert.rejects(idn.openDoor('127.0.0.1:0', 'x'), refused('DoorOptions: '));
  for (const bad of ['nonsense', 'https://a.example.com/idn/link', 'idn://a.example.com', 'wss:///idn/link']) {
    assert.throws(() => new idn.Endpoint(options({ publicUrls: [bad] })), refused(`publicUrls: "${bad}": `), bad);
  }
  for (const good of ['wss://a.example.com/idn/link', 'idn://a.example.com:29206', 'idn://[::1]:29206']) {
    await new idn.Endpoint(options({ publicUrls: [good] })).close();
  }
});

/** The link is the application's own loopback port, never a listener others reach (§J.6). */
test('a link address that is not loopback is refused', async (t) => {
  const dir = tempDir(t);
  const options = (link) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    link,
  });
  for (const link of ['0.0.0.0:29210', '192.168.1.5:29210', '[::]:29210']) {
    assert.throws(
      () => new idn.Endpoint(options(link)),
      (e) => e instanceof idn.IdnError && e.code === 'bad_request' && e.status === 0 && /^link: .*loopback/.test(e.message),
      link,
    );
    await assert.rejects(idn.Endpoint.open(options(link)), /loopback/, link);
  }
  // Not an address at all.
  assert.throws(() => new idn.Endpoint(options('localhost:29210')), /ip:port/);
  // Loopback, however it is written: made without complaint, and closed again (never
  // started, so nothing of the folder was opened).
  for (const link of ['127.0.0.1:0', '[::1]:0', '[::ffff:127.0.0.1]:0']) {
    const ep = new idn.Endpoint(options(link));
    assert.ok(ep, link);
    await ep.close();
  }
});

/** quicPublic is a list, tried by machines in its order; a single string is refused (§J.2). */
test('quicPublic takes a list of addresses, shown by the reach; a string is refused', async (t) => {
  const dir = tempDir(t);
  const options = (quicPublic) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    quic: '127.0.0.1:0',
    stun: [],
    quicPublic,
  });
  assert.throws(() => new idn.Endpoint(options('203.0.113.5:29206')), /quicPublic: an array of host:port/);
  assert.throws(
    () => new idn.Endpoint(options(['10.8.0.1:29206', 'hub.example.com'])),
    (e) => /quicPublic/.test(e.message) && e.message.includes('hub.example.com'),
  );
  const ep = await idn.Endpoint.open(options(['10.8.0.1:29206', '203.0.113.5:29206']));
  try {
    const { reach } = await ep.request('GET', '/api/reach');
    assert.equal(reach.quic, true);
    assert.deepEqual(reach.public, ['10.8.0.1:29206', '203.0.113.5:29206']);
  } finally {
    await ep.close();
  }
});

/** The next message of type `type` on Voice's socket `ws` (others passed over). */
function nextOfType(ws, type, ms = 10000) {
  return new Promise((resolve, reject) => {
    const on = (e) => {
      let m;
      try {
        m = JSON.parse(e.data);
      } catch {
        return;
      }
      if (m.t !== type) return;
      clearTimeout(timer);
      ws.removeEventListener('message', on);
      resolve(m);
    };
    const timer = setTimeout(() => {
      ws.removeEventListener('message', on);
      reject(new Error(`no ${type} on Voice's socket`));
    }, ms);
    ws.addEventListener('message', on);
  });
}

/**
 * Voice's sessions still connected and in a channel when `close()` is called: once it
 * resolves with `closed: true`, an endpoint opens on the same folder at once, round after
 * round (the database refuses a second opener).
 */
test(
  'close() with Voice sessions still connected lets the folder go at once',
  { timeout: 120000, skip: typeof WebSocket !== 'function' && 'no WebSocket in this Node' },
  async (t) => {
    const dataDir = path.join(tempDir(t), 'site');
    const options = { dataDir, publicUrls: ['ws://127.0.0.1:1/idn/link'], voice: true };
    const sockets = [];
    t.after(() => {
      for (const s of sockets) s.close();
    });
    for (let round = 0; round < 10; round++) {
      const ep = await idn.Endpoint.open(options);
      const made = await ep.request('POST', '/voice/api/channels', {
        name: `Crew${round}`,
        kind: 'walkie',
        access: 'guest',
      });
      for (const name of ['Ann', 'Bob']) {
        const ws = new WebSocket(`ws://127.0.0.1:${ep.linkAddress.port}/voice/ws?guest=${name}`);
        sockets.push(ws);
        await nextOfType(ws, 'hello');
        ws.send(JSON.stringify({ t: 'join', channel: made.id }));
        await nextOfType(ws, 'joined');
      }
      // Closed with both sessions open; the next round opens the folder right away.
      assert.deepEqual(await ep.close(), { closed: true }, `round ${round}`);
    }
    const last = await idn.Endpoint.open(options);
    assert.equal(last.info().running, true);
    assert.deepEqual(await last.close(), { closed: true });
  },
);
