// The browser Voice library against an endpoint's Voice: a person the application signs
// in, the credential sent as the socket's first message, channels as granted. Runs where
// the library's source is beside this package (the repository, scripts/build-napi.sh
// --test, which sets VOICE_WEB_REQUIRED: missing is then a failure), skipped elsewhere.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { idn, tempDir } from './helpers.mjs';

const lib = path.join(path.dirname(fileURLToPath(import.meta.url)), '../../idn-voice-web/index.js');

test('a signed-in person uses the browser library', { timeout: 60000, skip: !fs.existsSync(lib) && !process.env.VOICE_WEB_REQUIRED }, async (t) => {
  const { VoiceClient } = await import(pathToFileURL(lib).href);
  const ep = await idn.Endpoint.open({
    dataDir: path.join(tempDir(t), 'site'),
    publicUrls: ['wss://voice-w.example.com/idn/link'],
    voice: true,
  });
  t.after(() => ep.close());
  // The application's server in front, where TLS ends: it says so to the engine.
  const app = http.createServer((req, res) => res.writeHead(404).end());
  app.on('upgrade', (req, socket, head) => {
    req.headers['x-forwarded-proto'] = 'https';
    ep.handleUpgrade(req, socket, head);
  });
  await new Promise((done) => app.listen(0, '127.0.0.1', done));
  t.after(() => app.close());

  for (const name of ['Dispatch', 'Yard']) {
    await ep.request('POST', '/voice/api/channels', { name, kind: 'walkie', access: 'auth' });
  }
  const given = await ep.request('POST', '/voice/api/person', {
    person: {
      id: 'U17',
      name: 'Lee Ann',
      channels: ['Dispatch', { name: 'Yard', talk: false }],
      talk_default: 'Dispatch',
    },
  });
  const credential = given.credential;
  assert.match(credential, /^idnp1\./);

  const client = new VoiceClient({
    url: `ws://127.0.0.1:${app.address().port}/voice/ws`,
    signIn: { credential },
    allowPlain: true,
    reconnect: false,
    audio: null,
  });
  t.after(() => client.close());
  const hello = await client.connect();
  assert.equal(hello.me.key, 'person:U17');
  const byName = new Map(client.channels.map((c) => [c.name, c.id]));
  assert.ok(byName.has('Dispatch') && byName.has('Yard'), JSON.stringify(client.channels));
  assert.equal(client.talkDefault, byName.get('Dispatch'));
  // Channels of the assignment are joined by the server or on asking: either way the
  // talk rights are the grant's.
  for (const name of ['Dispatch', 'Yard']) {
    if (!client.joined.has(byName.get(name))) await client.join(byName.get(name));
  }
  assert.equal(client.joined.get(byName.get('Dispatch')).may_talk, true);
  assert.equal(client.joined.get(byName.get('Yard')).may_talk, false);
  // (No sound device here: talking itself is the browser's to check.)
  await assert.rejects(client.startTalk(), /no audio/);
  await client.sendMessage({ channel: byName.get('Dispatch') }, 'on my way');
  const people = await ep.request('GET', '/voice/api/people');
  assert.equal(people[0].connected, 1, JSON.stringify(people));

  // Withdrawn: the session ends and the credential no longer signs in.
  const gone = new Promise((done) => client.on('state', (s) => s === 'closed' && done()));
  await ep.request('DELETE', '/voice/api/person/U17');
  await gone;
  const again = new VoiceClient({
    url: `ws://127.0.0.1:${app.address().port}/voice/ws`,
    signIn: { credential },
    allowPlain: true,
    reconnect: false,
    audio: null,
  });
  t.after(() => again.close());
  await assert.rejects(again.connect());
});
