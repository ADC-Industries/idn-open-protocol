//! The site the link reaches (idn-node.md §N.43, §N.44): a remembered-site slot of the
//! Node, the same one its LAN membership uses. One machine, one key (`device.key` in the
//! Node's state), one slot per site; a slot can hold both the LAN membership and the
//! link's addresses (one site, reached either way).
//!
//! In a slot (`sites/site-N/`) the link reads:
//! - `ca.crt`, `device.crt`, `crl.der`: the site's CA, this machine's certificate from it
//!   and the newest revocation list (the trust code's own files, shared with the LAN
//!   membership);
//! - `link.json`: the link's addresses (`urls`), this machine's name as the site gave it
//!   and its tags, written by a token join. A slot joined on the LAN has none; its link
//!   addresses come from the site's pushed setting `link_urls` instead (§N.43.1), when
//!   the site gives them.
//!
//! [`SiteStore`] is how the link client finds and changes them: the Node's own core in the
//! service ((the Node's core), which keeps the slots and which one is active),
//! or [`Standalone`] for a link client with no Node around it (tests, `idn-fake-machine`).

use idn_open_protocol::trust::pki::KeyFile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// The link's file in a slot.
pub const LINK_FILE: &str = "link.json";

/// The active site, as the link needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSite {
    /// Its slot (`site-N`).
    pub slot: String,
    /// The link's addresses (`idn://`, `wss://`, `ws://`); empty: the site gives this
    /// machine no link (a LAN-only membership).
    pub urls: Vec<String>,
    /// The site's CA (DER).
    pub ca: Vec<u8>,
    /// This machine's certificate from it (DER).
    pub cert: Vec<u8>,
    /// The newest revocation list kept (DER; empty: none).
    pub crl: Vec<u8>,
    /// This machine's name as the site gave it (its certificate's).
    pub name: String,
    /// The tags the site gave this machine.
    pub tags: BTreeMap<String, String>,
}

impl LinkSite {
    /// The same site with the same certificates (the revocation list and the addresses
    /// aside: both change without a new connection; new addresses are for the next one,
    /// idn-link.md §L.4.3).
    pub fn same_link(&self, other: &LinkSite) -> bool {
        self.slot == other.slot && self.ca == other.ca && self.cert == other.cert
    }
}

/// A machine's name and where it comes from: a name set on purpose (by a person, or by the
/// site when it named the machine) is the machine's at its Site Manager too; a default (the
/// computer's name) never takes the place of the one the machine has there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineName {
    /// The name.
    pub name: String,
    /// Set on purpose, not the computer's name for want of one.
    pub set: bool,
}

/// What a token join brought (idn-site-manager.md §SM.4.4): written into a slot by [`SiteStore::join`].
#[derive(Debug, Clone)]
pub struct Joined {
    /// The site's CA (DER).
    pub ca: Vec<u8>,
    /// This machine's certificate (DER), checked to be for its key, from that CA.
    pub cert: Vec<u8>,
    /// The site's revocation list (DER; may be empty).
    pub crl: Vec<u8>,
    /// The link's addresses (the token's).
    pub urls: Vec<String>,
    /// This machine's name at the site, as its answer gave it.
    pub name: String,
    /// That name is the site's own for the machine (its token's, or the one it knew the
    /// machine by); `false`: the one the machine offered, come back.
    pub name_given: bool,
    /// The site's name, when its answer gave one.
    pub site_name: Option<String>,
    /// The tags the site gave this machine.
    pub tags: BTreeMap<String, String>,
}

/// `link.json` in a slot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LinkFile {
    #[serde(default)]
    urls: Vec<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

/// Called just before the active site is left, while its link is still up (the link
/// tells the Site Manager, §N.43.3).
pub type OnLeave = std::sync::Arc<dyn Fn() + Send + Sync>;

/// The link as it is now, for the Node's status and its sites (§N.43.1): the slot it
/// reaches and whether it is connected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkNow {
    /// The slot (`site-N`) whose site the link reaches.
    pub slot: String,
    /// Connected to its Site Manager now (false: connecting, or waiting to try again).
    pub connected: bool,
    /// `quic` or `websocket`, while connected.
    pub transport: Option<&'static str>,
    /// Why the last attempt failed, while not connected.
    pub error: Option<String>,
}

/// Reads the link's state: `None` while it has no site with link addresses.
pub type LinkState = std::sync::Arc<dyn Fn() -> Option<LinkNow> + Send + Sync>;

/// Reads the link client's whole status (`link::client::Status` as JSON) for the Node's
/// status (`link`, §N.46): `None` while the link isn't running.
pub type LinkStatus = std::sync::Arc<dyn Fn() -> Option<serde_json::Value> + Send + Sync>;

/// Asks the Site Manager of the site in a slot (`site-N`) about the link itself: the slot,
/// the request's type and payload; its answer's status and payload
/// (`LinkClient::ask_site`). Blocks until answered, for some seconds at most.
pub type SiteAsk =
    std::sync::Arc<dyn Fn(&str, &str, Vec<u8>) -> io::Result<(u8, Vec<u8>)> + Send + Sync>;

