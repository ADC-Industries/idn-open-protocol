//! The Node's link to its Site Manager (idn-link.md §L.4–§L.6): joining with a
//! token, the connection (QUIC first, then the WebSocket), the outbox drained as the
//! Site Manager stores each item, and requests from the Site Manager handed to the
//! machine's program. A link on the WebSocket moves to QUIC when the Site Manager offers
//! an address that answers, directly or by hole punching (idn-link.md §L.4.4), and falls back to the
//! WebSocket when that QUIC link is lost.
//!
//! The site is the Node's active remembered site (§N.43, [`crate::machine::sites`]): the link
//! uses the Node's one key and the slot's certificates, follows the active site as it
//! changes (a switch, a join, a leave), and has one outbox for the machine, emptied when
//! the active site changes to another (what waits was for the site it was queued under;
//! what is queued while no site is active waits for the next one).
//!
//! The link's parts, a file each: `site` (following the active site, the outbox's site,
//! joining by token, leaving), `session` (the connect loop, one connection, the outbox
//! drained, the Site Manager's streams served, pings), `upgrade` (a WebSocket link moved
//! to QUIC, directly or by hole punching), `config` (the Site Manager's settings handed
//! over, its addresses and revocation list kept) and `commands` (what the Site Manager
//! sends down, and its commands claimed and run).

mod commands;
mod config;
mod session;
mod site;
mod upgrade;

use crate::machine::sites::{Joined, LinkSite, MachineName, SiteStore};
use crate::punch::{self, LinkTimings, Offer, Retry};
use crate::store::Outbox;
use crate::transport::{self, Link};
use crate::wire::{self, Item};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::trust::SiteOptions;
use idn_open_protocol::trust::pki::DeviceCreds;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, oneshot};

/// How long the Node's program has to answer a request from the Site Manager: under the
/// Site Manager's own 60 s wait, so its answer (not a cut connection) is what arrives; it
/// was 30 s, under an action's own 60 s and SQL's 40 s.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(55);
/// A screen session's start (`remote.screen.start`): the person at the machine may be
/// asked first ((the Node's remote-support ask wait)), then the capture opens.
pub const SCREEN_START_TIMEOUT: Duration = Duration::from_secs(80);
/// How often the active site is looked at (a switch, join or leave made elsewhere).
const SITE_LOOK: Duration = Duration::from_secs(2);
/// The link request telling the Site Manager this machine leaves its site (§N.43.3).
pub const LEAVE: &str = "idn.link.leave";
/// How long leaving waits for the Site Manager's answer to [`LEAVE`].
pub const LEAVE_WAIT: Duration = Duration::from_secs(3);
/// How long QUIC gets before the WebSocket is tried.
const QUIC_FIRST: Duration = Duration::from_secs(2);
/// What the Site Manager is told when the Node closes its link to stop.
pub const STOP_REASON: &str = "the Node is stopping";
/// How long a stop waits for the link's close to go out.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

use idn_common::err::other as err;

/// The runtime the Node's link runs on (two threads: it moves messages, not pictures).
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        idn_common::runtime::Builder::workers(2)
            .name("idn-link")
            .build()
            .expect("tokio runtime")
    })
}

/// Settings for [`LinkClient::start`].
#[derive(Clone)]
pub struct LinkConfig {
    /// The Node's state folder: the outbox is kept there (and, with no `sites`, the key
    /// and the site's slot, [`crate::machine::sites::Standalone`]).
    pub state_dir: PathBuf,
    /// The machine's own name: offered at joining and its name on the link (its record
    /// at the Site Manager takes it at each hello); a token's name is only the
    /// enrolment's label.
    pub name: String,
    /// This software's version, reported to the Site Manager.
    pub version: String,
    /// The Node's remembered sites (its core, in the service); `None`: a link client with
    /// no Node around it, its site kept in `state_dir`.
    pub sites: Option<Arc<dyn SiteStore>>,
    /// The machine's own settings (`[outbox]`, `[files]`, `[mqtt]`: the Node's merged
    /// files); `None`: `node.toml` in `state_dir`, if there is one.
    pub settings: Option<crate::config::Settings>,
    /// The product carrying this software (its update source), reported in each hello:
    /// asked at each, as a carrier may be set or removed while the machine runs.
    pub carrier: Option<Carrier>,
}

