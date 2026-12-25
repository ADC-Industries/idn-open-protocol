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
    /// How to join a site by token through the link, for the Node's own join (one join
    /// taking a code or a token, §N.46).
    fn set_token_join(&self, _f: TokenJoin) {}
    /// How to end a token join still waiting to be admitted, for the Node's own join by
    /// code, switch by hand and leave.
    fn set_cancel_join(&self, _f: CancelJoin) {}
    /// How to take settings the Site Manager pushes over the LAN trust connection (one
    /// push, two ways: idn-site-manager.md §SM.5.3).
    fn set_pushed_settings(&self, _f: PushedSettings) {}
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
/// certificate; an error when a file that is there can't be read now (never taken for no
/// site). `fallback_urls`: the addresses when the slot has no `link.json` (a LAN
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
    idn_open_protocol::trust::install_issued(dir, &j.ca, &j.cert)?;
    if j.crl.is_empty() {
        let _ = std::fs::remove_file(dir.join("crl.der"));
    } else {
        idn_common::fsutil::write_private(&dir.join("crl.der"), &j.crl)?;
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

/// Keeps a newer revocation list in slot folder `dir`.
pub fn write_crl(dir: &Path, der: &[u8]) {
    let path = dir.join("crl.der");
    // Not kept: the newer list holds for this connection only; the next start reads the
    // older one until the Site Manager sends it again.
    if let Err(e) = idn_common::fsutil::write_private(&path, der) {
        idn_open_protocol::log::log(&format!(
            "link: the revocation list wasn't kept ({}): {e}",
            path.display()
        ));
    }
}

/// A link client with no Node around it (tests, `idn-fake-machine`): its folder laid out
/// as a Node's state with one remembered site, always active once joined (`device.key`,
/// `sites/site-1/`). A token join replaces that site.
pub struct Standalone {
    dir: PathBuf,
    key: KeyFile,
    on_leave: std::sync::Mutex<Option<OnLeave>>,
}

/// The one slot of a [`Standalone`].
const STANDALONE_SLOT: &str = "site-1";

impl Standalone {
    /// On folder `dir` (made if missing; its key made on first use).
    pub fn open(dir: &Path) -> io::Result<Standalone> {
        std::fs::create_dir_all(dir)?;
        let key = KeyFile::load_or_create(&dir.join("device.key"))?;
        Ok(Standalone {
            dir: dir.to_owned(),
            key,
            on_leave: std::sync::Mutex::new(None),
        })
    }

    fn slot_dir(&self) -> PathBuf {
        self.dir.join("sites").join(STANDALONE_SLOT)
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
        let d = self.slot_dir();
        let _ = std::fs::remove_dir_all(&d);
        write_slot(&d, &self.dir.join("device.key"), j)?;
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
        match std::fs::remove_dir_all(self.slot_dir()) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file of the slot that can't be read now is an error, never "no site" or "no link
    /// addresses"; it stays where it is, and the slot reads as before once it can.
    #[test]
    fn a_slot_that_cant_be_read_is_not_no_site() {
        let d = idn_common::testing::TempDir::new("link-slot-unread");
        let read = || read_slot(&d, "site-1", vec!["wss://lan.example/l".into()]);
        assert_eq!(read().unwrap(), None, "an empty slot");
        let link = br#"{"urls": ["wss://sm.example/l"], "name": "Booth"}"#;
        let files: [(&str, &[u8]); 4] = [
            ("ca.crt", b"ca"),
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
