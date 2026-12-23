'use strict';
// IDN Site Manager in process (spec/extensions/idn-site-manager-napi.md): the
// loader for the native addon, and the Endpoint and EventStream classes around it. Every
// administration method is a request to the engine's own API (the sidecar's routes, in
// process, no socket), so the rules, checks, audit and errors are the sidecar's.

const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const path = require('node:path');

/** linux-x64-musl, linux-arm64-gnu, … : the addon's file for this process. */
function platformTag() {
  const { platform, arch } = process;
  if (platform !== 'linux') return `${platform}-${arch}`;
  // glibc's processes report its version; musl's (Alpine) don't.
  const report = process.report && process.report.getReport && process.report.getReport();
  const glibc = report && report.header && report.header.glibcVersionRuntime;
  return `linux-${arch}-${glibc ? 'gnu' : 'musl'}`;
}

function loadNative() {
  const override = process.env.IDN_NATIVE;
  const tag = platformTag();
  const tried = [];
  const candidates = override
    ? [path.resolve(override)]
    : [
        path.join(__dirname, `idn-site-manager.${tag}.node`),
        path.join(__dirname, 'native', `idn-site-manager.${tag}.node`),
      ];
  for (const file of candidates) {
    tried.push(file);
    if (fs.existsSync(file)) return require(file);
  }
  throw new Error(
    `idn-site-manager: no native addon for ${tag} (looked for ${tried.join(', ')}); ` +
      'build it with impl/scripts/build-napi.sh',
  );
}

const native = loadNative();

/** An answer from the engine's API that isn't a success: its status and words. */
class IdnError extends Error {
  constructor(status, message, body) {
    super(message);
    this.name = 'IdnError';
    this.status = status;
    this.body = body;
  }
}

/** The event stream: `for await (const m of stream)`, plus ack, reject and close. */
class EventStream {
  #native;
  constructor(nativeStream) {
    this.#native = nativeStream;
  }

  /** The next message, or null once the stream has ended. One call at a time. */
  next() {
    return this.#native.next();
  }

  async *[Symbol.asyncIterator]() {
    for (;;) {
      const m = await this.#native.next();
      if (m === null || m === undefined) return;
      yield m;
    }
  }

  /** Items the application's database has committed: they leave the inbox. */
  ack(seqs) {
    return this.#native.ack(Array.isArray(seqs) ? seqs : [seqs]);
  }

  /** An item refused: a dead letter with code and reason; resolves to its number. */
  reject(seq, code, reason) {
    return this.#native.reject(seq, code ?? null, reason ?? '');
  }

  /** Ends the stream; items not acknowledged come again on the next one. */
  close() {
    this.#native.close();
  }
}

const enc = encodeURIComponent;

function query(params) {
  const q = Object.entries(params || {})
    .filter(([, v]) => v !== undefined && v !== null)
    .map(([k, v]) => `${enc(k)}=${enc(String(v))}`)
    .join('&');
  return q ? `?${q}` : '';
}

/** Headers that belong to one hop, never forwarded. */
const HOP_BY_HOP = new Set([
  'connection',
  'keep-alive',
  'proxy-authenticate',
  'proxy-authorization',
  'proxy-connection',
  'te',
  'trailer',
  'transfer-encoding',
  'upgrade',
]);

/** X-Forwarded-For as received, with the peer this server saw added. */
function forwardedFor(req) {
  const got = req.headers['x-forwarded-for'];
  const before = Array.isArray(got) ? got.join(', ') : got || '';
  const peer = req.socket && req.socket.remoteAddress;
  return [before, peer].filter(Boolean).join(', ');
}

/** X-Forwarded-Proto as received; `https` when it came over this server's own TLS. */
/** The longest answer head read from the engine for an upgrade. */
const MAX_ANSWER_HEAD = 64 * 1024;
/** How long a refused upgrade's answer may go quiet before the connection ends. */
const REFUSED_BODY_MS = 250;

function forwardedProto(req) {
  if (req.socket && req.socket.encrypted) return 'https';
  const got = req.headers['x-forwarded-proto'];
  return Array.isArray(got) ? got[0] : got;
}

/** One endpoint: a site of its own (CA, machines, inbox) in this process. */
class Endpoint {
  #native;
  #info = null;
  // The application's sockets handed over (handleUpgrade) and not yet closed.
  #handed = new Set();

  /** Makes the endpoint; `start()` runs it. `Endpoint.open()` does both. */
  constructor(options) {
    this.#native = new native.NativeEndpoint(options);
  }

