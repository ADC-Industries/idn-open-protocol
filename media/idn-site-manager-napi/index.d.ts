// IDN Site Manager in process (spec/extensions/idn-site-manager-napi.md).
// Field names in answers are the engine's own (snake_case), as the sidecar's HTTP API
// gives them; the options are camelCase.

import type { IncomingMessage, ServerResponse } from 'node:http';
import type { Duplex } from 'node:stream';

/** An option not named here is refused (`bad_request`), as one of the wrong kind is. */
export interface EndpointOptions {
  /** The state folder: one per endpoint, on a volume the application backs up. */
  dataDir: string;
  /**
   * The addresses tokens give machines: `wss://tenant.example.com/idn/link` (or `ws://`, on
   * a local network), and `idn://HOST:PORT` for QUIC. Any other is refused.
   */
  publicUrls: string[];
  /** Where the link is served for the application to forward `/idn/link` to: a loopback `ip:port` only (default `127.0.0.1:0`). */
  link?: string;
  /**
   * UDP for the link's QUIC upgrade (`0.0.0.0:29206`), or `'shared'`: the door `openDoor()`
   * opened for the process (taken at `start()`, which rejects when none is open), which this
   * endpoint's machines reach by its site's name. Off unless set.
   */
  quic?: string | 'shared';
  /**
   * Where machines reach the QUIC port: `host:port` addresses (as forwarded, a VPN's), in
   * the order machines try them, at most 8. Put the address most machines reach first.
   * `'*:port'` stands for this endpoint's public address as STUN learns it, with that
   * port (a forwarded port on an address that changes).
   */
  quicPublic?: string[];
  /** STUN servers for hole punching (with `quic` only). Not with `quic: 'shared'` (the door's). */
  stun?: string[];
  /** Machine links wait for the first applyRevocations() after each start (default true). */
  revocationsFirst?: boolean;
  /** Folders snapshot() may write into. */
  snapshotDirs?: string[];
  /** The endpoint runtime's worker threads (default 2, held to 1–16). */
  workerThreads?: number;
  /** Its threads for disk work at most (default 32, held to 4–512). */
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
   * UDP port, its own certificate pinned: voiceInfo()'s `link`). With `quic: 'shared'`
   * Voice's QUIC is on the process's door, reached by handsets that send the site's name
   * (voiceInfo()'s `link.server_name`) as the TLS server name. Voice that can't start is
   * logged and voiceInfo() says `enabled: false`; the endpoint runs on.
   *
   * Voice runs when `voice` or `messaging` is true. The two are what the site starts with:
   *
   * | Given | At the first start |
   * |---|---|
   * | neither, or both false | Voice doesn't run |
   * | `voice: true` | voice and messaging on |
   * | `messaging: true` | messaging only |
   * | `voice: true, messaging: false` | voice only |
   *
   * setFeatures() (or `POST /voice/api/settings`) changes them while it runs. At a later
   * start an option counts only where it differs from the one Voice last started with, so a
   * change made meanwhile outlives a restart with the same options.
   *
   * `'elsewhere'`: voice and messaging on (`messaging: false`: voice only), run by the program
   * `idn-voice-server` on the same `dataDir`, so that talks, calls and phones stay while this
   * endpoint restarts. That program takes the two from this endpoint when either starts, as the
   * table says. `/voice` on this endpoint's port goes on working: what comes there is
   * passed on, and so are setFeatures(), setVoiceOrigins(), voiceSessions() and app data; each
   * is refused with `not_reached` (503) while the Voice server doesn't answer. `GET /api/voice`
   * says where Voice is once its program has told it: `urls`, `link`, and `local`, the address on
   * this machine whose `/api/…` takes the endpoint's API key.
   */
  voice?: boolean | 'elsewhere';
  /**
   * Text messages in IDN Voice (default: as `voice`). True without `voice`: Voice runs with
   * messages alone: no talk, call, recording or feed; sign-in, presence and SOS as always.
   * False with `voice`: no text is sent or read (those kept stay kept). See `voice` for
   * when it counts.
   */
  messaging?: boolean;
  /**
   * The inbox, the dead letters, what goes down and the tokens kept. Left out: the defaults.
   * Unlike the options around it, the keys inside are snake_case, as in the tenants file.
   * A key that isn't one of these is refused by the constructor; a value out of range by
   * start(), naming it (`inbox.max_items: 0: items, 1 to …`).
   */
  inbox?: InboxLimits;
  /** The large files over the link and the file store. Keys snake_case; left out: the defaults. */
  files?: FileLimits;
  /**
   * The machine links' limits (`link` is the loopback address, so this is `linkLimits`).
   * Keys snake_case; left out: the defaults.
   */
  linkLimits?: LinkLimits;
  /**
   * Where Voice's recordings are kept. Left out: `{ store: 'database' }`. Checked whole by
   * the constructor (a store it doesn't know, a key it doesn't know, no location named:
   * refused, naming it, `voiceRecordings.location: …`). Changed later, the
   * recordings made before stay where they were put and are still played, and removed, there:
   * each notes its location and folder (`place` in Voice's `GET /api/recordings`; keep the
   * location in the list). With `store` set and a change from `database`, the store keeps its
   * copy of the recordings made until then: they still play after a start on an empty state
   * folder. Recordings of a version that noted no
   * place (`object` there, `place` null) are looked for in the store in use at each start and
   * noted once found: start once with each location and folder they were made in.
   */
  voiceRecordings?: VoiceRecordingsOptions;
  /**
   * The folders (full paths) a storage location of kind `folder` may lie in when it is made or
   * changed through `request()` or `requestRaw()` (`/api/storage`), and a `ca` file one names.
   * Left out or empty: no folder locations that way (403). Links and `..` are followed first.
   * `addStorageLocation()` and `changeStorageLocation()` are the application's own calls and
   * take any folder: don't pass them what a tenant typed without a check of your own.
   */
  storageFolders?: string[];
  /** Whether a location made that way may be a raw rclone remote (kind `rclone`). Default `false`. */
  storageRawRclone?: boolean;
}

/** Where Voice's recordings are kept (`EndpointOptions.voiceRecordings`). */
export interface VoiceRecordingsOptions {
  /**
   * Left out: as it was (`database` at first). `database`: files in the state folder, copied
   * into the store with the other state files (with `store` set; else the folder is the
   * store). `location`: a storage location of this endpoint (`addStorageLocation`: a folder,
   * an S3-compatible store, an SMB share, a Google Drive, …): each recording is sent there
   * as an Ogg Opus file once its talk ended, and its file removed once the location has it.
   * While the location can't be reached, or isn't set up yet, recordings wait in the state
   * folder and are tried again (`Health.voice_recordings`). A location changed later is
   * followed at once, with no restart.
   *
   * The files are named `<folder>/<site>/<yyyy-mm-dd>/<channel or "direct">/<HHMMSS>-<who>-<id>.opus`
   * (UTC), `who` the talker's stable id (`person-…`, `driver-…`, `handset-…`; a site user's
   * name), never a display name; each part lower case letters, digits, `-`, `_` and `.`.
   */
  store?: 'database' | 'location';
  /** The storage location's id, for `location` (needed then; this and the rest below refused with `database`). */
  location?: string;
  /** The folder in the location (default `voice`; empty: its top). */
  folder?: string;
  /** The site's part of the names; default the site CA's fingerprint's first 16 hex digits. */
  site?: string;
  /** Recordings sent at once, 1 to 16 (default 2). */
  uploads?: number;
  /** The first wait after a failure, seconds, 1 to 3600 (default 5); each next one twice the last. */
  retryMinS?: number;
  /** The longest wait between tries, seconds, up to 86400 (default 300). */
  retryMaxS?: number;
  /** The longest one recording's sending, reading or removal may take, seconds, 5 to 3600 (default 120). */
  timeoutS?: number;
  /**
   * Tries of one recording's removal, 1 to 100 (default 3): a store with versioning or an
   * object lock may refuse it; after the last the file is left there for good
   * (`Health.voice_recordings.delete_failed`). A location out of reach, or one that
   * refuses the sign-in, counts as no try: the removal is owed until it is done (`delete_waiting`). The recording's entry goes at once either way.
   */
  deleteTries?: number;
  /**
   * How transcripts of recordings are made on request (Voice's
   * `POST /api/recordings/{id}/transcript`): by whisper on this machine, from models put
   * in a folder beforehand (`ggml-NAME.bin`; nothing is downloaded for a transcript).
   */
  transcripts?: VoiceTranscriptsOptions;
}

/** How Voice's transcripts are made (`VoiceRecordingsOptions.transcripts`). */
export interface VoiceTranscriptsOptions {
  /**
   * The folder the models are read from. Unset: `models` in the state folder. The
   * store's copy of the state folder leaves the models' folder out.
   */
  modelsDir?: string;
  /**
   * The program whisper runs in, at the lowest priority, so a transcript never takes
   * the processor from this process: an `idn` program built from the same release.
   * Unset: looked for in the programs folder (`setProgramsDir`). None found and
   * `inProcess` off: each transcript job fails saying so.
   */
  worker?: string;
  /**
   * `true`: whisper runs inside this process on threads of its own, at normal priority,
   * with no worker program. Default `false`.
   */
  inProcess?: boolean;
  /**
   * The CPU threads one transcript job uses, in the worker or in this process.
   * Default `0`: all but two.
   */
  threads?: number;
}

/** Where a storage location is (`StorageLocationSettings.remote`), with its sign-in. */
export type StorageRemote =
  | {
      kind: 'folder';
      /** A folder on this machine (a full path). */
      path: string;
      /**
       * The mounted share the folder is on (an NFS or other mount; `path` is inside it).
       * Given, nothing is written or read while that share isn't mounted, instead of files
       * landing on the disk under the mount. In a change: `null` clears it; left out, it stays
       * while `path` is inside it.
       */
      mount?: string | null;
      /**
       * `true`: the folder is made when it isn't there, at the first file sent (and only once
       * `mount`, if given, is mounted). Default `false`: a folder that isn't there is an
       * error (a disk not attached).
       */
      create?: boolean;
    }
  | {
      kind: 's3';
      /** The service's address: `https://s3.example.com` (`http://` for one on the site's own network); none: Amazon's. */
      endpoint?: string;
      /** The region requests are signed for (Garage's own setting, often `garage`). */
      region?: string;
      bucket: string;
      /** A folder in the bucket; default its top. */
      path?: string;
      access_key: string;
      secret_key: string;
      /** Path-style addresses (`https://host/bucket/key`); default: with an `endpoint`. */
      path_style?: boolean;
      /** A PEM file of the authority the service's certificate is checked against (beside the system's). */
      ca?: string;
      /** rclone's name for the service (`Minio`, `Wasabi`, `Other`, …). */
      provider?: string;
    }
  | {
      kind: 'smb';
      /** The server's name or address. */
      host: string;
      /** Default 445. */
      port?: number;
      /** A server that takes guests: `guest`, with no `pass`. */
      user: string;
      pass?: string;
      /** Default the server's own (`WORKGROUP`). */
      domain?: string;
      share: string;
      /** A folder in the share; default its top. */
      path?: string;
    }
  | {
      kind: 'drive';
      /**
       * A person's Google Drive sign-in rclone gave (JSON text): what IDN made in their
       * Drive is reachable. Give this or `service_account`, not both.
       */
      token?: string;
      /**
       * A Google service account's key: the text of its JSON key file (`"type":
       * "service_account"`, with its `client_email` and `private_key`). It sees what is
       * shared with that account (a folder, or a shared drive it is a member of), with no
       * sign-in by a person. Give this or `token`, not both.
       */
      service_account?: string;
      /** A Google client of your own (better limits); default rclone's. Not used with `service_account`. */
      client_id?: string;
      client_secret?: string;
      /** The folder in the Drive; default `IDN`. */
      folder?: string;
      /**
       * The ID of a shared drive the folder is in (letters, digits, `-` and `_`); default
       * none: the signed-in person's own Drive. A service account has no storage of its
       * own at Google, so give it a shared drive it is a member of.
       */
      shared_drive?: string;
    }
  | {
      kind: 'rclone';
      /** Any rclone remote, as rclone writes one (`:sftp,host=…:path`, or `name:path` of one it has set up). */
      fs: string;
    };

/**
 * What a change of a storage location gives of its `remote` (`changeStorageLocation`): only the
 * settings to change, `null` to clear an optional one; for another `kind`, all of them.
 */
export interface StorageRemoteChange {
  kind?: StorageRemote['kind'];
  /** `folder`: its path. Others: the folder in the bucket or share; `null`: its top. */
  path?: string | null;
  mount?: string | null;
  create?: boolean | null;
  endpoint?: string | null;
  region?: string | null;
  bucket?: string;
  path_style?: boolean | null;
  ca?: string | null;
  provider?: string | null;
  host?: string;
  port?: number | null;
  user?: string;
  domain?: string | null;
  share?: string;
  /** `null`: the Drive's `IDN`. */
  folder?: string | null;
  shared_drive?: string | null;
  client_id?: string | null;
  fs?: string;
  /** The secrets: `null` is the same as left out. */
  pass?: string | null;
  access_key?: string | null;
  secret_key?: string | null;
  token?: string | null;
  service_account?: string | null;
  client_secret?: string | null;
  /** As a location is shown (`StorageLocation.remote`): not read. */
  [setting: string]: unknown;
}

/** A storage location as it is given (`addStorageLocation`). */
export interface StorageLocationSettings {
  /** For people; one of its own. */
  name: string;
  /** Where it is, with its sign-in. The sign-in is kept sealed, and never shown again, logged or in an error. */
  remote: StorageRemote;
  /** Its speed limit on this machine, as rclone writes one (`10M`: 10 MiB/s; `5M:20M`: sending, fetching); default none. */
  limit?: string;
  /** Only for a location entered again whose id the settings still name; default a new one. */
  id?: string;
}

/** A storage location as it is shown: never its sign-in. */
export interface StorageLocation {
  id: string;
  name: string;
  remote: { kind: string; [setting: string]: unknown };
  scope: 'site' | 'machine';
  limit: string;
  health?: StorageHealth;
  [field: string]: unknown;
}

/** How a storage location does on this machine, whatever uses it. */
export interface StorageHealth {
  state: 'ok' | 'never_used' | 'no_location' | 'failing' | 'not_mounted' | 'not_there' | 'refused' | (string & {});
  /** Who uses it (`voice recordings`). */
  used_by: string[];
  [field: string]: unknown;
}

export interface InboxLimits {
  /** The most items one machine has in the inbox, at least 1 (default 100000). */
  max_items?: number;
  /** The most MiB one machine has in the inbox, at least 1 (default 512). */
  max_mb?: number;
  /** The most dead letters kept for one machine, at least 1 (default 1000). */
  dead_max_per_machine?: number;
  /** Days a dead letter is kept after it was last refused, 1 to 3650 (default 30). */
  dead_max_days?: number;
  /** Seconds before a message nothing on the machine took goes down again, at least 1 (default 30). */
  downlink_retry_s?: number;
  /** Tries of an item sent down before it is a dead letter, at least 1 (default 10). */
  downlink_tries?: number;
  /** Days an enrolment token is kept after it ran out, 0 to 3650 (default 30). */
  tokens_kept_days?: number;
  /**
   * Voice's live notices held for the stream's reader, 16 to 65536 (default 1024, taken up
   * to a power of two); past it the oldest go (`Health.voice_notices_dropped`). An SOS's
   * have as much room of their own.
   */
  voice_notices?: number;
  /** One machine's requests waiting for an answer at once, 1 to 256 (default 16). */
  requests_max?: number;
  /** One machine's retained values, 1 to 1000000 (default 10000). */
  values_max?: number;
  /** Ids of one machine's items kept to tell a repeat by, 1000 to 100000000 (default 1000000). */
  seen_max?: number;
}

export interface FileLimits {
  /** The largest file over the link, GiB, at least 1 (default 16). */
  max_gb?: number;
  /** The file store in all, GiB, at least 1 (default 100). */
  store_max_gb?: number;
  /**
   * Percent of the store one machine's files may hold, those kept from it and those it offered
   * that aren't fetched yet together, 1 to 100 (default 50).
   */
  machine_share?: number;
  /** Bytes per second at most for files each way, at least 65536; left out: no cap. */
  rate?: number;
  /** Fetches at once per machine's link each way, at least 1 (default 4). */
  fetches?: number;
}

export interface LinkLimits {
  /** Machine links open at once from one remote address; 0: no limit (default 128). */
  per_address?: number;
  /** The prefix length IPv6 addresses are counted by, 32 to 128 (default 64). */
  ipv6_block?: number;
  /** Seconds between samples of each machine link's figures, 2 to 300 (default 10). */
  sample_s?: number;
  /** The most MiB one way of a link test sends, 1 to 1024 (default 16). */
  test_mb?: number;
  /** The longest one way of a link test sends, ms, 200 to 30000 (default 5000). */
  test_ms?: number;
  /** A link test is refused while the link carried more than this, kbit/s; 0: never refused (default 2000). */
  test_busy_kbps?: number;
  /** Open streams per machine's link at most, at least 1 (default 64). */
  stream_max?: number;
  /** Seconds a stream with no bytes either way lasts, at least 10 (default 1800). */
  stream_idle_s?: number;
}

/** An endpoint's store in Postgres. `dataDir` is still needed (keys and files). */
export interface StoreOptions {
  /** `postgres://user:password@host/database?sslmode=verify-full`, or libpq's key=value words. */
  url: string;
  /** The endpoint's schema (default `idn`): one per endpoint, never shared. */
  schema?: string;
  /** The root CA file (PEM) the server is checked against, when the URL's `sslrootcert` names none. */
  ca?: string;
  /**
   * Make the schema and tables at the start when missing or older (default false: the
   * application runs `core/idn-store/migrations/postgres/*.sql` in the schema first). With
   * `voice` or `messaging`, Voice's schema `<schema>__voice` is made with it; with `migrate`
   * off, run the SQL in that one too, or Voice doesn't start (`Health.voice_error`).
   */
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
  /** Voice at `/voice` on the link's port: the option `voice` or `messaging` is on. */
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
   * restarts: kept in `dataDir/voice/`); `server_name` the TLS server name handsets send
   * there (the site's name, `<32 hex>.site.idn`): on a shared door (`quic: 'shared'`) it
   * picks this endpoint's Voice, and a handset that sends another reaches none.
   */
  link?: { port: number; addrs: string[]; cert_sha256: string; server_name?: string };
  /** What is on for the site now. */
  features?: VoiceFeatures;
  latency?: 'standard' | 'low' | 'datagram';
  /** The channels with `talkback` on. */
  talkback?: string[];
  /**
   * With `voice: 'elsewhere'`: true, and all of the above is what the Voice server last said
   * of itself (`enabled` false: it never did). `urls`: this endpoint's public ones too, where
   * `/voice` is passed on.
   */
  elsewhere?: boolean;
  /**
   * With `voice: 'elsewhere'`: where programs on this machine reach Voice over plain HTTP
   * (`http://127.0.0.1:PORT/voice`): its administrators' API under `/api/…`, with the
   * endpoint's API key as `Authorization: Bearer`. Port 29205 unless the Voice server's
   * `IDN_VOICE_LOCAL_PORT` sets another, or another program has it (a free one then).
   */
  local?: string;
}

/** What is switched on for the site in IDN Voice (its settings `voice_on`, `messaging_on` and `data_on`). */
export interface VoiceFeatures {
  /** Talks, calls, feeds and recordings. */
  voice: boolean;
  /** Text messages. */
  messaging: boolean;
  /** App data: `voice.data` requests and sendData(). On unless switched off, whatever the other two are. */
  data: boolean;
}

/**
 * One of Voice's sessions (`voiceSessions()`). `session` is its number while Voice runs (a
 * restart begins again); `connected` false: its connection is gone and it may still resume.
 */
export interface VoiceSession {
  /** The person's key (`person:U17`), as sendData() takes it. */
  key: string;
  session: number;
  name: string;
  connected: boolean;
}

/** What setFeatures() changes; one left out stays as it is. */
export interface FeaturesChange {
  voice?: boolean;
  messaging?: boolean;
  data?: boolean;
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
  /** How many times it was sent again (retryDeadLetter()); absent: never. */
  retry?: number;
  /** The payload when it is JSON; else its bytes in `payload_b64`. */
  payload?: unknown;
  payload_b64?: string;
}

/** An item waiting in the inbox, as `inbox()` lists it: the stream's own form of it. */
export type InboxItem = Omit<ItemMessage, 'msg'>;

/**
 * The site's journal events this version names (the list is open: newer ones may come, and a
 * machine's programs have their own, passed on with `app`). One name for each thing that
 * happens; an outage's end is its event again with `over: true`.
 */
export type KnownEvent =
  // Machines: `online` with a machine's first connection (LAN or link), `offline` with the end
  // of its last. A WebSocket link that ends is waited for a second: a machine linked again by
  // then has neither event (machines() shows it away meanwhile).
  | 'online' | 'offline' | 'joined' | 'left' | 'revoked' | 'linked' | 'recovered'
  | 'revocations_applied' | 'compat_changed'
  // Joining and pairing.
  | 'join_requested' | 'join_cancelled' | 'join_failed' | 'join_withdrawn' | 'join_denied'
  | 'join_refused'
  | 'join_code_used' | 'join_code_expired' | 'join_code_burned' | 'join_code_wrong'
  | 'join_passphrase_wrong' | 'passphrase_join_off'
  | 'join_waiting' | 'join_waiting_ended' | 'key_requested' | 'key_request_cancelled'
  // Messages of the machines.
  | 'request' | 'dead_letter' | 'inbox_full'
  // What is wrong (and, with `over`, right again).
  | 'site_link_slow' | 'site_link_tested' | 'clock_unlocked' | 'clock_offset' | 'link_down'
  | 'link_slow' | 'stream_loss' | 'service_failed' | 'update_failed' | 'update_rolled_back'
  | 'site_backup_failed' | 'cloud_backup_failed' | 'cloud_backup_overdue'
  | 'cloud_backup_restored' | 'cloud_backup_restore_failed' | 'cloud_backup_verified'
  | 'cloud_backup_verify_failed' | 'storage_location_failed' | 'voice_failed'
  // A machine past what one machine may have, or with another one's name.
  | 'requests_limit' | 'audit_limit' | 'values_limit' | 'files_limit' | 'name_taken'
  // An entry without a name of its own (a program's plain alert, with `app`).
  | 'note';

/**
 * A machine's version compatibility changed (`Machine.compat.status`), told once per change:
 * never at a link whose status is the same as before. A machine's first link is told only
 * when its status is neither `ok` nor `unknown` (`from` is then `unknown`). Its `level` is
 * `warning` unless `to` is `ok`.
 */
export interface CompatChangedEvent extends EventMessage {
  event: 'compat_changed';
  fingerprint: string;
  machine: string | null;
  name: string;
  tags: Tags;
  /** The status before, and now. */
  from: CompatStatus;
  to: CompatStatus;
  /** Its version now, and before (null: none given). */
  version: string | null;
  previous_version: string | null;
  /** This Site Manager's version, and the machine versions it works with. */
  engine: string;
  min: string;
  max: string;
  /** What to show a person, unless `to` is `ok`. */
  reason: string | null;
}

/**
 * A machine's program asks the application something: answer with
 * `answerRequest(m.request, …)` by `expires_ms` (60 s after it came), or the machine is told
 * that no answer came in time.
 */
export interface RequestEvent extends EventMessage {
  event: 'request';
  /** The request's id, which answerRequest() takes (`id` is the journal entry's). */
  request: string;
  /** Its kind, as the machine's program named it. */
  item_type: string;
  /** What it asks when that is JSON; else its bytes in `payload_b64`. */
  payload?: unknown;
  payload_b64?: string;
  /** The payload was too large for an event and isn't in it (never at an endpoint, which refuses such a request to the machine). */
  payload_cut?: boolean;
  /** With `payload_cut`: how many bytes it has. */
  payload_bytes?: number;
  expires_ms: number;
  /** The machine: its topic name, name and fingerprint. */
  machine: string;
  name: string;
  fingerprint: string;
}

/**
 * An item was refused (by the application, or a machine that wouldn't take it):
 * `deadLetter(m.dead_letter)` has it, retryDeadLetter() sends it again.
 */
export interface DeadLetterEvent extends EventMessage {
  event: 'dead_letter';
  /** The dead letter's number. */
  dead_letter: number;
  /** The refused item's id (`id` is the journal entry's). */
  item_id: string;
  item_type?: string;
  machine: string | null;
  /** The machine's fingerprint and name, where the machine is known. */
  fingerprint?: string;
  name?: string;
  code: string | null;
  reason: string;
  by: string;
  /** How many times it was refused, and sent again. */
  times: number;
  retries: number;
  /** An item that was going down to its machine. */
  down: boolean;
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
  /** An id the event came with (an audit entry's, an alert's; a join request's or a storage location's), when it had one. */
  ref?: string | number;
  event: KnownEvent | (string & {});
  time_ms: number;
  /** Always `'event'`. */
  type: 'event';
  /** A `request` event's kind (the machine's item type), and a dead letter's. */
  item_type?: string;
  level: 'ok' | 'info' | 'warning' | 'error' | (string & {});
  /** One line for people. */
  text: string;
  /** Seconds since the epoch. */
  at: number;
  [field: string]: unknown;
}

/**
 * The stream has ended: nothing follows. `taken_over`: another stream() of this endpoint began
 * (opening one again would end that one); `stopping`: the endpoint stops.
 */
export interface ClosingMessage {
  msg: 'closing';
  cause: 'taken_over' | 'stopping';
  /** The same in words. */
  reason: string;
}

/**
 * The stream failed and has ended (the store doesn't answer, say): nothing follows, though the
 * endpoint runs on. Open another with the last event's `n` and the stream's id, waiting a
 * little longer before each try; items not acknowledged come again.
 */
export interface ErrorMessage {
  msg: 'error';
  error: string;
  code: RefusalCode | (string & {});
}

/** Voice's notices on the stream (`VoiceMessage.type`). */
export type VoiceNoticeType =
  | 'voice.sos' | 'voice.sos_realert' | 'voice.sos_ack' | 'voice.talk_start' | 'voice.talk_end'
  | 'voice.message' | 'voice.presence' | 'voice.data' | 'voice.session' | 'voice.data_delivered'
  | 'voice.transcript';

/**
 * One of Voice's live notices (with `voice`): an SOS, its re-alert and acknowledgement, a
 * talk's start and end, a message in a channel, who is on (sent when it changes). `body` is
 * exactly what Voice publishes on the site's MQTT for it (docs/VOICE-CLIENT.md §10). Not
 * journaled, nothing to acknowledge, and never sent again: a stream that connects later gets
 * none of those before it, so read `GET /voice/api/presence` and `GET /voice/api/sos` for the
 * state at its start. A reader that falls behind by more than the room
 * (`inbox.voice_notices`, 1024) loses the oldest (`Health.voice_notices_dropped`); an SOS,
 * its re-alert and acknowledgement have as much room of their own, so talk never pushes one
 * out.
 *
 * `voice.data`, `voice.session` and `voice.data_delivered` (app data) are on this stream alone,
 * not on MQTT; their bodies are `VoiceDataBody`, `VoiceSessionBody` and `VoiceDeliveredBody`.
 */
export interface VoiceMessage {
  msg: 'voice';
  type: VoiceNoticeType | (string & {});
  /**
   * `voice.sos`, `voice.sos_realert`: `{event, id, handset: {id, name} | null,
   * person: {id, name, key} | null, from, driver, first_ms, time_ms, position: {lat, lon} |
   * null, text, count}` (a handset's or a person's, the other null); `voice.sos_ack`:
   * `{event, id, handset, person, from, by, time_ms}`; `voice.talk_start`,
   * `voice.talk_end`: `{event, from, key, target: {channel, channel_id} | {all} | {user} |
   * {call}, handset?, why (end), time_ms}`, and in a dispatch line `conversation` and
   * `conversation_name` (the driver's key and name, null for an announcement; `target` has
   * the `user` a dispatcher named too); `voice.message`: a MESSAGE `{seq, conv, from, text,
   * time_ms, handset?, from_id?, conversation?, conversation_name?}`; `voice.presence`: `{users, handsets, people, time_ms}`, each
   * handset and person with `dispatch` (whether they have that permission);
   * `voice.transcript`: a recording's transcript begun, further or ended, `{event, job, id
   * (the recording), language, model, state, progress, error, by, time_ms}`.
   */
  body: Record<string, unknown>;
}

/**
 * `voice.data`'s body: a signed-in person's app asks the application something on Voice's
 * connection. Answer with answerData(request, …) within the site's `data_timeout_s` (10 s);
 * after that the app was told `timeout`. At most once: nothing is stored, and a request whose
 * reader goes away or falls behind is never sent again. An app told `timeout` can't know
 * whether its request was handled: it asks again with the same `id`, and the application
 * tells the repeats apart by it (the engine doesn't). With no stream open the app is refused
 * `not_running` at once; with 4096 requests waiting for their answer, or half the room for
 * notices (`inbox.voice_notices`) unread, `too_many`.
 */
export interface VoiceDataBody {
  /** For answerData(). */
  request: number;
  /** The app's own id for it. */
  id: string;
  /** Who asks: told by the engine from the session's sign-in, never by the app. */
  from: { key: string; session: number; name: string };
  topic: string;
  /** The app's text, which the engine doesn't read or log. */
  payload: string;
}

/**
 * `voice.session`'s body: a session started, resumed on a new connection, or ended (signed
 * out, or not back in its time). Changes from now on only: read voiceSessions() after the
 * stream's hello for those there are.
 */
export interface VoiceSessionBody {
  what: 'started' | 'resumed' | 'ended';
  key: string;
  session: number;
  name: string;
}

/**
 * `voice.data_delivered`'s body: what became of a push (`sendData()`) for one session, told
 * once for each; and one of `dataState()`'s. With half the room for notices
 * (`inbox.voice_notices`) unread these are left out: ask dataState() then.
 */
export interface VoiceDeliveredBody {
  /** sendData()'s `push`. */
  push: number;
  key: string;
  /**
   * The session it was handed to, or whose app it was kept for. An app that came back on a new
   * session may have had it there: this is still the first one.
   */
  session: number;
  /**
   * `delivered`: the app has it. `not_in_time`: not acknowledged within the site's `data_keep_s`
   * (60 s), or dropped before (past the limits kept, or signed out); it may have arrived all the
   * same. `no_ack`: handed to the connection of a client that doesn't acknowledge, and no more
   * is known. `waiting` (dataState() alone): kept, not acknowledged yet.
   */
  state: 'delivered' | 'not_in_time' | 'no_ack' | 'waiting';
}

export type StreamMessage =
  | HelloMessage | ItemMessage | EventMessage | VoiceMessage | ClosingMessage | ErrorMessage;

export interface StreamOptions {
  /**
   * The last event `n` the application handled. Give it and `stream` together, or neither:
   * without the other, the journal comes from its start.
   */
  eventsAfter?: number;
  /** The stream id (`HelloMessage.stream`) it came from; another id: the journal from its start. */
  stream?: string;
  /** Items in flight at most (default 64, 1–1000). */
  window?: number;
}

/**
 * An endpoint's event stream (`stream()`). It ends after a `closing` or an `error` message, and
 * after close(): next() then gives null, and a `for await` loop is over. To go on after an
 * `error`:
 *
 * ```js
 * for (let wait = 1000; ; wait = Math.min(wait * 2, 60_000)) {
 *   let last;
 *   for await (const m of ep.stream(cursor)) {
 *     last = m;
 *     if (m.msg !== 'error') wait = 1000;
 *     await handle(m); // keeps `cursor`: { eventsAfter: m.n, stream: hello.stream }
 *   }
 *   if (last?.msg !== 'error') break;
 *   await new Promise((r) => setTimeout(r, wait));
 * }
 * ```
 */
export declare class EventStream implements AsyncIterable<StreamMessage> {
  /** The next message, or null once the stream has ended. One call at a time. */
  next(): Promise<StreamMessage | null>;
  /**
   * The messages until the stream ends. Leaving the loop early (`break`, `return`, an error in
   * it) closes the stream; ack() and reject() still work for the items it gave.
   */
  [Symbol.asyncIterator](): AsyncIterator<StreamMessage>;
  /** Items the application's database has committed. */
  ack(seqs: number | number[]): Promise<void>;
  /** An item refused (a dead letter); resolves to the dead letter's number. */
  reject(seq: number, code?: string | null, reason?: string): Promise<number>;
  close(): void;
}

/**
 * Why a call was refused or failed, for the application to act on. One list for every door;
 * a later version may add to it, so a word this version doesn't name is shown by its message.
 */
export type RefusalCode =
  | 'not_signed_in' | 'not_allowed' | 'needs_approval' | 'site_locked' | 'not_found'
  | 'bad_request' | 'machine_offline' | 'machine_refused' | 'timeout' | 'code_wrong'
  | 'code_used' | 'code_expired' | 'code_revoked' | 'no_link' | 'no_site' | 'in_site'
  | 'in_use' | 'conflict' | 'busy' | 'too_many' | 'too_large' | 'no_room' | 'not_running'
  | 'site_away' | 'not_reached' | 'turned_off' | 'unsupported' | 'outside_failed' | 'archived'
  | 'cloud'
  | 'no_such_item' | 'pinned' | 'sign_in_refused' | 'store_full' | 'store_unreachable'
  | 'copy_missing' | 'copy_differs' | 'copy_unverified' | 'cancelled' | 'refused_by_store'
  | 'failed' | 'ffmpeg_not_found' | 'no_media_worker' | 'internal';

/** What every method here rejects with or throws: a refusal, or a failure of its own. */
export declare class IdnError extends Error {
  code: RefusalCode | (string & {});
  /**
   * The HTTP status the sidecar would have answered (400, 403, 404, 409, 500, 503, …); 0 for
   * an error of the binding's own (an option refused, the endpoint not running).
   */
  status: number;
  /** The answer's body; null for the binding's own. */
  body: unknown;
}

/**
 * Something that waits for a person's answer (`waiting()`): a machine that asked to join on
 * the LAN (`lan`), one that asked with a waiting enrolment token (`token`: admitMachine() or
 * refuseMachine() by its `id`), or a program that asked for a key through a machine
 * (`program`).
 */
export type Waiting = WaitingLan | WaitingToken | WaitingProgram;

export interface WaitingLan {
  kind: 'lan';
  id: number;
  /** The machine's name. */
  name: string;
  fingerprint: string;
  /** Seconds since the epoch. */
  asked_at: number;
  /** What it says it is. */
  device: string;
  /** The code shown on both sides. */
  code: string;
  address: string;
  /** It asked with a join code. */
  by_code: boolean;
}

export interface WaitingToken {
  kind: 'token';
  /** The enrolment token's id. */
  id: string;
  name: string;
  fingerprint: string | null;
  asked_at: number;
  /** The tags the token gives it. */
  tags: Tags;
}

export interface WaitingProgram {
  kind: 'program';
  id: number;
  /** The program's name. */
  name: string;
  /** The machine it came through: its fingerprint, and its name in `via`. */
  fingerprint: string;
  asked_at: number;
  via: string;
  /** The site's pairing code was typed there. */
  code_ok: boolean;
}

/** One of a machine's monitors (`monitors()`). */
export interface Monitor {
  /** What a screen session's `monitor` takes. */
  index: number;
  id: string;
  name: string;
  width: number;
  height: number;
  primary: boolean;
  /** No monitor could be listed there: a stand-in for the one it will show. */
  placeholder?: boolean;
}

/** A screen session started (`startScreen()`). */
export interface ScreenStarted {
  session: string;
  width: number;
  height: number;
  /** For its WebSocket: once, within 30 s (a session nobody has opened by then ends). */
  ticket: string;
  /**
   * The path of the session's WebSocket, the ticket in it (`/api/screen/…/ws?ticket=…`): the
   * viewer opens it at the application's own server, which hands the upgrade to
   * handleUpgrade(). The pictures come down it and, with `control`, the input goes up
   * (docs/MEDIA-API.md, "A machine's screen").
   */
  ws: string;
}

/** A large file kept (`files()`). */
export interface KeptFile {
  id: string;
  name: string;
  size: number;
  sha256: string;
}

/** The machines an update goes to. */
export type UpdateTo = 'all' | `machine:${string}` | `tag:${string}=${string}` | string[];

/** What `offerUpdate()` sends, and to whom. */
export interface OfferUpdateOptions {
  product: string;
  version: string;
  to?: UpdateTo;
  when?: 'now' | 'restart';
  staged?: boolean;
  downgrade?: boolean;
}

/** An enrolment token just made (`mintToken()`): its text is given this once. */
export interface Token {
  token: string;
  id: string;
  name: string | null;
  tags: Tags;
  expires_ms: number;
  /** The machine that joins with it waits until it is admitted. */
  waiting: boolean;
}

/** An enrolment token in the list (`tokens()`). */
export interface TokenEntry {
  id: string;
  name: string | null;
  tags: Tags;
  created_ms: number;
  expires_ms: number;
  /** The fingerprint of the machine that used it; null: not used yet. */
  used_by: string | null;
  waiting: boolean;
  /**
   * With `waiting`, the request of the machine in `used_by`: admitted (true), refused (false)
   * or still waiting (null); null: none asked yet.
   */
  asked: null | { name: string; asked_ms: number; decision: boolean | null };
}

/** A command held for a machine until it answers or the command expires (`heldCommands()`). */
export interface HeldCommand {
  /** What cancelCommand() takes. */
  id: string;
  /** The machine's topic name. */
  machine: string;
  type: string;
  deadline_ms: number;
}

/** A refused item (`deadLetters()`). */
export interface DeadLetter {
  /** Its number: what deadLetter(), retryDeadLetter() and resolveDeadLetter() take. */
  n: number;
  /** The item's id. */
  id: string;
  /** The machine's topic name; null when not known. */
  machine: string | null;
  type: string | null;
  time_ms: number | null;
  arrived_ms: number | null;
  code: string | null;
  reason: string;
  /** Who refused it, and when last. */
  by: string;
  at_ms: number;
  /** How many times it was refused, and sent again. */
  times: number;
  retries: number;
  resolved: null | { by: string; at_ms: number; note: string };
  /** The item itself is still kept: it can be sent again. */
  kept: boolean;
  /** An item that was going down to its machine. */
  down: boolean;
}

/** One with its item (`deadLetter()`): `text`, or in base64 `payload`, while it is `kept`. */
export type DeadLetterItem = DeadLetter & { text?: string; payload?: string };

/** What `snapshot()` wrote. */
export interface Snapshot {
  ok: true;
  /** The folder it is in. */
  path: string;
  created_ms: number;
  version: string;
  /** The site CA's fingerprint. */
  ca: string;
  /** The stream id of an endpoint restored from it. */
  stream: string;
  /** The last inbox item and journal event in it. */
  inbox_last: number;
  events_last: number;
  rows: number;
  files: number;
  bytes: number;
  voice_recordings: boolean;
  /**
   * Voice's store (its messages, settings and recordings' entries) isn't in it: Voice runs in a
   * program of its own that gave no copy of it. Take another once that one is back.
   */
  voice_left_out: boolean;
}

/** A machine revoked (`revocations()`). */
export interface Revocation {
  fingerprint: string;
  at_ms?: number;
  /** Who, and by which way (`api`, …). */
  by?: string;
  source?: string;
}

/** A release kept (`releases()`). */
export interface Release {
  product: string;
  version: string;
  track: string;
  notes: string;
  /** Seconds since the epoch. */
  created: number;
  platforms: Array<{ platform: string; name: string; size: number }>;
  /** All its packages, bytes. */
  size: number;
}

/** What request() takes beside the body: a text sent as it is, or a file's path, streamed from disk. */
export interface RequestOptions {
  text?: string;
  file?: string;
}

export interface EventsOptions {
  /** Events after this `n`. */
  after?: number;
  limit?: number;
}

export interface MintTokenOptions {
  /** The name the machine gets (else its own). */
  name?: string;
  tags?: Tags;
  /** Hours it is valid: 24 unless set, held to 0.01 to 8784 (366 days). */
  hours?: number;
  /** The machine that joins with it waits until admitMachine() or refuseMachine(). */
  waiting?: boolean;
}

export interface LinkTestOptions {
  needUpKbps?: number;
  needDownKbps?: number;
}

export interface CommandOptions {
  /** Seconds the machine's answer is waited for: 30 unless set, held to 1 to 300. */
  timeoutS?: number;
}

/** What answerRequest() sends: `payload`, or its bytes in base64 (`payloadB64`, which goes first). */
export interface RequestAnswer {
  /** 0 (unless set): done. */
  status?: number;
  payload?: unknown;
  payloadB64?: string;
}

export interface SendDownOptions {
  /** Retained on the machine's broker. */
  retain?: boolean;
  /** 1 unless set. */
  qos?: 0 | 1;
  /** The payload's bytes in base64, instead of `payload`. */
  payloadB64?: string;
}

export interface GetFileOptions {
  /** The first and the last byte, both counted in. */
  start?: number;
  end?: number;
}

export interface FileNameOptions {
  name?: string;
}

export interface InboxOptions {
  /** Items after this `seq`. */
  after?: number;
  /** 100 unless set, 1000 at most. */
  limit?: number;
}

export interface DeadLettersOptions {
  /** The resolved ones too. */
  all?: boolean;
}

export interface RemoveStorageLocationOptions {
  force?: boolean;
}

/** What setSite() changes; one left out stays as it is. */
export interface SiteChange {
  /** Days a message no application has taken is held. */
  holdDays?: number;
  /** Screen sessions start without asking the person at the machine. */
  remoteUnattended?: boolean;
  /** What the site needs of a machine's link. */
  linkNeed?: { up_kbps?: number; down_kbps?: number; rtt_ms?: number; loss_pct?: number };
}

export interface UserChange {
  name: string;
  password?: string;
  role?: 'viewer' | 'operator' | 'admin';
}

export interface SnapshotOptions {
  /** Voice's recordings that are on this machine's disk too (default true): they can be large. */
  voiceRecordings?: boolean;
}

export interface AuditOptions {
  after?: number;
  n?: number;
}

export interface RestoreSnapshotOptions {
  /** Empty the folder first; else it must be empty. */
  replace?: boolean;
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

/** One SQL query on a machine (`Machine.sql`). */
export interface MachineSqlQuery {
  /** `ok`, `unavailable`, `timeout`, `error`, `waiting`, `refused` or `starting`; null until reported. */
  state: string | null;
  /** The last failure's text while it is failing; null when fine. */
  error: string | null;
  /** When it last ran, ms since 1970 (0: not yet). */
  last_run_ms: number;
  /** When it last ran without a failure (0: not yet). */
  last_ok_ms: number;
  /** Rows of the last run that worked. */
  rows: number;
  /** When the newest of these was reported. */
  time_ms: number;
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
  /**
   * Its SQL module's queries as it last reported them, by query name; empty without the
   * module. A change of state arrives at once; the figures are otherwise sent at most once
   * a minute (the machine's `[sql] status_every_s`, 5 to 3600).
   */
  sql: Record<string, MachineSqlQuery>;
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
  /** How the endpoint's store does. */
  store: StoreHealth;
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
  /** Voice's live notices the stream's reader lost (it fell behind), since the start. */
  voice_notices_dropped: number;
  /** Where Voice's recordings are kept and how sending them is going; null while Voice isn't running. */
  voice_recordings: VoiceRecordingsHealth | null;
  /** How Voice keeps its messages, entries and settings, and what is wrong with them; null while Voice isn't running. */
  voice: VoiceHealth | null;
  /** With `voice: 'elsewhere'`: whether the Voice server is heard; null: Voice runs here, or wasn't asked for. */
  voice_elsewhere: VoiceElsewhere | null;
  /**
   * What is wrong with the Voice asked for: `not_started`, `https_off` (it runs without the
   * HTTPS port asked for) or `link_off` (without IDN's link on the site's door), each
   * tried again until it is there; `voice_away`: with `voice: 'elsewhere'`, the Voice server was
   * there once and isn't heard for `IDN_VOICE_SERVER_AWAY_S` (30 s); null: nothing, or it wasn't
   * asked for. The log says why.
   */
  voice_error: string | null;
  /**
   * With `not_started`: when Voice is tried again, ms since 1970 (5 s to 5 minutes apart); null
   * while a try is under way, or when it isn't tried again (a wrong setting, a damaged database).
   */
  voice_retry_at_ms: number | null;
  /** The QUIC door; null while QUIC is off. */
  door: DoorHealth | null;
  /** Connections refused for want of room before anyone had vouched for them. */
  refused: RefusedHealth;
}

/** Voice in a program of its own, in the health (`Health.voice_elsewhere`). */
export interface VoiceElsewhere {
  /** It is heard now (it asks every few seconds). */
  reached: boolean;
  /** When it was last heard since this start, ms since 1970; null: not yet. */
  heard_ms: number | null;
}

/** What was refused for want of room (`Health.refused`): counted, not logged one by one. */
export interface RefusedHealth {
  /** Machines joining with a token, since the start. */
  joins: number;
  /** MQTT clients not logged in yet, since the start. */
  mqtt: number;
  /** Connections to the link's HTTP port, for every endpoint of the process, since it started;
   *  and this endpoint's WebSockets there whose TLS inside wasn't done. */
  http: number;
}

/** The endpoint's store in the health (`Health.store`). */
export interface StoreHealth {
  /**
   * Since when the database, or the MQTT broker's, doesn't work, ms: it gives no answer (calls that
   * need it fail at once until it does, and the health's other figures are the last ones read, or
   * null), or reads or writes fail (a full disk). Null while nothing fails.
   */
  failing_since_ms: number | null;
  /** Since when the database's copy of the state folder isn't whole, ms (Postgres); null while it is. */
  files_behind_since_ms: number | null;
  /** How many files are known to be missing there, or older; 0 beside it: the folder couldn't be compared. */
  files_behind: number;
}

/** Voice's recordings in the health (`Health.voice_recordings`). */
export interface VoiceRecordingsHealth {
  /** `database` or `location`. */
  store: string;
  /** The storage location's id; null for `database`. */
  location: string | null;
  /**
   * How the location does, whatever uses it (`StorageHealth.state`); `no_location`: none has that
   * id (yet), and recordings wait until one is added; null for `database`.
   */
  state: string | null;
  /** Recordings in the state folder waiting to be sent to the location (those being sent too). */
  waiting: number;
  /** Their files' bytes. */
  waiting_bytes: number;
  /** The last failure of a recording's sending or removal, until one works again (never a sign-in); null: none. */
  last_error: string | null;
  /** Recordings sent to the location since the start. */
  uploaded: number;
  /**
   * Files a removal couldn't take out of the location (refused at every try, as by an object
   * lock or versioning), left there, since the start.
   */
  delete_failed: number;
  /**
   * Files of removed recordings still to be taken out of the location they were put in: tried
   * again until it can be reached, over a restart too.
   */
  delete_waiting: number;
}

/**
 * Voice itself in the health (`Health.voice`). It holds no error's text (a store's may name
 * its database): Voice's `GET /voice/api/status` and the log have it.
 */
export interface VoiceHealth {
  /** What is switched on for the site. */
  features: VoiceFeatures;
  store: VoiceStoreHealth;
  /**
   * The site's Voice settings can't be read: Voice runs on the defaults and removes no
   * recording by itself until they can.
   */
  settings_unread: boolean;
  /**
   * Messages, recordings' entries, SOS records, notes and listens that can't be read (damaged,
   * or written by a newer version), at the retention's last look: it leaves them where they
   * are.
   */
  records_unread: number;
  set_aside: VoiceSetAside;
  /**
   * Recordings whose sound ends before their talk did, since the start: the disk didn't take
   * the file whole, or the program was killed during the talk and the recording was listed
   * at this start (`cut_short` in Voice's list).
   */
  recordings_cut_short: number;
  /** What is wrong now, of the above and the recordings' disk; empty: nothing. */
  problems: VoiceProblem[];
}

/** How writing to Voice's store goes (`VoiceHealth.store`). */
export interface VoiceStoreHealth {
  /** Messages, recordings' entries and SOS records not written yet. */
  waiting: number;
  /** Since when writing fails, ms; null while it works. */
  failing_since_ms: number | null;
  /** Recordings' entries and SOS records lost since the start: more waited than is kept. */
  lost: number;
}

/** Recordings' files that no entry names, kept aside (`VoiceHealth.set_aside`). */
export interface VoiceSetAside {
  /** Kept in `voice/rec/unlisted/` now. */
  files: number;
  bytes: number;
  /** Moved there at this start. */
  moved: number;
}

/** One thing wrong with Voice (`VoiceHealth.problems`). */
export interface VoiceProblem {
  /**
   * `voice_store_failing`, `voice_entries_lost`, `voice_settings_unread`,
   * `voice_records_unread`, `voice_files_set_aside`, `voice_guests_unrecorded` or
   * `disk_low`.
   */
  problem: string;
  /** `error` or `warning`. */
  level: string;
  text: string;
  /** `disk_low`'s: the recordings' folder on the engine's machine. */
  path?: string;
  /** `disk_low`'s: what is left on its disk, GB (to a tenth). */
  free_gb?: number;
  /** The same in bytes. */
  free_bytes?: number;
}

/** The QUIC door in the health (`Health.door`). */
export interface DoorHealth {
  /** A door several endpoints in the process share (`openDoor()`). */
  shared: boolean;
  /** The address its socket is bound to. */
  addr: string;
  /** The QUIC addresses machines are offered now, in the order they try them. */
  public: string[];
  /** Its address as STUN last saw it (IPv4 first); null: none learned. */
  learned: string | null;
  turned_away: DoorTurnedAway;
}

/** What the door turned away (`DoorHealth.turned_away`). */
export interface DoorTurnedAway {
  /**
   * This endpoint's machines told to try again soon: its connections being set up were at
   * their most (`handshakesPerSite`). Since the door opened.
   */
  busy: number;
  /** Connections on the whole door that named a site it doesn't serve. */
  unknown_site: number;
  /**
   * Connections on the whole door refused before their handshake: no place for them, in all
   * (`handshakes`) or for their address (8 at once, an IPv6 one with its /64; no option).
   */
  refused: number;
}

/** What `openDoor()` takes besides the address. */
export interface DoorOptions {
  /**
   * Where machines on the WebSocket may reach the door: `host:port` addresses, in the order
   * they try them, at most 8 (`'*:port'`: the address STUN learns, with that port).
   */
  quicPublic?: string[];
  /** STUN servers for hole punching; empty: none. Unless set, the engine's defaults. */
  stun?: string[];
  /** Connections being set up at once for one endpoint's site: 16 unless set (1 to `handshakes`). */
  handshakesPerSite?: number;
  /** Connections being set up at once in all: 64 unless set (1 to 4096). */
  handshakes?: number;
}

/** What `requestRaw()` resolves to. */
export interface RawAnswer {
  status: number;
  /** The answer's headers, names in lower case. */
  headers: Record<string, string>;
  body: Buffer;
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
  /** Makes and starts an endpoint; one that can't start is closed before this rejects. */
  static open(options: EndpointOptions): Promise<Endpoint>;
  /**
   * Once per endpoint, also when it rejects (a database not there yet, a port in use): close()
   * it then and make another, or use `Endpoint.open()`, which does.
   */
  start(): Promise<EndpointInfo>;
  info(): EndpointInfo;
  /** `info().linkAddress`: `127.0.0.1:41234` (null before start). */
  readonly linkAddress: string | null;

