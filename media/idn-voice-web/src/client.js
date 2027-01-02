// The Voice client: the control WebSocket (docs/VOICE-CLIENT.md §4), signing in, the
// keep-alive from `hello.link`, reconnecting with back-off, joining the channels again
// on the new session, the commands kept until confirmed, waking after a sleep, and the
// talk (its number, the server's `talking` before any sound, sound held through a drop).
// The sound itself is the audio backend's (src/audio.js in a browser), made only once the
// server said that voice is on; without one the control side works alone.

import {
  DATA_ACKS_EACH,
  DATA_TIMEOUT_MS,
  PieceJoiner,
  PushesHad,
  cutPieces,
  nextTask,
  utf8Length,
  validId,
  validPayload,
  validTopic,
} from './appdata.js';
import { createBrowserAudio, detectCapabilities } from './audio.js';
import { VoiceError } from './error.js';
import { Emitter } from './events.js';
import { Outbox } from './outbox.js';
import {
  BYE_NEW_CREDENTIAL,
  BYE_RECONNECT,
  LIVED_MS,
  TALK_INTERRUPTED,
  Uplink,
  backoffMs,
  deadAt,
  defaultLink,
  frameMsOf,
  isSiteSettings,
  learnLink,
  nextTalkNumber,
  parseFrame,
  parseMessage,
  signInMode,
  socketUrl,
  talkTarget,
  uplinkFrame,
} from './protocol.js';
import { watchWake } from './wake.js';

export { VoiceError };

const OPEN = 1;
/** How often a dead link is looked for, ms. */
const WATCH_MS = 500;
/** While sound goes out, a `ping` this often: its pong confirms what was sent before it, ms. */
const CONFIRM_MS = 1000;
/** Woken, a connection that answers no ping within this is given up, ms. */
const WAKE_PONG_MS = 3000;
/** The socket still has more than a piece to send: the next piece looks again after this, ms. */
const DATA_BACKED_UP_MS = 5;
/**
 * How often a channel's joining again on a new session is tried once more where the server
 * refused it only for now (rejoinDelayMs); then it is forgotten.
 */
export const REJOIN_TRIES = 4;
/**
 * The least wait before the first of these tries, ms, by the refusal's code: the server too
 * busy to check the password, and too many tries from this address or a full channel (the
 * tries are counted over a minute). Each next wait is twice as long.
 */
const REJOIN_FIRST_MS = new Map([['busy', 1000], ['too_many', 30_000]]);

/**
 * How long to wait before joining a channel again whose joining again was refused with
 * `code`, for the `refused`th time (from 1), ms: up to twice the least, so pages that all
 * came back at once don't try at once again. Null: not tried again.
 */
export function rejoinDelayMs(refused, code, random = Math.random) {
  const first = REJOIN_FIRST_MS.get(code);
  if (first === undefined || refused > REJOIN_TRIES) return null;
  return Math.round(first * 2 ** (refused - 1) * (1 + random()));
}

function sameTo(a, b) {
  if (!a || !b) return false;
  return (a.channel ?? null) === (b.channel ?? null) && (a.user ?? null) === (b.user ?? null);
}

export class VoiceClient extends Emitter {
  /**
   * @param {import('../index').VoiceClientOptions} opts
   */
  constructor(opts) {
    super();
    if (!opts || typeof opts.url !== 'string') throw new TypeError('VoiceClient needs { url }');
    this.options = {
      signIn: { cookie: true },
      listen: true,
      allowPlain: false,
      reconnect: true,
      reconnectDelay: backoffMs,
      connectTimeoutMs: 10_000,
      holdMicS: 30,
      ...opts,
    };
    this._mode = signInMode(this.options.signIn);
    // Checked now, so a bad address or a plain one with a credential fails at once.
    this._url = socketUrl(this.options.url, this.options.signIn, { allowPlain: this.options.allowPlain });
    this._WS = this.options.WebSocket ?? globalThis.WebSocket;
    if (typeof this._WS !== 'function') throw new TypeError('no WebSocket: pass options.WebSocket');
    this._now = this.options.now ?? (() => Date.now());
    /** The sound, only while the server says voice is on (_voiceOn); null: control only. */
    this.audio = null;
    this._audioState = 'unavailable';
    /** The application's own backend, once attached: its last state. */
    this._givenState = null;
    this._volumes = new Map();
    this._muted = null;
    /** What is on for this person, `{voice, messaging, data}`; null until the first `hello`. */
    this.features = null;

    /** connecting | online | reconnecting | closed */
    this.state = 'closed';
    this.me = null;
    this.sid = null;
    this.channels = [];
    /** @type {Map<number, {may_talk: boolean}>} */
    this.joined = new Map();
    this.users = [];
    this.presence = null;
    this.link = defaultLink();
    this.latency = 'standard';
    this.frameMs = 20;
    this.instantFrom = null;
    this.instantFixed = false;
    this.talkDefault = null;
    /** @type {Map<number, object[]>} */
    this.talkers = new Map();
    /** @type {Map<number, string[]>} */
    this.members = new Map();
    /** Each dispatch line's driver who talked last (lastDriver()). */
    this._lastDriver = new Map();
    this.capabilities = { talk: false, listen: false };

    this._outbox = new Outbox({
      holdCmdMs: (opts.holdCmdS ?? 30) * 1000,
      holdMessageMs: (opts.holdMessageS ?? 600) * 1000,
      holdSosMs: (opts.holdSosS ?? 3600) * 1000,
      max: opts.holdCmds ?? 100,
    });
    /** Channels joined, to join again on a new session: id → password. */
    this._remembered = new Map();
    /**
     * Those being joined again on this session, until in or given up: id → {refused, timer}
     * (how often refused for now; the timer while it waits for its next try).
     */
    this._rejoining = new Map();
    this._ref = 0; // the last command's `ref`
    /** App data requests waiting for their answer: id → {resolve, reject, timer}. */
    this._dataWaiting = new Map();
    // The last id the library made. (From a random one below 2^52, so a page loaded again, or
    // another tab, doesn't use the ids of requests the program has had.)
    this._dataId = Math.floor(Math.random() * 2 ** 52);
    /** App data not yet sent, in order: {id, text, waiting}; and whether one is going in pieces. */
    this._dataQueue = [];
    this._dataSending = false;
    /** The pushes had, so one that comes again (its acknowledgement lost) is told once. */
    this._pushes = new PushesHad();
    this._stopWake = null;
    this._conn = null; // the current try: {id, ws, hello, openedAt, helloAt}
    this._connSeq = 0;
    this._failures = 0;
    this._first = null; // the first connect()'s {resolve, reject}
    this._closed = false; // close() was called
    this._final = null; // why the session ended for good
    this._timers = new Set();
    this._pingTimer = null;
    this._watchTimer = null;
    this._confirmTimer = null; // the ping that confirms the sound sent
    this._retryTimer = null;
    this._holdTimer = null; // the earliest hold among the commands not sent
    this._pingsSent = 0;
    this._pongs = 0;
    /** Each `ping` not yet answered, oldest first: Uplink.ping's (deadAt). */
    this._pingAt = [];
    this._lastRecv = 0;
    this._n = 0;
    this._talk = null;
    this._drainTimer = null;
    this.stats = { micDropped: 0, soundDropped: 0, commandsDropped: 0 };
  }

  // ------------------------------------------------------------------ connecting