/// The carrying product, asked at each hello ([`LinkConfig::carrier`]).
pub type Carrier = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// A standalone machine's settings: its `node.toml`, if any. `None`, logged: there is one,
/// and it can't be read (the defaults then, with [`limit_unread`]).
fn own_settings(state: &std::path::Path) -> Option<crate::config::Settings> {
    let path = state.join("node.toml");
    let why = match std::fs::read_to_string(&path) {
        Ok(text) => match toml::from_str(&text) {
            Ok(s) => return Some(s),
            Err(e) => crate::config::unreadable(&path.display().to_string(), &text, &e),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(Default::default()),
        Err(e) => format!("{}: {e}", path.display()),
    };
    idn_open_protocol::log::log(&format!("link: {why}; the default settings for now"));
    None
}

/// The outbox's limit while the machine's own can't be read: the default, or enough that
/// what is `queued` already stays (a trim goes a little below the limit). (With the default
/// alone, a queue kept under a higher limit lost its oldest at the first item after.)
fn limit_unread(queued: u64) -> u64 {
    crate::store::OUTBOX_MAX_BYTES.max(queued.saturating_add(queued / 16))
}

impl std::fmt::Debug for LinkConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkConfig")
            .field("state_dir", &self.state_dir)
            .field("name", &self.name)
            .field("version", &self.version)
            .field("sites", &self.sites.as_ref().map(|_| "node"))
            .finish()
    }
}

/// A request from the Site Manager (a command from the application server) for the
/// machine's program; answer it with [`Command::answer`] within [`ANSWER_TIMEOUT`].
pub struct Command {
    /// The command's type (`display.feed`, `sql.query` …).
    pub kind: String,
    /// Its payload, as the application sent it.
    pub payload: Vec<u8>,
    /// The item's id (hex), unique per command.
    pub id: String,
    /// The slot (`site-N`) whose site's link it came on.
    slot: String,
    reply: oneshot::Sender<(u8, Vec<u8>)>,
}

impl Command {
    /// The slot (`site-N`) whose site's link the command came on: one that came before
    /// the active site changed is the site's switched away from, not the new one's.
    pub fn slot(&self) -> &str {
        &self.slot
    }

    /// `ok`: the answer's payload; otherwise the payload says why it failed.
    pub fn answer(self, ok: bool, payload: Vec<u8>) {
        let _ = self
            .reply
            .send((if ok { wire::ST_OK } else { wire::ST_ERROR }, payload));
    }

    /// Nobody waits for the answer any more (the Node gave up on it, [`ANSWER_TIMEOUT`]):
    /// not to be run — the Site Manager was told it didn't happen in time (
    /// a queued plant command ran minutes after its timeout).
    pub fn given_up(&self) -> bool {
        self.reply.is_closed()
    }

    /// Not a type this program handles.
    pub fn unknown(self) {
        let _ = self.reply.send((wire::ST_UNKNOWN, Vec::new()));
    }

    /// Answers with a raw status and payload (for handlers that choose the status, like
    /// remote support).
    pub fn respond(self, status: u8, payload: Vec<u8>) {
        let _ = self.reply.send((status, payload));
    }
}

/// A value for [`LinkClient::send_values`] (idn-link.md §L.6.2), shared with the Site Manager.
pub use crate::Value;

/// What the link is doing, for the local API.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    /// The machine holds a site's certificate.
    pub enrolled: bool,
    /// The machine's name on the link.
    pub name: String,
    /// The site CA's fingerprint.
    pub site: Option<String>,
    /// The link is up.
    pub connected: bool,
    /// `quic` or `websocket`.
    pub transport: Option<&'static str>,
    /// On QUIC after starting on the WebSocket (idn-link.md §L.4.4): `direct` or `punched`.
    pub quic_via: Option<&'static str>,
    /// Why the last attempt to move to QUIC failed, or why the QUIC link it moved to
    /// ended (`hole punching failed: symmetric NAT …`).
    pub quic_error: Option<String>,
    /// The Site Manager's address the link is on.
    pub address: Option<String>,
    /// Items waiting in the outbox, and dropped over its limits.
    pub queued: u64,
    /// Items dropped over the outbox's limit.
    pub dropped: u64,
    /// The outbox's size and its limit, in bytes (the only limit: never by age).
    pub queued_bytes: u64,
    /// The outbox's limit, in bytes.
    pub limit_bytes: u64,
    /// Why the last connection attempt failed, if it did.
    pub last_error: Option<String>,
    /// The site revoked this machine, which let go of it: no site is asked until it joins
    /// one again.
    pub revoked: bool,
    /// A join made with a token of the kind that waits: the site (its name, when it gave
    /// one) has the request and an administrator there has not admitted this machine yet.
    /// It asks again by itself; `None` once joined, refused or given up.
    pub waiting: Option<String>,
    /// Why a waiting join ended without joining (refused, or its request ran out). With
    /// `waiting` still there: the site admitted this machine, but its certificate couldn't be
    /// kept here (a full disk); it is tried again.
    pub waiting_error: Option<String>,
}

/// Someone waiting for a running command's answer.
type Answering = oneshot::Sender<(u8, Vec<u8>)>;

