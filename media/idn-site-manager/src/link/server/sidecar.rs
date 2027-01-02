//! The Site Manager as an application's own endpoint, in a container beside it
//! (spec/extensions/idn-site-manager-sidecar.md): the inbox handed to the API's event
//! stream instead of the MQTT broker, consistent snapshots of the state folder, the
//! application's revocations applied before any machine links, machines recovered after a
//! restore, and a clean stop.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

mod app_data;
mod events;
mod health;
mod latest;
mod notices;
mod pump;
#[cfg(test)]
pub(crate) use pump::Hello;
mod recover;
mod revocations;
mod snapshot;
mod stop;
mod voice_health;
mod voice_notices;

pub(crate) use app_data::DeliveryNotice;
#[cfg(test)]
pub(crate) use app_data::{DataNotice, SessionNotice};
pub(crate) use health::{DoorHealth, DoorTurnedAway};
#[cfg(test)]
pub(crate) use health::{Health, RefusedHealth, StoreHealth};
pub use pump::{DEFAULT_WINDOW, EventPump, MAX_WINDOW, PumpHandle, blocking};

pub(crate) use idn_voice_server::health::VoiceHealth;
#[cfg(test)]
pub(crate) use idn_voice_server::health::{VoiceProblem, VoiceSetAside, VoiceStoreHealth};
pub(crate) use snapshot::MOVED_STORE;
pub use snapshot::{
    SnapshotOptions, SnapshotRestored, backup_copy, move_redb_into, put_snapshot,
    renew_after_restore, renew_after_restore_store, restore_snapshot,
};
pub use stop::{Closed, StillOpen};
pub(crate) use voice_health::{VoiceElsewhere, VoiceRecordingsHealth};
#[cfg(test)]
pub(crate) use voice_notices::VoiceNotice;

// The site's journal (`crate::journal`, the one event log) and its own values.
use crate::journal::{STREAM_EVENTS, STREAM_META};
/// Inbox items that are a dead letter sent again: their sequence → the retry's number.
pub(super) const STREAM_RETRIES: idn_store::Table<u64, u32> =
    idn_store::Table::new("stream_retries");
/// Every fingerprint revoked here (from either API, or the console) or applied by the
/// application, known machine or not: fingerprint → JSON `{at_ms, by, source}`. A
/// sidecar's never removed (§SC.5); the usual Site Manager's cleared when the site CA
/// lets the machine join again (§SM.4.5).
pub(super) const REVOKED: idn_store::Table<str, [u8]> = idn_store::Table::new("revoked");

/// What a machine is answered while the list of revoked fingerprints can't be read.
const REVOKED_UNREAD: &str = "the Site Manager can't read its revoked list; try again";

/// How the Site Manager runs as an application's endpoint ([`Config::endpoint`]).
#[derive(Debug, Clone)]
pub struct SidecarOptions {
    /// Machine links wait after each start until the application has applied its
    /// revocations once (`POST /api/revocations/apply`); joins with a token don't wait.
    pub revocations_first: bool,
    /// Whether IDN Voice is served too (`/voice` and its ports; off: the API, `/healthz`
    /// and `/idn/link` only).
    pub voice: bool,
    /// Voice (with `voice` or `messaging` on) runs in a program of its own,
    /// `idn-voice-server`, on this Site Manager's folder: `/voice` is passed on to it, what
    /// that program asks of the site is answered, and `GET /api/voice` tells where it is.
    pub voice_elsewhere: bool,
    /// Text messages in it: `None` as `voice`. `Some(true)` with `voice` off: Voice is served
    /// with messages alone. Neither on: it isn't ([`voice_options`](Self::voice_options)).
    pub messaging: Option<bool>,
    /// Voice's own HTTPS port (while it is served): `None` as the process says
    /// (`IDN_VOICE_HTTPS`, 29203 by default); `Some(None)`: none (Voice's link is still on
    /// the door when QUIC is on); `Some(Some(a))`: that address.
    pub voice_https: Option<Option<std::net::SocketAddr>>,
}