  /**
   * A request to the engine's API (`/api/…`; with `voice`, Voice's `/voice/api/…` too, as
   * an administrator); rejects with IdnError for a non-2xx status. `body` is sent as
   * `JSON.stringify` writes it (a `Date` as its text); a BigInt as the whole number it is. A
   * whole number past 2^53 in an answer comes as a BigInt.
   */
  request(method: string, path: string, body?: unknown, opts?: RequestOptions): Promise<any>;
  /**
   * A request as bytes both ways (a download, a body that isn't JSON): `body` a Buffer or a
   * string (sent as UTF-8), `headers` the caller's (not `Authorization`, the endpoint's own).
   * Resolves whatever the status. The answer is held in memory, 256 MiB at most: a longer one
   * is refused `too_large` (ask for it in parts, a `Range` header, where the route takes one).
   */
  requestRaw(
    method: string,
    path: string,
    body?: Buffer | string | null,
    headers?: Record<string, string> | null,
  ): Promise<RawAnswer>;

  /**
   * The event stream: journal events, inbox items and Voice's notices. One per endpoint: a
   * second one ends the first (`closing`, `cause: 'taken_over'`), so open one and share what
   * it gives among the application's readers.
   */
  stream(opts?: StreamOptions): EventStream;
  events(opts?: EventsOptions): Promise<{ stream: string; events_reset: boolean; events: EventMessage[] }>;