/// The link's state, shared by its tasks. Locks are taken in this order when more than
/// one is held: `site.refreshing`, then `config.one`, then `site.now`, then `config.keys`
/// or `config.now` (each alone after that); `site.outbox_upto` alone; `site.urls_keeping` before `site.urls_to_keep`;
/// `site.crl_keeping` before `site.now`.
struct Shared {
    cfg: LinkConfig,
    sites: Arc<dyn SiteStore>,
    outbox: Outbox,
    /// The damaged outbox this start set aside, if it did.
    outbox_aside: Option<crate::store::SetAside>,
    /// New items in the outbox.
    wake: Notify,
    /// The site changed (joined or left): reconnect.
    kick: Notify,
    status: Mutex<Status>,
    commands: mpsc::Sender<Command>,
    commands_rx: Mutex<Option<mpsc::Receiver<Command>>>,
    link: Mutex<Option<Link>>,
    stop: std::sync::atomic::AtomicBool,
    /// The active site, and the outbox's and addresses' state that follows it.
    site: SiteState,
    /// The Site Manager's settings for this machine, and who wants them.
    config: ConfigState,
    /// What the Site Manager sends down, and its commands running.
    down: DownState,
    /// Moving a WebSocket link to QUIC, and the pings.
    upgrade: UpgradeState,
    /// Live streams over the link (idn-link.md §L.9.3).
    streams: crate::machine::streams::Streams,
    /// Large files over the link (idn-link.md §L.9.2).
    files: Arc<crate::machine::files::NodeFiles>,
    /// One way of a link test runs now (idn-link.md §L.4.9): a second at once is refused.
    link_test: std::sync::atomic::AtomicBool,
    /// The number of the waiting join that asks now (each new one takes over).
    waiting_join: std::sync::atomic::AtomicU64,
    /// Held while the waiting join's file is written or removed.
    waiting_file: Mutex<()>,
}

/// The active site ([`Shared::site`]).
struct SiteState {
    /// The active site with link addresses, as last looked at.
    now: Mutex<Option<LinkSite>>,
    /// Held through each [`LinkClient::refresh_site`].
    refreshing: Mutex<()>,
    /// The outbox still holds items queued for another site (they couldn't be deleted
    /// when the site changed): nothing is sent from it until they are gone.
    outbox_foreign: std::sync::atomic::AtomicBool,
    /// While the outbox waits for a new active site that can't be read: the last item (its
    /// sequence number) queued for the site before. What came later is the new site's.
    /// Kept in the outbox's note too, so a restart meanwhile doesn't forget it.
    outbox_upto: Mutex<Option<u64>>,
    /// What keeps the outbox from following the active site, each said once.
    outbox_said: idn_common::log::Troubles,
    /// The active site couldn't be read at the last look (said once): the link stays as it
    /// is, or ends when it is another site's, and the outbox is kept, until it reads again.
    unread: std::sync::atomic::AtomicBool,
    /// It couldn't be read when this client started, and hasn't been since: whether it is
    /// still the site of the last run is told by the outbox's note at the first read.
    unread_since_start: std::sync::atomic::AtomicBool,
    /// The address the link in use was reached at (a QUIC link a WebSocket link moved
    /// to: the WebSocket's); kept beside the Site Manager's new list (idn-link.md §L.4.5).
    url_now: Mutex<Option<String>>,
    /// The Site Manager's latest addresses still to keep in a slot, and held while they
    /// are kept ([`LinkClient::apply_config`]).
    urls_to_keep: Mutex<Option<(String, Vec<String>)>>,
    urls_keeping: Mutex<()>,
    /// Held while a revocation list is kept in a slot ([`LinkClient::apply_config`]).
    crl_keeping: Mutex<()>,
}

/// The Site Manager's settings for this machine ([`Shared::config`]).
struct ConfigState {
    /// The latest (idn-node.md §N.44).
    now: Mutex<serde_json::Value>,
    /// Who wants them.
    on_config: Mutex<Option<OnConfig>>,
    /// What the site's tokens are checked with, from its settings' `options`
    /// (idn-link.md §L.4.8): for a machine with no trust connection to the site.
    keys: Mutex<Option<idn_web::SiteKeys>>,
    /// Held while the settings are handed to `on_config` and while a site change clears
    /// them for `on_site`: one at a time, so a late hand-over of the last site's settings
    /// can't follow the change and put them back.
    one: Mutex<()>,
    /// Called when the active site changes (another, or none).
    on_site: Mutex<Option<OnSite>>,
}

/// What the Site Manager sends down ([`Shared::down`]).
struct DownState {
    /// Takes what the Site Manager sends down (local MQTT, idn-site-manager.md §SM.6.4).
    taker: Mutex<Option<Downlink>>,
    /// A taker for what is sent down is coming (the local MQTT endpoint is on in the
    /// machine's settings and not started yet): items sent down meanwhile wait for it.
    expected: std::sync::atomic::AtomicBool,
    /// A taker was set, or none is coming after all.
    set: Notify,
    /// Ids of items taken lately (the Site Manager sends again after a lost answer).
    seen: Mutex<std::collections::VecDeque<[u8; 16]>>,
    /// Ids of items being handed over now (claimed at the duplicate check, until taken or
    /// not): the same item sent again meanwhile isn't handed over a second time.
    claims: Mutex<std::collections::HashSet<[u8; 16]>>,
    /// Commands running now, by id, with whoever waits for the same command's answer.
    running: Mutex<HashMap<[u8; 16], Vec<Answering>>>,
}