  /**
   * Connects and signs in; resolves with the first `hello`. Rejects if the first try
   * fails (the server refused the sign-in, or couldn't be reached). Once online, a drop
   * is followed by reconnecting until `close()`.
   */
  connect() {
    if (this._closed) return Promise.reject(new VoiceError('this client was closed', 'closed'));
    if (this.state !== 'closed') return Promise.reject(new VoiceError('already connecting or connected', 'busy'));
    this._final = null;
    this._failures = 0;
    const p = new Promise((resolve, reject) => {
      this._first = { resolve, reject };
    });
    this._setState('connecting');
    if (!this._stopWake && this.options.wake !== false) this._stopWake = watchWake(() => this._woke(), this.options.wakeTargets);
    this._open();
    // Known by the time connect() resolves.
    return p.then(async (h) => {
      await this.checkCapabilities();
      return h;
    });
  }

  /**
   * What this browser can do: `{talk, listen}`. Neither while voice is switched off. Makes
   * no sound graph and asks for nothing.
   */
  async checkCapabilities() {
    let c = null;
    if (!this.features || this.features.voice) {
      const given = this.audio ?? this.options.audio;
      try {
        if (given === undefined) c = await detectCapabilities();
        else if (given && typeof given.capabilities === 'function') c = await given.capabilities();
      } catch {
        c = null;
      }
    }
    // (Switched off while the browser was asked.)
    if (!c || (this.features && !this.features.voice)) c = { talk: false, listen: false };
    this.capabilities = { talk: !!c.talk, listen: !!c.listen };
    return this.capabilities;
  }

  _setState(state, detail = {}) {
    this.state = state;
    if (state === 'closed' && this._stopWake) {
      this._stopWake();
      this._stopWake = null;
    }
    this.emit('state', state, detail);
  }

  _timeout(fn, ms) {
    const t = setTimeout(() => {
      this._timers.delete(t);
      fn();
    }, ms);
    this._timers.add(t);
    return t;
  }

  _clear(t) {
    if (t) {
      clearTimeout(t);
      this._timers.delete(t);
    }
  }

  _open() {
    this._retryTimer = null;
    if (this._closed) return;
    const conn = { id: ++this._connSeq, ws: null, hello: false, openedAt: 0, helloAt: 0, ended: false, waking: false, atOnce: false };
    // What is given to the socket, and what of it is confirmed.
    conn.uplink = new Uplink(this._now());
    // App data's pieces are counted and joined per connection.
    conn.dataN = 0;
    conn.parts = new PieceJoiner();
    // The pushes had and not yet acknowledged.
    conn.acks = [];
    // The numbers of the talk starts sent and not yet answered, oldest first.
    conn.talkStarts = [];
    this._conn = conn;
    let ws;
    try {
      ws = new this._WS(this._address());
    } catch (e) {
      this._dropped(conn, `cannot connect: ${e.message}`);
      return;
    }
    conn.ws = ws;
    ws.binaryType = 'arraybuffer';
    conn.timer = this._timeout(() => {
      if (!conn.hello) this._drop(conn, 'no answer from the server');
    }, this.options.connectTimeoutMs);
    ws.onopen = () => this._opened(conn);
    ws.onmessage = (e) => this._received(conn, e.data);
    ws.onerror = () => {};
    ws.onclose = (e) => this._dropped(conn, e && e.reason ? e.reason : 'the connection closed');
  }

  /** What is told of app data at a connection: that pushes are acknowledged, and the stream had. */
  _dataTold() {
    const from = this._pushes.from;
    return from === null ? { data_ack: 1 } : { data_ack: 1, data_from: from };
  }

  /** The address to dial. (With a credential the first message tells of app data; a guest has none.) */
  _address() {
    if (this._mode !== 'cookie') return this._url;
    const u = new URL(this._url);
    for (const [k, v] of Object.entries(this._dataTold())) u.searchParams.set(k, v);
    return u.toString();
  }

  async _opened(conn) {
    if (conn !== this._conn) return;
    conn.openedAt = this._now();
    this._lastRecv = conn.openedAt;
    if (this._mode !== 'credential') return;
    // The first message signs in; nothing else goes before `hello`.
    let credential;
    try {
      const c = this.options.signIn.credential;
      credential = typeof c === 'function' ? await c() : c;
    } catch (e) {
      this._noCredential(conn, `no credential: ${e && e.message ? e.message : e}`);
      return;
    }
    if (conn !== this._conn || conn.ended) return;
    if (typeof credential !== 'string' || credential.length === 0) {
      this._noCredential(conn, 'no credential');
      return;
    }
    this._sendText(conn, { t: 'auth', credential, ...this._dataTold() });
  }

  /**
   * The application gave no credential. At the first try connect() rejects. After that it is
   * a failed try as any other, asked again after the wait: the application's own server may
   * be starting again too. (One failed fetch ended the client for good.)
   */
  _noCredential(conn, why) {
    if (conn !== this._conn || conn.ended) return;
    if (this._first) this._final = { why, code: 'credential' };
    this._drop(conn, why);
  }

  _sendText(conn, m) {
    if (!conn || conn.ended || !conn.ws || conn.ws.readyState !== OPEN) return false;
    return this._give(conn, JSON.stringify(m));
  }

  /** `data` given to the socket, its bytes counted. Whether it took it. */
  _give(conn, data) {
    try {
      conn.ws.send(data);
    } catch {
      return false;
    }
    // (What the system took is no longer in `bufferedAmount`, sent or not: counted here.)
    conn.uplink.wrote(typeof data === 'string' ? utf8Length(data) : data.byteLength, this._now());
    return true;
  }

  _sendBinary(conn, bytes) {
    if (!conn || conn.ended || !conn.hello || !conn.ws || conn.ws.readyState !== OPEN) return false;
    return this._give(conn, bytes);
  }

  /** Ends a try or a session from this side (a dead link, a timeout). */
  _drop(conn, why) {
    if (conn.ended) return;
    try {
      conn.ws && conn.ws.close(1000);
    } catch {
      /* closed */
    }
    this._dropped(conn, why);
  }

  _dropped(conn, why) {
    if (conn.ended) return;
    conn.ended = true;
    this._clear(conn.timer);
    if (conn !== this._conn) return;
    this._conn = null;
    this._stopKeepAlive();
    const wasOnline = conn.hello;
    const tooMany = this._outbox.dropped();
    // App data is never sent again.
    this._failData(new VoiceError('the link was lost before an answer', 'machine_offline', { what: 'data' }));
    this._pingsSent = 0;
    this._pongs = 0;
    this._pingAt = [];
    this.talkers.clear();
    this.members.clear();
    this._lastDriver.clear();
    for (const id of [...this._rejoining.keys()]) this._rejoinOver(id);
    if (this._talk) this._talkLinkLost();
    for (const e of tooMany) this._tooMany(e);
    if (this._closed) return;
    if (this._first) {
      // The first try failed: connect() rejects; nothing more is tried.
      const f = this._first;
      this._first = null;
      const fin = this._final;
      this._setState('closed', { why: fin ? fin.why : why });
      this._failAll(new VoiceError(fin ? fin.why : why, fin ? fin.code : 'unreachable'));
      f.reject(new VoiceError(fin ? fin.why : why, fin ? fin.code : 'unreachable'));
      return;
    }
    if (this._final || !this.options.reconnect) {
      const w = this._final ? this._final.why : why;
      this._setState('closed', { why: w });
      this._failAll(new VoiceError(w, this._final ? this._final.code : 'closed'));
      return;
    }
    const lived = wasOnline && this._now() - conn.helloAt >= LIVED_MS;
    this._failures = lived || conn.atOnce ? 0 : this._failures + 1;
    const delayMs = Math.max(0, this.options.reconnectDelay(this._failures));
    this._setState('reconnecting', { why, attempt: this._failures, delayMs });
    this._retryTimer = this._timeout(() => this._open(), delayMs);
    this._armHolds();
  }

