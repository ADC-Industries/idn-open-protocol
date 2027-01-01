//! The Site Manager's link component (idn-site-manager.md, idn-link.md): the links from
//! the site's machines (QUIC and WebSocket), enrolment by token, and what the machines
//! send, stored before it is acknowledged and handed to the application server's side
//! (the MQTT broker, or a sidecar's event stream).

use idn_authority::{Authority, AuthorityConfig};
use idn_common::sync::LockOk as _;
use idn_link::store;
use idn_link::token::{self, Token};
use idn_link::transport::{self, Link};
use idn_link::wire::{self, Item};
use idn_mqtt::{Broker, Hook, Msg};
use idn_store::{Backend, Store, Table};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;

use idn_common::err::other as err;

use idn_common::text::base64 as b64;

fn unb64(s: &str) -> Option<Vec<u8>> {
    idn_common::text::unbase64(s.as_bytes())
}

/// Tokens by id (hex).
pub(crate) const TOKENS: Table<str, [u8]> = Table::new("tokens");
/// Machines by fingerprint.
pub(crate) const MACHINES: Table<str, [u8]> = Table::new("machines");
/// The tags of a machine of the site that has no record here (on the LAN only,
/// idn-site-manager.md §SM.4.5), by fingerprint → the same JSON as a record's `tags`.
/// Moved into its record, in the write that makes it, when it first connects over the
/// link: a machine keeps its tags whichever way it reaches the site.
pub(crate) const LAN_TAGS: Table<str, [u8]> = Table::new("lan_tags");
/// Item ids seen (machine fingerprint + id), with when: repeats are answered as such.
pub(crate) const SEEN: Table<[u8], i64> = Table::new("seen");
/// [`SEEN`] by machine and time, for its limit per machine ([`InboxLimits::seen_max`]):
/// fingerprint (64 bytes), when (ms, u64 BE), then the id (16). Each machine's are counted
/// in [`COUNTS`] (`seen/<fp>`), in the same writes.
pub(crate) const SEEN_BY: Table<[u8], [u8]> = Table::new("seen_by_machine");
/// What machines sent, by arrival: machine fingerprint (64 bytes), arrival time (8),
/// then the item (store::encode), until the application's side has it.
pub(crate) const INBOX: Table<u64, [u8]> = Table::new("inbox");
/// Items waiting for a machine (down the link), in order: fingerprint (64 bytes), then
/// the sequence (u64 BE); the item (store::encode).
pub(crate) const OUTBOUND: Table<[u8], [u8]> = Table::new("outbound");
/// The site's one settings store's table (options, module files, templates by scope;
/// idn-site-manager.md §SM.5.4).
pub(crate) use crate::site_settings::SETTINGS;

/// Commands from applications held until answered or expired (idn-site-manager.md §SM.6.3), by the command
/// item's id (hex) → JSON ([`broker_side::Held`]); taken up again after a restart.
pub(crate) const COMMANDS: Table<str, [u8]> = Table::new("commands");
/// Items applications refused (idn-site-manager.md §SM.6.5), by a sequence → JSON; never dropped.
pub(crate) const DEAD: Table<u64, [u8]> = Table::new("dead_letters");
/// Messages the application's side has taken, kept a while so a later refusal still has
/// the item (idn-site-manager.md §SM.6.5): a sequence → the inbox record;
/// `RECENT_IDS`: item id (16 bytes), then the machine's fingerprint (64) → the sequence of
/// the newest one kept (an item is known by the two together).
pub(crate) const RECENT: Table<u64, [u8]> = Table::new("recent");
pub(crate) const RECENT_IDS: Table<[u8], u64> = Table::new("recent_ids");
/// The machine's tags when an inbox item arrived (`plant=PD,role=batch`), by its sequence:
/// stamped on its MQTT messages (idn-site-manager.md §SM.6.2), so a re-tag doesn't change items already queued.
pub(crate) const INBOX_TAGS: Table<u64, str> = Table::new("inbox_tags");
/// The inbox by machine, for its limit per machine: fingerprint
/// (64 bytes), then the item's inbox sequence (u64 BE) → the inbox record's size in
/// bytes. Each machine's items and bytes are counted in [`COUNTS`] (`inbox_items/<fp>`,
/// `inbox_bytes/<fp>`), kept with it in the same writes.
pub(crate) const INBOX_BY: Table<[u8], u64> = Table::new("inbox_by_machine");

