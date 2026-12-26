//! This device's link identity, the peer keys it remembers, its link settings, and the
//! names of link modes.

use super::*;
use idn_common::code::Refusal;
use idn_common::fsutil::{Unread, read_or_busy};

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Identity({})", &self.fingerprint()[..16]) // never print key material
    }
}

impl Identity {
    /// Loads the key at `path`, or creates it there (readable by this user only).
    pub fn load_or_create(path: &Path) -> io::Result<Arc<Self>> {
        Self::from_key(KeyFile::load_or_create(path)?)
    }

    /// A key for this process only: peers see a new key after every restart.
    pub fn ephemeral() -> io::Result<Arc<Self>> {
        Self::from_key(KeyFile::generate()?)
    }

    /// A key held by the IDN Node, with the certificate the Node made for it
    /// (spec/extensions/idn-node.md §N.4.3).
    pub(crate) fn remote(key: KeyFile, cert_der: Vec<u8>) -> Arc<Self> {
        Arc::new(Identity {
            key,
            cert: CertificateDer::from(cert_der),
        })
    }

    /// The public key.
    #[doc(hidden)]
    pub fn public(&self) -> [u8; 32] {
        self.key.public
    }

    /// The self-signed certificate for mode `open` (DER).
    #[doc(hidden)]
    pub fn cert_der(&self) -> &[u8] {
        &self.cert
    }

    /// Signs a TLS handshake message with this identity's key (the IDN Node, for programs).
    #[doc(hidden)]
    pub fn sign(&self, message: &[u8]) -> io::Result<Vec<u8>> {
        self.key.sign(message)
    }

    #[doc(hidden)]
    pub fn from_key(key: KeyFile) -> io::Result<Arc<Self>> {
        let kp = key.rcgen()?;
        let mut p = rcgen::CertificateParams::new(vec![SERVER_NAME.to_owned()])
            .map_err(io::Error::other)?;
        // Deterministic for the key (fixed serial and validity): the same certificate
        // each time it is built.
        p.serial_number = Some(rcgen::SerialNumber::from(1u64));
        p.not_before = rcgen::date_time_ymd(2000, 1, 1);
        p.not_after = rcgen::date_time_ymd(9999, 12, 31);
        p.distinguished_name = rcgen::DistinguishedName::new();
        p.distinguished_name
            .push(rcgen::DnType::CommonName, "IDN device");
        let cert = p.self_signed(&kp).map_err(io::Error::other)?.der().clone();
        Ok(Arc::new(Identity { key, cert }))
    }

    /// The key's fingerprint (§E.10.1): SHA-256 of the SPKI, 64 hex digits.
    pub fn fingerprint(&self) -> String {
        self.key.fingerprint()
    }

    /// The certificate with its key, for a TLS configuration's resolver (linked
    /// computers, §E.28; a service on a door).
    pub fn certified(
        &self,
        provider: &rustls::crypto::CryptoProvider,
    ) -> io::Result<Arc<rustls::sign::SingleCertAndKey>> {
        self.key.certified(vec![self.cert.clone()], provider)
    }
}

impl KeyMemory {
    /// Remembered for the life of the process only.
    pub fn in_memory() -> Arc<Self> {
        Arc::new(KeyMemory {
            path: None,
            keys: Default::default(),
            saved: Default::default(),
        })
    }

    /// Remembered in `path` (lines of `fingerprint<TAB>peer name`, the peer seen longest
    /// ago first). One that can't be read starts empty, and is not written until it can be
    /// read: its keys are then joined with those seen meanwhile.
    pub fn with_file(path: PathBuf) -> Arc<Self> {
        let (kept, unread) = Unread::start(Self::read(&path));
        let mut keys = Remembered {
            unread,
            ..Default::default()
        };
        for (fp, name) in kept {
            keys.seen += 1;
            keys.by_name.insert(name, (fp, keys.seen));
        }
        // (A file from before the bound: the oldest dropped at its next write.)
        if Self::trim(&mut keys) {
            keys.changes += 1;
        }
        Arc::new(KeyMemory {
            path: Some(path),
            keys: Arc::new(Mutex::new(keys)),
            saved: Default::default(),
        })
    }

    /// The keys in the file `path`; `None` when there is none.
    fn read(path: &Path) -> Result<Option<KeptKeys>, Refusal> {
        read_or_busy(
            path,
            |why| crate::log::log(&format!("linked computers: {why}")),
            |b| {
                let lines = std::str::from_utf8(b).ok()?.lines();
                Some(
                    lines
                        .filter_map(|l| l.split_once('\t'))
                        .map(|(fp, name)| (fp.to_owned(), name.to_owned()))
                        .collect(),
                )
            },
        )
    }

