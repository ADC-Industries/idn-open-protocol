// The Voice client: the control WebSocket (docs/VOICE-CLIENT.md §4), signing in, the
// keep-alive from `hello.link`, reconnecting with back-off, joining the channels again
// on the new session, the commands kept until confirmed, and the talk (its number, the
// server's `talking` before any sound, sound held through a drop). The sound itself is
// the audio backend's (src/audio.js in a browser); without one the control side works
// alone.

import { createBrowserAudio } from './audio.js';
import { Emitter } from './events.js';
import { Outbox } from './outbox.js';
import {
  BYE_NEW_CREDENTIAL,
  BYE_RECONNECT,
  LIVED_MS,
  TALK_INTERRUPTED,
  backoffMs,
  isSiteSettings,
  nextTalkNumber,
  parseFrame,
  parseMessage,
  signInMode,
  socketUrl,
  talkTarget,
  uplinkFrame,
} from './protocol.js';

/** Library defaults where `hello` hasn't said yet. */
const DEFAULT_LINK = { ping_s: 10, idle_timeout_s: 30, jitter_start_ms: 200, jitter_max_ms: 2000, link_connect_ms: 3000 };
const OPEN = 1;

/** An error of the client, with a short `code`. */
export class VoiceError extends Error {
  constructor(message, code, extra) {
    super(message);
    this.name = 'VoiceError';
    this.code = code;
    if (extra) Object.assign(this, extra);
  }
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
    // The browser's sound by default; null: control only.
    this.audio = this.options.audio === undefined ? createBrowserAudio(this.options.audioOptions) : this.options.audio;
    if (this.audio && typeof this.audio.attach === 'function') {
      this.audio.attach({
        state: (s) => {
          this._audioState = s;
          this.emit('audio', s);
        },
        error: (e) => this.emit('audio_error', e),
        stats: (s) => this.emit('stats', s),
      });
    }

    /** connecting | online | reconnecting | closed */
    this.state = 'closed';
    this.me = null;
    this.sid = null;
    this.channels = [];
    /** @type {Map<number, {may_talk: boolean}>} */
    this.joined = new Map();
    this.users = [];
    this.presence = null;
    this.link = { ...DEFAULT_LINK };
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
    this._audioState = this.audio ? 'locked' : 'unavailable';

