//! The Site Manager as an application's own endpoint, in a container beside it
//! (spec/extensions/idn-site-manager-sidecar.md): the inbox handed to the API's event
//! stream instead of the MQTT broker, consistent snapshots of the state folder, the
//! application's revocations applied before any machine links, machines recovered after a
//! restore, and a clean stop.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

mod events;
mod pump;
mod recover;
mod revocations;
mod snapshot;

pub use pump::{DEFAULT_WINDOW, EventPump, MAX_WINDOW, PumpHandle, blocking};

pub use snapshot::{
    backup_copy, move_redb_into, renew_after_restore, renew_after_restore_store, restore_snapshot,
};

/// The stream's journal of events (joins, revocations, dead letters, online, offline,
/// recoveries): a sequence number → one JSON record, the newest [`JOURNAL_KEPT`] kept.
const STREAM_EVENTS: idn_store::Table<u64, [u8]> = idn_store::Table::new("stream_events");
/// The stream's own values: `stream_id` (a new one in every snapshot, so a restored
/// Site Manager is told apart from the one before).
const STREAM_META: idn_store::Table<str, str> = idn_store::Table::new("stream_meta");
/// Inbox items that are a dead letter sent again: their sequence → the retry's number.
const STREAM_RETRIES: idn_store::Table<u64, u32> = idn_store::Table::new("stream_retries");
/// Every fingerprint revoked here (from either API, or the console) or applied by the
/// application, known machine or not: fingerprint → JSON `{at_ms, by, source}`. A
/// sidecar's never removed (§SC.5); the usual Site Manager's cleared when the site CA
/// lets the machine join again (§SM.4.5).
pub(super) const REVOKED: idn_store::Table<str, [u8]> = idn_store::Table::new("revoked");

/// Journal events kept for a stream to catch up on.
const JOURNAL_KEPT: u64 = 100_000;
/// The most a stop waits for a store commit to finish, each of its two times.
const SETTLE_WITHIN: Duration = Duration::from_millis(1500);
/// The most a stop waits to give back the router's forward (beside the settling).
const STOP_UNMAP_WITHIN: Duration = Duration::from_secs(1);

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

/// The sidecar's state in a running Site Manager (nothing on disk).
pub(crate) struct State {
    /// Stopping: no new links, no new stream.
    stopping: AtomicBool,
    /// The application has applied its revocations since this start.
    revocations_applied: AtomicBool,
    /// The newest journal event's number, for the streams waiting on it.
    journal: tokio::sync::watch::Sender<u64>,
    /// The stream connected now: told to end when another takes its place.
    stream: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Events for the journal ([`SiteManager::emit`]), on a channel of their own: the
    /// broadcast they share with every stored item overflowed with one large batch (a
    /// `Stored` per item), and joins, revocations and links were lost from the journal.
    journal_tx: tokio::sync::mpsc::UnboundedSender<Event>,
    /// Its other end, taken by the journal's task at the start.
    journal_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Event>>>,
}

impl State {
    pub(crate) fn new() -> State {
        let (journal_tx, journal_rx) = tokio::sync::mpsc::unbounded_channel();
        State {
            stopping: AtomicBool::new(false),
            revocations_applied: AtomicBool::new(false),
            journal: tokio::sync::watch::Sender::new(0),
            stream: Mutex::new(None),
            journal_tx,
            journal_rx: Mutex::new(Some(journal_rx)),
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
        self.0.store.write(|w| {
            w.create_table(STREAM_EVENTS)?;
            w.create_table(STREAM_META)?;
            w.create_table(STREAM_RETRIES)?;
            w.create_table(REVOKED)
        })?;
        let n = self.journal_last().unwrap_or(0);
        self.0.sidecar.journal.send_replace(n);
        if let Some(rx) = self.0.sidecar.journal_rx.lock_ok().take() {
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

    /// Whether [`shutdown`](Self::shutdown) has begun.
    pub fn stopping(&self) -> bool {
        self.0.sidecar.stopping.load(Ordering::Relaxed)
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
        if self.listed_revoked(fp) {
            return Err("revoked");
        }
        Ok(())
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
        if self.listed_revoked(fp) || self.0.authority.is_denied(fp) {
            return Err("revoked");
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

    /// An event for the application's side, and into the journal (and so onto
    /// `idn/site/events`) through a channel of its own (never lost to a flood of stored
    /// items).
    /// `Stored` goes to the broadcast only: the inbox itself is the stream's cursor.
    pub(crate) fn emit(&self, e: Event) {
        if !matches!(e, Event::Stored(_)) {
            let _ = self.0.sidecar.journal_tx.send(e.clone());
        }
        let _ = self.0.events.send(e);
    }

    /// What tells the caller when this Site Manager (its database) has closed.
    pub fn closed_probe(&self) -> Closed {
        Closed(Arc::downgrade(&self.0))
    }

    /// Stops cleanly (SIGTERM): no new links or streams, the store's commit in progress
    /// finished and no other begun, every machine's link closed (each sends again what
    /// wasn't acknowledged once it is back). The caller then stops its HTTP server. Within
    /// 3 s (two settles of 1.5 s at most; the binary's stop waits 4 s): the router's
    /// forward of the QUIC port is given back meanwhile, in 1 s at most (idn-link.md §L.4.4), so it
    /// never cuts the links' close or the store settling short.
    pub async fn shutdown(&self) {
        self.0.sidecar.stopping.store(true, Ordering::Relaxed);
        // The port mapping's keeper woken, to see the stop.
        self.0.portmap_now.notify_one();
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
        let ((), closed) =
            tokio::join!(self.release_port_mapping(STOP_UNMAP_WITHIN), settle);
        // Its tasks for its life ended and the QUIC endpoint closed: nothing holds it
        // but its callers (a tenant removed lets go of its UDP port and its database).
        self.end_tasks();
        idn_open_protocol::log::log(&format!(
            "site manager: stopping; {closed} machine links closed"
        ));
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
            &serde_json::Value::Null,
        );
        let machines: Vec<_> = list.iter().filter(|m| !m.revoked).collect();
        let online = machines.iter().filter(|m| m.online).count();
        let waiting = self.inbox_waiting().ok();
        serde_json::json!({
            "ok": !self.stopping(),
            "version": env!("CARGO_PKG_VERSION"),
            "sidecar": self.sidecar().is_some(),
            "stopping": self.stopping(),
            "revocations_first": self.revocations_first(),
            "revocations_applied": self.revocations_applied(),
            "machines": machines.len(),
            "online": online,
            "inbox_waiting": waiting,
            "stream_connected": self
                .0
                .sidecar
                .stream
                .lock_ok()
                .as_ref()
                .is_some_and(|tx| !tx.is_closed()),
        })
    }

    /// Items in the inbox not yet acknowledged.
    fn inbox_waiting(&self) -> io::Result<u64> {
        self.0.store.read(|r| r.len(INBOX))
    }
}

/// A fingerprint as machines are keyed: 64 hex digits, lower case.
pub(super) fn fingerprint_ok(fp: &str) -> bool {
    fp.len() == 64 && fp.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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
}