  /** An enrolment token. `conflict` while the site has no address to give machines (`publicUrls`, a tunnel). */
  mintToken(opts?: MintTokenOptions): Promise<Token>;
  tokens(): Promise<TokenEntry[]>;
  /** A machine that asks with it from then on is told `code_revoked`. */
  withdrawToken(id: string): Promise<null>;
  /** Everything that waits for a person's answer, the longest waiting first. */
  waiting(): Promise<Waiting[]>;
  /** The machine waiting on enrolment token `id` let in (within seconds while it runs). */
  admitMachine(id: string): Promise<null>;
  /** That machine refused; the token is spent. */
  refuseMachine(id: string): Promise<null>;

  machines(): Promise<Machine[]>;
  revokeMachine(fingerprint: string): Promise<null>;
  setTags(fingerprint: string, tags: Tags): Promise<null>;
  machineLogs(fingerprint: string): Promise<unknown>;
  /** One of its services (`switcher`, `desk`, …) off, then on. */
  restartService(fingerprint: string, service: string): Promise<unknown>;
  /** Its name on its screens, `seconds` 1 to 60 (default 10). */
  identify(fingerprint: string, seconds?: number): Promise<unknown>;
  /**
   * A test of its link, answered at once; the result is in the machine's
   * `link.online.bandwidth.test` and a `site_link_tested` event. `busy` while one runs.
   */
  linkTest(
    fingerprint: string,
    opts?: LinkTestOptions,
  ): Promise<{ ok: true; started_ms: number; max_bytes: number; max_ms: number; need_up_kbps: number; need_down_kbps: number }>;
  /** Its latest values, by name. */
  machineValues(fingerprint: string): Promise<Record<string, unknown>>;
  /** A message to the person at the machine. */
  chat(fingerprint: string, text: string): Promise<null>;
  rollback(fingerprint: string): Promise<null>;
  pin(fingerprint: string, pinned: boolean): Promise<null>;

