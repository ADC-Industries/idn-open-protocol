// The Voice client protocol's pure parts (docs/VOICE-CLIENT.md): the sound frame's bytes,
// the client's sound message, an Opus packet's length from its TOC byte, the talk start's
// number, the reconnect back-off and the WebSocket address for each way of signing in.
// Nothing here touches the network, a timer or the browser.

/** The server's sound frame header, bytes: kind, talker, channel, seq. */
export const HEADER = 13;
/** Sound frame kinds. */
export const KIND_TALK = 1;
export const KIND_REPLAY = 2;
export const KIND_IEM = 3;
/** An Opus packet a client sends is this long at most, bytes. */
export const MAX_PACKET = 4000;
/** Samples a millisecond at 48 kHz. */
export const SAMPLES_PER_MS = 48;

/**
 * One sound frame from the server, or null for one too short or of an unknown kind.
 * The packet is a view into the same bytes.
 * @param {ArrayBuffer | ArrayBufferView} data
 */
export function parseFrame(data) {
  const b = toBytes(data);
  if (b.length < HEADER || b[0] < 1 || b[0] > 3) return null;
  const dv = new DataView(b.buffer, b.byteOffset, b.byteLength);
  return {
    kind: b[0],
    talker: dv.getUint32(1, true),
    channel: dv.getUint32(5, true),
    seq: dv.getUint32(9, true),
    packet: b.subarray(HEADER),
  };
}

/**
 * A sound frame as the server writes it (for tests and tools).
 * @param {{kind: number, talker: number, channel: number, seq: number, packet: ArrayLike<number>}} f
 */
export function buildFrame(f) {
  const p = toBytes(f.packet);
  const b = new Uint8Array(HEADER + p.length);
  const dv = new DataView(b.buffer);
  b[0] = f.kind;
  dv.setUint32(1, f.talker >>> 0, true);
  dv.setUint32(5, f.channel >>> 0, true);
  dv.setUint32(9, f.seq >>> 0, true);
  b.set(p, HEADER);
  return b;
}

/**
 * The client's sound message: a `1`, then the Opus packet.
 * @param {ArrayLike<number> | ArrayBuffer} packet
 */
export function uplinkFrame(packet) {
  const p = toBytes(packet);
  if (p.length === 0 || p.length > MAX_PACKET) {
    throw new RangeError(`an Opus packet is 1 to ${MAX_PACKET} bytes`);
  }
  const b = new Uint8Array(1 + p.length);
  b[0] = 1;
  b.set(p, 1);
  return b;
}

function toBytes(data) {
  if (data instanceof Uint8Array) return data;
  if (data instanceof ArrayBuffer) return new Uint8Array(data);
  if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
  return Uint8Array.from(data);
}

// Frame lengths by TOC configuration (RFC 6716 §3.1), in units of 2.5 ms.
const SILK = [4, 8, 16, 24]; // 10, 20, 40, 60 ms
const HYBRID = [4, 8]; // 10, 20 ms
const CELT = [1, 2, 4, 8]; // 2.5, 5, 10, 20 ms

/**
 * An Opus packet's length in samples at 48 kHz, read from its TOC byte (and the frame
 * count byte for code 3), or null for a packet that isn't valid Opus framing.
 * @param {ArrayLike<number>} packet
 */
export function opusPacketSamples(packet) {
  if (!packet || packet.length < 1) return null;
  const toc = packet[0];
  const config = toc >> 3;
  const quarters = config < 12 ? SILK[config & 3] : config < 16 ? HYBRID[config & 1] : CELT[config & 3];
  const code = toc & 3;
  let frames;
  if (code === 0) frames = 1;
  else if (code === 1 || code === 2) frames = 2;
  else {
    if (packet.length < 2) return null;
    frames = packet[1] & 0x3f;
    if (frames === 0) return null;
  }
  const samples = frames * quarters * 120;
  // A packet is 120 ms at most.
  return samples > 120 * SAMPLES_PER_MS ? null : samples;
}