  _failAll(err) {
    this._outbox.clear(err);
    this._failData(err);
    if (this._talk) this._endTalk('closed', err);
    this._stopDrain();
  }

  // ------------------------------------------------------------------ keep-alive

  _startKeepAlive() {
    this._stopKeepAlive();
    const every = this.link.ping_s * 1000;
    const tick = () => {
      this._pingTimer = this._timeout(tick, every);
      this._ping();
    };
    this._pingTimer = this._timeout(tick, every);
    this._watch();
  }

  _stopKeepAlive() {
    this._clear(this._pingTimer);
    this._clear(this._watchTimer);
    this._clear(this._confirmTimer);
    this._pingTimer = null;
    this._watchTimer = null;
    this._confirmTimer = null;
  }

  _ping() {
    const conn = this._conn;
    if (!conn || !conn.hello) return;
    const ping = conn.uplink.ping(this._now());
    if (this._sendText(conn, { t: 'ping' })) {
      this._pingsSent++;
      this._pingAt.push(ping);
    }
  }

  /** Sound was sent: a ping goes within CONFIRM_MS, to confirm it. */
  _confirmSoon() {
    if (this._confirmTimer) return;
    this._confirmTimer = this._timeout(() => {
      this._confirmTimer = null;
      this._ping();
    }, CONFIRM_MS);
  }

  /**
   * The link is dead when the oldest ping is unanswered for too long (deadAt), or nothing at
   * all came for idle_timeout_s.
   */
  _watch() {
    const conn = this._conn;
    const check = () => {
      this._watchTimer = null;
      if (conn !== this._conn || !conn.hello) return;
      const now = this._now();
      const oldest = this._pingAt[0];
      if (oldest !== undefined && now >= deadAt(oldest, conn.uplink, this._lastRecv, this.link.link_connect_ms)) {
        this._drop(conn, 'no answer to a ping');
        return;
      }
      if (now - this._lastRecv >= this.link.idle_timeout_s * 1000) {
        this._drop(conn, 'nothing from the server');
        return;
      }
      this._watchTimer = this._timeout(check, WATCH_MS);
    };
    this._watchTimer = this._timeout(check, WATCH_MS);
  }

  /**
   * The page may have slept: the link is asked at once, and one that doesn't answer is
   * replaced without waiting for the usual time. A wait before the next try ends now.
   */
  _woke() {
    const conn = this._conn;
    if (this._retryTimer) {
      this._clear(this._retryTimer);
      this._failures = 0;
      this._open();
      return;
    }
    if (!conn || !conn.hello || conn.waking) return;
    const giveUp = () => {
      conn.atOnce = true;
      this._drop(conn, 'no answer after waking');
    };
    const k = this._pingsSent + 1;
    this._ping();
    if (this._pingsSent < k) {
      giveUp();
      return;
    }
    // Only this ping's pong counts: what came before the sleep may be delivered now.
    conn.waking = true;
    this._timeout(() => {
      conn.waking = false;
      if (conn === this._conn && this._pongs < k) giveUp();
    }, this.options.wakePongMs ?? WAKE_PONG_MS);
  }

  // ------------------------------------------------------------------ receiving

  _received(conn, data) {
    if (conn !== this._conn || conn.ended) return;
    this._lastRecv = this._now();
    if (typeof data !== 'string') {
      if (conn.hello) this._sound(data);
      return;
    }
    const m = parseMessage(data);
    if (!m) return;
    if (!conn.hello) {
      if (m.t === 'hello') this._hello(conn, m);
      else if (m.t === 'error') {
        // The sign-in refused: final, but for a fault of the server's own (its store), which
        // passes.
        const why = m.error || 'sign-in refused';
        if (m.code !== 'internal') this._final = { why, code: m.what === 'auth' ? 'auth' : 'refused' };
        this.emit('error', m);
        this._drop(conn, why);
      } else if (m.t === 'bye') {
        this._bye(conn, m);
      }
      return;
    }
    this._message(conn, m);
  }

  _sound(data) {
    if (!this.options.listen || !this.audio) return;
    const f = parseFrame(data);
    if (!f) return;
    try {
      this.audio.receive(f);
    } catch (e) {
      this.stats.soundDropped++;
      this.emit('audio_error', e);
    }
  }

  _hello(conn, m) {
    const fresh = !conn.hello;
    conn.hello = true;
    this._pushes.stream(m.data_from, fresh);
    this._clear(conn.timer);
    this.me = m.me ?? null;
    this.sid = m.sid ?? null;
    this.channels = Array.isArray(m.channels) ? m.channels : [];
    this.joined = new Map((Array.isArray(m.joined) ? m.joined : []).map((j) => [j.channel, { may_talk: !!j.may_talk }]));
    this.users = Array.isArray(m.users) ? m.users : [];
    if (m.settings && m.settings.instant_from !== undefined) {
      this.instantFrom = m.settings.instant_from;
      this.instantFixed = !!m.settings.instant_fixed;
    }
    if (m.latency) this.latency = m.latency;
    if (m.frame_ms) this.frameMs = frameMsOf(m.frame_ms);
    if (m.link && typeof m.link === 'object') this.link = this._learnLink(defaultLink(), m.link);
    this.talkDefault = this.me && this.me.talk_default !== undefined && this.me.talk_default !== null ? this.me.talk_default : null;
    const switched = this._setFeatures(m.features);
    this._pushLimits();
    const tell = () => {
      this.emit('hello', m);
      if (switched) this.emit('features', { ...this.features });
    };
    if (!fresh) {
      // A second hello on the same session replaces what the client knew of itself.
      const keep = new Map();
      for (const id of this.joined.keys()) keep.set(id, this._remembered.get(id));
      for (const id of [...this._rejoining.keys()]) {
        if (this.joined.has(id) || !this.channels.some((c) => c.id === id)) this._rejoinOver(id);
        else keep.set(id, this._remembered.get(id));
      }
      this._remembered = keep;
      tell();
      if (switched) this._tellCapabilities();
      return;
    }
    conn.helloAt = this._now();
    this._startKeepAlive();
    const first = this._first;
    this._first = null;
    this._setState('online');
    tell();
    if (switched && !first) this._tellCapabilities();
    if (first) first.resolve(m);
    // A new session holds no channels of the old one: join them again before anything.
    const ids = new Set(this.channels.map((c) => c.id));
    const again = [];
    const joins = [];
    for (const [id, password] of this._remembered) {
      if (!ids.has(id)) {
        this._remembered.delete(id);
        continue;
      }
      if (this.joined.has(id)) continue;
      again.push(id);
      this._rejoining.set(id, { refused: 0, timer: null });
      joins.push(this._addRejoin(id, password));
    }
    // Those the server put this session in are remembered too.
    for (const id of this.joined.keys()) if (!this._remembered.has(id)) this._remembered.set(id, undefined);
    // Ahead of commands still waiting: they may need the channel.
    this._outbox.entries = [...joins, ...this._outbox.entries.filter((e) => !joins.includes(e))];
    if (again.length) this.emit('rejoin', { channels: again });
    this._flush();
    if (this._talk) this._talkResume();
  }

  /** The library's own join of a channel remembered, put in the outbox. */
  _addRejoin(id, password) {
    const msg = { t: 'join', channel: id, ref: ++this._ref };
    if (password) msg.password = password;
    // (A join is not counted among the commands waiting: none goes for it.)
    const { entry } = this._outbox.add(msg, this._now(), (x) => x.t === 'joined' && x.channel === id);
    entry.rejoin = true;
    return entry;
  }