/// Moving to QUIC ([`Shared::upgrade`]).
struct UpgradeState {
    /// The Site Manager's latest QUIC offer on this WebSocket link (idn-link.md §L.4.4).
    offer: tokio::sync::watch::Sender<Option<Offer>>,
    /// When QUIC is tried again; kept from one link to the next.
    retry: Mutex<Retry>,
    /// Seconds between pings (the offer's timings say).
    ping_s: std::sync::atomic::AtomicU64,
    /// Held while a batch is on its way: a move to QUIC waits for its answer.
    sending: tokio::sync::Mutex<()>,
    /// A door with no room for the site's address (`idn://`): QUIC tried again soon a
    /// few times ([`crate::busy`]); kept from one link to the next.
    busy: Mutex<crate::busy::Busy>,
    /// The last QUIC link's hello ended as the door's busy close.
    hello_busy: std::sync::atomic::AtomicBool,
}

type Downlink = Arc<dyn Fn(&Item) -> bool + Send + Sync>;
type OnConfig = Arc<dyn Fn(&serde_json::Value) + Send + Sync>;
type OnSite = Arc<dyn Fn() + Send + Sync>;

/// The Node's link to its Site Manager. Cheap to clone.
#[derive(Clone)]
pub struct LinkClient(Arc<Shared>);

/// A [`LinkClient`] that doesn't keep it alive ([`LinkClient::downgrade`]).
#[derive(Clone)]
pub struct WeakLinkClient(std::sync::Weak<Shared>);

impl WeakLinkClient {
    /// The client, while something still holds it.
    pub fn upgrade(&self) -> Option<LinkClient> {
        self.0.upgrade().map(LinkClient)
    }
}

use idn_common::text::base64 as b64;

fn unb64(s: &str) -> io::Result<Vec<u8>> {
    idn_common::text::unbase64(s.as_bytes()).ok_or_else(|| err("bad base64"))
}