/// Machine `fp`'s row key in [`INBOX_BY`].
fn inbox_by_key(fp: &str, seq: u64) -> Vec<u8> {
    let mut k = fp.as_bytes().to_vec();
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

/// An inbox record's machine (its first 64 bytes).
fn rec_fp(rec: &[u8]) -> Option<&str> {
    std::str::from_utf8(rec.get(..64)?).ok()
}

/// Machine `fp`'s items and bytes in the inbox now, as counted.
fn inbox_held(r: &idn_store::Read<'_>, fp: &str) -> io::Result<(u64, u64)> {
    Ok((
        r.get(COUNTS, format!("inbox_items/{fp}").as_str())?
            .unwrap_or(0),
        r.get(COUNTS, format!("inbox_bytes/{fp}").as_str())?
            .unwrap_or(0),
    ))
}

/// Machine `fp`'s counts set (both gone at none).
fn inbox_held_set(w: &idn_store::Write<'_>, fp: &str, items: u64, bytes: u64) -> io::Result<()> {
    let (ki, kb) = (format!("inbox_items/{fp}"), format!("inbox_bytes/{fp}"));
    if items == 0 {
        w.remove(COUNTS, ki.as_str())?;
        w.remove(COUNTS, kb.as_str())?;
        return Ok(());
    }
    w.insert(COUNTS, ki.as_str(), &items)?;
    w.insert(COUNTS, kb.as_str(), &bytes)
}

/// Inbox record `rec` put at `seq` (in the write `w`): indexed by its machine and counted.
fn inbox_by_put(w: &idn_store::Write<'_>, seq: u64, rec: &[u8]) -> io::Result<()> {
    let Some(fp) = rec_fp(rec) else {
        return Ok(());
    };
    let size = rec.len() as u64;
    w.insert(INBOX_BY, inbox_by_key(fp, seq).as_slice(), &size)?;
    let (items, bytes) = inbox_held(w, fp)?;
    inbox_held_set(w, fp, items + 1, bytes + size)
}

/// Inbox record `rec` at `seq` gone (in the write `w`): out of its machine's index and
/// counts (once: a record not indexed isn't counted off).
fn inbox_by_take(w: &idn_store::Write<'_>, seq: u64, rec: &[u8]) -> io::Result<()> {
    let Some(fp) = rec_fp(rec) else {
        return Ok(());
    };
    let Some(size) = w.remove(INBOX_BY, inbox_by_key(fp, seq).as_slice())? else {
        return Ok(());
    };
    let (items, bytes) = inbox_held(w, fp)?;
    inbox_held_set(w, fp, items.saturating_sub(1), bytes.saturating_sub(size))
}

/// The row key in [`SEEN`] of item `id` from machine `fp`.
fn seen_key(fp: &str, id: &[u8]) -> Vec<u8> {
    let mut k = fp.as_bytes().to_vec();
    k.extend_from_slice(id);
    k
}

/// The row key in [`SEEN_BY`] of item `id` from machine `fp`, seen at `at` (ms).
fn seen_by_key(fp: &str, at: i64, id: &[u8; 16]) -> Vec<u8> {
    let mut k = fp.as_bytes().to_vec();
    k.extend_from_slice(&at.max(0).cast_unsigned().to_be_bytes());
    k.extend_from_slice(id);
    k
}

/// Item `id` from machine `fp` noted as seen at `now` (in the write `w`); whether it is new.
/// The caller counts the new ones ([`seen_added`]).
fn seen_new(w: &idn_store::Write<'_>, fp: &str, id: &[u8; 16], now: i64) -> io::Result<bool> {
    let key = seen_key(fp, id);
    if w.get(SEEN, key.as_slice())?.is_some() {
        return Ok(false);
    }
    w.insert(SEEN, key.as_slice(), &now)?;
    w.insert(SEEN_BY, seen_by_key(fp, now, id).as_slice(), &[][..])?;
    Ok(true)
}

/// Machine `fp`'s count of ids seen set to `n` (gone at none).
fn seen_count_set(w: &idn_store::Write<'_>, fp: &str, n: u64) -> io::Result<()> {
    let key = format!("seen/{fp}");
    if n == 0 {
        w.remove(COUNTS, key.as_str())?;
        return Ok(());
    }
    w.insert(COUNTS, key.as_str(), &n)
}

/// `added` new ids of machine `fp` counted (in the write `w`), and its oldest let go past
/// `most`: its own alone, so a machine that sends without end can only have its own old
/// items taken for new ones. A limit made smaller is reached a part at a write.
fn seen_added(w: &idn_store::Write<'_>, fp: &str, added: u64, most: u64) -> io::Result<()> {
    if added == 0 {
        return Ok(());
    }
    let mut n = w.get(COUNTS, format!("seen/{fp}").as_str())?.unwrap_or(0) + added;
    let mut over = n.saturating_sub(most).min(added + 1000);
    let lo = seen_by_key(fp, 0, &[0; 16]);
    let hi = seen_by_key(fp, i64::MAX, &[0xff; 16]);
    while over > 0 {
        let page = usize::try_from(over.min(256)).unwrap_or(256);
        let rows = w.range(SEEN_BY, lo.as_slice()..=hi.as_slice(), page)?;
        if rows.is_empty() {
            break;
        }
        for (key, _) in rows {
            w.remove(SEEN_BY, key.as_slice())?;
            if let Some(id) = key.get(fp.len() + 8..) {
                w.remove(SEEN, seen_key(fp, id).as_slice())?;
            }
            over -= 1;
            n = n.saturating_sub(1);
        }
    }
    seen_count_set(w, fp, n)
}

/// The ids seen before `cutoff` (ms) forgotten (in the write `w`), and counted off.
fn seen_prune(w: &idn_store::Write<'_>, cutoff: i64) -> io::Result<()> {
    let mut gone: BTreeMap<String, u64> = BTreeMap::new();
    w.retain(SEEN_BY, |k, _| {
        let at = k
            .get(64..72)
            .and_then(|b| <[u8; 8]>::try_from(b).ok())
            .map_or(0, u64::from_be_bytes);
        let keep = at >= cutoff.max(0).cast_unsigned();
        if !keep && let Some(fp) = rec_fp(k) {
            *gone.entry(fp.to_owned()).or_default() += 1;
        }
        keep
    })?;
    w.retain(SEEN, |_, t| *t >= cutoff)?;
    for (fp, n) in gone {
        let held = w.get(COUNTS, format!("seen/{fp}").as_str())?.unwrap_or(0);
        seen_count_set(w, &fp, held.saturating_sub(n))?;
    }
    Ok(())
}

/// A machine's tags as one property: `key=value` pairs, comma separated, in key order.
pub fn tags_text(tags: &BTreeMap<String, String>) -> String {
    tags.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// The append-only audit (idn-site-manager.md §SM.10.6): a sequence → one JSON record.
pub(crate) const AUDIT: Table<u64, [u8]> = Table::new("audit");
/// Counters: `inbox`, `outbound` (the last sequence numbers given), the journal's
/// (one table, declared once).
pub(crate) use crate::journal::COUNTS;

/// How long item ids are remembered for repeats (idn-link.md §L.6.3).
const SEEN_FOR_MS: i64 = 24 * 3600 * 1000;

/// How long a message sent down that nothing on the machine took is kept before it goes
/// again ([`InboxLimits::downlink_retry`]).
const DOWNLINK_RETRY: Duration = Duration::from_secs(30);

/// How many times an item sent down that wasn't taken is tried before it becomes a dead
/// letter ([`InboxLimits::downlink_tries`]).
pub const DOWNLINK_TRIES: u32 = 10;

// The wire kinds of the Site Manager's own items (idn-link.md), each written once on this
// side. (The Node writes its own copies; shared constants belong in `idn-link`.)
/// A message on (or from) a machine's own MQTT broker (§SM.6.4).
pub(crate) const KIND_MQTT: &str = idn_link::mqtt::KIND;
/// A release offered to a machine (§SM.9.3).
pub(crate) const KIND_UPDATE_OFFER: &str = idn_link::update::OFFER;
/// A machine fetching a piece of the release offered to it (§SM.9.3).
pub(crate) const KIND_UPDATE_PIECE: &str = idn_link::update::PIECE;
/// A machine asked to go back to its earlier release (§SM.9.3).
pub(crate) const KIND_UPDATE_ROLLBACK: &str = idn_link::update::ROLLBACK;

/// The most addresses machines are given; a machine ignores a longer list.
pub const MAX_PUBLIC_URLS: usize = 16;

mod config;
mod records;
mod shared_door;
mod start;
mod state;
mod voice_recordings;
pub(crate) use config::HostParts;
use config::*;
pub use config::{
    Config, DEAD_MAX_DAYS, DEAD_MAX_PER_MACHINE, Door, FileLimits, FilesSet, INBOX_MAX_ITEMS,
    INBOX_MAX_MB, InboxLimits, InboxSet, LinkLimits, LinkSet, Listen, MACHINE_SHARE, OffSite,
    REQUESTS_MAX, SEEN_MAX, StoreAt, TOKENS_KEPT_DAYS, VALUES_MAX,
};
pub use records::{Asked, Event, Machine, Online, Reach, TokenRecord};
use shared_door::shared_door_refusal;
pub use shared_door::{
    DOOR_HANDSHAKES, DOOR_HANDSHAKES_MOST, DOOR_HANDSHAKES_PER_SITE, DoorOptions, SharedDoor,
};
pub use state::HOLD_DAYS;
pub(crate) use state::log_as;
use state::*;
pub use voice_recordings::{
    MODELS_FOLDER, RECORDINGS_FOLDER, RecordingsLocation, RecordingsStore, StoreName,
    TranscriptsSet, VOICE_REC_FOLDER, VOICE_REC_WORK, VoiceRecordings, VoiceRecordingsSet,
    VoiceTranscripts,
};

pub use bandwidth::{Bandwidth, LinkNeed, LinkNeedChange, LinkTest, TestRefused};
pub use downlink::WaitingDown;
pub use files::FileRefused;
pub use idn_link::punch::LinkTimings;
pub use remote_access::{
    DdnsAccess, Reached, RemoteAccess, Services, SiteMediaReach, TunnelAccess,
};
pub use sidecar::SidecarOptions;
pub use site_media::SiteMedia;
pub use streams::{
    Handler as StreamHandler, Incoming as StreamIncoming, Service, Target, parse_services,
    tags_allow,
};
pub(crate) use users_audit::TableAudit;

/// Who may do what (idn-site-manager.md §SM.10.1): the API key is an administrator; Voice's sign-ins have
/// their users' roles. Shared with the media Site Manager.
pub use idn_web::Role;

pub mod bandwidth;
mod broker_side;
pub(crate) mod compat;
pub(crate) use compat::{Versioned, compat_json};
pub(crate) use updates::release_part_path;
mod dead_letters;
mod downlink;
mod enrol;
mod files;
mod files_watch;
mod library;
mod machine_limits;
pub(crate) use machine_limits::limit_text;
mod machine_links;
mod machine_modules;
mod per_address;
pub use per_address::LINKS_PER_ADDRESS;
mod remote_access;
mod screens;
pub mod sidecar;
mod site_media;
mod streams;
mod updates;
mod users_audit;

/// What a browser needs to watch a session (idn-site-manager.md §SM.10.3): a receiver for the frames, the
/// latest keyframe relayed (whether one came: a browser isn't sent it, it starts at the
/// next one on the live stream), whether control is allowed, and the machine.
pub type ScreenWatch = (
    broadcast::Receiver<Arc<Vec<u8>>>,
    Option<Arc<Vec<u8>>>,
    bool,
    String,
);

/// A running screen session: the pictures fan out to the browsers watching it (a browser
/// that joins starts at the next keyframe), and the latest keyframe is kept.
struct ScreenSession {
    fp: String,
    /// The way the machine is reached for it (§SM.10.7): `link`, or `lan` (its trust
    /// connection, for a machine with no link).
    via: &'static str,
    /// Browser-ready frame records (`[u8 keyframe][i64 pts_ms LE][H.264]`).
    frames: broadcast::Sender<Arc<Vec<u8>>>,
    last_keyframe: Mutex<Option<Arc<Vec<u8>>>>,
    control: bool,
    user: String,
    started_ms: i64,
    /// Browsers watching now: the session ends (and the machine stops capturing) when the
    /// last one leaves, so a screen is captured only while someone watches (idn-site-manager.md §SM.10.3).
    viewers: std::sync::atomic::AtomicUsize,
    /// The machine's one stream of its pictures came: another for the session is ended.
    streamed: std::sync::atomic::AtomicBool,
}

/// Where a machine's request waits for the application's (status, payload).
type Answer = tokio::sync::oneshot::Sender<(u8, Vec<u8>)>;

/// What is called with a machine's fingerprint and what it told of its copies.
pub(crate) type CopiesTold = Arc<dyn Fn(&str, &serde_json::Value) + Send + Sync>;

/// A machine's request waiting for its answer.
struct Waiting {
    /// The machine that asked, and its topic (an MQTT answer comes on its `res/`).
    fp: String,
    topic: String,
    /// Tells this wait apart from a later one under the same id (the machine asking
    /// again), so the one that ends removes only its own.
    serial: u64,
    tx: Answer,
}

/// The Site Manager. Cheap to clone.
#[derive(Clone)]
pub struct SiteManager(Arc<Shared>);

/// A Site Manager not held up by its holder (Voice's view of it: Voice is held by the
/// Site Manager, so a strong one would keep both, and the database, for ever).
#[derive(Clone)]
pub(crate) struct WeakSiteManager(std::sync::Weak<Shared>);

impl WeakSiteManager {
    /// The Site Manager, while it runs.
    pub(crate) fn upgrade(&self) -> Option<SiteManager> {
        self.0.upgrade().map(SiteManager)
    }
}

/// A [`SiteManager::start`] under way: dropped while it holds the Site Manager (a step
/// failed, the QUIC port taken), the tasks begun are ended, so nothing keeps a Site
/// Manager that never started running (its store, broker, DDNS and
/// tunnel ran on, and a retry found the store held open).
struct StartGuard(Option<SiteManager>);

impl Drop for StartGuard {
    fn drop(&mut self) {
        if let Some(sm) = self.0.take() {
            sm.end_tasks();
            // The folder's store let go now, not once the last task holding it ends.
            drop(sm.0.store_kept.lock_ok().take());
        }
    }
}

impl SiteManager {
    /// Whether [`shutdown`](Self::shutdown) has begun.
    pub fn stopping(&self) -> bool {
        self.0
            .life
            .stopping
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// An event for the application's side, and into the journal (and so onto
    /// `idn/site/events`) through a channel of its own (never lost to a flood of stored
    /// items). `Stored` goes to the broadcast only: the inbox itself is the stream's
    /// cursor.
    pub(crate) fn emit(&self, e: Event) {
        if !matches!(e, Event::Stored(_)) {
            // (Counted before it is sent: the journal's task counts it off once written.)
            let queued = &self.0.life.journal_queued;
            queued.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.0.life.journal_tx.send(e.clone()).is_err() {
                queued.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let _ = self.0.events.send(e);
    }

    /// The volume.
    pub fn data_dir(&self) -> &std::path::Path {
        &self.0.cfg.data_dir
    }

    /// Sends what changed in the state folder's files to the store (on Postgres; nothing
    /// on redb), right after the Site Manager's own writes there: an enrolment, a revoke,
    /// the site password, a kept release. A failure is logged;
    /// the sync every 30 seconds tries again. Never inside a write transaction.
    pub(crate) fn files_changed(&self) {
        if let Err(e) = self.0.store.files_sync(&self.0.cfg.data_dir) {
            self.log(&format!("site manager: store: files: {e}"));
        }
    }

    /// Days a message no application has taken is held before it goes (idn-site-manager.md §SM.6.3), on the
    /// Site Manager's own clock; 0: held until an application takes it.
    pub fn hold_days(&self) -> u32 {
        self.0.hold_days.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Sets the hold (at most 10 years), kept in the site's store.
    pub fn set_hold_days(&self, days: u32) -> io::Result<()> {
        if days > 3650 {
            return Err(idn_common::err::invalid_input(
                "the hold is 0 (until taken) to 3650 days",
            ));
        }
        self.update_settings(|s| s.hold_days = days)?;
        self.0
            .hold_days
            .store(days, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// The addresses machines are given: `IDN_PUBLIC_URLS`, then the tunnel's (§SM.17), at
    /// most [`MAX_PUBLIC_URLS`] (a machine ignores a longer list; idn-link.md §L.4.5).
    pub fn public_urls(&self) -> Vec<String> {
        let mut v = self.0.cfg.listen.public_urls.clone();
        if let Some(t) = self.0.tunnel_url.lock_ok().clone()
            && !v.contains(&t)
        {
            v.truncate(MAX_PUBLIC_URLS - 1);
            v.push(t);
        }
        v.truncate(MAX_PUBLIC_URLS);
        v
    }

    /// The link's address through the tunnel, now `a`: connected machines are sent the
    /// new list at once (idn-link.md §L.4.5).
    fn set_tunnel_url(&self, a: String) {
        let changed = {
            let mut cur = self.0.tunnel_url.lock_ok();
            let changed = cur.as_deref() != Some(a.as_str());
            *cur = Some(a);
            changed
        };
        if changed {
            let me = self.clone();
            self.0
                .rt
                .spawn(async move { me.push_site_settings().await });
        }
    }

    /// The tunnel's state (§SM.17); `None` when it is off.
    pub fn tunnel(&self) -> Option<crate::link::tunnel::Status> {
        self.0.tunnel.lock_ok().clone()
    }

    /// The DDNS updater's state (idn-site-manager.md §SM.17); `None` when it is off.
    pub fn ddns(&self) -> Option<crate::link::ddns::Status> {
        self.0.ddns.lock_ok().clone()
    }

    /// The site CA's fingerprint.
    pub fn ca_fingerprint(&self) -> String {
        self.0.authority.ca_fingerprint()
    }

    pub fn authority(&self) -> &Authority {
        &self.0.authority
    }

    /// The site's one store (its tables: the record of login tokens issued among them).
    pub(crate) fn site_store(&self) -> &Store {
        &self.0.store
    }

    /// Events as they happen.
    pub fn events(&self) -> broadcast::Receiver<Event> {
        self.0.events.subscribe()
    }

    /// The site's event log.
    pub(crate) fn journal_log(&self) -> &crate::journal::Journal {
        &self.0.journal
    }

    /// The MQTT broker (idn-site-manager.md §SM.6).
    pub fn broker(&self) -> &Broker {
        &self.0.broker
    }

    /// The HTTP routes: `/healthz`, the WebSocket link at `/idn/link`, and the API under
    /// `/api` (bearer `api_key`).
    pub fn router(&self, api_key: String) -> axum::Router {
        crate::link::http::router(self.clone(), api_key)
    }

    /// The site's door (idn-nat.md §NAT.6), when QUIC is on: its own, or the one several
    /// sites share (a service added there for this site names it:
    /// [`door_site_name`](Self::door_site_name)).
    pub(crate) fn door(&self) -> Option<Arc<idn_nat::door::Door>> {
        self.0.door.lock_ok().clone()
    }

    /// Voice, run by this Site Manager (a sidecar's), kept for its life (dropped, it
    /// stops).
    pub(crate) fn hold_voice(&self, v: crate::voice::Kept) {
        let before = self.0.voice.lock_ok().replace(v);
        drop(before);
    }

    /// The routes of the Voice this Site Manager runs itself or tries to
    /// ([`hold_voice`](Self::hold_voice)); `None`: none.
    pub(crate) fn voice_routes(&self) -> Option<axum::Router> {
        self.0
            .voice
            .lock_ok()
            .as_ref()
            .map(crate::voice::Kept::router)
    }

    /// How a try at starting Voice went, this Site Manager's own or its host's: where it is,
    /// or why it doesn't run.
    pub(crate) fn voice_is(&self, now: Result<&crate::voice::Running, &crate::voice::Off>) {
        self.set_voice_found(now.ok().and_then(crate::voice::Running::found));
        *self.0.voice_off.lock_ok() = now.err().cloned();
    }

    /// Where the Site Manager's Voice is ([`crate::voice::info`]); `None`: it isn't
    /// running.
    pub(crate) fn set_voice_found(&self, f: Option<crate::voice::Found>) {
        *self.0.voice_found.lock_ok() = f;
    }

    /// What is wrong with the Voice asked for now ([`crate::voice::trouble`]).
    pub(crate) fn voice_trouble(&self) -> Option<&'static str> {
        if self.0.voice_off.lock_ok().is_some() {
            return Some(crate::voice::trouble::NOT_STARTED);
        }
        self.voice_found()?.trouble()
    }

    /// When the Voice that couldn't start is tried again (Unix ms); `None`: it runs, a try is
    /// under way, or it isn't tried again.
    pub(crate) fn voice_retry_at_ms(&self) -> Option<u64> {
        if let Some(off) = self.0.voice_off.lock_ok().as_ref() {
            return off.next_ms();
        }
        self.voice_found()?.retry_at_ms()
    }

    /// [`set_voice_found`](Self::set_voice_found)'s.
    pub(crate) fn voice_found(&self) -> Option<crate::voice::Found> {
        self.0.voice_found.lock_ok().clone()
    }

    /// A view of it that doesn't keep it running.
    pub(crate) fn downgrade(&self) -> WeakSiteManager {
        WeakSiteManager(Arc::downgrade(&self.0))
    }

    /// Where the store is kept (Voice's store goes beside it).
    pub(crate) fn backend(&self) -> &Backend {
        &self.0.backend
    }

    /// The site's users and roles (§SM.3.1).
    pub(crate) fn site_users(&self) -> &Arc<crate::users::Users> {
        &self.0.users
    }

    /// `f` told when a named API key is used on this API (the Site Manager's key list
    /// notes its `last_used`).
    pub(crate) fn on_key_used(&self, f: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.0.key_used.lock_ok() = Some(f);
    }

    /// `f` told the user's name when a user is changed or removed here (the LAN API ends
    /// that user's sessions).
    pub(crate) fn on_user_changed(&self, f: Arc<dyn Fn(&str) + Send + Sync>) {
        *self.0.user_changed.lock_ok() = Some(f);
    }

    /// `f` told what a machine (its fingerprint) says of its cloud copies unasked
    /// ([`idn_cloud::LINK_CLOUD_TOLD`]).
    pub(crate) fn on_copies_told(&self, f: CopiesTold) {
        *self.0.copies_told.lock_ok() = Some(f);
    }

    pub(crate) fn tls(&self) -> Arc<rustls::ServerConfig> {
        self.0.tls.clone()
    }
}

/// The values of a machine that its entry in the machine list shows: its health, its
/// Node's own and its SQL queries' (the start of their names).
pub(crate) const LISTED_VALUES: [&str; 3] = ["health/", "node/", "sql/"];

/// A value's name as topic levels: `/` keeps its meaning, empty levels are dropped, and
/// each level is written as [`idn_mqtt::topic::level`] writes one.
pub(crate) fn point_topic(name: &str) -> Option<String> {
    let levels: Vec<_> = name
        .split('/')
        .filter(|l| !l.is_empty())
        .map(idn_mqtt::topic::level)
        .collect();
    (!levels.is_empty()).then(|| levels.join("/"))
}

fn user_prop<'a>(m: &'a Msg, k: &str) -> Option<&'a str> {
    m.props
        .user
        .iter()
        .find(|(a, _)| a == k)
        .map(|(_, v)| v.as_str())
}

fn storable(op: u8) -> bool {
    matches!(op, wire::OP_MESSAGE | wire::OP_VALUES | wire::OP_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Site Manager with a name puts it before each of its log lines; one without
    /// leaves them as they are.
    #[test]
    fn log_lines_name_their_site_manager() {
        assert_eq!(
            named_line(Some("acme"), "site manager: join refused"),
            "[acme] site manager: join refused"
        );
        assert_eq!(named_line(Some(" "), "site manager: x"), "site manager: x");
        assert_eq!(named_line(None, "site manager: x"), "site manager: x");
    }

    /// The ids seen of a machine have a limit: its oldest go, a recent one is still a
    /// repeat, another machine's stay; those past their time go by age, counted off.
    #[test]
    fn the_ids_seen_have_a_limit_per_machine() {
        let dir = idn_common::testing::TempDir::new("idn-sm-seen");
        let db = Store::open_redb(&dir.join("site.redb")).unwrap();
        db.write(|w| {
            w.create_table(SEEN)?;
            w.create_table(SEEN_BY)?;
            w.create_table(COUNTS)
        })
        .unwrap();
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let send = |fp: &str, id: u8, at: i64| {
            db.write(|w| {
                let new = seen_new(w, fp, &[id; 16], at)?;
                seen_added(w, fp, u64::from(new), 8)?;
                Ok(new)
            })
            .unwrap()
        };
        let count = |fp: &str| {
            let key = format!("seen/{fp}");
            db.read(|r| r.get(COUNTS, key.as_str())).unwrap()
        };
        assert!(send(&b, 0, 0));
        assert!((0..20).all(|n| send(&a, n, i64::from(n))));
        assert_eq!((count(&a), count(&b)), (Some(8), Some(1)));
        assert_eq!(db.read(|r| r.len(SEEN)).unwrap(), 9);
        assert_eq!(db.read(|r| r.len(SEEN_BY)).unwrap(), 9);
        assert!(!send(&a, 19, 30) && !send(&a, 12, 30), "repeats");
        assert!(!send(&b, 0, 30), "another machine's stay");
        // By age: those of `a` left are 12 to 19.
        db.write(|w| seen_prune(w, 15)).unwrap();
        assert_eq!((count(&a), count(&b)), (Some(5), None));
        assert!(!send(&a, 15, 30));
        assert!(send(&a, 14, 30), "forgotten by age");
        assert_eq!(count(&a), Some(6));
    }

    /// The link's settings live in the site's store: the
    /// `settings.json` a Site Manager from before kept is moved in once and removed, a
    /// change lands in the store, the next start reads it back; a damaged file is set
    /// aside and the defaults taken, as before.
    #[test]
    fn the_link_settings_move_into_the_store() {
        let dir = idn_common::testing::TempDir::new("idn-sm-link-settings");
        std::fs::write(
            dir.join(SETTINGS_ROW),
            br#"{"hold_days": 3, "stun": ["stun.example.org:3478"]}"#,
        )
        .unwrap();
        let open = || Store::open_redb(&dir.join("site.redb")).unwrap();
        {
            let store = open();
            let s = load_settings(&store, &dir, None).unwrap();
            assert_eq!(s.hold_days, 3);
            assert_eq!(
                s.stun.as_deref(),
                Some(&["stun.example.org:3478".to_owned()][..])
            );
            assert!(!dir.join(SETTINGS_ROW).exists(), "moved, the file gone");
            // A change as `update_settings` keeps it.
            let mut s = s;
            s.hold_days = 5;
            s.portmap = Some(true);
            crate::site_state::save(&store, SETTINGS_ROW, &s).unwrap();
        }
        let store = open();
        let s = load_settings(&store, &dir, None).unwrap();
        assert_eq!(
            (s.hold_days, s.portmap),
            (5, Some(true)),
            "read back after a restart"
        );
        assert!(!dir.join(SETTINGS_ROW).exists(), "never a file again");
        drop(store);
        // A damaged file where the store has none: set aside, the defaults.
        let other = idn_common::testing::TempDir::new("idn-sm-link-settings-bad");
        std::fs::write(other.join(SETTINGS_ROW), b"{not json").unwrap();
        let store = Store::open_redb(&other.join("site.redb")).unwrap();
        let s = load_settings(&store, &other, None).unwrap();
        assert_eq!(s.hold_days, HOLD_DAYS);
        assert!(!other.join(SETTINGS_ROW).exists(), "set aside");
    }

    /// The public QUIC addresses are kept as a list; one kept as a single text (before
    /// the setting took several) reads as a list of it, `""` as none, and is written back
    /// as a list.
    #[test]
    fn a_public_quic_address_kept_alone_reads_as_a_list() {
        let read = |j: &str| {
            serde_json::from_str::<SavedSettings>(j)
                .unwrap()
                .quic_public
        };
        let one = vec!["203.0.113.5:29206".to_owned()];
        let two = vec!["10.8.0.1:29206".to_owned(), "203.0.113.5:29206".to_owned()];
        assert_eq!(
            read(r#"{"quic_public": "203.0.113.5:29206"}"#),
            Some(one.clone())
        );
        assert_eq!(read(r#"{"quic_public": ""}"#), Some(Vec::new()));
        assert_eq!(read(r#"{"quic_public": null}"#), None);
        assert_eq!(read("{}"), None);
        assert_eq!(
            read(r#"{"quic_public": ["10.8.0.1:29206", "203.0.113.5:29206"]}"#),
            Some(two.clone())
        );
        // Through the store, as a start reads it.
        let dir = idn_common::testing::TempDir::new("idn-sm-quic-public-kept");
        let store = Store::open_redb(&dir.join("site.redb")).unwrap();
        crate::site_state::save(
            &store,
            SETTINGS_ROW,
            &serde_json::json!({"hold_days": 7, "quic_public": "203.0.113.5:29206"}),
        )
        .unwrap();
        let mut s = load_settings(&store, &dir, None).unwrap();
        assert_eq!(s.quic_public, Some(one));
        s.quic_public = Some(two.clone());
        crate::site_state::save(&store, SETTINGS_ROW, &s).unwrap();
        let v: serde_json::Value = crate::site_state::load(&store, &dir, SETTINGS_ROW, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            v["quic_public"],
            serde_json::json!(two),
            "written as a list"
        );
    }

    /// `IDN_QUIC_PUBLIC`: comma separated, in order, repeats dropped; a bad entry is named.
    #[test]
    fn the_public_quic_addresses_read_from_a_comma_separated_list() {
        assert_eq!(
            quic_public_list("10.8.0.1:29206, 203.0.113.5:29206,10.8.0.1:29206,"),
            Ok(vec![
                "10.8.0.1:29206".to_owned(),
                "203.0.113.5:29206".to_owned()
            ])
        );
        let e = quic_public_list("10.8.0.1:29206,hub.example.com").unwrap_err();
        assert!(e.contains("hub.example.com"), "{e}");
        let nine = (1..=9)
            .map(|i| format!("10.0.0.{i}:29206"))
            .collect::<Vec<_>>()
            .join(",");
        assert!(quic_public_list(&nine).unwrap_err().contains("at most 8"));
    }

    /// The releases offered over the link live in the site's store, one row a machine:
    /// the `update-offers.json` a Site Manager from before kept is moved in once and
    /// removed, and the next start reads them back.
    #[test]
    fn the_update_offers_move_into_the_store() {
        let dir = idn_common::testing::TempDir::new("idn-sm-update-offers");
        let until = wire::now_ms() + 3_600_000;
        std::fs::write(
            dir.join("update-offers.json"),
            serde_json::to_vec(&serde_json::json!({
                "aa": {"product": "example-player", "version": "2.0.0", "until_ms": until},
                "bb": {"product": "example-player", "version": "1.9.0", "until_ms": until},
            }))
            .unwrap(),
        )
        .unwrap();
        let open = || Store::open_redb(&dir.join("site.redb")).unwrap();
        {
            let store = open();
            let offers = updates::load_offers(&store, &dir, None).unwrap();
            assert_eq!(offers.len(), 2);
            assert!(
                !dir.join("update-offers.json").exists(),
                "moved, the file gone"
            );
            // A change as `set_offer` makes it: one machine's offer taken out.
            store
                .write(|w| w.remove(crate::site_state::UPDATE_OFFERS, "bb").map(drop))
                .unwrap();
        }
        let store = open();
        let offers = updates::load_offers(&store, &dir, None).unwrap();
        assert_eq!(
            offers.keys().collect::<Vec<_>>(),
            ["aa"],
            "read back after a restart"
        );
    }

    /// A start that fails after its tasks began (its QUIC port taken) ends them: nothing
    /// holds the Site Manager that never started, and its store is let go (
    /// the tasks held it, and its store, for ever).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_start_lets_go_of_what_it_began() {
        let d = idn_common::testing::TempDir::new("idn-sm-start-fails");
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let failed = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            door: Door::Own(taken.local_addr().unwrap()),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await;
        assert!(failed.is_err(), "its QUIC port is taken");
        // (The tasks end as the runtime gets to them: soon, not at once.)
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match Store::open_redb(&d.join("site.redb")) {
                Ok(_) => break,
                Err(e) => {
                    assert!(
                        std::time::Instant::now() < until,
                        "the store still held: {e}"
                    );
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
}
