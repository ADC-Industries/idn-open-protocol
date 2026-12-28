//! Opening the authority and keeping its state on disk: the CA, the device list, the CRL
//! (the site's options where [`OptionsStore`](idn_open_protocol::trust::OptionsStore) keeps them).

use super::*;

/// The device list's part in a [`ListStore`] (a file of this name in the authority's
/// folder, with [`ListFiles`]).
pub const DEVICES_PART: &str = "devices.tsv";
/// The deny list's part.
pub const DENIED_PART: &str = "denied.txt";
/// The relays' part.
pub const RELAYS_PART: &str = "relays.txt";
/// The last CRL's number.
pub const CRL_NUMBER_PART: &str = "crl.number";
/// The join codes' part.
pub const CODES_PART: &str = idn_open_protocol::trust::join_code::CODES_FILE;
/// The passphrases a revoked machine may still know ([`Authority::passphrase_joins`]), by
/// their key ids (which are no secrets).
pub const PASSPHRASES_SPENT_PART: &str = "passphrases-spent.txt";
/// What the revocation list names beside the revoked certificates of [`DEVICES_PART`]: the
/// machines by fingerprint, and certificates the device list doesn't have.
pub const REVOKED_PART: &str = "revoked.tsv";
/// Every part, as an application's store moves them in.
pub const PARTS: [&str; 7] = [
    DEVICES_PART,
    DENIED_PART,
    RELAYS_PART,
    CRL_NUMBER_PART,
    CODES_PART,
    PASSPHRASES_SPENT_PART,
    REVOKED_PART,
];

/// Where the authority keeps its lists: the devices, the denied, the relays, the CRL's
/// number, the join codes, the spent passphrases and what else is revoked, each a named part of bytes. Files in its folder by default
/// ([`ListFiles`], what [`Authority::open`] uses), or an application's store
/// ([`Authority::open_with_stores`]: the IDN Site Manager's one site store, where the
/// parts of one change are written in one transaction).
pub trait ListStore: Send + Sync {
    /// A part as last written; `None` when it never was (a new site). An error when it
    /// is there but can't be read: the authority then doesn't start (read as empty, a
    /// revoked machine was accepted again).
    fn read(&self, part: &str) -> io::Result<Option<Vec<u8>>>;
    /// Writes these parts, together where the store can (all or none).
    fn write(&self, parts: &[(&str, &[u8])]) -> io::Result<()>;
    /// A part's place, for a message to a person (a file's path, a store's row).
    fn place(&self, part: &str) -> String;
    /// Keeps a copy of a part that can't be read as it is, for a person to mend; where
    /// it was kept.
    fn copy_aside(&self, part: &str, bytes: &[u8]) -> io::Result<String>;
}

/// The lists as files in the authority's folder, readable by its account only.
pub struct ListFiles(pub PathBuf);

impl ListStore for ListFiles {
    fn read(&self, part: &str) -> io::Result<Option<Vec<u8>>> {
        let path = self.0.join(part);
        match std::fs::read(&path) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
        }
    }

    /// (One file after another, each synced with its folder: a stop between two leaves
    /// them apart, which a store's one transaction doesn't.)
    fn write(&self, parts: &[(&str, &[u8])]) -> io::Result<()> {
        for (part, bytes) in parts {
            idn_common::fsutil::write_private(&self.0.join(part), bytes)?;
        }
        Ok(())
    }

    fn place(&self, part: &str) -> String {
        self.0.join(part).display().to_string()
    }

    fn copy_aside(&self, part: &str, _bytes: &[u8]) -> io::Result<String> {
        idn_common::fsutil::copy_aside(&self.0.join(part)).map(|p| p.display().to_string())
    }
}

/// The first wait before the lists that couldn't be written are saved again, and the
/// longest.
const SAVE_AGAIN_FIRST: Duration = Duration::from_secs(1);
const SAVE_AGAIN_MOST: Duration = Duration::from_secs(60);