/// Joins a site by an `IDNJ1-…` token through the link (`LinkClient::enrol`): `None`
/// while the link isn't running.
pub type TokenJoin = std::sync::Arc<dyn Fn(&str) -> Option<io::Result<()>> + Send + Sync>;

/// Takes the settings the active site's Site Manager pushed over the machine's LAN trust
/// connection (`site_settings`, idn-node.md §N.45) as the link's are taken
/// (`LinkClient::take_settings`).
pub type PushedSettings = std::sync::Arc<dyn Fn(serde_json::Value) + Send + Sync>;

/// Ends a token join that still waits to be admitted (`LinkClient::cancel_waiting`): this
/// machine asks that site no more.
pub type CancelJoin = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Takes up the machine's settings, read at last ([`SiteStore::set_on_settings_read`]).
pub type SettingsRead = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Where the link's site comes from and goes to.
pub trait SiteStore: Send + Sync {
    /// The machine's key (one for every site).
    fn key(&self) -> &KeyFile;
    /// The active site, when one is active and its slot holds a certificate.
    fn active(&self) -> Option<LinkSite>;
    /// [`active`](Self::active), a site that couldn't be read now (out of file handles, a
    /// disk error) told apart from none: the link then keeps the site it has, and the
    /// items queued for it, and looks again. (Taken for none, one failed read emptied the
    /// outbox.) A store whose sites are files gives its own; the default is for one that
    /// can always tell.
    fn active_checked(&self) -> io::Result<Option<LinkSite>> {
        Ok(self.active())
    }
    /// Whether another site than the one in `slot` is the active one now (or none is), told
    /// without that site's files: asked while [`active_checked`](Self::active_checked) can't
    /// read the active site, so the link to the last one ends all the same. The default, no,
    /// is for a store that holds one site.
    fn switched_from(&self, _slot: &str) -> bool {
        false
    }
    /// A token join's result kept in a slot (the same site's slot if this machine has
    /// one, else a new one) and made the active site; returns the slot.
    fn join(&self, j: &Joined) -> io::Result<String>;
    /// A newer revocation list for `slot`, kept for the next connections.
    fn keep_crl(&self, slot: &str, der: &[u8]);
    /// The link addresses the Site Manager gave for `slot` at its hello (idn-link.md
    /// §L.4.5), kept for the next connections when the slot has addresses of its own (a
    /// token join's `link.json`), or in place of a LAN membership's pushed `link_urls` when
    /// it has those; a slot with neither is left as it is. Blocks (disk, and the Node's
    /// lock on its settings): not on a runtime's thread.
    fn keep_urls(&self, _slot: &str, _urls: &[String]) {}
    /// `site`'s Site Manager said over the link that it revoked this machine: the membership
    /// ends, as after a revocation list that names it. Blocks (disk, and the Node's lock on
    /// its settings): not on a runtime's thread. A store that keeps the site is asked for it
    /// again, and the link refused again.
    fn revoked(&self, site: &LinkSite);
    /// Leaves the active site (its slot forgotten), calling the [`OnLeave`] set first.
    fn leave(&self) -> io::Result<()>;
    /// Whether this machine may join the site whose CA has the fingerprint
    /// `ca_fingerprint` (the token's) now; why not, else (a machine its site locked, one
    /// that runs its site's Site Manager, or one that remembers `sites.max` sites and not
    /// this one). Asked before the token is used: a join the Node then refuses would have
    /// spent it.
    fn may_join(&self, _ca_fingerprint: &[u8; 32]) -> io::Result<()> {
        Ok(())
    }
    /// What to call just before the active site is left (however it is left).
    fn set_on_leave(&self, _f: OnLeave) {}
    /// How to read the link's state (its slot, connected or not), for the store's own
    /// status.
    fn set_link_state(&self, _f: LinkState) {}
    /// How to read the link client's whole status, for the Node's status (`link`).
    fn set_link_status(&self, _f: LinkStatus) {}
    /// How to ask the site's Site Manager over the link, for the Node's alerts while the
    /// machine has no trust connection to it.
    fn set_site_ask(&self, _f: SiteAsk) {}
    /// How to join a site by token through the link, for the Node's own join (one join
    /// taking a code or a token, §N.46).
    fn set_token_join(&self, _f: TokenJoin) {}
    /// How to end a token join still waiting to be admitted, for the Node's own join by
    /// code, switch by hand and leave.
    fn set_cancel_join(&self, _f: CancelJoin) {}
    /// How to take settings the Site Manager pushes over the LAN trust connection (one
    /// push, two ways: idn-site-manager.md §SM.5.3).
    fn set_pushed_settings(&self, _f: PushedSettings) {}
    /// What to call once the machine's settings are read at last, after a start that couldn't
    /// read them: the modules and the local MQTT endpoint take theirs up then.
    fn set_on_settings_read(&self, _f: SettingsRead) {}
    /// The Node's status as its panel and API give it (`NodeStatus` as JSON), for the
    /// local API's `GET /status` (§N.46); `None` without one here (a link on its own, or
    /// a Node whose panel isn't running).
    fn node_status(&self) -> Option<serde_json::Value> {
        None
    }
    /// Whether the program hosting the Node runs a Site Manager beside it, in the same
    /// process: its broker has the MQTT port then.
    fn site_manager_beside(&self) -> bool {
        false
    }
    /// The Node's name now, in its active site (a rename while the link runs counts at
    /// once); `None` (or empty): no Node holds the name here, and it is the one in the
    /// machine's own files, else the one the link started with (its `LinkConfig`'s
    /// `name`), taken as set on purpose.
    /// Never blocks on more than the Node's settings in memory.
    fn machine_name(&self) -> Option<MachineName> {
        None
    }
    /// The machine's name in the site kept in `slot`, offered at each hello there: one a
    /// site gave the machine is that site's only, whichever is active now.
    fn machine_name_in(&self, _slot: &str) -> Option<MachineName> {
        self.machine_name()
    }
    /// The machine's name for the site whose CA has the fingerprint `ca_fingerprint`,
    /// offered as it joins there by token: the one a person set, or that site gave it
    /// before; never one another site gave it.
    fn machine_name_for(&self, _ca_fingerprint: &[u8; 32]) -> Option<MachineName> {
        self.machine_name()
    }
    /// Joins a site with a join code from its Site Manager (§N.11.8): the Node's own
    /// join. Refused where no Node holds the site here.
    fn join_by_code(&self, _code: &str) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "joining by code needs the IDN Node",
        ))
    }
    /// Remote support (§N.48), once the modules run: the store hands it the remote-support
    /// requests that come over the trust connection (idn-site-manager.md §SM.10.7). The
    /// Node's own type, as `Any` (this crate doesn't know it).
    fn set_remote_support(&self, _r: std::sync::Weak<dyn std::any::Any + Send + Sync>) {}
    /// Puts the Node's keys of the settings document (`node.toml`, §N.45) in force as a
    /// change made on this machine, and saves them there: each key given set, the others
    /// as they are, all checked before any is taken. `Ok(false)`: no Node holds them here
    /// (the caller writes them to the file as given).
    fn set_node_settings(&self, _part: &toml::Table) -> io::Result<bool> {
        Ok(false)
    }
    /// Runs a command the Site Manager sent over the link (`idn.identify`, `idn.restart`:
    /// `idn_open_protocol::node::command`) with the Node's one handler, the one its trust
    /// connection's commands take too (idn-site-manager.md §SM.7.6). Refused where no Node
    /// holds the machine's screens and services.
    fn run_command(&self, _c: &idn_open_protocol::node::command::Command) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this needs the IDN Node",
        ))
    }
    /// The Node's report as its trust connection sends it (idn-node.md §N.11.2), for what
    /// the link carries of it (its services) and the Site Manager's read of it there
    /// (`idn.node_report`); `None` where no Node runs here.
    fn node_report(&self) -> Option<idn_open_protocol::xml::Element> {
        None
    }
    /// Takes the site's settings for this machine sent over the link to a Node with no
    /// trust connection (`idn.node_set`: an `idn_node_set` of settings as attributes,
    /// idn-node.md §N.11.2), as that connection's are taken; the answer, an
    /// `idn_node_set_result`. `slot`: the slot whose site's link it came on (one from a
    /// site switched away from is not applied). Refused where no Node holds the
    /// machine's settings.
    fn node_set(
        &self,
        _m: &idn_open_protocol::xml::Element,
        _slot: &str,
    ) -> io::Result<idn_open_protocol::xml::Element> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this needs the IDN Node",
        ))
    }
}

