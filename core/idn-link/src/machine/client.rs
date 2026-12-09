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

use crate::machine::sites::{Joined, LinkSite, SiteStore};
use crate::punch::{self, LinkTimings, Offer, Retry};
use crate::store::Outbox;
use crate::transport::{self, Link};
use crate::wire::{self, Item};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use idn_open_protocol::trust::SiteOptions;
use idn_open_protocol::trust::pki::DeviceCreds;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{Notify, mpsc, oneshot};

/// Items sent together on one stream, in order.
const BATCH: usize = 64;
const BATCH_BYTES: usize = 4 << 20;
/// How long the Node's program has to answer a request from the Site Manager: under the
/// Site Manager's own 60 s wait, so its answer (not a cut connection) is what arrives; it
/// was 30 s, under an action's own 60 s and SQL's 40 s (deep bug run 2026-11-09).
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(55);
/// A screen session's start (`remote.screen.start`): the person at the machine may be
/// asked first ((the Node's remote-support ask wait)), then the capture opens.
pub const SCREEN_START_TIMEOUT: Duration = Duration::from_secs(80);
/// How often the active site is looked at (a switch, join or leave made elsewhere).
const SITE_LOOK: Duration = Duration::from_secs(2);
/// The outbox's note of the site its items were queued for.
const OUTBOX_SITE: &str = "outbox.site";
/// The link request telling the Site Manager this machine leaves its site (§N.43.3).
pub const LEAVE: &str = "idn.link.leave";
/// How long leaving waits for the Site Manager's answer to [`LEAVE`].
pub const LEAVE_WAIT: Duration = Duration::from_secs(3);
/// While on the WebSocket, QUIC is tried again after the first of these, the wait
/// doubling up to the last (`IDN_LINK_QUIC_RETRY_S`, idn-link.md §L.4.3).
const QUIC_RECHECK_FIRST: Duration = Duration::from_secs(10);
const QUIC_RETRY_DEFAULT: Duration = Duration::from_secs(300);
const QUIC_RETRY_RANGE: (u64, u64) = (10, 3600);

/// The longest wait between QUIC tries while on the WebSocket: `IDN_LINK_QUIC_RETRY_S`
/// (seconds, 10-3600) or [`QUIC_RETRY_DEFAULT`].
fn quic_retry_max() -> Duration {
    quic_retry_from(idn_common::switches::value("IDN_LINK_QUIC_RETRY_S").as_deref())
}

fn quic_retry_from(v: Option<&str>) -> Duration {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|s| Duration::from_secs(s.clamp(QUIC_RETRY_RANGE.0, QUIC_RETRY_RANGE.1)))
        .unwrap_or(QUIC_RETRY_DEFAULT)
}

/// The wait before QUIC try `n` (0: the first) while on the WebSocket: 10 s, doubling,
/// at most `max`. A try missed while the network came back is made again within seconds.
fn quic_recheck_wait(n: u32, max: Duration) -> Duration {
    QUIC_RECHECK_FIRST
        .saturating_mul(1u32 << n.min(16))
        .min(max)
}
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
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("idn-link")
            .enable_all()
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

/// A standalone machine's settings: its `node.toml`, if any (unreadable: the defaults,
/// logged).
fn own_settings(state: &std::path::Path) -> crate::config::Settings {
    let path = state.join("node.toml");
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).unwrap_or_else(|e| {
            idn_open_protocol::log::log(&format!("link: {}: {e}", path.display()));
            Default::default()
        }),
        Err(_) => Default::default(),
    }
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
    reply: oneshot::Sender<(u8, Vec<u8>)>,
}

impl Command {
    /// `ok`: the answer's payload; otherwise the payload says why it failed.
    pub fn answer(self, ok: bool, payload: Vec<u8>) {
        let _ = self
            .reply
            .send((if ok { wire::ST_OK } else { wire::ST_ERROR }, payload));
    }

    /// Nobody waits for the answer any more (the Node gave up on it, [`ANSWER_TIMEOUT`]):
    /// not to be run — the Site Manager was told it didn't happen in time (deep bug run
    /// 2026-11-09: a queued plant command ran minutes after its timeout).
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
}

/// Someone waiting for a running command's answer.
type Answering = oneshot::Sender<(u8, Vec<u8>)>;

struct Shared {
    cfg: LinkConfig,
    sites: Arc<dyn SiteStore>,
    outbox: Outbox,
    /// New items in the outbox.
    wake: Notify,
    /// The site changed (joined or left): reconnect.
    kick: Notify,
    /// The active site with link addresses, as last looked at.
    site: Mutex<Option<LinkSite>>,
    /// Held through each [`LinkClient::refresh_site`].
    refreshing: Mutex<()>,
    status: Mutex<Status>,
    commands: mpsc::Sender<Command>,
    commands_rx: Mutex<Option<mpsc::Receiver<Command>>>,
    link: Mutex<Option<Link>>,
    stop: std::sync::atomic::AtomicBool,
    /// Takes what the Site Manager sends down (local MQTT, idn-site-manager.md §SM.6.4); `false`: not taken.
    downlink: Mutex<Option<Downlink>>,
    /// A taker for what is sent down is coming (the local MQTT endpoint is on in the
    /// machine's settings and not started yet): items sent down meanwhile wait for it.
    downlink_expected: std::sync::atomic::AtomicBool,
    /// A taker was set, or none is coming after all.
    downlink_set: Notify,
    /// Ids of items taken lately (the Site Manager sends again after a lost answer).
    seen: Mutex<std::collections::VecDeque<[u8; 16]>>,
    /// Ids of items being handed over now (claimed at the duplicate check, until taken or
    /// not): the same item sent again meanwhile isn't handed over a second time.
    downlink_claims: Mutex<std::collections::HashSet<[u8; 16]>>,
    /// Commands running now, by id, with whoever waits for the same command's answer.
    running: Mutex<HashMap<[u8; 16], Vec<Answering>>>,
    /// The Site Manager's latest settings for this machine (idn-node.md §N.44), and who wants them.
    config: Mutex<serde_json::Value>,
    on_config: Mutex<Option<OnConfig>>,
    /// What the site's tokens are checked with, from its settings' `options`
    /// (idn-link.md §L.4.8): for a machine with no trust connection to the site.
    keys: Mutex<Option<idn_open_protocol::web::SiteKeys>>,
    /// Held while the settings are handed to `on_config` and while a site change clears
    /// them for `on_site`: one at a time, so a late hand-over of the last site's settings
    /// can't follow the change and put them back.
    config_one: Mutex<()>,
    /// Called when the active site changes (another, or none).
    on_site: Mutex<Option<OnSite>>,
    /// The Site Manager's latest QUIC offer on this WebSocket link (idn-link.md §L.4.4).
    offer: tokio::sync::watch::Sender<Option<Offer>>,
    /// When QUIC is tried again; kept from one link to the next.
    retry: Mutex<Retry>,
    /// Seconds between pings (the offer's timings say).
    ping_s: std::sync::atomic::AtomicU64,
    /// Held while a batch is on its way: a move to QUIC waits for its answer.
    sending: tokio::sync::Mutex<()>,
    /// Live streams over the link (idn-link.md §L.9.3).
    streams: crate::machine::streams::Streams,
    /// Large files over the link (idn-link.md §L.9.2).
    files: Arc<crate::machine::files::NodeFiles>,
    /// The address the link in use was reached at (a QUIC link a WebSocket link moved
    /// to: the WebSocket's); kept beside the Site Manager's new list (idn-link.md §L.4.5).
    url_now: Mutex<Option<String>>,
    /// The Site Manager's latest addresses still to keep in a slot, and held while they
    /// are kept ([`LinkClient::apply_config`]).
    urls_to_keep: Mutex<Option<(String, Vec<String>)>>,
    urls_keeping: Mutex<()>,
}

