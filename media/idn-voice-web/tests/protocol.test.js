import assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  backoffMs,
  buildFrame,
  isSiteSettings,
  nextTalkNumber,
  opusPacketDurationUs,
  opusPacketSamples,
  parseFrame,
  signInMode,
  socketUrl,
  talkTarget,
  uplinkFrame,
} from '../src/protocol.js';

test('a sound frame reads as the server writes it', () => {
  // Written out by hand: kind 1, talker 17, channel 3, seq 0x01020304, packet 9 8 7.
  const bytes = new Uint8Array([1, 17, 0, 0, 0, 3, 0, 0, 0, 4, 3, 2, 1, 9, 8, 7]);
  const f = parseFrame(bytes.buffer);
  assert.equal(f.kind, 1);
  assert.equal(f.talker, 17);
  assert.equal(f.channel, 3);
  assert.equal(f.seq, 0x01020304);
  assert.deepEqual([...f.packet], [9, 8, 7]);
  assert.deepEqual(buildFrame({ kind: 1, talker: 17, channel: 3, seq: 0x01020304, packet: [9, 8, 7] }), bytes);
});

test('a frame round trips with large numbers and a view into a bigger buffer', () => {
  const f = { kind: 3, talker: 0xfffffffe, channel: 0x80000001, seq: 0xffffffff, packet: new Uint8Array([0xf8, 1, 2]) };
  const b = buildFrame(f);
  const big = new Uint8Array(b.length + 5);
  big.set(b, 5);
  const g = parseFrame(big.subarray(5));
  assert.deepEqual({ ...g, packet: [...g.packet] }, { ...f, packet: [...f.packet] });
  const replay = parseFrame(buildFrame({ kind: 2, talker: 0, channel: 9, seq: 0, packet: [1] }));
  assert.equal(replay.kind, 2);
  assert.equal(replay.talker, 0);
});

test('a frame too short or of an unknown kind is refused', () => {
  assert.equal(parseFrame(new Uint8Array(12)), null);
  const b = buildFrame({ kind: 1, talker: 1, channel: 1, seq: 1, packet: [1] });
  b[0] = 4;
  assert.equal(parseFrame(b), null);
  b[0] = 0;
  assert.equal(parseFrame(b), null);
  // A header with an empty packet is a frame (the decoder will refuse it).
  assert.notEqual(parseFrame(new Uint8Array([1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])), null);
});

test('the client sends a 1 and the packet', () => {
  assert.deepEqual([...uplinkFrame([5, 6])], [1, 5, 6]);
  assert.deepEqual([...uplinkFrame(new Uint8Array([7]).buffer)], [1, 7]);
  assert.throws(() => uplinkFrame([]), RangeError);
  assert.throws(() => uplinkFrame(new Uint8Array(4001)), RangeError);
  assert.equal(uplinkFrame(new Uint8Array(4000)).length, 4001);
});

test('an Opus packet is as long as its TOC byte says', () => {
  const ms = (toc, ...rest) => opusPacketSamples([toc, ...rest]) / 48;
  // CELT fullband: config 31 is 20 ms, 30 is 10 ms (code 0: one frame).
  assert.equal(ms(31 << 3), 20);
  assert.equal(ms(30 << 3), 10);
  // SILK wideband 20 ms (config 9) and 10 ms (config 8).
  assert.equal(ms(9 << 3), 20);
  assert.equal(ms(8 << 3), 10);
  // Hybrid fullband 10 ms (config 14) and 20 ms (config 15).
  assert.equal(ms(14 << 3), 10);
  assert.equal(ms(15 << 3), 20);
  // Code 1 and 2: two frames.
  assert.equal(ms((31 << 3) | 1), 40);
  assert.equal(ms((30 << 3) | 2), 20);
  // Code 3: the count in the next byte (here 3 frames of 20 ms, with padding flags set).
  assert.equal(ms((31 << 3) | 3, 0xc3), 60);
  assert.equal(ms((30 << 3) | 3, 2), 20);
  // CELT 2.5 ms is 120 samples.
  assert.equal(opusPacketSamples([16 << 3]), 120);
  assert.equal(opusPacketDurationUs([31 << 3]), 20000);
  assert.equal(opusPacketDurationUs([30 << 3]), 10000);
});

test('an Opus packet that is not valid framing has no length', () => {
  assert.equal(opusPacketSamples([]), null);
  assert.equal(opusPacketSamples([(31 << 3) | 3]), null); // no count byte
  assert.equal(opusPacketSamples([(31 << 3) | 3, 0]), null); // zero frames
  assert.equal(opusPacketSamples([(11 << 3) | 3, 3]), null); // 3 × 60 ms is past 120 ms
  assert.equal(opusPacketSamples([(11 << 3) | 3, 2]), 120 * 48);
});

