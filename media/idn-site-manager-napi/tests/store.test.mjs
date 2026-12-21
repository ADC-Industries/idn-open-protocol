// The store option against a running Postgres (§J.2): each endpoint its own schema, the
// state kept there across a close and an emptied state folder, the files sealed under a
// key. Runs when IDN_TEST_POSTGRES names a database the test may make schemas in (a
// throwaway one: the schemas are left behind); skipped otherwise.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { idn, tempDir } from './helpers.mjs';

const url = process.env.IDN_TEST_POSTGRES;
const skip = url ? false : 'IDN_TEST_POSTGRES is not set';

/** A schema name no other run has used. */
function schema(part) {
  const run = Date.now().toString(36) + Math.floor(Math.random() * 1e6).toString(36);
  return `napi_${part}_${run}`;
}

/** Opens an endpoint on `store`, closed when the test is over if still open. */
async function open(t, dataDir, store) {
  const ep = await idn.Endpoint.open({
    dataDir,
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    store: { url, migrate: true, ...store },
  });
  t.after(() => ep.close().catch(() => {}));
  return ep;
}

test('two endpoints keep their state in their own schemas', { skip, timeout: 120000 }, async (t) => {
  const dir = tempDir(t);
  const [sa, sb] = [schema('a'), schema('b')];
  const a = await open(t, path.join(dir, 'a'), { schema: sa });
  const b = await open(t, path.join(dir, 'b'), { schema: sb });
  const [caA, caB] = [a.info().caFingerprint, b.info().caFingerprint];
  assert.notEqual(caA, caB);
  await a.mintToken({ name: 'only-a' });
  await b.mintToken({ name: 'only-b' });
  assert.deepEqual((await a.tokens()).map((x) => x.name), ['only-a']);
  assert.deepEqual((await b.tokens()).map((x) => x.name), ['only-b']);
  await a.close();
  await b.close();

  // The same schema from an empty folder: the site is the same one (its CA came back
  // from the database) and so is what it had written.
  const again = await open(t, path.join(dir, 'a-again'), { schema: sa });
  assert.equal(again.info().caFingerprint, caA);
  assert.deepEqual((await again.tokens()).map((x) => x.name), ['only-a']);
  await again.close();

  // A schema already in use by a running endpoint is refused to a second one.
  const first = await open(t, path.join(dir, 'b-1'), { schema: sb });
  await assert.rejects(open(t, path.join(dir, 'b-2'), { schema: sb }));
  assert.equal(first.info().caFingerprint, caB);
  await first.close();
});

test('the files are sealed under the key, and only that key opens them', { skip, timeout: 180000 }, async (t) => {
  const dir = tempDir(t);
  const s = schema('k');
  const key = '11'.repeat(32);
  const next = '22'.repeat(32);
  let n = 0;
  const fresh = () => path.join(dir, `d${n++}`);
  const refused = (store, why) =>
    assert.rejects(
      open(t, fresh(), { schema: s, ...store }),
      (e) => why.test(e.message) && !e.message.includes(key) && !e.message.includes(next),
    );

  const ep = await open(t, fresh(), { schema: s, key });
  const ca = ep.info().caFingerprint;
  await ep.close();

  // No key, or another: refused, saying which, and nothing is changed by the try.
  await refused({}, /a key is needed/);
  await refused({ key: next }, /another key/);
  // The key again, from an empty folder: the same site.
  const same = await open(t, fresh(), { schema: s, key });
  assert.equal(same.info().caFingerprint, ca);
  await same.close();

  // A new key beside the old: sealed again; the old one alone no longer opens them.
  const moved = await open(t, fresh(), { schema: s, key: next, keyOld: key });
  assert.equal(moved.info().caFingerprint, ca);
  await moved.close();
  await refused({ key }, /another key/);
  // The old key alone (here: the one in use) unseals; after that no key is needed.
  const opened = await open(t, fresh(), { schema: s, keyOld: next });
  assert.equal(opened.info().caFingerprint, ca);
  await opened.close();
  const plain = await open(t, fresh(), { schema: s });
  assert.equal(plain.info().caFingerprint, ca);
  await plain.close();
});