type Downlink = Arc<dyn Fn(&Item) -> bool + Send + Sync>;
type OnConfig = Arc<dyn Fn(&serde_json::Value) + Send + Sync>;
type OnSite = Arc<dyn Fn() + Send + Sync>;

/// The Node's link to its Site Manager. Cheap to clone.
#[derive(Clone)]
pub struct LinkClient(Arc<Shared>);

/// An item sent down being handed over ([`LinkClient::downlink`]): its claim goes when
/// this drops (taken, refused, not taken, or the stream gone).
struct DownlinkClaim<'a>(&'a LinkClient, [u8; 16]);

impl Drop for DownlinkClaim<'_> {
    fn drop(&mut self) {
        self.0.0.downlink_claims.lock_ok().remove(&self.1);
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
        let mut outbox = Outbox::open(&cfg.state_dir.join("outbox.redb"))?;
        let settings = cfg
            .settings
            .clone()
            .unwrap_or_else(|| own_settings(&cfg.state_dir));
        // The machine's own limit (`[outbox] max_mb` in node.toml), at least 16 MB.
        if let Some(mb) = settings.outbox.and_then(|o| o.max_mb) {
            outbox.max_bytes = mb.max(16) << 20;
        }
        // The local MQTT endpoint on: what is sent down waits for it to start (the link
        // connects first, and a `to/` message the Site Manager kept while the Node was
        // stopped came at once, was answered "nothing takes it" and was dropped there).
        let downlink_expected = settings.mqtt.is_some_and(|m| m.enabled);
        let site = linked(sites.active());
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
            wake: Notify::new(),
            kick: Notify::new(),
            site: Mutex::new(site.clone()),
            refreshing: Mutex::new(()),
            commands: tx,
            commands_rx: Mutex::new(Some(rx)),
            link: Mutex::new(None),
            stop: Default::default(),
            downlink: Mutex::new(None),
            downlink_expected: downlink_expected.into(),
            downlink_set: Notify::new(),
            seen: Mutex::new(std::collections::VecDeque::new()),
            downlink_claims: Mutex::new(std::collections::HashSet::new()),
            running: Mutex::new(HashMap::new()),
            config: Mutex::new(serde_json::Value::Null),
            on_config: Mutex::new(None),
            keys: Mutex::new(None),
            config_one: Mutex::new(()),
            on_site: Mutex::new(None),
            offer: tokio::sync::watch::channel(None).0,
            retry: Mutex::new(Retry::new(&LinkTimings::default())),
            ping_s: LinkTimings::default().ping_s.into(),
            sending: tokio::sync::Mutex::new(()),
            streams: Default::default(),
            files,
            url_now: Mutex::new(None),
            urls_to_keep: Mutex::new(None),
            urls_keeping: Mutex::new(()),
        }));
        node.follow_outbox(site.as_ref());
        // Copies in `files/out/` no offer in the outbox is for (the Node stopped between
        // keeping one and queueing its offer, or before deleting it once dropped).
        node.0.files.sweep_out(|| {
            node.0.outbox.items_of(wire::OP_FILE).map(|v| {
                v.iter()
                    .filter_map(crate::machine::files::offer_id)
                    .collect()
            })
        });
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
        // The link's state for the Node's status and its sites (§N.43.1).
        {
            let weak = Arc::downgrade(&node.0);
            node.0.sites.set_link_state(Arc::new(move || {
                let shared = weak.upgrade()?;
                let slot = shared.site.lock_ok().as_ref().map(|s| s.slot.clone())?;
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
                let _ = tokio::task::spawn_blocking(move || me.refresh_site()).await;
            }
        });
        Ok(node)
    }

    /// The active site looked at again: when it changed (another site, other addresses or
    /// certificates, or none), the link ends and starts again on it, the outbox follows
    /// ([`Self::follow_outbox`]) and whoever wants to know is told. A newer revocation list
    /// alone is just kept.
    pub fn refresh_site(&self) {
        // One at a time, from the read of the active site on: the 2 s refresh and a
        // join's or leave's, interleaved, put back the site read before the other's
        // change (and deleted the new site's outbox).
        let _one = self.0.refreshing.lock_ok();
        let now = linked(self.0.sites.active());
        let changed = {
            let mut cur = self.0.site.lock_ok();
            let changed = match (cur.as_ref(), now.as_ref()) {
                (Some(a), Some(b)) => !a.same_link(b),
                (None, None) => false,
                _ => true,
            };
            // A newer revocation list or new addresses: kept for the next connections,
            // the link as it is.
            if changed
                || cur.as_ref().map(|s| (&s.crl, &s.urls))
                    != now.as_ref().map(|s| (&s.crl, &s.urls))
            {
                *cur = now.clone();
            }
            changed
        };
        if !changed {
            return;
        }
        {
            let mut st = self.0.status.lock_ok();
            st.enrolled = now.is_some();
            st.site = now.as_ref().and_then(site_id);
            st.connected = false;
            st.transport = None;
            st.quic_via = None;
            st.quic_error = None;
            st.last_error = None;
        }
        idn_open_protocol::log::log(&match &now {
            Some(s) => format!(
                "link: the active site is {} ({})",
                s.slot,
                s.urls.join(", ")
            ),
            None => "link: no active site with link addresses: the link is off".to_owned(),
        });
        self.follow_outbox(now.as_ref());
        // The new site's settings arrive at its hello, whatever the last site's were.
        // (Under `config_one`: a hand-over of the last site's settings running now ends
        // first; one waiting reads them cleared.)
        {
            let _one = self.0.config_one.lock_ok();
            *self.0.config.lock_ok() = serde_json::Value::Null;
            *self.0.keys.lock_ok() = None;
            let f = self.0.on_site.lock_ok().clone();
            if let Some(f) = f {
                f();
            }
        }
        self.drop_link("the active site changed");
        self.0.kick.notify_one();
    }

    /// Whether `site` is still the active site's link (a session started for it).
    fn still_site(&self, site: &LinkSite) -> bool {
        self.0
            .site
            .lock_ok()
            .as_ref()
            .is_some_and(|s| s.same_link(site))
    }

    /// The outbox is the active site's: when the site its items were queued under (noted
    /// in `outbox.site`) is no longer the active one, they are deleted. Items queued while
    /// no site was active go to the next one.
    fn follow_outbox(&self, site: Option<&LinkSite>) {
        let id = site
            .and_then(|s| crate::machine::sites::ca_id(&s.ca))
            .unwrap_or_default();
        let path = self.0.cfg.state_dir.join(OUTBOX_SITE);
        let was = std::fs::read_to_string(&path)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default();
        if was == id {
            return;
        }
        if !was.is_empty() {
            let mut gone = 0usize;
            loop {
                match self.0.outbox.peek(0, 1000) {
                    Ok(b) if !b.is_empty() => {
                        let seqs: Vec<u64> = b.iter().map(|(s, _)| *s).collect();
                        if let Err(e) = self.0.outbox.remove_all(&seqs) {
                            idn_open_protocol::log::log(&format!("link: emptying the outbox: {e}"));
                            break;
                        }
                        // A file offer deleted: the copy kept for it in `files/out/` too.
                        for (_, it) in &b {
                            self.0.files.offer_settled(it);
                        }
                        gone += seqs.len();
                    }
                    Ok(_) => break,
                    Err(e) => {
                        idn_open_protocol::log::log(&format!("link: emptying the outbox: {e}"));
                        break;
                    }
                }
            }
            if gone > 0 {
                idn_open_protocol::log::log(&format!(
                    "link: {gone} item(s) in the outbox were for site {was}, no longer the active site: deleted"
                ));
            }
        }
        if let Err(e) = idn_common::fsutil::write_atomic(&path, id.as_bytes()) {
            idn_open_protocol::log::log(&format!("link: {}: {e}", path.display()));
        }
    }

    /// Joins the site a token names (idn-site-manager.md §SM.4.4): kept as a remembered site of the Node and made
    /// the active one (§N.43; the site active before stays remembered).
    pub fn enrol(&self, token_text: &str) -> io::Result<Status> {
        let token = crate::token::Token::decode(token_text)?;
        // Refused here, before the token is used (it is single use): a join the Node
        // would refuse after (a machine its site locked, one running its Site Manager, one
        // with no room for another site).
        self.0.sites.may_join(&token.ca_fingerprint)?;
        let me = self.clone();
        let joined = runtime().block_on(async move { me.join(&token).await })?;
        self.0.sites.join(&joined)?;
        self.refresh_site();
        Ok(self.status())
    }

    async fn join(&self, token: &crate::token::Token) -> io::Result<Joined> {
        let seen = Arc::new(Mutex::new(None));
        let tls = crate::tls::join_config(token.ca_fingerprint, seen.clone())?;
        let link = connect_any(&token.urls, tls).await?;
        let (mut s, mut r) = link.open().await?;
        let spki = self.0.sites.key().spki();
        let ca_der = seen
            .lock_ok()
            .clone()
            .ok_or_else(|| err("the Site Manager's CA wasn't seen"))?;
        let ca_spki = idn_open_protocol::trust::pki::Anchor::new(ca_der.clone())?.ca_der_spki()?;
        let body = serde_json::json!({
            "token": token.id_hex(),
            "name": self.0.cfg.name,
            "key": b64(&spki),
            "mac": b64(token.mac("device", &spki, &ca_spki)),
        });
        let it = Item::new(
            wire::OP_JOIN,
            "idn.join",
            serde_json::to_vec(&body).map_err(err)?,
        );
        wire::write_item(&mut s, &it).await?;
        let (status, answer) = wire::read_answer(&mut r).await?;
        link.close("joined");
        if status != wire::ST_OK {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("joining refused: {}", String::from_utf8_lossy(&answer)),
            ));
        }
        let a: serde_json::Value = serde_json::from_slice(&answer).map_err(err)?;
        let field = |k: &str| a.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
        // The Site Manager proves it knows the token too.
        let theirs = unb64(&field("mac"))?;
        if !crate::token::same(&theirs, &token.mac("authority", &spki, &ca_spki)) {
            return Err(err("the Site Manager's proof didn't match the token"));
        }
        let cert = unb64(&field("cert"))?;
        // The certificate must be for this key, from this CA.
        let info = idn_open_protocol::trust::pki::Anchor::new(ca_der.clone())?
            .verify_with(&cert, false)?;
        if info.fingerprint != self.0.sites.key().fingerprint() {
            return Err(err("the certificate isn't for this machine's key"));
        }
        let tags = a
            .get("tags")
            .and_then(|t| serde_json::from_value(t.clone()).ok())
            .unwrap_or_default();
        Ok(Joined {
            urls: token.urls.clone(),
            ca: ca_der,
            cert,
            crl: unb64(&field("crl")).unwrap_or_default(),
            name: info.name,
            site_name: Some(field("site")).filter(|s| !s.is_empty()),
            tags,
        })
    }

    /// Leaves the active site (the Node forgets it, §N.43.3; the Site Manager told first
    /// when connected) and ends the link.
    pub fn leave(&self) -> io::Result<()> {
        self.0.sites.leave()?;
        self.refresh_site();
        Ok(())
    }

    /// Tells the Site Manager this machine leaves its site (`idn.link.leave`, a link
    /// request: it drops the machine from its list), when the link is up; waits at most
    /// [`LEAVE_WAIT`] for its answer. Called by the site store just before the active site
    /// is left; never in the way of leaving.
    fn tell_leaving(&self) {
        let Some(link) = self.0.link.lock_ok().clone() else {
            idn_open_protocol::log::log(
                "link: leaving the site while not connected: its Site Manager isn't told (it shows the machine offline)",
            );
            return;
        };
        let it = Item::new(wire::OP_LINK, LEAVE, b"{}".to_vec());
        let (tx, rx) = std::sync::mpsc::channel();
        // (On a thread of its own: the caller may be on a runtime's thread.)
        let spawned = std::thread::Builder::new()
            .name("idn-link-leave".into())
            .spawn(move || {
                let r = runtime().block_on(async move { ask(&link, &it, LEAVE_WAIT).await });
                let _ = tx.send(r);
            });
        if spawned.is_err() {
            return;
        }
        let said = match rx.recv_timeout(LEAVE_WAIT + Duration::from_secs(1)) {
            Ok(Ok((wire::ST_OK, _))) => "told".to_owned(),
            Ok(Ok((st, p))) => format!(
                "it answered {st} ({})",
                String::from_utf8_lossy(&p)
                    .chars()
                    .take(200)
                    .collect::<String>()
            ),
            Ok(Err(e)) => format!("not told: {e}"),
            Err(_) => "no answer in time".to_owned(),
        };
        idn_open_protocol::log::log(&format!("link: leaving the site: its Site Manager {said}"));
    }

    /// Called whenever the active site changes (another, or none): the pushed settings
    /// and what follows from them are the new site's.
    pub fn set_on_site(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.0.on_site.lock_ok() = Some(Arc::new(f));
    }

    /// The Node's sites (its core, or the link's own store without a Node): the Node's
    /// part of the settings document goes through it (§N.45).
    pub fn sites(&self) -> Arc<dyn SiteStore> {
        self.0.sites.clone()
    }

    /// The active site's slot (`site-N`), when the link has one.
    pub fn site_slot(&self) -> Option<String> {
        self.0.site.lock_ok().as_ref().map(|s| s.slot.clone())
    }

    /// Where items the Site Manager sends down go (the local MQTT bridge).
    pub fn set_downlink(&self, f: impl Fn(&Item) -> bool + Send + Sync + 'static) {
        *self.0.downlink.lock_ok() = Some(Arc::new(f));
        self.0.downlink_set.notify_waiters();
    }

    /// No taker for what is sent down is coming after all (the local MQTT endpoint
    /// couldn't start): items waiting for one are answered that nothing takes them.
    pub fn no_downlink(&self) {
        self.0
            .downlink_expected
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.0.downlink_set.notify_waiters();
    }

    /// Called with the Site Manager's settings for this machine whenever they change.
    pub fn set_on_config(&self, f: impl Fn(&serde_json::Value) + Send + Sync + 'static) {
        let f: OnConfig = Arc::new(f);
        let now = self.0.config.lock_ok().clone();
        if !now.is_null() {
            f(&now);
        }
        *self.0.on_config.lock_ok() = Some(f);
    }

    /// Settings the active site's Site Manager pushed another way (the machine's LAN
    /// trust connection: `site_settings`, idn-node.md §N.45): the same settings as its
    /// link's (`modules`, `remote_unattended`; no revocation list, addresses or options:
    /// the trust connection carries those itself), handed to whoever wants them on a
    /// change, as the link's are. `{}`: the site's are gone (the machine left it).
    pub fn take_settings(&self, settings: serde_json::Value) {
        let changed = {
            let mut c = self.0.config.lock_ok();
            let changed = *c != settings;
            *c = settings;
            changed
        };
        if changed {
            self.hand_over_config();
        }
    }

    /// Hands the latest settings to `on_config`, if set.
    fn hand_over_config(&self) {
        let Some(f) = self.0.on_config.lock_ok().clone() else {
            return;
        };
        // On a thread of its own, the latest settings, one at a time: a reload restarts
        // modules and waits for the outbox's disk, and ran on one of the link's two
        // runtime threads (bug run 2026-11-25).
        let me = self.0.clone();
        let _ = std::thread::Builder::new()
            .name("idn-config".into())
            .spawn(move || {
                let _one = me.config_one.lock_ok();
                let latest = me.config.lock_ok().clone();
                f(&latest);
            });
    }

    /// The Site Manager's latest settings for this machine.
    pub fn site_config(&self) -> serde_json::Value {
        self.0.config.lock_ok().clone()
    }

    /// What the site's tokens are checked with, as its link last said (the CA, the site,
    /// this machine, the site's options): for a machine with no trust connection to the
    /// site, e.g. one joined by token from elsewhere. `None` until the first settings come.
    pub fn site_keys(&self) -> Option<idn_open_protocol::web::SiteKeys> {
        self.0.keys.lock_ok().clone()
    }

    /// The machine's name the link runs with (its hello's): its own, set at the start.
    pub fn machine_name(&self) -> String {
        self.0.cfg.name.clone()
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
        self.0.downlink_set.notify_waiters();
    }

    fn drop_link(&self, why: &str) {
        if let Some(l) = self.0.link.lock_ok().take() {
            l.close(why);
        }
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

    /// The STUN servers of the Site Manager's last offer (none: no offer yet, or none set).
    pub fn stun_servers(&self) -> Vec<String> {
        self.0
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
        runtime().block_on(async move {
            let work = async {
                let (mut s, mut r) = link.open().await?;
                wire::write_item(&mut s, &it).await?;
                tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
                wire::read_answer(&mut r).await
            };
            let (st, p) = tokio::time::timeout(timeout, work)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no answer in time"))??;
            Ok((st == wire::ST_OK, p))
        })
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

    async fn run(self) {
        // 1 s doubling to 30 s while it keeps failing; each wait up to a quarter shorter at
        // random, so the machines a restarted Site Manager dropped don't all come back in
        // the same instant.
        let mut backoff =
            Backoff::new(Duration::from_secs(1), Duration::from_secs(30)).jitter(0.25);
        // A QUIC link a WebSocket link moved to, how it was reached, and for which site
        // (its certificates too: a re-join by token gives a new one).
        let mut next: Option<(Link, &'static str, LinkSite)> = None;
        while !self.0.stop.load(std::sync::atomic::Ordering::Relaxed) {
            let site = self.0.site.lock_ok().clone();
            let Some(site) = site else {
                let _ = tokio::time::timeout(Duration::from_secs(5), self.0.kick.notified()).await;
                continue;
            };
            let creds = match self.creds(&site) {
                Ok(c) => c,
                Err(e) => {
                    self.set_error(format!("the site's certificates: {e}"));
                    let _ =
                        tokio::time::timeout(Duration::from_secs(30), self.0.kick.notified()).await;
                    continue;
                }
            };
            // The QUIC link a WebSocket link just moved to, or a new connection.
            let (link, via) = match next.take() {
                Some((l, via, was)) if was.same_link(&site) && !self.stopped() => {
                    (Ok(l), Some(via))
                }
                Some((l, _, _)) => {
                    l.close("the site changed");
                    continue;
                }
                None => {
                    let tls =
                        crate::tls::client_config(&creds).unwrap_or_else(|_| unreachable_cfg());
                    // Every address in turn can take minutes (a dead one costs 2 s for
                    // QUIC, 10 s for a WebSocket): a site change or a stop cuts it short.
                    let r = tokio::select! {
                        r = connect_any_at(&site.urls, tls) => r,
                        _ = self.0.kick.notified() => continue,
                    };
                    let r = r.map(|(l, u)| {
                        *self.0.url_now.lock_ok() = Some(u);
                        l
                    });
                    (r, None)
                }
            };
            match link {
                Ok(link) => {
                    let began = std::time::Instant::now();
                    self.0.status.lock_ok().quic_via = via;
                    let (why, moved) = self.session(link, &site, &creds, via).await;
                    if let Some((l, via)) = moved {
                        next = Some((l, via, site.clone()));
                        backoff.reset();
                        continue;
                    }
                    // Ended by a site change (or a stop): not a failure; the next site's
                    // link starts at once.
                    // (Its error, cleared by the change, stays so.)
                    if self.stopped() || !self.still_site(&site) {
                        let mut st = self.0.status.lock_ok();
                        st.connected = false;
                        st.transport = None;
                        st.quic_via = None;
                        drop(st);
                        backoff.reset();
                        continue;
                    }
                    let lasted = began.elapsed();
                    if via.is_some() {
                        // The QUIC link moved to ended: back on the WebSocket, QUIC is
                        // tried again later.
                        self.0
                            .retry
                            .lock_ok()
                            .ended(lasted, std::time::Instant::now());
                        self.0.status.lock_ok().quic_error = Some(format!(
                            "the QUIC link ended after {} s: {why}",
                            lasted.as_secs()
                        ));
                    }
                    self.0.status.lock_ok().quic_via = None;
                    // A session that ended at once (the Site Manager couldn't store what
                    // was sent, a store error here) waits before the next, growing: it
                    // was connected again at once, over and over (deep bug run 2026-11-09).
                    if lasted < Duration::from_secs(10) {
                        self.set_error(why);
                        // (Not cut short by new items: each would start it again; a site
                        // change or a stop does.)
                        let _ = tokio::time::timeout(backoff.next(), self.0.kick.notified()).await;
                    } else {
                        // One that worked a while and then closed (a tunnel closes idle
                        // WebSockets, and restarts its edges): reopened at once, quietly;
                        // if the Site Manager is gone, the next connection says so.
                        let mut st = self.0.status.lock_ok();
                        st.connected = false;
                        st.transport = None;
                        drop(st);
                        backoff.reset();
                    }
                }
                Err(e) => {
                    self.set_error(e);
                    let _ = tokio::time::timeout(backoff.next(), self.0.kick.notified()).await;
                }
            }
        }
    }

    fn creds(&self, site: &LinkSite) -> io::Result<Arc<DeviceCreds>> {
        crate::tls::creds(
            self.0.sites.key().clone(),
            site.cert.clone(),
            site.ca.clone(),
            Some(&site.crl),
        )
    }

    /// One connection, until it ends; returns why, and the QUIC link it moved to (and
    /// how it was reached) if it did. `via`: how this one was reached, if it is a QUIC
    /// link a WebSocket link moved to.
    async fn session(
        &self,
        link: Link,
        site: &LinkSite,
        creds: &Arc<DeviceCreds>,
        via: Option<&'static str>,
    ) -> (String, Option<(Link, &'static str)>) {
        let on_ws = link.transport == "websocket";
        // Hello: the Site Manager answers with the settings; and, for the
        // machine's status there, how QUIC went (idn-link.md §L.4.4). The machine's own
        // name, which its record takes (a token's name is only the enrolment's label).
        let hello = serde_json::json!({
            "name": self.0.cfg.name,
            "version": self.0.cfg.version,
            // For the Site Manager's clock check (idn-link.md §L.6.3).
            "time_ms": wire::now_ms(),
            "quic_via": via,
            "quic_error": self.0.status.lock_ok().quic_error.clone().filter(|_| on_ws),
            // The application carrying IDN here: the Site Manager offers its releases only
            // (idn-site-manager.md §SM.9; a change while linked follows as `node/carrier`).
            "carrier": self.0.cfg.carrier.as_ref().and_then(|f| f()),
        });
        let r = async {
            let (mut s, mut r) = link.open().await?;
            let it = Item::new(
                wire::OP_HELLO,
                "idn.hello",
                serde_json::to_vec(&hello).map_err(err)?,
            );
            wire::write_item(&mut s, &it).await?;
            tokio::time::timeout(Duration::from_secs(10), wire::read_answer(&mut r))
                .await
                .map_err(|_| err("no answer to hello"))?
        }
        .await;
        // The active site changed while this one connected (a switch, a join, a leave):
        // its settings and its outbox aren't this site's any more.
        if !self.still_site(site) {
            link.close("the active site changed");
            return ("the active site changed".to_owned(), None);
        }
        match r {
            Ok((wire::ST_OK, cfg)) => self.apply_config(&cfg, creds, site, true),
            Ok((_, why)) => {
                link.close("refused");
                return (format!("refused: {}", String::from_utf8_lossy(&why)), None);
            }
            Err(e) => {
                link.close("hello failed");
                return (format!("hello: {e}"), None);
            }
        }
        {
            let mut st = self.0.status.lock_ok();
            st.connected = true;
            st.transport = Some(link.transport);
            st.address = Some(link.remote.clone());
            st.last_error = None;
        }
        idn_open_protocol::log::log(&format!(
            "link: connected ({:?}, {})",
            link.transport, link.remote
        ));
        {
            // A stop meanwhile (it sets its flag before it takes the link): this one closed
            // here rather than left up until the process ends.
            let mut slot = self.0.link.lock_ok();
            if self.stopped() {
                drop(slot);
                link.close(STOP_REASON);
                return (STOP_REASON.to_owned(), None);
            }
            // (`refresh_site` closes only a stored link: one stored after it ran is
            // checked here.)
            if !self.still_site(site) {
                drop(slot);
                link.close("the active site changed");
                return ("the active site changed".to_owned(), None);
            }
            *slot = Some(link.clone());
        }
        // Files offered to this machine while it was away are fetched now, not at the
        // worker's next retry.
        self.0.files.wake();
        let quic_url = site.urls.iter().find(|u| u.starts_with("idn://")).cloned();
        // This link's offer is still to come.
        self.0.offer.send_replace(None);
        let creds2 = creds.clone();
        let (why, moved) = tokio::select! {
            e = self.drain(&link) => (format!("sending: {e}"), None),
            e = self.serve(&link, creds, site) => (format!("receiving: {e}"), None),
            e = ping(&link, &self.0.ping_s) => (format!("ping: {e}"), None),
            m = self.upgrade(&link, creds), if on_ws => ("moved to QUIC".to_owned(), Some(m)),
            _ = async {
                // On the WebSocket, QUIC again now and then: when it answers, this link
                // ends and the next one is QUIC.
                let Some(u) = quic_url.filter(|_| on_ws) else {
                    return std::future::pending().await;
                };
                let max = quic_retry_max();
                for n in 0u32.. {
                    tokio::time::sleep(quic_recheck_wait(n, max)).await;
                    let Ok(cfg) = crate::tls::client_config(&creds2) else { continue };
                    if let Ok(Ok(l)) = tokio::time::timeout(QUIC_FIRST, transport::connect_quic(&u[6..], cfg)).await {
                        l.close("probe");
                        return;
                    }
                }
            } => ("QUIC reachable again".to_owned(), None),
            _ = link.closed() => ("the link ended".to_owned(), None),
        };
        link.close(&why);
        *self.0.link.lock_ok() = None;
        (why, moved)
    }

    /// The Site Manager's offer arrived (idn-link.md §L.4.4): its timings taken, its addresses tried.
    fn offered(&self, payload: &[u8]) -> (u8, Vec<u8>) {
        let Ok(offer) = serde_json::from_slice::<Offer>(payload) else {
            return (wire::ST_ERROR, b"not an offer".to_vec());
        };
        let t = offer.timings.clamped();
        self.0
            .ping_s
            .store(t.ping_s, std::sync::atomic::Ordering::Relaxed);
        self.0
            .retry
            .lock_ok()
            .offered(&offer, std::time::Instant::now());
        self.0.offer.send_replace(Some(offer));
        (wire::ST_OK, Vec::new())
    }

    /// Moves this WebSocket link to QUIC when the offer's addresses answer: tried when an
    /// offer comes, again after a growing wait when they don't. Returns the QUIC link and
    /// how it was reached once one works, after the batch on its way has its answer (so a
    /// batch isn't sent on both); never otherwise.
    async fn upgrade(&self, link: &Link, creds: &Arc<DeviceCreds>) -> (Link, &'static str) {
        let mut offers = self.0.offer.subscribe();
        let mut said: Option<String> = None;
        loop {
            let offer = offers.borrow_and_update().clone().filter(Offer::any);
            let due = offer
                .as_ref()
                .and_then(|_| self.0.retry.lock_ok().due_in(std::time::Instant::now()));
            let (Some(offer), Some(due)) = (offer, due) else {
                if offers.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
                continue;
            };
            if !due.is_zero() {
                tokio::select! {
                    _ = tokio::time::sleep(due) => {}
                    r = offers.changed() => {
                        if r.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                }
                continue;
            }
            match self.try_quic(link, &offer, creds).await {
                Ok((q, via)) => {
                    self.0.retry.lock_ok().succeeded();
                    self.0.status.lock_ok().quic_error = None;
                    idn_open_protocol::log::log(&format!(
                        "link: the link moved to QUIC ({via}, {})",
                        q.remote
                    ));
                    let _ =
                        tokio::time::timeout(Duration::from_secs(10), self.0.sending.lock()).await;
                    return (q, via);
                }
                Err(why) => {
                    self.0.retry.lock_ok().failed(std::time::Instant::now());
                    self.0.status.lock_ok().quic_error = Some(why.clone());
                    if said.as_ref() != Some(&why) {
                        idn_open_protocol::log::log(&format!(
                            "link: staying on the WebSocket: {why}"
                        ));
                        said = Some(why.clone());
                    }
                    let body = serde_json::json!({ "ok": false, "why": why });
                    let it = Item::new(
                        wire::OP_LINK,
                        punch::RESULT,
                        serde_json::to_vec(&body).unwrap_or_default(),
                    );
                    let _ = ask(link, &it, Duration::from_secs(10)).await;
                }
            }
        }
    }

    /// One attempt at the offer: each forwarded address, then hole punching.
    async fn try_quic(
        &self,
        link: &Link,
        offer: &Offer,
        creds: &Arc<DeviceCreds>,
    ) -> Result<(Link, &'static str), String> {
        let t = offer.timings.clamped();
        let mut whys = Vec::new();
        for a in &offer.quic {
            let tls = crate::tls::client_config(creds).map_err(|e| e.to_string())?;
            match tokio::time::timeout(t.quic_timeout(), transport::connect_quic(a, tls)).await {
                Ok(Ok(l)) => return Ok((l, "direct")),
                Ok(Err(e)) => whys.push(format!("QUIC at {a}: {e}")),
                Err(_) => whys.push(format!(
                    "QUIC at {a}: no answer (the port isn't forwarded, or UDP is blocked)"
                )),
            }
        }
        // One address per family the Site Manager could learn, IPv4 first.
        for p in &offer.punch {
            match self.punch(link, p, offer, creds).await {
                Ok(l) => return Ok((l, "punched")),
                Err(e) => whys.push(e),
            }
        }
        Err(whys.join("; "))
    }

    /// Hole punching (idn-link.md §L.4.4): this machine's public address learned by STUN from the
    /// socket QUIC will use, sent to the Site Manager (which punches towards it from its
    /// QUIC socket and answers with its own address as of now), a few packets sent
    /// towards the Site Manager, then QUIC from the same socket.
    async fn punch(
        &self,
        link: &Link,
        sm: &str,
        offer: &Offer,
        creds: &Arc<DeviceCreds>,
    ) -> Result<Link, String> {
        let sm: SocketAddr = sm
            .parse()
            .map_err(|_| format!("hole punching failed: {sm} isn't an address"))?;
        let stun = idn_nat::StunOptions {
            servers: offer.stun.clone(),
            timeout: Duration::from_secs(3),
            ..Default::default()
        };
        let prepared = idn_nat::punch::prepare(&stun, sm).await?;
        let body = serde_json::json!({ "addr": prepared.public.to_string() });
        let it = Item::new(
            wire::OP_LINK,
            punch::PUNCH,
            serde_json::to_vec(&body).unwrap_or_default(),
        );
        // Longer than the Site Manager may take to check its own address (`PUNCH_WAIT`).
        let (st, answer) = ask(link, &it, punch::PUNCH_WAIT)
            .await
            .map_err(|e| format!("hole punching failed: asking the Site Manager: {e}"))?;
        if st != wire::ST_OK {
            return Err(format!(
                "hole punching failed: the Site Manager said {}",
                String::from_utf8_lossy(&answer)
            ));
        }
        // Its address now (the router may have moved it since the offer), if it is one.
        let now = serde_json::from_slice::<serde_json::Value>(&answer)
            .ok()
            .and_then(|a| a.get("addr")?.as_str()?.parse::<SocketAddr>().ok())
            .filter(|a| idn_nat::stun::usable(a) && a.is_ipv6() == sm.is_ipv6())
            .unwrap_or(sm);
        let sock = idn_nat::punch::open_towards(prepared, now, &idn_nat::PunchOptions::default())
            .await
            .map_err(|e| format!("hole punching failed: {e}"))?;
        let tls = crate::tls::client_config(creds).map_err(|e| e.to_string())?;
        transport::connect_quic_from(sock, now, tls, offer.timings.quic_timeout())
            .await
            .map_err(|e| {
                format!(
                    "hole punching failed: no QUIC answer from {now} ({e}): a symmetric NAT \
                     or a firewall on the way"
                )
            })
    }

    /// The settings `site` pushed (at its hello: `hello`, or later on its link). Dropped when `site`
    /// is no longer the active site's link: a stream task of the last site's link can end
    /// after a switch, and its settings and revocation list aren't the new site's. (The
    /// check and the write under the site's lock: a switch clears the settings after it
    /// changes the site, so settings written just before it are cleared.)
    fn apply_config(&self, cfg: &[u8], creds: &Arc<DeviceCreds>, site: &LinkSite, hello: bool) {
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(cfg) else {
            return;
        };
        // The settings (all but the revocation list and the addresses) to whoever wants
        // them, on a change.
        let mut settings = v.clone();
        let mut options = None;
        if let Some(o) = settings.as_object_mut() {
            o.remove("crl");
            o.remove("urls");
            options = o.remove("options");
        }
        let keys = options
            .as_ref()
            .and_then(|o| o.as_str())
            .and_then(SiteOptions::from_xml)
            .and_then(|o| site_keys(creds, o));
        let changed = {
            let cur = self.0.site.lock_ok();
            if !cur.as_ref().is_some_and(|s| s.same_link(site)) {
                return;
            }
            // The site's options: never back to an older version than held on one link
            // (a late push); a hello's are the Site Manager's as it is now, whatever
            // their version (one restored from a backup counts from where it was).
            if let Some(k) = keys {
                let mut held = self.0.keys.lock_ok();
                if hello
                    || held
                        .as_ref()
                        .is_none_or(|h| h.site != k.site || h.options.version <= k.options.version)
                {
                    *held = Some(k);
                }
            }
            let mut c = self.0.config.lock_ok();
            let changed = *c != settings;
            *c = settings.clone();
            changed
        };
        if changed {
            self.hand_over_config();
        }
        // The Site Manager's addresses now (idn-link.md §L.4.5): kept in the site's slot
        // for the next connections (the 2 s look at the site takes them up), so a machine
        // taken elsewhere reaches it at its new address.
        // (With the address this link was reached at kept last when the list lacks it: a
        // list that doesn't reach it from here can't take away the one that does.)
        let url_now = self.0.url_now.lock_ok().clone();
        if let Some(urls) = v
            .get("urls")
            .and_then(link_urls)
            .map(|u| merged_urls(u, url_now.as_deref()))
            && urls != site.urls
            && self.still_site(site)
        {
            // Off the runtime's threads (it waits for the Node's settings lock and the
            // disk); the latest list only, if several come before one is kept.
            *self.0.urls_to_keep.lock_ok() = Some((site.slot.clone(), urls));
            let me = self.0.clone();
            // (Not awaited: it finishes on its own.)
            drop(runtime().spawn_blocking(move || {
                let _one = me.urls_keeping.lock_ok();
                let latest = me.urls_to_keep.lock_ok().take();
                if let Some((slot, urls)) = latest {
                    me.sites.keep_urls(&slot, &urls);
                }
            }));
        }
        // A newer revocation list: kept in the site's slot for the next connections.
        if let Some(crl) = v
            .get("crl")
            .and_then(|c| c.as_str())
            .filter(|c| !c.is_empty())
            && let Ok(der) = unb64(crl)
            && creds.anchor.accept_crl(&der).ok().flatten().is_some()
        {
            let slot = {
                let mut cur = self.0.site.lock_ok();
                cur.as_mut().filter(|s| s.same_link(site)).map(|s| {
                    s.crl = der.clone();
                    s.slot.clone()
                })
            };
            if let Some(slot) = slot {
                self.0.sites.keep_crl(&slot, &der);
            }
        }
    }

    /// Sends the outbox in order, a batch at a time (up to [`BATCH`] items or
    /// [`BATCH_BYTES`] on one stream; the Site Manager stores them in that order and
    /// answers for each), and forgets each item once stored. Returns only on a failure.
    async fn drain(&self, link: &Link) -> io::Error {
        loop {
            let batch = match self.0.outbox.peek(0, BATCH) {
                Ok(b) => b,
                Err(e) => return e,
            };
            if batch.is_empty() {
                self.0.wake.notified().await;
                continue;
            }
            // Within the byte budget (at least one, however large).
            let mut bytes = 0;
            let take = batch
                .iter()
                .take_while(|(_, it)| {
                    bytes += it.payload.len() + 32;
                    bytes <= BATCH_BYTES
                })
                .count()
                .max(1);
            let batch = &batch[..take];
            // Held until the answer is handled: a move to QUIC waits for it.
            let _sending = self.0.sending.lock().await;
            let statuses = match send_batch(link, batch).await {
                Ok(s) => s,
                Err(e) => return e,
            };
            // The items the Site Manager has (or refused for good) forgotten in one commit,
            // off the runtime's threads; up to the first it couldn't store now.
            let mut done = Vec::with_capacity(batch.len());
            let mut failed = None;
            for ((seq, it), st) in batch.iter().zip(statuses) {
                match st {
                    wire::ST_OK => {}
                    // (A file offered that the Site Manager has whole already: the copy
                    // kept for it goes.)
                    wire::ST_DUPLICATE => self.0.files.offer_settled(it),
                    // The Site Manager couldn't store it now: the rest again later.
                    wire::ST_ERROR => {
                        failed = Some(err(format!("the Site Manager couldn't store {}", it.kind)));
                        break;
                    }
                    // Refused for good: logged and dropped, so one bad item can't stop
                    // the queue.
                    _ => {
                        idn_open_protocol::log::log(&format!(
                            "link: {} {} refused by the Site Manager ({st}); dropped",
                            it.kind,
                            it.id_hex()
                        ));
                        // A file offered: the copy kept for it goes too.
                        self.0.files.offer_settled(it);
                    }
                }
                done.push(*seq);
            }
            let me = self.clone();
            let removed = tokio::task::spawn_blocking(move || me.0.outbox.remove_all(&done))
                .await
                .unwrap_or_else(|e| Err(idn_common::err::other(e)));
            if let Err(e) = removed {
                return e;
            }
            if let Some(e) = failed {
                return e;
            }
        }
    }

    /// Streams the Site Manager opens: requests for the program, settings, pings.
    async fn serve(&self, link: &Link, creds: &Arc<DeviceCreds>, site: &LinkSite) -> io::Error {
        loop {
            let (mut s, mut r) = match link.accept().await {
                Ok(x) => x,
                Err(e) => return e,
            };
            let me = self.clone();
            let creds = creds.clone();
            let site = site.clone();
            tokio::spawn(async move {
                let Ok(Ok(it)) =
                    tokio::time::timeout(Duration::from_secs(30), wire::read_item(&mut r)).await
                else {
                    return;
                };
                // A live stream (idn-link.md §L.9.3): answered, then bytes both ways.
                if it.op == wire::OP_STREAM {
                    me.0.streams.accepted(it, s, r).await;
                    return;
                }
                // A fetch of a file this machine offered (idn-link.md §L.9.2).
                if it.op == wire::OP_FETCH {
                    me.0.files.serve(s, r, &it).await;
                    return;
                }
                let (st, p) = match it.op {
                    wire::OP_PING => (wire::ST_OK, Vec::new()),
                    wire::OP_CONFIG => {
                        me.apply_config(&it.payload, &creds, &site, false);
                        (wire::ST_OK, Vec::new())
                    }
                    wire::OP_LINK if it.kind == punch::OFFER => me.offered(&it.payload),
                    wire::OP_REQUEST => me.command(it).await,
                    wire::OP_MESSAGE if it.kind == crate::files::OFFER => {
                        me.0.files.offered(&it.payload)
                    }
                    wire::OP_MESSAGE if it.kind == crate::files::TAKEN => {
                        me.0.files.taken(&it.payload)
                    }
                    wire::OP_MESSAGE => me.downlink(&it).await,
                    _ => (wire::ST_UNKNOWN, Vec::new()),
                };
                let _ = wire::write_answer(&mut s, st, &p).await;
            });
        }
    }

    /// An item sent down: to the handler, once (by id). While a handler is expected and
    /// not set yet (the Node starting), it waits for it: the Site Manager waits for the
    /// answer and sends the rest in order after it.
    async fn downlink(&self, it: &Item) -> (u8, Vec<u8>) {
        // Claimed at the check (under the `seen` lock): one sent again while this one is
        // still being handed over (waiting for the taker) isn't handed over twice. It is
        // answered as an error, so the Site Manager sends it again later: by then it was
        // taken (a duplicate) or not (the claim let go, handed over then).
        let _claim = {
            let seen = self.0.seen.lock_ok();
            if seen.contains(&it.id) {
                return (wire::ST_DUPLICATE, Vec::new());
            }
            if !self.0.downlink_claims.lock_ok().insert(it.id) {
                return (wire::ST_ERROR, b"this item is being taken already".to_vec());
            }
            DownlinkClaim(self, it.id)
        };
        let f = loop {
            // (Listening before looking: a handler set in between still wakes this.)
            let set = self.0.downlink_set.notified();
            tokio::pin!(set);
            set.as_mut().enable();
            let f = self.0.downlink.lock_ok().clone();
            if f.is_some()
                || !self
                    .0
                    .downlink_expected
                    .load(std::sync::atomic::Ordering::Relaxed)
                || self.stopped()
            {
                break f;
            }
            set.await;
        };
        let id = short_id(&it.id);
        let Some(f) = f else {
            static NONE: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
                idn_open_protocol::log::Throttle::new(Duration::from_secs(1)),
            );
            NONE.lock_ok().log(
                &format!(
                    "link: down {id} ({}): nothing on this machine takes it",
                    it.kind
                ),
                "not taken",
            );
            return (
                wire::ST_UNKNOWN,
                b"nothing on this machine takes it".to_vec(),
            );
        };
        if !f(it) {
            idn_open_protocol::log::log(&format!("link: down {id} ({}): refused", it.kind));
            return (wire::ST_REFUSED, Vec::new());
        }
        // Each taken one said, at most one line a second (a plant's setpoints).
        static TAKEN: Mutex<idn_open_protocol::log::Throttle> = Mutex::new(
            idn_open_protocol::log::Throttle::new(Duration::from_secs(1)),
        );
        TAKEN
            .lock_ok()
            .log(&format!("link: down {id} ({}): taken", it.kind), "taken");
        // Seen before the claim goes (as `_claim` drops): no moment where it is neither.
        let mut seen = self.0.seen.lock_ok();
        seen.push_back(it.id);
        if seen.len() > 10_000 {
            seen.pop_front();
        }
        (wire::ST_OK, Vec::new())
    }

    /// A command, claimed by its id first (idn-site-manager.md §SM.6.3): one sent again (a retry, a Site
    /// Manager restart) gets the first one's answer, waits for it while it runs, or is
    /// said to have been cut short by a restart of the Node; never run twice.
    async fn command(&self, it: Item) -> (u8, Vec<u8>) {
        let id = it.id;
        // Running here now: wait for that run's answer.
        let waiting = {
            let mut r = self.0.running.lock_ok();
            r.get_mut(&id).map(|w| {
                let (tx, rx) = oneshot::channel();
                w.push(tx);
                rx
            })
        };
        if let Some(rx) = waiting {
            return rx
                .await
                .unwrap_or((wire::ST_ERROR, b"the first run ended".to_vec()));
        }
        // Remote support (mouse and keys, the screen, chat) isn't claimed on disk: a
        // session's many inputs pushed the plant's commands out of the claims kept, and a
        // held plant command sent again would then run twice (deep bug run 2026-11-09).
        // Sent again, an input is at worst repeated.
        // (A direct link's offer alike: a path asked again is a new one.)
        if it.kind.starts_with("remote.") || it.kind == crate::punch::DIRECT_OFFER {
            return self.run_command(it).await;
        }
        match self.0.outbox.claim(&id) {
            Ok(crate::store::Claim::Answered(st, p)) => return (st, p),
            Ok(crate::store::Claim::CutShort) => {
                return (
                    wire::ST_ERROR,
                    b"this command started before the Node restarted and may have run; it isn't run again"
                        .to_vec(),
                );
            }
            Ok(crate::store::Claim::New) => {}
            Err(e) => {
                return (
                    wire::ST_ERROR,
                    format!("claiming the command: {e}").into_bytes(),
                );
            }
        }
        self.0.running.lock_ok().insert(id, Vec::new());
        let kind = it.kind.clone();
        let a = self.run_command(it).await;
        // Not kept: a resend of this command finds it claimed but unanswered (cut short),
        // and isn't run again.
        if let Err(e) = self.0.outbox.answered(&id, a.0, &a.1) {
            idn_open_protocol::log::log(&format!(
                "link: command {} ({}): its answer wasn't kept: {e}",
                short_id(&id),
                kind
            ));
        }
        for w in self.0.running.lock_ok().remove(&id).unwrap_or_default() {
            let _ = w.send(a.clone());
        }
        a
    }

    async fn run_command(&self, it: Item) -> (u8, Vec<u8>) {
        let c_kind_is_screen_start = it.kind == "remote.screen.start";
        let (tx, rx) = oneshot::channel();
        let c = Command {
            kind: it.kind,
            payload: it.payload,
            id: idn_common::hex::hex(&it.id),
            reply: tx,
        };
        if self.0.commands.try_send(c).is_err() {
            return (
                wire::ST_UNKNOWN,
                b"no program takes commands on this machine".to_vec(),
            );
        }
        let wait = if c_kind_is_screen_start {
            SCREEN_START_TIMEOUT
        } else {
            ANSWER_TIMEOUT
        };
        match tokio::time::timeout(wait, rx).await {
            Ok(Ok(a)) => a,
            Ok(Err(_)) => (wire::ST_UNKNOWN, Vec::new()),
            Err(_) => (
                wire::ST_TIMEOUT,
                b"the program didn't answer in time".to_vec(),
            ),
        }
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
    Some(idn_open_protocol::trust::pki::fingerprint(&spki))
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| c.to_ascii_lowercase())
        .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
        .take(100)
        .collect()
}

/// A configuration that fails every handshake (certificates that don't load end in a
/// connection error, not a panic).
fn unreachable_cfg() -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(idn_open_protocol::secure::crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("TLS 1.3")
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth()
}

/// A batch on one stream, then the end of the stream; the answer is a status per item.
async fn send_batch(link: &Link, batch: &[(u64, Item)]) -> io::Result<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    let (mut s, mut r) = link.open().await?;
    for (_, it) in batch {
        wire::write_item(&mut s, it).await?;
    }
    s.shutdown().await?;
    let (st, statuses) = tokio::time::timeout(Duration::from_secs(120), wire::read_answer(&mut r))
        .await
        .map_err(|_| err("no answer"))??;
    if st != wire::ST_OK || statuses.len() != batch.len() {
        return Err(err(format!(
            "the Site Manager answered a batch with {st} ({})",
            String::from_utf8_lossy(&statuses)
        )));
    }
    Ok(statuses)
}

/// A request on the link, answered: (status, payload).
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

/// Pings every `every` seconds while connected: a WebSocket through a tunnel must not
/// look idle (Cloudflare closes one after about 100 s).
async fn ping(link: &Link, every: &std::sync::atomic::AtomicU64) -> io::Error {
    loop {
        let s = every.load(std::sync::atomic::Ordering::Relaxed).max(1);
        tokio::time::sleep(Duration::from_secs(s)).await;
        let r = tokio::time::timeout(Duration::from_secs(15), async {
            let (mut s, mut r) = link.open().await?;
            wire::write_item(&mut s, &Item::new(wire::OP_PING, "idn.ping", Vec::new())).await?;
            tokio::io::AsyncWriteExt::shutdown(&mut s).await?;
            wire::read_answer(&mut r).await
        })
        .await;
        match r {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return e,
            Err(_) => return err("no answer in 15 s"),
        }
    }
}

/// Connects to the first address that answers: QUIC (`idn://`) first, briefly, then the
/// WebSocket (`wss://`, `ws://`).
pub async fn connect_any(urls: &[String], tls: rustls::ClientConfig) -> io::Result<Link> {
    connect_any_at(urls, tls).await.map(|(l, _)| l)
}

/// [`connect_any`], with the address that answered.
pub async fn connect_any_at(
    urls: &[String],
    tls: rustls::ClientConfig,
) -> io::Result<(Link, String)> {
    let mut last = err("the site has no address");
    for u in urls.iter().filter(|u| u.starts_with("idn://")) {
        match tokio::time::timeout(QUIC_FIRST, transport::connect_quic(&u[6..], tls.clone())).await
        {
            Ok(Ok(l)) => return Ok((l, u.clone())),
            Ok(Err(e)) => last = e,
            Err(_) => last = err(format!("{u}: no answer in 2 s")),
        }
    }
    for u in urls
        .iter()
        .filter(|u| u.starts_with("ws://") || u.starts_with("wss://"))
    {
        match transport::connect_ws(u, tls.clone()).await {
            Ok(l) => return Ok((l, u.clone())),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// An item's id as the logs show it: its first 8 hex digits.
fn short_id(id: &[u8; 16]) -> String {
    id[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// The most addresses taken from a Site Manager's hello, and the longest.
const MAX_URLS: usize = 16;
const MAX_URL_LEN: usize = 512;

/// A hello's `urls` (idn-link.md §L.4.5) when they are a usable list: 1 to [`MAX_URLS`]
/// `idn://`, `wss://` or `ws://` addresses with a host, none too long. Anything else:
/// `None` (the addresses kept as they are).
pub(crate) fn link_urls(v: &serde_json::Value) -> Option<Vec<String>> {
    let a = v.as_array()?;
    if a.is_empty() || a.len() > MAX_URLS {
        return None;
    }
    a.iter()
        .map(|u| {
            let u = u.as_str()?.trim();
            let rest = ["idn://", "wss://", "ws://"]
                .iter()
                .find_map(|p| u.strip_prefix(p))?;
            let host = rest.split(['/', '?', '#']).next().unwrap_or("");
            let ok = u.len() <= MAX_URL_LEN
                && !host.is_empty()
                && !host.starts_with(':')
                && !u.chars().any(|c| c.is_whitespace() || c.is_control());
            ok.then(|| u.to_owned())
        })
        .collect()
}

/// The Site Manager's new list `urls`, with `now` (the address the link in use was
/// reached at) last when the list lacks it, [`MAX_URLS`] at most (the list's own cut to
/// make room).
pub(crate) fn merged_urls(mut urls: Vec<String>, now: Option<&str>) -> Vec<String> {
    if let Some(n) = now
        && !urls.iter().any(|u| u == n)
    {
        urls.truncate(MAX_URLS - 1);
        urls.push(n.to_owned());
    }
    urls
}

/// The keys a site's tokens are checked with here: the CA and site from the link's
/// credentials, `options` as the site sent them.
fn site_keys(
    creds: &DeviceCreds,
    options: SiteOptions,
) -> Option<idn_open_protocol::web::SiteKeys> {
    idn_open_protocol::web::SiteKeys::from_creds(
        &creds.anchor,
        creds.key.fingerprint(),
        Arc::new(options),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_in_use_is_kept_beside_a_new_list() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(merged_urls(v(&["wss://new/l"]), None), v(&["wss://new/l"]));
        assert_eq!(
            merged_urls(v(&["wss://new/l"]), Some("wss://new/l")),
            v(&["wss://new/l"])
        );
        assert_eq!(
            merged_urls(
                v(&["idn://new:1", "wss://new/l"]),
                Some("ws://10.0.0.2:8080/l")
            ),
            v(&["idn://new:1", "wss://new/l", "ws://10.0.0.2:8080/l"])
        );
        let full: Vec<String> = (0..MAX_URLS).map(|i| format!("wss://h{i}/l")).collect();
        let m = merged_urls(full.clone(), Some("wss://old/l"));
        assert_eq!(m.len(), MAX_URLS);
        assert_eq!(m[..MAX_URLS - 1], full[..MAX_URLS - 1]);
        assert_eq!(m[MAX_URLS - 1], "wss://old/l");
    }

    #[test]
    fn quic_is_tried_again_soon_after_falling_back_then_less_often() {
        let max = quic_retry_from(None);
        assert_eq!(max, Duration::from_secs(300));
        let waits: Vec<u64> = (0..7)
            .map(|n| quic_recheck_wait(n, max).as_secs())
            .collect();
        assert_eq!(waits, [10, 20, 40, 80, 160, 300, 300]);
        assert_eq!(quic_recheck_wait(u32::MAX, max), max);
        assert_eq!(quic_retry_from(Some("60")), Duration::from_secs(60));
        assert_eq!(quic_retry_from(Some("1")), Duration::from_secs(10));
        assert_eq!(quic_retry_from(Some("99999")), Duration::from_secs(3600));
        assert_eq!(quic_retry_from(Some("soon")), max);
    }

    #[test]
    fn a_hellos_addresses_are_taken_only_when_usable() {
        use serde_json::json;
        assert_eq!(
            link_urls(&json!([
                "idn://sm.example.org:29201",
                "wss://sm.example.org/link"
            ])),
            Some(vec![
                "idn://sm.example.org:29201".to_owned(),
                "wss://sm.example.org/link".to_owned()
            ])
        );
        assert_eq!(link_urls(&json!([])), None);
        assert_eq!(link_urls(&json!("idn://a:1")), None);
        assert_eq!(link_urls(&json!(["https://a"])), None);
        assert_eq!(link_urls(&json!(["idn://"])), None);
        assert_eq!(link_urls(&json!(["idn://:29201"])), None);
        assert_eq!(link_urls(&json!(["idn://a b"])), None);
        assert_eq!(link_urls(&json!(["idn://a", 5])), None);
        assert_eq!(link_urls(&json!(vec!["idn://a"; MAX_URLS + 1])), None);
        let long = format!("idn://{}", "a".repeat(MAX_URL_LEN));
        assert_eq!(link_urls(&json!([long])), None);
    }
}