/// A part read as text (bytes that aren't UTF-8 are an error, with the part's place).
fn read_text(store: &dyn ListStore, part: &str) -> io::Result<Option<String>> {
    store
        .read(part)?
        .map(|b| {
            String::from_utf8(b).map_err(|_| {
                idn_common::err::invalid_data(format!("{}: not text", store.place(part)))
            })
        })
        .transpose()
}

impl Authority {
    /// Opens the authority in `state_dir`, creating the site CA on first use. Its
    /// options are kept in `options.xml` there ([`OptionsFile`](idn_open_protocol::trust::OptionsFile)).
    pub fn open(cfg: AuthorityConfig) -> io::Result<Self> {
        let file =
            idn_open_protocol::trust::options::OptionsFile(cfg.state_dir.join("options.xml"));
        Self::open_with_options(cfg, Arc::new(file))
    }

    /// [`open`](Self::open), the site's options kept in `options` instead of a file of
    /// its own (an application's store), the lists as files in the folder.
    pub fn open_with_options(
        cfg: AuthorityConfig,
        options: Arc<dyn idn_open_protocol::trust::options::OptionsStore>,
    ) -> io::Result<Self> {
        let lists = Arc::new(ListFiles(cfg.state_dir.clone()));
        Self::open_with_stores(cfg, options, lists)
    }

