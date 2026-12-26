//! The Site Manager as an application's own endpoint, in a container beside it
//! (spec/extensions/idn-site-manager-sidecar.md): the inbox handed to the API's event
//! stream instead of the MQTT broker, consistent snapshots of the state folder, the
//! application's revocations applied before any machine links, machines recovered after a
//! restore, and a clean stop.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

mod app_data;
mod events;
mod latest;
mod notices;
mod pump;
#[cfg(test)]
pub(crate) use pump::Hello;
mod recover;
mod revocations;
mod snapshot;

#[cfg(test)]
pub(crate) use app_data::{DataNotice, SessionNotice};
pub use pump::{DEFAULT_WINDOW, EventPump, MAX_WINDOW, PumpHandle, blocking};

pub(crate) use snapshot::MOVED_STORE;
pub use snapshot::{
    SnapshotOptions, backup_copy, move_redb_into, put_snapshot, renew_after_restore,
    renew_after_restore_store, restore_snapshot,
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

/// The most a health waits for what it reads in the database: past it the last one read is
/// given.
const HEALTH_WAITS: Duration = Duration::from_millis(500);

/// What a machine is answered while the list of revoked fingerprints can't be read.
const REVOKED_UNREAD: &str = "the Site Manager can't read its revoked list; try again";

/// The most a stop waits for a store commit to finish, each of its two times.
const SETTLE_WITHIN: Duration = Duration::from_millis(1500);
/// The most a stop waits to give back the router's forward (beside the settling).
const STOP_UNMAP_WITHIN: Duration = Duration::from_secs(1);
/// How long a stop waits for Voice to end.
const STOP_VOICE_WITHIN: Duration = Duration::from_secs(2);
/// The most a stop waits for one answer of a Postgres database: less than Voice has, so
/// that what Voice couldn't write is in its folder by then.
const STOP_STORE_ANSWER: Duration = Duration::from_secs(1);
/// The most a stop waits for the closed links' `Offline` events and the journal's queue
/// to be written (they were dropped), and how often it looks.
const JOURNAL_DRAIN_WITHIN: Duration = Duration::from_secs(1);
const JOURNAL_DRAIN_EVERY: Duration = Duration::from_millis(10);
/// By when, from a stop's beginning, the state folder's last changes are in the store (on
/// Postgres): inside the 4 s its callers give the whole stop, so what wasn't sent is said
/// before they cut it. The steps before wait no longer than this either.
const STOP_FILES_BY: Duration = Duration::from_millis(3500);
/// How long after that the last sync's own word is waited for (it ends by itself at the
/// file it is at; not when the database doesn't answer).
const STOP_FILES_WORD: Duration = Duration::from_millis(200);

/// How the Site Manager runs as an application's endpoint ([`Config::endpoint`]).
#[derive(Debug, Clone)]
pub struct SidecarOptions {
    /// Machine links wait after each start until the application has applied its
    /// revocations once (`POST /api/revocations/apply`); joins with a token don't wait.
    pub revocations_first: bool,
    /// Whether IDN Voice is served too (`/voice` and its ports; off: the API, `/healthz`
    /// and `/idn/link` only).
    pub voice: bool,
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
    databases: Arc<Mutex<Vec<idn_store::Probe>>>,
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

/// Tells when a Site Manager has closed: every handle to it dropped, and every database
/// it opened in its folder (its store, its broker's, Voice's) closed to the end, so a
/// start on the same folder right after opens them and has nothing to repair
/// ([`SiteManager::closed_probe`]).
pub struct Closed {
    sm: std::sync::Weak<Shared>,
    databases: Arc<Mutex<Vec<idn_store::Probe>>>,
}

impl Closed {
    /// Whether the Site Manager and its databases are closed.
    pub fn is_closed(&self) -> bool {
        self.sm.strong_count() == 0 && self.databases.lock_ok().iter().all(|p| p.is_closed())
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
    fn own_voice(&self) -> Option<idn_voice::Voice> {
        self.0
            .voice
            .lock_ok()
            .as_ref()
            .and_then(crate::voice::Kept::voice)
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

    /// One of Voice's publications (its topic under `idn/site/voice/` and the body it
    /// publishes there) to the event stream as a live notice, `{"msg": "voice", "type",
    /// "body"}` ([`VoiceNotice`]): `presence` → `voice.presence`, `messages/…` →
    /// `voice.message`, an `events` one → `voice.` and its `event`. Not journaled and
    /// never sent again: a stream connected later gets none. Never waits (a reader that
    /// falls behind loses the oldest, counted; an SOS's have room of their own).
    pub(crate) fn voice_notice(&self, topic: &str, body: &serde_json::Value) {
        let Some(kind) = voice_notice_type(topic, body) else {
            return;
        };
        // (No stream connected: nobody to tell.)
        self.live_notice(kind, body.clone());
    }

    /// A notice of type `kind` to the streams connected now, and nowhere else: never the
    /// journal (only [`journal`](Self::journal) writes that, and only its events are sent
    /// again). `false`: no stream is connected.
    fn live_notice(&self, kind: String, body: serde_json::Value) -> bool {
        let v = serde_json::to_value(VoiceNotice {
            msg: "voice",
            kind: kind.clone(),
            body,
        })
        .unwrap_or_default();
        self.0.sidecar.voice.send(&kind, v)
    }

    /// A stream's own reader of Voice's notices, from now on.
    pub(crate) fn voice_notices(&self) -> notices::Reader {
        self.0.sidecar.voice.reader()
    }

    /// `n` of Voice's notices a slow stream reader lost.
    pub(crate) fn voice_notices_lost(&self, n: u64) {
        self.0.sidecar.voice_dropped.fetch_add(n, Ordering::Relaxed);
        self.log(&format!(
            "site manager: event stream: {n} of Voice's notices dropped (the reader is behind)"
        ));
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

    /// Called by the store holding its commit lock, before it commits: while stopping,
    /// every batch waiting is answered with an error and nothing more is committed (the
    /// machine sends them again once it is back; nothing it had acknowledged is lost).
    /// `true`: refused, the caller's own batch with them.
    pub(crate) fn refuse_store_while_stopping(&self) -> bool {
        if !self.stopping() {
            return false;
        }
        for (_, _, tx) in std::mem::take(&mut *self.0.store_waiting.lock_ok()) {
            let _ = tx.send(Err(idn_common::code::Code::NotRunning
                .io("the Site Manager is stopping; send it again once it is back")));
        }
        true
    }

    /// What tells the caller when this Site Manager (its database) has closed.
    pub fn closed_probe(&self) -> Closed {
        Closed {
            sm: Arc::downgrade(&self.0),
            databases: self.0.sidecar.databases.clone(),
        }
    }

    /// A database this Site Manager opened, watched by its [`Closed`]: a stop is closed
    /// only once that database is too.
    pub(crate) fn watch_database(&self, p: idn_store::Probe) {
        self.0.sidecar.databases.lock_ok().push(p);
    }

    /// Stops cleanly (SIGTERM): no new links or streams, the store's commit in progress
    /// finished and no other begun, every machine's link closed (each sends again what
    /// wasn't acknowledged once it is back), and the journal's events (their `Offline`
    /// too) written, 1 s at most. Then, with everything that writes files finished (Voice's
    /// recordings), what changed in the state folder is sent to the store it opened a last
    /// time (on Postgres). The caller then stops its HTTP server. Within 4 s (two settles of
    /// 1.5 s at most, the rest until 3.5 s from the beginning): the router's
    /// forward of the QUIC port is given back meanwhile, in 1 s at most (idn-link.md §L.4.4), so it
    /// never cuts the links' close or the store settling short.
    ///
    /// Whether the store has the folder's files as they are now: `false` (said in the log)
    /// when they couldn't be sent, or not in that time. `true` where the folder is the store
    /// (redb) or the store is the host's, which sends them itself.
    pub async fn shutdown(&self) -> bool {
        let files_by = std::time::Instant::now() + STOP_FILES_BY;
        let left = || files_by.saturating_duration_since(std::time::Instant::now());
        self.0.life.stopping.store(true, Ordering::Relaxed);
        // The databases it opened itself close by then (a host's own aren't its to close).
        if self.0.store_kept.lock_ok().is_some() {
            self.0.store.closing(files_by, STOP_STORE_ANSWER);
            self.broker().store_closing(files_by, STOP_STORE_ANSWER);
        }
        // The port mapping's keeper woken, to see the stop (a door of its own: a shared
        // door's is the process's), and the held commands' waits.
        if let Some(p) = self.own_port() {
            p.stop();
        }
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
        // Voice stopped with the rest, so its store is let go before this returns: ended
        // on a thread of its own (its runtime can't end on one of this runtime's).
        let voice = self.0.voice.lock_ok().take();
        let mut voice_ended = true;
        if voice.is_none() {
            // (Nobody waits for an answer any more, without Voice either.)
            self.data_forget();
        }
        if let Some(v) = voice {
            self.set_voice_found(None);
            v.data_off();
            self.data_forget();
            if let Some(s) = crate::files::voice_store_of(&self.0.cfg.data_dir.join("voice")) {
                s.closing(files_by, STOP_STORE_ANSWER);
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                drop(v);
                let _ = tx.send(());
            });
            voice_ended = tokio::time::timeout(STOP_VOICE_WITHIN.min(left()), rx)
                .await
                .is_ok();
        }
        // The closed links' `Offline` and every event still queued written to the journal
        // before its task ends: the application's stream resumes from it.
        self.journal_drained(JOURNAL_DRAIN_WITHIN.min(left())).await;
        // The audit's lines waiting committed and its writer closed (off the runtime's
        // workers): a line written from now on goes to the folder's file, not lost when
        // the program ends.
        let me = self.clone();
        let _ = tokio::time::timeout(
            left(),
            tokio::task::spawn_blocking(move || me.audit_close()),
        )
        .await;
        // Its tasks for its life ended and the QUIC endpoint closed: nothing holds it
        // but its callers (a tenant removed lets go of its UDP port and its database).
        self.end_tasks();
        let files_sent = self.files_sent_last(files_by, voice_ended).await;
        // The store it opened for its folder no longer registered (one it was given is
        // its host's, let go by the host): a stop cut short lets it go as the Site
        // Manager itself is dropped.
        drop(self.0.store_kept.lock_ok().take());
        self.log(&format!(
            "site manager: stopping; {closed} machine links closed"
        ));
        files_sent
    }

    /// The last of what changed in the state folder sent to the store by `until`, when this
    /// Site Manager opened it and it keeps the folder's files; whether all of it was, and
    /// said once when not. On a thread of its own: a database that doesn't answer holds up
    /// that thread (and the store with it), not the stop.
    async fn files_sent_last(&self, until: std::time::Instant, voice_ended: bool) -> bool {
        // (Not registered any more: stopped before.)
        if !self.0.store.is_postgres() || self.0.store_kept.lock_ok().is_none() {
            return true;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (dir, store) = (self.0.cfg.data_dir.clone(), self.0.store.clone());
        let started = std::thread::Builder::new()
            .name("idn-sm-files".into())
            .spawn(move || {
                let sent = store.files_sync_last(&dir, until);
                // (Let go before the word is given: the stop goes on to close it.)
                drop(store);
                let _ = tx.send(sent);
            });
        let word = until.saturating_duration_since(std::time::Instant::now()) + STOP_FILES_WORD;
        let sent = match started {
            Err(e) => Err(e),
            Ok(_) => match tokio::time::timeout(word, rx).await {
                Ok(Ok(sent)) => sent,
                Ok(Err(_)) => Err(idn_common::err::other("the sync ended without a word")),
                Err(_) => Err(idn_common::err::other(
                    "the database hasn't answered in time",
                )),
            },
        };
        match sent {
            Ok(_) if voice_ended => true,
            Ok(_) => {
                self.log(
                    "site manager: stopping: Voice hadn't ended when the state folder's last \
                     changes were sent to the store: its last recordings may be missing there",
                );
                false
            }
            Err(e) => {
                self.log(&crate::files::not_sent(&e));
                false
            }
        }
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
                self.log(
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

    /// What `GET /api/health` answers. Never held up by a database: what isn't read within
    /// [`HEALTH_WAITS`] is given as it was last read, with `store` saying since when the
    /// database gives no answer. (A check with a limit of a few seconds took the program for
    /// dead while only its database was away.)
    pub fn health(&self) -> serde_json::Value {
        if !self.0.store.is_postgres() {
            return serde_json::to_value(self.health_now()).unwrap_or_default();
        }
        let (me, rt) = (self.clone(), tokio::runtime::Handle::try_current().ok());
        let read = move || {
            let _in = rt.as_ref().map(|h| h.enter());
            let v = serde_json::to_value(me.health_now()).unwrap_or_default();
            // (Perhaps the last one of it: let go of inside the runtime.)
            drop(me);
            v
        };
        match self.0.sidecar.health.get(HEALTH_WAITS, read) {
            latest::Answer::Now(v) => v,
            latest::Answer::Before(last) => self.health_before(last),
        }
    }

    /// [`health`](Self::health) for a task: on a thread of its own, never behind the calls
    /// that wait for the database on the runtime's threads for blocking work.
    pub(crate) async fn health_soon(&self) -> io::Result<serde_json::Value> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let (me, rt) = (self.clone(), tokio::runtime::Handle::current());
        std::thread::Builder::new()
            .name("idn-sm-health".into())
            .spawn(move || {
                let _in = rt.enter();
                let v = me.health();
                drop(me);
                let _ = tx.send(v);
            })?;
        rx.await.map_err(io::Error::other)
    }

    /// The health `last` read, with what is known now without the database; none was read
    /// yet: that alone, no machine counted.
    fn health_before(&self, last: Option<serde_json::Value>) -> serde_json::Value {
        let mut v = last.unwrap_or_else(|| {
            let none = Health {
                ok: true,
                version: env!("CARGO_PKG_VERSION"),
                sidecar: self.sidecar().is_some(),
                stopping: false,
                store: self.store_health(),
                revocations_first: self.revocations_first(),
                revocations_applied: false,
                machines: 0,
                online: 0,
                inbox_waiting: None,
                inbox_oldest_age_ms: None,
                inbox_by_machine: Vec::new(),
                stream_connected: self.stream_connected(),
                voice_notices_dropped: 0,
                voice_recordings: None,
                voice: None,
                voice_error: None,
                voice_retry_at_ms: None,
                door: None,
                refused: self.refused_health(),
            };
            serde_json::to_value(none).unwrap_or_default()
        });
        v["ok"] = (!self.stopping()).into();
        v["stopping"] = self.stopping().into();
        v["store"] = serde_json::to_value(self.store_health()).unwrap_or_default();
        v["revocations_applied"] = self.revocations_applied().into();
        v["stream_connected"] = self.stream_connected().into();
        v["voice_error"] = self.voice_trouble().into();
        v["voice_retry_at_ms"] = self.voice_retry_at_ms().into();
        v["voice_notices_dropped"] = self.0.sidecar.voice_dropped.load(Ordering::Relaxed).into();
        v
    }

    /// How the store does, as it knows without asking.
    fn store_health(&self) -> StoreHealth {
        // (Its broker's store too, a database of its own: what waits for a machine or a
        // client is kept there.)
        let others = self.0.sidecar.databases.lock_ok();
        let behind = self.0.store.files_behind();
        StoreHealth {
            failing_since_ms: others
                .iter()
                .filter_map(|p| p.failing_since_ms())
                .chain(self.0.store.failing_since_ms())
                .min(),
            files_behind_since_ms: behind.map(|b| b.since_ms),
            files_behind: behind.map_or(0, |b| b.files),
        }
    }

    /// Whether the event stream is connected now.
    fn stream_connected(&self) -> bool {
        self.0
            .sidecar
            .stream
            .lock_ok()
            .as_ref()
            .is_some_and(|tx| !tx.is_closed())
    }

    /// The health, read now.
    fn health_now(&self) -> Health {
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
        let depth = self.inbox_depth(wire::now_ms());
        if let Err(e) = &depth {
            self.log(&format!("site manager: health: the inbox: {e}"));
        }
        let depth = depth.ok();
        Health {
            ok: !self.stopping(),
            version: env!("CARGO_PKG_VERSION"),
            sidecar: self.sidecar().is_some(),
            stopping: self.stopping(),
            store: self.store_health(),
            revocations_first: self.revocations_first(),
            revocations_applied: self.revocations_applied(),
            machines: machines.len(),
            online,
            inbox_waiting: depth.as_ref().map(|d| d.waiting),
            inbox_oldest_age_ms: depth.as_ref().and_then(|d| d.oldest_age_ms),
            inbox_by_machine: depth.map(|d| d.machines).unwrap_or_default(),
            stream_connected: self.stream_connected(),
            voice_notices_dropped: self.0.sidecar.voice_dropped.load(Ordering::Relaxed),
            voice_recordings: self.voice_found().and_then(|f| f.recordings()).map(|s| {
                let location = self.voice_recordings().store.location();
                VoiceRecordingsHealth {
                    store: s.store.to_owned(),
                    location: location.map(str::to_owned),
                    state: location.map(|id| {
                        let h = idn_storage::Storage::at(self.data_dir()).health(id);
                        h.state.as_str().to_owned()
                    }),
                    waiting: s.waiting,
                    waiting_bytes: s.waiting_bytes,
                    last_error: s.last_error,
                    uploaded: s.uploaded,
                    delete_failed: s.delete_failed,
                    delete_waiting: s.delete_waiting,
                }
            }),
            voice: self.voice_found().and_then(|f| f.health()),
            voice_error: self.voice_trouble(),
            voice_retry_at_ms: self.voice_retry_at_ms(),
            door: self.door_health(),
            refused: self.refused_health(),
        }
    }

    fn refused_health(&self) -> RefusedHealth {
        RefusedHealth {
            joins: self.0.joins.refused(),
            mqtt: self.0.broker.refused(),
            http: crate::link::http::http_refused() + self.0.upgraded.refused(),
        }
    }

    /// The inbox's depth at `now_ms`, in one read: items not yet acknowledged, the age of
    /// the oldest, and the same for each machine with items waiting (the oldest first).
    pub(crate) fn inbox_depth(&self, now_ms: i64) -> io::Result<InboxDepth> {
        let age = |rec: &[u8]| {
            rec.get(64..72)
                .and_then(|b| <[u8; 8]>::try_from(b).ok())
                .map(|b| now_ms.saturating_sub(i64::from_le_bytes(b)).max(0))
        };
        let mut d = self.0.store.read(|r| {
            let waiting = r.len(INBOX)?;
            let oldest_age_ms = r.first(INBOX)?.and_then(|(_, rec)| age(rec.as_slice()));
            // Each machine's count, kept with the inbox (`inbox_items/<fp>`).
            let mut counted: Vec<(String, u64)> = Vec::new();
            r.scan(COUNTS, "inbox_items/".."inbox_items0", false, |k, n| {
                if let Some(fp) = k.strip_prefix("inbox_items/")
                    && n > 0
                {
                    counted.push((fp.to_owned(), n));
                }
                Ok(true)
            })?;
            let mut machines = Vec::with_capacity(counted.len());
            for (fp, n) in counted {
                let bytes = r
                    .get(COUNTS, format!("inbox_bytes/{fp}").as_str())?
                    .unwrap_or(0);
                let (lo, hi) = (inbox_by_key(&fp, 0), inbox_by_key(&fp, u64::MAX));
                let first = r.range(INBOX_BY, lo.as_slice()..=hi.as_slice(), 1)?;
                let oldest = match first.first() {
                    Some((k, _)) => match k
                        .get(k.len().saturating_sub(8)..)
                        .and_then(|b| <[u8; 8]>::try_from(b).ok())
                    {
                        Some(seq) => r
                            .get(INBOX, &u64::from_be_bytes(seq))?
                            .and_then(|rec| age(rec.as_slice())),
                        None => None,
                    },
                    None => None,
                };
                let name = r
                    .get(MACHINES, fp.as_str())?
                    .and_then(|b| serde_json::from_slice::<Machine>(&b).ok())
                    .map(|m| m.name);
                machines.push(InboxMachine {
                    fingerprint: fp,
                    name,
                    waiting: n,
                    bytes,
                    oldest_age_ms: oldest,
                });
            }
            Ok(InboxDepth {
                waiting,
                oldest_age_ms,
                machines,
            })
        })?;
        d.machines
            .sort_by_key(|m| std::cmp::Reverse(m.oldest_age_ms));
        Ok(d)
    }
}

/// The inbox's depth ([`SiteManager::inbox_depth`]).
pub(crate) struct InboxDepth {
    pub waiting: u64,
    /// The oldest item's age (ms); `None`: none waiting.
    pub oldest_age_ms: Option<i64>,
    pub machines: Vec<InboxMachine>,
}

/// One machine's items waiting in the inbox, as `GET /api/health` lists them.
#[derive(Debug, Clone, PartialEq, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct InboxMachine {
    pub fingerprint: String,
    /// Its name on the link; `None` without a record.
    pub name: Option<String>,
    /// Items not yet acknowledged.
    pub waiting: u64,
    /// Their size in the inbox, in bytes.
    pub bytes: u64,
    /// The age of its oldest (ms).
    pub oldest_age_ms: Option<i64>,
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
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let from = sm.journal_last().unwrap();
        let fps: Vec<String> = (0..20u32).map(|i| format!("{i:064x}")).collect();
        // (An `offline` is told only of a machine that was `online`.)
        for fp in &fps {
            sm.emit(Event::Online(fp.clone()));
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
    async fn on_postgres(dir: &std::path::Path) -> Option<(SiteManager, idn_store::PgConfig)> {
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

    /// A file finished just before the stop is whole in the store after it: a start on an
    /// empty folder has it, though no sync came between.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_finished_just_before_the_stop_is_in_the_store() {
        let d = idn_common::testing::TempDir::new("idn-sm-stop-files");
        let Some((sm, cfg)) = on_postgres(d.path()).await else {
            return;
        };
        let file = d.join("voice/rec/1.vfr");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"half").unwrap();
        // (A sync that caught it half written.)
        sm.files_changed();
        std::fs::write(&file, b"half and half, whole").unwrap();
        assert!(sm.shutdown().await);
        let probe = sm.closed_probe();
        drop(sm);
        tokio::task::spawn_blocking(move || {
            idn_common::testing::wait_for("the store closed", Duration::from_secs(10), || {
                probe.is_closed()
            });
            let s = idn_store::Store::open_postgres(&cfg).unwrap();
            let empty = idn_common::testing::TempDir::new("idn-sm-stop-files-new");
            s.files_start(empty.path()).unwrap();
            let got = std::fs::read(empty.join("voice/rec/1.vfr")).unwrap();
            let _ = s.drop_schema();
            assert_eq!(got, b"half and half, whole");
        })
        .await
        .unwrap();
    }

    /// The store gone at the stop, or taking nothing: the stop says the files weren't sent,
    /// within its time.
    #[cfg(feature = "postgres")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_stop_with_the_store_gone_or_stuck_says_so_in_time() {
        let most = Duration::from_secs(4);
        let d = idn_common::testing::TempDir::new("idn-sm-stop-gone");
        let Some((sm, _)) = on_postgres(d.path()).await else {
            return;
        };
        sm.0.store.drop_schema().unwrap();
        let sent = tokio::time::timeout(most, sm.shutdown()).await;
        assert_eq!(sent.ok(), Some(false), "gone");
        drop(sm);

        let d = idn_common::testing::TempDir::new("idn-sm-stop-stuck");
        let (sm, _) = on_postgres(d.path()).await.unwrap();
        // Its one writer held by a write that doesn't end.
        let store = sm.0.store.clone();
        let (held, is_held) = std::sync::mpsc::channel::<()>();
        let (go, gone) = std::sync::mpsc::channel::<()>();
        let holding = std::thread::spawn(move || {
            // (Given up as the store closes: its answer comes too late.)
            let _ = store.write(|_| {
                held.send(()).unwrap();
                let _ = gone.recv();
                Ok(())
            });
            let _ = store.drop_schema();
        });
        is_held.recv().unwrap();
        let sent = tokio::time::timeout(most, sm.shutdown()).await;
        go.send(()).unwrap();
        tokio::task::spawn_blocking(move || holding.join().unwrap())
            .await
            .unwrap();
        assert_eq!(sent.ok(), Some(false), "stuck");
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

    /// The health's inbox depth: items waiting and the oldest's age, for the whole inbox
    /// and for each machine, the machine whose oldest is oldest first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn health_tells_the_inbox_depth_by_machine() {
        let d = idn_common::testing::TempDir::new("idn-sm-inbox-depth");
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
        let empty = sm.inbox_depth(10_000).unwrap();
        assert_eq!((empty.waiting, empty.oldest_age_ms), (0, None));
        assert!(empty.machines.is_empty());
        let (a, b) = ("aa".repeat(32), "bb".repeat(32));
        // (seq, machine, arrived at ms)
        let items = [(1u64, &a, 4_000i64), (2, &b, 1_000), (3, &a, 6_000)];
        sm.0.store
            .write(|w| {
                for (seq, fp, at) in items {
                    let mut rec = fp.as_bytes().to_vec();
                    rec.extend_from_slice(&at.to_le_bytes());
                    rec.extend_from_slice(b"item");
                    w.insert(INBOX, &seq, rec.as_slice())?;
                    inbox_by_put(w, seq, &rec)?;
                }
                Ok(())
            })
            .unwrap();
        let depth = sm.inbox_depth(10_000).unwrap();
        assert_eq!(depth.waiting, 3);
        // Item 1 is first in the inbox; item 2 arrived earlier but came in second.
        assert_eq!(depth.oldest_age_ms, Some(6_000));
        let by: Vec<(&str, u64, Option<i64>)> = depth
            .machines
            .iter()
            .map(|m| (m.fingerprint.as_str(), m.waiting, m.oldest_age_ms))
            .collect();
        assert_eq!(
            by,
            vec![(b.as_str(), 1, Some(9_000)), (a.as_str(), 2, Some(6_000))]
        );
        assert!(
            depth
                .machines
                .iter()
                .all(|m| m.bytes > 0 && m.name.is_none())
        );
        let h = sm.health();
        assert_eq!(h["inbox_waiting"], 3);
        assert!(h["inbox_oldest_age_ms"].as_i64().is_some());
        assert_eq!(h["inbox_by_machine"].as_array().map(Vec::len), Some(2));
        assert!(h["store"]["failing_since_ms"].is_null());
        assert_eq!(sm.health_soon().await.unwrap()["inbox_waiting"], 3);
        // Not read in time: the last one read, with what is known without the database.
        let mut last = h.clone();
        last["ok"] = false.into();
        last["store"] = serde_json::Value::Null;
        assert_eq!(sm.health_before(Some(last)), h);
        // None read yet: every field is there all the same.
        let none = sm.health_before(None);
        let fields = |v: &serde_json::Value| -> Vec<String> {
            v.as_object().unwrap().keys().cloned().collect()
        };
        assert_eq!(fields(&none), fields(&h));
        assert_eq!(none["ok"], true);
        assert!(none["inbox_waiting"].is_null());
        sm.shutdown().await;
    }

    /// Voice's publications reach a stream as live notices, in order, from its start
    /// (nothing from before), each its `type` and the body as published; a reader behind
    /// by more than the room loses the oldest, counted in the health.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn voice_notices_reach_the_stream_and_a_slow_reader_loses_the_oldest() {
        use serde_json::json;
        let d = idn_common::testing::TempDir::new("idn-sm-voice-notices");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            inbox: InboxLimits {
                voice_notices: 16,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let voice = |due: Vec<serde_json::Value>| -> Vec<serde_json::Value> {
            due.into_iter().filter(|m| m["msg"] == "voice").collect()
        };
        // Before any stream: nobody's, and never sent later.
        sm.voice_notice("events", &json!({"event": "sos", "id": 1}));
        let (_, mut pump) = sm.event_pump(None, None, None).await.unwrap();
        assert!(voice(pump.due().await.unwrap().0).is_empty());
        let sos = json!({"event": "sos", "id": 2, "handset": {"id": "h1", "name": "Truck 12"},
            "position": {"lat": 53.3498, "lon": -6.2603}, "text": "slid off the road"});
        let presence = json!({"users": ["ann"], "handsets": [], "time_ms": 5});
        let message = json!({"seq": 3, "conv": "c:1", "from": "ann", "text": "hi", "time_ms": 6});
        sm.voice_notice("events", &sos);
        sm.voice_notice("presence", &presence);
        sm.voice_notice("messages/Crew", &message);
        // (Not a topic Voice publishes: no notice.)
        sm.voice_notice("elsewhere", &json!({}));
        tokio::time::timeout(Duration::from_secs(10), pump.changed())
            .await
            .expect("woken by a notice");
        assert_eq!(
            voice(pump.due().await.unwrap().0),
            [
                json!({"msg": "voice", "type": "voice.sos", "body": sos}),
                json!({"msg": "voice", "type": "voice.presence", "body": presence}),
                json!({"msg": "voice", "type": "voice.message", "body": message}),
            ]
        );
        assert_eq!(sm.health()["voice_notices_dropped"], 0);
        // 20 while the reader reads nothing: the oldest 4 lost, the newest 16 sent.
        for i in 0..20 {
            sm.voice_notice("events", &json!({"event": "talk_start", "time_ms": i}));
        }
        let got = voice(pump.due().await.unwrap().0);
        let times: Vec<i64> = got
            .iter()
            .map(|m| m["body"]["time_ms"].as_i64().unwrap())
            .collect();
        assert_eq!(times, (4..20).collect::<Vec<_>>());
        assert!(got.iter().all(|m| m["type"] == "voice.talk_start"));
        assert_eq!(sm.health()["voice_notices_dropped"], 4);
        // An SOS and its acknowledgement among more talk than there is room for: only talk
        // is lost, and what is left comes in the order it was sent.
        let talk = |n: i64| {
            for i in 0..n {
                sm.voice_notice("events", &json!({"event": "talk_end", "time_ms": i}));
            }
        };
        sm.voice_notice("events", &json!({"event": "sos", "id": 3}));
        talk(20);
        sm.voice_notice("events", &json!({"event": "sos_ack", "id": 3}));
        talk(5);
        let got = voice(pump.due().await.unwrap().0);
        let types: Vec<&str> = got.iter().map(|m| m["type"].as_str().unwrap()).collect();
        let mut sent = vec!["voice.sos"];
        sent.extend(["voice.talk_end"; 11]);
        sent.push("voice.sos_ack");
        sent.extend(["voice.talk_end"; 5]);
        assert_eq!(types, sent);
        assert_eq!(sm.health()["voice_notices_dropped"], 13);
        sm.shutdown().await;
    }

    /// What is wrong with Voice is a problem each, without the store's own error (it may
    /// name the database); recordings cut short are only counted.
    #[test]
    fn voices_health_names_what_is_wrong_without_the_stores_error() {
        use idn_voice::{hub::SetAside, store::WriteStatus};
        let of = |w: &WriteStatus, unread, aside, cut, disk, guests: &[serde_json::Value]| {
            let on = crate::VoiceFeatures {
                voice: true,
                messaging: false,
                data: true,
            };
            serde_json::to_value(VoiceHealth::of(on, w, unread, aside, cut, disk, guests)).unwrap()
        };
        let well = of(
            &WriteStatus::default(),
            false,
            SetAside::default(),
            3,
            None,
            &[],
        );
        assert_eq!(
            well["features"],
            serde_json::json!({"voice": true, "messaging": false, "data": true})
        );
        assert_eq!(well["problems"], serde_json::json!([]));
        assert_eq!(well["recordings_cut_short"], 3);
        assert!(well["store"]["failing_since_ms"].is_null());
        let writes = WriteStatus {
            waiting: 7,
            failing_since_ms: Some(1_000),
            last_error: Some("postgres://idn:hunter2@db.example.com/idn refused".into()),
            lost: 2,
        };
        let aside = SetAside {
            files: 4,
            bytes: 900,
            moved: 1,
        };
        let disk = idn_voice::record::DiskLow {
            level: "warning",
            path: "/data/voice/rec".into(),
            free: 4_040_000_000,
        };
        let guests = [
            serde_json::json!({"limit": "guest_record_all_min", "since_ms": 5}),
            serde_json::json!({"limit": "guest_record_channel_min", "since_ms": 4}),
        ];
        let v = of(&writes, true, aside, 0, Some(disk), &guests);
        let problems: Vec<(&str, &str)> = v["problems"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["problem"].as_str().unwrap(), p["level"].as_str().unwrap()))
            .collect();
        assert_eq!(
            problems,
            [
                ("voice_store_failing", "error"),
                ("voice_entries_lost", "error"),
                ("voice_settings_unread", "warning"),
                ("voice_files_set_aside", "warning"),
                ("voice_guests_unrecorded", "warning"),
                ("disk_low", "warning"),
            ]
        );
        assert_eq!(
            v["store"],
            serde_json::json!({"waiting": 7, "failing_since_ms": 1_000, "lost": 2})
        );
        assert_eq!(
            v["set_aside"],
            serde_json::json!({"files": 4, "bytes": 900, "moved": 1})
        );
        assert_eq!(v["settings_unread"], true);
        assert_eq!(
            v["problems"][5],
            serde_json::json!({"problem": "disk_low", "level": "warning",
                "text": "the recordings' disk is almost full (4.0 GB left)",
                "path": "/data/voice/rec", "free_gb": 4.0, "free_bytes": 4_040_000_000u64})
        );
        assert!(v["problems"][0].get("path").is_none());
        let guests = v["problems"][4]["text"].as_str().unwrap();
        assert!(
            guests.contains("guest_record_all_min, guest_record_channel_min"),
            "{guests}"
        );
        let text = v.to_string();
        assert!(
            !text.contains("hunter2") && !text.contains("db.example.com"),
            "{text}"
        );
    }

    #[test]
    fn voice_notice_types_follow_the_topics() {
        use serde_json::json;
        let t = |topic: &str, body: serde_json::Value| voice_notice_type(topic, &body);
        assert_eq!(t("presence", json!({})).as_deref(), Some("voice.presence"));
        assert_eq!(
            t("messages/Crew", json!({})).as_deref(),
            Some("voice.message")
        );
        for e in ["sos", "sos_realert", "sos_ack", "talk_start", "talk_end"] {
            assert_eq!(
                t("events", json!({ "event": e })),
                Some(format!("voice.{e}"))
            );
        }
        assert_eq!(t("events", json!({})), None);
        assert_eq!(t("other", json!({"event": "sos"})), None);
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

    /// The next message of type `t` on Voice's socket `ws` (others passed over).
    fn voice_message(
        ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
        t: &str,
    ) -> serde_json::Value {
        loop {
            match ws.read() {
                Ok(tungstenite::Message::Text(m)) => {
                    let v: serde_json::Value = serde_json::from_str(m.as_str()).unwrap_or_default();
                    if v["t"] == t {
                        return v;
                    }
                }
                Ok(_) => {}
                Err(e) => panic!("no {t} on Voice's socket: {e}"),
            }
        }
    }

    /// Stopped as an application's endpoint stops it (the engine's stop, its HTTP
    /// server's, then its runtime) while Voice's WebSocket sessions are still connected
    /// and in a channel: once the probe says closed, every database in the folder (the
    /// store, the broker's, Voice's) opens again at once, round after round.
    #[test]
    fn the_databases_open_again_at_once_after_a_stop_with_voice_sessions_connected() {
        use serde_json::{Value, json};
        use tungstenite::client::IntoClientRequest as _;
        const KEY: &str = "test-key";
        let d = idn_common::testing::TempDir::new("idn-sm-reopen-voice");
        for round in 0..20 {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let sm = rt
                .block_on(SiteManager::start(Config {
                    data_dir: d.path().to_owned(),
                    endpoint: Some(SidecarOptions {
                        revocations_first: false,
                        voice: true,
                        messaging: None,
                        voice_https: Some(None),
                    }),
                    off_site: OffSite {
                        stun: Vec::new(),
                        ..Default::default()
                    },
                    ..Default::default()
                }))
                .unwrap_or_else(|e| panic!("round {round}: the start: {e}"));
            let probe = sm.closed_probe();
            let (stop_http, served, port) = rt.block_on(async {
                let api = crate::link::http::router_opts(
                    sm.clone(),
                    KEY.into(),
                    crate::link::http::RouterOptions {
                        voice: true,
                        voice_routes: None,
                        trust: idn_web::TrustedProxies::default(),
                    },
                );
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = l.local_addr().unwrap().port();
                let (stop, served) = crate::link::http::serve(l, api);
                (stop, served, port)
            });
            // A channel guests may join, made by the application.
            let name = format!("Crew{round}");
            let body = json!({"name": name, "kind": "walkie", "access": "guest"}).to_string();
            let (st, out) = idn_web::httpc::request(
                "POST",
                &format!("http://127.0.0.1:{port}/voice/api/channels"),
                &[
                    ("Authorization".into(), format!("Bearer {KEY}")),
                    ("Content-Type".into(), "application/json".into()),
                ],
                Some(body.as_bytes()),
                false,
                Duration::from_secs(10),
            )
            .unwrap();
            let made: Value = serde_json::from_slice(&out).unwrap_or_default();
            assert_eq!(st, 200, "round {round}: the channel: {made}");
            let channel = made["id"].as_u64().expect("the channel's id");
            // Two sessions connected and in the channel, left open across the stop.
            let sockets: Vec<_> = ["Ann", "Bob"]
                .into_iter()
                .map(|name| {
                    let tcp = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
                    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                    let req = format!("ws://127.0.0.1:{port}/voice/ws?guest={name}")
                        .into_client_request()
                        .unwrap();
                    let (mut ws, _) = tungstenite::client(req, tcp).expect("Voice's socket opens");
                    voice_message(&mut ws, "hello");
                    ws.send(tungstenite::Message::text(
                        json!({"t": "join", "channel": channel}).to_string(),
                    ))
                    .unwrap();
                    voice_message(&mut ws, "joined");
                    ws
                })
                .collect();
            // The endpoint's close: the engine's stop and its HTTP server's, 4 s each at
            // most, then its runtime (1 s), then the probe (0.5 s).
            rt.block_on(async move {
                let _ = tokio::time::timeout(Duration::from_secs(4), sm.shutdown()).await;
                let _ = stop_http.send(true);
                let _ = tokio::time::timeout(Duration::from_secs(4), served).await;
                drop(sm);
            });
            rt.shutdown_timeout(Duration::from_secs(1));
            let until = std::time::Instant::now() + Duration::from_millis(500);
            while !probe.is_closed() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(probe.is_closed(), "round {round}: not closed in time");
            // At once: every database the next start opens is free.
            for file in ["site.redb", "mqtt.redb", "voice/voice.redb"] {
                if let Err(e) = idn_store::Store::open_redb(&d.join(file)) {
                    panic!("round {round}: {file} still held after the probe said closed: {e}");
                }
            }
            drop(sockets);
        }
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
    /// How the Site Manager's store does.
    pub store: StoreHealth,
    pub revocations_first: bool,
    pub revocations_applied: bool,
    pub machines: usize,
    pub online: usize,
    pub inbox_waiting: Option<u64>,
    /// The age of the oldest item waiting (ms); `None`: none waiting, or the inbox
    /// couldn't be read.
    pub inbox_oldest_age_ms: Option<i64>,
    /// Each machine with items waiting, the one whose oldest is oldest first.
    pub inbox_by_machine: Vec<InboxMachine>,
    pub stream_connected: bool,
    /// Voice's live notices the stream's reader lost (it fell behind), since the start.
    pub voice_notices_dropped: u64,
    /// Where Voice's recordings are kept and how sending them is going; `None` while
    /// Voice isn't running.
    pub voice_recordings: Option<VoiceRecordingsHealth>,
    /// How Voice keeps its messages, entries and settings, and what is wrong with them;
    /// `None` while Voice isn't running.
    pub voice: Option<VoiceHealth>,
    /// What is wrong with the Voice asked for now: `not_started`, or (both tried again until
    /// they are there) `https_off`, it runs without the HTTPS port asked for, or `link_off`,
    /// without IDN's link; `None`: nothing, or it wasn't asked for.
    pub voice_error: Option<&'static str>,
    /// With `not_started`: when Voice is tried again (ms); `None`: the try is under way, or
    /// it isn't tried again (a wrong setting, a damaged database: the log says which).
    pub voice_retry_at_ms: Option<u64>,
    /// The QUIC door; `None` while QUIC is off.
    pub door: Option<DoorHealth>,
    /// Connections refused for want of room before anyone had vouched for them.
    pub refused: RefusedHealth,
}

/// What was refused for want of room ([`Health::refused`]; the napi binding's
/// `RefusedHealth`, held to its index.d.ts by `crate::dts`): counted, not logged one by one.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct RefusedHealth {
    /// Machines joining with a token, since the start.
    pub joins: u64,
    /// MQTT clients not logged in yet, since the start.
    pub mqtt: u64,
    /// Connections to the link's HTTP port, for every site of the process, since it started;
    /// and this site's WebSockets there whose TLS inside wasn't done.
    pub http: u64,
}

/// The Site Manager's store in the health ([`Health::store`]; the napi binding's
/// `StoreHealth`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct StoreHealth {
    /// Since when its database, or the MQTT broker's, doesn't work (ms): it gives no answer,
    /// or reads or writes fail (a full disk); `None` while nothing fails.
    pub failing_since_ms: Option<i64>,
    /// Since when the database's copy of the state folder isn't whole (ms; Postgres);
    /// `None` while it is, and always on redb.
    pub files_behind_since_ms: Option<i64>,
    /// How many files are known to be missing there, or older; 0 with the one before set:
    /// the folder couldn't be compared.
    pub files_behind: u64,
}

/// Voice's recordings in the health ([`Health::voice_recordings`]; the napi binding's
/// `VoiceRecordingsHealth`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceRecordingsHealth {
    /// `database` or `location`.
    pub store: String,
    /// The storage location's id; `None` for the database.
    pub location: Option<String>,
    /// How the location does here, whatever uses it (`never_used`, `ok` and so on, as
    /// `storage.locations` gives a location's health); `None` for the database.
    pub state: Option<String>,
    /// Recordings on disk waiting to be sent to the location (those being sent too).
    pub waiting: u64,
    /// Their files' bytes.
    pub waiting_bytes: u64,
    /// The last failure of a recording's sending or removal, until one works again (never a
    /// sign-in).
    pub last_error: Option<String>,
    /// Recordings sent to the location since the start.
    pub uploaded: u64,
    /// Files a removal couldn't take out of the location (refused at every try, as by an
    /// object lock), left there, since the start.
    pub delete_failed: u64,
    /// Files of removed recordings still to be taken out of the location they were put in:
    /// tried again until it can be reached.
    pub delete_waiting: u64,
}

/// Voice itself in the health ([`Health::voice`]; the napi binding's `VoiceHealth`, held to
/// its index.d.ts by `crate::dts`). No error's text: a store's may name its database;
/// Voice's own status and the log have it.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceHealth {
    /// What is switched on for the site.
    pub features: crate::VoiceFeatures,
    pub store: VoiceStoreHealth,
    /// The site's Voice settings can't be read: Voice runs on the defaults and removes no
    /// recording by itself until they can.
    pub settings_unread: bool,
    pub set_aside: VoiceSetAside,
    /// Recordings whose sound ends before their talk did, since the start: the disk didn't take
    /// the file whole, or the program was killed during the talk and the recording was listed
    /// at this start (`cut_short` in Voice's list).
    pub recordings_cut_short: u64,
    /// What is wrong now, of the above and the recordings' disk; empty: nothing.
    pub problems: Vec<VoiceProblem>,
}

/// How writing to Voice's store goes ([`VoiceHealth::store`]; the napi binding's
/// `VoiceStoreHealth`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceStoreHealth {
    /// Messages, recordings' entries and SOS records not written yet.
    pub waiting: u64,
    /// Since when writing fails (ms); `None` while it works.
    pub failing_since_ms: Option<i64>,
    /// Recordings' entries and SOS records lost since the start: more waited than is kept.
    pub lost: u64,
}