/// `link.json` of slot folder `dir`; `None` when there is none. One that can't be read now
/// is an error and stays where it is. One that reads but is damaged is set aside, logged,
/// and there is none from then on. (Left in place, it read as "not now" for ever, and the
/// link never got past it.)
fn read_link_file(dir: &Path) -> io::Result<Option<LinkFile>> {
    let path = dir.join(LINK_FILE);
    match idn_common::fsutil::load_saved_in_place(&path, |b| serde_json::from_slice(b).ok()) {
        Ok(f) => Ok(f),
        Err(why) if idn_common::fsutil::still_there(&path) => Err(io::Error::other(why)),
        Err(why) => {
            idn_open_protocol::log::log(&format!(
                "link: the site's link addresses were damaged: {why}; joining the site again by token brings them back"
            ));
            Ok(None)
        }
    }
}

/// Whether slot folder `dir` has link addresses of its own (`link.json` from a token
/// join, with at least one address; one there that can't be read now counts).
pub fn has_link_file(dir: &Path) -> bool {
    match read_link_file(dir) {
        Ok(f) => f.is_some_and(|f| !f.urls.is_empty()),
        Err(_) => true,
    }
}

/// The file at `path`; `None` only when there is none, any other failure an error that
/// names it.
fn read_there(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// The id of a CA (the first 16 hex digits of its fingerprint), if it reads.
pub fn ca_id(ca: &[u8]) -> Option<String> {
    let a = idn_open_protocol::trust::pki::Anchor::new(ca.to_vec()).ok()?;
    Some(a.ca_id().to_owned())
}

/// Reads the link's view of slot folder `dir` (named `slot`): `None` without a
/// certificate; an error when a file that is there can't be read now, or the site's
/// certificate is damaged (never taken for no site: nobody can tell which site it is, and
/// joining it again writes it anew). `fallback_urls`: the addresses when the slot has no `link.json` (a LAN
/// membership the site gave link addresses by its pushed settings).
pub fn read_slot(
    dir: &Path,
    slot: &str,
    fallback_urls: Vec<String>,
) -> io::Result<Option<LinkSite>> {
    let Some(ca) = read_there(&dir.join("ca.crt"))? else {
        return Ok(None);
    };
    let Some(cert) = read_there(&dir.join("device.crt"))? else {
        return Ok(None);
    };
    // (Read as a site with no id, the outbox was emptied as another one's.)
    if ca_id(&ca).is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{}: the site's certificate is damaged; joining the site again brings it back",
                dir.join("ca.crt").display()
            ),
        ));
    }
    let crl = read_there(&dir.join("crl.der"))?.unwrap_or_default();
    let (urls, name, tags) = match read_link_file(dir)? {
        Some(f) => (
            if f.urls.is_empty() {
                fallback_urls
            } else {
                f.urls
            },
            f.name,
            f.tags,
        ),
        None => (fallback_urls, String::new(), BTreeMap::new()),
    };
    // The certificate's own name when the site gave none here.
    let name = if name.is_empty() {
        idn_open_protocol::trust::pki::Anchor::new(ca.clone())
            .and_then(|a| a.verify_with(&cert, false))
            .map(|i| i.name)
            .unwrap_or_default()
    } else {
        name
    };
    Ok(Some(LinkSite {
        slot: slot.to_owned(),
        urls,
        ca,
        cert,
        crl,
        name,
        tags,
    }))
}

