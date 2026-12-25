//! A remembered site's record (`site.xml`) and the slot folders it and the site's
//! membership are kept in (§N.43.1).

use super::*;

/// What the Node keeps about one remembered site (`site.xml` in its slot).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(in crate::server) struct SiteRecord {
    /// The site's id (the first 16 hex digits of its CA's fingerprint): empty until it
    /// approved this machine.
    pub id: String,
    /// Its name as announced, else the Site Manager's host name.
    pub name: String,
    /// Its server (Discovery Server) as set.
    pub server: String,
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
}

impl SiteRecord {
    /// The record in the slot folder `dir`; the default (no site yet) when there is
    /// none; one that can't be read is logged, and an empty one marked [`Self::damaged`]
    /// takes its place. Read through [`NodeCore::record`], which keeps it.
    pub(in crate::server) fn load(dir: &Path) -> SiteRecord {
        let file = dir.join(RECORD);
        let e = match idn_common::fsutil::load_saved(&file, |b| {
            idn_open_protocol::xml::parse(std::str::from_utf8(b).ok()?)
        }) {
            Ok(Some(e)) => e,
            Ok(None) => return SiteRecord::default(),
            Err(why) => {
                idn_open_protocol::log::log(&format!("sites: a remembered site's record: {why}"));
                let empty = SiteRecord {
                    damaged: true,
                    ..Default::default()
                };
                // (In its place at once: a slot without a record is swept away, with its
                // certificate. Not over one written meanwhile.)
                if !file.exists()
                    && let Err(e) = empty.save(dir)
                {
                    idn_open_protocol::log::log(&format!("sites: {}: {e}", file.display()));
                }
                return empty;
            }
        };
        let a = |k: &str| e.attr(k).unwrap_or("").trim().to_owned();
        SiteRecord {
            id: a("id"),
            name: a("name"),
            server: a("server"),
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
        }
    }

    /// Writes it into the slot folder `dir`. Written through [`NodeCore::keep_record`],
    /// which has it read again.
    pub(in crate::server) fn save(&self, dir: &Path) -> io::Result<()> {
        let mut e = Element::new("idn_site")
            .with_attr("id", &self.id)
            .with_attr("name", &self.name)
            .with_attr("server", &self.server)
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
/// process's own writes and a slot's removal drop its entry.
#[derive(Default)]
pub(in crate::server) struct RecordCache(Mutex<BTreeMap<String, CachedRecord>>);

#[derive(Clone)]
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
        let kept = self
            .0
            .lock_ok()
            .get(slot)
            .filter(|c| unchanged(&c.stamp, &now))
            .cloned();
        // (Read outside the hold: a slow disk doesn't hold up the other slots' looks.)
        let mut c = kept.unwrap_or_else(|| CachedRecord {
            stamp: now,
            record: SiteRecord::load(dir),
            ca: None,
        });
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
        self.0.lock_ok().insert(slot.to_owned(), c);
        r
    }

    /// Reads `slot`'s files again at the next look.
    fn forget(&self, slot: &str) {
        self.0.lock_ok().remove(slot);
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
        match self.settings().site {
            Some(slot) => self.slot_dir(&slot).join(name),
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
        self.records.forget(slot);
        saved
    }

    /// [`Self::keep_record`], a failure logged.
    pub(in crate::server) fn save_record(&self, slot: &str, r: &SiteRecord) {
        if let Err(e) = self.keep_record(slot, r) {
            self.log(&format!("sites: keeping {slot}'s record: {e}"));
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

    /// Deletes a slot and everything in it.
    pub(in crate::server) fn drop_slot(&self, slot: &str) {
        if !valid_slot(slot) {
            return;
        }
        // (The membership that ran there may write a last file as it ends, and the
        // removal then fails on a folder no longer empty: again, briefly; what is still
        // left the site loop sweeps, `sweep_slots`.)
        let d = self.slot_dir(slot);
        self.records.forget(slot);
        for _ in 0..5 {
            if std::fs::remove_dir_all(&d).is_ok() || !d.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Slots left with no record (one removed while its membership still wrote) and
    /// neither active nor being joined: deleted.
    pub(in crate::server) fn sweep_slots(&self) {
        let _making = self.making_slot.lock_ok();
        let s = self.settings();
        let trial = self.trial_site().and_then(|t| t.slot);
        for slot in self.slots() {
            if s.site.as_deref() == Some(slot.as_str()) || trial.as_deref() == Some(slot.as_str()) {
                continue;
            }
            if !self.slot_dir(&slot).join(RECORD).exists() {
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
            if r.revoked || !r.id.is_empty() {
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
