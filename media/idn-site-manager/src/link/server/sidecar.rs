//! The Site Manager as an application's own endpoint, in a container beside it
//! (spec/extensions/idn-site-manager-sidecar.md): the inbox handed to the API's event
//! stream instead of the MQTT broker, consistent snapshots of the state folder, the
//! application's revocations applied before any machine links, machines recovered after a
//! restore, and a clean stop.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

mod events;
mod pump;
#[cfg(test)]
pub(crate) use pump::Hello;
mod recover;
mod revocations;
mod snapshot;

pub use pump::{DEFAULT_WINDOW, EventPump, MAX_WINDOW, PumpHandle, blocking};

pub use snapshot::{
    backup_copy, move_redb_into, renew_after_restore, renew_after_restore_store, restore_snapshot,
};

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

/// The most a stop waits for a store commit to finish, each of its two times.
const SETTLE_WITHIN: Duration = Duration::from_millis(1500);
/// The most a stop waits to give back the router's forward (beside the settling).
const STOP_UNMAP_WITHIN: Duration = Duration::from_secs(1);
/// The most a stop waits for the closed links' `Offline` events and the journal's queue
/// to be written (they were dropped), and how often it looks.
const JOURNAL_DRAIN_WITHIN: Duration = Duration::from_secs(1);
const JOURNAL_DRAIN_EVERY: Duration = Duration::from_millis(10);

/// How the Site Manager runs as an application's endpoint ([`Config::sidecar`]).
#[derive(Debug, Clone)]
pub struct SidecarOptions {
    /// Machine links wait after each start until the application has applied its
    /// revocations once (`POST /api/revocations/apply`); joins with a token don't wait.
    pub revocations_first: bool,
    /// Whether IDN Voice is served too (`/voice` and its ports; off: the API, `/healthz`
    /// and `/idn/link` only).
    pub voice: bool,
}

