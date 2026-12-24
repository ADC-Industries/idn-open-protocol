// The QUIC door endpoints in one process share (openDoor, quic: 'shared'): each machine's
// link reaches its own endpoint by its site's name, Voice's QUIC is there too; and
// requestRaw.

import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import { collect, enrolMachine, freePort, idn, startEndpoint, tempDir } from './helpers.mjs';

/** An endpoint on the shared door, its tokens giving the door's address first. */
async function onDoor(t, dir, door, voice = false) {
  const port = await freePort();
  const ep = await idn.Endpoint.open({
    dataDir: path.join(dir, 'site'),
    publicUrls: [`idn://${door}`, `ws://127.0.0.1:${port}/idn/link`],
    link: `127.0.0.1:${port}`,
    quic: 'shared',
    voice,
  });
  t.after(() => ep.close());
  await ep.applyRevocations([]);
  return ep;
}

test('endpoints share one door, each with its own machines', { timeout: 120000 }, async (t) => {
  // No door yet: an endpoint on it can't start.
  const early = new idn.Endpoint({
    dataDir: path.join(tempDir(t), 'site'),
    publicUrls: [],
    quic: 'shared',
  });
  await assert.rejects(early.start(), /openDoor/);
  await early.close();
  // The door's addresses are the door's, not an endpoint's.
  assert.throws(
    () => new idn.Endpoint({ dataDir: tempDir(t), publicUrls: [], quic: 'shared', quicPublic: ['10.8.0.1:29206'] }),
    /door/,
  );
  assert.throws(
    () => new idn.Endpoint({ dataDir: tempDir(t), publicUrls: [], quic: 'shared', stun: [] }),
    /door/,
  );
  // Voice with a shared door is made like any endpoint on it.
  const voiceEarly = new idn.Endpoint({ dataDir: path.join(tempDir(t), 'site'), publicUrls: [], quic: 'shared', voice: true });
  await voiceEarly.close();

  const { addr } = await idn.openDoor('127.0.0.1:0', { stun: [], handshakesPerSite: 4, handshakes: 16 });
  t.after(() => idn.closeDoor().catch(() => {}));
  assert.match(addr, /^127\.0\.0\.1:\d+$/);
  await assert.rejects(idn.openDoor('127.0.0.1:0'), /open already/);
  await assert.rejects(idn.openDoor('127.0.0.1:0', { handshakesPerSite: 32, handshakes: 16 }), /open already/);

  const dirA = tempDir(t);
  const dirB = tempDir(t);
  const a = await onDoor(t, dirA, addr);
  const b = await onDoor(t, dirB, addr);
  assert.notEqual(a.info().caFingerprint, b.info().caFingerprint);
  for (const ep of [a, b]) {
    const h = await ep.health();
    assert.equal(h.door.shared, true);
    assert.equal(h.door.addr, addr);
    assert.deepEqual(h.door.public, []);
    assert.equal(h.door.turned_away.busy, 0);
  }
  // Voice on the shared door: its QUIC there, handsets told the site's name to send (it
  // picks this endpoint's Voice on the door), each endpoint's its own.
  const voiceInfos = [];
  for (const d of [tempDir(t), tempDir(t)]) {
    const v = await onDoor(t, d, addr, true);
    const vi = await v.voiceInfo();
    assert.equal(vi.enabled, true, JSON.stringify(vi));
    assert.equal(vi.link?.port, Number(addr.split(':').pop()), JSON.stringify(vi));
    assert.match(vi.link.server_name, /^[0-9a-f]{32}\.site\.idn$/, JSON.stringify(vi));
    assert.match(vi.link.cert_sha256.replaceAll(':', ''), /^[0-9A-Fa-f]{64}$/);
    voiceInfos.push(vi);
    assert.deepEqual(await v.close(), { closed: true });
  }
  assert.notEqual(voiceInfos[0].link.server_name, voiceInfos[1].link.server_name);

  // The door's settings aren't a site's.
  await assert.rejects(
    a.request('PUT', '/api/remote-access', { ...(await a.request('GET', '/api/remote-access')), quic_public: ['10.8.0.1:29206'] }),
    /the door is shared/,
  );

  const sa = collect(a.stream());
  const sb = collect(b.stream());
  const { m: ma, fingerprint: fa } = await enrolMachine(t, a, dirA, 'plant-a');
  const { m: mb, fingerprint: fb } = await enrolMachine(t, b, dirB, 'plant-b');
  // Each machine reached its own endpoint over QUIC, through the one door.
  for (const [ep, fp] of [[a, fa], [b, fb]]) {
    const list = await ep.machines();
    assert.deepEqual(list.map((x) => x.fingerprint), [fp]);
    assert.equal(list[0].link.online.transport, 'quic');
  }
  // In use: the door stays.
  await assert.rejects(idn.closeDoor(), (e) => e.code === 'in_use' && /close them first/.test(e.message));

  // One endpoint closed: the other still serves on the door.
  await ma.stop();
  sa.stream.close();
  assert.deepEqual(await a.close(), { closed: true });
  const sent = await mb.send({ send: { type: 'test.b', payload: { n: 1 } } });
  const item = await sb.waitFor((x) => x.msg === 'item' && x.id === sent.id, 20000, "B's item");
  await sb.stream.ack([item.seq]);
  assert.equal((await b.machines())[0].link.online.transport, 'quic');

  await mb.stop();
  sb.stream.close();
  assert.deepEqual(await b.close(), { closed: true });
  await idn.closeDoor();
  // Closed: opened again on another port.
  const again = await idn.openDoor('127.0.0.1:0', { stun: [] });
  assert.match(again.addr, /^127\.0\.0\.1:\d+$/);
  await idn.closeDoor();
});

test('a request as bytes both ways', { timeout: 60000 }, async (t) => {
  const { ep } = await startEndpoint(t, tempDir(t));
  const h = await ep.requestRaw('GET', '/api/health');
  assert.equal(h.status, 200);
  assert.match(h.headers['content-type'], /json/);
  assert.ok(Buffer.isBuffer(h.body));
  assert.equal(JSON.parse(h.body.toString()).ok, true);
  assert.equal(JSON.parse(h.body.toString()).door, null);

  // A body given as bytes, with the caller's headers.
  const minted = await ep.requestRaw(
    'POST',
    '/api/tokens',
    Buffer.from(JSON.stringify({ name: 'raw', tags: {} })),
    { 'content-type': 'application/json' },
  );
  assert.equal(minted.status, 200, minted.body.toString());
  assert.ok(JSON.parse(minted.body.toString()).token);
  // A string body too.
  const again = await ep.requestRaw('POST', '/api/tokens', JSON.stringify({ name: 'raw2' }), {
    'content-type': 'application/json',
  });
  assert.equal(again.status, 200, again.body.toString());

  // An error status resolves (it isn't thrown).
  const missing = await ep.requestRaw('GET', '/api/machines/nope/tags/none');
  assert.ok(missing.status >= 400, String(missing.status));
  // The key is the endpoint's own.
  await assert.rejects(ep.requestRaw('GET', '/api/health', null, { Authorization: 'Bearer x' }), /Authorization/);
  await assert.rejects(ep.requestRaw('GET', '/healthz'), /\/api\//);
});
