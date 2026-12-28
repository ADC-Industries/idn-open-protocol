//! A remembered site's record (`site.xml`) and the slot folders it and the site's
//! membership are kept in (§N.43.1).

use super::*;
use idn_common::fsutil::{Saved, read_saved, still_there};

/// What the Node keeps about one remembered site (`site.xml` in its slot).
#[derive(Clone, Default, PartialEq, Eq)]
pub(in crate::server) struct SiteRecord {
    /// The site's id (the first 16 hex digits of its CA's fingerprint): empty until it
    /// approved this machine.
    pub id: String,
    /// Its name as announced, else the Site Manager's host name.
    pub name: String,
    /// Its server (Discovery Server) as set.
    pub server: String,
    /// Its server was found on the network for a site joined over the link
    /// ([`NodeCore::adopt_lan`]), not set by a person or a join there: let go of again
    /// when it isn't reached there any more ([`NodeCore::release_lan`]).
    pub found: bool,
    /// The address it was last reached at.
    pub last_address: Option<String>,
    /// Its passphrase key (secure/1, joining without approval).
    pub psk: Option<[u8; 32]>,
    /// When it was last active (Unix seconds).
    pub last_active: u64,
    /// It refused this machine's certificate.
    pub revoked: bool,
    /// The settings it pushed (idn-site-manager.md §SM.5.1), as the attributes they came
    /// as; a service it switched on or off as `service:ID` ([`PUSHED_SERVICE`]).
    pub pushed: BTreeMap<String, String>,
    /// Its file was damaged and set aside: what it held (the address, the passphrase, the
    /// pushed values) is gone, until this machine reaches the site again.
    pub damaged: bool,
    /// Its file is there but couldn't be read just now: this is what it held when last
    /// read, or nothing. Never written ([`Self::save`] refuses); not in the file.
    pub unread: bool,
}

impl std::fmt::Debug for SiteRecord {
    /// No passphrase key, and the pushed values by their names.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // (Every field named: a new one is weighed here.)
        let Self {
            id,
            name,
            server,
            found,
            last_address,
            psk: _,
            last_active,
            revoked,
            pushed: _,
            damaged,
            unread,
        } = self;
        f.debug_struct("SiteRecord")
            .field("id", id)
            .field("name", name)
            .field("server", server)
            .field("found", found)
            .field("last_address", last_address)
            .field("psk", &idn_common::secret::hidden(&self.psk))
            .field("last_active", last_active)
            .field("revoked", revoked)
            .field("pushed", &self.pushed.keys().collect::<Vec<_>>())
            .field("damaged", damaged)
            .field("unread", unread)
            .finish()
    }
}

impl SiteRecord {
    /// The record in the slot folder `dir` ([`Self::read`]); one that can't be read is
    /// logged and an empty one, marked [`Self::unread`].
    pub(in crate::server) fn load(dir: &Path) -> SiteRecord {
        SiteRecord::read(dir).unwrap_or_else(|why| {
            log_unread(&why);
            SiteRecord {
                unread: true,
                ..Default::default()
            }
        })
    }

    /// The record in the slot folder `dir`; the default (no site yet) when there is none.
    /// A damaged one is set aside and logged, and an empty one marked [`Self::damaged`]
    /// takes its place. `Err`: it is there but can't be read now, and stays as it is (it was
    /// replaced by an empty one on a passing read error, and the site's address, passphrase
    /// and settings were gone). Read through [`NodeCore::record`], which keeps it.
    fn read(dir: &Path) -> Result<SiteRecord, String> {
        let file = dir.join(RECORD);
        let e = match read_saved(&file, |b| {
            idn_open_protocol::xml::parse(std::str::from_utf8(b).ok()?)
        }) {
            Saved::Read(Some(e)) => e,
            Saved::Read(None) => return Ok(SiteRecord::default()),
            Saved::Unread(why) => return Err(why),
            Saved::Damaged(why) => {
                log_unread(&why);
                let empty = SiteRecord {
                    damaged: true,
                    ..Default::default()
                };
                // (In its place at once: a slot without a record is swept away.)
                if let Err(e) = empty.save(dir) {
                    idn_open_protocol::log::log(&format!("sites: {}: {e}", file.display()));
                }
                return Ok(empty);
            }
        };
        let a = |k: &str| e.attr(k).unwrap_or("").trim().to_owned();
        Ok(SiteRecord {
            id: a("id"),
            name: a("name"),
            server: a("server"),
            found: e.attr("found") == Some("true"),
            last_address: Some(a("last_address")).filter(|v| !v.is_empty()),
            psk: e
                .attr("psk")
                .and_then(unb64)
                .and_then(|k| k.as_slice().try_into().ok()),
            last_active: a("last_active").parse().unwrap_or(0),
            revoked: e.attr("revoked") == Some("true"),
            damaged: e.attr("damaged") == Some("true"),
            pushed: e
                .children_named("set")
                .filter_map(|c| Some((c.attr("k")?.to_owned(), c.attr("v")?.to_owned())))
                .collect(),
            unread: false,
        })
    }