  applyRevocations(fingerprints: string[]): Promise<{ ok: true; added: number; already: number; links_open: boolean }>;
  revocations(): Promise<Revocation[]>;

  /**
   * A command to a connected machine's program, its answer waited for. `type` is the
   * program's own word; those starting `idn.` or `remote.` are the Site Manager's
   * (`not_allowed`). The answer's `payload` is text (its bytes in `payload_b64` too when they
   * aren't UTF-8).
   */
  command(fingerprint: string, type: string, payload?: unknown, opts?: CommandOptions): Promise<{ status: number; ok: boolean; payload: string; payload_b64?: string; error?: string; code?: RefusalCode | (string & {}) }>;
  heldCommands(): Promise<HeldCommand[]>;
  cancelCommand(id: string): Promise<null>;
  /**
   * A machine's `request` event answered: `id` is its `request` (`RequestEvent`), within 60 s;
   * `status` 0 is done. `not_found` when it isn't waiting any more.
   */
  answerRequest(id: string, answer?: RequestAnswer): Promise<null>;
  /** Published on the machine's own MQTT broker, kept for it while it is away. */
  sendDown(
    fingerprint: string,
    topic: string,
    payload?: unknown,
    opts?: SendDownOptions,
  ): Promise<{ id: string }>;
  /** Items waiting to go down to one machine (operators). */
  waitingDown(fingerprint: string): Promise<WaitingDown[]>;
  /** One waiting item dropped before it goes down (admins); rejects when it isn't waiting. */
  dropDown(fingerprint: string, id: string): Promise<null>;

