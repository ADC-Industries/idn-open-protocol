// IDN Site Manager in process (spec/extensions/idn-site-manager-napi.md).
// Field names in answers are the engine's own (snake_case), as the sidecar's HTTP API
// gives them; the options are camelCase.

import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Duplex } from 'node:stream';

export interface EndpointOptions {
  /** The state folder: one per endpoint, on a volume the application backs up. */
  dataDir: string;
  /** The addresses tokens give machines: `wss://tenant.example.com/idn/link`. */
  publicUrls: string[];
  /** Where the link is served for the application to forward `/idn/link` to: a loopback `ip:port` only (default `127.0.0.1:0`). */
  link?: string;
  /** UDP for the link's QUIC upgrade (`0.0.0.0:29206`); off unless set. */
  quic?: string;
  /**
   * Where machines reach the QUIC port: `host:port` addresses (as forwarded, a VPN's), in
   * the order machines try them, at most 8. Put the address most machines reach first.
   * `'*:port'` stands for this endpoint's public address as STUN learns it, with that
   * port (a forwarded port on an address that changes).
   */
  quicPublic?: string[];
  /** STUN servers for hole punching (with `quic` only). */
  stun?: string[];
  /** Machine links wait for the first applyRevocations() after each start (default true). */
  revocationsFirst?: boolean;
  /** Folders snapshot() may write into. */
  snapshotDirs?: string[];
  /** The endpoint runtime's worker threads (default 2). */
  workerThreads?: number;
  /** Its threads for disk work at most (default 32). */
  maxBlockingThreads?: number;
  /** The store in the application's Postgres; the database file in `dataDir` unless set. */
  store?: StoreOptions;
  /**
   * The proxies (IP addresses) in front of the application whose forwarded-address headers
   * (`X-Forwarded-For`, …) are believed, beside loopback (the application's own server, as
   * handleUpgrade() forwards): a machine's address is then the client they saw. Unless set,
   * loopback and the process's `IDN_TRUST_PROXY` (comma-separated addresses).
   */
  trustProxy?: string[];
  /**
   * The name the endpoint's log lines start with (`[name] …`), to tell several endpoints'
   * lines apart. Unless set, its `store.schema` when its store is in Postgres, else the last
   * part of `dataDir`.
   */
  name?: string;
  /**
   * IDN Voice for this endpoint's site (default false): its users, audit and state
   * (`dataDir/voice/`, or the schema `<store.schema>__voice`) are this endpoint's. Served
   * at `/voice` on the link's loopback port (forward it with handleRequest() and
   * handleUpgrade(), behind the application's TLS); its API in process too
   * (`request('GET', '/voice/api/channels')`, the endpoint's key an administrator there).
   * No HTTPS port of its own: handsets use the WebSocket at `/voice/ws` through the
   * application's HTTPS, and with `quic` set Voice's QUIC too (ALPN `idn-voice/1` on that
   * UDP port, its own certificate pinned: voiceInfo()'s `link`). Voice that can't start is
   * logged and voiceInfo() says `enabled: false`; the endpoint runs on.
   */
  voice?: boolean;
}

/** An endpoint's store in Postgres. `dataDir` is still needed (keys and files). */
export interface StoreOptions {
  /** `postgres://user:password@host/database?sslmode=verify-full`, or libpq's key=value words. */
  url: string;
  /** The endpoint's schema (default `idn`): one per endpoint, never shared. */
  schema?: string;
  /** The root CA file (PEM) the server is checked against, when the URL's `sslrootcert` names none. */
  ca?: string;
  /** Make the schema and tables at the start when missing or older (default false). */
  migrate?: boolean;
  /**
   * Seals the state folder's files kept in the database (the site CA's private keys among
   * them) under this key: 32 bytes as 64 hex digits. Rows already there are sealed at the
   * next start. Without the key they were sealed under, start() rejects.
   */
  key?: string;
  /**
   * The key they were sealed under before. Beside a new `key`: sealed again under the new
   * one at the start. Alone: opened and kept unsealed from then on.
   */
  keyOld?: string;
}

export interface EndpointInfo {
  running: boolean;
  /** The name its log lines start with. */
  name: string;
  dataDir: string;
  publicUrls: string[];
  /** `127.0.0.1:41234`: where the machines' link is served (null before start). */
  linkAddress: string | null;
  linkHost: string | null;
  linkPort: number | null;
  caFingerprint: string | null;
  /** The `voice` option: Voice at `/voice` on the link's port. */
  voice: boolean;
  version: string;
}