    /// Writes it into the slot folder `dir`. Written through [`NodeCore::keep_record`],
    /// which has it read again. Refused for one that is [`Self::unread`]: the good file
    /// would be written over.
    pub(in crate::server) fn save(&self, dir: &Path) -> io::Result<()> {
        if self.unread {
            return Err(Code::Busy
                .io("what this machine kept of the site can't be read now: not written over"));
        }
        let mut e = Element::new("idn_site")
            .with_attr("id", &self.id)
            .with_attr("name", &self.name)
            .with_attr("server", &self.server)
            .with_attr("found", if self.found { "true" } else { "false" })
            .with_attr("last_address", self.last_address.as_deref().unwrap_or(""))
            .with_attr("psk", &self.psk.map(|k| b64(&k)).unwrap_or_default())
            .with_attr("last_active", &self.last_active.to_string())
            .with_attr("revoked", if self.revoked { "true" } else { "false" })
            .with_attr("damaged", if self.damaged { "true" } else { "false" });
        for (k, v) in &self.pushed {
            e = e.with_child(Element::new("set").with_attr("k", k).with_attr("v", v));
        }
        // (Private: it holds the passphrase key and the LAN password's hash.)
        idn_common::fsutil::write_private(&dir.join(RECORD), e.to_xml().as_bytes())
    }

    /// The name this site gave the machine (its Site Manager's, or its token's at the join),
    /// for that site only.
    pub(in crate::server) fn given_name(&self) -> Option<String> {
        let name = self.pushed.get(NAME)?.trim();
        (!name.is_empty()).then(|| name.to_owned())
    }

    /// The name it is shown and logged by: its name, else its server's host.
    pub(in crate::server) fn shown_name(&self) -> String {
        if self.name.is_empty() {
            host_of(&self.server)
        } else {
            self.name.clone()
        }
    }
}

/// A record that was set aside, or can't be read, in the log.
fn log_unread(why: &str) {
    idn_open_protocol::log::log(&format!("sites: a remembered site's record: {why}"));
}

/// What a file looked like when it was read: its modified time, its size, and what a
/// rewrite changes besides (every write is a new file renamed over the old one: on Unix
/// its file number, on Windows its creation time). `None`: no such file.
type Stamp = Option<(Option<SystemTime>, u64, u64)>;

fn stamp(p: &Path) -> Stamp {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    let made = std::os::unix::fs::MetadataExt::ino(&m);
    #[cfg(windows)]
    let made = std::os::windows::fs::MetadataExt::creation_time(&m);
    #[cfg(not(any(unix, windows)))]
    let made = 0;
    Some((m.modified().ok(), m.len(), made))
}

/// Whether a file stamped `then` is unchanged `now`. One with no modified time to go by
/// is never taken as unchanged (read again every time).
fn unchanged(then: &Stamp, now: &Stamp) -> bool {
    then == now && then.as_ref().is_none_or(|(at, _, _)| at.is_some())
}

/// The slots' records as last read (every look read and parsed
/// `site.xml`, and the CA too while a record had no id, several times a second while a
/// panel was open, every slot every 2 s in the site loop). An entry is used while its
/// files look as they did when they were read ([`stamp`], taken before the read): a
/// change by another process (the `idn-node` command) is seen at the next look. This
/// process's own writes have it read again; a slot's removal drops its entry. A file that
/// can't be read leaves the entry as it is, for the looks until it can.
#[derive(Default)]
pub(in crate::server) struct RecordCache {
    records: Mutex<BTreeMap<String, CachedRecord>>,
    /// The slots whose `site.xml` couldn't be read (said once): how it looked then, and
    /// when.
    unread: Mutex<BTreeMap<String, (Stamp, Instant)>>,
    /// When each slot's site was last seen connected (Unix seconds), to the minute: the
    /// record on the disk follows an hour at most behind ([`Self::active`]).
    active: Mutex<BTreeMap<String, u64>>,
}