  /** The large files kept (idn-link.md §L.9.2). */
  files(): Promise<Array<KeptFile & { from: string | null; time_ms: number }>>;
  /**
   * A kept file's bytes, whole or `start` to `end` (both counted in). Held in memory, 256 MiB
   * at most: ask for a larger one in parts.
   */
  getFile(id: string, opts?: GetFileOptions): Promise<Buffer>;
  /** The file at path `file` kept as `id`, streamed from disk. */
  putFile(id: string, file: string, opts?: FileNameOptions): Promise<KeptFile>;
  removeFile(id: string): Promise<null>;
  /** The kept file `file` (its id) offered to one machine, which fetches it. */
  offerFile(fingerprint: string, file: string, opts?: FileNameOptions): Promise<{ id: string }>;

  /** The screen sessions open now. */
  screens(): Promise<Array<{ session: string; fp: string; machine: string | null; user: string; control: boolean; started_ms: number; via: string }>>;
  /**
   * A screen session: its pictures and input go over the WebSocket at `ws`, which the
   * application passes to handleUpgrade(). `machine_refused` when the person there says no, or
   * nobody is there to ask.
   */
  startScreen(fingerprint: string, options?: { control?: boolean; notify?: boolean; [option: string]: unknown }): Promise<ScreenStarted>;
  monitors(fingerprint: string): Promise<{ monitors: Monitor[] }>;
  stopScreen(session: string): Promise<null>;

