//! Encryption settings: trusted devices (sticky secure), `SecureConfig`, a session's credentials.

use super::*;
use idn_common::fsutil::{self, read_saved};
use std::collections::BTreeMap;
use std::sync::Weak;

/// Trusted devices as (key id, name) pairs.
type Devices = BTreeSet<(String, String)>;

/// Where the file stands against the devices remembered.
#[derive(Debug, Default)]
struct Saved {
    /// The change count the file holds.
    count: u64,
    /// The devices the file held when it was last read or written here: one gone from it
    /// since was forgotten there (by another program, or a person), one new in it was
    /// remembered there.
    held: Devices,
    /// That a save was held back, as the file couldn't be read, has been said.
    said: bool,
}

/// The devices a sticky file names (none when there is no file); `None`: it isn't text, so
/// it is damaged and was set aside, which is said. The error: it can't be read now, and
/// stays.
fn read_devices(path: &std::path::Path) -> Result<Option<Devices>, String> {
    let read = read_saved(path, |b| {
        let lines = std::str::from_utf8(b).ok()?.lines();
        Some(
            lines
                .filter_map(|l| l.split_once(' ').map(|(k, n)| (k.to_owned(), n.to_owned())))
                .collect(),
        )
    });
    match read {
        fsutil::Saved::Read(devices) => Ok(Some(devices.unwrap_or_default())),
        fsutil::Saved::Damaged(why) => {
            crate::log::log(&format!(
                "secure: the sticky file {why}; the devices it named aren't remembered"
            ));
            Ok(None)
        }
        fsutil::Saved::Unread(why) => Err(why),
    }
}

/// The folder in a state folder with a file of trusted devices for each program.
const TRUSTED_FOLDER: &str = "trusted";

/// The files of trusted devices [`StickyStore::of_program`] keeps in the state folder
/// `state` (none yet: empty).
pub fn trusted_files(state: &std::path::Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(state.join(TRUSTED_FOLDER)) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for e in entries {
        let p = e?.path();
        if p.extension().is_some_and(|x| x == "txt") {
            files.push(p);
        }
    }
    files.sort();
    Ok(files)
}

/// The names of the devices a file of trusted devices holds.
pub fn trusted_names(file: &std::path::Path) -> io::Result<BTreeSet<String>> {
    Ok(std::fs::read_to_string(file)?
        .lines()
        .filter_map(|l| l.split_once(' ').map(|(_, n)| n.to_owned()))
        .collect())
}

/// The stores with a file open in this process, by path ([`StickyStore::shared`]).
static OPEN: Mutex<BTreeMap<PathBuf, Weak<StickyStore>>> = Mutex::new(BTreeMap::new());

/// Devices this one has encrypted with before ("trusted devices").
///
/// Once two devices have encrypted, each refuses an unencrypted connection to the other
/// from then on. Otherwise an attacker could strip the encryption offer and get the
/// plain stream. When a device is replaced or reset, call
/// [`forget_all`](StickyStore::forget_all) (a "reset trusted devices" button).
///
/// [`in_memory`](StickyStore::in_memory) forgets everything at exit; for real
/// installations use [`with_file`](StickyStore::with_file), or
/// [`of_program`](StickyStore::of_program), which
/// [`Node::secure_config`](crate::node::Node::secure_config) uses.
#[derive(Debug, Default)]
pub struct StickyStore {
    /// The devices, and how often they changed (what a save has caught up with).
    seen: Arc<Mutex<(Devices, u64)>>,
    /// What the file holds; held while the file is read, written or deleted.
    saved: Arc<Mutex<Saved>>,
    path: Option<PathBuf>,
}

impl StickyStore {
    /// A store that lives as long as the process (the default in [`SecureConfig::new`]).
    pub fn in_memory() -> Arc<Self> {
        Arc::default()
    }