test('the talk start number is nonzero, new each time, and wraps past 0 to 1', () => {
  assert.equal(nextTalkNumber(0), 1);
  assert.equal(nextTalkNumber(1), 2);
  assert.equal(nextTalkNumber(0xfffffffe), 0xffffffff);
  assert.equal(nextTalkNumber(0xffffffff), 1);
  let n = 0xfffffffd;
  const seen = [];
  for (let i = 0; i < 4; i++) seen.push((n = nextTalkNumber(n)));
  assert.deepEqual(seen, [0xfffffffe, 0xffffffff, 1, 2]);
});

test('reconnect back-off: at once, then 1, 2, 4, 8, 10, 10 s', () => {
  const waits = (random) => [0, 1, 2, 3, 4, 5, 6, 50].map((n) => backoffMs(n, random));
  assert.deepEqual(waits(() => 0), [0, 1000, 2000, 4000, 8000, 10000, 10000, 10000]);
  // Up to 30 % shorter, by the random number.
  assert.deepEqual(waits(() => 0.5), [0, 850, 1700, 3400, 6800, 8500, 8500, 8500]);
  assert.deepEqual(waits(() => 1), [0, 700, 1400, 2800, 5600, 7000, 7000, 7000]);
  for (let i = 0; i < 50; i++) {
    const ms = backoffMs(1);
    assert.ok(ms >= 700 && ms <= 1000, `${ms}`);
  }
});

test('a talk target is exactly one the server can read', () => {
  assert.deepEqual(talkTarget({ channel: 3 }), { channel: 3 });
  assert.deepEqual(talkTarget({ user: 'driver:D1042' }), { user: 'driver:D1042' });
  assert.deepEqual(talkTarget({ all: true }), { all: true });
  assert.deepEqual(talkTarget({ call: 12 }), { call: 12 });
  assert.deepEqual(talkTarget({ channel: 3, user: null }), { channel: 3 });
  // One driver of a dispatch line: never made the whole channel by a user it can't read.
  assert.deepEqual(talkTarget({ channel: 3, user: 'driver:D1042' }), { channel: 3, user: 'driver:D1042' });
  for (const bad of [{}, { channel: '3' }, { channel: 3, user: '' }, { channel: 3, user: 7 }, { channel: 3, all: true }, { user: 'x', call: 1 }, { all: 1 }, { user: '' }, { call: 1.5 }, { channel: -1 }, null]) {
    assert.throws(() => talkTarget(bad), TypeError, JSON.stringify(bad));
  }
});

test('the WebSocket address for each way of signing in', () => {
  assert.equal(socketUrl('wss://voice.example.com/voice/ws', { credential: 'idnp1.a.b' }), 'wss://voice.example.com/voice/ws?auth=first');
  assert.equal(socketUrl('https://voice.example.com/voice', { credential: () => 'x' }), 'wss://voice.example.com/voice/ws?auth=first');
  assert.equal(socketUrl('https://voice.example.com/voice/', { guest: 'Guest A' }), 'wss://voice.example.com/voice/ws?guest=Guest+A');
  assert.equal(socketUrl('wss://h:29203/voice/ws', { cookie: true }), 'wss://h:29203/voice/ws');
  // Never a credential in the address itself.
  assert.ok(!socketUrl('wss://h/voice/ws', { credential: 'idnp1.secret.x' }).includes('secret'));
  // No credential over plain ws:// to another machine, unless allowed; loopback is fine.
  assert.throws(() => socketUrl('ws://192.168.1.5:8080/voice/ws', { credential: 'x' }), /plain/);
  assert.equal(socketUrl('ws://192.168.1.5:8080/voice/ws', { credential: 'x' }, { allowPlain: true }), 'ws://192.168.1.5:8080/voice/ws?auth=first');
  assert.equal(socketUrl('ws://127.0.0.1:8080/voice/ws', { credential: 'x' }), 'ws://127.0.0.1:8080/voice/ws?auth=first');
  assert.equal(socketUrl('http://192.168.1.5:8080/voice', { guest: 'g' }), 'ws://192.168.1.5:8080/voice/ws?guest=g');
  assert.throws(() => socketUrl('ftp://x/voice', { cookie: true }), TypeError);
});

test('sign-in options are exactly one mode', () => {
  assert.equal(signInMode({ credential: 'x' }), 'credential');
  assert.equal(signInMode({ guest: 'g' }), 'guest');
  assert.equal(signInMode({ cookie: true }), 'cookie');
  for (const bad of [{}, { credential: 'x', guest: 'g' }, { credential: 5 }, { credential: '' }, { guest: ' ' }, { cookie: false }, null]) {
    assert.throws(() => signInMode(bad), TypeError);
  }
});

test('the two shapes of settings are told apart', () => {
  assert.equal(isSiteSettings({ t: 'settings', settings: { instant_from: 'anyone' } }), false);
  assert.equal(isSiteSettings({ t: 'settings', latency: 'low', frame_ms: 10, link: {} }), true);
});