/** An Opus packet's length in microseconds, or null. */
export function opusPacketDurationUs(packet) {
  const s = opusPacketSamples(packet);
  return s === null ? null : (s * 1000) / SAMPLES_PER_MS;
}

/**
 * The next talk start's number: a u32, never 0, one more each start, wrapping past
 * 0xFFFFFFFF to 1.
 * @param {number} n the last one given (0: none yet)
 */
export function nextTalkNumber(n) {
  return n >= 0xffffffff || n < 0 || !Number.isInteger(n) ? 1 : n + 1;
}

/**
 * The timings and limits a server sends in `hello.link`: the value used until it does, and
 * the range one is kept within. (The server checks its own settings against the same.)
 */
export const LINK_SETTINGS = {
  ping_s: { default: 10, least: 2, most: 300 },
  idle_timeout_s: { default: 30, least: 20, most: 600 },
  link_connect_ms: { default: 3_000, least: 500, most: 30_000 },
  jitter_start_ms: { default: 200, least: 20, most: 5_000 },
  jitter_max_ms: { default: 2_000, least: 20, most: 20_000 },
  data_max_bytes: { default: 16_384, least: 1_024, most: 32_768 },
  data_piece_bytes: { default: 4_096, least: 1_024, most: 16_384 },
};

/** `hello.link` before the first `hello`. */
export function defaultLink() {
  return Object.fromEntries(Object.entries(LINK_SETTINGS).map(([name, s]) => [name, s.default]));
}

/** `link` with what the server sent, each value it gave within its range; one that is no number changes nothing. */
export function learnLink(link, given) {
  const now = { ...link, ...given };
  for (const [name, { least, most }] of Object.entries(LINK_SETTINGS)) {
    const v = given[name];
    now[name] = typeof v === 'number' && Number.isFinite(v) ? Math.min(most, Math.max(least, v)) : link[name];
  }
  return now;
}

/** A frame length of the server's: 10 or 20 ms (20 for any other). */
export function frameMsOf(v) {
  return v === 10 ? 10 : 20;
}

/** A `ping` is given this long for its answer at least, ms, whatever `link_connect_ms` says. */
const PING_WAIT_LEAST_MS = 2_000;
/** The least uplink a `ping` is given time for, bytes a second: one behind a held talk's burst waits for it to go out first. */
const UPLINK_FLOOR = 4_000;
/**
 * What a message costs the uplink beyond its payload, bytes: the WebSocket's framing, the
 * encryption's, and its part of the packets' own headers. (A voice packet is no larger than
 * that: with the payload alone counted, a link still sending was given half the time it
 * needed.)
 */
const OVERHEAD = 60;

/** The time `bytes` take at the least uplink, ms. */
const takes = (bytes) => (bytes * 1_000) / UPLINK_FLOOR;

/**
 * One connection's uplink: what was given to the socket, what of it the server is known to
 * have, and when the rest is out at the latest. (Live talk goes out as it is spoken: little
 * or nothing waits, so a link that dies under it is still noticed in seconds.) Times in ms.
 */
export class Uplink {
  constructor(now) {
    this._written = 0;
    this._outBy = now;
    /** The bytes up to the last `ping` answered, and when its answer came. */
    this._confirmed = 0;
    this._confirmedAt = now;
  }

  /** A message of `payload` bytes given to the socket. */
  wrote(payload, now) {
    const n = payload + OVERHEAD;
    this._written += n;
    this._outBy = Math.max(this._outBy, now) + takes(n);
  }

  /** A `ping` that goes `now`, behind all given so far. */
  ping(now) {
    return { at: now, bytes: this._written, outBy: Math.max(this._outBy, now) };
  }

  /** The answer to `ping` came: only what went after it is still on its way. */
  pong(ping, now) {
    this._confirmed = ping.bytes;
    this._confirmedAt = now;
    this._outBy = now + takes(this._written - ping.bytes);
  }