impl LinkClient {
    /// Opens the machine's state and starts the link (it waits until the machine has
    /// an active site with link addresses).
    pub fn start(cfg: LinkConfig) -> io::Result<LinkClient> {
        std::fs::create_dir_all(&cfg.state_dir)?;
        let sites: Arc<dyn SiteStore> = match &cfg.sites {
            Some(s) => s.clone(),
            None => Arc::new(crate::machine::sites::Standalone::open(&cfg.state_dir)?),
        };
        let (mut outbox, outbox_aside) = Outbox::open_or_new(&cfg.state_dir.join("outbox.redb"))?;
        if let Some(a) = &outbox_aside {
            idn_open_protocol::log::log(&format!(
                "link: the outbox was damaged ({}): set aside as {} with what was waiting in it, and a new one begun",
                a.error,
                a.file.display()
            ));
            site::outbox_begun_anew(&cfg.state_dir);
        }
        let settings = match &cfg.settings {
            Some(s) => s.clone(),
            None => own_settings(&cfg.state_dir).unwrap_or_else(|| {
                outbox.max_bytes = limit_unread(outbox.bytes());
                Default::default()
            }),
        };
        // The machine's own limit (`[outbox] max_mb` in node.toml), at least 16 MB.
        if let Some(mb) = settings.outbox.and_then(|o| o.max_mb) {
            outbox.max_bytes = mb.max(16) << 20;
        }
        // The local MQTT endpoint on: what is sent down waits for it to start (the link
        // connects first, and a `to/` message the Site Manager kept while the Node was
        // stopped came at once, was answered "nothing takes it" and was dropped there).
        let downlink_expected = settings.mqtt.is_some_and(|m| m.enabled);
        // (One that can't be read now: no link yet, and what is queued stays for it; the
        // look every 2 s takes it up.)
        let (active, unread) = match sites.active_checked() {
            Ok(s) => (s, None),
            Err(e) => (None, Some(e)),
        };
        let site = linked(active.clone());
        let (tx, rx) = mpsc::channel(64);
        let files = Arc::new(crate::machine::files::NodeFiles::new(
            &cfg.state_dir,
            settings.files.as_ref(),
        ));
        let node = LinkClient(Arc::new(Shared {
            status: Mutex::new(Status {
                enrolled: site.is_some(),
                // The machine's own name, whatever a token named it (that is the
                // enrolment's label, kept at the Site Manager).
                name: cfg.name.clone(),
                site: site.as_ref().and_then(site_id),
                ..Default::default()
            }),
            cfg,
            sites,
            outbox,
            outbox_aside,
            wake: Notify::new(),
            kick: Notify::new(),
            commands: tx,
            commands_rx: Mutex::new(Some(rx)),
            link: Mutex::new(None),
            stop: Default::default(),
            site: SiteState {
                now: Mutex::new(site.clone()),
                refreshing: Mutex::new(()),
                // (Until the outbox has followed the active site: not known yet whose
                // items it holds.)
                outbox_foreign: unread.is_some().into(),
                outbox_upto: Mutex::new(None),
                outbox_said: Default::default(),
                unread: Default::default(),
                unread_since_start: unread.is_some().into(),
                url_now: Mutex::new(None),
                urls_to_keep: Mutex::new(None),
                urls_keeping: Mutex::new(()),
                crl_keeping: Mutex::new(()),
            },
            config: ConfigState {
                now: Mutex::new(serde_json::Value::Null),
                on_config: Mutex::new(None),
                keys: Mutex::new(None),
                one: Mutex::new(()),
                on_site: Mutex::new(None),
            },
            down: DownState {
                taker: Mutex::new(None),
                expected: downlink_expected.into(),
                set: Notify::new(),
                seen: Mutex::new(std::collections::VecDeque::new()),
                claims: Mutex::new(std::collections::HashSet::new()),
                running: Mutex::new(HashMap::new()),
            },
            upgrade: UpgradeState {
                offer: tokio::sync::watch::channel(None).0,
                retry: Mutex::new(Retry::new(&LinkTimings::default())),
                ping_s: LinkTimings::default().ping_s.into(),
                sending: tokio::sync::Mutex::new(()),
                busy: Mutex::default(),
                hello_busy: Default::default(),
            },
            streams: Default::default(),
            files,
            link_test: Default::default(),
            waiting_join: Default::default(),
            waiting_file: Mutex::new(()),
        }));
        match unread {
            None => node.follow_outbox(active.as_ref()),
            Some(e) => node.site_unread(&e),
        }
        // Copies in `files/out/` no offer in the outbox is for, and that the Site Manager
        // can't be about to fetch (the Node stopped half-way through keeping one, or long
        // ago).
        node.0.files.sweep_out(|| node.queued_files());
        // The Site Manager's file offers fetched while the client lives.
        {
            let weak = Arc::downgrade(&node.0);
            runtime().spawn(crate::machine::files::run(move || {
                weak.upgrade().map(LinkClient)
            }));
        }
        // Leaving the active site (however it is left): its Site Manager told first.
        {
            let weak = Arc::downgrade(&node.0);
            node.0.sites.set_on_leave(Arc::new(move || {
                if let Some(shared) = weak.upgrade() {
                    LinkClient(shared).tell_leaving();
                }
            }));
        }
        // A waiting token join, ended by the Node's join by code, switch or leave.
        {
            let weak = Arc::downgrade(&node.0);
            node.0.sites.set_cancel_join(Arc::new(move || {
                if let Some(shared) = weak.upgrade() {
                    LinkClient(shared).cancel_waiting();
                }
            }));
        }
        // The link's state for the Node's status and its sites (§N.43.1).
        {
            let weak = Arc::downgrade(&node.0);
            node.0.sites.set_link_state(Arc::new(move || {
                let shared = weak.upgrade()?;
                let slot = shared.site.now.lock_ok().as_ref().map(|s| s.slot.clone())?;
                let st = shared.status.lock_ok();
                Some(crate::machine::sites::LinkNow {
                    slot,
                    connected: st.connected,
                    transport: st.transport,
                    error: if st.connected {
                        None
                    } else {
                        st.last_error.clone()
                    },
                })
            }));
        }
        node.take_up_waiting();
        let n = node.clone();
        runtime().spawn(async move { n.run().await });
        // The active site looked at now and then: a switch, join or leave made on the
        // Node (its panel, its API, the command line) moves the link with it.
        let weak = Arc::downgrade(&node.0);
        runtime().spawn(async move {
            loop {
                tokio::time::sleep(SITE_LOOK).await;
                let Some(shared) = weak.upgrade() else { return };
                let me = LinkClient(shared);
                if me.stopped() {
                    return;
                }
                // (Refused a thread: looked at again the next time round.)
                let _ =
                    crate::blocking::run("looking at the active site", move || me.refresh_site())
                        .await;
            }
        });
        Ok(node)
    }

    /// The damaged outbox this start set aside, if it did: what was waiting in it isn't
    /// sent.
    pub fn outbox_set_aside(&self) -> Option<&crate::store::SetAside> {
        self.0.outbox_aside.as_ref()
    }

    /// Called whenever the active site changes (another, or none): the pushed settings
    /// and what follows from them are the new site's.
    pub fn set_on_site(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.0.config.on_site.lock_ok() = Some(Arc::new(f));
    }

    /// The Node's sites (its core, or the link's own store without a Node): the Node's
    /// part of the settings document goes through it (§N.45).
    pub fn sites(&self) -> Arc<dyn SiteStore> {
        self.0.sites.clone()
    }

    /// The active site's slot (`site-N`), when the link has one.
    pub fn site_slot(&self) -> Option<String> {
        self.0.site.now.lock_ok().as_ref().map(|s| s.slot.clone())
    }

    /// Where items the Site Manager sends down go (the local MQTT bridge).
    pub fn set_downlink(&self, f: impl Fn(&Item) -> bool + Send + Sync + 'static) {
        *self.0.down.taker.lock_ok() = Some(Arc::new(f));
        self.0.down.set.notify_waiters();
    }