/// Writes a token join into slot folder `dir`: this machine's key put there first (the
/// trust code checks the certificate against the key in the folder), the CA and
/// certificate through the trust code ([`idn_open_protocol::trust::install_issued`]: signed
/// by that CA, for this key), the revocation list, and `link.json`.
pub fn write_slot(dir: &Path, key_file: &Path, j: &Joined) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let _ = idn_common::fsutil::private_dir(dir);
    let key = std::fs::read(key_file)?;
    let in_slot = dir.join("device.key");
    if std::fs::read(&in_slot).ok().as_deref() != Some(key.as_slice()) {
        idn_common::fsutil::write_private(&in_slot, &key)?;
    }
    // (The same site joined again: what its list named before is named still. Another site's
    // list isn't of this CA, and goes.)
    let crl = with_held(&j.ca, dir, &j.crl).or_else(|e| {
        idn_open_protocol::log::log(&format!(
            "link: the revocation list the site gave can't be used: {e}"
        ));
        with_held(&j.ca, dir, &[])
    })?;
    idn_open_protocol::trust::install_issued(dir, &j.ca, &j.cert)?;
    if crl.is_empty() {
        let _ = std::fs::remove_file(dir.join("crl.der"));
    } else {
        idn_common::fsutil::write_private(&dir.join("crl.der"), &crl)?;
    }
    let f = LinkFile {
        urls: j.urls.clone(),
        name: j.name.clone(),
        tags: j.tags.clone(),
    };
    idn_common::fsutil::write_atomic(
        &dir.join(LINK_FILE),
        &serde_json::to_vec_pretty(&f).map_err(idn_common::err::other)?,
    )
}

/// Puts `urls` in place of the addresses in slot folder `dir`'s `link.json`, when it has
/// one with addresses and they differ; true when written.
pub fn write_urls(dir: &Path, urls: &[String]) -> io::Result<bool> {
    let Some(mut f) = read_link_file(dir)? else {
        return Ok(false);
    };
    if f.urls.is_empty() || urls.is_empty() || f.urls == urls {
        return Ok(false);
    }
    f.urls = urls.to_vec();
    idn_common::fsutil::write_atomic(
        &dir.join(LINK_FILE),
        &serde_json::to_vec_pretty(&f).map_err(idn_common::err::other)?,
    )?;
    Ok(true)
}

/// [`write_urls`], logged.
pub fn keep_urls_in(dir: &Path, urls: &[String]) {
    match write_urls(dir, urls) {
        Ok(true) => idn_open_protocol::log::log(&format!(
            "link: the Site Manager's addresses are now {}",
            urls.join(", ")
        )),
        Ok(false) => {}
        Err(e) => idn_open_protocol::log::log(&format!(
            "link: the Site Manager's new addresses weren't kept ({}): {e}",
            dir.display()
        )),
    }
}

/// The most addresses a link's list has once one is added to it ([`urls_at`]).
const URLS_MOST: usize = 16;

/// The host of the link address `url`, where it is an IPv4 address in numbers and not this
/// machine itself.
fn v4_host(url: &str) -> Option<(&str, Ipv4Addr)> {
    let rest = url.split_once("://")?.1;
    let (host, _) = idn_common::net::split_host(rest.split(['/', '?']).next()?);
    let ip: Ipv4Addr = host.parse().ok()?;
    (!ip.is_loopback()).then_some((host, ip))
}

