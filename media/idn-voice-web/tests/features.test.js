// The switches for voice and messaging: what the client makes, asks for and tells.
import assert from 'node:assert/strict';
import { afterEach, test } from 'node:test';
import { VoiceClient } from '../src/client.js';
import { buildFrame } from '../src/protocol.js';
import { fakeAudio, hello, makeServer, tick, until } from './fake.js';

const made = [];
const globals = {};
afterEach(() => {
  for (const v of made.splice(0)) v.close();
  for (const [k, d] of Object.entries(globals)) {
    if (d) Object.defineProperty(globalThis, k, d);
    else delete globalThis[k];
    delete globals[k];
  }
});

function stub(name, value) {
  globals[name] = Object.getOwnPropertyDescriptor(globalThis, name);
  Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
}

/** Stand-ins for the browser's sound; counts what is made and asked for. */
function browser() {
  const seen = { contexts: [], asked: 0, stopped: 0, give: null };
  stub(
    'AudioContext',
    class {
      constructor() {
        this.state = 'suspended';
        this.audioWorklet = { addModule: async () => {} };
        this.destination = {};
        seen.contexts.push(this);
      }
      async resume() {
        this.state = 'running';
      }
      async close() {
        this.state = 'closed';
      }
    },
  );
  stub(
    'AudioWorkletNode',
    class {
      constructor() {
        this.port = { postMessage() {} };
      }
      connect() {}
      disconnect() {}
    },
  );
  const track = { stop: () => seen.stopped++ };
  const stream = { active: true, getTracks: () => [track] };
  stub('navigator', {
    mediaDevices: {
      getUserMedia: () => {
        seen.asked++;
        return new Promise((resolve) => (seen.give = () => resolve(stream)));
      },
    },
  });
  return seen;
}

async function online(server, opts = {}, h = hello()) {
  const voice = new VoiceClient({ url: 'wss://voice.example.com/voice/ws', WebSocket: server.WebSocket, reconnectDelay: () => 5, ...opts });
  made.push(voice);
  const p = voice.connect();
  server.last.open();
  server.last.recv(h);
  await p;
  return { voice, ws: server.last };
}

const off = { voice: false, messaging: true, data: true };
const on = { voice: true, messaging: true, data: true };

test('voice off: no sound is made and the microphone is never asked for', async () => {
  const seen = browser();
  const { voice, ws } = await online(makeServer(), {}, hello({ features: off }));
  assert.equal(voice.audio, null);
  assert.equal(voice.audioState, 'unavailable');
  assert.deepEqual(voice.features, off);
  assert.deepEqual(voice.capabilities, { talk: false, listen: false });
  await assert.rejects(voice.unlockAudio({ microphone: true }), (e) => e.code === 'turned_off');
  await assert.rejects(voice.startTalk({ channel: 3 }), (e) => e.code === 'turned_off');
  ws.recvBinary(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 5, packet: [0xf8, 1] }));
  assert.equal(seen.contexts.length, 0);
  assert.equal(seen.asked, 0);
  // Texts go as ever.
  const sent = voice.sendMessage({ channel: 3 }, 'hi');
  ws.recv({ t: 'pong' });
  await sent;
});

test('voice switched on and off live: the sound comes and goes, the session stays', async () => {
  const seen = browser();
  const { voice, ws } = await online(makeServer(), {}, hello({ features: off }));
  const told = [];
  const states = [];
  voice.on('features', (f) => told.push(f));
  voice.on('audio', (s) => states.push(s));
  ws.recv({ t: 'features', ...on });
  assert.deepEqual(told, [on]);
  assert.ok(voice.audio);
  assert.equal(seen.contexts.length, 0, 'a context is made in a click only');
  await voice.unlockAudio();
  assert.equal(seen.contexts.length, 1);
  ws.recv({ t: 'features', ...on });
  assert.equal(told.length, 1, 'nothing changed: nothing told');
  ws.recv({ t: 'features', ...off });
  assert.equal(voice.audio, null);
  assert.equal(seen.contexts[0].state, 'closed');
  assert.deepEqual(states, ['locked', 'running', 'unavailable']);
  assert.equal(voice.state, 'online');
  assert.equal(ws.closedBy, null);
});

test('a microphone given after voice went off is let go', async () => {
  const seen = browser();
  const { voice, ws } = await online(makeServer(), {}, hello({ features: on }));
  const unlocked = voice.unlockAudio({ microphone: true }).catch(() => {});
  await tick();
  assert.equal(seen.asked, 1);
  ws.recv({ t: 'features', ...off });
  seen.give();
  await unlocked;
  assert.equal(seen.stopped, 1);
});

test('audio: null stays without sound though voice is on', async () => {
  const seen = browser();
  const { voice, ws } = await online(makeServer(), { audio: null }, hello({ features: off }));
  ws.recv({ t: 'features', ...on });
  assert.equal(voice.audio, null);
  assert.equal(seen.contexts.length, 0);
  await assert.rejects(voice.startTalk({ channel: 3 }), (e) => e.code === 'no-audio');
});