    /// No taker for what is sent down is coming after all (the local MQTT endpoint
    /// couldn't start): items waiting for one are answered that nothing takes them.
    pub fn no_downlink(&self) {
        self.0
            .down
            .expected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.0.down.set.notify_waiters();
    }

    /// The machine's name now, as it is offered to its active site.
    pub fn machine_name(&self) -> String {
        self.name_offered(self.0.sites.machine_name()).name
    }

    /// The machine's name offered now at a hello to the site in `slot` ([`name_to_offer`]).
    /// The link's status says it from then on.
    pub(crate) fn name_in(&self, slot: &str) -> MachineName {
        let name = self.name_offered(self.0.sites.machine_name_in(slot));
        self.0.status.lock_ok().name = name.name.clone();
        name
    }

    /// The machine's name offered now as it joins the site whose CA has the fingerprint
    /// `ca_fingerprint` ([`name_to_offer`]).
    pub(crate) fn name_for(&self, ca_fingerprint: &[u8; 32]) -> MachineName {
        self.name_offered(self.0.sites.machine_name_for(ca_fingerprint))
    }

    /// `node`: the name the sites' store gives, if one is held there.
    fn name_offered(&self, node: Option<MachineName>) -> MachineName {
        let files = self.0.cfg.settings.as_ref().and_then(|s| s.name.as_deref());
        name_to_offer(node, files, &self.0.cfg.name)
    }

    /// The link's live streams: the cap, the services (idn-link.md §L.9.3).
    pub fn streams(&self) -> &crate::machine::streams::Streams {
        &self.0.streams
    }

    /// Large files over the link (idn-link.md §L.9.2): offered, received, kept.
    pub fn files(&self) -> &Arc<crate::machine::files::NodeFiles> {
        &self.0.files
    }

    /// The link while it is up.
    pub(crate) fn link_now(&self) -> Option<Link> {
        self.0.link.lock_ok().clone()
    }