test('a snapshot is never restored into a running endpoint on Postgres', { skip, timeout: 120000 }, async (t) => {
  const dir = tempDir(t);
  const dataDir = path.join(dir, 'site');
  // A snapshot as far as its manifest goes: the restore is refused before it is read
  // further.
  const from = path.join(dir, 'snap');
  fs.mkdirSync(from);
  fs.writeFileSync(path.join(from, 'snapshot.json'), JSON.stringify({ stream: '0123' }));
  const ep = await open(t, dataDir, { schema: schema('r') });
  const before = fs.readdirSync(dataDir).sort();
  // No `site.redb` in its folder; refused all the same, and nothing there emptied.
  await assert.rejects(idn.restoreSnapshot(from, dataDir, { replace: true }), /stop the Site Manager first/);
  assert.deepEqual(fs.readdirSync(dataDir).sort(), before);
  await ep.close();
});

test('a restored database is marked by markRestored(), never while its endpoint runs', { skip, timeout: 120000 }, async (t) => {
  const dir = tempDir(t);
  const s = schema('m');
  const store = { url, migrate: true, schema: s };
  const ep = await open(t, path.join(dir, 'a'), { schema: s });
  const before = (await ep.events()).stream;
  await assert.rejects(idn.markRestored(store), /in use/);
  await ep.close();

  await idn.markRestored(store);
  // Twice is once.
  await idn.markRestored(store);
  // Its next start renews what a restore must: a new stream id.
  const again = await open(t, path.join(dir, 'b'), { schema: s });
  const after = (await again.events()).stream;
  assert.notEqual(after, before);
  await again.close();
  // The mark taken at that start: the one after keeps the stream.
  const third = await open(t, path.join(dir, 'c'), { schema: s });
  assert.equal((await third.events()).stream, after);
  await third.close();

  // A schema the store never made: refused, nothing made in it.
  await assert.rejects(idn.markRestored({ url, schema: schema('none') }), /no store tables/);
});

test("the database's own words come with a failed start, never the URL", { skip, timeout: 60000 }, async (t) => {
  let other;
  try {
    other = new URL(url);
  } catch {
    t.skip('IDN_TEST_POSTGRES is not a URL');
    return;
  }
  other.pathname = `/idn_no_such_database_${Date.now().toString(36)}`;
  const dir = tempDir(t);
  await assert.rejects(
    idn.Endpoint.open({
      dataDir: path.join(dir, 'site'),
      publicUrls: ['ws://127.0.0.1:1/idn/link'],
      store: { url: other.toString(), migrate: true, schema: schema('w') },
    }),
    (e) =>
      /does not exist/.test(e.message) &&
      /3D000/.test(e.message) &&
      !e.message.includes('://') &&
      (!other.password || !e.message.includes(other.password)),
  );
});

/** This process's threads whose name starts with `prefix` (Linux). */
function threads(prefix) {
  return fs
    .readdirSync('/proc/self/task')
    .map((id) => {
      try {
        return fs.readFileSync(`/proc/self/task/${id}/comm`, 'utf8').trim();
      } catch {
        return '';
      }
    })
    .filter((name) => name.startsWith(prefix));
}

test(
  'a closed endpoint leaves none of its store threads',
  { skip: skip || (process.platform !== 'linux' ? 'thread names are read from /proc' : false), timeout: 120000 },
  async (t) => {
    const ep = await open(t, path.join(tempDir(t), 'd'), { schema: schema('thr') });
    assert.ok(threads('idn-store').length > 0);
    await ep.close();
    const until = Date.now() + 5000;
    while (threads('idn-store').length > 0) {
      assert.ok(Date.now() < until, `left after close: ${threads('idn-store').join(', ')}`);
      await new Promise((r) => setTimeout(r, 50));
    }
  },
);
