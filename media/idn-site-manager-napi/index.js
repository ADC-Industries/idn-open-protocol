'use strict';
// IDN Site Manager in process (spec/extensions/idn-site-manager-napi.md): the
// loader for the native addon, and the Endpoint and EventStream classes around it. Every
// administration method is a request to the engine's own API (the sidecar's routes, in
// process, no socket), so the rules, checks, audit and errors are the sidecar's.

const fs = require('node:fs');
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

/** One endpoint: a site of its own (CA, machines, inbox) in this process. */
class Endpoint {
  #native;
  #info = null;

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

  /** linkAddress / linkHost / linkPort, caFingerprint, dataDir, running, version. */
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
    if (r.status >= 200 && r.status < 300) return r.body;
    const why = (r.body && r.body.error) || (typeof r.body === 'string' ? r.body : '') || `HTTP ${r.status}`;
    throw new IdnError(r.status, why, r.body);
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

  /** ok, version, sidecar, stopping, revocations_*, machines, online, inbox_waiting, stream_connected. */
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

  // ---- the machines' link from the application's own HTTP server

  /**
   * Hands a WebSocket upgrade for `/idn/link` to this endpoint: the request's head is
   * written to the engine's loopback port as it came (with X-Forwarded-For carrying the
   * client), then both sockets are joined. For Node's `server.on('upgrade', …)`.
   */
  handleUpgrade(req, socket, head) {
    const { host, port } = this.linkAddress;
    if (!port) {
      socket.destroy();
      return;
    }
    const upstream = net.connect({ host, port });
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
        if (/[\r\n]/.test(name) || /[\r\n]/.test(value)) continue;
        headText += `${name}: ${value}\r\n`;
      }
      const peer = req.socket && req.socket.remoteAddress;
      const xff = [forwarded, peer].filter(Boolean).join(', ');
      if (xff) headText += `X-Forwarded-For: ${xff}\r\n`;
      headText += '\r\n';
      upstream.write(headText);
      if (head && head.length) upstream.write(head);
      socket.pipe(upstream);
      upstream.pipe(socket);
    });
  }

  /** Stops cleanly within 10 s (the sidecar's SIGTERM): resolves to { closed }. */
  close() {
    return this.#native.close();
  }
}

/** A snapshot back into a stopped endpoint's state folder (sidecar §SC.4.2). */
function restoreSnapshot(from, dataDir, { replace = false } = {}) {
  return native.restoreSnapshot(from, dataDir, replace);
}

/** Where the engine's log lines go, for the whole process: 'json' (stdout), 'plain' (stderr), 'off'. */
function setLogMode(mode) {
  native.setLogMode(mode);
}

module.exports = {
  Endpoint,
  EventStream,
  IdnError,
  restoreSnapshot,
  setLogMode,
  version: native.version(),
  platformTag,
};
