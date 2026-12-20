// Nothing is lost across a new stream, an endpoint restart, or a snapshot restored.

import assert from 'node:assert/strict';
import path from 'node:path';
import fs from 'node:fs';
import { test } from 'node:test';
import { collect, enrolMachine, idn, startEndpoint, tempDir, waitUntil } from './helpers.mjs';

test('a new stream takes over and sends every item not acknowledged again', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const { m } = await enrolMachine(t, ep, dir, 'batch-1');
  const s1 = collect(ep.stream());
  const sent = await m.send({ send: { type: 'test.a', payload: { k: 1 } } });
  const first = await s1.waitFor((x) => x.msg === 'item' && x.id === sent.id, 20000, 'the item');

  // Another stream: the one before is told, and the item comes again, the same seq and id.
  const s2 = collect(ep.stream({ window: 8 }));
  await s1.waitFor((x) => x.msg === 'closing', 10000, 'closing');
  await s1.ended;
  const hello = await s2.waitFor((x) => x.msg === 'hello', 5000, 'hello');
  assert.equal(hello.window, 8);
  const again = await s2.waitFor((x) => x.msg === 'item' && x.id === sent.id, 20000, 'the item again');
  assert.equal(again.seq, first.seq);
  await s2.stream.ack([again.seq]);
  await m.stop();
  s2.stream.close();
  await ep.close();
});

test('an endpoint restarted on its folder carries on: items queued meanwhile arrive, the cursor holds', { timeout: 120000 }, async (t) => {
  const dir = tempDir(t);
  const { ep, port } = await startEndpoint(t, dir);
  const { m } = await enrolMachine(t, ep, dir, 'batch-1', { plant: 'PD' });
  const s = collect(ep.stream());
  const hello = await s.waitFor((x) => x.msg === 'hello');
  const sent1 = await m.send({ send: { type: 'test.a', payload: { k: 1 } } });
  await s.waitFor((x) => x.msg === 'item' && x.id === sent1.id, 20000, 'the first item');
  const lastEvent = await s.waitFor((x) => x.msg === 'event' && x.event === 'online', 20000, 'online');

  // Stopped before the item was acknowledged; the database closed cleanly.
  assert.deepEqual(await ep.close(), { closed: true });
  await s.ended;

  // Sent while the endpoint is down: the machine's outbox keeps it.
  const sent2 = await m.send({ send: { type: 'test.a', payload: { k: 2 } } });

  const { ep: ep2 } = await startEndpoint(t, dir, { port });
  const s2 = collect(ep2.stream({ eventsAfter: lastEvent.n, stream: hello.stream }));
  const hello2 = await s2.waitFor((x) => x.msg === 'hello');
  assert.equal(hello2.stream, hello.stream);
  assert.equal(hello2.events_reset, false);
  assert.equal(hello2.events_after, lastEvent.n);
  const again = await s2.waitFor((x) => x.msg === 'item' && x.id === sent1.id, 60000, 'the first item again');
  const late = await s2.waitFor((x) => x.msg === 'item' && x.id === sent2.id, 60000, 'the item sent while down');
  assert.ok(late.seq > again.seq);
  assert.deepEqual(late.tags, { plant: 'PD' });
  // No journal event at or before the cursor came again.
  assert.ok(s2.messages.filter((x) => x.msg === 'event').every((x) => x.n > lastEvent.n));
  await s2.stream.ack([again.seq, late.seq]);
  await waitUntil('the inbox empty', async () => (await ep2.health()).inbox_waiting === 0);
  await m.stop();
  s2.stream.close();
  assert.deepEqual(await ep2.close(), { closed: true });
});

test('a snapshot restored gives a new stream id; the old cursor reads the journal from its start', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const snaps = path.join(dir, 'snapshots');
  fs.mkdirSync(snaps);
  const { ep, port } = await startEndpoint(t, dir, { snapshotDirs: [snaps] });
  await ep.mintToken({ name: 'later' });
  const s = collect(ep.stream());
  const hello = await s.waitFor((x) => x.msg === 'hello');
  const snap = await ep.snapshot(path.join(snaps, 'one'));
  assert.notEqual(snap.stream, hello.stream);
  s.stream.close();
  // Refused while the endpoint on that folder runs, and the folder left as it is.
  const before = fs.readdirSync(path.join(dir, 'site')).sort();
  await assert.rejects(
    idn.restoreSnapshot(path.join(snaps, 'one'), path.join(dir, 'site'), { replace: true }),
    /stop the Site Manager first/,
  );
  assert.deepEqual(fs.readdirSync(path.join(dir, 'site')).sort(), before);
  await ep.close();

  const files = await idn.restoreSnapshot(path.join(snaps, 'one'), path.join(dir, 'site'), { replace: true });
  assert.ok(files > 0);
  const { ep: ep2 } = await startEndpoint(t, dir, { port });
  const s2 = collect(ep2.stream({ eventsAfter: 5, stream: hello.stream }));
  const hello2 = await s2.waitFor((x) => x.msg === 'hello');
  assert.notEqual(hello2.stream, hello.stream);
  assert.equal(hello2.events_reset, true);
  assert.equal(hello2.events_after, 0);
  // Tokens unused in the snapshot are voided by the restore.
  assert.deepEqual(await ep2.tokens(), []);
  s2.stream.close();
  await ep2.close();
});