    /// Whether [`LinkClient::stop`] was called.
    pub fn stopped(&self) -> bool {
        self.0.stop.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns once [`stop`](Self::stop) was called (at once if it already was).
    pub async fn wait_stopped(&self) {
        loop {
            let told = self.0.down.set.notified();
            tokio::pin!(told);
            // (Listening before the look: a stop between the two isn't missed.)
            told.as_mut().enable();
            if self.stopped() {
                return;
            }
            // (Told for other reasons too; looked at again now and then all the same.)
            let _ = tokio::time::timeout(Duration::from_secs(1), told).await;
        }
    }

    /// Stops the link (the outbox keeps what is waiting). A link that is up is closed
    /// properly first, so the Site Manager lists the machine offline at once rather than
    /// when the link times out: waited for up to [`CLOSE_WAIT`] (the Node is about to
    /// exit, and the close must be on the wire before it does).
    pub fn stop(&self) {
        self.0
            .stop
            .store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(l) = self.0.link.lock_ok().take() {
            idn_open_protocol::log::log("link: closed (the Node is stopping)");
            let (tx, rx) = std::sync::mpsc::channel();
            runtime().spawn(async move {
                l.close_sent(STOP_REASON, CLOSE_WAIT).await;
                let _ = tx.send(());
            });
            // (A std wait, not a runtime's: called from a runtime's thread too, a
            // dropped `Running` in the Node's own.)
            let _ = rx.recv_timeout(CLOSE_WAIT + Duration::from_millis(200));
        }
        self.0.kick.notify_one();
        self.0.down.set.notify_waiters();
    }

    /// Lets go of the outbox's database, after [`stop`](Self::stop): what is waiting
    /// stays in it for the next start, which can open it at once, in this process too.
    /// Anything queued on this client from now on is refused. What takes the items sent
    /// down (the local MQTT endpoint, with its own database) is let go too.
    pub fn close_outbox(&self) {
        *self.0.down.taker.lock_ok() = None;
        self.0.outbox.close();
    }

    /// A handle that doesn't keep the client alive.
    pub fn downgrade(&self) -> WeakLinkClient {
        WeakLinkClient(Arc::downgrade(&self.0))
    }

    /// Lets go of everything handed to the client that may hold it in turn, after
    /// [`stop`](Self::stop): what takes the pushed settings and a site change, what takes
    /// the items sent down, a host's stream services, the commands not taken. Without
    /// it a stopped client and what it was given kept each other in memory for the life
    /// of the process.
    pub fn let_go(&self) {
        *self.0.config.on_config.lock_ok() = None;
        *self.0.config.on_site.lock_ok() = None;
        *self.0.down.taker.lock_ok() = None;
        *self.0.commands_rx.lock_ok() = None;
        self.0.streams.let_go();
    }

    /// The ids of the files the outbox's offers name.
    fn queued_files(&self) -> io::Result<HashSet<String>> {
        let offers = self.0.outbox.items_of(wire::OP_FILE)?;
        Ok(offers
            .iter()
            .filter_map(crate::machine::files::offer_id)
            .collect())
    }

    fn drop_link(&self, why: &str) {
        if let Some(l) = self.0.link.lock_ok().take() {
            l.close(why);
        }
    }

    /// The first items waiting in the outbox.
    #[cfg(test)]
    pub(crate) fn queued_items(&self) -> Vec<Item> {
        let items = self.0.outbox.peek(0, 100).unwrap();
        items.into_iter().map(|(_, it)| it).collect()
    }

    pub(crate) fn queue(&self, it: Item) -> io::Result<String> {
        if !wire::valid_kind(&it.kind) {
            return Err(idn_common::err::invalid_input(
                "type: lower-case letters, digits, '.', '-', '_'; at most 128",
            ));
        }
        if it.payload.len() > wire::MAX_PAYLOAD {
            return Err(idn_common::err::invalid_input("payload over 16 MiB"));
        }
        let id = it.id_hex();
        let r = self.0.outbox.push(&it);
        // File offers dropped over `max_mb` (by this push or another's): their copies go.
        for f in self.0.outbox.take_dropped_files() {
            self.0.files.offer_settled(&f);
        }
        r?;
        self.0.wake.notify_one();
        Ok(id)
    }

    /// Queues a message for the Site Manager (idn-link.md §L.6.1); returns its id once it is on disk.
    pub fn send(&self, kind: &str, payload: Vec<u8>) -> io::Result<String> {
        self.queue(Item::new(wire::OP_MESSAGE, kind, payload))
    }

    /// Queues values (idn-link.md §L.6.2).
    pub fn send_values(&self, values: &[Value]) -> io::Result<String> {
        let now = wire::now_ms();
        let v: Vec<Value> = values
            .iter()
            .map(|v| Value {
                time_ms: if v.time_ms == 0 { now } else { v.time_ms },
                ..v.clone()
            })
            .collect();
        self.queue(Item::new(
            wire::OP_VALUES,
            "values",
            serde_json::to_vec(&v).map_err(err)?,
        ))
    }

    /// Queues a file inside its item (at most 16 MiB); [`Self::files`] offers larger ones
    /// for the Site Manager to fetch (idn-link.md §L.9.2).
    pub fn send_file(&self, name: &str, bytes: Vec<u8>) -> io::Result<String> {
        let mut it = Item::new(wire::OP_FILE, "file", bytes);
        it.kind = format!("file.{}", sanitize(name));
        if !wire::valid_kind(&it.kind) {
            it.kind = "file".into();
        }
        self.queue(it)
    }

    /// Opens a screen stream to the Site Manager for a remote-support session
    /// (idn-site-manager.md §SM.10.3): the first item carries the session id, then the caller writes encoded
    /// pictures on the returned [`transport::Send`] until it drops. The link must be up.
    pub async fn open_screen(
        &self,
        session: &str,
    ) -> io::Result<(transport::Send, transport::Recv)> {
        let link = self
            .0
            .link
            .lock_ok()
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?;
        let (mut s, r) = link.open().await?;
        let it = Item::new(wire::OP_SCREEN, "screen", session.as_bytes().to_vec());
        wire::write_item(&mut s, &it).await?;
        Ok((s, r))
    }

    /// A request about the link itself (op `OP_LINK`), answered by the Site Manager's
    /// link (direct links, idn-link.md §L.4.6): (status, payload). The link must be up.
    pub async fn link_ask(
        &self,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let link = self
            .0
            .link
            .lock_ok()
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?;
        ask(&link, &Item::new(wire::OP_LINK, kind, payload), timeout).await
    }

    /// [`link_ask`](Self::link_ask) of the site in `slot`, waiting for the answer (from a
    /// thread outside any runtime): `NotConnected` when the link is another site's.
    pub fn ask_site(
        &self,
        slot: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        if self.site_slot().as_deref() != Some(slot) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the link is another site's",
            ));
        }
        runtime().block_on(self.link_ask(kind, payload, timeout))
    }

    /// The STUN servers of the Site Manager's last offer (none: no offer yet, or none set).
    pub fn stun_servers(&self) -> Vec<String> {
        self.0
            .upgrade
            .offer
            .borrow()
            .as_ref()
            .map(|o| o.stun.clone())
            .unwrap_or_default()
    }

    /// Asks the Site Manager (the application server behind it) and waits for the
    /// answer: not queued, so the link must be up. Returns (ok, payload).
    pub fn request(
        &self,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(bool, Vec<u8>)> {
        let link = self
            .0
            .link
            .lock_ok()
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "not connected"))?;
        let it = Item::new(wire::OP_REQUEST, kind, payload);
        let (st, p) = runtime().block_on(async move { ask(&link, &it, timeout).await })?;
        Ok((st == wire::ST_OK, p))
    }

    /// The requests from the Site Manager, for the machine's program (taken once).
    pub fn commands(&self) -> Option<mpsc::Receiver<Command>> {
        self.0.commands_rx.lock_ok().take()
    }

    /// What the link is doing now.
    pub fn status(&self) -> Status {
        let mut s = self.0.status.lock_ok().clone();
        s.queued = self.0.outbox.len().unwrap_or(0);
        s.dropped = self.0.outbox.dropped();
        s.queued_bytes = self.0.outbox.bytes();
        s.limit_bytes = self.0.outbox.max_bytes;
        s
    }

    /// The tags the site gave this machine.
    pub fn tags(&self) -> BTreeMap<String, String> {
        self.0
            .site
            .now
            .lock_ok()
            .as_ref()
            .map(|s| s.tags.clone())
            .unwrap_or_default()
    }

    fn set_error(&self, e: impl std::fmt::Display) {
        let mut st = self.0.status.lock_ok();
        st.last_error = Some(e.to_string());
        st.connected = false;
        st.transport = None;
    }
}