  /** Channel `id` is in, left or given up: it isn't tried again. */
  _rejoinOver(id) {
    const r = this._rejoining.get(id);
    if (!r) return;
    this._clear(r.timer);
    this._rejoining.delete(id);
  }

  /** How long before the next try (rejoinDelayMs). */
  _rejoinPause(refused, code) {
    return rejoinDelayMs(refused, code);
  }

  /**
   * The join `e` was refused. It changes nothing of a channel the session is in. A channel
   * being joined again and refused only for now is tried again after a wait; one refused
   * for good is forgotten. (Every page of a site coming back at once, some were refused as
   * busy and stayed out of their channel for good.)
   */
  _joinRefused(conn, e, code) {
    const id = e.msg.channel;
    if (this.joined.has(id)) return;
    const r = this._rejoining.get(id);
    if (r && !e.rejoin) return; // the application's own join: the other goes on
    if (r) {
      if (r.timer) return; // waits already
      const ms = this._rejoinPause(++r.refused, code);
      if (ms !== null) {
        r.timer = this._timeout(() => {
          r.timer = null;
          if (conn !== this._conn || !conn.hello) return;
          this._addRejoin(id, this._remembered.get(id));
          this._flush();
        }, ms);
        return;
      }
      this._rejoinOver(id);
    }
    this._remembered.delete(id);
  }

  /** What is on for this person. Returns whether it changed. */
  _setFeatures(f) {
    // (A `hello` that doesn't say: all are on.)
    const now = { voice: !f || f.voice !== false, messaging: !f || f.messaging !== false, data: !f || f.data !== false };
    const before = this.features;
    this.features = now;
    if (now.voice) this._voiceOn();
    else this._voiceOff();
    return !before || before.voice !== now.voice || before.messaging !== now.messaging || before.data !== now.data;
  }

  /** What the browser can do, told again once a switch changed it. */
  _tellCapabilities() {
    this.checkCapabilities().then((c) => {
      if (!this._closed) this.emit('capabilities', c);
    });
  }

  /** Voice is on: the sound is made, unless the application wants none. */
  _voiceOn() {
    if (this.audio) return;
    const own = this.options.audio === undefined;
    const audio = own ? createBrowserAudio(this.options.audioOptions) : this.options.audio;
    if (!audio) return;
    this.audio = audio;
    if (own || this._givenState === null) {
      if (!own) this._givenState = 'locked';
      if (typeof audio.attach === 'function') {
        audio.attach({
          state: (s) => {
            if (!own) this._givenState = s;
            if (this.audio === audio) this._setAudioState(s);
          },
          error: (e) => this.audio === audio && this.emit('audio_error', e),
          stats: (s) => this.audio === audio && this.emit('stats', s),
        });
      }
    }
    for (const [channel, value] of this._volumes) if (audio.setVolume) audio.setVolume(channel, value);
    if (this._muted !== null && audio.setMuted) audio.setMuted(this._muted);
    this._setAudioState(own ? 'locked' : this._givenState);
  }

  /** Voice is off: the talk ends, the microphone and the sound are let go. */
  _voiceOff() {
    if (this._talk) this._endTalk('voice switched off', new VoiceError('voice is switched off', 'turned_off'));
    const audio = this.audio;
    this.audio = null;
    if (audio) this._letAudioGo(audio);
    this._setAudioState('unavailable');
  }

  /** The library's own is closed (a new one is made when needed); the application's rests. */
  _letAudioGo(audio) {
    if (this.options.audio === undefined) audio.close();
    else if (audio.stopMic) audio.stopMic();
  }

  _setAudioState(s) {
    if (this._audioState === s) return;
    this._audioState = s;
    this.emit('audio', s);
  }

  _message(conn, m) {
    switch (m.t) {
      case 'hello':
        this._hello(conn, m);
        return;
      case 'pong':
        this._pongs++;
        if (this._pingAt.length) conn.uplink.pong(this._pingAt.shift(), this._now());
        this._outbox.pong(this._pongs);
        if (this._talk) this._soundConfirmed(this._talk);
        break;
      case 'features':
        if (this._setFeatures(m)) {
          this._pushLimits();
          this.emit('features', { ...this.features });
          this._tellCapabilities();
        }
        return;
      case 'channels':
        this.channels = Array.isArray(m.channels) ? m.channels : [];
        if (m.talk_default !== undefined) this.talkDefault = m.talk_default;
        {
          const ids = new Set(this.channels.map((c) => c.id));
          for (const id of [...this._remembered.keys()]) if (!ids.has(id)) this._remembered.delete(id);
          for (const id of [...this._rejoining.keys()]) if (!ids.has(id)) this._rejoinOver(id);
        }
        this._pushLimits();
        break;
      case 'joined': {
        this.joined.set(m.channel, { may_talk: !!m.may_talk });
        // Remembered, to join again on a new session, with the password of the join this
        // answers: the oldest sent of the channel (the server answers in order). A channel
        // the server joined the session to of its own keeps what was known.
        const asked = this._outbox.entries.find((e) => e.conn !== null && e.msg.t === 'join' && e.msg.channel === m.channel);
        this._remembered.set(m.channel, asked ? asked.msg.password : this._remembered.get(m.channel));
        this._rejoinOver(m.channel);
        break;
      }
      case 'left':
        this.joined.delete(m.channel);
        this._remembered.delete(m.channel);
        this._rejoinOver(m.channel);
        this.talkers.delete(m.channel);
        this.members.delete(m.channel);
        this._lastDriver.delete(m.channel);
        break;
      case 'rejoined':
        for (const id of m.channels || []) if (!this.joined.has(id)) this.joined.set(id, { may_talk: true });
        break;
      case 'members':
        this.members.set(m.channel, m.members || []);
        break;
      case 'talkers':
        this._noteDriver(m.channel, this.talkers.get(m.channel) || [], m.talkers || []);
        this.talkers.set(m.channel, m.talkers || []);
        break;
      case 'presence':
        this.presence = m;
        if (Array.isArray(m.users)) this.users = m.users;
        break;
      case 'settings':
        if (isSiteSettings(m)) {
          if (m.latency) this.latency = m.latency;
          if (m.frame_ms) this.frameMs = frameMsOf(m.frame_ms);
          if (m.link && typeof m.link === 'object') {
            this.link = this._learnLink(this.link, m.link);
            this._startKeepAlive();
          }
          this._pushLimits();
        } else if (m.settings && m.settings.instant_from !== undefined) {
          this.instantFrom = m.settings.instant_from;
          this.instantFixed = !!m.settings.instant_fixed;
        }
        break;
      case 'link':
        if (m.link && typeof m.link === 'object') {
          this.link = this._learnLink(this.link, m.link);
          this._startKeepAlive();
          this._pushLimits();
        }
        break;
      case 'talking':
        this._talking(m);
        break;
      case 'busy':
        this._talkRefused('busy', `busy: ${m.by ?? 'someone'} has the floor`, m);
        break;
      case 'replay_end':
        if (this.audio && this.audio.replayEnded) this.audio.replayEnded();
        break;
      case 'data':
        this._dataPushed(conn, m);
        return;
      case 'data_answer':
        this._dataAnswered(m);
        return;
      case 'data_part': {
        const text = conn.parts.add(m);
        const whole = text === null ? null : parseMessage(text);
        // Only app data comes in pieces.
        if (whole && (whole.t === 'data' || whole.t === 'data_answer')) this._message(conn, whole);
        return;
      }
      case 'error':
        if (m.what === 'data') {
          // Its `ref` is the request's id, not a command's.
          const w = this._takeData(m.ref);
          if (w) w.reject(new VoiceError(m.error, m.code || 'refused', { what: 'data', error: m.error }));
        } else if (m.what === 'talk') {
          this._talkRefused('refused', m.error, m, m.code);
        } else {
          const e = this._outbox.refuse(m);
          // (A second join of a channel, refused, lost it at the next reconnect.)
          if (e && e.msg.t === 'join') this._joinRefused(conn, e, m.code);
        }
        break;
      case 'bye':
        this._bye(conn, m); // (emits it)
        return;
      default:
        break;
    }
    this._outbox.answer(m);
    this.emit(m.t, m);
  }