    /// [`open`](Self::open), the site's options kept in `options` and its lists in
    /// `lists` instead of files of its own (an application's store: the IDN Site
    /// Manager's one site store). Its keys stay in the folder.
    pub fn open_with_stores(
        cfg: AuthorityConfig,
        options: Arc<dyn idn_open_protocol::trust::options::OptionsStore>,
        lists: Arc<dyn ListStore>,
    ) -> io::Result<Self> {
        let lists_store = lists;
        let options_store = options;
        let dir = cfg.state_dir;
        std::fs::create_dir_all(&dir)?;
        // The site's machines listed but its CA key gone (a restore cut short after the
        // store, before the keys): no new CA is made beside them, whose certificates it
        // could not check, with nothing said but another fingerprint.
        let ca_key = dir.join("ca.key");
        if !ca_key.exists()
            && read_text(&*lists_store, DEVICES_PART)?.is_some_and(|t| !t.trim().is_empty())
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{}: the site's CA key is missing, but {} lists its machines (a restore \
                     cut short?): restore the backup again over this folder, or put the key \
                     back, then start again",
                    ca_key.display(),
                    lists_store.place(DEVICES_PART)
                ),
            ));
        }
        let ca = Ca::from_key(KeyFile::load_or_create(&ca_key)?)?;
        let anchor = Arc::new(Anchor::new(ca.cert_der())?);
        // The authority's own TLS identity on trust connections, issued by the site CA.
        let skey = KeyFile::load_or_create(&dir.join("server.key"))?;
        let (scert, _) = ca.issue(&skey.spki(), "IDN site authority", "authority")?;
        let server = Arc::new(DeviceCreds {
            key: skey,
            cert_der: scert,
            anchor: anchor.clone(),
        });
        let site = cfg
            .passphrase
            .as_deref()
            .filter(|p| !p.is_empty())
            .map(SiteKey::from_passphrase)
            .transpose()?;
        // The device and denied lists: none yet is a new site; there but unreadable stops
        // the authority (read as empty, the CRL issued at once said nothing was revoked, a
        // revoked machine accepted again).
        let devices_text = read_text(&*lists_store, DEVICES_PART)?;
        let denied_text = read_text(&*lists_store, DENIED_PART)?;
        let relays_text = read_text(&*lists_store, RELAYS_PART)?;
        // (Read as none, a revoked machine would join by the passphrase it knows.)
        let spent_text = read_text(&*lists_store, PASSPHRASES_SPENT_PART)?;
        // (Read as none, a machine the list named was in no revocation list any more.)
        let (machines, serials) = match read_text(&*lists_store, REVOKED_PART)? {
            None => Default::default(),
            Some(t) => parse_revoked(&t).map_err(|line| {
                idn_common::err::invalid_data(format!(
                    "{}: line {line} can't be read: mend or remove it, then start again",
                    lists_store.place(REVOKED_PART)
                ))
            })?,
        };
        let words = |t: Option<String>| -> BTreeSet<String> {
            t.iter()
                .flat_map(|t| t.lines())
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect()
        };
        // The site's options likewise: read as none, a revoked API key's "not before" was
        // gone (the key worked again) and the version started over below what machines
        // hold, so they ignored every change. (The store says so: an error.)
        let mut options = options_store.load()?.unwrap_or_default();
        options.warn_unknown();
        // A line that can't be read stops it too: dropped, a revoked certificate's serial
        // left the next CRL, and a withdrawn machine's was "learned again" as active when
        // it connected. The file stays in place for a person to
        // mend (started without it, the CRL would say nothing was revoked), a copy set
        // aside beside it as it was.
        let devices = match devices_text.as_deref().map(parse_devices).transpose() {
            Ok(d) => d.unwrap_or_default(),
            Err(bad) => {
                let place = lists_store.place(DEVICES_PART);
                let text = devices_text.as_deref().unwrap_or_default();
                let kept = match lists_store.copy_aside(DEVICES_PART, text.as_bytes()) {
                    Ok(p) => format!("a copy kept as {p}"),
                    Err(e) => format!("no copy could be kept: {e}"),
                };
                let lines: Vec<String> = bad.iter().map(usize::to_string).collect();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{place}: line {} can't be read ({kept}): mend or remove it, then start again",
                        lines.join(", ")
                    ),
                ));
            }
        };
        // A device scope's name for the operator, from the device's certificate (a store
        // keeps only the options).
        options.name_devices(|fp| {
            devices
                .iter()
                .rev()
                .find(|r: &&Record| r.info.fingerprint == fp)
                .map(|r| display_name(&r.info.name))
        });
        let mut lists = Lists {
            devices,
            denied: denied_text
                .map(|t| t.lines().map(str::to_owned).collect())
                .unwrap_or_default(),
            relays: words(relays_text),
            spent: words(spent_text),
            machines,
            serials,
            // (One that can't be read is said; the next CRL's number is at least the
            // time in ms anyway, so it still grows.)
            crl_number: match read_text(&*lists_store, CRL_NUMBER_PART) {
                Ok(None) => 0,
                Ok(Some(t)) => t.trim().parse().unwrap_or_else(|_| {
                    idn_open_protocol::log::log(&format!(
                        "site authority: {}: not a number (the next CRL's is the time)",
                        lists_store.place(CRL_NUMBER_PART)
                    ));
                    0
                }),
                Err(e) => {
                    idn_open_protocol::log::log(&format!("site authority: {e}"));
                    0
                }
            },
            crl_der: Vec::new(),
            unsaved: false,
            saving_again: false,
        };
        // (One denied that the revocation list doesn't name: written by a stop between the
        // two, or by hand.)
        let own = server.key.fingerprint();
        for fp in lists.denied.clone() {
            lists.list_machine(&fp, &own, false);
        }
        let joins = Joins {
            pairing_until: None,
            pending: BTreeMap::new(),
            next_id: first_request_id()?,
            proofs_seen: BTreeMap::new(),
            relays_seen: BTreeMap::new(),
            // (None when the part is missing or can't be read: codes are short-lived.)
            codes: idn_open_protocol::trust::join_code::Codes::from_text(
                &read_text(&*lists_store, CODES_PART)
                    .ok()
                    .flatten()
                    .unwrap_or_default(),
            ),
            refused_told: BTreeMap::new(),
            proofs: Default::default(),
        };
        let options = Opts {
            options,
            options_store,
        };
        let sessions = Sessions {
            next_conn: 1,
            online: Vec::new(),
            peers: BTreeMap::new(),
            streams: Vec::new(),
            endpoints: BTreeMap::new(),
            directory_subs: BTreeSet::new(),
            node_reports: BTreeMap::new(),
            node_results: BTreeMap::new(),
            node_pending: BTreeMap::new(),
            next_set: 1,
            rates: BTreeMap::new(),
        };
        let keys = Keys {
            key_requests: BTreeMap::new(),
            next_key_request: first_request_id()?,
            key_request_life: key_requests::KEY_REQUEST_LIFE,
            pairing_codes: BTreeMap::new(),
            pairing_code_life: key_requests::PAIRING_CODE_LIFE,
            key_answered: Vec::new(),
            key_unclaimed: Vec::new(),
        };
        let alerts = alerts::Alerts::kept_in(&dir);
        let a = Authority(Arc::new(Inner {
            dir,
            lists_store,
            ca,
            anchor,
            server,
            site,
            lists: Mutex::new(lists),
            joins: Mutex::new(joins),
            options: Mutex::new(options),
            sessions: Mutex::new(sessions),
            keys: Mutex::new(keys),
            events: Default::default(),
            traffic: Mutex::new(None),
            public_addresses: Mutex::default(),
            alerts,
            joining: idn_open_protocol::access::limits::ConnSlots::new(MAX_JOINING, MAX_JOINING),
            joining_said: Mutex::new(None),
            node_link: Mutex::new(None),
            crl: Mutex::new(()),
            saving: Mutex::new(()),
            saving_options: Mutex::new(()),
            closing: std::sync::atomic::AtomicBool::new(false),
            opened: std::time::Instant::now(),
        }));
        // (The CRL has to be made. Its number that can't be written, on a full disk, does
        // no harm: the next one is at least the time.)
        if let Err(e) = a.next_crl()? {
            idn_open_protocol::log::log(&format!("site authority: keeping the CRL's number: {e}"));
        }
        if a.passphrase_joins() == PassphraseJoins::Stopped {
            idn_open_protocol::log::log(
                "site authority: a machine that may know the site's passphrase was revoked: \
                 machines need a code or approval to join until the passphrase is changed",
            );
        }
        Ok(a)
    }

    /// Writes the device, deny and relay lists, the spent passphrases and what else is
    /// revoked, together where
    /// the store can. Their texts are made under the lists' lock and written after it is released (six syncs on a slow disk stalled every trust
    /// session, join and the UI); one save at a time (`saving`), so the texts made last
    /// are the ones written last.
    pub(super) fn save(&self) -> io::Result<()> {
        let _saving = self.0.saving.lock_ok();
        let texts = list_texts(&self.0.lists.lock_ok());
        let [t, d, r, p, v] = &texts;
        let saved = self.0.lists_store.write(&[
            (DEVICES_PART, t.as_bytes()),
            (DENIED_PART, d.as_bytes()),
            (RELAYS_PART, r.as_bytes()),
            (PASSPHRASES_SPENT_PART, p.as_bytes()),
            (REVOKED_PART, v.as_bytes()),
        ]);
        self.0.lists.lock_ok().unsaved = saved.is_err();
        if let Err(e) = &saved {
            self.save_again(&e.to_string());
        }
        saved
    }

    /// The lists in memory are ahead of the files because of `why`: a thread saves them
    /// again until they are written, with a growing wait. (Left to the next change, a
    /// restart before it undid what couldn't be written: a revoked machine was let back
    /// in.) It holds the authority only while it saves, and ends when it is closed.
    pub(super) fn save_again(&self, why: &str) {
        {
            let mut st = self.0.lists.lock_ok();
            st.unsaved = true;
            if self.closing() || std::mem::replace(&mut st.saving_again, true) {
                return;
            }
        }
        idn_open_protocol::log::log(&format!(
            "site authority: its lists couldn't be written ({why}); trying again until they are"
        ));
        let weak = self.downgrade();
        let run = move || {
            let mut waits = idn_common::backoff::Backoff::new(SAVE_AGAIN_FIRST, SAVE_AGAIN_MOST);
            loop {
                let until = Instant::now() + waits.next();
                while Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(200));
                    if weak.upgrade().is_none_or(|a| a.closing()) {
                        return;
                    }
                }
                let Some(a) = weak.upgrade() else { return };
                if a.0.lists.lock_ok().unsaved {
                    let _ = a.save();
                }
                let mut st = a.0.lists.lock_ok();
                if !st.unsaved {
                    st.saving_again = false;
                    drop(st);
                    idn_open_protocol::log::log("site authority: its lists are written again");
                    return;
                }
            }
        };
        let started = std::thread::Builder::new()
            .name("idn-authority-save".into())
            .spawn(run);
        if started.is_err() {
            self.0.lists.lock_ok().saving_again = false;
        }
    }

    /// Issues the next CRL with every revoked serial and machine, installs it and pushes it.
    pub(super) fn reissue_crl(&self) -> io::Result<()> {
        self.next_crl()?
    }

    /// [`reissue_crl`](Self::reissue_crl), the two errors apart: the CRL that couldn't be
    /// made or installed, and (inside) its number that couldn't be written.
    fn next_crl(&self) -> io::Result<io::Result<()>> {
        // Two revocations at once (the UI and a remote admin) used to finish in either
        // order, leaving the older CRL as the one sent to reconnecting devices.
        let made = self.0.crl.lock_ok();
        let (number, serials, machines) = {
            let mut st = self.0.lists.lock_ok();
            // Devices keep the CRL with the highest number first, and one that brings
            // nothing new isn't taken. The
            // stored counter can go back (a restored backup, a damaged crl.number), the
            // clock doesn't: numbers are also at least the time in milliseconds.
            let now_ms = idn_common::epoch::millis();
            st.crl_number = (st.crl_number + 1).max(now_ms);
            (
                st.crl_number,
                st.devices
                    .iter()
                    .filter(|r| r.revoked)
                    .map(|r| &r.info.serial)
                    .chain(&st.serials)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                st.machines.clone(),
            )
        };
        let der = self.0.ca.crl_with(number, &serials, &machines)?;
        self.0.anchor.accept_crl(&der)?;
        // The number is written, but the site's devices get the CRL whether or not it
        // could be (a full disk): returned before the push, a failed write left every
        // device trusting the revoked certificate, the new CRL in this anchor alone. The error
        // is returned after. (A number lost this way
        // is made up for at the next start: numbers are at least the time.)
        let written = self
            .0
            .lists_store
            .write(&[(CRL_NUMBER_PART, number.to_string().as_bytes())]);
        let msg = format!(r#"<idn_crl crl="{}"/>"#, b64(&der));
        // Written after releasing the locks: one stalled device must not hold up
        // the authority (joins, approvals, the UI). Writes are bounded by WRITE_TIMEOUT.
        // (Who is online is read with the lists still held: a device going online holds
        // them too, so it either read this CRL or is in the list pushed to.)
        let online = {
            let mut st = self.0.lists.lock_ok();
            st.crl_der = der;
            self.0.sessions.lock_ok().online.clone()
        };
        drop(made);
        let failed = send_to_all(&online, &msg);
        if !failed.is_empty() {
            let mut st = self.0.sessions.lock_ok();
            st.online.retain(|(_, id, _)| !failed.contains(id));
        }
        Ok(written)
    }
}

