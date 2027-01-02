'use strict';
// IDN Site Manager in process (spec/extensions/idn-site-manager-napi.md): the
// loader for the native addon, and the Endpoint and EventStream classes around it. Every
// administration method is a request to the engine's own API (the sidecar's routes, in
// process, no socket), so the rules, checks, audit and errors are the sidecar's.

const { randomUUID } = require('node:crypto');
const fs = require('node:fs');
const http = require('node:http');
const net = require('node:net');
const path = require('node:path');
const { pipeline } = require('node:stream');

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

/**
 * The code of a refusal known by its HTTP status alone (an answer with no `code` of its own):
 * the engine's own table (a test of the engine's holds the two together).
 */
function codeOfStatus(status) {
  const known = {
    401: 'not_signed_in',
    403: 'not_allowed',
    404: 'not_found',
    408: 'timeout',
    409: 'conflict',
    410: 'not_found',
    413: 'too_large',
    421: 'not_allowed',
    423: 'not_allowed',
    429: 'too_many',
    501: 'unsupported',
    502: 'outside_failed',
    503: 'not_running',
    504: 'timeout',
    505: 'unsupported',
    507: 'no_room',
  };
  return known[status] || (status >= 400 && status < 500 ? 'bad_request' : 'internal');
}

/**
 * A call refused or failed: `code` for the program to act on, the message for a person.
 * `status` and `body` are the engine's API's answer; 0 and null for one that never reached
 * it (an option refused, the endpoint closed).
 */
class IdnError extends Error {
  constructor(status, message, body, code) {
    super(message);
    this.name = 'IdnError';
    this.code = code || codeOfStatus(status);
    this.status = status;
    this.body = body;
  }
}

/** What parts a native error's code from its words. */
const CODE_END = '\x1f';

/** A native error as an IdnError: its code taken off its words. */
function said(e) {
  if (!(e instanceof Error) || e instanceof IdnError) return e;
  const at = e.message.indexOf(CODE_END);
  if (at >= 0) return new IdnError(0, e.message.slice(at + 1), null, e.message.slice(0, at));
  // An argument of the wrong kind, refused before the addon's own code ran.
  if (/(Expected|InvalidArg)$/.test(String(e.code))) return new IdnError(0, e.message, null, 'bad_request');
  return new IdnError(0, e.message, null, 'internal');
}

/** What the native call `f` gives, its error an IdnError. */
function now(f) {
  try {
    return f();
  } catch (e) {
    throw said(e);
  }
}

