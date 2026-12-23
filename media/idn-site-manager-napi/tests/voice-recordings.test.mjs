// Where Voice's recordings are kept (`voiceRecordings`): the option is checked whole by
// the constructor, before anything runs; the storage locations it names are the endpoint's
// (`addStorageLocation`), their sign-ins never shown.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { idn, tempDir } from './helpers.mjs';

const SECRET = 'very-secret-text';

const options = (dir, more) => ({
  dataDir: path.join(dir, 'site'),
  publicUrls: ['ws://127.0.0.1:1/idn/link'],
  ...more,
});

test('voiceRecordings is checked by the constructor', async (t) => {
  const dir = tempDir(t);
  const refused = (value, pattern, what) => {
    assert.throws(() => new idn.Endpoint(options(dir, { voiceRecordings: value })), pattern, what);
  };
  const nas = { store: 'location', location: 'loc-nas' };

  // Not an object, a store it doesn't know, a key it doesn't know.
  refused([1], /voiceRecordings.*an object/, 'not an object');
  refused({ store: 'tape' }, /voiceRecordings.*tape/, 'an unknown store');
  refused({ ...nas, bucketName: 'x' }, /voiceRecordings.*bucketName/, 'an unknown key');
  // What a location needs, named.
  refused({ store: 'location' }, /voiceRecordings\.location/, 'no location');
  refused({ ...nas, folder: '../other' }, /voiceRecordings\.folder/, 'a folder outside it');
  refused({ ...nas, uploads: 0 }, /voiceRecordings\.uploads/, 'none at once');
  refused({ ...nas, deleteTries: 0 }, /voiceRecordings\.delete_tries/, 'no removal tries');
  // A location's settings for the database, or with no store named.
  refused({ store: 'database', location: 'loc-nas' }, /voiceRecordings\.location/, 'for the database');
  refused({ location: 'loc-nas' }, /voiceRecordings\.store/, 'no store named');

  // Well formed: made without complaint (nothing connects before start()).
  for (const value of [
    { store: 'database' },
    nas,
    { ...nas, folder: 'idn/voice', site: 'north', uploads: 4, retryMinS: 9, retryMaxS: 60, timeoutS: 30 },
  ]) {
    const ep = new idn.Endpoint(options(dir, { voiceRecordings: value }));
    await ep.close();
  }
});

test('storage locations of an endpoint', { timeout: 60000 }, async (t) => {
  const dir = tempDir(t);
  const clips = path.join(dir, 'clips');
  fs.mkdirSync(clips);
  const settings = options(dir, {
    voice: true,
    voiceRecordings: { store: 'location', location: 'loc-clips' },
  });
  const ep = await idn.Endpoint.open(settings);
  t.after(() => ep.close());

  // Named before it is there: Voice runs, and its health says where it is to go.
  const before = (await ep.health()).voice_recordings;
  assert.equal(before.store, 'location');
  assert.equal(before.location, 'loc-clips');
  assert.equal(before.state, 'never_used');

  const added = await ep.addStorageLocation({
    id: 'loc-clips',
    name: 'Clips',
    remote: { kind: 'folder', path: clips },
  });
  assert.equal(added.id, 'loc-clips');
  assert.deepEqual((await ep.testStorageLocation('loc-clips')).ok, true);
  assert.equal((await ep.health()).voice_recordings.state, 'ok');

  // A sign-in goes in and is never given back.
  const s3 = await ep.addStorageLocation({
    name: 'Bucket',
    remote: {
      kind: 's3',
      endpoint: 'http://127.0.0.1:9',
      bucket: 'recordings',
      access_key: 'AKIDEXAMPLE1',
      secret_key: SECRET,
    },
    limit: '10M',
  });
  const changed = await ep.changeStorageLocation(s3.id, { name: 'Bucket two' });
  assert.equal(changed.location.name, 'Bucket two');
  const list = await ep.storageLocations();
  assert.deepEqual(list.locations.map((l) => l.name).sort(), ['Bucket two', 'Clips']);
  assert.doesNotMatch(JSON.stringify([s3, changed, list, await ep.audit()]), new RegExp(SECRET));

  // Through request(), as for a tenant: no folder and no raw rclone remote unless the options
  // name them; the application's own call above takes any.
  const asked = (method, at, body) => ep.request(method, `/api/storage${at}`, body);
  const closed = (e) => e.status === 403;
  await assert.rejects(asked('POST', '', { name: 'X', remote: { kind: 'folder', path: dir } }), closed);
  await assert.rejects(asked('POST', '', { name: 'X', remote: { kind: 'rclone', fs: 'nas:x' } }), closed);
  await assert.rejects(asked('PUT', '/loc-clips', { remote: { path: dir } }), closed);

  // In use: another place only when said to be moved.
  const elsewhere = { remote: { path: path.join(dir, 'clips2') } };
  await assert.rejects(ep.changeStorageLocation('loc-clips', elsewhere), (e) => e.status === 400 && /moved/.test(e.message));
  await ep.changeStorageLocation('loc-clips', { ...elsewhere, moved: true });
  await ep.changeStorageLocation('loc-clips', { remote: { path: clips }, moved: true });

  // In use: not removed, and who uses it is said.
  await assert.rejects(ep.removeStorageLocation('loc-clips'), (e) => e.status === 400 && /voice recordings/.test(e.message));
  await ep.removeStorageLocation(s3.id);
  await assert.rejects(ep.addStorageLocation({ id: 'loc-clips', name: 'Other', remote: { kind: 'folder', path: clips } }));

  // Kept over a restart.
  assert.deepEqual(await ep.close(), { closed: true });
  const again = await idn.Endpoint.open(settings);
  t.after(() => again.close());
  assert.deepEqual((await again.storageLocations()).locations.map((l) => l.id), ['loc-clips']);
});