  _bye(conn, m) {
    const why = m.why || 'the server ended the session';
    this.emit('bye', m);
    const fresh = typeof this.options.signIn.credential === 'function' && BYE_NEW_CREDENTIAL.has(why);
    if (!BYE_RECONNECT.has(why) && !fresh) this._final = { why, code: 'bye' };
    this._drop(conn, why);
  }

  /** `link` with what the server sent (learnLink); in tests of the timings, as it is sent. */
  _learnLink(link, given) {
    return this.options.linkAsSent ? { ...link, ...given } : learnLink(link, given);
  }

  _pushLimits() {
    if (!this.audio || !this.audio.setLimits) return;
    const l = this.link;
    const site = { startMs: l.jitter_start_ms, maxMs: l.jitter_max_ms };
    const channels = new Map();
    for (const c of this.channels) {
      if (c.jitter_start_ms || c.jitter_max_ms) {
        channels.set(c.id, { startMs: c.jitter_start_ms || site.startMs, maxMs: c.jitter_max_ms || site.maxMs });
      }
    }
    this.audio.setLimits(site, channels);
  }

  // ------------------------------------------------------------------ commands

  /** Drops the commands not sent within their hold, each told to the application. */
  _expire() {
    for (const e of this._outbox.expire(this._now())) this._droppedCmd(e);
  }

  /**
   * The next hold to run out is looked at then, link or no link. (With the link down nothing
   * looked: the application heard that its command wasn't sent only once the link was back.)
   */
  _armHolds() {
    this._clear(this._holdTimer);
    this._holdTimer = null;
    if (this._closed) return;
    const at = this._outbox.nextExpiry();
    if (at === Infinity) return;
    // (setTimeout takes no more than 2^31 - 1 ms.)
    const ms = Math.min(2 ** 31 - 1, Math.max(1, at - this._now()));
    this._holdTimer = this._timeout(() => {
      this._holdTimer = null;
      this._expire();
      this._armHolds();
    }, ms);
  }

  /** Sends what waits, on the current session. */
  _flush() {
    this._expire();
    this._sendWaiting();
    this._armHolds();
  }

  _sendWaiting() {
    const conn = this._conn;
    if (!conn || !conn.hello) return;
    let any = false;
    for (const e of this._outbox.toSend(conn.id)) {
      if (!this._sendText(conn, e.msg)) break;
      this._outbox.sent(e, conn.id, this._pingsSent + 1);
      any = true;
    }
    // A ping right after: its pong confirms them.
    if (any) this._ping();
  }

  /** One the count limit dropped. */
  _tooMany(e) {
    this._droppedCmd(e, `more than ${this._outbox.max} commands were waiting`);
  }

  _droppedCmd(e, why = 'waited too long') {
    this.stats.commandsDropped++;
    const err = new VoiceError(`not sent: ${why} (${e.msg.t})`, 'not-sent', { what: e.msg.t });
    e.reject(err);
    this.emit('error', { t: 'error', what: e.msg.t, error: err.message, code: err.code });
  }

  /**
   * A command kept until confirmed. Resolves with its answer (`answer` given) or when the
   * server has it. Its `ref` comes back in the server's refusal of it.
   */
  _command(msg, answer = null) {
    if (this._closed) return Promise.reject(new VoiceError('this client was closed', 'closed'));
    return new Promise((resolve, reject) => {
      const { dropped } = this._outbox.add({ ...msg, ref: ++this._ref }, this._now(), answer, resolve, reject);
      for (const e of dropped) this._tooMany(e);
      this._flush();
    });
  }

  /**
   * Any other command of the protocol (docs/VOICE-CLIENT.md §4.3), kept until the server
   * has it.
   */
  send(msg) {
    if (!msg || typeof msg.t !== 'string') throw new TypeError('a command is an object with a t');
    if (msg.t === 'talk') throw new TypeError('use startTalk() and stopTalk()');
    if (msg.t === 'data' || msg.t === 'data_part' || msg.t === 'data_ack') throw new TypeError('use requestData()');
    if (msg.t === 'auth' || msg.t === 'ping' || msg.t === 'bye') throw new TypeError(`${msg.t} is the client's own`);
    if (msg.t === 'join') return this.join(msg.channel, { password: msg.password });
    return this._command(msg);
  }

  /** Joins a channel; resolves with the server's `joined`. */
  join(channel, opts = {}) {
    if (!Number.isInteger(channel)) return Promise.reject(new TypeError('a channel is its id'));
    const msg = { t: 'join', channel };
    if (opts.password) msg.password = opts.password;
    return this._command(msg, (m) => m.t === 'joined' && m.channel === channel);
  }

  /** Leaves a channel; resolves with the server's `left` (also when not in it any more). */
  leave(channel) {
    this._remembered.delete(channel);
    this._rejoinOver(channel);
    return this._command({ t: 'leave', channel }, (m) => m.t === 'left' && m.channel === channel);
  }

  /** Calls someone by their key; resolves with the `call` message (`ringing`). */
  call(user) {
    return this._command({ t: 'call', user }, (m) => m.t === 'call' && m.with === user && m.state === 'ringing');
  }

  /** Answers a call (accept, or decline with false); resolves with the `call` message. */
  answer(call, accept = true) {
    return this._command({ t: 'answer', call, accept: !!accept }, (m) => m.t === 'call' && m.call === call);
  }

  /**
   * Hangs up a call; resolves with the `call` message (`ended`), rejects with the code
   * `not_found` when there is no such call of yours any more.
   */
  hangup(call) {
    return this._command({ t: 'hangup', call }, (m) => m.t === 'call' && m.call === call && m.state === 'ended');
  }

  /**
   * A text message to a channel, a person or one driver of a dispatch line (`{channel}`,
   * `{user}` or `{channel, user}`); resolves once the server has it.
   */
  sendMessage(to, text) {
    const msg = { t: 'message', ...this._to(to), text: String(text) };
    return this._command(msg);
  }

  /**
   * The newest 100 messages of a channel, with a person, or (dispatch) with one driver of a
   * dispatch line; resolves with the `history` message.
   */
  history(to) {
    const t = this._to(to);
    return this._command({ t: 'history', ...t }, (m) => m.t === 'history' && sameTo(m.to, t));
  }

  /** Transmissions since a time (Unix ms); resolves with the `missed` message. */
  missed(sinceMs) {
    return this._command({ t: 'missed', since_ms: sinceMs }, (m) => m.t === 'missed');
  }

  /** Replays a transmission (heard as kind 2 frames); resolves at its `replay_end`. */
  replay(id) {
    return this._command({ t: 'replay', id }, (m) => m.t === 'replay_end' && m.id === id);
  }

  /** Who may talk to this session directly: `anyone`, `dispatch` or `never`; resolves with the `settings` answer. */
  setInstantFrom(value) {
    return this._command({ t: 'settings', settings: { instant_from: value } }, (m) => m.t === 'settings' && !isSiteSettings(m));
  }