impl Default for SidecarOptions {
    fn default() -> Self {
        SidecarOptions {
            revocations_first: true,
            voice: false,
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
}

impl State {
    pub(crate) fn new() -> State {
        State {
            revocations_applied: AtomicBool::new(false),
            stream: Mutex::new(None),
        }
    }
}

/// Tells when a Site Manager has closed: every handle to it dropped, and its database
/// with them, so the next start finds it closed cleanly and has nothing to repair
/// ([`SiteManager::closed_probe`]).
pub struct Closed(std::sync::Weak<Shared>);

impl Closed {
    /// Whether the Site Manager (and its database) is closed.
    pub fn is_closed(&self) -> bool {
        self.0.strong_count() == 0
    }
}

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
            idn_open_protocol::log::log(&format!(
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
        self.0.cfg.sidecar.as_ref()
    }

    /// Whether IDN Voice is served: always, but for a sidecar that didn't turn it on.
    pub fn voice_served(&self) -> bool {
        self.sidecar().is_none_or(|s| s.voice)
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
    pub(crate) fn admit_machine(&self, fp: &str) -> Result<(), &'static str> {
        if self.stopping() {
            return Err("the Site Manager is stopping; try again");
        }
        if self.revocations_first() && !self.revocations_applied() {
            return Err("the Site Manager is starting (waiting for its revocations); try again");
        }
        match self.listed_revoked(fp) {
            Ok(false) => Ok(()),
            Ok(true) => Err("revoked"),
            Err(_) => Err(REVOKED_UNREAD),
        }
    }

    /// Whether machine `fp`, admitted a moment ago, may still be listed as linked: called
    /// with the `online` lock held, as the link is put in. A revoke lists the fingerprint
    /// (and marks the record) before it takes that lock to close the link, so a revoke
    /// that came between the admission and here is seen now, rather than leaving a
    /// revoked machine linked whose link the revoke never found. Stopping too: the stop
    /// closes the links it finds under the same lock.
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

    /// Called by the store holding its commit lock, before it commits: while stopping,
    /// every batch waiting is answered with an error and nothing more is committed (the
    /// machine sends them again once it is back; nothing it had acknowledged is lost).
    /// `true`: refused, the caller's own batch with them.
    pub(crate) fn refuse_store_while_stopping(&self) -> bool {
        if !self.stopping() {
            return false;
        }
        for (_, _, tx) in std::mem::take(&mut *self.0.store_waiting.lock_ok()) {
            let _ = tx.send(Err(io::Error::other(
                "the Site Manager is stopping; send it again once it is back",
            )));
        }
        true
    }

    /// What tells the caller when this Site Manager (its database) has closed.
    pub fn closed_probe(&self) -> Closed {
        Closed(Arc::downgrade(&self.0))
    }

    /// Stops cleanly (SIGTERM): no new links or streams, the store's commit in progress
    /// finished and no other begun, every machine's link closed (each sends again what
    /// wasn't acknowledged once it is back), and the journal's events (their `Offline`
    /// too) written, 1 s at most. The caller then stops its HTTP server. Within
    /// 3 s (two settles of 1.5 s at most; the binary's stop waits 4 s): the router's
    /// forward of the QUIC port is given back meanwhile, in 1 s at most (idn-link.md §L.4.4), so it
    /// never cuts the links' close or the store settling short.
    pub async fn shutdown(&self) {
        self.0.life.stopping.store(true, Ordering::Relaxed);
        // The port mapping's keeper woken, to see the stop, and the held commands' waits.
        self.0.portmap_now.notify_one();
        self.0.commands_let_go.notify_waiters();
        let settle = async {
            // The stream told to end.
            if let Some(tx) = self.0.sidecar.stream.lock_ok().take() {
                let _ = tx.send(());
            }
            // A commit in progress finishes (the lock is held while one runs); from now on
            // the store refuses batches (`refuse_store_while_stopping`), and only what was
            // stored was acknowledged.
            self.store_settled().await;
            let links: Vec<Link> = self
                .0
                .online
                .lock_ok()
                .values()
                .map(|(l, _, _)| l.clone())
                .collect();
            for l in &links {
                l.close("the Site Manager is stopping");
            }
            // And once more after the links closed: a batch read off a link meanwhile is
            // answered (refused) before the caller goes on to close the database.
            self.store_settled().await;
            links.len()
        };
        let ((), closed) = tokio::join!(self.release_port_mapping(STOP_UNMAP_WITHIN), settle);
        // The closed links' `Offline` and every event still queued written to the journal
        // before its task ends: the application's stream resumes from it.
        self.journal_drained(JOURNAL_DRAIN_WITHIN).await;
        // The audit's lines waiting committed and its writer closed (off the runtime's
        // workers): a line written from now on goes to the folder's file, not lost when
        // the program ends.
        let me = self.clone();
        let _ = tokio::task::spawn_blocking(move || me.audit_close()).await;
        // Its tasks for its life ended and the QUIC endpoint closed: nothing holds it
        // but its callers (a tenant removed lets go of its UDP port and its database).
        self.end_tasks();
        // The store it opened for its folder no longer registered (one it was given is
        // its host's, let go by the host): a stop cut short lets it go as the Site
        // Manager itself is dropped.
        drop(self.0.store_kept.lock_ok().take());
        idn_open_protocol::log::log(&format!(
            "site manager: stopping; {closed} machine links closed"
        ));
    }

    /// Waits (`within` at most) until every machine link has ended (its `Offline` said)
    /// and the journal's task has written every event queued for it.
    async fn journal_drained(&self, within: Duration) {
        let life = &self.0.life;
        let until = tokio::time::Instant::now() + within;
        while life.links_running.load(Ordering::Relaxed) > 0
            || life.journal_queued.load(Ordering::Relaxed) > 0
        {
            if tokio::time::Instant::now() >= until {
                idn_open_protocol::log::log(
                    "site manager: stopping; the journal's last events not all written in time",
                );
                return;
            }
            tokio::time::sleep(JOURNAL_DRAIN_EVERY).await;
        }
    }

    /// Waits (`SETTLE_WITHIN` at most) until no store commit runs.
    async fn store_settled(&self) {
        let me = self.clone();
        let _ = tokio::time::timeout(
            SETTLE_WITHIN,
            tokio::task::spawn_blocking(move || drop(me.0.store_committing.lock_ok())),
        )
        .await;
    }

    /// What `GET /api/health` answers.
    pub fn health(&self) -> serde_json::Value {
        // The machines as `GET /api/machines` lists them (every way connected), revoked
        // ones left out.
        let a = self.authority();
        let list = crate::status::machine_list(
            &a.devices(),
            &a.node_reports(),
            &self.link_sides(),
            // (Counted only: their tags aren't read.)
            &Default::default(),
            &serde_json::Value::Null,
        );
        let machines: Vec<_> = list.iter().filter(|m| !m.revoked).collect();
        let online = machines.iter().filter(|m| m.online).count();
        let waiting = self.inbox_waiting().ok();
        let health = Health {
            ok: !self.stopping(),
            version: env!("CARGO_PKG_VERSION"),
            sidecar: self.sidecar().is_some(),
            stopping: self.stopping(),
            revocations_first: self.revocations_first(),
            revocations_applied: self.revocations_applied(),
            machines: machines.len(),
            online,
            inbox_waiting: waiting,
            stream_connected: self
                .0
                .sidecar
                .stream
                .lock_ok()
                .as_ref()
                .is_some_and(|tx| !tx.is_closed()),
        };
        serde_json::to_value(health).unwrap_or_default()
    }

    /// Items in the inbox not yet acknowledged.
    fn inbox_waiting(&self) -> io::Result<u64> {
        self.0.store.read(|r| r.len(INBOX))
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

    /// Events queued for the journal as a stop begins (the closed links' `Offline`) are
    /// written before its task ends (the task was ended with them queued).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_writes_the_journals_queue_first() {
        let d = idn_common::testing::TempDir::new("idn-sm-stop-journal");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            quic: None,
            mqtt: None,
            stun: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();
        let from = sm.journal_last().unwrap();
        let fps: Vec<String> = (0..20u32).map(|i| format!("{i:064x}")).collect();
        for fp in &fps {
            sm.emit(Event::Offline(fp.clone()));
        }
        sm.shutdown().await;
        let written = sm.journal_after(from, 100).unwrap();
        let offline: Vec<&str> = written
            .iter()
            .filter(|e| e["event"] == "offline")
            .filter_map(|e| e["fingerprint"].as_str())
            .collect();
        assert_eq!(offline, fps, "every one written, in order");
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
            crate::users::remember_site_password(&store, &d);
        }
        crate::set_password(&d, "second-password").unwrap();
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            quic: None,
            mqtt: None,
            stun: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();
        let nb = token::not_before(&sm.0.authority.options(), "", crate::users::ADMIN);
        assert!(nb.is_some(), "withdrawn at the start");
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
            quic: None,
            mqtt: None,
            stun: Vec::new(),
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
            quic: None,
            mqtt: None,
            stun: Vec::new(),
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

/// What `GET /api/health` answers (the napi binding's `Health`, held to its index.d.ts
/// by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct Health {
    pub ok: bool,
    pub version: &'static str,
    pub sidecar: bool,
    pub stopping: bool,
    pub revocations_first: bool,
    pub revocations_applied: bool,
    pub machines: usize,
    pub online: usize,
    pub inbox_waiting: Option<u64>,
    pub stream_connected: bool,
}
