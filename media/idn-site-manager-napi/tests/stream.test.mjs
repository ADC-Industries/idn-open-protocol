// Enrol, send, ack, reject, retry, values and commands through one in-process endpoint.

import assert from 'node:assert/strict';
import { test } from 'node:test';
import { collect, enrolMachine, startEndpoint, tempDir, waitUntil } from './helpers.mjs';

test('a machine enrols; its items are acked, rejected and retried; commands are answered', { timeout: 90000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const s = collect(ep.stream());
  const hello = await s.waitFor((m) => m.msg === 'hello', 5000, 'hello');
  assert.equal(hello.revocations_applied, true);
  assert.equal(hello.events_reset, false);
  assert.match(hello.stream, /^[0-9a-f]{32}$/);

  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'batch-1', { plant: 'PD' });
  const joined = await s.waitFor((x) => x.msg === 'event' && x.event === 'joined', 20000, 'joined');
  assert.equal(joined.fingerprint, fingerprint);
  assert.deepEqual(joined.tags, { plant: 'PD' });
  await s.waitFor((x) => x.msg === 'event' && x.event === 'online', 20000, 'online');

  // A message: its fields as the sidecar's stream gives them; acknowledged, gone.
  const sent = await m.send({ send: { type: 'scada.silos', payload: { version: 2, rows: [{ silo: 1, level: 41.5 }] } } });
  const item = await s.waitFor((x) => x.msg === 'item' && x.id === sent.id, 20000, 'the item');
  assert.equal(item.op, 'message');
  assert.equal(item.type, 'scada.silos');
  assert.equal(item.version, 2);
  assert.equal(item.fingerprint, fingerprint);
  assert.equal(item.name, 'batch-1');
  assert.deepEqual(item.tags, { plant: 'PD' });
  assert.deepEqual(item.payload.rows, [{ silo: 1, level: 41.5 }]);
  assert.ok(item.time_ms > 0 && item.arrived_ms > 0);
  await s.stream.ack([item.seq]);
  await waitUntil('the inbox empty', async () => (await ep.health()).inbox_waiting === 0);

  // Refused: a dead letter with its code, an event, and sent again, counted in `retry`.
  const sent2 = await m.send({ send: { type: 'scada.silos', payload: { version: 99 } } });
  const item2 = await s.waitFor((x) => x.msg === 'item' && x.id === sent2.id, 20000, 'the second item');
  const n = await s.stream.reject(item2.seq, 'unsupported_version', 'version 99 is not known');
  assert.ok(n > 0);
  const dead = await s.waitFor((x) => x.msg === 'event' && x.event === 'dead_letter' && x.dead_letter === n, 20000, 'dead_letter');
  assert.equal(dead.code, 'unsupported_version');
  assert.equal((await ep.deadLetter(n)).reason, 'version 99 is not known');
  await assert.rejects(s.stream.reject(item2.seq, 'x', 'twice'), /isn't waiting/);
  await ep.retryDeadLetter(n);
  const again = await s.waitFor((x) => x.msg === 'item' && x.id === sent2.id && x.retry === 1, 20000, 'the retry');
  await s.stream.ack(again.seq);

  // Values: their array as the payload.
  const sent3 = await m.send({ values: [{ name: 'silo1/level', value: 41.5 }] });
  const vals = await s.waitFor((x) => x.msg === 'item' && x.id === sent3.id, 20000, 'values');
  assert.equal(vals.op, 'values');
  assert.ok(Array.isArray(vals.payload));
  await s.stream.ack([vals.seq]);

  // A command, answered by the machine.
  const pending = ep.command(fingerprint, 'test.ping', { x: 1 }, { timeoutS: 15 });
  const cmd = await m.waitFor((e) => e.event === 'command' && e.type === 'test.ping', 15000, 'the command');
  assert.deepEqual(cmd.payload, { x: 1 });
  m.write({ answer: { id: cmd.id, ok: true, payload: { pong: 1 } } });
  const answer = await pending;
  assert.equal(answer.ok, true);
  assert.deepEqual(JSON.parse(answer.payload), { pong: 1 });

  // The API's errors carry the sidecar's status.
  await assert.rejects(
    ep.deadLetter(999999),
    (e) => e.name === 'IdnError' && e.status === 404 && e.code === 'not_found',
  );
  await assert.rejects(
    ep.applyRevocations(['not a fingerprint']),
    (e) => e.status === 400 && e.code === 'bad_request',
  );

  const health = await ep.health();
  assert.equal(health.sidecar, true);
  assert.equal(health.machines, 1);
  assert.equal(health.online, 1);
  assert.equal(health.stream_connected, true);

  await m.stop();
  s.stream.close();
  await s.ended;
  assert.deepEqual(await ep.close(), { closed: true });
});

test('revoking a machine closes its link and journals it', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const { ep } = await startEndpoint(t, dir);
  const s = collect(ep.stream());
  const { m, fingerprint } = await enrolMachine(t, ep, dir, 'batch-2');
  await ep.revokeMachine(fingerprint);
  const ev = await s.waitFor((x) => x.msg === 'event' && x.event === 'revoked', 20000, 'revoked');
  assert.equal(ev.fingerprint, fingerprint);
  await waitUntil('the machine offline', async () => !(await ep.machines()).find((x) => x.online));
  const r = await ep.applyRevocations([fingerprint]);
  assert.equal(r.added, 0);
  assert.equal(r.already, 1);
  await m.stop();
  s.stream.close();
  await ep.close();
});