impl Default for SidecarOptions {
    fn default() -> Self {
        SidecarOptions {
            revocations_first: true,
            voice: false,
            voice_elsewhere: false,
            messaging: None,
            voice_https: None,
        }
    }
}

impl SidecarOptions {
    /// What Voice is started with: each option sets the site's switch (`voice_on`,
    /// `messaging_on`) only where it differs from the last start's, so a switch changed
    /// while Voice ran stays as it is over a restart.
    pub fn voice_options(&self) -> idn_voice::model::StartOptions {
        idn_voice::model::StartOptions {
            voice: self.voice,
            messaging: self.messaging,
        }
    }
}

/// The sidecar's state in a running Site Manager (nothing on disk). (Stopping and the
/// journal's channel, every mode's, are the Site Manager's own: [`super::Life`].)
pub(crate) struct State {
    /// The application has applied its revocations since this start.
    revocations_applied: AtomicBool,
    /// The stream connected now: told to end when another takes its place.
    stream: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Voice's live notices to the streams connected now ([`SiteManager::voice_notice`]):
    /// never kept, never sent again; a reader that falls behind loses the oldest, an SOS
    /// never for ordinary talk.
    voice: notices::Notices,
    /// Voice's notices a slow reader lost, since the start.
    voice_dropped: std::sync::atomic::AtomicU64,
    /// App data's requests waiting for the application's answer.
    data: app_data::Requests,
    /// The health as last read ([`SiteManager::health`]).
    health: Arc<latest::Latest<serde_json::Value>>,
    /// The databases this Site Manager opened itself (its store, its broker's, Voice's):
    /// what [`Closed`] waits for besides the Site Manager.
    databases: Arc<Mutex<Vec<Watched>>>,
}

impl State {
    /// With room for `voice_notices` of Voice's notices for each stream's reader (the
    /// inbox limits' `voice_notices`).
    pub(crate) fn new(voice_notices: usize) -> State {
        State {
            revocations_applied: AtomicBool::new(false),
            stream: Mutex::new(None),
            voice: notices::Notices::new(voice_notices),
            voice_dropped: Default::default(),
            data: Default::default(),
            health: Default::default(),
            databases: Default::default(),
        }
    }
}