/// Recordings' files that no entry names, kept aside ([`VoiceHealth::set_aside`]; the napi
/// binding's `VoiceSetAside`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceSetAside {
    /// Kept in `voice/rec/unlisted/` now.
    pub files: u64,
    pub bytes: u64,
    /// Moved there at this start.
    pub moved: u64,
}

/// One thing wrong with Voice ([`VoiceHealth::problems`]; the napi binding's
/// `VoiceProblem`), as `idn_web::problems` writes one.
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceProblem {
    /// `voice_store_failing`, `voice_entries_lost`, `voice_settings_unread`,
    /// `voice_files_set_aside`, `voice_guests_unrecorded` or `disk_low`.
    pub problem: &'static str,
    /// `error` or `warning`.
    pub level: &'static str,
    pub text: String,
    /// `disk_low`'s: the recordings' folder on this machine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `disk_low`'s: what is left on its disk, GB (to a tenth) and bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_gb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_bytes: Option<u64>,
}

impl VoiceHealth {
    /// The health of a Voice with `features` on, whose writing goes as `writes` says.
    pub(crate) fn of(
        features: crate::VoiceFeatures,
        writes: &idn_voice::store::WriteStatus,
        settings_unread: bool,
        aside: idn_voice::hub::SetAside,
        recordings_cut_short: u64,
        disk: Option<idn_voice::record::DiskLow>,
        guests_unrecorded: &[serde_json::Value],
    ) -> VoiceHealth {
        let mut problems = Vec::new();
        let mut wrong = |problem, level, text| {
            problems.push(VoiceProblem {
                problem,
                level,
                text,
                path: None,
                free_gb: None,
                free_bytes: None,
            });
        };
        if writes.failing_since_ms.is_some() {
            wrong(
                "voice_store_failing",
                "error",
                format!(
                    "Voice can't write to its store: {} entries wait (tried again until it \
                     works; the log says why)",
                    writes.waiting
                ),
            );
        }
        if writes.lost > 0 {
            wrong(
                "voice_entries_lost",
                "error",
                format!(
                    "Voice lost {} recordings' entries and SOS records since its start: too \
                     much waited for its store",
                    writes.lost
                ),
            );
        }
        if settings_unread {
            wrong(
                "voice_settings_unread",
                "warning",
                "Voice's settings can't be read: it runs on the defaults and removes no \
                 recording by itself"
                    .into(),
            );
        }
        if aside.files > 0 {
            wrong(
                "voice_files_set_aside",
                "warning",
                format!(
                    "{} recordings without an entry are kept in voice/rec/unlisted",
                    aside.files
                ),
            );
        }
        if !guests_unrecorded.is_empty() {
            let limits: Vec<&str> = guests_unrecorded
                .iter()
                .filter_map(|l| l["limit"].as_str())
                .collect();
            wrong(
                "voice_guests_unrecorded",
                "warning",
                format!(
                    "guests' talk isn't recorded any more today where a limit is reached: {} \
                     (they can still talk)",
                    limits.join(", ")
                ),
            );
        }
        if let Some(d) = disk {
            // (The switcher's and the desk's fields for theirs.)
            let gb = (d.free as f64 / 1e8).round() / 10.0;
            problems.push(VoiceProblem {
                problem: "disk_low",
                level: d.level,
                text: format!("the recordings' disk is almost full ({gb:.1} GB left)"),
                path: Some(d.path.to_string_lossy().into_owned()),
                free_gb: Some(gb),
                free_bytes: Some(d.free),
            });
        }
        VoiceHealth {
            features,
            store: VoiceStoreHealth {
                waiting: writes.waiting,
                failing_since_ms: writes.failing_since_ms,
                lost: writes.lost,
            },
            settings_unread,
            set_aside: VoiceSetAside {
                files: aside.files,
                bytes: aside.bytes,
                moved: aside.moved,
            },
            recordings_cut_short,
            problems,
        }
    }
}