/// The name a join or a hello offers: the Node's (`node`), a default said to be one;
/// without a Node, the one in the machine's own files (`files`), else the one the link
/// started with (`started`). Blank ones don't count. (The files' name, as read at the
/// start, was offered as set on purpose where the Node's was a default: the name one site
/// had given the machine went to the next site.)
fn name_to_offer(node: Option<MachineName>, files: Option<&str>, started: &str) -> MachineName {
    let given = |n: &str| Some(n.trim().to_owned()).filter(|n| !n.is_empty());
    if let Some(n) = node
        && let Some(name) = given(&n.name)
    {
        return MachineName { name, set: n.set };
    }
    MachineName {
        name: files.and_then(given).unwrap_or_else(|| started.to_owned()),
        set: true,
    }
}

/// The active site, when the link can reach it (it has link addresses).
fn linked(site: Option<LinkSite>) -> Option<LinkSite> {
    site.filter(|s| !s.urls.is_empty())
}

/// The site's CA fingerprint.
fn site_id(site: &LinkSite) -> Option<String> {
    let der = site.ca.clone();
    let spki = idn_open_protocol::trust::pki::Anchor::new(der)
        .ok()?
        .ca_der_spki()
        .ok()?;
    Some(idn_open_protocol::trust::pki::key_fingerprint(&spki))
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .take(100)
        .collect()
}

/// A request on the link, answered: (status, payload). Every exchange of one item and
/// its answer goes through here (a request, a ping, the hello, a join), so none waits
/// without a limit: one stream opened, the item written, the send side shut, the answer
/// read, all within `timeout` (`TimedOut` past it).
async fn ask(link: &Link, it: &Item, timeout: Duration) -> io::Result<(u8, Vec<u8>)> {
    tokio::time::timeout(timeout, async {
        let (mut s, mut r) = link.open().await?;
        wire::write_item(&mut s, it).await?;
        tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
        wire::read_answer(&mut r).await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))?
}

/// Connects to the first address that answers: QUIC (`idn://`) first, briefly, then the
/// WebSocket (`wss://`, `ws://`). `name`: the site's name, sent over QUIC
/// ([`crate::tls::site_name`]).
pub async fn connect_any(
    urls: &[String],
    tls: rustls::ClientConfig,
    name: &str,
) -> io::Result<Link> {
    connect_any_at(urls, tls, name).await.map(|r| r.link)
}

/// What [`connect_any_at`] reached.
pub struct Reached {
    /// The link.
    pub link: Link,
    /// The address that answered.
    pub url: String,
    /// QUIC was tried and a door had no room ([`crate::busy`]): worth trying again soon.
    pub quic_busy: bool,
}

/// [`connect_any`], with the address that answered and whether QUIC's door was busy.
pub async fn connect_any_at(
    urls: &[String],
    tls: rustls::ClientConfig,
    name: &str,
) -> io::Result<Reached> {
    let mut last = err("the site has no address");
    let mut quic_busy = false;
    for u in urls.iter().filter(|u| u.starts_with("idn://")) {
        match tokio::time::timeout(
            QUIC_FIRST,
            transport::connect_quic(&u[6..], tls.clone(), name),
        )
        .await
        {
            Ok(Ok(link)) => {
                return Ok(Reached {
                    link,
                    url: u.clone(),
                    quic_busy,
                });
            }
            Ok(Err(e)) => {
                quic_busy |= crate::busy::classify(&e) == crate::busy::Attempt::Busy;
                last = e;
            }
            Err(_) => last = err(format!("{u}: no answer in 2 s")),
        }
    }
    for u in urls
        .iter()
        .filter(|u| u.starts_with("ws://") || u.starts_with("wss://"))
    {
        match transport::connect_ws(u, tls.clone()).await {
            Ok(link) => {
                return Ok(Reached {
                    link,
                    url: u.clone(),
                    quic_busy,
                });
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// An item's id as the logs show it: its first 8 hex digits.
fn short_id(id: &[u8; 16]) -> String {
    idn_common::hex::hex(&id[..4])
}

#[cfg(test)]
mod tests;