/// The link addresses `urls` for a site whose Site Manager is reached at `at` now: each one
/// in numbers also at `at`, with its own scheme, port and path, before all the others. Those
/// stay, also of another network (the site may be back there tomorrow); past [`URLS_MOST`]
/// the last ones of a private network go first. `None` when that changes nothing. Names are
/// left as they are: they are looked up at each connection. Only where the link *tries*:
/// every connection is checked against the site's CA.
pub fn urls_at(urls: &[String], at: Ipv4Addr) -> Option<Vec<String>> {
    if at.is_loopback() || at.is_unspecified() {
        return None;
    }
    let mut all: Vec<String> = Vec::new();
    for u in urls {
        if let Some((host, _)) = v4_host(u) {
            let there = u.replacen(host, &at.to_string(), 1);
            if !all.contains(&there) {
                all.push(there);
            }
        }
    }
    let first = all.len();
    for u in urls {
        if !all.contains(u) {
            all.push(u.clone());
        }
    }
    while all.len() > URLS_MOST {
        let private =
            |u: &String| v4_host(u).is_some_and(|(_, ip)| ip.is_private() || ip.is_link_local());
        let last = all.iter().skip(first).rposition(private);
        all.remove(last.map_or(all.len() - 1, |i| first + i));
    }
    (all != urls).then_some(all)
}

/// The revocation lists `der` (empty: none) of the site CA `ca`, and beside them what the
/// ones kept in slot folder `dir` name that they don't (§E.10.6: a revocation is never taken
/// back, by a site restored from a backup either). An error when `der` isn't that CA's, or
/// the ones kept can't be read now: they are then left as they are.
fn with_held(ca: &[u8], dir: &Path, der: &[u8]) -> io::Result<Vec<u8>> {
    let held = read_there(&dir.join("crl.der"))?.unwrap_or_default();
    idn_open_protocol::trust::pki::merged_crls(ca, &held, der)
}

/// Keeps a newer revocation list in slot folder `dir`, with what the ones there name beside.
pub fn write_crl(dir: &Path, der: &[u8]) {
    let path = dir.join("crl.der");
    // Not kept: the newer list holds for this connection only; the next start reads the
    // older one until the Site Manager sends it again.
    let kept = std::fs::read(dir.join("ca.crt"))
        .and_then(|ca| with_held(&ca, dir, der))
        .and_then(|der| idn_common::fsutil::write_private(&path, &der));
    if let Err(e) = kept {
        idn_open_protocol::log::log(&format!(
            "link: the revocation list wasn't kept ({}): {e}",
            path.display()
        ));
    }
}

/// A link client with no Node around it (tests, `idn-fake-machine`): its folder laid out
/// as a Node's state with one remembered site, always active once joined (`device.key`,
/// `sites/site-1/`). A token join replaces that site; one that revokes the machine is let go
/// of.
pub struct Standalone {
    dir: PathBuf,
    /// Held while the slot is changed whole: a join, a leave, a revocation.
    changing: std::sync::Mutex<()>,
    key: KeyFile,
    on_leave: std::sync::Mutex<Option<OnLeave>>,
}

/// The one slot of a [`Standalone`].
const STANDALONE_SLOT: &str = "site-1";
/// A join's slot while it is written, and the slot before it until the new one is in its
/// place: beside the slot, never read as one.
const SLOT_NEW: &str = "site-1.new";
const SLOT_OLD: &str = "site-1.old";