  /** The items waiting, oldest first, each as the stream gives it (none is taken by reading it). */
  inbox(opts?: InboxOptions): Promise<InboxItem[]>;
  inboxDone(seq: number): Promise<null>;
  inboxReject(seq: number, code: string | null, reason?: string): Promise<{ ok: true; dead_letter: number }>;
  /** The refused items not resolved yet, newest first, the newest 1000. */
  deadLetters(opts?: DeadLettersOptions): Promise<DeadLetter[]>;
  deadLetter(n: number): Promise<DeadLetterItem>;
  refuse(id: string, code: string | null, reason?: string): Promise<{ dead_letter: number }>;
  /** Its item sent again where it was going; one for the application comes with `retry`. */
  retryDeadLetter(n: number): Promise<null>;
  resolveDeadLetter(n: number, note?: string): Promise<null>;

  modules(): Promise<Array<{ scope: string; name: string; toml: string; json: unknown }>>;
  putModule(scope: string, name: string, settings: string | Record<string, unknown>): Promise<{ warnings: string[] }>;
  removeModule(scope: string, name: string): Promise<null>;

  /** The endpoint's storage locations: the places `voiceRecordings` can name. */
  storageLocations(): Promise<{ locations: StorageLocation[]; live: unknown; worst: string }>;
  /**
   * Adds one, and resolves to its id. Kept over a restart. The application's own call: not held
   * to `EndpointOptions.storageFolders` and `storageRawRclone`.
   */
  addStorageLocation(location: StorageLocationSettings): Promise<{ ok: true; id: string; location: StorageLocation }>;
  /**
   * Changes the fields given. In `remote`, a setting left out stays and `null` clears one that
   * is optional (`mount`, `domain`, `region`, …). A sign-in left out (or `null`) stays for the
   * same user on the same server; another server or user needs it given again, and the SMB user
   * `guest` drops the password kept (as `pass: ''` does). What uses it follows at once. While
   * something uses it, a `remote` that is another place (another folder, bucket, share or host)
   * is refused unless `moved` is `true`: the files were moved there, or may be left behind.
   * The application's own call, as `addStorageLocation`.
   */
  changeStorageLocation(
    id: string,
    change: { name?: string; remote?: StorageRemoteChange | Record<string, unknown>; limit?: string; moved?: boolean },
  ): Promise<{ ok: true; id: string; location: StorageLocation }>;
  /**
   * Removes it from the list; nothing in the place itself is touched. Refused while something
   * uses it. `force: true` removes it all the same, unless a transfer to or from it is under way
   * (`busy`), and resolves with who still names it (`used_by`): recordings wait in the state
   * folder until a location with the same `id` is added or `voiceRecordings` names another.
   */
  removeStorageLocation(id: string, opts?: RemoveStorageLocationOptions): Promise<{ ok: true; used_by?: string[] }>;
  /** Writes a small file there, reads it back and removes it; `ok`: that worked. A minute or so at most. */
  testStorageLocation(id: string): Promise<{ ok: boolean; health: StorageHealth }>;