    /// A store kept in a text file (one `keyid name` line per device), loaded now and
    /// rewritten whenever a new device is added. A missing file starts empty. One that
    /// can't be read starts empty too, and is not written until it can be read: its
    /// devices are then joined with those remembered meanwhile. One that isn't text is set
    /// aside beside it (`NAME.bad-SECS-PID-N`), and a new one begun. The file may be
    /// another program's too: what that one remembers is kept, and what it (or a person
    /// who removes the file) forgets is forgotten here as well.
    pub fn with_file(path: PathBuf) -> Arc<Self> {
        // Not silently: downgrade protection (§E.8.5) is off for every peer until they are
        // seen again.
        let seen = read_devices(&path).unwrap_or_else(|e| {
            crate::log::log(&format!(
                "secure: can't read the sticky file {e}; starting with none remembered"
            ));
            None
        });
        let seen = seen.unwrap_or_default();
        Arc::new(StickyStore {
            saved: Arc::new(Mutex::new(Saved {
                held: seen.clone(),
                ..Default::default()
            })),
            seen: Arc::new(Mutex::new((seen, 0))),
            path: Some(path),
        })
    }

    /// [`with_file`](Self::with_file), one store for each path in this process, so that
    /// every configuration made with it knows what the others remember.
    pub fn shared(path: PathBuf) -> Arc<Self> {
        let mut open = OPEN.lock_ok();
        if let Some(s) = open.get(&path).and_then(Weak::upgrade) {
            return s;
        }
        open.retain(|_, s| s.strong_count() > 0);
        let s = Self::with_file(path.clone());
        open.insert(path, Arc::downgrade(&s));
        s
    }

    /// The [`shared`](Self::shared) store of the program `app` in the state folder `state`:
    /// `trusted/APP.txt`.
    pub fn of_program(state: &std::path::Path, app: &str) -> Arc<Self> {
        let app = fsutil::to_safe_name(app, 100).unwrap_or_else(|| "program".into());
        Self::shared(state.join(TRUSTED_FOLDER).join(format!("{app}.txt")))
    }

    #[doc(hidden)]
    pub fn contains(&self, key_id: &str, peer: &str) -> bool {
        self.seen
            .lock_ok()
            .0
            .contains(&(key_id.to_owned(), peer.to_owned()))
    }

    /// Whether `peer` is to be refused in plain text: remembered, and not forgotten in the
    /// file meanwhile (which is looked at only then).
    fn refuses(&self, key_ids: &[String], peer: &str) -> bool {
        let known = || key_ids.iter().any(|id| self.contains(id, peer));
        if !known() {
            return false;
        }
        match &self.path {
            None => true,
            Some(p) => {
                // (One that can't be read: what is remembered here stands.)
                let _ = Self::catch_up(p, &self.seen, &mut self.saved.lock_ok());
                known()
            }
        }
    }

    /// Remembered at once in this process; the file is written behind it, never on the
    /// caller's thread: this runs as a session starts, and a write with its sync took over
    /// a second on a busy disk (a machine recording), holding that session's start.
    #[doc(hidden)]
    pub fn remember(&self, key_id: &str, peer: &str) {
        let mut s = self.seen.lock_ok();
        if !s.0.insert((key_id.to_owned(), peer.to_owned())) {
            return;
        }
        s.1 += 1;
        drop(s);
        let Some(p) = self.path.clone() else { return };
        let (seen, saved) = (self.seen.clone(), self.saved.clone());
        let started = std::thread::Builder::new()
            .name("idn-sticky".into())
            .spawn(move || Self::save(&p, &seen, &saved));
        if started.is_err() {
            self.flush();
        }
    }

    /// Waits until the file holds the devices as they are now (a store dropped does so
    /// itself).
    pub fn flush(&self) {
        if let Some(p) = &self.path {
            Self::save(p, &self.seen, &self.saved);
        }
    }