/// The steps the time a site was last active is told in, seconds.
const ACTIVE_STEP: u64 = 60;

/// How old the time in the active site's record may grow before it is saved again, seconds.
/// (The record was written, with two waits for the disk, every minute.)
const ACTIVE_SAVED: u64 = 3600;

/// How long a record that couldn't be read is left before it is tried again, unless its
/// file changed (each try takes a tenth of a second).
const UNREAD_AGAIN: Duration = Duration::from_secs(1);

/// The stamp of no file: a record kept with it is read again at the next look.
const READ_AGAIN: Stamp = Some((None, 0, 0));

#[derive(Clone, Default)]
struct CachedRecord {
    /// `site.xml` as it was when read, and what it held.
    stamp: Stamp,
    record: SiteRecord,
    /// `ca.crt` as it was when read, and its site's id: looked at only while the record
    /// has no id.
    ca: Option<(Stamp, Option<String>)>,
}

impl RecordCache {
    /// A slot's record: as its `site.xml` holds it, with (`with_ca`) the site's id from
    /// its CA when the record has none yet.
    fn get(&self, slot: &str, dir: &Path, with_ca: bool) -> SiteRecord {
        let now = stamp(&dir.join(RECORD));
        let held = self.records.lock_ok().get(slot).cloned();
        let mut c = match held {
            Some(c) if unchanged(&c.stamp, &now) => c,
            // (Read outside the hold: a slow disk doesn't hold up the other slots' looks.)
            held => match self.read(slot, dir, &now) {
                Some(record) => CachedRecord {
                    stamp: now,
                    record,
                    ca: None,
                },
                // Can't be read now: as last read, and read again at a later look.
                None => {
                    let mut c = held.unwrap_or_default();
                    c.stamp = READ_AGAIN;
                    c.record.unread = true;
                    c
                }
            },
        };
        let mut r = c.record.clone();
        if with_ca && r.id.is_empty() {
            let ca_now = stamp(&dir.join("ca.crt"));
            let known =
                c.ca.as_ref()
                    .filter(|(then, _)| unchanged(then, &ca_now))
                    .map(|(_, id)| id.clone());
            let id = match known {
                Some(id) => id,
                None => {
                    let id = slot_ca_id(dir);
                    c.ca = Some((ca_now, id.clone()));
                    id
                }
            };
            if let Some(id) = id {
                r.id = id;
            }
        }
        // (Another look may have put a newer one meanwhile: either is checked against the
        // files at the next look.)
        self.records.lock_ok().insert(slot.to_owned(), c);
        r
    }

    /// `slot`'s record from its file, which looks like `now`; `None` while it can't be read
    /// (logged once until it can).
    fn read(&self, slot: &str, dir: &Path, now: &Stamp) -> Option<SiteRecord> {
        let tried = self.unread.lock_ok().get(slot).copied();
        if tried
            .as_ref()
            .is_some_and(|(then, at)| then == now && at.elapsed() < UNREAD_AGAIN)
        {
            return None;
        }
        match SiteRecord::read(dir) {
            Ok(r) => {
                if tried.is_some() {
                    self.unread.lock_ok().remove(slot);
                }
                Some(r)
            }
            Err(why) => {
                if tried.is_none() {
                    log_unread(&why);
                }
                let at = (*now, Instant::now());
                self.unread.lock_ok().insert(slot.to_owned(), at);
                None
            }
        }
    }

    /// Reads `slot`'s files again at the next look, which has `written` (what was just
    /// saved) to go by should they not be readable then.
    fn read_again(&self, slot: &str, written: Option<&SiteRecord>) {
        let mut records = self.records.lock_ok();
        if let Some(r) = written {
            records.entry(slot.to_owned()).or_default().record = r.clone();
        }
        if let Some(c) = records.get_mut(slot) {
            c.stamp = READ_AGAIN;
        }
    }