  releases(): Promise<Release[]>;
  addRelease(file: string): Promise<unknown>;
  removeRelease(product: string, version: string): Promise<null>;
  /** The machines left on their version, and the update sent last (null: none). */
  updates(): Promise<{ pinned: string[]; job: Record<string, unknown> | null }>;
  /**
   * A release sent to machines (`to`, default `'all'`). `staged` (the default): one machine
   * first, the others once it is well; `false`: all at once. `downgrade`: also to a machine
   * with a newer version installed, which refuses it otherwise. `busy` while another is under way.
   * An option it doesn't know is refused (`bad_request`).
   */
  offerUpdate(opts: OfferUpdateOptions): Promise<{
    machines: string[];
    via: Record<string, 'lan' | 'link'>;
    held: string[];
    unanswered: string[];
    refused: Array<{ machine: string; why: string }>;
    job: Record<string, unknown> | null;
  }>;
  /** Stops the staged update under way: the machines not sent it yet aren't. `conflict`: none is. */
  stopUpdate(): Promise<null>;
  /** The carrying applications' release keys. */
  releaseKeys(): Promise<{ keys: Array<{ product: string; key: string }> }>;
  /** All of them set anew (`key`: 64 hex digits); empty: none. */
  setReleaseKeys(keys: Array<{ product: string; key: string }>): Promise<null>;

  health(): Promise<Health>;
  site(): Promise<Record<string, unknown>>;
  /** Those given are changed. */
  setSite(change: SiteChange): Promise<null>;
  users(): Promise<Array<{ name: string; role: 'viewer' | 'operator' | 'admin' }>>;
  /** Made (its password needed), or what is given changed. */
  setUser(user: UserChange): Promise<null>;
  removeUser(name: string): Promise<null>;
  /** What makes the site reachable from off site, tokens left out (its fields: docs/HOSTING.md). */
  remoteAccess(): Promise<Record<string, unknown>>;
  /** The whole setting; a DDNS or tunnel token left out stays. */
  setRemoteAccess(setting: Record<string, unknown>): Promise<null>;
  /** How the site is reached from off site now. */
  reach(): Promise<Record<string, unknown>>;
  /**
   * A consistent copy of the state folder, into a new folder directly inside one of
   * `snapshotDirs`. It holds neither the site's backups nor logs. Voice's recordings that are
   * on this machine's disk are in it unless `voiceRecordings` is false: they can be large.
   */
  snapshot(dir: string, opts?: SnapshotOptions): Promise<Snapshot>;
  /** The audit's records, newest first (docs/MEDIA-API.md, `/api/v1/audit`). */
  audit(opts?: AuditOptions): Promise<Array<Record<string, unknown>>>;

