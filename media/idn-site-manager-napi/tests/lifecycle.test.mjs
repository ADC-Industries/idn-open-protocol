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

/** The link is the application's own loopback port, never a listener others reach (§J.6). */
test('a link address that is not loopback is refused', async (t) => {
  const dir = tempDir(t);
  const options = (link) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    link,
  });
  for (const link of ['0.0.0.0:29210', '192.168.1.5:29210', '[::]:29210']) {
    assert.throws(() => new idn.Endpoint(options(link)), /loopback/, link);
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