/// Removes folder `d` and what is in it; none there is fine.
fn remove_folder(d: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(d) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

impl Standalone {
    /// On folder `dir` (made if missing; its key made on first use).
    pub fn open(dir: &Path) -> io::Result<Standalone> {
        std::fs::create_dir_all(dir)?;
        let key = KeyFile::load_or_create(&dir.join("device.key"))?;
        let s = Standalone {
            dir: dir.to_owned(),
            changing: std::sync::Mutex::new(()),
            key,
            on_leave: std::sync::Mutex::new(None),
        };
        if let Err(e) = s.finish_join() {
            idn_open_protocol::log::log(&format!(
                "link: a join cut short isn't put right yet: {}: {e}",
                dir.display()
            ));
        }
        Ok(s)
    }

    /// A join cut short (a power cut) while it changed the slots: finished when the old one
    /// was moved aside already (the new one was whole by then), else what it wrote goes.
    fn finish_join(&self) -> io::Result<()> {
        let sites = self.dir.join("sites");
        let (slot, new, old) = (self.slot_dir(), sites.join(SLOT_NEW), sites.join(SLOT_OLD));
        if !slot.try_exists()? && old.try_exists()? {
            let whole = matches!(read_slot(&new, STANDALONE_SLOT, Vec::new()), Ok(Some(_)));
            std::fs::rename(if whole { &new } else { &old }, &slot)?;
        }
        for d in [&new, &old] {
            if let Err(e) = remove_folder(d) {
                idn_open_protocol::log::log(&format!("link: {}: {e}", d.display()));
            }
        }
        Ok(())
    }

    fn slot_dir(&self) -> PathBuf {
        self.dir.join("sites").join(STANDALONE_SLOT)
    }

    /// Removes the slot, and what a join left beside it first: found alone, the old slot
    /// would come back. (`changing` is held.)
    fn remove_slot(&self) -> io::Result<()> {
        let sites = self.dir.join("sites");
        for d in [SLOT_NEW, SLOT_OLD] {
            remove_folder(&sites.join(d))?;
        }
        remove_folder(&self.slot_dir())
    }

    /// Removes what is left of a site whose certificate is gone (one that revoked this
    /// machine); a site held stays.
    pub fn clear_without_certificate(&self) -> io::Result<()> {
        let _one = idn_common::sync::LockOk::lock_ok(&self.changing);
        match self.active_checked()? {
            Some(_) => Ok(()),
            None => self.remove_slot(),
        }
    }
}

impl SiteStore for Standalone {
    fn key(&self) -> &KeyFile {
        &self.key
    }

    fn active(&self) -> Option<LinkSite> {
        self.active_checked().ok().flatten()
    }

    fn active_checked(&self) -> io::Result<Option<LinkSite>> {
        read_slot(&self.slot_dir(), STANDALONE_SLOT, Vec::new())
    }

    fn join(&self, j: &Joined) -> io::Result<String> {
        // Written whole beside the last site's slot, then put in its place. (The last one was
        // removed first: a write that failed left the machine with no site at all.)
        let _one = idn_common::sync::LockOk::lock_ok(&self.changing);
        let sites = self.dir.join("sites");
        let (slot, new, old) = (self.slot_dir(), sites.join(SLOT_NEW), sites.join(SLOT_OLD));
        remove_folder(&new)?;
        // (The last one's revocation list goes along: `write_slot` keeps what of it is the
        // same site's.)
        if let Some(crl) = read_there(&slot.join("crl.der")).unwrap_or_default() {
            std::fs::create_dir_all(&new)?;
            idn_common::fsutil::write_private(&new.join("crl.der"), &crl)?;
        }
        if let Err(e) = write_slot(&new, &self.dir.join("device.key"), j) {
            let _ = remove_folder(&new);
            return Err(e);
        }
        remove_folder(&old)?;
        let had = match std::fs::rename(&slot, &old) {
            Ok(()) => true,
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        if let Err(e) = std::fs::rename(&new, &slot) {
            if had {
                let _ = std::fs::rename(&old, &slot);
            }
            return Err(e);
        }
        let _ = idn_common::fsutil::sync_dir(&sites);
        let _ = remove_folder(&old);
        Ok(STANDALONE_SLOT.to_owned())
    }

    fn keep_crl(&self, slot: &str, der: &[u8]) {
        if slot == STANDALONE_SLOT {
            write_crl(&self.slot_dir(), der);
        }
    }

    fn keep_urls(&self, slot: &str, urls: &[String]) {
        if slot == STANDALONE_SLOT {
            keep_urls_in(&self.slot_dir(), urls);
        }
    }

    fn revoked(&self, site: &LinkSite) {
        let _one = idn_common::sync::LockOk::lock_ok(&self.changing);
        // (Only of the certificate it was refused with: joined again since, the machine has a
        // new one.)
        if !matches!(self.active_checked(), Ok(Some(now)) if now.same_link(site)) {
            return;
        }
        // (Its certificate first: without it nothing left there is a site.)
        let r = std::fs::remove_file(self.slot_dir().join("device.crt"))
            .and_then(|()| self.remove_slot());
        idn_open_protocol::log::log(&match r {
            Ok(()) => {
                "link: the site revoked this machine: it is let go of; join again to come back"
                    .to_owned()
            }
            Err(e) => format!(
                "link: the site revoked this machine, and what is kept of it can't be removed: {e}"
            ),
        });
    }

    fn set_on_leave(&self, f: OnLeave) {
        *idn_common::sync::LockOk::lock_ok(&self.on_leave) = Some(f);
    }

    fn leave(&self) -> io::Result<()> {
        let f = idn_common::sync::LockOk::lock_ok(&self.on_leave).clone();
        // (One that can't be read now is left all the same: told if its link is up.)
        if let Some(f) = f
            && !matches!(self.active_checked(), Ok(None))
        {
            f();
        }
        let _one = idn_common::sync::LockOk::lock_ok(&self.changing);
        self.remove_slot()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Site Manager at a new address, on another subnet too, is tried there first on the
    /// link's own ports; the addresses had and the names stay, up to a number.
    #[test]
    fn the_links_addresses_move_with_the_site_manager() {
        let list = |l: &[&str]| l.iter().map(|u| u.to_string()).collect::<Vec<_>>();
        let had = list(&[
            "idn://192.168.10.10:29206",
            "wss://192.168.10.10:29207/idn/link",
            "wss://sm.example/idn/link",
        ]);
        assert_eq!(urls_at(&had, Ipv4Addr::new(192, 168, 10, 10)), None);
        let there = Ipv4Addr::new(10, 20, 30, 40);
        let moved = urls_at(&had, there).unwrap();
        assert_eq!(
            moved[..2],
            list(&[
                "idn://10.20.30.40:29206",
                "wss://10.20.30.40:29207/idn/link"
            ])
        );
        assert_eq!(moved[2..], had);
        assert_eq!(urls_at(&moved, there), None, "once");
        // Names alone, this machine itself, no address at all: nothing to add.
        let names = list(&["wss://sm.example/idn/link", "idn://127.0.0.1:29206"]);
        assert_eq!(urls_at(&names, there), None);
        assert_eq!(urls_at(&had, Ipv4Addr::LOCALHOST), None);
        assert_eq!(urls_at(&[], there), None);
        // Many moves: the newest first, and the name is never pushed out.
        let mut now = had;
        for net in 0..30 {
            now = urls_at(&now, Ipv4Addr::new(10, 1, net, 9)).unwrap();
        }
        assert_eq!(now.len(), URLS_MOST);
        assert_eq!(now[0], "idn://10.1.29.9:29206");
        assert_eq!(now.last().unwrap(), "wss://sm.example/idn/link");
    }

    /// A join keeps the last site until the new one is whole in its place, also when it is cut
    /// short at any point.
    #[test]
    fn a_join_that_fails_keeps_the_last_site() {
        use idn_open_protocol::trust::pki::Ca;
        let d = idn_common::testing::TempDir::new("link-standalone-join");
        let s = Standalone::open(&d).unwrap();
        let site = |name: &str| {
            let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
            let (cert, _) = ca.issue(&s.key().spki(), name, "app").unwrap();
            Joined {
                ca: ca.cert_der(),
                cert,
                crl: Vec::new(),
                urls: vec!["wss://sm.example/l".into()],
                name: name.into(),
                name_given: true,
                site_name: None,
                tags: BTreeMap::new(),
            }
        };
        let name = |s: &Standalone| s.active().map(|a| a.name);
        s.join(&site("first")).unwrap();
        // Not written: a certificate that isn't from that CA.
        let mut bad = site("bad");
        bad.ca = site("other").ca;
        assert!(s.join(&bad).is_err());
        assert_eq!(name(&s).as_deref(), Some("first"));
        s.join(&site("second")).unwrap();
        assert_eq!(name(&s).as_deref(), Some("second"));
        let sites = d.join("sites");
        let left = || std::fs::read_dir(&sites).unwrap().count();
        assert_eq!(left(), 1, "nothing beside it");
        // Cut short while the new one was written: the last one stays.
        std::fs::create_dir(sites.join(SLOT_NEW)).unwrap();
        assert_eq!(
            name(&Standalone::open(&d).unwrap()).as_deref(),
            Some("second")
        );
        assert_eq!(left(), 1);
        // Between the two moves, with the new one not whole: the last one comes back.
        std::fs::rename(sites.join(STANDALONE_SLOT), sites.join(SLOT_OLD)).unwrap();
        std::fs::create_dir(sites.join(SLOT_NEW)).unwrap();
        assert_eq!(
            name(&Standalone::open(&d).unwrap()).as_deref(),
            Some("second")
        );
        // The same with the new one whole: it takes its place.
        std::fs::rename(sites.join(STANDALONE_SLOT), sites.join(SLOT_OLD)).unwrap();
        write_slot(&sites.join(SLOT_NEW), &d.join("device.key"), &site("third")).unwrap();
        assert_eq!(
            name(&Standalone::open(&d).unwrap()).as_deref(),
            Some("third")
        );
        assert_eq!(left(), 1);
        s.leave().unwrap();
        assert_eq!(name(&Standalone::open(&d).unwrap()), None);
    }

    /// A site that revoked this machine is let go of, also after a restart; said of another
    /// certificate (one from before a new join), nothing is.
    #[test]
    fn a_site_that_revoked_the_machine_is_let_go() {
        use idn_open_protocol::trust::pki::Ca;
        let d = idn_common::testing::TempDir::new("link-standalone-revoked");
        let s = Standalone::open(&d).unwrap();
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let join = || {
            let (cert, _) = ca.issue(&s.key().spki(), "PC", "app").unwrap();
            s.join(&Joined {
                ca: ca.cert_der(),
                cert,
                crl: Vec::new(),
                urls: vec!["wss://sm.example/l".into()],
                name: "PC".into(),
                name_given: true,
                site_name: None,
                tags: BTreeMap::new(),
            })
            .unwrap();
            s.active().unwrap()
        };
        let site = join();
        s.revoked(&LinkSite {
            cert: vec![1],
            ..site.clone()
        });
        s.clear_without_certificate().unwrap();
        assert_eq!(s.active().as_ref(), Some(&site));
        s.revoked(&site);
        assert!(s.active().is_none() && !s.slot_dir().exists());
        assert!(Standalone::open(&d).unwrap().active().is_none());
        // The machine keeps its key, and may join again.
        assert!(join().cert != site.cert);
    }

    /// The list kept in a slot only grows: a newer one of the site that lacks a revocation
    /// is kept beside the one that has it, however it comes; another site's starts anew.
    #[test]
    fn a_kept_revocation_list_loses_nothing() {
        use idn_open_protocol::trust::pki::{Anchor, Ca, KeyFile};
        let d = idn_common::testing::TempDir::new("link-crl-grows");
        let slot = d.join("site-1");
        let key = d.join("device.key");
        let dev = KeyFile::load_or_create(&key).unwrap();
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let joined = |ca: &Ca, crl: Vec<u8>| Joined {
            urls: vec!["wss://sm.example/l".into()],
            ca: ca.cert_der(),
            cert: ca.issue(&dev.spki(), "Booth", "app").unwrap().0,
            crl,
            name: "Booth".into(),
            name_given: true,
            site_name: None,
            tags: Default::default(),
        };
        let (one, two) = (vec![0x11; 16], vec![0x22; 16]);
        let held = || {
            let anchor = Anchor::new(std::fs::read(slot.join("ca.crt")).unwrap()).unwrap();
            let der = std::fs::read(slot.join("crl.der")).unwrap();
            anchor.accept_crl(&der).unwrap().unwrap().serials
        };
        let first = ca.crl(5, std::slice::from_ref(&one)).unwrap();
        write_slot(&slot, &key, &joined(&ca, first)).unwrap();
        write_crl(&slot, &ca.crl(6, std::slice::from_ref(&two)).unwrap());
        let both = std::collections::BTreeSet::from([one, two.clone()]);
        assert_eq!(held(), both);
        write_slot(&slot, &key, &joined(&ca, ca.crl(7, &[]).unwrap())).unwrap();
        assert_eq!(held(), both, "joined again");
        // Not the site's, or cut short: what is kept stays.
        let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let newer = ca.crl(8, &[]).unwrap();
        for bad in [
            &other.crl(9, &[]).unwrap()[..],
            &newer[..newer.len() - 1],
            b"",
        ] {
            write_crl(&slot, bad);
            write_slot(&slot, &key, &joined(&ca, bad.to_vec())).unwrap();
            assert_eq!(held(), both);
        }
        // The same where a join makes the slot anew.
        let s = Standalone::open(&d.join("alone")).unwrap();
        let join = |ca: &Ca, crl| {
            let cert = ca.issue(&s.key().spki(), "Booth", "app").unwrap().0;
            s.join(&Joined {
                cert,
                ..joined(ca, crl)
            })
            .unwrap();
            let anchor = Anchor::new(ca.cert_der()).unwrap();
            let der = std::fs::read(s.slot_dir().join("crl.der")).unwrap();
            anchor.accept_crl(&der).unwrap().unwrap().serials
        };
        let full: Vec<Vec<u8>> = both.iter().cloned().collect();
        assert_eq!(join(&ca, ca.crl(7, &full).unwrap()), both);
        assert_eq!(join(&ca, ca.crl(8, &[]).unwrap()), both);
        let theirs = other.crl(1, std::slice::from_ref(&two)).unwrap();
        write_slot(&slot, &key, &joined(&other, theirs)).unwrap();
        assert_eq!(held(), [two].into(), "another site's");
    }

    /// A file of the slot that can't be read now is an error, never "no site" or "no link
    /// addresses"; it stays where it is, and the slot reads as before once it can.
    #[test]
    fn a_slot_that_cant_be_read_is_not_no_site() {
        let d = idn_common::testing::TempDir::new("link-slot-unread");
        let read = || read_slot(&d, "site-1", vec!["wss://lan.example/l".into()]);
        assert_eq!(read().unwrap(), None, "an empty slot");
        let link = br#"{"urls": ["wss://sm.example/l"], "name": "Booth"}"#;
        let ca = {
            use idn_open_protocol::trust::pki::{Ca, KeyFile};
            let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
            ca.cert_der()
        };
        let files: [(&str, &[u8]); 4] = [
            ("ca.crt", &ca),
            ("device.crt", b"cert"),
            ("crl.der", b"crl"),
            (LINK_FILE, link),
        ];
        for (name, bytes) in files {
            std::fs::write(d.join(name), bytes).unwrap();
        }
        let whole = read().unwrap().expect("a site");
        assert_eq!(whole.urls, ["wss://sm.example/l"]);
        for (name, bytes) in files {
            // (A folder in its place: there, and not readable as a file.)
            let p = d.join(name);
            std::fs::remove_file(&p).unwrap();
            std::fs::create_dir(&p).unwrap();
            assert!(read().is_err(), "{name}");
            assert!(p.is_dir(), "{name}: left in place");
            std::fs::remove_dir(&p).unwrap();
            std::fs::write(&p, bytes).unwrap();
            assert_eq!(read().unwrap().as_ref(), Some(&whole), "{name}");
        }
        // The site's certificate damaged: not known which site it is, never none, and left
        // where it is.
        let p = d.join("ca.crt");
        for bad in [&b""[..], b"not a certificate", &ca[..ca.len() / 2]] {
            std::fs::write(&p, bad).unwrap();
            assert!(read().is_err());
            assert_eq!(std::fs::read(&p).unwrap(), bad);
        }
        std::fs::write(&p, &ca).unwrap();
        assert_eq!(read().unwrap().as_ref(), Some(&whole));
        // Damaged: set aside, and from then on as with none at all: a membership of the
        // LAN's, at the addresses its site gave.
        let p = d.join(LINK_FILE);
        std::fs::write(&p, b"{\"urls\": [").unwrap();
        for _ in 0..2 {
            assert_eq!(read().unwrap().unwrap().urls, ["wss://lan.example/l"]);
        }
        let aside = idn_common::fsutil::set_aside_copies(&p);
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read(&aside[0]).unwrap(), b"{\"urls\": [");
        assert!(!p.exists() && !has_link_file(&d));
        assert!(!write_urls(&d, &["wss://new.example/l".into()]).unwrap());
    }
}
