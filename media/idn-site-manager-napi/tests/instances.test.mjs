// Several endpoints in one process: each its own site CA, machines, inbox and stream.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { collect, enrolMachine, startEndpoint, tempDir } from './helpers.mjs';

test('two endpoints in one process stay apart', { timeout: 90000 }, async (t) => {
  const dirA = tempDir(t);
  const dirB = tempDir(t);
  const { ep: a } = await startEndpoint(t, dirA);
  const { ep: b } = await startEndpoint(t, dirB);
  assert.notEqual(a.info().caFingerprint, b.info().caFingerprint);
  assert.notEqual(a.linkAddress.port, b.linkAddress.port);

  const sa = collect(a.stream());
  const sb = collect(b.stream());
  const ha = await sa.waitFor((x) => x.msg === 'hello');
  const hb = await sb.waitFor((x) => x.msg === 'hello');
  assert.notEqual(ha.stream, hb.stream);

  const { m: ma, fingerprint: fa } = await enrolMachine(t, a, dirA, 'plant-a', { tenant: 'a' });
  const { m: mb, fingerprint: fb } = await enrolMachine(t, b, dirB, 'plant-b', { tenant: 'b' });
  assert.notEqual(fa, fb);

  const sentA = await ma.send({ send: { type: 'test.a', payload: { from: 'a' } } });
  const sentB = await mb.send({ send: { type: 'test.b', payload: { from: 'b' } } });
  const ia = await sa.waitFor((x) => x.msg === 'item' && x.id === sentA.id, 20000, "A's item");
  const ib = await sb.waitFor((x) => x.msg === 'item' && x.id === sentB.id, 20000, "B's item");
  assert.deepEqual(ia.tags, { tenant: 'a' });
  assert.deepEqual(ib.tags, { tenant: 'b' });
  // Neither stream sees the other's machine or items.
  assert.ok(!sa.messages.some((x) => x.fingerprint === fb || x.id === sentB.id));
  assert.ok(!sb.messages.some((x) => x.fingerprint === fa || x.id === sentA.id));
  assert.deepEqual((await a.machines()).map((x) => x.fingerprint), [fa]);
  assert.deepEqual((await b.machines()).map((x) => x.fingerprint), [fb]);

  // A's administration doesn't reach B: a token, a revocation.
  await a.mintToken({ name: 'only-a' });
  // (B lists only its own: the one its machine enrolled with.)
  assert.ok((await a.tokens()).some((x) => x.name === 'only-a'));
  assert.deepEqual((await b.tokens()).map((x) => x.name), ['plant-b']);
  await a.revokeMachine(fa);
  assert.equal((await b.machines())[0].revoked, false);
  await sa.stream.ack([ia.seq]).catch(() => {});
  await sb.stream.ack([ib.seq]);

  // One closed, the other runs on.
  await ma.stop();
  sa.stream.close();
  assert.deepEqual(await a.close(), { closed: true });
  const sentB2 = await mb.send({ send: { type: 'test.b', payload: { n: 2 } } });
  const ib2 = await sb.waitFor((x) => x.msg === 'item' && x.id === sentB2.id, 20000, "B's second item");
  await sb.stream.ack([ib2.seq]);
  assert.equal((await b.health()).ok, true);
  await assert.rejects(a.health(), (e) => e.code === 'not_running' && e.message === 'the endpoint is closed');

  await mb.stop();
  sb.stream.close();
  assert.deepEqual(await b.close(), { closed: true });
});
