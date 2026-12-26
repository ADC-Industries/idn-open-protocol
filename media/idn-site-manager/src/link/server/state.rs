//! The Site Manager's shared state, its life, and the settings kept in the store.

use super::*;

pub(super) struct Shared {
    pub(super) cfg: Config,
    pub(super) authority: Authority,
    pub(super) tls: Arc<rustls::ServerConfig>,
    /// The Site Manager's tables (idn-store.md): `site.redb` in the state folder, or the
    /// application's Postgres (idn-store.md §ST.10).
    pub(super) store: Store,
    /// Where the store is kept, for its parts' stores beside it (Voice, the broker).
    pub(super) backend: Backend,
    /// The site's one settings store on [`Shared::store`] (§SM.5.4): the authority's
    /// options, the module files, the templates.
    pub(super) settings: crate::site_settings::SiteSettings,
    /// The link's own settings as kept in the site's store ([`SavedSettings`]): read here,
    /// changed only by [`SiteManager::update_settings`], which keeps this copy in step with
    /// the store.
    pub(super) link_settings: Mutex<SavedSettings>,
    /// The release last offered to each machine over the link, as kept in the store's
    /// `update_offers` (§SM.9.3): a piece's check reads this copy; changed together with
    /// the store, under this lock.
    pub(super) update_offers: Mutex<BTreeMap<String, updates::Offer>>,
    /// The site's users and roles (§SM.3.1), shared with the rest of the Site Manager.
    pub(super) users: Arc<crate::users::Users>,
    /// The audit's lines on their way into the store, committed by a thread of their own
    pub(super) audit_writer: users_audit::AuditWriter,
    /// Told when a named API key is used on the API (the Site Manager's list keeps its
    /// `last_used`); at most once a minute a key.
    #[allow(clippy::type_complexity)]
    pub(super) key_used: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// Told when a user is changed (password, role) or removed: the LAN API's sessions of
    /// theirs end (§SM.3.1).
    #[allow(clippy::type_complexity)]
    pub(super) user_changed: Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    /// Told what a machine says of its cloud copies unasked, by its fingerprint
    /// ([`idn_cloud::LINK_CLOUD_TOLD`]).
    #[allow(clippy::type_complexity)]
    pub(super) copies_told: Mutex<Option<Arc<dyn Fn(&str, &serde_json::Value) + Send + Sync>>>,
    /// The DDNS updater's state, while it runs (idn-site-manager.md §SM.17).
    pub(super) ddns: Arc<Mutex<Option<crate::link::ddns::Status>>>,
    /// The tunnel's state, while it runs, and the link's address through it (one more
    /// address machines are given).
    pub(super) tunnel: Arc<Mutex<Option<crate::link::tunnel::Status>>>,
    pub(super) tunnel_url: Mutex<Option<String>>,
    /// The runtime it started on: what it spawns from a caller's own thread (the panel's
    /// rollout) goes there.
    pub(super) rt: tokio::runtime::Handle,
    /// When each named key was last told used.
    pub(super) keys_noted: crate::tokens::KeyUse,
    /// Every machine's level in the site's MQTT topics.
    pub(super) topics: crate::topics::Topics,
    /// Held while a machine's record is first made (or taken back).
    pub(super) new_records: Mutex<()>,
    /// Machines enrolling by token now (their record made by the enrolment itself, not
    /// by the authority's event of their join).
    pub(super) enrolling: Mutex<std::collections::HashSet<String>>,
    /// The machines enrolled by a token that haven't linked since
    /// ([`TokenRecord::unlinked`]), so that a link looks through the tokens for these only;
    /// `None` until the first link reads them from the store.
    pub(super) unlinked: Mutex<Option<std::collections::HashSet<String>>>,
    /// Connected machines: their link, its details and a number telling links apart.
    pub(super) online: Mutex<HashMap<String, (Link, Online, u64)>>,
    /// What each machine is owed of its settings, by fingerprint (§SM.5.3, a lab check):
    /// kept until a way takes them, tried again meanwhile.
    pub(super) settings_owed: Mutex<HashMap<String, machine_modules::Owed>>,
    /// Held while a machine's settings are delivered, by fingerprint: one delivery a
    /// machine at a time, so an older one never arrives after a newer.
    pub(super) settings_one: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// [`SiteManager::link_sides`] as last built, when, and at which of
    /// [`Shared::records_gen`]: the machine list asks for it several times a second while
    /// a panel waits for changes.
    pub(super) sides: Mutex<Option<(std::time::Instant, u64, crate::machines::LinkSides)>>,
    /// Bumped as the machines' records (or their LAN tags) are changed: a copy of
    /// [`Shared::sides`] built before is never given out again.
    pub(super) records_gen: std::sync::atomic::AtomicU64,
    pub(super) events: broadcast::Sender<Event>,
    pub(super) broker: Broker,
    /// The site's one event log (`crate::journal`).
    pub(super) journal: crate::journal::Journal,
    /// The site's one update manager (`crate::updates`); this link is its link way.
    pub(super) updates: Arc<crate::updates::Updates>,
    /// Told when a held command is let go (answered, expired, cancelled): each one waiting
    /// for its machine looks at whether it is still held.
    pub(super) commands_let_go: tokio::sync::Notify,
    /// Machines' requests waiting for the application's answer, by item id (hex): one
    /// machine's at a time per id.
    pub(super) answers: Mutex<HashMap<String, Waiting>>,
    /// What each machine takes of what is limited by machine.
    pub(super) limits: machine_limits::State,
    /// Kept inbox items were delivered up to here; a new subscriber has them sent again
    /// to persistent sessions only.
    pub(super) rescan: tokio::sync::Notify,
    /// Machines' batches waiting to be stored, each with where its answer goes: those that
    /// arrive while a commit runs are stored together in the next (one disk sync for
    /// many machines' batches).
    #[allow(clippy::type_complexity)]
    pub(super) store_waiting: Mutex<
        Vec<(
            String,
            Vec<Item>,
            std::sync::mpsc::SyncSender<io::Result<Vec<Option<u64>>>>,
        )>,
    >,
    /// Held by whoever stores.
    pub(super) store_committing: Mutex<()>,
    /// Wakes a machine's down-link delivery, by fingerprint.
    pub(super) downlink: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    /// Tries so far of each item sent down that wasn't taken, by its key in [`OUTBOUND`]
    /// (gone when it is taken, dropped or a dead letter).
    pub(super) down_tries: Mutex<HashMap<Vec<u8>, u32>>,
    /// When the dead letters were last pruned past their limits (at most once a minute).
    pub(super) dead_pruned: Mutex<Option<std::time::Instant>>,
    /// Running remote-support screen sessions (idn-site-manager.md §SM.10.3), by session id.
    pub(super) screens: Mutex<HashMap<String, Arc<ScreenSession>>>,
    /// Days a message no application has taken is held (idn-site-manager.md §SM.6.3); 0: until one takes it.
    pub(super) hold_days: std::sync::atomic::AtomicU32,
    /// Its life, whatever its mode: stopping, the journal's channel.
    pub(super) life: Life,
    /// Machine links open now per remote address, and their limit
    /// ([`LinkLimits::per_address`]).
    pub(super) per_address: per_address::PerAddress,
    /// The joins under way: their machines have shown no token yet.
    pub(super) joins: idn_web::shares::Shares,
    /// The WebSockets upgraded whose TLS inside isn't done yet.
    pub(super) upgraded: idn_web::shares::Shares,
    /// The sidecar's state (idn-site-manager-sidecar.md); idle when it isn't one.
    pub(super) sidecar: sidecar::State,
    /// The store registered for the state folder (`crate::files`), when this Site Manager
    /// opened it itself (a sidecar, a tenant): its own writes in the folder reach the store
    /// at once. Let go when it stops, or when a start fails (and with it, at the latest).
    pub(super) store_kept: Mutex<Option<crate::files::StoreKept>>,
    /// IDN Voice (§SM.12), when this Site Manager runs it (a sidecar's): held while it
    /// runs or is tried again.
    pub(super) voice: Mutex<Option<crate::voice::Kept>>,
    /// Where the Site Manager's Voice is (its own, or the host's), for `GET /api/voice`.
    pub(super) voice_found: Mutex<Option<crate::voice::Found>>,
    /// Why the Voice asked for doesn't run.
    pub(super) voice_off: Mutex<Option<crate::voice::Off>>,
    /// The tasks that run for its life (the QUIC accept loop, the hourly prune, the
    /// broker's hooks…), ended by `shutdown`.
    pub(super) tasks: Mutex<Vec<tokio::task::AbortHandle>>,
    /// The site's door (idn-nat.md §NAT.6): one UDP port for every internet-facing service.
    pub(super) door: Mutex<Option<Arc<idn_nat::door::Door>>>,
    /// The machine link's service on it (idn-link.md §L.4.4).
    pub(super) quic: Mutex<Option<Arc<transport::QuicServer>>>,
    /// The door's port: its public addresses, STUN, the router's mapping, hole punching
    /// (its own door's, or the one several sites share).
    pub(super) port: Mutex<Option<Arc<machine_links::Port>>>,
    /// How machines can reach QUIC, and a count bumped when that changes (each WebSocket
    /// link's offer is sent again). On a door several sites share, the port's part is the
    /// door's (`SiteManager::reach_core`).
    pub(super) reach: Mutex<Reach>,
    pub(super) offers: tokio::sync::watch::Sender<u64>,
    /// When each machine last had the Site Manager punch towards it.
    pub(super) punched: Mutex<HashMap<String, std::time::Instant>>,
    /// Each machine's direct-link asks in the last minute (idn-link.md §L.4.6).
    pub(super) direct_asks: Mutex<HashMap<String, Vec<std::time::Instant>>>,
    /// The site media setting changed: the gateway started again or stopped.
    pub(super) site_media_now: tokio::sync::Notify,
    /// The DDNS updater's and the tunnel's tasks, ended when they change.
    pub(super) ddns_task: Mutex<Option<tokio::task::AbortHandle>>,
    pub(super) tunnel_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// The site media gateway as it runs now.
    pub(super) gateway: Mutex<site_media::GatewayNow>,
    /// Large files over the link (idn-link.md §L.9.2): the store, the fetches under way.
    pub(super) files: files::State,
    /// Live streams (idn-link.md §L.9.3): handlers, open streams per machine, the audit's notes.
    pub(super) streams: streams::State,
}