    /// A file that couldn't be read tried again, and its keys joined with those seen since
    /// (the newer; a peer whose key isn't the one kept is said). False while it can't be
    /// read: nothing is written over it.
    fn joined(p: &Path, keys: &Mutex<Remembered>) -> bool {
        let mut unread = keys.lock_ok().unread;
        // (Read with the keys not held: a check never waits for the disk.)
        let kept = match unread.again(|| Self::read(p)) {
            Ok(None) => return true,
            Ok(Some(kept)) => kept,
            Err(_) => return false,
        };
        let mut k = keys.lock_ok();
        let before = kept.len() as u64;
        let since = std::mem::take(&mut k.by_name);
        for (at, (fp, name)) in (1..).zip(kept) {
            if since.get(&name).is_some_and(|(now, _)| *now != fp) {
                crate::log::log(&format!(
                    "link: {name} has another key than the one remembered for it"
                ));
            }
            k.by_name.insert(name, (fp, at));
        }
        let since = since.into_iter().map(|(n, (f, at))| (n, (f, at + before)));
        k.by_name.extend(since);
        k.seen += before;
        k.changes += 1;
        k.unread = unread;
        Self::trim(&mut k);
        true
    }

    /// Remembers `fingerprint` for `peer`. Returns true if a different key was
    /// remembered for it: warn the user. Never waits for the disk: it is called on a
    /// session's own thread as a receiver connects, and a write with its sync took over
    /// a second on a busy disk (a machine recording), holding that receiver's start (found
    /// 2026-12-10). The file is written behind it ([`KeyMemory::save_later`]). At most
    /// 512 names are kept (`MAX_PEERS`): a new one drops the one seen longest ago.
    pub fn check(&self, peer: &str, fingerprint: &str) -> bool {
        let mut k = self.keys.lock_ok();
        k.seen += 1;
        let seen = k.seen;
        let before = k
            .by_name
            .insert(Self::key(peer), (fingerprint.to_owned(), seen))
            .map(|(f, _)| f);
        let changed = before.as_deref() != Some(fingerprint);
        if changed {
            k.changes += 1;
            Self::trim(&mut k);
        }
        // (Or its file couldn't be read: tried again.)
        let start = (changed || k.unread.is()) && self.claim_writer(&mut k);
        drop(k);
        if start {
            self.save_later();
        }
        before.is_some_and(|b| b != fingerprint)
    }

    /// Forgets `peer`'s key (the operator accepted the change).
    pub fn forget(&self, peer: &str) {
        let mut k = self.keys.lock_ok();
        let had = k.by_name.remove(&Self::key(peer)).is_some();
        if had {
            k.changes += 1;
        }
        let start = had && self.claim_writer(&mut k);
        drop(k);
        if start {
            self.save_later();
        }
    }

    /// Waits until the file holds the keys as they are now (a memory dropped does so
    /// itself).
    pub fn flush(&self) {
        if let Some(p) = &self.path {
            Self::save(p, &self.keys, &self.saved);
        }
    }

    /// Drops the peers seen longest ago beyond [`MAX_PEERS`]. True if any was dropped.
    fn trim(k: &mut Remembered) -> bool {
        let mut dropped = false;
        while k.by_name.len() > MAX_PEERS {
            let Some(oldest) = k.by_name.iter().min_by_key(|e| e.1.1).map(|e| e.0.clone()) else {
                break;
            };
            k.by_name.remove(&oldest);
            dropped = true;
        }
        dropped
    }

    /// True if the caller is to start the writer: there is a file, and no writer is on
    /// its way or writing (that one writes this change too).
    fn claim_writer(&self, k: &mut Remembered) -> bool {
        if self.path.is_none() || k.writing {
            return false;
        }
        k.writing = true;
        true
    }

    /// The file written on a thread of its own, the caller not waiting (one such thread
    /// at a time: [`KeyMemory::claim_writer`]). Should the thread not start, written here.
    fn save_later(&self) {
        let Some(p) = &self.path else { return };
        let (path, keys, saved) = (p.clone(), self.keys.clone(), self.saved.clone());
        let started = std::thread::Builder::new()
            .name("idn-link-keys".into())
            .spawn(move || Self::write_behind(&path, &keys, &saved));
        if started.is_err() {
            Self::write_behind(p, &self.keys, &self.saved);
        }
    }