/// Where the ids of what waits for a person's answer (join requests, key requests) begin in
/// this run: a random number with room for a run's requests under 2^53 (a JSON number is
/// exact up to there), so an id is never given again, whatever the clock says. The site's
/// kept events name requests by them. (They began at 1 at every start: approving a request
/// from an event of the run before let in whoever waited under that number now.)
pub(super) fn first_request_id() -> io::Result<u64> {
    use ring::rand::SecureRandom as _;
    let mut b = [0u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| idn_common::err::other("site authority: no random bytes"))?;
    // (49 bits: under 2^53 with room, and never 16 digits long, which is how an enrolment
    // token's id is told from a request's.)
    Ok((u64::from_be_bytes(b) >> 15).max(1))
}

/// The texts of the device list (`devices.tsv`), the deny list (`denied.txt`), the relays
/// (`relays.txt`), the spent passphrases (`passphrases-spent.txt`) and what else is revoked
/// (`revoked.tsv`), as `st` has them.
fn list_texts(st: &Lists) -> [String; 5] {
    let mut t = String::new();
    for r in &st.devices {
        let i = &r.info;
        t += &format!(
            "{}\t{}\t{}\t{}\t{}\t{}\n",
            idn_common::hex::hex(&i.serial),
            i.fingerprint,
            i.kind,
            // (Once the admin role, gone 2026-12-09: the column stays so the file reads.)
            0,
            // 2: withdrawn (revoked as well).
            if r.withdrawn { 2 } else { u8::from(r.revoked) },
            i.name.replace(['\t', '\n'], " ")
        );
    }
    let lines =
        |set: &BTreeSet<String>| -> String { set.iter().map(|f| format!("{f}\n")).collect() };
    let mut revoked = String::new();
    for (fp, at) in &st.machines {
        revoked += &format!("machine\t{fp}\t{at}\n");
    }
    for serial in &st.serials {
        revoked += &format!("certificate\t{}\n", idn_common::hex::hex(serial));
    }
    [
        t,
        lines(&st.denied),
        lines(&st.relays),
        lines(&st.spent),
        revoked,
    ]
}