    /// Takes in what others changed in the file since it was last read or written here:
    /// devices new in it are remembered, those gone from it forgotten. The error: it can't
    /// be read now.
    fn catch_up(
        p: &std::path::Path,
        seen: &Mutex<(Devices, u64)>,
        saved: &mut Saved,
    ) -> Result<(), String> {
        // (Damaged and set aside: nobody forgot what it held.)
        let Some(now) = read_devices(p)? else {
            saved.held.clear();
            return Ok(());
        };
        let mut s = seen.lock_ok();
        for gone in saved.held.difference(&now) {
            s.0.remove(gone);
        }
        s.0.extend(now.iter().cloned());
        saved.held = now;
        Ok(())
    }

    /// Writes the devices as they are now, unless the file holds them already.
    fn save(p: &std::path::Path, seen: &Mutex<(Devices, u64)>, saved: &Mutex<Saved>) {
        let mut saved = saved.lock_ok();
        if seen.lock_ok().1 == saved.count {
            return;
        }
        // (Written unread, the file would lose every device it names for good.)
        if let Err(e) = Self::catch_up(p, seen, &mut saved) {
            if !saved.said {
                saved.said = true;
                crate::log::log(&format!(
                    "secure: the sticky file can't be read ({e}): not written; repair or \
                     remove it"
                ));
            }
            return;
        }
        let (now, n) = seen.lock_ok().clone();
        let text: String = now.iter().map(|(k, n)| format!("{k} {n}\n")).collect();
        // Replaced whole or not at all (a power cut mid-write used to leave it empty).
        match fsutil::write_private(p, text.as_bytes()) {
            Ok(()) => {
                saved.count = n;
                saved.held = now;
            }
            Err(e) => crate::log::log(&format!(
                "secure: can't write the sticky file {}: {e}",
                p.display()
            )),
        }
    }