/**
 * Where phones find an endpoint's Voice (`GET /api/voice`, idn-site-manager.md §SM.12):
 * `{ enabled: false }` while it doesn't run.
 */
export interface VoiceInfo {
  enabled: boolean;
  /**
   * Voice's base addresses (its API under them, its WebSocket at `…/ws`): the process's
   * `IDN_VOICE_URLS` if set, then each of `publicUrls` as `https://HOST/voice`
   * (`ws://` ones as `http://`).
   */
  urls?: string[];
  /** Voice's own HTTPS port and the certificate to pin: never on an endpoint. */
  https?: string;
  cert_sha256?: string;
  /**
   * Voice over the link's QUIC (with `quic`, while the site's `link` setting is on): the
   * UDP port as bound; `addrs`, `host:port` each, as handsets dial them: each `publicUrls`
   * host as the QUIC port is reached from outside where `quicPublic` or the router's
   * mapping names it, else at `port`, then those other outside addresses, the machine's
   * name last; `cert_sha256` the certificate to pin there (`AA:BB:…`, stable across
   * restarts: kept in `dataDir/voice/`).
   */
  link?: { port: number; addrs: string[]; cert_sha256: string };
  latency?: 'standard' | 'low' | 'datagram';
  /** The channels with `talkback` on. */
  talkback?: string[];
}

export type Tags = Record<string, string>;

/** The first message of every stream. */
export interface HelloMessage {
  msg: 'hello';
  stream: string;
  events_after: number;
  events_reset: boolean;
  window: number;
  version: string;
  /** The machine versions this Site Manager works with (sidecar §SC.3.5). */
  compat: { engine: string; min: string; max: string };
  revocations_applied: boolean;
}

/** An inbox item: acknowledge it by `seq` once committed; deduplicate by `id`. */
export interface ItemMessage {
  msg: 'item';
  seq: number;
  id: string;
  machine: string | null;
  name: string | null;
  fingerprint: string;
  /** The machine's tags when the item arrived. */
  tags: Tags;
  op: 'message' | 'values' | 'file';
  type: string;
  version: unknown;
  time_ms: number;
  arrived_ms: number;
  retry?: number;
  payload?: unknown;
  payload_b64?: string;
}

/** The site's journal events this version names (the list is open: newer ones may come). */
export type KnownEvent =
  | 'joined' | 'recovered' | 'revoked' | 'revocations_applied' | 'online' | 'offline'
  | 'dead_letter' | 'linked' | 'version' | 'request' | 'join_requested' | 'join_code_burned'
  | 'clock_unlocked' | 'probe_link' | 'audit' | 'note' | 'compat_changed';

/**
 * A machine's version compatibility changed (`Machine.compat.status`), told once per change:
 * never at a link whose status is the same as before. A machine's first link is told only
 * when its status isn't `ok` (`from` is then `unknown`). Its `level` is `warning` unless
 * `to` is `ok`.
 */
export interface CompatChangedEvent extends EventMessage {
  event: 'compat_changed';
  fingerprint: string;
  machine: string;
  name: string;
  tags: Tags;
  /** The status before, and now. */
  from: CompatStatus;
  to: CompatStatus;
  /** Its version now, and before (null: none given). */
  version: string | null;
  previous_version: string | null;
  /** What to show a person, unless `to` is `ok`. */
  reason: string | null;
}

export type CompatStatus = 'ok' | 'too_old' | 'too_new' | 'unknown';

/**
 * A journal event (the site's one event log, idn-site-manager.md §SM.7.5): keep the last `n`
 * (with the stream id) as the cursor; deduplicate by `id`. The same entry the panel's
 * `/api/events` gives (`type`, `level`, `text`, `at`).
 */
export interface EventMessage {
  msg: 'event';
  n: number;
  /** The journal entry's id. */
  id: string;
  /** An id the event came with (an audit entry's, an alert's; a join request's number), when it had one. */
  ref?: string | number;
  event: KnownEvent | (string & {});
  time_ms: number;
  /** Always `'event'`. */
  type: 'event';
  /** A `request` event's kind (the machine's item type), and a dead letter's. */
  item_type?: string;
  level: 'info' | 'warning' | 'error' | (string & {});
  /** One line for people. */
  text: string;
  /** Seconds since the epoch. */
  at: number;
  [field: string]: unknown;
}