impl SiteManager {
    /// One line in the log, after this Site Manager's name when it has one
    /// ([`Config::log_name`]).
    pub fn log(&self, msg: &str) {
        log_as(self.0.cfg.log_name.as_deref(), msg);
    }

    /// The name its log lines start with ([`Config::log_name`]), when it has one.
    pub(crate) fn log_name(&self) -> Option<String> {
        self.0.cfg.log_name.clone()
    }

    /// The Node's endpoint for the programs it runs ([`Config::node`]).
    pub(crate) fn node_endpoint(&self) -> Option<String> {
        self.0.cfg.node.clone()
    }
}

/// `msg` in the log after `name` when there is one ([`Config::log_name`]).
pub(crate) fn log_as(name: Option<&str>, msg: &str) {
    idn_open_protocol::log::log_as(name, msg);
}

pub(crate) use idn_open_protocol::log::named_line;

/// What every Site Manager keeps for its life, whatever its mode (they were the sidecar's
/// state).
pub(super) struct Life {
    /// Stopping: no new links, no new stream.
    pub(super) stopping: std::sync::atomic::AtomicBool,
    /// Events for the journal ([`SiteManager::emit`]), on a channel of their own: the
    /// broadcast they share with every stored item overflowed with one large batch (a
    /// `Stored` per item), and joins, revocations and links were lost from the journal.
    pub(super) journal_tx: tokio::sync::mpsc::UnboundedSender<Event>,
    /// Its other end, taken by the journal's task at the start.
    pub(super) journal_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<Event>>>,
    /// Events sent to the journal's task and not yet written: a stop waits for none to be
    /// left before it ends the task (they were lost).
    pub(super) journal_queued: std::sync::atomic::AtomicUsize,
    /// Machine links online whose end (the machine's `Offline`) hasn't run yet: a stop
    /// waits for them too.
    pub(super) links_running: std::sync::atomic::AtomicUsize,
    /// The library the hosting program serves here ([`SiteManager::serve_library`]), not
    /// kept open by this: its folder is copied with the site's backup to the cloud (§SM.8.2).
    pub(super) served_library: Mutex<std::sync::Weak<idn_library::server::LibraryServer>>,
}