/// A database watched until it is closed: its short name (for the log), and what tells.
type Watched = (&'static str, idn_store::Probe);

impl SiteManager {
    /// Called once by [`SiteManager::start`]: the journal's tables made and the journal
    /// of events started (every Site Manager's: `GET /api/events` and `idn/site/events`,
    /// §SM.6.2; a sidecar's stream too, its inbox going there instead of the broker).
    pub(crate) fn sidecar_start(&self) -> io::Result<()> {
        // (The journal's own tables are made as it opens.)
        self.0.store.write(|w| {
            w.create_table(STREAM_RETRIES)?;
            w.create_table(REVOKED)
        })?;
        if let Some(rx) = self.0.life.journal_rx.lock_ok().take() {
            self.keep_task(tokio::spawn(self.clone().journal_events(rx)));
        }
        if self.sidecar().is_some() {
            self.log(&format!(
                "site manager: running as an application's endpoint; machine links {}",
                if self.revocations_first() {
                    "wait for the application's revocations"
                } else {
                    "taken at once"
                }
            ));
        }
        Ok(())
    }

    /// The sidecar's options; `None`: the usual Site Manager (the inbox to MQTT).
    pub fn sidecar(&self) -> Option<&SidecarOptions> {
        self.0.cfg.endpoint.as_ref()
    }

    /// Whether IDN Voice is served: always, but for a sidecar that turned on neither voice nor
    /// messaging.
    pub fn voice_served(&self) -> bool {
        self.voice_options().runs()
    }

    /// What Voice is started with here ([`SidecarOptions::voice_options`]); no sidecar: all
    /// of it.
    pub(crate) fn voice_options(&self) -> idn_voice::model::StartOptions {
        self.sidecar().map_or(
            idn_voice::model::StartOptions {
                voice: true,
                messaging: None,
            },
            SidecarOptions::voice_options,
        )
    }

    /// The three switches of the Voice this endpoint runs changed for the site while it runs
    /// (one not given stays as it is), as `by`; what is on now. Voice and messaging off:
    /// sign-in, presence, SOS and app data go on. Kept over a restart with the same options.
    /// `not_reached` when it is a Voice server's that doesn't answer now;
    /// `not_running` when it runs none (a whole Site Manager's is changed at
    /// [`Handle::set_voice_features`](crate::host::Handle::set_voice_features)). On a thread
    /// that may wait (the store).
    pub fn set_voice_features(
        &self,
        voice: Option<bool>,
        messaging: Option<bool>,
        data: Option<bool>,
        by: &str,
    ) -> Result<crate::VoiceFeatures, idn_common::code::Refusal> {
        crate::voice::set_features(self.own_voice(), voice, messaging, data, by)
    }

    /// Pages of these origins (`https://app.example.com`) may use the Voice this endpoint runs
    /// from now on, in place of those it listed until now, as `by`: for an application whose
    /// addresses change while it runs. Not kept: the next start takes `IDN_VOICE_ORIGINS`'s
    /// again. `bad_request`: one of them isn't an origin, nothing changed; `not_running` when
    /// it runs no Voice.
    pub fn set_voice_origins(
        &self,
        origins: &[String],
        by: &str,
    ) -> Result<(), idn_common::code::Refusal> {
        crate::voice::set_origins(self.own_voice(), origins, by)
    }

    /// The Voice this endpoint runs itself. (Not used under the lock: a stop takes Voice out
    /// meanwhile.)
    fn own_voice(&self) -> Option<crate::voice::Asked> {
        self.0
            .voice
            .lock_ok()
            .as_ref()
            .and_then(crate::voice::Kept::asked)
    }

    /// Where Voice's recordings are kept ([`Config::voice_recordings`]).
    pub fn voice_recordings(&self) -> &VoiceRecordings {
        &self.0.cfg.voice_recordings
    }

    /// The folders a storage location made over the HTTP API may lie in
    /// ([`Config::storage_folders`]), and whether a raw rclone remote may be one
    /// ([`Config::storage_raw_rclone`]).
    pub(crate) fn storage_allowed(&self) -> (&[PathBuf], bool) {
        let c = &self.0.cfg;
        (&c.storage_folders, c.storage_raw_rclone)
    }

    fn revocations_first(&self) -> bool {
        self.sidecar().is_some_and(|s| s.revocations_first)
    }

    /// Whether the application has applied its revocations since this start.
    pub fn revocations_applied(&self) -> bool {
        self.0.sidecar.revocations_applied.load(Ordering::Relaxed)
    }

    /// Whether machine `fp` may link now, after its certificate was checked: not while
    /// stopping, not before the application's revocations when they come first, and not a
    /// fingerprint on the revoked list (a sidecar's never; the usual Site Manager's until
    /// the site CA lets the machine join again). The `Err` is what the machine is answered; it tries again
    /// (1 s growing to 30 s).
    pub(crate) fn admit_machine(&self, fp: &str) -> Result<(), idn_common::code::Refusal> {
        use idn_common::code::{Code, code_of};
        if self.stopping() {
            return Err(Code::NotRunning.why("the Site Manager is stopping; try again"));
        }
        if self.revocations_first() && !self.revocations_applied() {
            return Err(Code::NotRunning
                .why("the Site Manager is starting (waiting for its revocations); try again"));
        }
        match self.listed_revoked(fp) {
            Ok(false) => Ok(()),
            Ok(true) => Err(Code::CodeRevoked.why("revoked")),
            Err(e) => Err(code_of(&e).why(REVOKED_UNREAD)),
        }
    }

    /// Whether machine `fp`, admitted a moment ago, may still be listed as linked: asked
    /// once its link is in the `online` list, without that list's lock (it reads the store).
    /// A revoke lists the fingerprint (and marks the record) before it looks in the list for
    /// the link to close: one that found no link yet is seen here, and one not seen here
    /// finds the link. Stopping too: the stop closes the links it finds in the list.
    pub(crate) fn still_admitted(&self, fp: &str) -> Result<(), &'static str> {
        if self.stopping() {
            return Err("the Site Manager is stopping; try again");
        }
        match self.listed_revoked(fp) {
            Ok(false) if !self.0.authority.is_denied(fp) => {}
            Ok(_) => return Err("revoked"),
            Err(_) => return Err(REVOKED_UNREAD),
        }
        match self.machine(fp) {
            Some(m) if m.revoked => Err("revoked"),
            Some(m) if m.left => Err("left the site; join it again"),
            _ => Ok(()),
        }
    }

    /// Whether machine `fp` is gone from the site: revoked, denied or left, on the list, in
    /// its record or at the site CA, whichever was marked first. One never seen isn't.
    pub(super) fn gone_from_site(&self, fp: &str) -> bool {
        let a = &self.0.authority;
        a.is_denied(fp)
            || (a.ever_enrolled(fp) && !a.has_active_certificate(fp))
            || self.listed_revoked(fp).unwrap_or(false)
            || self.machine(fp).is_some_and(|m| m.revoked || m.left)
    }
}