  /** The site's users; resolves with the `users` message. */
  listUsers() {
    return this._command({ t: 'users' }, (m) => m.t === 'users');
  }

  /** An SOS (handsets, and people the site's program signed in); resolves with `sos_sent`. */
  sos(opts = {}) {
    const msg = { t: 'sos' };
    if (opts.position) msg.position = { lat: opts.position.lat, lon: opts.position.lon };
    if (opts.text) msg.text = String(opts.text);
    return this._command(msg, (m) => m.t === 'sos_sent');
  }

  /** Acknowledges an SOS (dispatch), or clears one's own (a person); resolves with `sos_ack`. */
  ackSos(id) {
    return this._command({ t: 'sos_ack', id }, (m) => m.t === 'sos_ack' && m.id === id);
  }

  _to(to) {
    if (!to || typeof to !== 'object') throw new TypeError('to is { channel }, { user } or { channel, user }');
    const hasC = to.channel !== undefined && to.channel !== null;
    const hasU = to.user !== undefined && to.user !== null;
    if (!hasC && !hasU) throw new TypeError('to is { channel }, { user } or { channel, user } (a dispatch line)');
    if (hasC && hasU) return talkTarget({ channel: to.channel, user: to.user });
    return hasC ? { channel: to.channel } : { user: to.user };
  }

  // ------------------------------------------------------------------ app data

  /**
   * A request to the site's program: resolves with its answer, `{status, payload}` (`payload`
   * null where it gave none). Sent at most once, on the current session. Rejects with the
   * server's `code`, or with `timeout`, `machine_offline`, `turned_off`, `too_large`, `bad_request`.
   * @param {string} topic 1 to 64 of A-Z a-z 0-9 . _ / -
   * @param {string} payload
   * @param {{id?: string, timeoutMs?: number}} [opts] `id`: the application's own (the same
   *   again for a retry), 1 to 64 bytes; left out, the library makes one
   */
  requestData(topic, payload, { id, timeoutMs = DATA_TIMEOUT_MS } = {}) {
    const no = (why, code) => Promise.reject(new VoiceError(why, code, { what: 'data' }));
    if (this._closed) return no('this client was closed', 'closed');
    if (this.features && !this.features.data) return no('app data is switched off', 'turned_off');
    if (!validTopic(topic)) return no('a topic is 1 to 64 of A-Z a-z 0-9 . _ / -', 'bad_request');
    if (!validPayload(payload)) return no('a payload is a text', 'bad_request');
    if (id !== undefined && !validId(id)) return no('an id is a text of 1 to 64 bytes', 'bad_request');
    if (this._dataWaiting.has(id)) return no('a request with this id is still waiting', 'bad_request');
    if (utf8Length(payload) > this.link.data_max_bytes) return no('the payload is too large', 'too_large');
    const conn = this._conn;
    if (!conn || !conn.hello) return no('not connected', 'machine_offline');
    const wire = id ?? ++this._dataId;
    return new Promise((resolve, reject) => {
      const waiting = { resolve, reject, timer: null };
      waiting.timer = this._timeout(() => {
        this._takeData(wire);
        reject(new VoiceError('no answer in time', 'timeout', { what: 'data' }));
      }, timeoutMs);
      this._dataWaiting.set(wire, waiting);
      this._dataQueue.push({ id: wire, text: JSON.stringify({ t: 'data', id: wire, topic, payload }), waiting });
      this._sendData(conn);
    });
  }

  /** Calls `handler(topic, payload)` for each push of the site's program; returns a function that stops it. */
  onData(handler) {
    if (typeof handler !== 'function') throw new TypeError('a listener is a function');
    return this.on('data', (d) => handler(d.topic, d.payload));
  }

  /**
   * Sends the app data that waits, in order. A long message goes in pieces, each a task of
   * its own, so sound and other messages (an SOS) go between them.
   */
  _sendData(conn) {
    while (!this._dataSending) {
      const job = this._dataQueue.shift();
      if (!job) return;
      // (One given up while it waited is not sent.)
      const wanted = () => this._dataWaiting.get(job.id) === job.waiting;
      if (!wanted()) continue;
      const max = this.link.data_piece_bytes;
      if (utf8Length(job.text) <= max) {
        // (Not taken: the connection is going, and the request fails with it.)
        if (!this._give(conn, job.text)) return;
        continue;
      }
      const pieces = cutPieces(job.text, max);
      const n = (conn.dataN = (conn.dataN + 1) >>> 0);
      let i = 0;
      this._dataSending = true;
      const step = () => {
        if (conn !== this._conn || conn.ended) return; // dropped with the connection
        if (wanted()) {
          if (conn.ws.bufferedAmount > max) {
            this._timeout(step, DATA_BACKED_UP_MS);
            return;
          }
          if (!this._sendText(conn, { t: 'data_part', n, i, of: pieces.length, s: pieces[i] })) return;
          if (++i < pieces.length) {
            nextTask(step);
            return;
          }
        }
        this._dataSending = false;
        this._sendData(conn);
      };
      step();
      return;
    }
  }

  /** The request `id` stops waiting; returns it, or null. */
  _takeData(id) {
    const w = this._dataWaiting.get(id);
    if (!w) return null;
    this._dataWaiting.delete(id);
    this._clear(w.timer);
    return w;
  }

  _failData(err) {
    this._dataQueue = [];
    this._dataSending = false;
    for (const id of [...this._dataWaiting.keys()]) this._takeData(id).reject(err);
  }

  _dataAnswered(m) {
    const w = this._takeData(m.id);
    if (w) w.resolve({ status: m.status, payload: typeof m.payload === 'string' ? m.payload : null });
  }

  _dataPushed(conn, m) {
    // (A push has no id.)
    if ((m.id !== undefined && m.id !== null) || typeof m.topic !== 'string' || typeof m.payload !== 'string') return;
    const numbered = Number.isSafeInteger(m.seq);
    if (!numbered || this._pushes.fresh(m.seq)) this.emit('data', { topic: m.topic, payload: m.payload });
    if (numbered) this._acknowledge(conn, m.seq);
  }

  /** Push `seq` was had: told to the server with the others that came together. */
  _acknowledge(conn, seq) {
    conn.acks.push(seq);
    if (conn.acks.length > 1) return;
    nextTask(() => {
      const all = conn.acks.splice(0);
      for (let i = 0; i < all.length; i += DATA_ACKS_EACH) {
        this._sendText(conn, { t: 'data_ack', seq: all.slice(i, i + DATA_ACKS_EACH) });
      }
    });
  }

  // ------------------------------------------------------------------ sound out

  /** Each channel's volume, 0–1 (more amplifies, up to 4); channel 0 is calls and talk to you. */
  setVolume(channel, value) {
    this._volumes.set(channel, value);
    if (this.audio && this.audio.setVolume) this.audio.setVolume(channel, value);
  }

  /** Silences (or not) everything heard. */
  setMuted(muted) {
    this._muted = !!muted;
    if (this.audio && this.audio.setMuted) this.audio.setMuted(!!muted);
  }

  /**
   * Starts the sound output (and, with `{microphone: true}`, asks for the microphone). Call
   * it from a user's click or key press: browsers start sound only then. There is no sound
   * before the first `hello`, nor while voice is switched off.
   */
  unlockAudio(opts = {}) {
    if (this.features && !this.features.voice) return Promise.reject(new VoiceError('voice is switched off', 'turned_off'));
    const audio = this.audio;
    if (!audio || !audio.unlock) return Promise.reject(new VoiceError('no audio in this client', 'no-audio'));
    // (Switched off while the browser asked: a microphone given only now is let go.)
    return Promise.resolve(audio.unlock(opts)).finally(() => {
      if (this.audio !== audio) this._letAudioGo(audio);
    });
  }