  /**
   * When all that went ahead of the unanswered `ping` is out at the latest: counted again
   * from the last answer that came after it went.
   */
  outBy(ping) {
    if (ping.at > this._confirmedAt) return ping.outBy;
    return this._confirmedAt + takes(Math.max(0, ping.bytes - this._confirmed));
  }
}

/**
 * When the oldest unanswered `ping` makes the link dead, ms: the wait after it went and what
 * was ahead of it had the time to go out (`Uplink.outBy`), or after anything last came.
 *
 * What comes from the server meanwhile shows only that the way down works: it puts the
 * time off, but never past three times the wait. (One frame heard after the ping switched
 * the rule off, and a page whose uplink had died stayed `online`.)
 * @param {{at: number, bytes: number, outBy: number}} ping `Uplink.ping`'s
 * @param {Uplink} uplink
 * @param {number} lastRecv when anything last came
 * @param {number} connectMs `link_connect_ms`
 */
export function deadAt(ping, uplink, lastRecv, connectMs) {
  const wait = Math.max(PING_WAIT_LEAST_MS, connectMs);
  const out = Math.max(ping.at, uplink.outBy(ping));
  return Math.min(Math.max(out, lastRecv) + wait, out + 3 * wait);
}

/** The longest wait between reconnect tries, ms. */
export const BACKOFF_MAX_MS = 10_000;
/**
 * Each wait is up to this much shorter, at random: the pages a site's server lost together
 * (a restart) don't all come back in the same instants.
 */
export const BACKOFF_RANDOM = 0.3;
/** A connection that lived this long dropping is tried again at once, ms. */
export const LIVED_MS = 5_000;

/**
 * How long to wait before a reconnect try, ms: at once after a connection that lived,
 * then 1, 2, 4, 8, 10, 10… s, each up to `BACKOFF_RANDOM` shorter.
 * @param {number} failures tries that failed in a row since the last good connection
 * @param {() => number} [random] numbers from 0 to 1 (tests)
 */
export function backoffMs(failures, random = Math.random) {
  if (failures <= 0) return 0;
  const plain = Math.min(BACKOFF_MAX_MS, 1000 * 2 ** Math.min(failures - 1, 10));
  return Math.round(plain * (1 - BACKOFF_RANDOM * random()));
}

/**
 * The talk command's target fields, or a TypeError for a target the server could not
 * read (exactly one of: `channel` a number, `user` a text, `all` true, `call` a number;
 * or `channel` and `user` together, one driver of a dispatch line).
 * @param {object} target
 */
export function talkTarget(target) {
  if (!target || typeof target !== 'object') throw new TypeError('a talk needs a target');
  const keys = ['channel', 'user', 'all', 'call'].filter((k) => target[k] !== undefined && target[k] !== null);
  const u32 = (x) => Number.isInteger(x) && x >= 0 && x <= 0xffffffff;
  if (keys.length === 2 && keys[0] === 'channel' && keys[1] === 'user') {
    const { channel, user } = target;
    if (u32(channel) && typeof user === 'string' && user.length > 0) return { channel, user };
    throw new TypeError("one driver of a dispatch line is { channel: a number, user: the driver's key }");
  }
  if (keys.length !== 1) {
    throw new TypeError('a talk target is exactly one of channel, user, all or call, or channel with user (a dispatch line)');
  }
  const k = keys[0];
  const v = target[k];
  if (k === 'channel' && u32(v)) return { channel: v };
  if (k === 'call' && Number.isInteger(v) && v >= 0) return { call: v };
  if (k === 'user' && typeof v === 'string' && v.length > 0) return { user: v };
  if (k === 'all' && v === true) return { all: true };
  throw new TypeError(`a talk target's ${k} is ${k === 'user' ? 'a text' : k === 'all' ? 'true' : 'a number'}`);
}

