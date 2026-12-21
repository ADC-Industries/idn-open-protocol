// Where Voice's recordings are kept (`voiceRecordings`): the option is checked whole by
// the constructor, before anything runs, and the secret is never part of a refusal.

import assert from 'node:assert/strict';
import path from 'node:path';
import { test } from 'node:test';
import { idn, tempDir } from './helpers.mjs';

const SECRET = 'very-secret-text';

test('voiceRecordings is checked by the constructor', async (t) => {
  const dir = tempDir(t);
  const options = (voiceRecordings) => ({
    dataDir: path.join(dir, 'site'),
    publicUrls: ['ws://127.0.0.1:1/idn/link'],
    voiceRecordings,
  });
  const bucket = {
    endpoint: 'https://s3.example.com',
    bucket: 'recordings',
    accessKey: 'AKID',
    secretKey: SECRET,
  };
  const refused = (value, pattern, what) => {
    assert.throws(
      () => new idn.Endpoint(options(value)),
      (e) => {
        assert.match(e.message, pattern, what);
        assert.doesNotMatch(e.message, new RegExp(SECRET), what);
        return true;
      },
      what,
    );
  };

  // Not an object, a store it doesn't know, a key it doesn't know.
  refused([1], /voiceRecordings.*an object/, 'not an object');
  refused({ store: 'tape' }, /voiceRecordings.*tape/, 'an unknown store');
  refused({ store: 's3', s3: { ...bucket, bucketName: 'x' } }, /voiceRecordings.*bucketName/, 'an unknown key');
  // What a bucket needs, named.
  refused({ store: 's3', s3: { ...bucket, bucket: '' } }, /voiceRecordings\.s3\.bucket/, 'no bucket');
  refused({ store: 's3' }, /voiceRecordings\.s3\.endpoint/, 'no bucket settings at all');
  refused({ store: 's3', s3: { ...bucket, endpoint: 's3.example.com' } }, /voiceRecordings\.s3\.endpoint/, 'no scheme');
  refused({ store: 's3', s3: { ...bucket, accessKey: '' } }, /voiceRecordings\.s3\.access_key/, 'no access key');
  refused({ store: 's3', s3: { ...bucket, secretKey: '' } }, /voiceRecordings\.s3\.secret_key/, 'no secret');
  refused({ store: 's3', s3: { ...bucket, uploads: 0 } }, /voiceRecordings\.s3\.uploads/, 'no uploads at once');
  refused({ store: 's3', s3: { ...bucket, deleteTries: 0 } }, /voiceRecordings\.s3\.delete_tries/, 'no removal tries');
  refused(
    { store: 's3', s3: { ...bucket, ca: path.join(dir, 'no-such-ca.pem') } },
    /voiceRecordings\.s3\.ca.*no-such-ca\.pem/,
    'an authority file that is not there',
  );
  // A bucket given for a store that isn't one.
  refused({ store: 'folder', s3: bucket }, /voiceRecordings\.s3/, 's3 for the folder');

  // Well formed: made without complaint (nothing connects before start()).
  for (const value of [
    { store: 'database' },
    { store: 'folder' },
    { store: 's3', s3: bucket },
    { store: 's3', s3: { ...bucket, region: 'garage', prefix: 'voice', site: 'north', pathStyle: false } },
  ]) {
    const ep = new idn.Endpoint(options(value));
    await ep.close();
  }
});