/// The machines (with when) and the certificates of `revoked.tsv`, read back; the number
/// (from 1) of the first line that can't be read. Blank lines are passed over.
#[allow(clippy::type_complexity)]
fn parse_revoked(t: &str) -> Result<(BTreeMap<String, i64>, BTreeSet<Vec<u8>>), usize> {
    let (mut machines, mut serials) = (BTreeMap::new(), BTreeSet::new());
    for (i, l) in t.lines().enumerate() {
        let f: Vec<&str> = l.trim().split('\t').collect();
        let read = match f.as_slice() {
            [""] => Some(()),
            ["machine", fp, at] if devices::is_fingerprint(fp) => at
                .parse::<i64>()
                .ok()
                .filter(|at| (0..=LAST_SECOND).contains(at))
                .map(|at| {
                    machines.insert((*fp).to_owned(), at);
                }),
            ["certificate", serial] => idn_common::hex::unhex(serial)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    serials.insert(s);
                }),
            _ => None,
        };
        read.ok_or(i + 1)?;
    }
    Ok((machines, serials))
}

/// The last second a certificate's or a revocation's date can say (the end of 9999).
const LAST_SECOND: i64 = 253_402_300_799;

/// The device list (`devices.tsv`) read back: a record for each line, or the numbers
/// (from 1) of the lines that can't be read. Blank lines are passed over.
fn parse_devices(t: &str) -> Result<Vec<Record>, Vec<usize>> {
    let mut devices = Vec::new();
    let mut bad = Vec::new();
    for (i, l) in t.lines().enumerate() {
        if l.trim().is_empty() {
            continue;
        }
        match parse_device(l) {
            Some(r) => devices.push(r),
            None => bad.push(i + 1),
        }
    }
    if bad.is_empty() {
        Ok(devices)
    } else {
        Err(bad)
    }
}

/// One line of `devices.tsv`: serial, fingerprint, kind, a column no longer used (0; a
/// 1 from before 2026-12-09 is read as 0: the admin role is gone), state (0 active, 1
/// revoked, 2 withdrawn) and name, apart by tabs.
fn parse_device(l: &str) -> Option<Record> {
    let f: Vec<&str> = l.splitn(6, '\t').collect();
    let [serial, fp, kind, unused, state, name] = f.as_slice() else {
        return None;
    };
    if fp.is_empty() || !matches!(*unused, "0" | "1") {
        return None;
    }
    let (revoked, withdrawn) = match *state {
        "0" => (false, false),
        "1" => (true, false),
        "2" => (true, true),
        _ => return None,
    };
    Some(Record {
        info: CertInfo {
            serial: idn_common::hex::unhex(serial).filter(|s| !s.is_empty())?,
            fingerprint: (*fp).into(),
            name: display_name(name),
            kind: (*kind).into(),
            // (Not kept: only a certificate looked at is measured by it.)
            issued: 0,
        },
        revoked,
        withdrawn,
    })
}