    /// Forgets every device (and deletes the file). Afterwards, devices that no longer
    /// encrypt are accepted again, and the next encrypted session is remembered anew.
    pub fn forget_all(&self) {
        // (After a write under way, and counted as saved: a save behind it finds nothing
        // to write and does not bring the file back.)
        let mut saved = self.saved.lock_ok();
        let mut s = self.seen.lock_ok();
        s.0.clear();
        s.1 += 1;
        // (Forgotten on purpose: nothing of an unread file is to be kept.)
        *saved = Saved {
            count: s.1,
            ..Default::default()
        };
        drop(s);
        if let Some(p) = &self.path {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Drop for StickyStore {
    /// What a save behind has not written yet is written now.
    fn drop(&mut self) {
        self.flush();
    }
}

/// Encryption settings for a publisher or an input. Clone it to share one
/// configuration (and one trusted-device store) between them.
///
/// Two ways to encrypt, usable together: a site **passphrase** ([`SecureConfig::new`],
/// `secure/1`), and **site trust** with per-device certificates
/// ([`SecureConfig::with_site`], `secure/2`, see [`trust`](crate::trust)). A session uses
/// site trust when both devices are enrolled in the same site, else the passphrase when
/// both share it, else no encryption (unless [`require`](SecureConfig::require) is set).
#[derive(Debug, Clone)]
pub struct SecureConfig {
    /// The key derived from the site passphrase (`secure/1`), if one is set.
    pub key: Option<Arc<SiteKey>>,
    /// This device's site membership (`secure/2`), if any.
    pub site: Option<Arc<crate::trust::Enrollment>>,
    /// "Require encryption": refuse every peer that can't encrypt with this device, NDI
    /// devices included. On a publisher it applies to all its outputs. Off by default
    /// ("encrypt when possible").
    pub require: bool,
    /// Devices encrypted with before; see [`StickyStore`].
    pub sticky: Arc<StickyStore>,
    /// The input whose site options apply (its receiver name), set by
    /// [`Input::open`](crate::input::Input::open); `None`: the device's.
    #[doc(hidden)]
    pub input_scope: Option<String>,
}

impl SecureConfig {
    /// "Encrypt when possible" with this passphrase, remembering trusted devices in
    /// memory only. Takes about 0.1 s on a modern PC (see [`SiteKey::from_passphrase`]).
    /// Refused when shorter than [`MIN_PASSPHRASE`].
    pub fn new(passphrase: &str) -> io::Result<Self> {
        Ok(SecureConfig {
            key: Some(SiteKey::from_passphrase(passphrase)?),
            site: None,
            require: false,
            sticky: StickyStore::in_memory(),
            input_scope: None,
        })
    }

    /// "Encrypt when possible" with site trust: device certificates once `enrollment` is
    /// enrolled, and its passphrase (if it has one) with devices outside the site.
    pub fn with_site(enrollment: Arc<crate::trust::Enrollment>) -> Self {
        SecureConfig {
            key: None,
            site: Some(enrollment),
            require: false,
            sticky: StickyStore::in_memory(),
            input_scope: None,
        }
    }

    /// The encryption of a sender whose encryption is the IDN Node's while no Node has
    /// answered: nothing to encrypt with, and required. Every connection is refused, none
    /// is left unencrypted; [`is_refusing`](Self::is_refusing) knows it again.
    pub fn refusing() -> Self {
        SecureConfig {
            key: None,
            site: None,
            require: true,
            sticky: StickyStore::in_memory(),
            input_scope: None,
        }
    }

    /// Whether this refuses every connection because it has nothing to encrypt with, as
    /// [`refusing`](Self::refusing) does.
    pub fn is_refusing(&self) -> bool {
        self.require && self.key.is_none() && self.site.is_none()
    }

    /// Whether "require encryption" is on now: [`require`](Self::require), the IDN Node's
    /// setting for the machine (live), or the site's option `secure.require` (§E.20),
    /// read at each connection, so that a change on the
    /// authority applies at once, without a restart. The site's `true` wins
    /// over a local `false`: it is the site's security policy.
    pub fn requires(&self) -> bool {
        self.require
            || self.site.as_ref().is_some_and(|e| e.node_requires())
            || self.site.as_ref().is_some_and(|e| {
                let (o, fp) = (e.options(), e.fingerprint());
                let view = match &self.input_scope {
                    Some(name) => o.for_input(&fp, name),
                    None => o.for_device(&fp),
                };
                view.bool("secure.require") == Some(true)
            })
    }

    /// The passphrase key in use: this configuration's own, else the site membership's
    /// (which the IDN Node may change while the program runs).
    pub fn passphrase_key(&self) -> Option<Arc<SiteKey>> {
        self.key
            .clone()
            .or_else(|| self.site.as_ref().and_then(|s| s.site_key()))
    }

    /// The `ndi_version` to send: announcing what this device can do right now. A device
    /// with a site certificate offers only `secure/2`: otherwise a revoked device that knows
    /// the passphrase could keep connecting with `secure/1`, and revocation would mean
    /// nothing (§E.10.7).
    #[doc(hidden)]
    pub fn version(&self, sender: bool) -> String {
        let ca = self.site.as_ref().and_then(|s| s.ca_id());
        let pass = self.passphrase_key();
        let key_id = if ca.is_some() {
            None
        } else {
            pass.as_ref().map(|k| k.key_id.as_str())
        };
        let pair = self.pair_offer();
        crate::ext::ndi_version_offer(
            sender,
            key_id,
            ca.as_deref(),
            pair.as_ref().map(|(f, p)| (f.as_str(), p.as_str())),
        )
    }

    /// This machine's short fingerprint and its linked computers', when it has some and
    /// isn't in a site (§E.28: a machine in a site uses its site only).
    fn pair_offer(&self) -> Option<(String, String)> {
        let site = self.site.as_ref()?;
        if site.creds().is_some() {
            return None;
        }
        let pairs = site.pairs();
        if pairs.is_empty() {
            return None;
        }
        let me = site.open_identity()?;
        let list: Vec<&str> = pairs
            .iter()
            .map(|l| crate::trust::pair::short(&l.fp))
            .collect();
        Some((
            crate::trust::pair::short(&me.fingerprint()).to_owned(),
            list.join(" "),
        ))
    }

    /// The credentials for a session, from what both sides announced (§E.10.7): `secure/2`
    /// if both list it with the same `x_idn_ca`, else `secure/1` with the same key id.
    pub(super) fn choose(
        &self,
        ours: &crate::control::Element,
        peer: &crate::control::Element,
    ) -> Option<Creds> {
        use crate::ext::lists;
        if let Some(site) = &self.site
            && lists(ours, "secure/2")
            && lists(peer, "secure/2")
            && ours.attr("x_idn_ca").is_some()
            && ours.attr("x_idn_ca") == peer.attr("x_idn_ca")
            && let Some(c) = site.creds()
        {
            return Some(Creds::Device(c, site.clone()));
        }
        // Linked computers (§E.28): each lists the other.
        if let Some(site) = &self.site
            && lists(ours, "pair/1")
            && lists(peer, "pair/1")
            && let (Some(ours_fp), Some(theirs_fp), Some(their_pairs)) = (
                ours.attr("x_idn_fp"),
                peer.attr("x_idn_fp"),
                peer.attr("x_idn_pairs"),
            )
            && their_pairs.split_whitespace().any(|p| p == ours_fp)
            && site.creds().is_none()
            && let Some(me) = site.open_identity()
        {
            let allowed: Vec<String> = site
                .pairs()
                .iter()
                .filter(|l| crate::trust::pair::short(&l.fp) == theirs_fp)
                .map(|l| l.fp.clone())
                .collect();
            if let Some(fp) = allowed.first() {
                let lease = site.pair_lease(fp);
                return Some(Creds::Pair(me, Arc::new(allowed), Some(lease)));
            }
        }
        match &self.passphrase_key() {
            Some(k)
                if lists(ours, "secure/1") && crate::ext::Active::secure_with(peer, &k.key_id) =>
            {
                Some(Creds::Passphrase(k.clone()))
            }
            _ => None,
        }
    }

    /// Whether a plain-text session with this peer must be refused because this device
    /// is in a site: an IDN peer that can't authenticate
    /// with the site's certificates is refused; NDI devices (no IDN extensions) are not,
    /// unless "require encryption" is on.
    pub(super) fn site_refuses(&self, peer: Option<&crate::control::Element>) -> bool {
        self.site.as_ref().is_some_and(|s| s.creds().is_some())
            && peer.is_some_and(|p| p.attr("x_idn_ext").is_some_and(|l| !l.trim().is_empty()))
    }

    /// Sticky records this device keeps (passphrase key id, site CA).
    fn sticky_ids(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .passphrase_key()
            .iter()
            .map(|k| k.key_id.clone())
            .collect();
        if let Some(ca) = self.site.as_ref().and_then(|s| s.ca_id()) {
            v.push(format!("ca:{ca}"));
        }
        if self.pair_offer().is_some() {
            v.push("pair".into());
        }
        v
    }

    /// Whether a plain-text session with `peer` must be refused because it encrypted
    /// before (§E.8.5).
    #[doc(hidden)]
    pub fn sticky_refuses(&self, peer: &str) -> bool {
        self.sticky.refuses(&self.sticky_ids(), peer)
    }
}

/// The credentials one encrypted session uses.
#[doc(hidden)]
#[derive(Debug, Clone)]
pub enum Creds {
    /// The passphrase-derived site certificate (`secure/1`).
    Passphrase(Arc<SiteKey>),
    /// This device's certificate from the site authority (`secure/2`).
    Device(
        Arc<crate::trust::pki::DeviceCreds>,
        Arc<crate::trust::Enrollment>,
    ),
    /// This machine's device key, with a linked computer's fingerprint (`pair/1`, §E.28),
    /// and the session's hold on the link (a link for this time only ends with its last).
    Pair(
        Arc<crate::link::Identity>,
        Arc<Vec<String>>,
        Option<Arc<crate::trust::PairLease>>,
    ),
}

impl Creds {
    /// TLS 1.3 client configuration with this ALPN.
    pub fn client_config(&self, alpn: &[u8]) -> io::Result<rustls::ClientConfig> {
        match self {
            Creds::Passphrase(k) => {
                let mut c = k.client_config()?;
                c.alpn_protocols = vec![alpn.to_vec()];
                Ok(c)
            }
            Creds::Device(d, _) => d.client_config(alpn),
            Creds::Pair(me, allowed, _) => crate::trust::pair::client_config(me, allowed, alpn),
        }
    }

    /// TLS 1.3 server configuration with this ALPN.
    pub fn server_config(&self, alpn: &[u8]) -> io::Result<rustls::ServerConfig> {
        match self {
            Creds::Passphrase(k) => {
                let mut c = k.server_config()?;
                c.alpn_protocols = vec![alpn.to_vec()];
                Ok(c)
            }
            Creds::Device(d, _) => d.server_config(alpn),
            Creds::Pair(me, allowed, _) => crate::trust::pair::server_config(me, allowed, alpn),
        }
    }

    /// `secure/1`, `secure/2` or `pair/1`.
    pub fn mode(&self) -> &'static str {
        match self {
            Creds::Passphrase(_) => "secure/1",
            Creds::Device(..) => "secure/2",
            Creds::Pair(..) => "pair/1",
        }
    }

    pub(super) fn sticky_id(&self) -> String {
        match self {
            Creds::Passphrase(k) => k.key_id.clone(),
            Creds::Device(d, _) => format!("ca:{}", d.anchor.ca_id()),
            Creds::Pair(..) => "pair".into(),
        }
    }

    /// TLS on `net` as client or server; `secure/2` sessions are registered so that a
    /// revocation closes them (§E.10.6).
    /// The TLS session, and the peer's key fingerprint (SHA-256 of its SPKI).
    pub(super) fn tls(
        &self,
        net: TcpStream,
        client: bool,
    ) -> io::Result<(TcpStream, Option<String>)> {
        let raw = net.try_clone()?;
        let conn = if client {
            let name = ServerName::try_from("idn-site").map_err(io::Error::other)?;
            rustls::Connection::Client(
                rustls::ClientConnection::new(Arc::new(self.client_config(CONTROL_ALPN)?), name)
                    .map_err(io::Error::other)?,
            )
        } else {
            rustls::Connection::Server(
                rustls::ServerConnection::new(Arc::new(self.server_config(CONTROL_ALPN)?))
                    .map_err(io::Error::other)?,
            )
        };
        let (s, peer) = wrap_with_peer(net, conn)?;
        let fp = peer
            .as_deref()
            .and_then(ed25519_public_key)
            .map(|k| crate::trust::pki::fingerprint(&crate::trust::pki::spki(&k)));
        if let (Creds::Device(_, e), Some(cert)) = (self, peer) {
            e.track_session(&cert, &raw, false)?; // under TLS: nothing plain may be written
        }
        // A linked computer's session ends when the link is removed.
        if let Creds::Pair(_, _, Some(lease)) = self {
            lease.track(&raw);
        }
        Ok((s, fp))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One more device, with no save behind it (which might look while a test changes the
    /// file).
    fn add(store: &StickyStore, key_id: &str, peer: &str) {
        let mut s = store.seen.lock_ok();
        s.0.insert((key_id.to_owned(), peer.to_owned()));
        s.1 += 1;
    }

    /// A sticky file that couldn't be read at the start is not written over: its devices
    /// are kept, joined with the new ones once it can be read.
    #[test]
    fn an_unread_sticky_file_is_not_written_over() {
        let dir = idn_common::testing::TempDir::new("sticky-unread");
        let path = dir.join("sticky");
        // A folder in the file's place can't be read.
        std::fs::create_dir(&path).unwrap();
        let store = StickyStore::with_file(path.clone());
        add(&store, "k", "new");
        store.flush();
        assert!(path.is_dir());
        assert!(store.contains("k", "new"));
        // Readable again: both.
        std::fs::remove_dir(&path).unwrap();
        std::fs::write(&path, "k old\n").unwrap();
        store.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "k new\nk old\n");
        assert!(store.contains("k", "old"));
        assert!(fsutil::set_aside_copies(&path).is_empty());
    }

    /// A program's trusted devices are known again when it starts again, to every
    /// configuration it makes, and to no other program; forgotten, they are gone for good.
    #[test]
    fn a_program_knows_its_trusted_devices_after_a_restart() {
        let dir = idn_common::testing::TempDir::new("sticky-program");
        let ids = ["k".to_owned()];
        let first = StickyStore::of_program(&dir, "Booth/Player");
        first.remember("k", "HOST (CAM 1)");
        let other = StickyStore::of_program(&dir, "Booth/Player");
        assert!(Arc::ptr_eq(&first, &other), "one store in one process");
        assert!(!StickyStore::of_program(&dir, "Desk").refuses(&ids, "HOST (CAM 1)"));
        drop((first, other));
        let again = StickyStore::of_program(&dir, "Booth/Player");
        assert!(again.refuses(&ids, "HOST (CAM 1)"));
        assert!(!again.refuses(&["other".to_owned()], "HOST (CAM 1)"));
        let files = trusted_files(&dir).unwrap();
        assert_eq!(files.len(), 1, "{files:?}");
        assert_eq!(
            trusted_names(&files[0]).unwrap(),
            BTreeSet::from(["HOST (CAM 1)".to_owned()])
        );
        again.forget_all();
        drop(again);
        assert!(trusted_files(&dir).unwrap().is_empty());
        assert!(!StickyStore::of_program(&dir, "Booth/Player").refuses(&ids, "HOST (CAM 1)"));
    }

    /// The file removed (or a device taken out of it) while the program runs: forgotten
    /// there too, and not written back with the next device; what another program with the
    /// same file remembered is kept.
    #[test]
    fn a_running_program_forgets_what_its_file_no_longer_holds() {
        let dir = idn_common::testing::TempDir::new("sticky-removed");
        let path = dir.join("sticky");
        let ids = ["k".to_owned()];
        let (one, two) = (
            StickyStore::with_file(path.clone()),
            StickyStore::with_file(path.clone()),
        );
        add(&one, "k", "a");
        one.flush();
        add(&two, "k", "b");
        two.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "k a\nk b\n");
        std::fs::remove_file(&path).unwrap();
        assert!(!one.refuses(&ids, "a"));
        add(&two, "k", "c");
        two.flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "k c\n");
        assert!(two.refuses(&ids, "c") && !two.refuses(&ids, "b"));
    }

    /// A sticky file that is no text is set aside, and the devices remembered from then on
    /// are kept: found so at the start, or once it can be read.
    #[test]
    fn a_sticky_file_that_is_no_text_is_set_aside() {
        let dir = idn_common::testing::TempDir::new("sticky-damaged");
        for unread_first in [false, true] {
            let path = dir.join(format!("sticky-{unread_first}"));
            let damage = || std::fs::write(&path, b"\xff\xfe").unwrap();
            if unread_first {
                std::fs::create_dir(&path).unwrap();
            } else {
                damage();
            }
            let store = StickyStore::with_file(path.clone());
            if unread_first {
                std::fs::remove_dir(&path).unwrap();
                damage();
            }
            add(&store, "k", "new");
            store.flush();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "k new\n");
            let copies = fsutil::set_aside_copies(&path);
            assert_eq!(copies.len(), 1, "{copies:?}");
            assert_eq!(std::fs::read(&copies[0]).unwrap(), b"\xff\xfe");
            assert!(StickyStore::with_file(path.clone()).contains("k", "new"));
        }
    }
}