impl Life {
    pub(super) fn new() -> Life {
        let (journal_tx, journal_rx) = tokio::sync::mpsc::unbounded_channel();
        Life {
            stopping: std::sync::atomic::AtomicBool::new(false),
            journal_tx,
            journal_rx: Mutex::new(Some(journal_rx)),
            journal_queued: std::sync::atomic::AtomicUsize::new(0),
            links_running: std::sync::atomic::AtomicUsize::new(0),
            served_library: Mutex::default(),
        }
    }
}

/// A machine link counted in [`Life::links_running`] from when it is online until its
/// task ends (its `Offline` said).
pub(super) struct LinkRunning<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> LinkRunning<'a> {
    pub(super) fn new(n: &'a std::sync::atomic::AtomicUsize) -> LinkRunning<'a> {
        n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        LinkRunning(n)
    }
}

impl Drop for LinkRunning<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The hold when nothing is set: 7 days.
pub const HOLD_DAYS: u32 = 7;

/// The link's own settings, set through the API: a row of the site's store
/// ([`crate::site_state::SITE_STATE`], [`SETTINGS_ROW`]; the file `settings.json` on the
/// volume until 2026-12-09). (Not the site's settings store,
/// [`crate::site_settings::SiteSettings`]: named apart.)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct SavedSettings {
    #[serde(default = "default_hold")]
    pub(super) hold_days: u32,
    /// The public QUIC `host:port` addresses, in order (idn-link.md §L.4.4); `Some([])`:
    /// none, whatever the start settings say; `None`: as they say. Saved as a list; one
    /// saved as a single text reads as a list of it (`""`: none).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "quic_public_saved"
    )]
    pub(super) quic_public: Option<Vec<String>>,
    /// STUN servers (empty: no hole punching); `None`: as the start settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) stun: Option<Vec<String>>,
    /// Port mapping on the router; `None`: as the start settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) portmap: Option<bool>,
    /// Site media through the door (idn-node.md §N.14.2); `None`: off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) site_media: Option<SiteMedia>,
    /// DDNS and tunnel as set through the API (§SM.17.2); `None`: as the start settings say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) remote: Option<remote_access::SavedRemote>,
    /// What the site needs of a machine's link (idn-link.md §L.4.9); `None`: the defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) link_need: Option<LinkNeed>,
}