    /// The site in `slot` is connected at `now`; its record says it was last active at
    /// `saved`. What to save there now, once that is [`ACTIVE_SAVED`] old.
    pub(in crate::server) fn active(&self, slot: &str, saved: u64, now: u64) -> Option<u64> {
        let mut active = self.active.lock_ok();
        let at = active.entry(slot.to_owned()).or_insert(now);
        if now.saturating_sub(*at) >= ACTIVE_STEP {
            *at = now;
        }
        (now.saturating_sub(saved) >= ACTIVE_SAVED).then_some(now)
    }

    /// When the site in `slot` was last active, `saved` being what its record says.
    pub(in crate::server) fn last_active(&self, slot: &str, saved: u64) -> u64 {
        let at = self.active.lock_ok().get(slot).copied();
        at.map_or(saved, |at| at.max(saved))
    }

    /// Drops what is kept of `slot`.
    fn forget(&self, slot: &str) {
        self.active.lock_ok().remove(slot);
        self.records.lock_ok().remove(slot);
        self.unread.lock_ok().remove(slot);
    }
}

impl NodeCore {
    /// The folder of slot `slot`.
    pub(in crate::server) fn slot_dir(&self, slot: &str) -> PathBuf {
        self.dir.join(SITES_DIR).join(slot)
    }

    /// The slot the membership runs in now: the active site's, else the one of the site
    /// found on the network being asked.
    pub(in crate::server) fn member_slot(&self, s: &Settings) -> Option<String> {
        s.site
            .clone()
            .or_else(|| self.trial_site().and_then(|t| t.slot))
    }

    /// Where the active site's own files are (`routes.xml`, the audio pool): its slot, else
    /// the state folder (no site).
    pub(in crate::server) fn site_file(&self, name: &str) -> PathBuf {
        self.file_of(self.settings().site.as_deref(), name)
    }

    /// [`Self::site_file`] of the site in slot `site` (`None`: no site).
    pub(in crate::server) fn file_of(&self, site: Option<&str>, name: &str) -> PathBuf {
        match site {
            Some(slot) => self.slot_dir(slot).join(name),
            None => self.dir.join(name),
        }
    }