export interface ClosingMessage {
  msg: 'closing';
  reason: string;
}

export interface ErrorMessage {
  msg: 'error';
  error: string;
}

export type StreamMessage = HelloMessage | ItemMessage | EventMessage | ClosingMessage | ErrorMessage;

export interface StreamOptions {
  /** The last event `n` the application handled… */
  eventsAfter?: number;
  /** …and the stream id it came from (another id: the journal from its start). */
  stream?: string;
  /** Items in flight at most (default 64, 1–1000). */
  window?: number;
}

export declare class EventStream implements AsyncIterable<StreamMessage> {
  /** The next message, or null once the stream has ended. One call at a time. */
  next(): Promise<StreamMessage | null>;
  [Symbol.asyncIterator](): AsyncIterator<StreamMessage>;
  /** Items the application's database has committed. */
  ack(seqs: number | number[]): Promise<void>;
  /** An item refused (a dead letter); resolves to the dead letter's number. */
  reject(seq: number, code?: string | null, reason?: string): Promise<number>;
  close(): void;
}

export declare class IdnError extends Error {
  /** The HTTP status the sidecar would have answered (400, 403, 404, 409, 500, 503, …). */
  status: number;
  body: unknown;
}

export interface Token {
  token: string;
  id: string;
  name: string | null;
  tags: Tags;
  expires_ms: number;
}

/** An item waiting to go down to a machine (`waitingDown`). */
export interface WaitingDown {
  /** The item's id (hex). */
  id: string;
  /** Its type (`idn.mqtt` for a publish on the machine's broker). */
  type: string;
  time_ms: number;
  /** Tries so far that it wasn't taken (since the Site Manager started). */
  tries: number;
}

/** A value a machine reports (`health/…`, `node/…`): the newest of the link's and its Node's. */
export interface ReportedValue {
  value: unknown;
  time_ms: number;
  quality: string;
}

/** A machine's record on the link (null in `Machine.link` without one). */
export interface LinkRecord {
  fingerprint: string;
  /** Its name on the link (as enrolled, or as its hello last said). */
  name: string;
  topic: string;
  tags: Tags;
  version: string;
  carrier: string;
  enrolled_ms: number;
  last_seen_ms: number;
  revoked: boolean;
  /** It left the site (its Node's `leave`); absent when not. */
  left?: boolean;
  /** Connected over the link now; null when not. */
  online: null | {
    transport: string;
    address: string;
    since_ms: number;
    clock_offset_ms: number;
    quic_via: string | null;
    quic_error: string | null;
    /** The link's round trip, ms; null until the first answer. */
    rtt_ms: number | null;
    /**
     * The link's figures (idn-link.md §L.4.9), up and down from the machine's side: the
     * traffic it carried in the last sample (kbit/s, not what it could carry), the share
     * of packets lost each way (%, QUIC only), why it counts as slow now (`rtt`, `loss`,
     * `test_up`, `test_down`; empty: it doesn't) and its last link test.
     */
    bandwidth: {
      up_kbps: number | null;
      down_kbps: number | null;
      up_loss_pct: number | null;
      down_loss_pct: number | null;
      sample_ms: number;
      at_ms: number;
      slow: string[];
      slow_since_ms: number | null;
      test: null | {
        state: 'running' | 'done' | 'failed';
        started_ms: number;
        ended_ms: number | null;
        max_bytes: number;
        max_ms: number;
        need_up_kbps: number;
        need_down_kbps: number;
        up: null | LinkTestLeg;
        down: null | LinkTestLeg;
        enough: boolean | null;
        error: string | null;
      };
    };
  };
}

/** One way of a link test, measured where it arrived (idn-link.md §L.4.9). */
export interface LinkTestLeg {
  /** kbit/s; null when too little arrived to say. */
  kbps: number | null;
  bytes: number;
  /** From the first byte to the last. */
  ms: number;
  /** `bytes`: all that was asked arrived (the rate is at least this); `time`: the time was up first. */
  limited_by: 'bytes' | 'time';
}

/**
 * One machine of the site, however it is connected (the LAN trust connection, the link,
 * or both: one entry). `GET /api/machines`, `GET /api/v1/machines`.
 */