  /** A started endpoint. */
  static async open(options) {
    const ep = new Endpoint(options);
    await ep.start();
    return ep;
  }

  async start() {
    this.#info = await this.#native.start();
    return this.#info;
  }

  /** linkAddress / linkHost / linkPort, caFingerprint, dataDir, name, running, voice, version. */
  info() {
    return this.#native.info();
  }

  /** Where the machines' link is served on loopback: { host, port }. */
  get linkAddress() {
    const i = this.#native.info();
    return { host: i.linkHost, port: i.linkPort };
  }

  /**
   * A request to the engine's API, in process: resolves to the answer's JSON body (null
   * when empty) for a 2xx status, else rejects with an IdnError carrying `status`.
   */
  async request(method, apiPath, body, opts = {}) {
    const r = opts.file
      ? await this.#native.requestFile(method, apiPath, opts.file)
      : await this.#native.request(method, apiPath, body ?? null, opts.text ?? null);
    return this.#answer(r);
  }

  /** The answer's body for a 2xx status, else an IdnError thrown. */
  #answer(r) {
    if (r.status >= 200 && r.status < 300) return r.body;
    const why = (r.body && r.body.error) || (typeof r.body === 'string' ? r.body : '') || `HTTP ${r.status}`;
    throw new IdnError(r.status, why, r.body);
  }

  /**
   * A request as bytes both ways: `body` a Buffer (or a string, sent as UTF-8), `headers`
   * the caller's (not Authorization). Resolves to { status, headers, body: Buffer }
   * whatever the status.
   */
  requestRaw(method, apiPath, body, headers) {
    const bytes = body == null ? null : Buffer.isBuffer(body) ? body : Buffer.from(String(body));
    return this.#native.requestRaw(method, apiPath, bytes, headers ?? null);
  }

  // ---- the event stream (sidecar §SC.3)

  /** { eventsAfter, stream, window }: the cursor the application kept, and its stream id. */
  stream(opts = {}) {
    return new EventStream(
      this.#native.openStream(opts.eventsAfter ?? null, opts.stream ?? null, opts.window ?? null),
    );
  }

  /** The journal over a plain call: { stream, events_reset, events }. */
  events({ after = 0, limit } = {}) {
    return this.request('GET', `/api/events${query({ after, limit })}`);
  }

  // ---- tokens (idn-site-manager.md §SM.4.4)

  /** { name?, tags?, hours? } → { token, id, name, tags, expires_ms }. */
  mintToken({ name, tags, hours } = {}) {
    return this.request('POST', '/api/tokens', { name, tags: tags ?? {}, hours });
  }
  tokens() {
    return this.request('GET', '/api/tokens');
  }
  withdrawToken(id) {
    return this.request('DELETE', `/api/tokens/${enc(id)}`);
  }

  // ---- machines

  machines() {
    return this.request('GET', '/api/machines');
  }
  revokeMachine(fingerprint) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/revoke`);
  }
  setTags(fingerprint, tags) {
    return this.request('PUT', `/api/machines/${enc(fingerprint)}/tags`, tags);
  }
  /** The machine's recent logs (it must be connected; 15 s). */
  machineLogs(fingerprint) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/logs`);
  }
  rollback(fingerprint) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/rollback`);
  }
  pin(fingerprint, pinned) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/pin`, { pinned: !!pinned });
  }

  // ---- revocations (sidecar §SC.5)

  /** Idempotent, add-only: { added, already, links_open }. */
  applyRevocations(fingerprints) {
    return this.request('POST', '/api/revocations/apply', { fingerprints });
  }
  revocations() {
    return this.request('GET', '/api/revocations');
  }

  // ---- commands (idn-site-manager.md §SM.6.3)

  /** A command to a connected machine: { status, ok, payload }. */
  command(fingerprint, type, payload, { timeoutS } = {}) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/command`, {
      type,
      payload: payload ?? null,
      timeout_s: timeoutS,
    });
  }
  heldCommands() {
    return this.request('GET', '/api/commands');
  }
  cancelCommand(id) {
    return this.request('DELETE', `/api/commands/${enc(id)}`);
  }
  /** Items waiting to go down to one machine (operators). */
  waitingDown(fingerprint) {
    return this.request('GET', `/api/machines/${enc(fingerprint)}/to`);
  }
  /** One waiting item dropped before it goes down (admins). */
  dropDown(fingerprint, id) {
    return this.request('DELETE', `/api/machines/${enc(fingerprint)}/to/${enc(id)}`);
  }

  // ---- the inbox and dead letters (idn-site-manager.md §SM.6.5)

  inbox({ after = 0, limit } = {}) {
    return this.request('GET', `/api/inbox${query({ after, limit })}`);
  }
  inboxDone(seq) {
    return this.request('POST', `/api/inbox/${seq}/done`);
  }
  inboxReject(seq, code, reason) {
    return this.request('POST', `/api/inbox/${seq}/reject`, { code, reason: reason ?? '' });
  }
  deadLetters({ all = false } = {}) {
    return this.request('GET', `/api/dead-letters${query({ all })}`);
  }
  deadLetter(n) {
    return this.request('GET', `/api/dead-letters/${n}`);
  }
  /** An item refused by its id (rather than its seq). */
  refuse(id, code, reason) {
    return this.request('POST', '/api/dead-letters', { id, code, reason: reason ?? '' });
  }
  /** Back into the inbox, as it was, with `retry` = n. */
  retryDeadLetter(n) {
    return this.request('POST', `/api/dead-letters/${n}/retry`);
  }
  resolveDeadLetter(n, note) {
    return this.request('POST', `/api/dead-letters/${n}/resolve`, { note: note ?? '' });
  }

  // ---- module settings (idn-node.md §N.44): scope `machine:<fp>` or `tag:<key>=<value>`

  modules() {
    return this.request('GET', '/api/modules');
  }
  /** `settings`: the TOML text, or an object (written as TOML). */
  putModule(scope, name, settings) {
    const p = `/api/modules/${enc(scope)}/${enc(name)}`;
    return typeof settings === 'string'
      ? this.request('PUT', p, null, { text: settings })
      : this.request('PUT', p, settings);
  }
  removeModule(scope, name) {
    return this.request('DELETE', `/api/modules/${enc(scope)}/${enc(name)}`);
  }

  // ---- storage locations: the places `voiceRecordings` can name

  storageLocations() {
    return this.request('GET', '/api/storage');
  }
  /** { name, remote, limit?, id? } → { ok, id, location }. The application's own call:
   * any folder and any rclone remote (`request()` is held to `storageFolders`). */
  async addStorageLocation(location) {
    return this.#answer(await this.#native.storageRequest('POST', '/api/storage', location));
  }
  /** The fields given; a sign-in left out stays. Another place while it is in use: `moved`. */
  async changeStorageLocation(id, change) {
    return this.#answer(await this.#native.storageRequest('PUT', `/api/storage/${enc(id)}`, change));
  }
  removeStorageLocation(id) {
    return this.request('DELETE', `/api/storage/${enc(id)}`);
  }
  testStorageLocation(id) {
    return this.request('POST', `/api/storage/${enc(id)}/test`);
  }

  // ---- updates (idn-site-manager.md §SM.9)

  releases() {
    return this.request('GET', '/api/releases');
  }
  /** A signed release file (`idn-release make --product example-player …`) from disk. */
  addRelease(file) {
    return this.request('PUT', '/api/releases', null, { file });
  }
  removeRelease(product, version) {
    return this.request('DELETE', `/api/releases/${enc(product)}/${enc(version)}`);
  }
  updates() {
    return this.request('GET', '/api/updates');
  }
  /** { product, version, scope: 'all' | 'machine:<fp>' | 'tag:<k>=<v>', when: 'now' | … }. */
  offerUpdate({ product, version, scope = 'all', when = 'now' }) {
    return this.request('POST', '/api/updates', { product, version, scope, when });
  }

  // ---- the site

  /**
   * ok, version, sidecar, stopping, revocations_*, machines, online, inbox_waiting,
   * inbox_oldest_age_ms, inbox_by_machine, stream_connected.
   */
  health() {
    return this.request('GET', '/api/health');
  }
  site() {
    return this.request('GET', '/api/site');
  }
  /** A consistent copy of the state folder, into one of `snapshotDirs` (sidecar §SC.4). */
  snapshot(dir) {
    return this.request('POST', '/api/snapshot', { path: dir });
  }
  audit({ after = 0, n } = {}) {
    return this.request('GET', `/api/audit${query({ after, n })}`);
  }

  // ---- IDN Voice (option `voice`; idn-site-manager.md §SM.12)

  /**
   * Where phones find Voice: { enabled, urls, latency, talkback }, and `link` (its QUIC on
   * the `quic` port, or on the shared door with `quic: 'shared'`; `link.server_name` the
   * TLS server name to send there) with `quic` set; { enabled: false } when it doesn't run.
   */
  voiceInfo() {
    return this.request('GET', '/api/voice');
  }

  // ---- the machines' link from the application's own HTTP server

  /**
   * Hands a WebSocket upgrade for `/idn/link` (or, with `voice`, `/voice/ws`) to this
   * endpoint: the request's head is written to the engine's loopback port as it came
   * (with X-Forwarded-For carrying the client, and X-Forwarded-Proto `https` when it came
   * over this server's own TLS), and both sockets are joined once the engine has
   * switched protocols. Any other answer is passed on and the connection ended. For
   * Node's `server.on('upgrade', …)`.
   */
  handleUpgrade(req, socket, head) {
    const { host, port } = this.linkAddress;
    if (!port) {
      socket.destroy();
      return;
    }
    const upstream = net.connect({ host, port });
    this.#handed.add(socket);
    socket.once('close', () => this.#handed.delete(socket));
    // An error cuts both; one side closing ends the other gracefully, so what is still
    // buffered for it (a slow client's last frames) is written first, 10 s at most.
    const end = () => {
      socket.destroy();
      upstream.destroy();
    };
    const endGently = (s) => {
      if (s.destroyed) return;
      s.end();
      setTimeout(() => s.destroy(), 10_000).unref();
    };
    upstream.on('error', end);
    socket.on('error', end);
    upstream.on('close', () => endGently(socket));
    socket.on('close', () => (upstream.connecting ? upstream.destroy() : endGently(upstream)));
    upstream.on('connect', () => {
      upstream.setNoDelay(true);
      if (typeof socket.setNoDelay === 'function') socket.setNoDelay(true);
      let headText = `${req.method} ${req.url} HTTP/1.1\r\n`;
      let forwarded = '';
      for (let i = 0; i + 1 < req.rawHeaders.length; i += 2) {
        const name = req.rawHeaders[i];
        const value = req.rawHeaders[i + 1];
        if (/^x-forwarded-for$/i.test(name)) {
          forwarded = forwarded ? `${forwarded}, ${value}` : value;
          continue;
        }
        if (/^x-forwarded-proto$/i.test(name)) continue;
        if (/[\r\n]/.test(name) || /[\r\n]/.test(value)) continue;
        headText += `${name}: ${value}\r\n`;
      }
      const peer = req.socket && req.socket.remoteAddress;
      const xff = [forwarded, peer].filter(Boolean).join(', ');
      if (xff) headText += `X-Forwarded-For: ${xff}\r\n`;
      const proto = forwardedProto(req);
      if (proto && !/[\r\n]/.test(proto)) headText += `X-Forwarded-Proto: ${proto}\r\n`;
      headText += '\r\n';
      upstream.write(headText);
      // Joined only once the engine has switched protocols (101). Any other answer is
      // passed on and the connection ended: nothing the client sends after a refused
      // upgrade may reach the engine past this server.
      let got = Buffer.alloc(0);
      const onAnswer = (chunk) => {
        got = got.length ? Buffer.concat([got, chunk]) : chunk;
        const at = got.indexOf('\r\n\r\n');
        if (at < 0) {
          if (got.length > MAX_ANSWER_HEAD) end();
          return;
        }
        upstream.off('data', onAnswer);
        if (/^HTTP\/1\.[01] 101[ \r]/.test(got.subarray(0, 16).toString('latin1'))) {
          socket.write(got);
          if (head && head.length) upstream.write(head);
          socket.pipe(upstream);
          upstream.pipe(socket);
          return;
        }
        const answerHead = got
          .subarray(0, at)
          .toString('latin1')
          .split('\r\n')
          .filter((l) => !/^(connection|keep-alive):/i.test(l));
        answerHead.push('Connection: close');
        socket.write(`${answerHead.join('\r\n')}\r\n\r\n`);
        socket.write(got.subarray(at + 4));
        // The rest of the answer's body, then the end: the engine keeps its side open,
        // so it is ended here once the body stops coming.
        let quiet = setTimeout(() => endGently(upstream), REFUSED_BODY_MS);
        upstream.on('data', (more) => {
          socket.write(more);
          quiet.refresh();
        });
        quiet.unref();
      };
      upstream.on('data', onAnswer);
    });
  }

  /**
   * Hands a plain HTTP request for `/voice/…` (Voice's API, with `voice`) to this
   * endpoint's loopback port and its answer back, headers as handleUpgrade() sends them.
   * For Node's `server.on('request', …)` or a framework's raw `req` / `res`.
   */
  handleRequest(req, res) {
    const { host, port } = this.linkAddress;
    if (!port) {
      res.writeHead(503, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error: 'the endpoint is not running' }));
      return;
    }
    const headers = {};
    for (const [name, value] of Object.entries(req.headers)) {
      if (HOP_BY_HOP.has(name) || name === 'x-forwarded-for' || name === 'x-forwarded-proto') continue;
      headers[name] = value;
    }
    const xff = forwardedFor(req);
    if (xff) headers['x-forwarded-for'] = xff;
    const proto = forwardedProto(req);
    if (proto) headers['x-forwarded-proto'] = proto;
    // (A router mounted at /voice may strip it from `url`, keeping the whole path in
    // `originalUrl`.)
    const target = req.originalUrl || req.url;
    const upstream = http.request({ host, port, method: req.method, path: target, headers }, (answer) => {
      const back = {};
      for (const [name, value] of Object.entries(answer.headers)) {
        if (!HOP_BY_HOP.has(name)) back[name] = value;
      }
      res.writeHead(answer.statusCode, back);
      answer.pipe(res);
    });
    upstream.on('error', () => {
      if (!res.headersSent) {
        res.writeHead(502, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ ok: false, error: 'the endpoint did not answer' }));
      } else {
        res.destroy();
      }
    });
    // The client gone before the answer ended: the request upstream is cut too.
    res.on('close', () => {
      if (!res.writableFinished) upstream.destroy();
    });
    req.pipe(upstream);
  }

  /**
   * Stops cleanly within 10 s (the sidecar's SIGTERM): resolves to { closed }. The
   * sockets handed over (handleUpgrade) are closed by then: each is ended, what was
   * still buffered for its client written (1 s at most), and destroyed, so the
   * application's HTTP server can close at once whatever the clients do.
   */
  async close() {
    const answer = await this.#native.close();
    await Promise.all([...this.#handed].map(endNow));
    return answer;
  }
}

/** The most a handed-over socket's last bytes are waited for when the endpoint closes. */
const CLOSE_FLUSH_MS = 1000;

/** Ends `socket`, and destroys it once what was buffered is written or the wait ran out. */
function endNow(socket) {
  return new Promise((done) => {
    if (socket.destroyed) {
      done();
      return;
    }
    const cut = () => {
      clearTimeout(late);
      socket.destroy();
      done();
    };
    const late = setTimeout(cut, CLOSE_FLUSH_MS);
    socket.once('close', () => {
      clearTimeout(late);
      done();
    });
    if (socket.writableFinished) {
      cut();
    } else {
      socket.once('finish', cut);
      socket.end();
    }
  });
}

/** A snapshot back into a stopped endpoint's state folder (sidecar §SC.4.2). */
function restoreSnapshot(from, dataDir, { replace = false } = {}) {
  return native.restoreSnapshot(from, dataDir, replace);
}

/**
 * Marks an endpoint's store in Postgres restored, after its database was put back from a
 * backup and before the endpoint starts again (`store`: the endpoint's own store option).
 * Rejects while an endpoint runs on that schema.
 */
function markRestored(store) {
  return native.markRestored(store);
}

/**
 * Opens the QUIC door endpoints in this process may share (`quic: 'shared'`), on UDP
 * `addr`; one at a time. { quicPublic, stun, handshakesPerSite, handshakes }. Resolves to
 * { addr }.
 */
function openDoor(addr, opts) {
  return native.openDoor(addr, opts ?? null);
}

/** Closes the door `openDoor()` opened; rejects while an endpoint uses it. */
function closeDoor() {
  return native.closeDoor();
}

/** Where the engine's log lines go, for the whole process: 'json' (stdout), 'plain' (stderr), 'off'. */
function setLogMode(mode) {
  native.setLogMode(mode);
}

/**
 * IDN's programs folder for the whole process (where Voice finds `idn-codec`), before the
 * first endpoint with `voice` starts. Once: false when it was set already.
 */
function setProgramsDir(dir) {
  return native.setProgramsDir(dir);
}

module.exports = {
  Endpoint,
  EventStream,
  IdnError,
  closeDoor,
  markRestored,
  openDoor,
  restoreSnapshot,
  setLogMode,
  setProgramsDir,
  version: native.version(),
  platformTag,
};
