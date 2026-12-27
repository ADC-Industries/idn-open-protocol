//! Remembered sites (idn-node.md §N.43): the machine keeps its membership of several
//! sites, one active at a time, each in a folder of its own under `sites/` (a slot,
//! `site-N`, named when its join starts: the site's id is known only once it approves,
//! and the membership mustn't move while it runs). The machine's own settings are kept in
//! `own.toml`; each site's pushed values in its slot's `site.xml`, laid over them while
//! that site is active.
//!
//! - `record.rs`: a site's record (kept as read, read again once its file changes) and
//!   the slot folders;
//! - `settings.rs`: the machine's own settings, and a site's pushed values over them;
//! - `lost.rs`: a start that found the settings document damaged or gone;
//! - `switch.rs`: listing, switching and forgetting sites;
//! - `turns.rs`: the site loop's turns (the active site's record, the auto-switch) and
//!   the programs' holds on the auto-switch;
//! - `link.rs`: the link's sites (`SiteStore`) and joining by token.
//!
//! The hold `changing` is taken by every change of the settings or of a slot's files;
//! `making_slot` while a slot is made and while slots are swept (after `changing` when
//! both are).

use super::*;

mod link;
mod lost;
mod record;
mod settings;
mod switch;
mod turns;

pub(super) use link::kept_numbers;
pub(super) use record::{RecordCache, SiteRecord};
pub(super) use settings::{make_own_settings, pushed_service_key};

/// The folder of the slots, in the state directory.
pub(super) const SITES_DIR: &str = "sites";
/// A slot's record.
const RECORD: &str = "site.xml";
/// The machine's own settings, without any site's pushed values.
pub(super) const OWN: &str = OWN_SETTINGS_FILE;
/// There while the settings document was lost (damaged, or gone) and which of the remembered
/// sites was the active one isn't known: what became of the document, as text. Kept over a
/// start, and over the document saved anew, until a site is chosen or left.
const SITE_UNKNOWN: &str = "site.unknown";
/// The attributes of a Site Manager's settings message that aren't settings to keep.
pub(super) const NOT_KEPT: [&str; 5] = [
    "id",
    "restart",
    "update_available",
    "identify",
    SITE_SETTINGS,
];
/// A service the site switched on or off is kept in its pushed values per service, as
/// `service:ID` = `on` or `off` (a message's `service_on="ID"` and `service_off="ID"` are
/// one key each: kept as they came, a second service switched replaced the first).
pub(super) const PUSHED_SERVICE: &str = "service:";
/// The pushed setting that gives a slot joined on the LAN its link addresses.
pub(super) const LINK_URLS: &str = "link_urls";
/// The machine's name in a site's pushed values: the one that site gave it.
const NAME: &str = "name";
/// The Site Manager's message value carrying this machine's settings over the trust
/// connection (§N.45): the link's `idn.config` less what the trust connection carries
/// itself. Taken, not kept as a setting.
pub(super) const SITE_SETTINGS: &str = "site_settings";

/// Whether `v` is a slot's name (`site-1` … `site-999`).
pub(super) fn valid_slot(v: &str) -> bool {
    v.strip_prefix("site-")
        .is_some_and(|n| (1..=3).contains(&n.len()) && n.bytes().all(|b| b.is_ascii_digit()))
}

/// How a remembered site is reached (§N.43.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SiteVia {
    /// On the LAN: a server set, the trust connection to its Site Manager's authority.
    Lan,
    /// Over the link only (a token join: link addresses, no server).
    Link,
    /// Both: a server set and link addresses.
    Both,
}

impl SiteVia {
    /// Its name in `<sites>` (`lan`, `link`, `both`).
    pub fn name(self) -> &'static str {
        match self {
            SiteVia::Lan => "lan",
            SiteVia::Link => "link",
            SiteVia::Both => "both",
        }
    }
}

/// The link to the active site, when it has link addresses (§N.43.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LinkConn {
    /// Connected to its Site Manager.
    Connected,
    /// Not connected now: connecting, or waiting to try again.
    Connecting,
}

impl LinkConn {
    /// Its name in `<sites>` (`connected`, `connecting`).
    pub fn name(self) -> &'static str {
        match self {
            LinkConn::Connected => "connected",
            LinkConn::Connecting => "connecting",
        }
    }
}

/// A remembered site (§N.43), as [`NodeCore::remembered_sites`] lists it.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct RememberedSite {
    /// Its slot (`site-N`): what [`NodeCore::switch_site`] and
    /// [`NodeCore::forget_site`] take (its id or name too).
    pub slot: String,
    /// The site's id (the first 16 hex digits of its CA's fingerprint, the `site` of its
    /// tokens); empty while this machine waits to join it.
    pub id: String,
    /// Its name as announced, else the Site Manager's host name.
    pub name: String,
    /// Its server as set.
    pub server: String,
    /// The address it was last reached at.
    pub last_address: Option<String>,
    /// Active now.
    pub active: bool,
    /// Its Site Manager was found on the network at the last look.
    pub found: bool,
    /// It locked this machine (while active: switching away is refused).
    pub locked: bool,
    /// It refused this machine's certificate: only Forget is left.
    pub revoked: bool,
    /// What this machine kept of it was damaged: its address, passphrase and settings are
    /// gone until the machine reaches it again (its address set again, for one not active).
    pub damaged: bool,
    /// Joined: it approved this machine (false while waiting to join).
    pub joined: bool,
    /// When it was last active (Unix seconds; 0: never yet).
    pub last_active: u64,
    /// How it is reached: on the LAN, over the link, or both.
    pub via: SiteVia,
    /// The link to it, while it is the active site and the link runs for it; `None`
    /// otherwise.
    pub link: Option<LinkConn>,
}

/// Whether these settings have this machine run its site's Site Manager (its server its
/// own, §N.11.7): no switching or joining elsewhere then, nor leaving. The settings alone:
/// asked through [`NodeCore::runs_own_site_now`], which knows a hosted one.
pub(super) fn runs_own_site(s: &Settings) -> bool {
    s.server.as_deref() == Some(site_here::OWN_SERVER) && s.sitemanager.on
}

/// The refusal of one site more than `sites.max` (§N.43.3).
pub(super) fn too_many_sites(max: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        Code::TooMany.why(format!(
            "too_many_sites: this machine remembers {max} sites already; forget one first"
        )),
    )
}

/// The id of the site whose CA a slot holds.
fn slot_ca_id(d: &Path) -> Option<String> {
    let ca = std::fs::read(d.join("ca.crt")).ok()?;
    let a = idn_open_protocol::trust::pki::Anchor::new(ca).ok()?;
    Some(a.ca_id().to_owned())
}

/// The host part of `HOST[:PORT]`.
pub(super) fn host_of(server: &str) -> String {
    idn_web::split_host(server).0.to_owned()
}

fn port_of(server: &str) -> u16 {
    idn_web::split_host(server)
        .1
        .unwrap_or(idn_open_protocol::discovery::ds::DEFAULT_PORT)
}

/// The host of a link address (`idn://HOST:PORT`, `wss://HOST/path`).
fn url_host(u: &str) -> String {
    let rest = u.split_once("://").map_or(u, |(_, r)| r);
    host_of(rest.split('/').next().unwrap_or(rest))
}