pub(super) fn default_hold() -> u32 {
    HOLD_DAYS
}

/// [`SavedSettings::quic_public`] as saved: a list, or a single text saved before the
/// setting took several (`""`: none); `null`: as the start settings say.
fn quic_public_saved<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<String>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        List(Vec<String>),
        One(String),
    }
    Ok(Option::<Saved>::deserialize(d)?.map(|s| match s {
        Saved::List(l) => l,
        Saved::One(p) if p.trim().is_empty() => Vec::new(),
        Saved::One(p) => vec![p.trim().to_owned()],
    }))
}

impl Default for SavedSettings {
    /// Nothing saved: the hold's default, everything else as the start settings say.
    fn default() -> SavedSettings {
        SavedSettings {
            hold_days: HOLD_DAYS,
            quic_public: None,
            stun: None,
            portmap: None,
            site_media: None,
            remote: None,
            link_need: None,
        }
    }
}

/// The link's settings' row in the site's store: the name their file had.
pub(super) const SETTINGS_ROW: &str = "settings.json";

/// The saved settings, from the site's store `store`; the defaults when there are none.
/// The file a Site Manager from before kept in the volume `dir` is moved in first. Its
/// old rule kept: a damaged file (or row) is set aside (`settings.json.bad-…`) and
/// logged, not read as none and then saved over; one that can't be read now is an error, and
/// stays. Read once, at the start: from then on
/// the Site Manager's copy ([`SiteManager::saved_settings`]).
pub(super) fn load_settings(
    store: &Store,
    dir: &std::path::Path,
    log_name: Option<&str>,
) -> io::Result<SavedSettings> {
    crate::site_state::move_file(
        store,
        dir,
        SETTINGS_ROW,
        crate::site_state::Damaged::SetAside,
        |b| {
            serde_json::from_slice::<SavedSettings>(b)
                .map(drop)
                .map_err(|e| e.to_string())
        },
        log_name,
    )?;
    Ok(crate::site_state::load(store, dir, SETTINGS_ROW, log_name)?.unwrap_or_default())
}