    this._outbox = new Outbox({
      holdCmdMs: (opts.holdCmdS ?? 30) * 1000,
      holdMessageMs: (opts.holdMessageS ?? 600) * 1000,
      holdSosMs: (opts.holdSosS ?? 3600) * 1000,
      max: opts.holdCmds ?? 100,
    });
    /** Channels joined, to join again on a new session: id → password. */
    this._remembered = new Map();
    /** Passwords of joins waiting for their answer. */
    this._joinPasswords = new Map();
    this._conn = null; // the current try: {id, ws, hello, openedAt, helloAt}
    this._connSeq = 0;
    this._failures = 0;
    this._first = null; // the first connect()'s {resolve, reject}
    this._closed = false; // close() was called
    this._final = null; // why the session ended for good
    this._timers = new Set();
    this._pingTimer = null;
    this._watchTimer = null;
    this._retryTimer = null;
    this._pingsSent = 0;
    this._pongs = 0;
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
    // Known by the time connect() resolves.
    const caps = this.checkCapabilities().catch(() => {});
    this._setState('connecting');
    this._open();
    return p.then(async (h) => {
      await caps;
      return h;
    });
  }

  /** What this browser can do: `{talk, listen}`. */
  async checkCapabilities() {
    let c = { talk: false, listen: false };
    if (this.audio && typeof this.audio.capabilities === 'function') {
      try {
        c = await this.audio.capabilities();
      } catch {
        c = { talk: false, listen: false };
      }
    }
    this.capabilities = { talk: !!c.talk, listen: !!c.listen };
    return this.capabilities;
  }

  _setState(state, detail = {}) {
    this.state = state;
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
    const conn = { id: ++this._connSeq, ws: null, hello: false, openedAt: 0, helloAt: 0, ended: false };
    this._conn = conn;
    let ws;
    try {
      ws = new this._WS(this._url);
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
      this._final = { why: `no credential: ${e && e.message ? e.message : e}`, code: 'credential' };
      this._drop(conn, this._final.why);
      return;
    }
    if (conn !== this._conn || conn.ended) return;
    if (typeof credential !== 'string' || credential.length === 0) {
      this._final = { why: 'no credential', code: 'credential' };
      this._drop(conn, this._final.why);
      return;
    }
    this._sendText(conn, { t: 'auth', credential });
  }

  _sendText(conn, m) {
    if (!conn || conn.ended || !conn.ws || conn.ws.readyState !== OPEN) return false;
    try {
      conn.ws.send(JSON.stringify(m));
      return true;
    } catch {
      return false;
    }
  }

  _sendBinary(conn, bytes) {
    if (!conn || conn.ended || !conn.hello || !conn.ws || conn.ws.readyState !== OPEN) return false;
    try {
      conn.ws.send(bytes);
      return true;
    } catch {
      return false;
    }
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
    this._outbox.dropped();
    this._pingsSent = 0;
    this._pongs = 0;
    this._pingAt = [];
    this.talkers.clear();
    this.members.clear();
    this._lastDriver.clear();
    if (this._talk) this._talkLinkLost();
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
    this._failures = lived ? 0 : this._failures + 1;
    const delayMs = Math.max(0, this.options.reconnectDelay(this._failures));
    this._setState('reconnecting', { why, attempt: this._failures, delayMs });
    this._retryTimer = this._timeout(() => this._open(), delayMs);
  }

  _failAll(err) {
    this._outbox.clear(err);
    if (this._talk) this._endTalk('closed', err);
    this._stopDrain();
  }

  // ------------------------------------------------------------------ keep-alive

  _deadMs() {
    return Math.max(2000, Number(this.link.link_connect_ms) || 3000);
  }

  _startKeepAlive() {
    this._stopKeepAlive();
    const every = Math.max(0.01, Number(this.link.ping_s) || 10) * 1000;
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
    this._pingTimer = null;
    this._watchTimer = null;
  }

  _ping() {
    const conn = this._conn;
    if (!conn || !conn.hello) return;
    if (this._sendText(conn, { t: 'ping' })) {
      this._pingsSent++;
      this._pingAt.push(this._now());
    }
  }

  /**
   * The link is dead when a ping goes unanswered for link_connect_ms (2 s at least) with
   * nothing else from the server meanwhile, or nothing at all came for idle_timeout_s.
   */
  _watch() {
    const conn = this._conn;
    const check = () => {
      this._watchTimer = null;
      if (conn !== this._conn || !conn.hello) return;
      const now = this._now();
      const oldest = this._pingAt[0];
      const idleMs = Math.max(1, Number(this.link.idle_timeout_s) || 30) * 1000;
      if (oldest !== undefined && now - oldest >= this._deadMs() && this._lastRecv < oldest) {
        this._drop(conn, 'no answer to a ping');
        return;
      }
      if (now - this._lastRecv >= idleMs) {
        this._drop(conn, 'nothing from the server');
        return;
      }
      this._watchTimer = this._timeout(check, Math.min(500, this._deadMs() / 4));
    };
    this._watchTimer = this._timeout(check, Math.min(500, this._deadMs() / 4));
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
        // The sign-in refused: final.
        this._final = { why: m.error || 'sign-in refused', code: m.what === 'auth' ? 'auth' : 'refused' };
        this.emit('error', m);
        this._drop(conn, this._final.why);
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
    if (m.frame_ms) this.frameMs = m.frame_ms;
    if (m.link && typeof m.link === 'object') this.link = { ...DEFAULT_LINK, ...m.link };
    this.talkDefault = this.me && this.me.talk_default !== undefined && this.me.talk_default !== null ? this.me.talk_default : null;
    this._pushLimits();
    if (!fresh) {
      // A second hello on the same session replaces what the client knew of itself.
      const keep = new Map();
      for (const id of this.joined.keys()) keep.set(id, this._remembered.get(id));
      this._remembered = keep;
      this.emit('hello', m);
      return;
    }
    conn.helloAt = this._now();
    this._startKeepAlive();
    const first = this._first;
    this._first = null;
    this._setState('online');
    this.emit('hello', m);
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
      const msg = { t: 'join', channel: id };
      if (password) msg.password = password;
      this._joinPasswords.set(id, password);
      const { entry } = this._outbox.add(msg, this._now(), (x) => x.t === 'joined' && x.channel === id);
      joins.push(entry);
    }
    // Those the server put this session in are remembered too.
    for (const id of this.joined.keys()) if (!this._remembered.has(id)) this._remembered.set(id, undefined);
    // Ahead of commands still waiting: they may need the channel.
    this._outbox.entries = [...joins, ...this._outbox.entries.filter((e) => !joins.includes(e))];
    if (again.length) this.emit('rejoin', { channels: again });
    this._flush();
    if (this._talk) this._talkResume();
  }

  _message(conn, m) {
    switch (m.t) {
      case 'hello':
        this._hello(conn, m);
        return;
      case 'pong':
        this._pongs++;
        this._pingAt.shift();
        this._outbox.pong(this._pongs);
        break;
      case 'channels':
        this.channels = Array.isArray(m.channels) ? m.channels : [];
        if (m.talk_default !== undefined) this.talkDefault = m.talk_default;
        {
          const ids = new Set(this.channels.map((c) => c.id));
          for (const id of [...this._remembered.keys()]) if (!ids.has(id)) this._remembered.delete(id);
        }
        this._pushLimits();
        break;
      case 'joined':
        this.joined.set(m.channel, { may_talk: !!m.may_talk });
        // Remembered, to join again on a new session (with its password, if it had one).
        this._remembered.set(
          m.channel,
          this._joinPasswords.has(m.channel) ? this._joinPasswords.get(m.channel) : this._remembered.get(m.channel),
        );
        this._joinPasswords.delete(m.channel);
        break;
      case 'left':
        this.joined.delete(m.channel);
        this._remembered.delete(m.channel);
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
          if (m.frame_ms) this.frameMs = m.frame_ms;
          if (m.link && typeof m.link === 'object') {
            this.link = { ...this.link, ...m.link };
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
          this.link = { ...this.link, ...m.link };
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
      case 'error':
        if (m.what === 'join') {
          const e = this._outbox.entries.find((x) => x.conn !== null && x.msg.t === 'join');
          if (e) this._joinPasswords.delete(e.msg.channel);
          if (e) this._remembered.delete(e.msg.channel);
        }
        if (m.what === 'talk') {
          this._talkRefused('refused', m.error, m);
        } else {
          this._outbox.refuse(m.what, m.error);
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

  _pushLimits() {
    if (!this.audio || !this.audio.setLimits) return;
    const l = this.link;
    const site = { startMs: Number(l.jitter_start_ms) || 200, maxMs: Number(l.jitter_max_ms) || 2000 };
    const channels = new Map();
    for (const c of this.channels) {
      if (c.jitter_start_ms || c.jitter_max_ms) {
        channels.set(c.id, { startMs: c.jitter_start_ms || site.startMs, maxMs: c.jitter_max_ms || site.maxMs });
      }
    }
    this.audio.setLimits(site, channels);
  }

  // ------------------------------------------------------------------ commands

  /** Sends what waits, on the current session. */
  _flush() {
    const conn = this._conn;
    for (const e of this._outbox.expire(this._now())) this._droppedCmd(e);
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

  _droppedCmd(e) {
    this.stats.commandsDropped++;
    const err = new VoiceError(`not sent: waited too long (${e.msg.t})`, 'not-sent', { what: e.msg.t });
    e.reject(err);
    this.emit('error', { t: 'error', what: e.msg.t, error: err.message });
  }

  /**
   * A command kept until confirmed. Resolves with its answer (`answer` given) or when the
   * server has it.
   */
  _command(msg, answer = null) {
    if (this._closed) return Promise.reject(new VoiceError('this client was closed', 'closed'));
    return new Promise((resolve, reject) => {
      const { dropped } = this._outbox.add(msg, this._now(), answer, resolve, reject);
      for (const e of dropped) this._droppedCmd(e);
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
    if (msg.t === 'auth' || msg.t === 'ping' || msg.t === 'bye') throw new TypeError(`${msg.t} is the client's own`);
    if (msg.t === 'join') return this.join(msg.channel, { password: msg.password });
    return this._command({ ...msg });
  }

  /** Joins a channel; resolves with the server's `joined`. */
  join(channel, opts = {}) {
    if (!Number.isInteger(channel)) return Promise.reject(new TypeError('a channel is its id'));
    const msg = { t: 'join', channel };
    if (opts.password) msg.password = opts.password;
    this._joinPasswords.set(channel, opts.password);
    return this._command(msg, (m) => m.t === 'joined' && m.channel === channel);
  }

  /** Leaves a channel; resolves with the server's `left`. */
  leave(channel) {
    this._remembered.delete(channel);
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

  /** Hangs up a call; resolves with the `call` message (`ended`). */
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

  // ------------------------------------------------------------------ sound out

  /** Each channel's volume, 0–1 (more amplifies, up to 4); channel 0 is calls and talk to you. */
  setVolume(channel, value) {
    if (this.audio && this.audio.setVolume) this.audio.setVolume(channel, value);
  }

  /** Silences (or not) everything heard. */
  setMuted(muted) {
    if (this.audio && this.audio.setMuted) this.audio.setMuted(!!muted);
  }

  /**
   * Starts the sound output (and, with `{microphone: true}`, asks for the microphone). Call
   * it from a user's click or key press: browsers start sound only then.
   */
  unlockAudio(opts = {}) {
    if (!this.audio || !this.audio.unlock) return Promise.reject(new VoiceError('no audio in this client', 'no-audio'));
    return this.audio.unlock(opts);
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
      if (c && c.frame_ms) return c.frame_ms;
    }
    return this.frameMs || 20;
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
    if (!this.audio || !this.audio.startMic) return Promise.reject(new VoiceError('this client has no audio: it cannot talk', 'no-audio'));
    if (this._talk) this._endTalk('replaced', new VoiceError('replaced by another talk', 'replaced'), true);
    const frameMs = this._frameMsFor(t);
    const talk = {
      target: t,
      n: 0,
      state: 'mic', // mic → starting → on
      held: true,
      frameMs,
      queue: [],
      conn: null,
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
    this.audio
      .startMic({ frameMs, onPacket: (b) => this._micPacket(talk, b) })
      .then(() => {
        if (this._talk !== talk) {
          if (!this._talk) this.audio.stopMic();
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
    if (this._sendText(conn, { t: 'talk', on: true, ...talk.target, n: talk.n })) talk.conn = conn.id;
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
      if (this._sendBinary(this._conn, uplinkFrame(bytes))) return;
    }
    // Held until the server's `talking` on (and through a drop), the oldest going past holdMicS.
    talk.queue.push(bytes);
    const most = Math.max(1, Math.ceil((this.options.holdMicS * 1000) / talk.frameMs));
    while (talk.queue.length > most) {
      talk.queue.shift();
      this.stats.micDropped++;
    }
  }

  _talking(m) {
    const talk = this._talk;
    if (!talk || m.n !== talk.n) return; // another (older) talk's
    if (m.on) {
      talk.state = 'on';
      if (m.frame_ms && m.frame_ms !== talk.frameMs) {
        talk.frameMs = m.frame_ms;
        if (this.audio && this.audio.setFrameMs) this.audio.setFrameMs(m.frame_ms);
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
    if (TALK_INTERRUPTED.has(why) && (talk.held || talk.queue.length) && !talk.offSent) {
      // Cut off, not ended: started again, what waits going first.
      talk.state = 'starting';
      talk.conn = null;
      this._stopDrain();
      this.emit('talk', { on: false, n: m.n, target: { ...talk.target }, why, held: talk.held });
      this._sendTalkStart(talk);
      return;
    }
    this._endTalk(why, new VoiceError(`the talk ended: ${why}`, 'ended', { why }));
  }

  _talkRefused(code, text, m) {
    const talk = this._talk;
    if (!talk || talk.state !== 'starting' || talk.conn === null) return;
    if (code === 'busy' && m.channel !== undefined && talk.target.channel !== undefined && m.channel !== talk.target.channel && !talk.target.all) return;
    this.stats.micDropped += talk.queue.length;
    this._endTalk(code, new VoiceError(text, code, { by: m.by, channel: m.channel }));
  }

  /** The talk is over (or never was): the microphone stops, its promise settles. */
  _endTalk(why, err, replaced = false) {
    const talk = this._talk;
    if (!talk) return;
    this._talk = null;
    this._stopDrain();
    talk.queue = [];
    if (!replaced && this.audio && this.audio.stopMic) this.audio.stopMic();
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
      if (b) this._sendBinary(this._conn, uplinkFrame(b));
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
    if (this.audio && this.audio.close) this.audio.close();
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