/**
 * The WebSocket address to dial for a way of signing in. `url` may be the WebSocket
 * address (`wss://…/voice/ws`) or the base (`https://…/voice`).
 * @param {string} url
 * @param {{credential?: unknown, guest?: string, cookie?: boolean}} signIn
 * @param {{allowPlain?: boolean}} [opts]
 */
export function socketUrl(url, signIn, opts = {}) {
  const u = new URL(url);
  if (u.protocol === 'https:') u.protocol = 'wss:';
  else if (u.protocol === 'http:') u.protocol = 'ws:';
  if (u.protocol !== 'wss:' && u.protocol !== 'ws:') throw new TypeError(`not a WebSocket address: ${url}`);
  if (!u.pathname.endsWith('/ws')) u.pathname = u.pathname.replace(/\/+$/, '') + '/ws';
  u.searchParams.delete('auth');
  u.searchParams.delete('guest');
  const mode = signInMode(signIn);
  if (mode === 'credential') {
    if (u.protocol === 'ws:' && !isLoopback(u.hostname) && !opts.allowPlain) {
      throw new Error('a credential is not sent over plain ws:// to another machine (use wss://, or allowPlain)');
    }
    u.searchParams.set('auth', 'first');
  } else if (mode === 'guest') {
    u.searchParams.set('guest', signIn.guest);
  }
  return u.toString();
}

/**
 * Which way of signing in: `credential`, `guest` or `cookie`; a TypeError for anything
 * else.
 */
export function signInMode(signIn) {
  if (!signIn || typeof signIn !== 'object') throw new TypeError('signIn is { credential }, { guest } or { cookie: true }');
  const modes = [];
  if (signIn.credential !== undefined) modes.push('credential');
  if (signIn.guest !== undefined) modes.push('guest');
  if (signIn.cookie !== undefined) modes.push('cookie');
  if (modes.length !== 1) throw new TypeError('signIn is exactly one of { credential }, { guest } or { cookie: true }');
  const m = modes[0];
  if (m === 'credential' && typeof signIn.credential !== 'string' && typeof signIn.credential !== 'function') {
    throw new TypeError('signIn.credential is a text or a function giving one');
  }
  if (m === 'credential' && typeof signIn.credential === 'string' && signIn.credential.length === 0) {
    throw new TypeError('signIn.credential is empty');
  }
  if (m === 'guest' && (typeof signIn.guest !== 'string' || signIn.guest.trim() === '')) {
    throw new TypeError('signIn.guest is a name');
  }
  if (m === 'cookie' && signIn.cookie !== true) throw new TypeError('signIn.cookie is true');
  return m;
}

/** Whether a host name is this machine. */
export function isLoopback(host) {
  const h = host.replace(/^\[|\]$/g, '').toLowerCase();
  return h === 'localhost' || h.endsWith('.localhost') || h === '::1' || /^127\.\d+\.\d+\.\d+$/.test(h);
}

/** A server text message as an object with a `t`, or null. */
export function parseMessage(text) {
  try {
    const m = JSON.parse(text);
    return m && typeof m === 'object' && typeof m.t === 'string' ? m : null;
  } catch {
    return null;
  }
}

/** `bye` reasons after which the client connects again; any other ends it. */
export const BYE_RECONNECT = new Set(['too far behind']);
/** `bye` reasons a fresh credential may cure (with a credential function, asked again). */
export const BYE_NEW_CREDENTIAL = new Set([
  'your sign-in token expired or was withdrawn',
  'your sign-in expired',
  'your sign-in was replaced',
]);
/** `talking` off reasons that cut a talk off rather than end it. */
export const TALK_INTERRUPTED = new Set(['link lost', 'no sound']);

/**
 * The site's sound settings from a `hello` or a site-wide `settings` message, and whether
 * a `settings` message is the site-wide shape (no `settings` object in it).
 */
export function isSiteSettings(m) {
  return m && m.t === 'settings' && (m.settings === undefined || m.settings === null);
}
