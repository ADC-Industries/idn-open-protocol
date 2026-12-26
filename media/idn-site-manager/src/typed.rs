//! The Site Manager's changes as typed commands (IDN as a server and libraries; the
//! UI is the client's): each `POST /api/v1/<path>` the API takes, as a [`SiteCommand`] a host
//! runs with [`crate::host::Handle::run`] for a user (that user's role checked and the
//! change audited, as over HTTP). Its JSON schema: [`schema`] (`GET /api/v1/schema`).
//! Not here: the backup, the restore and a release's upload (files, not commands).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Where copies are, with its sign-in (`{"kind": "folder"|"smb"|"s3"|"drive"|"rclone", …}`):
/// never in a debug line.
#[derive(Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct SignIn(pub Value);

impl std::fmt::Debug for SignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SignIn({})", self.0["kind"].as_str().unwrap_or("?"))
    }
}

/// A passphrase given with a command: never in a debug line.
#[derive(Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct Passphrase(pub String);

impl std::fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Passphrase(…)")
    }
}

impl Drop for Passphrase {
    fn drop(&mut self) {
        idn_common::secret::wipe(&mut self.0);
    }
}

impl From<&str> for Passphrase {
    fn from(p: &str) -> Passphrase {
        Passphrase(p.to_owned())
    }
}

/// Another secret text given with a command (a password, a client's secret, the address a
/// sign-in ended on): never in a debug line.
#[derive(Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        idn_common::secret::wipe(&mut self.0);
    }
}

impl From<&str> for Secret {
    fn from(s: &str) -> Secret {
        Secret(s.to_owned())
    }
}

/// Settings by their keys. Some hold a PIN or a password: a debug line has the keys only.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(transparent)]
pub struct Settings(pub Map<String, Value>);

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let keys: Vec<&str> = self.0.keys().map(String::as_str).collect();
        write!(f, "Settings({})", keys.join(", "))
    }
}

impl FromIterator<(String, Value)> for Settings {
    fn from_iter<I: IntoIterator<Item = (String, Value)>>(all: I) -> Settings {
        Settings(all.into_iter().collect())
    }
}

/// Where copies are, given with a call: a storage `location` by its id; or a place typed in,
/// `remote` (used for the call, not kept) at `limit` a second at most; or a `recovery` file
/// (`storage.recovery_export`'s `data`, base64) with its `passphrase` and which of its
/// locations (`name` or `id`; not needed for its only one), all of them kept with `keep`.
/// The copies' `folder` in it: "IDN" when left out.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CopiesAt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<SignIn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Secret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase: Option<Passphrase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
}