  /** The sound output: `locked` (needs unlockAudio), `running`, `unavailable` or `closed`. */
  get audioState() {
    return this._audioState;
  }

  // ------------------------------------------------------------------ talk

  /** The current talk, or null: `{n, target, on, held}`. */
  get talk() {
    const t = this._talk;
    return t ? { n: t.n, target: { ...t.target }, on: t.state === 'on', held: t.held } : null;
  }

  /**
   * The driver who talked last in a dispatch line, as this client heard it: `{key, name}`,
   * or null. For an answer button: `startTalk({channel, user: lastDriver(channel).key})`.
   * (Kept here from `talkers`; the server keeps no such thing.)
   */
  lastDriver(channel) {
    const d = this._lastDriver.get(channel);
    return d ? { ...d } : null;
  }

  /** A driver who started talking in their own conversation is the line's last one. */
  _noteDriver(channel, before, now) {
    for (const t of now) {
      if (!t.conversation || t.key !== t.conversation) continue;
      if (before.some((b) => b.sid === t.sid && b.conversation === t.conversation)) continue;
      this._lastDriver.set(channel, { key: t.conversation, name: t.conversation_name ?? t.name });
    }
  }

  _frameMsFor(target) {
    if (target.channel !== undefined) {
      const c = this.channels.find((x) => x.id === target.channel);
      if (c && c.frame_ms) return frameMsOf(c.frame_ms);
    }
    return this.frameMs;
  }

  /**
   * Starts talking (the push-to-talk button down): to `{channel}`, `{user}` (a key),
   * `{all: true}` (dispatch), `{call}` or `{channel, user}` (one driver of a dispatch
   * line, dispatch); with no target, the session's `talk_default`.
   * Resolves once the server's `talking` on has come ({n, latency, frame_ms}); sound
   * goes only from then. Rejects if the microphone is refused, the floor is busy, or the
   * server refuses.
   */
  startTalk(target) {
    // Inside the user's gesture: let the audio start now, before anything waits.
    if (this.audio && this.audio.resumeNow) this.audio.resumeNow();
    if (this._closed) return Promise.reject(new VoiceError('this client was closed', 'closed'));
    let t;
    try {
      if (target === undefined || target === null) {
        if (this.talkDefault === null || this.talkDefault === undefined) {
          throw new VoiceError('no talk target and no default talk channel', 'no-target');
        }
        t = { channel: this.talkDefault };
      } else {
        t = talkTarget(target);
      }
    } catch (e) {
      return Promise.reject(e instanceof VoiceError ? e : new VoiceError(e.message, 'bad-target'));
    }
    const channel = this.channels.find((c) => c.id === t.channel);
    if ((this.features && !this.features.voice) || (channel && channel.voice === false)) {
      return Promise.reject(new VoiceError('voice is switched off', 'turned_off'));
    }
    const audio = this.audio;
    if (!audio || !audio.startMic) return Promise.reject(new VoiceError('this client has no audio: it cannot talk', 'no-audio'));
    // The connection on which the talk replaced here stays on at the server until this one
    // starts there, or null.
    const before = this._talk;
    let replaces = null;
    if (before) {
      if (before.state === 'mic') replaces = before.replaces;
      else if (!before.offSent) replaces = before.conn;
      this._endTalk('replaced', new VoiceError('replaced by another talk', 'replaced'), true);
    }
    const frameMs = this._frameMsFor(t);
    const talk = {
      target: t,
      n: 0,
      state: 'mic', // mic → starting → on
      held: true,
      frameMs,
      queue: [],
      sent: [], // sound sent and not yet confirmed: {bytes, ping}, the ping that will
      conn: null,
      replaces,
      ending: false,
      resolve: null,
      reject: null,
      settled: false,
    };
    this._talk = talk;
    const p = new Promise((resolve, reject) => {
      talk.resolve = resolve;
      talk.reject = reject;
    });
    audio
      .startMic({ frameMs, onPacket: (b) => this._micPacket(talk, b) })
      .then(() => {
        // (Switched off while the browser asked: a microphone given only now is let go.)
        if (this.audio !== audio) {
          this._letAudioGo(audio);
          return;
        }
        if (this._talk !== talk) {
          if (!this._talk) audio.stopMic();
          return;
        }
        if (!talk.held) {
          this._endTalk('released', null);
          return;
        }
        talk.state = 'starting';
        this._sendTalkStart(talk);
      })
      .catch((e) => {
        if (this.audio !== audio) this._letAudioGo(audio);
        if (this._talk !== talk) return;
        const err = e instanceof VoiceError ? e : new VoiceError(micMessage(e), micCode(e), { cause: e });
        this._endTalk('microphone', err);
      });
    return p;
  }

  _sendTalkStart(talk) {
    const conn = this._conn;
    if (!conn || !conn.hello) return; // sent on the next session
    talk.n = this._n = nextTalkNumber(this._n);
    if (!this._sendText(conn, { t: 'talk', on: true, ...talk.target, n: talk.n })) return;
    talk.conn = conn.id;
    conn.talkStarts.push(talk.n);
  }

  /** Stops talking (the button up). What was recorded and not yet sent still goes. */
  stopTalk() {
    const talk = this._talk;
    if (!talk) return;
    talk.held = false;
    if (this.audio && this.audio.stopMic) this.audio.stopMic();
    if (talk.state === 'mic') return; // ended when the microphone answers
    if (talk.state === 'on' && talk.queue.length === 0) {
      this._sendTalkOff(talk);
      return;
    }
    if (talk.queue.length === 0 && talk.conn === null) {
      // Nothing recorded and nothing sent: nothing to finish.
      this._endTalk('released', new VoiceError('released before the talk started', 'released'));
      return;
    }
    talk.ending = true; // off once what waits has gone
  }

  _sendTalkOff(talk) {
    const conn = this._conn;
    if (conn && conn.hello && talk.conn === conn.id) this._sendText(conn, { t: 'talk', on: false });
    talk.ending = true;
    talk.offSent = true;
  }

  _micPacket(talk, bytes) {
    if (this._talk !== talk || !talk.held) return;
    if (talk.state === 'on' && talk.queue.length === 0 && this._conn && talk.conn === this._conn.id) {
      if (this._sendSound(talk, bytes)) return;
    }
    // Held until the server's `talking` on (and through a drop).
    talk.queue.push(bytes);
    this._trimHeld(talk);
  }

  /**
   * The most packets of `talk` held, and the most kept unconfirmed: holdMicS and a margin
   * for the reconnect after an outage that long (5 s; none with holdMicS 0).
   */
  _mostHeld(talk) {
    const s = this.options.holdMicS > 0 ? this.options.holdMicS + 5 : 0;
    return Math.max(1, Math.ceil((s * 1000) / talk.frameMs));
  }

  /** Of what `talk` holds, the oldest goes past holdMicS. */
  _trimHeld(talk) {
    const over = talk.queue.length - this._mostHeld(talk);
    if (over <= 0) return;
    talk.queue.splice(0, over);
    this.stats.micDropped += over;
  }

  /**
   * A packet of `talk` sent, and kept until a pong confirms it: what is written into a link
   * that died without a word never arrives, and goes again. Whether the socket took it.
   */
  _sendSound(talk, bytes) {
    if (!this._sendBinary(this._conn, uplinkFrame(bytes))) return false;
    talk.sent.push({ bytes, ping: this._pingsSent + 1 });
    // (A link stalled that long: the oldest is let go; it was sent.)
    if (talk.sent.length > this._mostHeld(talk)) talk.sent.shift();
    this._confirmSoon();
    return true;
  }