    /// The writer: writes until the file holds the keys as they are. A change made while
    /// it writes finds it on its way and leaves it to write that too, next: one writer at
    /// a time, at most one more write pending, and the newest keys always end in the
    /// file. A write that fails ends it (the next change tries again, the drop too).
    fn write_behind(p: &Path, keys: &Mutex<Remembered>, saved: &Mutex<u64>) {
        loop {
            let ok = Self::save(p, keys, saved);
            let n = *saved.lock_ok();
            // (The flag dropped under the keys' lock: a change after this starts a writer.)
            let mut k = keys.lock_ok();
            if !ok || k.changes == n {
                k.writing = false;
                return;
            }
        }
    }

    /// Writes the keys as they are now, unless the file holds them already (a save that
    /// waited behind another finds its change written). False if the write failed.
    fn save(p: &Path, keys: &Mutex<Remembered>, saved: &Mutex<u64>) -> bool {
        let mut saved = saved.lock_ok();
        if !Self::joined(p, keys) {
            return false;
        }
        let (text, n) = {
            let k = keys.lock_ok();
            if k.changes == *saved {
                return true;
            }
            // Oldest first, so that a restart keeps which peer was seen longest ago.
            let mut by_age: Vec<_> = k.by_name.iter().collect();
            by_age.sort_by_key(|e| e.1.1);
            let t: String = by_age
                .into_iter()
                .map(|(n, (f, _))| format!("{f}\t{n}\n"))
                .collect();
            (t, k.changes)
        };
        match idn_common::fsutil::write_private(p, text.as_bytes()) {
            Ok(()) => {
                *saved = n;
                #[cfg(test)]
                {
                    keys.lock_ok().writes += 1;
                }
                true
            }
            Err(e) => {
                crate::log::log(&format!("link: could not save {}: {e}", p.display()));
                false
            }
        }
    }

    /// A peer's name as kept (one form for `check` and `forget`: a name with a tab or line
    /// break could never be forgotten).
    fn key(peer: &str) -> String {
        peer.to_lowercase().replace(['\t', '\n', '\r'], " ")
    }
}

impl Drop for KeyMemory {
    /// What a save behind has not written yet is written now.
    fn drop(&mut self) {
        self.flush();
    }
}

impl LinkConfig {
    /// Key and key memory in `dir` (`link.key`, `link-peers.tsv`).
    pub fn in_dir(dir: &Path) -> io::Result<Self> {
        Ok(LinkConfig {
            identity: Identity::load_or_create(&dir.join("link.key"))?,
            keys: KeyMemory::with_file(dir.join("link-peers.tsv")),
        })
    }

    /// A key for this process only, and key memory in memory: for tests and tools.
    pub fn ephemeral() -> Self {
        LinkConfig {
            identity: Identity::ephemeral().expect("generating an Ed25519 key"),
            keys: KeyMemory::in_memory(),
        }
    }

    /// Where [`LinkConfig::default`] keeps its files: the state folder every IDN program
    /// uses ([`idn_common::paths::state_dir_or_temp`]: `$IDN_STATE_DIR`, else
    /// `$XDG_STATE_HOME/idn-open-protocol`, else `~/.local/state/idn-open-protocol`, else
    /// `%LOCALAPPDATA%\idn-open-protocol`, else a folder of this user's own in the
    /// temporary folder).
    pub fn default_dir() -> PathBuf {
        idn_common::paths::state_dir_or_temp()
    }
}

impl Default for LinkConfig {
    /// Persistent in [`LinkConfig::default_dir`]; for this process only if that can't
    /// be used, which is logged (once).
    fn default() -> Self {
        let dir = LinkConfig::default_dir();
        LinkConfig::in_dir(&dir).unwrap_or_else(|e| {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                crate::log::log(&format!(
                    "link: this device's key in {} can't be used ({e}): a key for this run \
                     only, so other devices see a new one",
                    dir.display()
                ));
            });
            LinkConfig::ephemeral()
        })
    }
}

impl Mode {
    /// `open`, `s1`, `s2` or `pair`.
    pub fn name(&self) -> &'static str {
        match self {
            Mode::Open => "open",
            Mode::Secure(Creds::Passphrase(_)) => "s1",
            Mode::Secure(Creds::Device(..)) => "s2",
            Mode::Secure(Creds::Pair(..)) => "pair",
        }
    }

    /// The credentials of an authenticated link.
    pub fn creds(&self) -> Option<&Creds> {
        match self {
            Mode::Open => None,
            Mode::Secure(c) => Some(c),
        }
    }
}