test('voice off in the middle of a talk ends it; the backend given is kept for later', async () => {
  const audio = fakeAudio();
  let attached = 0;
  audio.attach = () => attached++;
  const { voice, ws } = await online(makeServer(), { audio });
  assert.deepEqual(voice.features, on, 'a hello that does not say: all on');
  const talk = voice.startTalk({ channel: 3 });
  await until(() => ws.texts().length === 1);
  ws.recv({ t: 'talking', on: true, n: 1, latency: 'standard', frame_ms: 20 });
  await talk;
  const ends = [];
  const caps = [];
  voice.on('talk', (t) => ends.push(t.why));
  voice.on('capabilities', (c) => caps.push(c));
  ws.recv({ t: 'features', ...off });
  ws.recv({ t: 'talking', on: false, n: 1, why: 'voice switched off' });
  assert.deepEqual(ends, ['voice switched off']);
  assert.equal(voice.talk, null);
  assert.ok(audio.stopped >= 1);
  assert.equal(audio.closed, undefined);
  audio.packet(0xf8, 1);
  ws.recvBinary(buildFrame({ kind: 1, talker: 9, channel: 3, seq: 5, packet: [0xf8, 1] }));
  assert.equal(ws.binaries().length, 0);
  assert.equal(audio.received.length, 0);
  voice.setVolume(3, 0.5); // set while off: applied when it is back
  ws.recv({ t: 'features', ...on });
  assert.equal(voice.audio, audio);
  assert.equal(attached, 1);
  assert.deepEqual(audio.volumes, [[3, 0.5]]);
  await until(() => caps.length === 2);
  assert.deepEqual(caps, [{ talk: false, listen: false }, { talk: true, listen: true }]);
});

test('voice off learned at a reconnect ends a talk held through the drop', async () => {
  const server = makeServer();
  const audio = fakeAudio();
  const { voice, ws } = await online(server, { audio });
  const talk = voice.startTalk({ channel: 3 });
  await until(() => ws.texts().length === 1);
  ws.drop();
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello({ features: off }));
  await assert.rejects(talk, (e) => e.code === 'turned_off');
  assert.deepEqual(ws2.texts(), []);
});

test("a channel's own switches come through; no microphone for one with voice off", async () => {
  const audio = fakeAudio();
  const channels = hello().channels.map((c) => ({ ...c, voice: c.id !== 3, messaging: true }));
  const { voice, ws } = await online(makeServer(), { audio }, hello({ features: on, channels }));
  assert.deepEqual(voice.channels.map((c) => [c.id, c.voice, c.messaging]), [[3, false, true], [4, true, true]]);
  await assert.rejects(voice.startTalk({ channel: 3 }), (e) => e.code === 'turned_off');
  assert.equal(audio.started, 0);
  ws.recv({ t: 'channels', channels: channels.map((c) => ({ ...c, voice: true })) });
  voice.startTalk({ channel: 3 }).catch(() => {});
  await until(() => ws.texts().length === 1);
});

// ------------------------------------------------------------------ ref and code

test('an error with a ref refuses the command it names, with its code', async () => {
  const { voice, ws } = await online(makeServer(), { audio: null });
  const one = voice.sendMessage({ channel: 3 }, 'one');
  const two = voice.sendMessage({ channel: 4 }, 'two');
  const refs = ws.sent.filter((m) => m.t === 'message').map((m) => m.ref);
  assert.equal(new Set(refs).size, 2);
  ws.recv({ t: 'error', what: 'message', error: 'messaging is switched off', code: 'turned_off', ref: refs[1] });
  await assert.rejects(two, (e) => e.code === 'turned_off' && e.what === 'message' && e.error === 'messaging is switched off');
  ws.recv({ t: 'pong' });
  await one;
});

test('an error whose ref is unknown refuses nothing else', async () => {
  const { voice, ws } = await online(makeServer(), { audio: null });
  const sent = voice.sendMessage({ channel: 3 }, 'one');
  ws.recv({ t: 'error', what: 'message', error: 'late', code: 'turned_off', ref: 9999 });
  ws.recv({ t: 'pong' });
  await sent;
});

test('a message refused as turned_off is not sent again on the next session', async () => {
  const server = makeServer();
  const { voice, ws } = await online(server, { audio: null });
  const sent = voice.sendMessage({ channel: 3 }, 'one');
  ws.recv({ t: 'error', what: 'message', error: 'messaging is switched off', code: 'turned_off', ref: ws.sent.find((m) => m.t === 'message').ref });
  await assert.rejects(sent, (e) => e.code === 'turned_off');
  ws.drop();
  const ws2 = await server.next();
  ws2.open();
  ws2.recv(hello());
  await tick(10);
  assert.deepEqual(ws2.texts(), []);
});

test('without a ref a refused join is the one of the channel it names', async () => {
  const { voice, ws } = await online(makeServer(), { audio: null });
  const j3 = voice.join(3);
  const j4 = voice.join(4, { password: 'x' });
  ws.recv({ t: 'error', what: 'join', channel: 4, error: 'wrong password' });
  await assert.rejects(j4, (e) => e.code === 'refused');
  ws.recv({ t: 'joined', channel: 3, may_talk: true });
  assert.equal((await j3).channel, 3);
});

test("a talk's refusal carries the server's code", async () => {
  const { voice, ws } = await online(makeServer(), { audio: fakeAudio() });
  const talk = voice.startTalk({ channel: 3 });
  await until(() => ws.texts().length === 1);
  ws.recv({ t: 'error', what: 'talk', error: 'voice is switched off', code: 'turned_off' });
  await assert.rejects(talk, (e) => e.code === 'turned_off' && e.what === 'talk');
});