export interface Machine {
  fingerprint: string;
  /** Its name now (its Node's, else the link record's, else as enrolled). */
  name: string;
  enrolled_as: string;
  kind: string;
  revoked: boolean;
  /** Its tags: its link record's, else those it was given on the LAN; empty: none. */
  tags: Record<string, string>;
  /** Connected now, one way or the other. */
  online: boolean;
  /** How it is connected now: "trust", "link"; empty when offline. */
  connections: string[];
  /** Its IDN version ("" when not known). */
  version: string;
  /** Its version against this Site Manager's; null without a link record. */
  compat: null | {
    status: CompatStatus;
    machine: string | null;
    engine: string;
    min: string;
    max: string;
    reason: string | null;
  };
  /** Its Node's last report on the trust connection; null without one. */
  node: null | Record<string, unknown>;
  /** Its record on the link; null without one. */
  link: null | LinkRecord;
  /** Its `health/` values, by name. */
  health: Record<string, ReportedValue>;
  /** Its `node/…` values from the link (`node/update`, `node/carrier`, …), by name. */
  node_values: Record<string, ReportedValue>;
  /** The `to/` items kept for it until its link is back. */
  down_waiting: number;
  /** What needs attention on it (empty: nothing), each `{problem, level, text, …}`. */
  attention: Array<{ problem: string; level: string; text: string; [k: string]: unknown }>;
}

export interface Health {
  ok: boolean;
  version: string;
  sidecar: boolean;
  stopping: boolean;
  revocations_first: boolean;
  revocations_applied: boolean;
  machines: number;
  online: number;
  inbox_waiting: number | null;
  /** The age of the oldest item waiting, ms; null when none waits (or the inbox can't be read). */
  inbox_oldest_age_ms: number | null;
  /** Each machine with items waiting, the one whose oldest is oldest first. */
  inbox_by_machine: InboxMachine[];
  stream_connected: boolean;
}

/** One machine's items waiting in the inbox (`Health.inbox_by_machine`). */
export interface InboxMachine {
  fingerprint: string;
  /** Its name on the link; null without a record. */
  name: string | null;
  /** Items not yet acknowledged. */
  waiting: number;
  /** Their size in the inbox, bytes. */
  bytes: number;
  /** The age of its oldest, ms. */
  oldest_age_ms: number | null;
}

export declare class Endpoint {
  constructor(options: EndpointOptions);
  /** Makes and starts an endpoint. */
  static open(options: EndpointOptions): Promise<Endpoint>;
  start(): Promise<EndpointInfo>;
  info(): EndpointInfo;
  readonly linkAddress: { host: string | null; port: number | null };

  /**
   * A request to the engine's API (`/api/…`; with `voice`, Voice's `/voice/api/…` too, as
   * an administrator); rejects with IdnError for a non-2xx status.
   */
  request(method: string, path: string, body?: unknown, opts?: { text?: string; file?: string }): Promise<any>;

  stream(opts?: StreamOptions): EventStream;
  events(opts?: { after?: number; limit?: number }): Promise<{ stream: string; events_reset: boolean; events: EventMessage[] }>;

  mintToken(opts?: { name?: string; tags?: Tags; hours?: number }): Promise<Token>;
  tokens(): Promise<Array<Omit<Token, 'token'> & { created_ms: number; used_by: string | null }>>;
  withdrawToken(id: string): Promise<null>;

  machines(): Promise<Machine[]>;
  revokeMachine(fingerprint: string): Promise<null>;
  setTags(fingerprint: string, tags: Tags): Promise<null>;
  machineLogs(fingerprint: string): Promise<unknown>;
  rollback(fingerprint: string): Promise<null>;
  pin(fingerprint: string, pinned: boolean): Promise<null>;

  applyRevocations(fingerprints: string[]): Promise<{ ok: true; added: number; already: number; links_open: boolean }>;
  revocations(): Promise<unknown[]>;

  command(fingerprint: string, type: string, payload?: unknown, opts?: { timeoutS?: number }): Promise<{ status: number; ok: boolean; payload: string }>;
  heldCommands(): Promise<unknown[]>;
  cancelCommand(id: string): Promise<null>;
  /** Items waiting to go down to one machine (operators). */
  waitingDown(fingerprint: string): Promise<WaitingDown[]>;
  /** One waiting item dropped before it goes down (admins); rejects when it isn't waiting. */
  dropDown(fingerprint: string, id: string): Promise<null>;