/// One change to the site.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "cmd", content = "body", rename_all = "snake_case")]
pub enum SiteCommand {
    /// Opens the site to new machines for `seconds` (10 to 3600; default 600).
    Pairing {
        #[serde(skip_serializing_if = "Option::is_none")]
        seconds: Option<u64>,
    },
    /// Closes the site to new machines.
    Close {},
    /// Approves the join request `id`; `name`: the machine's name in the site, instead of
    /// the one it asked with: its certificate's (the authority's devices, health, and
    /// `Enrollment::name_in_site` on the machine), and its Node's, set once it is in.
    Approve {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Denies the join request `id`.
    Deny { id: u64 },
    /// A join code for one machine (extensions §E.10.10): six digits, single use, 10
    /// minutes, 5 wrong tries. Answered `{code, expires, id}` (`expires` Unix seconds); the
    /// code is shown this once. `cancel`: takes the waiting code `id` back instead.
    JoinCode {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cancel: Option<u64>,
    },
    /// Takes the machine `fingerprint` out of the site.
    Revoke { fingerprint: String },
    /// Allows a denied or revoked `fingerprint` to ask again.
    Clear { fingerprint: String },
    /// Marks machine `fingerprint` as a pairing relay (`on`), or not:
    /// only a relay shows the site's pairing codes, so only a client pairing through one
    /// is PIN-verified (`KeyRequest::code_ok`); through any other machine a request waits
    /// for a person. A box whose host program relays a client app's pairings is one.
    Relay { fingerprint: String, on: bool },
    /// Restarts the service `service` on the machine `fingerprint` (off, then on).
    Restart {
        fingerprint: String,
        service: String,
    },
    /// Shows the machine `fingerprint`'s name on its screens (its display service) for
    /// `seconds` (default 10).
    Identify {
        fingerprint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        seconds: Option<u64>,
    },
    /// Asks the machine `fingerprint` for its log files now.
    Logs { fingerprint: String },
    /// A link test of the machine `fingerprint` (idn-link.md §L.4.9): a bounded burst each
    /// way over its link to the Site Manager, answered at once (`{ok, started_ms,
    /// max_bytes, max_ms, need_up_kbps, need_down_kbps}`); its result in the machine's
    /// `link.online.bandwidth.test` and a `site_link_tested` event. `need_up_kbps` /
    /// `need_down_kbps`: what the service needs, kbit/s (none: the site's `link_need`).
    /// Refused while one of the machine runs.
    LinkTest {
        fingerprint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        need_up_kbps: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        need_down_kbps: Option<u64>,
    },
    /// What the site needs of a machine's link (idn-link.md §L.4.9), those given: the
    /// bitrates a service needs up and down (kbit/s; 0: not judged), the round trip (ms)
    /// and the loss (%) over which it is slow (0: not checked). Answered as it now is.
    LinkNeed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        up_kbps: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        down_kbps: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rtt_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loss_pct: Option<f64>,
    },
    /// Changes the machine `fingerprint`'s settings: `name`, `interface`, `require`,
    /// `site_lock`, `video_<key>`, `clock`, `clock_domain`, `clock_protocol`,
    /// `clock_priority`, `clock_leader` (identities separated by commas; empty: any),
    /// `audio_rate` (44100, 48000 or 96000; empty: the site's),
    /// `pin`/`pin_off`/`pin_site_only`, `lan_password`/`lan_off` (only those given change;
    /// `pin` "none": no PIN, empty: unchanged; the yes/no ones a boolean or
    /// "true"/"on"/"false"/"off"; any other key refused). Sent on its trust connection,
    /// else on the link (a machine that reaches the site on the link alone); a value the
    /// machine refuses is the command's error.
    Node {
        fingerprint: String,
        #[serde(flatten)]
        settings: Settings,
    },
    /// Settings applied to several machines at once: `{"to": [fingerprints], "settings":
    /// {key: value}}`.
    Apply { to: Vec<String>, settings: Settings },
    /// The receiver `receiver` of the machine `fingerprint`: its latency (`None`: automatic).
    ReceiverLatency {
        fingerprint: String,
        receiver: String,
        ms: Option<u32>,
    },
    /// One cell of the routing matrix (`GET /api/v1/matrix`'s ids): the receiver
    /// `receiver_id`'s channel `ch` from the transmitter `tx_id`'s channel `tx_ch` (both
    /// from 0), `on` the state wanted (none: the other of now, as a click). The Site
    /// Manager makes the change it means: a route, a device's subscription, or a route
    /// through a machine's network audio pool.
    RouteCell {
        receiver_id: String,
        ch: u16,
        tx_id: String,
        tx_ch: u16,
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
    },
    /// The machine `from`'s settings now, of the groups `groups` (`GET
    /// /api/v1/settings_schema`'s ids; none: general, video, clock, panel, audio, listen),
    /// onto the machines `to`; never a machine's own keys nor its PIN (`pin`, with the
    /// panel group, sets theirs).
    CopySettings {
        from: String,
        to: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        groups: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pin: Option<Secret>,
    },
    /// The template `name` applied to the machines `to` (its machine-own keys left out).
    ApplyTemplate { name: String, to: Vec<String> },
    /// Routes channels of the receiver `receiver` of the machine `fingerprint`.
    Route {
        fingerprint: String,
        receiver: String,
        changes: Vec<RouteChange>,
    },
    /// A change on the network's devices (stage 1b): `op` subscribe, unsubscribe,
    /// rename_device, rename_rx or rename_tx, with `device`, `channel`, `tx_device`,
    /// `tx_channel`, `name`, `machine` as the op takes. Stage 2 (each offered once checked
    /// in the lab): set_latency, set_rate, set_encoding, set_aes67, set_preferred_leader,
    /// set_word_clock, identify, reboot, factory_reset, clear_config, with `value`; reboot
    /// and the resets with `confirm`, the device's current name.
    #[serde(rename = "network-devices/do")]
    NetworkDevicesDo(Map<String, Value>),
    /// A route between a network device and IDN through a machine's pool (stage 1c):
    /// `{dir: "in", device, tx_channel, fingerprint, receiver, ch}` or `{dir: "out", tx,
    /// tx_ch, device, channel}`.
    #[serde(rename = "network-devices/pool")]
    NetworkDevicesPool(Map<String, Value>),
    /// A site option: `scope` site, device, output or input (`target` for the last three).
    Option {
        scope: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        key: String,
        value: String,
    },
    /// A site option unset.
    Unset {
        scope: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        key: String,
    },
    /// The site password (every session ends).
    Password { password: Secret },
    /// A release sent to machines: `product`'s `version`, to which (`to`: all, one, those
    /// with a tag, or a list), `when` "now" or "restart" (now when left out), `staged` (one
    /// machine first, the others once it is well; left out: yes), `downgrade` (also to a
    /// machine with a newer version installed, which refuses it otherwise). Only the machines the
    /// release's application carries take it (their reported `managed_by`,
    /// idn-site-manager.md §SM.9); the others are each refused in the job's `sent` with the
    /// reason.
    Update {
        product: String,
        version: String,
        to: crate::updates::To,
        #[serde(skip_serializing_if = "Option::is_none")]
        when: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        staged: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        downgrade: Option<bool>,
    },
    /// Stops the staged rollout under way: the machines not sent it yet aren't. 409: none
    /// is under way.
    #[serde(rename = "update/stop")]
    UpdateStop {},
    /// A release deleted: `product`'s `version`.
    #[serde(rename = "release/delete")]
    ReleaseDelete { product: String, version: String },
    /// The machine `fingerprint` back to its previous release.
    Rollback { fingerprint: String },
    /// The site's MQTT broker: on or off, and the address it listens on (either left out:
    /// as it is now).
    Mqtt {
        #[serde(skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        listen: Option<String>,
    },
    /// A broker login added or changed (with `password`) or removed (`remove`): the one
    /// way to change them (§SM.6.1); the status's `mqtt.users` lists them (admins).
    MqttUser {
        username: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
        #[serde(skip_serializing_if = "Option::is_none")]
        remove: Option<bool>,
    },
    /// The metrics token: `action` "new" (answered once) or "off".
    MetricsToken { action: String },
    /// A routing preset: `action` save, recall or delete, by `name`.
    RoutingPreset { action: String, name: String },
    /// A template of settings saved (`settings`) or deleted (`delete`).
    Template {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        settings: Option<Settings>,
        #[serde(skip_serializing_if = "Option::is_none")]
        delete: Option<bool>,
    },
    /// A token for an engine (idn-site-manager.md §SM.3.5), for the user running it, as their role
    /// allows: `aud` (the engine, and the machine's fingerprint; none: any of the site's),
    /// `scope` read, control, `bus:<bus>` or `iem:<mix>`, `ttl_s` (at most 12 hours, the
    /// default). Answered `{token, scope, aud, iat, exp, jti}`.
    Token {
        aud: TokenAud,
        scope: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        ttl_s: Option<u64>,
    },
    /// A named, long-lived API key (admins): answered once with its `key`. `days`: its
    /// life (1 to 3650; none: 10 years): a key a client re-pairs for (a browser) can be
    /// shorter, and its revocation is forgotten once it would have ended anyway.
    ApiKey {
        name: String,
        aud: TokenAud,
        scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        days: Option<u32>,
    },
    /// Revokes a named API key: it stops on every machine at once.
    ApiKeyRevoke { id: String },
    /// Renames a named API key (the name its list shows): `name` as at its making, trimmed,
    /// 1 to 60 characters. Refused for a key not listed, revoked or ended. The key itself
    /// is unchanged and goes on working.
    ApiKeyRename { id: String, name: String },
    /// The scheduled site backups (idn-node.md §N.42): the fields given. `passphrase` (at
    /// least 8 characters) is needed before `on`. They are made in `backups` in the Site
    /// Manager's folder; with a storage `location` (its id; empty: none) each is sent into
    /// its `folder` too (empty: its top), the newest `keep` kept in both. With nothing given
    /// it changes nothing and answers the schedule and how it does: `{ok, backups}`, the
    /// status's `backups`.
    BackupSchedule {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        every_hours: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        passphrase: Option<Passphrase>,
    },
    /// A scheduled-style backup now, into the schedule's folder.
    BackupNow {},
    /// The cloud backup's settings (§SM.8.2): the fields given. `location` a storage
    /// location's id (`StorageLocations`; "": none), `folder` the copies' folder in it
    /// ("IDN" by default); the hours copies run in (`from_hour` to `to_hour`, 0–23);
    /// `keep_days` (1–3650); `hold_back_percent` (0–100, 50 by default: a run is held back
    /// when more than this share of a copy's files are gone here at once, or all of them, the
    /// copy having 10 or more; 0, or a smaller copy: only when the folder here has no files at
    /// all); `leftover_hours` (1–8760, 24 by default: a half-sent file nothing came to for so
    /// long is removed from the location); `overdue_days` (0: not looked at); what
    /// is copied (`site`, `library`, `recordings`: on by default; `settings`, the daily copies
    /// the machines' programs keep of their settings, off by default: they may hold sign-ins
    /// of their own); `on` (needs a location first). How fast it goes is the location's
    /// `limit`.
    CloudBackup {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        location: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from_hour: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_hour: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_days: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold_back_percent: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leftover_hours: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        overdue_days: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        site: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        library: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recordings: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        settings: Option<bool>,
    },
    /// A cloud copy now, outside the hours too: here and on every machine.
    CloudBackupNow {},
    /// The cloud copies read back without restoring them: all, or one `job` and/or
    /// `machine` (a fingerprint or its folder). Answered at once; the result in the
    /// status's `cloud.verify`.
    CloudBackupVerify {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    /// A cloud copy restored (`do` "start", with `mode` "merge" or "replace"), looked at
    /// first without changing anything (`do` "look": what it would do, and the days it
    /// can be restored as of), or stopped (`do` "stop"). `job` "site" (the Site Manager's
    /// own backups, into the scheduled backups' folder; `machine` another Site Manager's
    /// folder, if not its own) or a machine's (`library`, or one its programs said:
    /// `recordings-switcher`, `recordings-desk`, `settings-…`; with `machine`: a
    /// fingerprint or its folder). `as_of`: the copy
    /// as it was at the end of that day (`YYYY-MM-DD`). Answered at once with `{ok,
    /// restore: {running, last}}`; how it goes in the status's `cloud.restore`.
    CloudBackupRestore {
        #[serde(rename = "do")]
        act: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<String>,
        /// Another machine's copy (its folder, or its fingerprint) instead of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// Bytes left free on the disk there (2 GiB): refused when it can't be.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_free: Option<u64>,
        /// Every file there is read whole to compare it (else a sum read earlier may
        /// stand for a file whose size and time are unchanged).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_files: Option<bool>,
        /// Where the copy is, for this restore alone (as `RestoreSources`).
        #[serde(flatten)]
        at: CopiesAt,
    },
    /// The copies a destination holds, for a machine that has nothing yet: only those of one
    /// `job` or `machine`'s folder. Answered `{ok, sources: {running, last}}` once listed, or
    /// after 2 s (`GET /api/v1/restore/sources` says the rest). `do` "stop": the list, or the
    /// fetch of a site's backup, ended.
    #[serde(rename = "restore/sources")]
    RestoreSources {
        #[serde(rename = "do", default, skip_serializing_if = "Option::is_none")]
        act: Option<String>,
        #[serde(flatten)]
        at: CopiesAt,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        job: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    /// What a restore of `job` would bring, and whether it fits: `CloudBackupRestore`'s
    /// "look", with its fields.
    #[serde(rename = "restore/preview")]
    RestorePreview {
        job: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_free: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check_files: Option<bool>,
        #[serde(flatten)]
        at: CopiesAt,
    },
    /// This Site Manager, one no machine has joined, takes the place of the lost one whose
    /// folder in the destination is `from`: its newest backup (as of the day `as_of`)
    /// fetched and staged with the site backups' `passphrase`, in place at the next start.
    /// With a recovery file, sealed with that same passphrase, its storage locations come
    /// along, so nothing is entered again.
    #[serde(rename = "restore/take_place")]
    RestoreTakePlace {
        #[serde(flatten)]
        at: CopiesAt,
        from: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        as_of: Option<String>,
        /// The site's backups' passphrase where it isn't the recovery file's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backup_passphrase: Option<Passphrase>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_api_keys: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        keep_login_tokens: Option<bool>,
    },
    /// While a library is restored: the items `items` (ids) before the others, in that
    /// order, on `machine` (none: the library served with the Site Manager).
    #[serde(rename = "restore/first")]
    RestoreFirst {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        items: Vec<String>,
    },
    /// The lost machine's folder `old_folder` in the destination given to `machine` (its
    /// fingerprint, its folder or its name; none: this Site Manager), which copies there
    /// from now on. Refused while the lost one is connected.
    #[serde(rename = "restore/adopt_machine")]
    RestoreAdoptMachine {
        old_folder: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    /// The storage locations, how they do on each machine and who uses them (the status's
    /// `storage`).
    #[serde(rename = "storage.locations")]
    StorageLocations {},
    /// A storage location added: `remote` as `idn_rclone::Remote` takes it (`{"kind":
    /// "s3"|"drive"|"folder"|"smb"|"rclone", …}` with its sign-in: kept sealed, never shown);
    /// `scope` "site" (every machine; not for a folder) or "machine" (`machine`: its
    /// fingerprint, or `site-manager`, also when left out); `limit` the most each machine's
    /// transfers take there (`5M`, `1M:off` for up and down; empty: none). `id`: only for one
    /// entered again whose id the site's settings still name. Answered `{ok, id, location}`.
    #[serde(rename = "storage.location_add")]
    StorageLocationAdd {
        name: String,
        remote: SignIn,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// The storage location `id` changed: the fields given; in `remote` the settings given,
    /// a sign-in left out stays (another `kind`: given whole). Refused, saying who uses it,
    /// when a machine that uses it would lose it by another `scope` or `machine`, unless
    /// `force`; and when something uses it and `remote` names another place (another folder,
    /// bucket, share or host), unless `moved` says that the files were moved there or may be
    /// left behind. A new sign-in alone is always taken.
    #[serde(rename = "storage.location_change")]
    StorageLocationChange {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote: Option<SignIn>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        force: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moved: Option<bool>,
    },
    /// The storage location `id` removed from the list (nothing in it is touched). Refused
    /// while a feature uses it, and while a machine of the site that could use it has never
    /// said what it uses: the error names them. `force`: removed whatever the machines use;
    /// what this Site Manager's own features use is still refused.
    #[serde(rename = "storage.location_remove")]
    StorageLocationRemove {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        force: Option<bool>,
    },
    /// The storage location `id` tested on `machine` (left out: the one it belongs to, a
    /// site's here; a site's on a machine only where something uses it): a small file
    /// written, read back and removed. Answered once done, `{ok, machine, health}`.
    #[serde(rename = "storage.location_test")]
    StorageLocationTest {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    /// Every storage location with its sign-in, encrypted with `passphrase` (at least 8
    /// characters), for a machine that takes this one's place: `{ok, name, data}` (base64).
    #[serde(rename = "storage.recovery_export")]
    StorageRecoveryExport { passphrase: Passphrase },
    /// A Google Drive sign-in started: answered `{ok, url}`, Google's consent page to open in
    /// the person's browser (an own Google app's `client_id` and `client_secret`, or
    /// rclone's).
    #[serde(rename = "storage.drive_start")]
    StorageDriveStart {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<Secret>,
    },
    /// The address the browser went to after agreeing, pasted back: the Drive is a new
    /// location `name` (in `folder`, "IDN" when left out, in the shared drive whose ID is
    /// `shared_drive` if given, else in the person's own Drive), or the location `id` is
    /// signed in to again; the same `client_id` and `client_secret` as at the start.
    /// Answered `{ok, id, location}`.
    #[serde(rename = "storage.drive_finish")]
    StorageDriveFinish {
        url: Secret,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        folder: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shared_drive: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_secret: Option<Secret>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        /// As [`SiteCommand::StorageLocationChange`]'s.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        moved: Option<bool>,
    },
    /// Transfers to and from storage while the site is live: `mode` "pause", "slow" (each
    /// location to `limit` at most) or "resume", on `machine` or the whole site; it lifts by
    /// itself after `lift_after_s` (60 to 604800; left out: 6 hours). Answered `{ok, live}`.
    #[serde(rename = "storage.live")]
    StorageLive {
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lift_after_s: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine: Option<String>,
    },
    /// A user: `action` "set" (with `role` admin, operator or viewer — left out: the
    /// user's own kept, a new user a viewer — and `password`, needed for a new one) or
    /// "remove".
    User {
        action: String,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
    },
}

/// What a token is for: an engine (`desk`, `switcher`, `display`, `data`, `node`) and a
/// machine's fingerprint (none: any of the site's machines).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TokenAud {
    pub engine: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// One channel's route: the receiver's channel `ch` (from 0) from the transmitter `tx`'s
/// channel `tx_ch` (`tx` empty: cleared).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RouteChange {
    pub ch: u16,
    pub tx: String,
    pub tx_ch: u16,
}

impl SiteCommand {
    /// Its path under `/api/v1/` (`route`, `network-devices/do`, …).
    pub fn path(&self) -> String {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| v["cmd"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    /// Its JSON body (`{}` when none).
    pub fn body(&self) -> Value {
        serde_json::to_value(self)
            .ok()
            .map(|v| v["body"].clone())
            .filter(|b| !b.is_null())
            .unwrap_or_else(|| Value::Object(Map::new()))
    }
}

/// The JSON schema of [`SiteCommand`].
pub fn schema() -> Value {
    serde_json::to_value(schemars::schema_for!(SiteCommand)).unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_restores_sign_in_and_passphrase_are_in_no_debug_line() {
        let c = SiteCommand::RestoreTakePlace {
            at: CopiesAt {
                remote: Some(SignIn(json!({"kind": "smb", "password": "smb-secret"}))),
                passphrase: Some(Passphrase("backup-secret".into())),
                ..Default::default()
            },
            from: "Office (aa11bb)".into(),
            as_of: None,
            backup_passphrase: Some(Passphrase("backup-secret".into())),
            keep_api_keys: None,
            keep_login_tokens: None,
        };
        let line = format!("{c:?}");
        assert!(line.contains("smb") && !line.contains("secret"), "{line}");
    }

    /// Every command that carries a secret, written as a debug line: the secret isn't in it.
    #[test]
    fn no_secret_is_in_a_commands_debug_line() {
        let cmd = |cmd: &str, body: Value| -> SiteCommand {
            serde_json::from_value(json!({"cmd": cmd, "body": body})).expect(cmd)
        };
        let s = "hush-hush-7431";
        let at = json!({"remote": {"kind": "s3", "secret_key": s}, "recovery": s,
            "passphrase": s});
        let with = |more: Value| {
            let mut v = at.clone();
            for (k, x) in more.as_object().unwrap() {
                v[k] = x.clone();
            }
            v
        };
        let settings = json!({"pin": s, "lan_password": s});
        let drive = json!({"kind": "drive", "token": s, "service_account": s,
            "client_secret": s});
        for c in [
            cmd("password", json!({"password": s})),
            cmd("mqtt_user", json!({"username": "a", "password": s})),
            cmd("user", json!({"action": "set", "name": "a", "password": s})),
            cmd(
                "node",
                json!({"fingerprint": "ab", "pin": s, "lan_password": s}),
            ),
            cmd("apply", json!({"to": ["ab"], "settings": settings})),
            cmd("template", json!({"name": "a", "settings": settings})),
            cmd(
                "copy_settings",
                json!({"from": "ab", "to": ["cd"], "pin": s}),
            ),
            cmd("backup_schedule", json!({"passphrase": s})),
            cmd("cloud_backup_restore", with(json!({"do": "look"}))),
            cmd("restore/sources", with(json!({}))),
            cmd("restore/preview", with(json!({"job": "library"}))),
            cmd(
                "restore/take_place",
                with(json!({"from": "a", "backup_passphrase": s})),
            ),
            cmd(
                "storage.location_add",
                json!({"name": "a", "remote": drive}),
            ),
            cmd(
                "storage.location_change",
                json!({"id": "a", "remote": drive}),
            ),
            cmd("storage.recovery_export", json!({"passphrase": s})),
            cmd("storage.drive_start", json!({"client_secret": s})),
            cmd(
                "storage.drive_finish",
                json!({"url": format!("http://127.0.0.1/?code={s}"), "client_secret": s}),
            ),
        ] {
            assert!(c.body().to_string().contains(s), "{}", c.path());
            for line in [format!("{c:?}"), format!("{c:#?}")] {
                assert!(!line.contains(s), "{line}");
            }
        }
    }

    /// Every command is a path the API answers (the generic changes' and the explicit
    /// POST routes'), and back to the same JSON.
    #[test]
    fn site_commands_are_the_apis_posts() {
        // (Each a command's name in commands.rs, matched as `"name"`.)
        let src = include_str!("commands.rs");
        for (c, body) in [
            (
                SiteCommand::Pairing { seconds: Some(60) },
                json!({"seconds": 60}),
            ),
            (SiteCommand::Close {}, json!({})),
            (SiteCommand::Approve { id: 3, name: None }, json!({"id": 3})),
            (
                SiteCommand::Update {
                    product: "idn-media-node".into(),
                    version: "1.2.3".into(),
                    to: crate::updates::To::Tag("room".into(), "Booth".into()),
                    when: None,
                    staged: Some(false),
                    downgrade: Some(true),
                },
                json!({"product": "idn-media-node", "version": "1.2.3",
                    "to": "tag:room=Booth", "staged": false, "downgrade": true}),
            ),
            (SiteCommand::JoinCode { cancel: None }, json!({})),
            (
                SiteCommand::JoinCode { cancel: Some(2) },
                json!({"cancel": 2}),
            ),
            (
                SiteCommand::Route {
                    fingerprint: "ab".into(),
                    receiver: "Desk".into(),
                    changes: vec![RouteChange {
                        ch: 0,
                        tx: "B (Mic)".into(),
                        tx_ch: 1,
                    }],
                },
                json!({"fingerprint": "ab", "receiver": "Desk", "changes": [{"ch": 0, "tx": "B (Mic)", "tx_ch": 1}]}),
            ),
            (
                SiteCommand::NetworkDevicesDo(
                    json!({"op": "unsubscribe", "device": "Box", "channel": 2})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
                json!({"op": "unsubscribe", "device": "Box", "channel": 2}),
            ),
            (SiteCommand::UpdateStop {}, json!({})),
            (
                SiteCommand::CloudBackup {
                    on: Some(true),
                    location: Some("loc-1".into()),
                    folder: None,
                    from_hour: Some(1),
                    to_hour: Some(5),
                    keep_days: None,
                    hold_back_percent: Some(80),
                    leftover_hours: None,
                    overdue_days: Some(3),
                    site: None,
                    library: Some(true),
                    recordings: None,
                    settings: None,
                },
                json!({"on": true, "location": "loc-1",
                       "from_hour": 1, "to_hour": 5, "hold_back_percent": 80, "overdue_days": 3,
                       "library": true}),
            ),
            (SiteCommand::CloudBackupNow {}, json!({})),
            (
                SiteCommand::CloudBackupVerify {
                    job: None,
                    machine: Some("ab".into()),
                },
                json!({"machine": "ab"}),
            ),
            (
                SiteCommand::CloudBackupRestore {
                    act: "start".into(),
                    job: Some("library".into()),
                    machine: Some("ab".into()),
                    mode: Some("merge".into()),
                    as_of: None,
                    from: Some("Old PC (aa11bb)".into()),
                    keep_free: None,
                    check_files: None,
                    at: CopiesAt::default(),
                },
                json!({"do": "start", "job": "library", "machine": "ab", "mode": "merge",
                       "from": "Old PC (aa11bb)"}),
            ),
            (
                SiteCommand::RestoreSources {
                    act: None,
                    at: CopiesAt {
                        remote: Some(SignIn(json!({"kind": "folder", "path": "/srv/copies"}))),
                        ..Default::default()
                    },
                    job: Some("site".into()),
                    machine: None,
                },
                json!({"remote": {"kind": "folder", "path": "/srv/copies"}, "job": "site"}),
            ),
            (
                SiteCommand::RestorePreview {
                    job: "library".into(),
                    machine: Some("ab".into()),
                    as_of: None,
                    from: None,
                    keep_free: Some(5),
                    check_files: None,
                    at: CopiesAt::default(),
                },
                json!({"job": "library", "machine": "ab", "keep_free": 5}),
            ),
            (
                SiteCommand::RestoreTakePlace {
                    at: CopiesAt {
                        location: Some("loc-1".into()),
                        passphrase: Some(Passphrase("x".into())),
                        ..Default::default()
                    },
                    from: "Office (aa11bb)".into(),
                    as_of: None,
                    backup_passphrase: None,
                    keep_api_keys: None,
                    keep_login_tokens: Some(true),
                },
                json!({"location": "loc-1",
                       "from": "Office (aa11bb)", "passphrase": "x", "keep_login_tokens": true}),
            ),
            (
                SiteCommand::RestoreFirst {
                    machine: None,
                    items: vec!["one".into()],
                },
                json!({"items": ["one"]}),
            ),
            (
                SiteCommand::RestoreAdoptMachine {
                    old_folder: "Old PC (aa11bb)".into(),
                    machine: Some("ab".into()),
                },
                json!({"old_folder": "Old PC (aa11bb)", "machine": "ab"}),
            ),
            (
                SiteCommand::LinkTest {
                    fingerprint: "ab".into(),
                    need_up_kbps: Some(8000),
                    need_down_kbps: None,
                },
                json!({"fingerprint": "ab", "need_up_kbps": 8000}),
            ),
            (
                SiteCommand::LinkNeed {
                    up_kbps: None,
                    down_kbps: Some(20000),
                    rtt_ms: None,
                    loss_pct: Some(2.5),
                },
                json!({"down_kbps": 20000, "loss_pct": 2.5}),
            ),
            (
                SiteCommand::RouteCell {
                    receiver_id: "idn/ab/Desk".into(),
                    ch: 0,
                    tx_id: "Box (network audio)".into(),
                    tx_ch: 2,
                    on: None,
                },
                json!({"receiver_id": "idn/ab/Desk", "ch": 0, "tx_id": "Box (network audio)", "tx_ch": 2}),
            ),
            (
                SiteCommand::CopySettings {
                    from: "ab".into(),
                    to: vec!["cd".into()],
                    groups: vec!["video".into()],
                    pin: None,
                },
                json!({"from": "ab", "to": ["cd"], "groups": ["video"]}),
            ),
            (
                SiteCommand::ApplyTemplate {
                    name: "Booth".into(),
                    to: vec!["cd".into()],
                },
                json!({"name": "Booth", "to": ["cd"]}),
            ),
            (
                SiteCommand::ApiKeyRename {
                    id: "0a1b2c3d4e5f".into(),
                    name: "Stage tablet".into(),
                },
                json!({"id": "0a1b2c3d4e5f", "name": "Stage tablet"}),
            ),
            (
                SiteCommand::Token {
                    aud: TokenAud {
                        engine: "desk".into(),
                        machine: None,
                    },
                    scope: "read".into(),
                    ttl_s: Some(600),
                },
                json!({"aud": {"engine": "desk"}, "scope": "read", "ttl_s": 600}),
            ),
            (
                SiteCommand::Option {
                    scope: "site".into(),
                    target: None,
                    key: "audio.rate".into(),
                    value: "96000".into(),
                },
                json!({"scope": "site", "key": "audio.rate", "value": "96000"}),
            ),
            (SiteCommand::StorageLocations {}, json!({})),
            (
                SiteCommand::StorageLocationAdd {
                    name: "NAS".into(),
                    remote: SignIn(json!({"kind": "folder", "path": "/mnt/nas"})),
                    scope: None,
                    machine: None,
                    limit: Some("5M".into()),
                    id: None,
                },
                json!({"name": "NAS", "remote": {"kind": "folder", "path": "/mnt/nas"},
                    "limit": "5M"}),
            ),
            (
                SiteCommand::StorageLocationChange {
                    id: "loc-1".into(),
                    name: Some("Disk".into()),
                    remote: None,
                    scope: None,
                    machine: None,
                    limit: None,
                    force: None,
                    moved: None,
                },
                json!({"id": "loc-1", "name": "Disk"}),
            ),
            (
                SiteCommand::StorageLocationRemove {
                    id: "loc-1".into(),
                    force: Some(true),
                },
                json!({"id": "loc-1", "force": true}),
            ),
            (
                SiteCommand::StorageLocationTest {
                    id: "loc-1".into(),
                    machine: Some("ab".into()),
                },
                json!({"id": "loc-1", "machine": "ab"}),
            ),
            (
                SiteCommand::StorageRecoveryExport {
                    passphrase: "a long passphrase".into(),
                },
                json!({"passphrase": "a long passphrase"}),
            ),
            (
                SiteCommand::StorageDriveStart {
                    client_id: None,
                    client_secret: None,
                },
                json!({}),
            ),
            (
                SiteCommand::StorageDriveFinish {
                    url: "http://127.0.0.1:53682/?code=x".into(),
                    id: None,
                    name: Some("Drive".into()),
                    folder: None,
                    shared_drive: None,
                    client_id: None,
                    client_secret: None,
                    limit: None,
                    moved: None,
                },
                json!({"url": "http://127.0.0.1:53682/?code=x", "name": "Drive"}),
            ),
            (
                SiteCommand::StorageLive {
                    mode: "slow".into(),
                    limit: Some("2M".into()),
                    lift_after_s: None,
                    machine: None,
                },
                json!({"mode": "slow", "limit": "2M"}),
            ),
        ] {
            assert_eq!(c.body(), body, "{c:?}");
            let p = format!("\"{}\"", c.path());
            assert!(src.contains(&p), "{p} is not a command");
            let back: SiteCommand =
                serde_json::from_value(json!({"cmd": c.path(), "body": body})).unwrap();
            assert_eq!(back, c);
        }
        let s = schema().to_string();
        for name in [
            "pairing",
            "join_code",
            "route",
            "network-devices/pool",
            "user",
            "update/stop",
            "route_cell",
            "copy_settings",
            "apply_template",
            "cloud_backup_restore",
        ] {
            assert!(s.contains(name), "{name} not in the schema");
        }
        // Every command's path is one a role's capabilities list (crate::users::POST_PATHS).
        fn cmds(v: &Value, out: &mut Vec<String>) {
            match v {
                Value::Object(o) => {
                    if let Some(c) = o.get("properties").and_then(|p| p.get("cmd")) {
                        for x in c["enum"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .chain(c.get("const"))
                        {
                            out.extend(x.as_str().map(str::to_owned));
                        }
                    }
                    o.values().for_each(|x| cmds(x, out));
                }
                Value::Array(a) => a.iter().for_each(|x| cmds(x, out)),
                _ => {}
            }
        }
        let mut paths = Vec::new();
        cmds(&schema(), &mut paths);
        assert!(paths.len() >= 25, "{paths:?}");
        for p in &paths {
            assert!(
                crate::users::POST_PATHS.contains(&p.as_str()),
                "{p} not in POST_PATHS"
            );
        }
    }
}