  /** Where phones find Voice (`voice` or `messaging` option); `{ enabled: false }` without. */
  voiceInfo(): Promise<VoiceInfo>;
  /**
   * Switches voice, messaging and app data on or off for the site while Voice runs; one left
   * out stays as it is (`{}` reads them). Resolves to all three as they are now. It counts at
   * once: talks and calls end when voice goes off, clients are told, texts stay kept. Voice
   * and messaging off: Voice runs on with sign-in, presence, SOS and app data only. Kept over a restart with the same options.
   * Audited as `voice.settings`. Refused: `bad_request` for anything but an object of these
   * three, `not_running` when Voice doesn't run, `not_reached` when it runs elsewhere and its
   * server doesn't answer now, `conflict` while the site's Voice settings can't be read.
   */
  setFeatures(change: FeaturesChange): Promise<VoiceFeatures>;
  /**
   * Web pages of these origins (`https://app.example.com`, a port with it where there is one)
   * may use Voice from now on, in place of those listed until now (`[]`: Voice's own pages
   * alone): for an application whose addresses change while it runs. Not kept: Voice's next
   * start takes the environment's `IDN_VOICE_ORIGINS` again, so call it after each start.
   * (With Voice elsewhere a Voice server started again has them from this endpoint.)
   * Audited as `voice.origins`. Refused: `bad_request` when one of them isn't an origin
   * (nothing changed), `not_running` when Voice doesn't run, `not_reached` when its server
   * doesn't answer now.
   */
  setVoiceOrigins(origins: string[]): Promise<void>;
  /**
   * Answers a `voice.data` notice (`body.request`), once. `status` is the application's own
   * word (1 to 32 of a-z, 0-9, _); `payload` at most `data_max_bytes` (16384 bytes of UTF-8).
   * Resolved: handed on, not that it arrived. Refused: `not_found` when it isn't waiting any
   * more (answered, or too late), `bad_request` or `too_large` (it still waits after these
   * two), `not_running` when Voice doesn't run, `not_reached` when its server doesn't answer now.
   */
  answerData(request: number, status: string, payload?: string): Promise<void>;
  /**
   * Pushes `payload` under `topic` (1 to 64 of A-Z, a-z, 0-9, `.`, `_`, `/`, `-`) to every
   * session of the people `keys` that is connected now; `sessions`: how many it was handed to,
   * `push`: its id, `kept`: how many apps away now it is kept for. At most once. An app whose
   * client acknowledges has it kept until it does, the site's `data_keep_s` at most (60 s), and
   * sent again when it is back after a lost link; nothing is stored for people who weren't there
   * so lately, and 0 is no error. What became of it: `voice.data_delivered` notices
   * (`VoiceDeliveredBody`), or dataState(). Refused: `turned_off`,
   * `too_large`, `bad_request`, `not_running` when Voice doesn't run, `not_reached` when its
   * server doesn't answer now.
   */
  sendData(keys: string[], topic: string, payload: string): Promise<{ sessions: number; push: number; kept: number }>;
  /**
   * What became of a push (`sendData()`'s `push`) for each session it was for, those still
   * waiting too. Refused: `not_found` when there is none, or it was longer ago than the site's
   * `data_state_s` (300 s), `not_running` when Voice doesn't run, `not_reached` when its server
   * doesn't answer now.
   */
  dataState(push: number): Promise<VoiceDeliveredBody[]>;
  /**
   * Voice's sessions now, for an application that starts: read after its stream's hello
   * (`voice.session` tells the changes from then on). `not_running` when Voice doesn't run,
   * `not_reached` when its server doesn't answer now.
   */
  voiceSessions(): Promise<VoiceSession[]>;

  /**
   * Hands an `/idn/link` WebSocket upgrade (with `voice`, `/voice/ws` too), or a screen
   * session's (`/api/screen/{session}/ws`, startScreen()'s `ws`), from the application's HTTP
   * server to this endpoint. Any other path is answered 404, and an endpoint that doesn't run
   * 503 (`not_running`). X-Forwarded-For gets the peer added;
   * X-Forwarded-Proto is `https` when the request came over this server's own TLS, else
   * as received.
   */
  handleUpgrade(req: IncomingMessage, socket: Duplex, head: Buffer): void;

  /**
   * Hands a plain HTTP request for `/voice/…` from the application's HTTP server to this
   * endpoint's loopback port and its answer back, with the same forwarded headers as
   * handleUpgrade(). Call it before any body parser (`express.json()`): the request's body goes
   * to the endpoint as it comes, and one that was read already is answered 500. The path is `req.originalUrl` when set, else `req.url`: the whole
   * path, `/voice` included.
   */
  handleRequest(req: IncomingMessage, res: ServerResponse): void;

  /**
   * Stops cleanly within 10 s. The endpoint is closed and of no more use whatever this
   * resolves to: every later call rejects with `not_running`; make another. `closed` is
   * about its databases (its store, its broker's, Voice's; files in the data dir or
   * Postgres): `true` once it holds none of them, so an endpoint can be opened on the same
   * data dir (or schema) at once; `false` when something still held one 9 s after the call
   * (a very slow disk; the log says which): wait a moment before opening it again. It doesn't say that everything was
   * written, `late` does: with a Postgres that is stopped or doesn't answer it resolves to
   * `{ closed: true, late: ['files'] }`. `late` is there only when
   * something ran past its 4 s and was cut (each said in the log too): `engine` (its own
   * stop: work in progress may not have been finished), `server` (the connections of the
   * loopback server); or when, with `store`, the state folder's last changes didn't all
   * reach it (`files`: the database failed or took too long): the folder has them, but an
   * endpoint opened on an empty folder over that store would not. A start() in progress
   * finishes first (and rejects); a second close() resolves as the first.
   *
   * The sockets handed over with handleUpgrade() are closed by the time it resolves:
   * each is ended, what was still buffered for its client is written (1 s at most), and
   * it is destroyed. So are the responses of handleRequest(); one whose answer isn't whole
   * is cut, not ended. The application's HTTP server can close at once whatever the clients
   * do.
   *
   * Memory: by the time it resolves the endpoint's runtime and its threads have ended and
   * what the engine held is freed; on Linux with glibc the allocator is then asked to give
   * its free pages back to the system, so they don't stay counted in the process's resident
   * memory. The endpoint object itself (and its streams) keep only a little until they are
   * collected.
   */
  close(): Promise<{ closed: boolean; late?: ('engine' | 'server' | 'files')[] }>;
}

/**
 * Puts a snapshot back into a closed endpoint's state folder (sidecar §SC.4.2): `replace`
 * sets what is in the folder aside first, else it must be empty: moved into
 * `restore-pending.before-DATE-TIME` in it, which nothing deletes (the log says where; it holds
 * the site's keys: delete it once the site runs as it should). The site's backups in `backups/`
 * stay, and so do Voice's recordings that the snapshot doesn't hold. A copy that fails puts
 * everything back. There must be room for the snapshot beside what is there.
 * The database gets a new stream id and every unused enrolment token is voided. The
 * snapshot's named API keys are switched off (make new ones), and its login tokens at the
 * next start (people sign in again): those revoked since it was made would work again.
 * Resolves to the number of files copied.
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
export declare function restoreSnapshot(from: string, dataDir: string, opts?: RestoreSnapshotOptions): Promise<number>;
/**
 * Marks an endpoint's store in Postgres restored, once its database was put back from a
 * backup and before the endpoint starts again: at that start the stream gets a new id,
 * every unused enrolment token is voided, and the backup's named API keys and login tokens
 * are switched off, as after restoreSnapshot(). `store` is the endpoint's own `store` option (its
 * URL and schema are what count; nothing is made). Rejects while an endpoint runs on that
 * schema, in this process or another (close it first), and for a schema without the
 * store's tables. Marking twice is marking once.
 */
export declare function markRestored(store: StoreOptions): Promise<void>;
/**
 * Opens the QUIC door endpoints in this process may share (`quic: 'shared'`) on UDP `addr`
 * (`0.0.0.0:29206`): each endpoint's machines reach it by its site's name. Its public
 * addresses, STUN servers and limits are given here, not to the endpoints. One at a time: a
 * second call while one is open rejects. It runs on a runtime of the binding's own.
 */
export declare function openDoor(addr: string, opts?: DoorOptions): Promise<{ addr: string }>;
/** Closes the door: rejects while an endpoint uses it (close those first). */
export declare function closeDoor(): Promise<void>;
export declare function setLogMode(mode: 'json' | 'plain' | 'off'): void;
/**
 * IDN's programs folder for the whole process: where an endpoint's Voice finds
 * `idn-codec` (its channels as sources, its IEM feeds) as it starts; unless set, the
 * folder of Node.js's own executable. Set it before the first endpoint with `voice`
 * starts. Once per process: false when another is set already, which stays.
 */
export declare function setProgramsDir(dir: string): boolean;
export declare const version: string;
/** `linux-x64-musl`, `linux-arm64-gnu`, …: the addon file this process loads. */
export declare function platformTag(): string;