  inbox(opts?: { after?: number; limit?: number }): Promise<unknown[]>;
  inboxDone(seq: number): Promise<null>;
  inboxReject(seq: number, code: string | null, reason?: string): Promise<{ ok: true; dead_letter: number }>;
  deadLetters(opts?: { all?: boolean }): Promise<unknown[]>;
  deadLetter(n: number): Promise<Record<string, unknown>>;
  refuse(id: string, code: string | null, reason?: string): Promise<{ dead_letter: number }>;
  retryDeadLetter(n: number): Promise<null>;
  resolveDeadLetter(n: number, note?: string): Promise<null>;

  modules(): Promise<Array<{ scope: string; name: string; toml: string; json: unknown }>>;
  putModule(scope: string, name: string, settings: string | Record<string, unknown>): Promise<unknown>;
  removeModule(scope: string, name: string): Promise<null>;

  releases(): Promise<unknown[]>;
  addRelease(file: string): Promise<unknown>;
  removeRelease(product: string, version: string): Promise<null>;
  updates(): Promise<{ pinned: string[] }>;
  offerUpdate(opts: { product: string; version: string; scope?: string; when?: string }): Promise<{ machines: unknown }>;

  health(): Promise<Health>;
  site(): Promise<Record<string, unknown>>;
  snapshot(dir: string): Promise<Record<string, unknown>>;
  audit(opts?: { after?: number; n?: number }): Promise<unknown[]>;

  /** Where phones find Voice (`voice` option); `{ enabled: false }` without it. */
  voiceInfo(): Promise<VoiceInfo>;

  /**
   * Hands an `/idn/link` WebSocket upgrade (with `voice`, `/voice/ws` too) from the
   * application's HTTP server to this endpoint. X-Forwarded-For gets the peer added;
   * X-Forwarded-Proto is `https` when the request came over this server's own TLS, else
   * as received.
   */
  handleUpgrade(req: IncomingMessage, socket: Duplex, head: Buffer): void;

  /**
   * Hands a plain HTTP request for `/voice/…` from the application's HTTP server to this
   * endpoint's loopback port and its answer back, with the same forwarded headers as
   * handleUpgrade(). The path is `req.originalUrl` when set, else `req.url`: the whole
   * path, `/voice` included.
   */
  handleRequest(req: IncomingMessage, res: ServerResponse): void;

  /**
   * Stops cleanly within 10 s; `closed`: whether the database was closed by then. A start()
   * in progress finishes first (and rejects); a second close() resolves as the first.
   */
  close(): Promise<{ closed: boolean }>;
}

/**
 * Puts a snapshot back into a closed endpoint's state folder (sidecar §SC.4.2): `replace`
 * empties the folder first, else it must be empty. The database gets a new stream id and
 * every unused enrolment token is voided. Resolves to the number of files copied.
 *
 * Rejects, the folder left as it is, while an endpoint on that folder runs, in this
 * process or another, whatever its store (close() it first).
 *
 * For an endpoint whose store is the database file in `dataDir` only. One whose `store` is
 * in Postgres is restored by restoring the database, then markRestored() before the next
 * start: a folder whose database was moved into Postgres
 * (`site.redb.moved` in it) is refused; one whose state was in Postgres from its first
 * start can't be told from the folder, so don't restore a snapshot into it (its files
 * come back from the database at the next start).
 */
export declare function restoreSnapshot(from: string, dataDir: string, opts?: { replace?: boolean }): Promise<number>;
/**
 * Marks an endpoint's store in Postgres restored, once its database was put back from a
 * backup and before the endpoint starts again: at that start the stream gets a new id and
 * every unused enrolment token is voided. `store` is the endpoint's own `store` option (its
 * URL and schema are what count; nothing is made). Rejects while an endpoint runs on that
 * schema, in this process or another (close it first), and for a schema without the
 * store's tables. Marking twice is marking once.
 */
export declare function markRestored(store: StoreOptions): Promise<void>;
export declare function setLogMode(mode: 'json' | 'plain' | 'off'): void;
/**
 * IDN's programs folder for the whole process: where an endpoint's Voice finds
 * `idn-codec` (its channels as sources, its IEM feeds) as it starts; unless set, the
 * folder of Node.js's own executable. Set it before the first endpoint with `voice`
 * starts. Once per process: false when it was set already.
 */
export declare function setProgramsDir(dir: string): boolean;
export declare const version: string;
/** `linux-x64-musl`, `linux-arm64-gnu`, …: the addon file this process loads. */
export declare function platformTag(): string;