/// The QUIC door in the health (the napi binding's `DoorHealth`, held to its index.d.ts by
/// `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DoorHealth {
    /// A door several sites in the process share.
    pub shared: bool,
    /// The address its socket is bound to.
    pub addr: String,
    /// The QUIC addresses machines are offered now, in the order they try them.
    pub public: Vec<String>,
    /// Its address as STUN last saw it (IPv4 first); `None`: none learned.
    pub learned: Option<String>,
    /// What the door turned away.
    pub turned_away: DoorTurnedAway,
}

/// What a door turned away ([`DoorHealth::turned_away`]; the napi binding's
/// `DoorTurnedAway`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct DoorTurnedAway {
    /// This site's connections closed as busy (its handshakes at their most), since the
    /// door opened.
    pub busy: u64,
    /// Handshakes on the whole door that named a site it doesn't serve.
    pub unknown_site: u64,
    /// Connections on the whole door refused before their handshake: no place for them, in
    /// all or for their address.
    pub refused: u64,
}

/// One of Voice's live notices on the event stream ([`SiteManager::voice_notice`]; the
/// napi binding's `VoiceMessage`, held to its index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct VoiceNotice {
    pub msg: &'static str,
    /// `voice.sos`, `voice.sos_realert`, `voice.sos_ack`, `voice.talk_start`,
    /// `voice.talk_end`, `voice.message`, `voice.presence`; `voice.data`, `voice.session`.
    #[serde(rename = "type")]
    pub kind: String,
    /// Exactly what Voice publishes on the site's broker for it; the last two are on the
    /// stream alone ([`app_data::DataNotice`], [`app_data::SessionNotice`]).
    pub body: serde_json::Value,
}

/// A notice's `type` for Voice's publication on `topic` (`body` an `events` one's):
/// `None` for a topic it doesn't publish.
pub(crate) fn voice_notice_type(topic: &str, body: &serde_json::Value) -> Option<String> {
    match topic {
        "presence" => Some("voice.presence".into()),
        "events" => body["event"].as_str().map(|e| format!("voice.{e}")),
        t if t.starts_with("messages/") => Some("voice.message".into()),
        _ => None,
    }
}