  /** A pong came: what `talk` sent before its ping arrived. */
  _soundConfirmed(talk) {
    const left = talk.sent.findIndex((s) => s.ping > this._pongs);
    talk.sent.splice(0, left < 0 ? talk.sent.length : left);
  }

  /** What `talk` sent and nothing confirmed goes again, before what waits. */
  _takeBackSound(talk) {
    if (!talk.sent.length) return;
    talk.queue = [...talk.sent.map((s) => s.bytes), ...talk.queue];
    talk.sent = [];
    this._trimHeld(talk);
  }

  _talking(m) {
    if (m.on && this._conn) {
      // This start is answered. (An `n` not waiting: the server started the talk again itself.)
      const i = this._conn.talkStarts.indexOf(m.n);
      if (i >= 0) this._conn.talkStarts.splice(0, i + 1);
    }
    const talk = this._talk;
    if (!talk || m.n !== talk.n) return; // another (older) talk's
    if (m.on) {
      talk.state = 'on';
      const frameMs = m.frame_ms ? frameMsOf(m.frame_ms) : talk.frameMs;
      if (frameMs !== talk.frameMs) {
        talk.frameMs = frameMs;
        if (this.audio && this.audio.setFrameMs) this.audio.setFrameMs(frameMs);
      }
      if (!talk.settled) {
        talk.settled = true;
        talk.resolve({ n: m.n, latency: m.latency, frame_ms: m.frame_ms });
      }
      this.emit('talk', { on: true, n: m.n, target: { ...talk.target }, latency: m.latency, frame_ms: m.frame_ms });
      this._drain();
      return;
    }
    const why = m.why || 'ended';
    if (TALK_INTERRUPTED.has(why)) this._takeBackSound(talk);
    if (TALK_INTERRUPTED.has(why) && (talk.held || talk.queue.length)) {
      // Cut off, not ended: started again, what waits going first (then its end, sent again).
      talk.offSent = false;
      talk.state = 'starting';
      talk.conn = null;
      this._stopDrain();
      this.emit('talk', { on: false, n: m.n, target: { ...talk.target }, why, held: talk.held });
      this._sendTalkStart(talk);
      return;
    }
    this._endTalk(why, new VoiceError(`the talk ended: ${why}`, 'ended', { why }));
  }

  _talkRefused(why, text, m, code = why) {
    // The server answers each start once, in order: a refusal is of the oldest unanswered.
    // (A replaced talk's, coming late, ended the newer one.)
    const n = this._conn?.talkStarts.shift();
    const talk = this._talk;
    if (!talk || talk.state !== 'starting' || talk.conn === null || n !== talk.n) return;
    if (why === 'busy' && m.channel !== undefined && talk.target.channel !== undefined && m.channel !== talk.target.channel && !talk.target.all) return;
    this.stats.micDropped += talk.queue.length;
    this._endTalk(why, new VoiceError(text, code, { what: 'talk', error: text, by: m.by, channel: m.channel }));
  }

  /** The talk is over (or never was): the microphone stops, its promise settles. */
  _endTalk(why, err, replaced = false) {
    const talk = this._talk;
    if (!talk) return;
    this._talk = null;
    this._stopDrain();
    talk.queue = [];
    talk.sent = [];
    if (!replaced && this.audio && this.audio.stopMic) this.audio.stopMic();
    // It never started, so the talk it replaced is still on at the server: ended now.
    // (That one kept the channel's floor, without sound, until the server ended it.)
    const conn = this._conn;
    if (!replaced && talk.state === 'mic' && conn && conn.hello && talk.replaces === conn.id) {
      this._sendText(conn, { t: 'talk', on: false });
    }
    if (!talk.settled) {
      talk.settled = true;
      talk.reject(err || new VoiceError(`the talk ended: ${why}`, why));
    }
    this.emit('talk', { on: false, n: talk.n, target: { ...talk.target }, why, held: false });
  }

  _talkLinkLost() {
    const talk = this._talk;
    talk.conn = null;
    this._stopDrain();
    this._takeBackSound(talk);
    if (talk.state === 'on' || talk.state === 'starting') {
      const wasOn = talk.state === 'on';
      talk.state = 'starting';
      if (talk.offSent) {
        // It was ending; what waits goes after the restart.
        talk.offSent = false;
      }
      if (!talk.held && talk.queue.length === 0) {
        this._endTalk('link lost', new VoiceError('the talk ended: link lost', 'ended', { why: 'link lost' }));
        return;
      }
      if (wasOn) this.emit('talk', { on: false, n: talk.n, target: { ...talk.target }, why: 'link lost', held: talk.held });
    }
  }

  _talkResume() {
    const talk = this._talk;
    if (talk.state !== 'starting' || talk.conn !== null) return;
    if (!talk.held && talk.queue.length === 0) {
      this._endTalk('link lost', new VoiceError('the talk ended: link lost', 'ended', { why: 'link lost' }));
      return;
    }
    this._sendTalkStart(talk);
  }

  /** What waits goes at up to 4× real time, then the live microphone; then off if released. */
  _drain() {
    const talk = this._talk;
    if (!talk || this._drainTimer) return;
    const step = () => {
      this._drainTimer = null;
      if (this._talk !== talk || talk.state !== 'on' || !this._conn || talk.conn !== this._conn.id) return;
      const b = talk.queue.shift();
      if (b && !this._sendSound(talk, b)) {
        // (The socket is closing: it goes on the next session.)
        talk.queue.unshift(b);
        return;
      }
      if (talk.queue.length) {
        this._drainTimer = this._timeout(step, Math.max(1, talk.frameMs / 4));
      } else if (talk.ending && !talk.offSent) {
        this._sendTalkOff(talk);
      }
    };
    if (talk.queue.length) step();
    else if (talk.ending && !talk.offSent) this._sendTalkOff(talk);
  }

  _stopDrain() {
    this._clear(this._drainTimer);
    this._drainTimer = null;
  }

  // ------------------------------------------------------------------ closing

  /** Signs off (`bye`) and stops; the client can't be used again. */
  close() {
    if (this._closed) return;
    this._closed = true;
    const conn = this._conn;
    if (conn && conn.hello) this._sendText(conn, { t: 'bye' });
    this._conn = null;
    if (conn) {
      conn.ended = true;
      try {
        conn.ws && conn.ws.close(1000);
      } catch {
        /* closed */
      }
    }
    for (const t of this._timers) clearTimeout(t);
    this._timers.clear();
    const err = new VoiceError('this client was closed', 'closed');
    if (this._first) {
      this._first.reject(err);
      this._first = null;
    }
    this._failAll(err);
    const audio = this.audio ?? this.options.audio;
    if (audio && audio.close) audio.close();
    this._audioState = 'closed';
    this._setState('closed', { why: 'closed' });
  }
}

function micCode(e) {
  const n = e && e.name;
  if (n === 'NotAllowedError' || n === 'SecurityError') return 'mic-refused';
  if (n === 'NotFoundError' || n === 'OverconstrainedError') return 'no-mic';
  if (n === 'NotReadableError') return 'mic-busy';
  return 'mic-failed';
}

function micMessage(e) {
  switch (micCode(e)) {
    case 'mic-refused':
      return 'the microphone was refused';
    case 'no-mic':
      return 'no microphone';
    case 'mic-busy':
      return 'the microphone is in use or failed';
    default:
      return `the microphone could not start: ${e && e.message ? e.message : e}`;
  }
}