/** What the native call `f` resolves to, its error an IdnError. */
async function later(f) {
  try {
    return await f();
  } catch (e) {
    throw said(e);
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
    return later(() => this.#native.next());
  }

  /**
   * Every message until the stream ends. Leaving the loop (`break`, an error in it) closes the
   * stream. (It stayed open with nobody reading: Voice's app data waited for an answer that
   * no one would give, until the object was collected.)
   */
  async *[Symbol.asyncIterator]() {
    try {
      for (;;) {
        const m = await this.next();
        if (m === null || m === undefined) return;
        yield m;
      }
    } finally {
      this.close();
    }
  }

  /** Items the application's database has committed: they leave the inbox. */
  ack(seqs) {
    return later(() => this.#native.ack(Array.isArray(seqs) ? seqs : [seqs]));
  }

  /** An item refused: a dead letter with code and reason; resolves to its number. */
  reject(seq, code, reason) {
    return later(() => this.#native.reject(seq, code ?? null, reason ?? ''));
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

/** What marks a BigInt's digits on their way through JSON.stringify: in no text of a caller's. */
const WHOLE = `whole-${randomUUID()}:`;
const WHOLE_TEXT = new RegExp(`"${WHOLE}(-?\\d+)"`, 'g');

/**
 * `value` as JSON text, as `JSON.stringify` writes it (a `Date` as its text, `toJSON` asked),
 * and a BigInt as the whole number it is. Null for nothing. (Bodies went to the addon as
 * values, which took a `Date` for an empty object.)
 */
function jsonText(value) {
  if (value === undefined || value === null) return null;
  let text;
  try {
    text = JSON.stringify(value, (_, v) => (typeof v === 'bigint' ? `${WHOLE}${v}` : v));
  } catch (e) {
    // (A value that holds itself, a toJSON that throws.)
    throw new IdnError(0, `the body can't be written as JSON: ${e.message}`, null, 'bad_request');
  }
  return text === undefined ? null : text.replace(WHOLE_TEXT, '$1');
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

/**
 * The options each call takes, as index.d.ts lists them (a test of the engine's holds the two
 * together). The addon reads those it knows and passes over the rest, so a misspelled one
 * would do nothing and not be said.
 */
const OPTIONS = {
  EndpointOptions: [
    'dataDir', 'publicUrls', 'link', 'quic', 'quicPublic', 'stun', 'revocationsFirst',
    'snapshotDirs', 'workerThreads', 'maxBlockingThreads', 'store', 'trustProxy', 'name', 'voice',
    'messaging', 'inbox', 'files', 'linkLimits', 'voiceRecordings', 'storageFolders', 'storageRawRclone',
  ],
  StoreOptions: ['url', 'schema', 'ca', 'migrate', 'key', 'keyOld'],
  DoorOptions: ['quicPublic', 'stun', 'handshakesPerSite', 'handshakes'],
  FeaturesChange: ['voice', 'messaging', 'data'],
  OfferUpdateOptions: ['product', 'version', 'to', 'when', 'staged', 'downgrade'],
  RequestOptions: ['text', 'file'],
  StreamOptions: ['eventsAfter', 'stream', 'window'],
  EventsOptions: ['after', 'limit'],
  MintTokenOptions: ['name', 'tags', 'hours', 'waiting'],
  LinkTestOptions: ['needUpKbps', 'needDownKbps'],
  CommandOptions: ['timeoutS'],
  RequestAnswer: ['status', 'payload', 'payloadB64'],
  SendDownOptions: ['retain', 'qos', 'payloadB64'],
  GetFileOptions: ['start', 'end'],
  FileNameOptions: ['name'],
  InboxOptions: ['after', 'limit'],
  DeadLettersOptions: ['all'],
  RemoveStorageLocationOptions: ['force'],
  SiteChange: ['holdDays', 'remoteUnattended', 'linkNeed'],
  UserChange: ['name', 'password', 'role'],
  SnapshotOptions: ['voiceRecordings'],
  AuditOptions: ['after', 'n'],
  RestoreSnapshotOptions: ['replace'],
};

/**
 * Refuses a `given` that is no object; `what` names it and `fields` are those it takes.
 * (The addon refused none or null with JavaScript's own words and the code `internal`, and
 * took a text or a number for an object with nothing set.)
 */
function anObject(what, given, fields) {
  if (given === null || typeof given !== 'object' || Array.isArray(given)) {
    throw new IdnError(0, `${what}: an object is needed (${fields.join(', ')})`, null, 'bad_request');
  }
}

/**
 * Refuses a `file` that is no path; `what` names the method. (With none, `putFile` sent an
 * empty body, which took the kept file's place.)
 */
function aFile(what, file) {
  if (typeof file !== 'string' || file === '') {
    throw new IdnError(0, `${what}: the path of a file is needed`, null, 'bad_request');
  }
}

/**
 * Refuses a `given` that is no object, and an option of it that `kind` doesn't have, naming
 * it after `at`. (One that may be left out is looked at only when it is there.)
 */
function known(kind, given, at = '') {
  anObject(kind, given, OPTIONS[kind]);
  const no = Object.keys(given).find((k) => !OPTIONS[kind].includes(k));
  if (no !== undefined) {
    throw new IdnError(0, `${at}${no}: no such option (${OPTIONS[kind].join(', ')})`, null, 'bad_request');
  }
}

/** One endpoint: a site of its own (CA, machines, inbox) in this process. */
class Endpoint {
  #native;
  #info = null;
  // The application's sockets handed over (handleUpgrade) and not yet closed.
  #handed = new Set();
  // The application's responses being answered (handleRequest) and not yet closed.
  #answering = new Set();

  /** Makes the endpoint; `start()` runs it. `Endpoint.open()` does both. */
  constructor(options) {
    known('EndpointOptions', options);
    if (options.store != null) known('StoreOptions', options.store, 'store.');
    this.#native = now(() => new native.NativeEndpoint(options));
  }

  /**
   * A started endpoint. One that can't start is closed before this rejects. (Nobody held it to
   * close it: its runtime, and what it had opened, stayed until it was collected.)
   */
  static async open(options) {
    const ep = new Endpoint(options);
    try {
      await ep.start();
    } catch (e) {
      await ep.close().catch(() => {});
      throw e;
    }
    return ep;
  }

  /** Once: after a failure close() it and make another. */
  async start() {
    this.#info = await later(() => this.#native.start());
    return this.#info;
  }

  /** linkAddress / linkHost / linkPort, caFingerprint, dataDir, name, running, voice, version. */
  info() {
    return now(() => this.#native.info());
  }

  /** Where the machines' link is served on loopback, as info() says it: `127.0.0.1:41234`. */
  get linkAddress() {
    return this.info().linkAddress;
  }

  /**
   * A request to the engine's API, in process: resolves to the answer's JSON body (null
   * when empty) for a 2xx status, else rejects with an IdnError carrying `status`.
   */
  async request(method, apiPath, body, opts = {}) {
    known('RequestOptions', opts, 'request: ');
    const fromFile = opts.file !== undefined;
    if (fromFile) aFile('request', opts.file);
    const r = await later(() =>
      fromFile
        ? this.#native.requestFile(method, apiPath, opts.file)
        : this.#native.request(method, apiPath, jsonText(body), opts.text ?? null),
    );
    return this.#answer(r);
  }

  /** The answer's body for a 2xx status, else an IdnError thrown. */
  #answer(r) {
    if (r.status >= 200 && r.status < 300) return r.body;
    const why = (r.body && r.body.error) || (typeof r.body === 'string' ? r.body : '') || `HTTP ${r.status}`;
    throw new IdnError(r.status, why, r.body, r.body && r.body.code);
  }

  /**
   * A request as bytes both ways: `body` a Buffer (or a string, sent as UTF-8), `headers`
   * the caller's (not Authorization). Resolves to { status, headers, body: Buffer }
   * whatever the status; an answer over 256 MiB is refused `too_large`.
   */
  requestRaw(method, apiPath, body, headers) {
    const bytes = body == null ? null : Buffer.isBuffer(body) ? body : Buffer.from(String(body));
    return later(() => this.#native.requestRaw(method, apiPath, bytes, headers ?? null));
  }

  // ---- the event stream (sidecar §SC.3)

  /**
   * { eventsAfter, stream, window }: the cursor the application kept, and its stream id. One at
   * a time: a second one ends the first.
   */
  stream(opts = {}) {
    known('StreamOptions', opts, 'stream: ');
    return new EventStream(
      now(() => this.#native.openStream(opts.eventsAfter ?? null, opts.stream ?? null, opts.window ?? null)),
    );
  }

  /** The journal over a plain call: { stream, events_reset, events }. */
  async events(opts = {}) {
    known('EventsOptions', opts, 'events: ');
    const { after = 0, limit } = opts;
    return this.request('GET', `/api/events${query({ after, limit })}`);
  }

  // ---- tokens (idn-site-manager.md §SM.4.4)

  /**
   * { name?, tags?, hours?, waiting? } → { token, id, name, tags, expires_ms, waiting }.
   * `waiting`: the machine that joins with it waits until admitMachine() or refuseMachine().
   */
  async mintToken(opts = {}) {
    known('MintTokenOptions', opts, 'mintToken: ');
    const { name, tags, hours, waiting } = opts;
    return this.request('POST', '/api/tokens', { name, tags: tags ?? {}, hours, waiting: !!waiting });
  }
  tokens() {
    return this.request('GET', '/api/tokens');
  }
  withdrawToken(id) {
    return this.request('DELETE', `/api/tokens/${enc(id)}`);
  }
  /** Everything that waits for a person's answer, the longest waiting first; each with its `kind`. */
  waiting() {
    return this.request('GET', '/api/waiting');
  }
  /** The machine waiting on enrolment token `id` let in (within seconds while it runs). */
  admitMachine(id) {
    return this.request('POST', `/api/tokens/${enc(id)}/admit`);
  }
  /** The machine waiting on enrolment token `id` refused; the token is spent. */
  refuseMachine(id) {
    return this.request('POST', `/api/tokens/${enc(id)}/refuse`);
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
  /** One of its services (`switcher`, `desk`, …) off, then on. */
  restartService(fingerprint, service) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/restart`, { service });
  }
  /** Its name on its screens, `seconds` 1 to 60 (default 10). */
  identify(fingerprint, seconds) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/identify`, { seconds });
  }
  /**
   * A test of its link, answered at once; the result is in the machine's
   * `link.online.bandwidth.test` and a `site_link_tested` event.
   */
  async linkTest(fingerprint, opts = {}) {
    known('LinkTestOptions', opts, 'linkTest: ');
    const { needUpKbps, needDownKbps } = opts;
    return this.request('POST', `/api/machines/${enc(fingerprint)}/link-test`, {
      need_up_kbps: needUpKbps,
      need_down_kbps: needDownKbps,
    });
  }
  /** Its latest values, by name. */
  machineValues(fingerprint) {
    return this.request('GET', `/api/machines/${enc(fingerprint)}/values`);
  }
  /** A message to the person at the machine. */
  chat(fingerprint, text) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/chat`, { text });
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

  /** A command to a connected machine: { status, ok, payload, payload_b64? }. */
  async command(fingerprint, type, payload, opts = {}) {
    known('CommandOptions', opts, 'command: ');
    const { timeoutS } = opts;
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
  /** A machine's `request` event answered: `status` 0 is done; `payload`, or `payloadB64` as bytes. */
  async answerRequest(id, answer = {}) {
    known('RequestAnswer', answer, 'answerRequest: ');
    const { status = 0, payload, payloadB64 } = answer;
    return this.request('POST', `/api/requests/${enc(id)}/answer`, {
      status,
      payload,
      payload_b64: payloadB64,
    });
  }
  /** Published on the machine's own MQTT broker, kept for it while it is away → { id }. */
  async sendDown(fingerprint, topic, payload, opts = {}) {
    known('SendDownOptions', opts, 'sendDown: ');
    const { retain = false, qos, payloadB64 } = opts;
    return this.request('POST', `/api/machines/${enc(fingerprint)}/to`, {
      topic,
      payload: payload ?? null,
      payload_b64: payloadB64,
      retain,
      qos,
    });
  }
  /** Items waiting to go down to one machine (operators). */
  waitingDown(fingerprint) {
    return this.request('GET', `/api/machines/${enc(fingerprint)}/to`);
  }
  /** One waiting item dropped before it goes down (admins). */
  dropDown(fingerprint, id) {
    return this.request('DELETE', `/api/machines/${enc(fingerprint)}/to/${enc(id)}`);
  }

  // ---- large files (idn-link.md §L.9.2)

  files() {
    return this.request('GET', '/api/files');
  }
  /** A kept file as a Buffer, whole or its bytes `start` to `end` (both counted in). */
  async getFile(id, opts = {}) {
    known('GetFileOptions', opts, 'getFile: ');
    const { start, end } = opts;
    const part = start === undefined && end === undefined ? null : { Range: `bytes=${start ?? 0}-${end ?? ''}` };
    const r = await this.requestRaw('GET', `/api/files/${enc(id)}`, null, part);
    if (r.status >= 200 && r.status < 300) return r.body;
    let body = r.body.toString();
    try {
      body = JSON.parse(body);
    } catch {
      // (Not JSON: its text.)
    }
    return this.#answer({ status: r.status, body });
  }
  /** The file at path `file` kept as `id`, streamed from disk → { id, name, size, sha256 }. */
  async putFile(id, file, opts = {}) {
    aFile('putFile', file);
    known('FileNameOptions', opts, 'putFile: ');
    const { name } = opts;
    return this.request('PUT', `/api/files/${enc(id)}${query({ name })}`, null, { file });
  }
  removeFile(id) {
    return this.request('DELETE', `/api/files/${enc(id)}`);
  }
  /** A kept file offered to one machine, which fetches it → { id }. */
  async offerFile(fingerprint, file, opts = {}) {
    known('FileNameOptions', opts, 'offerFile: ');
    const { name } = opts;
    return this.request('POST', `/api/machines/${enc(fingerprint)}/files`, { file, name });
  }

  // ---- remote support (idn-site-manager.md §SM.10)

  /** The screen sessions open now. */
  screens() {
    return this.request('GET', '/api/screens');
  }
  /**
   * { control?, notify?, … } → { session, width, height, ticket, ws }: `ws` is the path of the
   * session's WebSocket, which handleUpgrade() takes, once, within 60 s.
   */
  startScreen(fingerprint, options = {}) {
    return this.request('POST', `/api/machines/${enc(fingerprint)}/screen`, options);
  }
  monitors(fingerprint) {
    return this.request('GET', `/api/machines/${enc(fingerprint)}/monitors`);
  }
  stopScreen(session) {
    return this.request('POST', `/api/screen/${enc(session)}/stop`);
  }

  // ---- the inbox and dead letters (idn-site-manager.md §SM.6.5)

  /** The items waiting, each as the stream gives it (without `msg`). */
  async inbox(opts = {}) {
    known('InboxOptions', opts, 'inbox: ');
    const { after = 0, limit } = opts;
    return this.request('GET', `/api/inbox${query({ after, limit })}`);
  }
  inboxDone(seq) {
    return this.request('POST', `/api/inbox/${enc(seq)}/done`);
  }
  inboxReject(seq, code, reason) {
    return this.request('POST', `/api/inbox/${enc(seq)}/reject`, { code, reason: reason ?? '' });
  }
  async deadLetters(opts = {}) {
    known('DeadLettersOptions', opts, 'deadLetters: ');
    const { all = false } = opts;
    return this.request('GET', `/api/dead-letters${query({ all })}`);
  }
  deadLetter(n) {
    return this.request('GET', `/api/dead-letters/${enc(n)}`);
  }
  /** An item refused by its id (rather than its seq). */
  refuse(id, code, reason) {
    return this.request('POST', '/api/dead-letters', { id, code, reason: reason ?? '' });
  }
  /** Back into the inbox, as it was, with `retry` how many times it was sent again. */
  retryDeadLetter(n) {
    return this.request('POST', `/api/dead-letters/${enc(n)}/retry`);
  }
  resolveDeadLetter(n, note) {
    return this.request('POST', `/api/dead-letters/${enc(n)}/resolve`, { note: note ?? '' });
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
    return this.#answer(await later(() => this.#native.storageRequest('POST', '/api/storage', jsonText(location) ?? 'null')));
  }
  /** The fields given; a sign-in left out stays. Another place while it is in use: `moved`. */
  async changeStorageLocation(id, change) {
    return this.#answer(
      await later(() => this.#native.storageRequest('PUT', `/api/storage/${enc(id)}`, jsonText(change) ?? 'null')),
    );
  }
  /** Refused while something uses it; `force`: removed all the same. */
  async removeStorageLocation(id, opts = {}) {
    known('RemoveStorageLocationOptions', opts, 'removeStorageLocation: ');
    const { force } = opts;
    return this.request('DELETE', `/api/storage/${enc(id)}${query({ force })}`);
  }
  testStorageLocation(id) {
    return this.request('POST', `/api/storage/${enc(id)}/test`);
  }

  // ---- updates (idn-site-manager.md §SM.9)

  releases() {
    return this.request('GET', '/api/releases');
  }
  /** A signed release file (`idn-release make --product example-player …`) from disk. */
  async addRelease(file) {
    aFile('addRelease', file);
    return this.request('PUT', '/api/releases', null, { file });
  }
  removeRelease(product, version) {
    return this.request('DELETE', `/api/releases/${enc(product)}/${enc(version)}`);
  }
  updates() {
    return this.request('GET', '/api/updates');
  }
  /**
   * { product, version, to: 'all' | 'machine:<fp>' | 'tag:<k>=<v>' | [fp, …], when: 'now' |
   * 'restart', staged, downgrade }. `staged` (the default): one machine first, the others once
   * it is well; `false`: all at once. `downgrade`: also to a machine with a newer version
   * installed, which refuses it otherwise. Another option is refused: one left unread that says which
   * machines would send the update to all of them.
   */
  async offerUpdate(opts) {
    known('OfferUpdateOptions', opts, 'offerUpdate: ');
    const { product, version, to = 'all', when = 'now', staged = true, downgrade = false } = opts;
    return this.request('POST', '/api/updates', { product, version, to, when, staged, downgrade });
  }
  /** Stops the staged update under way: the machines not sent it yet aren't. */
  stopUpdate() {
    return this.request('POST', '/api/updates/stop');
  }
  /** The carrying applications' release keys: { keys: [{ product, key }] }. */
  releaseKeys() {
    return this.request('GET', '/api/releases/keys');
  }
  /** All of them set anew: [{ product, key }], `key` 64 hex digits; empty: none. */
  setReleaseKeys(keys) {
    return this.request('PUT', '/api/releases/keys', { keys });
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
  /** { holdDays?, remoteUnattended?, linkNeed? }: those given are changed. */
  async setSite(change = {}) {
    known('SiteChange', change, 'setSite: ');
    const { holdDays, remoteUnattended, linkNeed } = change;
    return this.request('PUT', '/api/site', {
      hold_days: holdDays,
      remote_unattended: remoteUnattended,
      link_need: linkNeed,
    });
  }
  users() {
    return this.request('GET', '/api/users');
  }
  /** { name, password?, role? }: made, or what is given changed. */
  async setUser(user) {
    known('UserChange', user, 'setUser: ');
    const { name, password, role } = user;
    return this.request('POST', '/api/users', { name, password, role });
  }
  removeUser(name) {
    return this.request('DELETE', `/api/users/${enc(name)}`);
  }
  /** What makes the site reachable from off site, tokens left out. */
  remoteAccess() {
    return this.request('GET', '/api/remote-access');
  }
  /** The whole setting; a DDNS or tunnel token left out stays. */
  setRemoteAccess(setting) {
    return this.request('PUT', '/api/remote-access', setting);
  }
  /** How the site is reached from off site now. */
  reach() {
    return this.request('GET', '/api/reach');
  }
  /**
   * A consistent copy of the state folder, into one of `snapshotDirs` (sidecar §SC.4);
   * `voiceRecordings: false` leaves Voice's recordings out.
   */
  async snapshot(dir, opts = {}) {
    known('SnapshotOptions', opts, 'snapshot: ');
    const { voiceRecordings } = opts;
    return this.request('POST', '/api/snapshot', { path: dir, voice_recordings: voiceRecordings });
  }
  async audit(opts = {}) {
    known('AuditOptions', opts, 'audit: ');
    const { after = 0, n } = opts;
    return this.request('GET', `/api/audit${query({ after, n })}`);
  }

  // ---- IDN Voice (options `voice`, `messaging`; idn-site-manager.md §SM.12)

  /**
   * Where phones find Voice: { enabled, urls, features, latency, talkback }, and `link` (its QUIC on
   * the `quic` port, or on the shared door with `quic: 'shared'`; `link.server_name` the
   * TLS server name to send there) with `quic` set; { enabled: false } when it doesn't run.
   */
  voiceInfo() {
    return this.request('GET', '/api/voice');
  }
  /**
   * { voice?, messaging?, data? }: the site's switches while Voice runs, one left out as it is.
   * Resolves to { voice, messaging, data } as they are now; `not_running` when Voice doesn't run.
   */
  async setFeatures(change) {
    known('FeaturesChange', change);
    return later(() => this.#native.setFeatures(change));
  }
  /**
   * The other origins (`https://app.example.com`) whose pages may use Voice, in place of those
   * listed until now, until Voice stops; `not_running` when Voice doesn't run.
   */
  setVoiceOrigins(origins) {
    return later(() => this.#native.setVoiceOrigins(origins));
  }
  /**
   * The answer to a `voice.data` notice (its body's `request`), once; `not_found` when it
   * came too late or was answered already.
   */
  answerData(request, status, payload) {
    return later(() => this.#native.answerData(request, status, payload));
  }
  /**
   * `payload` to every session of the people `keys` connected now → { sessions, push, kept };
   * kept for apps that acknowledge until they have it (`data_keep_s` at most).
   */
  sendData(keys, topic, payload) {
    return later(() => this.#native.sendData(keys, topic, payload));
  }
  /**
   * What became of a push (sendData()'s `push`): [{ push, key, session, state }]; `not_found`
   * when it isn't known any more.
   */
  dataState(push) {
    return later(() => this.#native.dataState(push));
  }
  /** Voice's sessions now: [{ key, session, name, connected }]. */
  voiceSessions() {
    return later(() => this.#native.voiceSessions());
  }

  // ---- the machines' link from the application's own HTTP server

  /**
   * Hands a WebSocket upgrade for `/idn/link` (or, with `voice`, `/voice/ws`), or for a
   * screen session's pictures (startScreen()'s `ws`), to this
   * endpoint: the request's head is written to the engine's loopback port as it came
   * (with X-Forwarded-For carrying the client, and X-Forwarded-Proto `https` when it came
   * over this server's own TLS), and both sockets are joined once the engine has
   * switched protocols. Any other answer is passed on and the connection ended; an endpoint
   * that doesn't run is a 503. For Node's `server.on('upgrade', …)`.
   */
  handleUpgrade(req, socket, head) {
    // Gone before it was handed over: its 'close' doesn't come again.
    if (socket.destroyed) return;
    const { linkHost: host, linkPort: port } = this.info();
    this.#handed.add(socket);
    socket.once('close', () => this.#handed.delete(socket));
    if (!port) {
      socket.on('error', () => socket.destroy());
      refuseUpgrade(socket, NOT_RUNNING);
      return;
    }
    const upstream = net.connect({ host, port });
    // Whether any of an answer was written to the client.
    let answered = false;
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
    upstream.on('error', (e) => {
      if (answered || !socket.writable) {
        end();
        return;
      }
      // (The client was cut without a word, as if its own network had failed.)
      answered = true;
      refuseUpgrade(socket, unanswered(e));
      upstream.destroy();
    });
    socket.on('error', end);
    upstream.on('close', () => endGently(socket));
    socket.on('close', () => (upstream.connecting ? upstream.destroy() : endGently(upstream)));
    upstream.on('connect', () => {
      upstream.setNoDelay(true);
      if (typeof socket.setNoDelay === 'function') socket.setNoDelay(true);
      let headText = `${req.method} ${req.url} HTTP/1.1\r\n`;
      for (let i = 0; i + 1 < req.rawHeaders.length; i += 2) {
        const name = req.rawHeaders[i];
        const value = req.rawHeaders[i + 1];
        // (Both given below, with what this server adds.)
        if (/^x-forwarded-(for|proto)$/i.test(name)) continue;
        if (/[\r\n]/.test(name) || /[\r\n]/.test(value)) continue;
        headText += `${name}: ${value}\r\n`;
      }
      const xff = forwardedFor(req);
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
        answered = true;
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
   * For Node's `server.on('request', …)` or a framework's raw `req` / `res`, before any body
   * parser: a request whose body was read already is answered 500.
   */
  handleRequest(req, res) {
    // Gone before it was handed over: its 'close' doesn't come again.
    if (res.destroyed) return;
    const { linkHost: host, linkPort: port } = this.info();
    this.#answering.add(res);
    res.once('close', () => this.#answering.delete(res));
    const refuse = ({ status, error, code }) => {
      res.writeHead(status, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: false, error, code }));
    };
    if (!port) {
      refuse(NOT_RUNNING);
      return;
    }
    // (The endpoint waited for the bytes the headers promise until the client gave up.)
    const promised = Number(req.headers['content-length']) > 0 || req.headers['transfer-encoding'] !== undefined;
    if (promised && req.readableEnded) {
      refuse({
        status: 500,
        error: "the request's body was read before handleRequest(): call it before any body parser",
        code: 'internal',
      });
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
      // An answer cut in the middle (the endpoint closing) cuts the client's too: it
      // waited for the rest, and the application's server for it.
      pipeline(answer, res, () => {});
    });
    upstream.on('error', (e) => {
      if (!res.headersSent) {
        refuse(unanswered(e));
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
   * Stops cleanly within 10 s (the sidecar's SIGTERM): resolves to { closed }, with `late`
   * (`engine`, `server`) too when one of them ran past its 4 s and was cut, or (`files`)
   * the state folder's last changes didn't all reach the `store`. The sockets
   * handed over (handleUpgrade) are closed by then: each is ended, what was still buffered
   * for its client written (1 s at most), and destroyed; so are the responses of
   * handleRequest(), one whose answer isn't whole cut. The application's HTTP server can
   * close at once whatever the clients do.
   */
  async close() {
    const answer = await later(() => this.#native.close());
    // (What the engine's end did to its answers is seen first.)
    await new Promise((seen) => setImmediate(seen));
    await Promise.all([...[...this.#handed].map(endNow), ...[...this.#answering].map(endAnswer)]);
    return answer;
  }
}

/** What a request handed to an endpoint that doesn't run is answered. */
const NOT_RUNNING = { status: 503, error: 'the endpoint is not running', code: 'not_running' };

/** What a handed-over request is answered when the connection to the engine failed with `e`. */
function unanswered(e) {
  return e && e.code === 'ECONNREFUSED'
    ? NOT_RUNNING
    : { status: 502, error: 'the endpoint did not answer', code: 'outside_failed' };
}

/** Answers the upgrade on `socket` with a refusal, and ends the connection (within 1 s). */
function refuseUpgrade(socket, { status, error, code }) {
  const body = JSON.stringify({ ok: false, error, code });
  socket.end(
    `HTTP/1.1 ${status} ${http.STATUS_CODES[status]}\r\nContent-Type: application/json\r\n` +
      `Content-Length: ${Buffer.byteLength(body)}\r\nConnection: close\r\n\r\n${body}`,
  );
  setTimeout(() => socket.destroy(), CLOSE_FLUSH_MS).unref();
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

/**
 * Ends the response `res`: one whole already is written out (as long as endNow waits), then
 * cut; one that isn't is cut at once, never ended as if it were whole.
 */
function endAnswer(res) {
  return new Promise((done) => {
    if (res.destroyed || res.writableFinished) {
      done();
      return;
    }
    const late = setTimeout(() => res.destroy(), CLOSE_FLUSH_MS);
    res.once('close', () => {
      clearTimeout(late);
      done();
    });
    if (!res.writableEnded) res.destroy();
  });
}

/** A snapshot back into a stopped endpoint's state folder (sidecar §SC.4.2). */
async function restoreSnapshot(from, dataDir, opts = {}) {
  known('RestoreSnapshotOptions', opts, 'restoreSnapshot: ');
  const { replace = false } = opts;
  return later(() => native.restoreSnapshot(from, dataDir, replace));
}

/**
 * Marks an endpoint's store in Postgres restored, after its database was put back from a
 * backup and before the endpoint starts again (`store`: the endpoint's own store option).
 * Rejects while an endpoint runs on that schema.
 */
function markRestored(store) {
  return later(() => {
    known('StoreOptions', store, 'store.');
    return native.markRestored(store);
  });
}

/**
 * Opens the QUIC door endpoints in this process may share (`quic: 'shared'`), on UDP
 * `addr`; one at a time. { quicPublic, stun, handshakesPerSite, handshakes }. Resolves to
 * { addr }.
 */
function openDoor(addr, opts) {
  return later(() => {
    if (opts != null) known('DoorOptions', opts, 'openDoor: ');
    return native.openDoor(addr, opts ?? null);
  });
}

/** Closes the door `openDoor()` opened; rejects while an endpoint uses it. */
function closeDoor() {
  return later(() => native.closeDoor());
}

/** Where the engine's log lines go, for the whole process: 'json' (stdout), 'plain' (stderr), 'off'. */
function setLogMode(mode) {
  now(() => native.setLogMode(mode));
}

/**
 * IDN's programs folder for the whole process (where Voice finds `idn-codec`), before the
 * first endpoint with `voice` starts. Once: false when it was set already.
 */
function setProgramsDir(dir) {
  return now(() => native.setProgramsDir(dir));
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