    /// A new slot, made private with this machine's key in it.
    pub(in crate::server) fn new_slot(&self) -> io::Result<String> {
        // (No sweep until its record is there.)
        let _making = self.making_slot.lock_ok();
        let root = self.dir.join(SITES_DIR);
        std::fs::create_dir_all(&root)?;
        let _ = idn_common::fsutil::private_dir(&root);
        for n in 1..=999 {
            let slot = format!("site-{n}");
            let d = root.join(&slot);
            match std::fs::create_dir(&d) {
                Ok(()) => {
                    let _ = idn_common::fsutil::private_dir(&d);
                    self.slot_key(&d)?;
                    // A record at once: a slot without one is swept away.
                    self.keep_record(&slot, &SiteRecord::default())?;
                    return Ok(slot);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(Code::TooMany.io("no free slot for another site"))
    }

    /// This machine's key in a slot (one key for every site: the same fingerprint), put
    /// there if missing or different.
    pub(in crate::server) fn slot_key(&self, d: &Path) -> io::Result<()> {
        let src = self.dir.join("device.key");
        let dst = d.join("device.key");
        let want = std::fs::read(&src)?;
        if std::fs::read(&dst).ok().as_deref() != Some(want.as_slice()) {
            idn_common::fsutil::write_private(&dst, &want)?;
        }
        Ok(())
    }

    /// A slot's record; its site's id from its CA when not noted yet (just joined: the
    /// site loop notes it within 2 s). Read again only once its files changed
    /// ([`RecordCache`]).
    pub(in crate::server) fn record(&self, slot: &str) -> SiteRecord {
        self.records.get(slot, &self.slot_dir(slot), true)
    }

    /// A slot's record as its `site.xml` holds it: [`Self::record`] without the id from
    /// the CA.
    pub(in crate::server) fn stored_record(&self, slot: &str) -> SiteRecord {
        self.records.get(slot, &self.slot_dir(slot), false)
    }

    /// Writes a slot's record.
    pub(in crate::server) fn keep_record(&self, slot: &str, r: &SiteRecord) -> io::Result<()> {
        let saved = r.save(&self.slot_dir(slot));
        // (Read again at the next look: as written, or as a failed write left it.)
        self.records.read_again(slot, saved.is_ok().then_some(r));
        saved
    }

    /// [`Self::keep_record`], a failure logged. A record whose file can't be read now stays
    /// as it is (logged once, by the look that found it so).
    pub(in crate::server) fn save_record(&self, slot: &str, r: &SiteRecord) {
        if r.unread {
            return;
        }
        if let Err(e) = self.keep_record(slot, r) {
            self.log(&format!("sites: keeping {slot}'s record: {e}"));
        }
    }

    /// Saves when each site was last active in its record, where that is [`ACTIVE_STEP`]
    /// or more behind; not the one in `connected`, whose record has its own turns. Under the
    /// hold of `changing`.
    pub(in crate::server) fn save_last_active(&self, connected: Option<&str>) {
        let known: Vec<String> = self.records.active.lock_ok().keys().cloned().collect();
        for slot in known.iter().filter(|s| connected != Some(s.as_str())) {
            let mut r = self.stored_record(slot);
            let at = self.records.last_active(slot, r.last_active);
            // (A slot whose record is gone is being tidied away: not made again.)
            if at.saturating_sub(r.last_active) < ACTIVE_STEP
                || !self.slot_dir(slot).join(RECORD).exists()
            {
                continue;
            }
            r.last_active = at;
            self.save_record(slot, &r);
        }
    }

    /// The slots there are, in order.
    pub(in crate::server) fn slots(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join(SITES_DIR))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter(|n| valid_slot(n))
            .collect();
        v.sort_by_key(|n| n[5..].parse::<u32>().unwrap_or(0));
        v
    }

    /// A slot's site has approved this machine (its certificate is there).
    pub(in crate::server) fn slot_joined(&self, slot: &str) -> bool {
        let d = self.slot_dir(slot);
        d.join("ca.crt").exists() && d.join("device.crt").exists()
    }

    /// Deletes a slot and everything in it, its certificate first: what is left of a slot
    /// that still has one isn't swept ([`Self::sweep_slots`]).
    pub(in crate::server) fn drop_slot(&self, slot: &str) {
        if !valid_slot(slot) {
            return;
        }
        // (The membership that ran there may write a last file as it ends, and the
        // removal then fails on a folder no longer empty: again, briefly; what is still
        // left the site loop sweeps, `sweep_slots`.)
        let d = self.slot_dir(slot);
        self.records.forget(slot);
        self.revoked_said.lock_ok().remove(slot);
        for _ in 0..5 {
            let _ = std::fs::remove_file(d.join("device.crt"));
            if std::fs::remove_dir_all(&d).is_ok() || !d.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Slots left with no record (one removed while its membership still wrote) and
    /// neither active nor being joined: deleted. Not one with a certificate, nor one where
    /// it can't be told (a record out of reach for a moment took the membership with it).
    pub(in crate::server) fn sweep_slots(&self) {
        let _making = self.making_slot.lock_ok();
        let s = self.settings();
        let trial = self.trial_site().and_then(|t| t.slot);
        for slot in self.slots() {
            if s.site.as_deref() == Some(slot.as_str()) || trial.as_deref() == Some(slot.as_str()) {
                continue;
            }
            let d = self.slot_dir(&slot);
            if !still_there(&d.join(RECORD)) && !still_there(&d.join("device.crt")) {
                self.drop_slot(&slot);
            }
        }
    }

    /// A slot left behind without its site's approval (a join that never finished) goes.
    /// Not a site that approved once and revoked this machine (its certificate gone, its
    /// record kept: shown as revoked, forgotten by hand).
    pub(in crate::server) fn let_go_unjoined(&self, slot: Option<&str>) {
        if let Some(slot) = slot
            && !self.slot_joined(slot)
        {
            let r = self.record(slot);
            if r.revoked || r.unread || r.damaged || !r.id.is_empty() {
                return;
            }
            self.drop_slot(slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(name: &str) -> SiteRecord {
        SiteRecord {
            name: name.into(),
            server: "10.255.255.1:5959".into(),
            ..Default::default()
        }
    }

    /// A record is read once while its file stays as it was, and again as soon as it
    /// changes, whoever wrote it (every write is a new file renamed over the old one, as
    /// here); a slot with no record yet is read again once it has one.
    #[test]
    fn records_are_read_again_only_once_their_file_changed() {
        let dir = idn_common::testing::TempDir::new("idn-node-record-cache");
        let cache = RecordCache::default();
        assert_eq!(cache.get("site-1", &dir, true), SiteRecord::default());
        named("AAAA").save(&dir).unwrap();
        assert_eq!(cache.get("site-1", &dir, true).name, "AAAA", "a new file");

        // Changed in place to the same size, its modified time put back: as read before
        // (the file isn't read again while it looks the same).
        let p = dir.join(RECORD);
        let at = std::fs::metadata(&p).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        std::fs::write(&p, text.replace("AAAA", "BBBB")).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(at)
            .unwrap();
        assert_eq!(cache.get("site-1", &dir, true).name, "AAAA");
        // Forgotten (as this process's own writes do): read again.
        cache.forget("site-1");
        assert_eq!(cache.get("site-1", &dir, true).name, "BBBB");

        // Written as every write is (by the `idn-node` command, say): seen at once.
        named("CCCC").save(&dir).unwrap();
        assert_eq!(cache.get("site-1", &dir, false).name, "CCCC");
        // Gone: the default again.
        std::fs::remove_file(&p).unwrap();
        assert_eq!(cache.get("site-1", &dir, true), SiteRecord::default());
    }

    /// A damaged record is set aside and said to be damaged from then on, in a record of its
    /// own (its slot isn't swept away); one saved later without the mark is as any other.
    #[test]
    fn a_damaged_record_says_so() {
        let dir = idn_common::testing::TempDir::new("idn-node-record-damaged");
        let cache = RecordCache::default();
        std::fs::write(dir.join(RECORD), b"<idn_site name=\"Chur").unwrap();
        for _ in 0..2 {
            let r = cache.get("site-1", &dir, true);
            assert!(r.damaged && r.server.is_empty(), "{r:?}");
        }
        assert!(SiteRecord::load(&dir).damaged, "after a restart too");
        let aside = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bad-"))
            .count();
        assert_eq!(aside, 1);
        named("Church").save(&dir).unwrap();
        assert!(!cache.get("site-1", &dir, true).damaged);
    }

    /// A record that can't be read (a folder where the file is) is as last read, is never
    /// written over, and is read again once it can be.
    #[test]
    fn a_record_that_cant_be_read_is_kept() {
        let dir = idn_common::testing::TempDir::new("idn-node-record-unread");
        let (file, away) = (dir.join(RECORD), dir.join("away"));
        named("Church").save(&dir).unwrap();
        let text = std::fs::read(&file).unwrap();
        let cache = RecordCache::default();
        assert_eq!(cache.get("site-1", &dir, true).name, "Church");
        std::fs::rename(&file, &away).unwrap();
        std::fs::create_dir(&file).unwrap();
        for _ in 0..2 {
            let r = cache.get("site-1", &dir, true);
            assert!(r.unread && !r.damaged && r.name == "Church", "{r:?}");
            assert!(r.save(&dir).is_err());
        }
        // After a restart: nothing to go by, and nothing written either.
        let r = RecordCache::default().get("site-1", &dir, true);
        assert!(r.unread && !r.damaged && r.server.is_empty(), "{r:?}");
        assert!(r.save(&dir).is_err());
        assert!(file.is_dir(), "left where it is");
        assert!(idn_common::fsutil::set_aside_copies(&file).is_empty());
        std::fs::remove_dir(&file).unwrap();
        std::fs::rename(&away, &file).unwrap();
        assert_eq!(cache.get("site-1", &dir, true), named("Church"));
        assert_eq!(std::fs::read(&file).unwrap(), text);
    }

    /// A slot with no record is swept away, but not one that holds a certificate.
    #[test]
    fn a_slot_with_a_certificate_is_not_swept() {
        let dir = idn_common::testing::TempDir::new("idn-node-sweep");
        let core = NodeCore::start(dir.path()).unwrap();
        let (member, left) = (core.new_slot().unwrap(), core.new_slot().unwrap());
        std::fs::write(core.slot_dir(&member).join("device.crt"), b"x").unwrap();
        for slot in [&member, &left] {
            std::fs::remove_file(core.slot_dir(slot).join(RECORD)).unwrap();
        }
        core.sweep_slots();
        assert_eq!(core.slots(), std::slice::from_ref(&member));
        core.drop_slot(&member);
        assert!(core.slots().is_empty());
    }

    /// A day connected, looked at every two seconds: the time is saved once an hour, and
    /// told to the minute.
    #[test]
    fn an_active_site_is_saved_once_an_hour() {
        let cache = RecordCache::default();
        let start = 1_700_000_000u64;
        let (mut saved, mut saves) = (start, 0);
        for now in (start..=start + 86_400).step_by(2) {
            if let Some(at) = cache.active("site-1", saved, now) {
                (saved, saves) = (at, saves + 1);
            }
            assert!(now - cache.last_active("site-1", saved) < ACTIVE_STEP);
        }
        assert_eq!(saves, 24);
        // A record from long ago (the first connection after a start): at once.
        assert_eq!(cache.active("site-2", 5, start), Some(start));
        // Another slot's, or one forgotten: what its record says.
        cache.forget("site-1");
        assert_eq!(cache.last_active("site-1", 7), 7);
    }

    /// The time a site was last active is saved once it is no longer connected, and at a
    /// stop; until then the list tells it from memory. A slot removed isn't made again.
    #[test]
    fn a_site_let_go_of_has_its_last_time_saved() {
        let dir = idn_common::testing::TempDir::new("idn-node-last-active");
        let core = NodeCore::start(dir.path()).unwrap();
        let at = 1_700_000_000u64;
        let slot = {
            // (The site loop's own rounds wait meanwhile.)
            let _one_at_a_time = core.changing.lock_ok();
            let slot = core.new_slot().unwrap();
            let mut r = named("Church");
            r.last_active = at;
            core.keep_record(&slot, &r).unwrap();
            assert_eq!(core.records.active(&slot, at, at + 600), None);
            core.save_last_active(Some(&slot));
            assert_eq!(core.stored_record(&slot).last_active, at);
            let list = core.remembered_sites();
            let told = list.iter().find(|x| x.slot == slot).unwrap();
            assert_eq!(told.last_active, at + 600);
            // No longer connected.
            core.save_last_active(None);
            assert_eq!(core.stored_record(&slot).last_active, at + 600);
            assert_eq!(core.stored_record(&slot).name, "Church");
            // A slot whose record is gone.
            let gone = core.new_slot().unwrap();
            core.records.active(&gone, 0, at);
            std::fs::remove_file(core.slot_dir(&gone).join(RECORD)).unwrap();
            core.save_last_active(None);
            assert!(!core.slot_dir(&gone).join(RECORD).exists());
            core.records.active(&slot, at + 600, at + 900);
            slot
        };
        core.shutdown();
        let r = SiteRecord::load(&core.slot_dir(&slot));
        assert_eq!(r.last_active, at + 900);
    }

    /// Just written and not readable at the next look: as written.
    #[test]
    fn a_record_just_written_is_known_while_it_cant_be_read() {
        let dir = idn_common::testing::TempDir::new("idn-node-record-written");
        let cache = RecordCache::default();
        cache.read_again("site-1", Some(&named("Church")));
        std::fs::create_dir(dir.join(RECORD)).unwrap();
        let r = cache.get("site-1", &dir, true);
        assert!(r.unread && r.name == "Church", "{r:?}");
    }

    /// Two slots are kept apart; with no CA, a record without an id stays without one.
    #[test]
    fn each_slot_has_its_own_record() {
        let (a, b) = (
            idn_common::testing::TempDir::new("idn-node-record-a"),
            idn_common::testing::TempDir::new("idn-node-record-b"),
        );
        let cache = RecordCache::default();
        named("Church").save(&a).unwrap();
        named("Hall").save(&b).unwrap();
        assert_eq!(cache.get("site-1", &a, true).name, "Church");
        assert_eq!(cache.get("site-2", &b, true).name, "Hall");
        assert_eq!(cache.get("site-1", &a, true).name, "Church");
        assert!(cache.get("site-1", &a, true).id.is_empty());
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn a_debug_line_has_no_secret() {
        let record = SiteRecord {
            psk: Some([213; 32]),
            pushed: BTreeMap::from([("panel_pin_hash".to_owned(), "hunter2".to_owned())]),
            ..Default::default()
        };
        let line = format!("{record:?}");
        assert!(!line.contains("hunter2") && !line.contains("213"), "{line}");
    }
}