/// A fingerprint as machines are keyed: 64 hex digits, lower case.
pub(super) fn fingerprint_ok(fp: &str) -> bool {
    fp.len() == 64
        && fp
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `plant=PD,role=batch` back into its pairs.
fn tags_of(text: &str) -> BTreeMap<String, String> {
    text.split(',')
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_64_lower_hex_digits() {
        assert!(fingerprint_ok(&"ab".repeat(32)));
        assert!(!fingerprint_ok(&"AB".repeat(32)));
        assert!(!fingerprint_ok("abc"));
        assert!(!fingerprint_ok(&"g".repeat(64)));
    }

    #[test]
    fn tags_read_back() {
        let t = tags_of("plant=PD,role=batch");
        assert_eq!(t.get("plant").map(String::as_str), Some("PD"));
        assert_eq!(t.get("role").map(String::as_str), Some("batch"));
        assert!(tags_of("").is_empty());
    }

    /// A machine revoked while its connection is still to be journalled: `revoked` is the last
    /// word, with no `online` after it and no `offline` beside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn nothing_of_a_revoked_machines_link_comes_after_its_revoke() {
        let d = idn_common::testing::TempDir::new("idn-sm-revoke-order");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let from = sm.journal_last().unwrap();
        let fp = "ab".repeat(32);
        let me = (sm.clone(), fp.clone());
        tokio::task::spawn_blocking(move || {
            let (sm, fp) = me;
            sm.emit(Event::Online(fp.clone()));
            sm.machine_revoked(&fp);
            // (A link put in just before the revoke says so only now.)
            sm.emit(Event::Online(fp.clone()));
            sm.emit(Event::Offline(fp));
        })
        .await
        .unwrap();
        sm.shutdown().await;
        let written = sm.journal_after(from, 100).unwrap();
        let told: Vec<&str> = written
            .iter()
            .filter(|e| e["fingerprint"] == fp.as_str())
            .filter_map(|e| e["event"].as_str())
            .collect();
        assert!(
            matches!(told[..], ["revoked"] | ["online", "revoked"]),
            "{told:?}"
        );
    }

    /// An endpoint in folder `dir` on a Postgres schema of its own; the test database's
    /// address with it.
    #[cfg(feature = "postgres")]
    pub(super) async fn on_postgres(
        dir: &std::path::Path,
    ) -> Option<(SiteManager, idn_store::PgConfig)> {
        let url = idn_common::testing::need_value("postgres", "IDN_TEST_POSTGRES")?;
        let schema = format!("idn_sm_test_{}", idn_open_protocol::random::token_hex(6));
        let cfg = idn_store::PgConfig::new(&url, &schema)
            .unwrap()
            .migrate(true);
        Some((endpoint_at(dir, &cfg).await, cfg))
    }

    /// An endpoint in folder `dir` on the Postgres schema of `cfg`.
    #[cfg(feature = "postgres")]
    async fn endpoint_at(dir: &std::path::Path, cfg: &idn_store::PgConfig) -> SiteManager {
        SiteManager::start(Config {
            data_dir: dir.to_owned(),
            store: StoreAt {
                at: Some(idn_store::Backend::Postgres(cfg.clone())),
                schema: None,
            },
            endpoint: Some(SidecarOptions {
                revocations_first: false,
                voice: false,
                voice_elsewhere: false,
                messaging: None,
                voice_https: Some(None),
            }),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap()
    }

    /// The first start after the site's database was put back and marked restored switches
    /// off the backup's named API keys and login tokens, and only then takes the mark away.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_restored_database_switches_off_keys_and_login_tokens() {
        use idn_open_protocol::trust::token;
        let d = idn_common::testing::TempDir::new("idn-sm-restored-database");
        let Some((sm, cfg)) = on_postgres(d.path()).await else {
            return;
        };
        let stopped = |sm: &SiteManager, who: &str| {
            token::not_before(&sm.0.authority.options(), "", who).is_some()
        };
        assert!(!stopped(&sm, "ann") && !stopped(&sm, "key:k1"));
        let keys = d.join("api_keys.json");
        let made = idn_common::epoch::secs() - 10;
        std::fs::write(
            &keys,
            serde_json::json!([{"id": "k1", "created": made}]).to_string(),
        )
        .unwrap();
        sm.files_changed();
        assert!(sm.shutdown().await);
        let probe = sm.closed_probe();
        drop(sm);
        let at = idn_store::Backend::Postgres(cfg.clone());
        tokio::task::spawn_blocking(move || {
            idn_common::testing::wait_for("the store closed", Duration::from_secs(10), || {
                probe.is_closed()
            });
            idn_store::Store::mark_restored(&at).unwrap();
        })
        .await
        .unwrap();
        let sm = endpoint_at(d.path(), &cfg).await;
        let (ann, key) = (stopped(&sm, "ann"), stopped(&sm, "key:k1"));
        let list: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&keys).unwrap()).unwrap();
        assert!(sm.shutdown().await);
        let probe = sm.closed_probe();
        drop(sm);
        tokio::task::spawn_blocking(move || {
            idn_common::testing::wait_for("the store closed", Duration::from_secs(10), || {
                probe.is_closed()
            });
            let s = idn_store::Store::open_postgres(&cfg).unwrap();
            let still = s.restored().unwrap();
            let _ = s.drop_schema();
            assert!(!still, "the mark gone");
        })
        .await
        .unwrap();
        assert!(ann, "every person's login tokens withdrawn");
        assert!(key, "the API key stopped");
        assert_eq!(list[0]["revoked"], true);
    }

    /// A link-only Site Manager (a sidecar, a tenant) withdraws the administrator's tokens
    /// at its start when the site password was reset while it was stopped (the
    /// `admin-password` command's own call), as the full one does.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_password_reset_while_stopped_withdraws_the_admins_tokens() {
        use idn_open_protocol::trust::token;
        let d = idn_common::testing::TempDir::new("idn-sm-link-reset-password");
        std::fs::create_dir_all(d.path()).unwrap();
        crate::set_password(&d, "first-password").unwrap();
        {
            // As a start before the reset left it: the hash remembered as seen.
            let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
            crate::users::remember_site_password(&store, &d, None);
        }
        crate::set_password(&d, "second-password").unwrap();
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let nb = token::not_before(&sm.0.authority.options(), "", crate::users::ADMIN);
        assert!(nb.is_some(), "withdrawn at the start");
        sm.shutdown().await;
    }

    /// New tags show in the machine list at once: the list's copy of the records, kept a
    /// second, isn't given out once a record changed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn new_tags_show_in_the_machine_list_at_once() {
        let d = idn_common::testing::TempDir::new("idn-sm-tags-at-once");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let fp = "ab".repeat(32);
        let m = Machine {
            fingerprint: fp.clone(),
            name: "tagged".into(),
            topic: "tagged".into(),
            tags: [("plant".to_owned(), "PD".to_owned())].into(),
            enrolled_ms: 1,
            last_seen_ms: 1,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        let bytes = serde_json::to_vec(&m).unwrap();
        sm.0.store
            .write(|w| w.insert(MACHINES, fp.as_str(), bytes.as_slice()))
            .unwrap();
        let tags = |sm: &SiteManager| sm.link_sides()[&fp].record["tags"].clone();
        assert_eq!(tags(&sm), serde_json::json!({ "plant": "PD" }));
        sm.set_tags(&fp, [("plant".to_owned(), "KC".to_owned())].into())
            .await
            .unwrap();
        assert_eq!(tags(&sm), serde_json::json!({ "plant": "KC" }));
        sm.shutdown().await;
    }

    /// A link-only Site Manager switches off every person's login tokens at its start after
    /// a restore that didn't keep them (`restore`, `restore-snapshot`), as the full one
    /// does, and the mark goes (a sidecar or tenant never did, and
    /// `tokens` listed none while the mark stayed).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restore_switches_off_login_tokens_at_a_link_only_start() {
        use idn_open_protocol::trust::token;
        let d = idn_common::testing::TempDir::new("idn-sm-link-logins-off");
        std::fs::create_dir_all(d.path()).unwrap();
        crate::tokens::mark_logins_off(&d).unwrap();
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let nb = token::not_before(&sm.0.authority.options(), "", "ann");
        assert!(nb.is_some(), "every person's withdrawn at the start");
        assert!(
            token::not_before(&sm.0.authority.options(), "", "key:k1").is_none(),
            "API keys not touched"
        );
        assert!(!d.join("logins-off.pending").exists(), "the mark gone");
        sm.shutdown().await;
    }

    /// A link-only Site Manager follows a site password reset made while it runs, with no
    /// panel and no restart, at its look every 5 s: the administrator's tokens withdrawn
    /// when the reset says to remove them, kept when it says to keep them (nothing
    /// followed until the next start before).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_password_reset_while_running_is_followed() {
        use idn_open_protocol::trust::token;
        let d = idn_common::testing::TempDir::new("idn-sm-link-reset-running");
        std::fs::create_dir_all(d.path()).unwrap();
        crate::set_password(&d, "first-password").unwrap();
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let nb = || token::not_before(&sm.0.authority.options(), "", crate::users::ADMIN);
        assert_eq!(nb(), None, "the first start withdraws nothing");
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let until = std::time::Instant::now() + Duration::from_secs(20);
            while !done() {
                assert!(std::time::Instant::now() < until, "{what}");
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        crate::set_password_choosing(&d, "second-password", false).unwrap();
        wait("withdrawn while running", &|| nb().is_some());
        let first = nb();
        let choice = d.join(crate::ADMIN_TOKENS_CHOICE);
        assert!(!choice.exists(), "the choice taken");
        // Kept: the choice taken, nothing withdrawn again.
        std::thread::sleep(Duration::from_secs(1));
        crate::set_password_choosing(&d, "third-password", true).unwrap();
        wait("the keep choice taken", &|| !choice.exists());
        assert_eq!(nb(), first, "kept");
        sm.shutdown().await;
    }
}
