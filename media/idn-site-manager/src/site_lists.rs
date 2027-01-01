//! The site authority's lists in the site's one store: the
//! devices, the denied, the relays, the CRL's number and the join codes, each a row of
//! the `authority_lists` table under the name its file had. The parts of one change are
//! written in one transaction: a stop can no longer leave a machine revoked in one list
//! and not yet denied in the other, as it could between two of the authority's files. A
//! site's backup carries them in the store's copy (§SM.8), a snapshot likewise.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use idn_authority::{DEVICES_PART, ListStore, PARTS};
use idn_common::code::Code;
use idn_store::{Store, Table};

/// The authority's lists: a part's name (`devices.tsv`, …) to its bytes.
pub(crate) const AUTHORITY_LISTS: Table<str, [u8]> = Table::new("authority_lists");

/// The store's file in a Site Manager's folder.
pub(crate) const STORE_FILE: &str = "site.redb";
/// The site's broker's file there, whatever the store (a running Site Manager on Postgres
/// may have this one open).
const BROKER_FILE: &str = "mqtt.redb";

/// Beside a staged restore while it is put in place ([`idn_open_protocol::backup`]'s): the
/// tries so far.
const APPLYING: &str = "restore-pending.applying";

/// How long a start waits for the databases of a folder with a staged restore to be closed,
/// before it is refused (a Site Manager that just stopped may hold one a moment longer).
const HELD_MOST: Duration = Duration::from_secs(1);

/// The site authority's lists on the site's store.
pub struct SiteLists {
    store: Store,
    /// The authority's folder: where its lists were files before, and where a copy of a
    /// part that can't be read is kept.
    dir: PathBuf,
}

impl SiteLists {
    /// The lists on the site's store `store`, for the authority of folder `dir`. The
    /// lists a Site Manager from before 2026-12-09 kept as files there (and the files a
    /// backup from then brings back) are moved in, in one transaction, then removed: a
    /// part the store already has is the store's, its file left alone and said (after
    /// `log_name` when there is one: the link server's `Config::log_name`).
    pub fn open(store: &Store, dir: &Path, log_name: Option<&str>) -> io::Result<Arc<SiteLists>> {
        store.write(|w| w.create_table(AUTHORITY_LISTS))?;
        let mut files = Vec::new();
        for part in PARTS {
            let path = dir.join(part);
            match std::fs::read(&path) {
                Ok(b) => files.push((part, path, b)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                // There but unreadable: not a new site (read as none, the device list
                // started empty and a revoked machine was accepted again).
                Err(e) => {
                    return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
                }
            }
        }
        if !files.is_empty() {
            let moved = store.write(|w| {
                let mut moved = Vec::new();
                for (part, _, bytes) in &files {
                    if w.get(AUTHORITY_LISTS, *part)?.is_none() {
                        w.insert(AUTHORITY_LISTS, *part, bytes.as_slice())?;
                        moved.push(*part);
                    }
                }
                Ok(moved)
            })?;
            for (part, path, _) in &files {
                if moved.contains(part) {
                    // (Left behind by a failure here, it is found again at the next
                    // start, the store then having the part: said below.)
                    let _ = std::fs::remove_file(path);
                } else {
                    crate::link::server::log_as(
                        log_name,
                        &format!(
                            "site manager: {} is not read: the site's store keeps this list now",
                            path.display()
                        ),
                    );
                }
            }
            if !moved.is_empty() {
                crate::link::server::log_as(
                    log_name,
                    &format!(
                        "site manager: the site authority's lists moved into the site's store ({})",
                        moved.join(", ")
                    ),
                );
            }
        }
        Ok(Arc::new(SiteLists {
            store: store.clone(),
            dir: dir.to_owned(),
        }))
    }
}

impl ListStore for SiteLists {
    fn read(&self, part: &str) -> io::Result<Option<Vec<u8>>> {
        self.store.read(|r| r.get(AUTHORITY_LISTS, part))
    }

    fn write(&self, parts: &[(&str, &[u8])]) -> io::Result<()> {
        self.store.write(|w| {
            for (part, bytes) in parts {
                w.insert(AUTHORITY_LISTS, *part, *bytes)?;
            }
            Ok(())
        })
    }

    fn place(&self, part: &str) -> String {
        format!("the site's store ({}), list {part}", self.store.describe())
    }

    fn copy_aside(&self, part: &str, bytes: &[u8]) -> io::Result<String> {
        let path = self
            .dir
            .join(format!("{part}.unreadable-{}", idn_common::epoch::secs()));
        idn_common::fsutil::write_private(&path, bytes)?;
        Ok(path.display().to_string())
    }
}

/// The site's machine list in the Site Manager's folder `dir` as it is now, for a staged
/// restore's check (`backup::stage_with`, `apply_staged_with`: not put in place when
/// machines joined since it was staged). From the folder's running store, else from its
/// store's file (redb; opened for this read alone, before the Site Manager opens it),
/// else the file a Site Manager from before kept; empty when there is none of them. An
/// error when the one there is can't be read. (It was an empty list, as a site no machine
/// has joined: a second start on a running site's folder put the restore over it.)
pub(crate) fn devices_now(dir: &Path) -> io::Result<Vec<u8>> {
    let of = |store: &Store| -> io::Result<Option<Vec<u8>>> {
        store.read(|r| {
            if !r.tables()?.iter().any(|t| t == AUTHORITY_LISTS.name()) {
                return Ok(None);
            }
            r.get(AUTHORITY_LISTS, DEVICES_PART)
        })
    };
    let file = dir.join(STORE_FILE);
    let kept = match crate::files::store_of(dir) {
        Some(s) => of(&s)?,
        None if file.is_file() => of(&Store::open_redb(&file)?)?,
        None => None,
    };
    if let Some(list) = kept {
        return Ok(list);
    }
    let path = dir.join(DEVICES_PART);
    match std::fs::read(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        r => r.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// [`devices_now`] for a staged restore about to be put in place: empty also for a store
/// that is damaged (its file can be read, but isn't a database any more), which a restore is
/// there to replace.
fn devices_or_damaged(dir: &Path) -> io::Result<Vec<u8>> {
    let first = match devices_now(dir) {
        Ok(list) => return Ok(list),
        Err(e) => e,
    };
    let whole = std::fs::File::open(dir.join(STORE_FILE))
        .and_then(|mut f| io::copy(&mut f, &mut io::sink()));
    if whole.is_err() {
        return Err(first);
    }
    // (Asked again: what stood in the way the first time may be over.)
    devices_now(dir).or_else(|e| {
        idn_open_protocol::log::log(&format!(
            "restore: the site's store can't be used, and is replaced: {e}"
        ));
        Ok(Vec::new())
    })
}

/// Voice's store in the same folder, a Voice server's of its own too.
const VOICE_FILE: &str = "voice/voice.redb";

/// Whether Voice's store in the Site Manager's folder `dir` is in use: a Voice server runs
/// there, or another program has it open. Then what to stop.
pub(crate) fn voice_in_use(dir: &Path) -> Option<String> {
    const STOP: &str = "Voice runs on that folder: stop the Voice server (idn-voice-server) first";
    if idn_voice_server::runs_on(dir) {
        return Some(STOP.to_owned());
    }
    let e = idn_store::snapshot::ensure_closed(&dir.join(VOICE_FILE)).err()?;
    let open = e.to_string().contains("already open");
    open.then(|| format!("{STOP} ({VOICE_FILE}: {e})"))
}

/// Refuses (`in_use`) while a Site Manager runs on `dir`, in this process or another: one
/// that runs has its store or its broker's open; and while a Voice server of its own does. A
/// database that can't be opened for another reason doesn't count.
fn refuse_running(dir: &Path) -> io::Result<()> {
    let refused = |why: std::fmt::Arguments<'_>| {
        Err(Code::InUse.io_as(
            io::ErrorKind::Other,
            format_args!(
                "a restore is staged in {}, and a Site Manager runs on that folder: stop it \
                 first ({why})",
                dir.display()
            ),
        ))
    };
    if crate::files::runs_in(dir) {
        return refused(format_args!("it runs in this process"));
    }
    let until = Instant::now() + HELD_MOST;
    for file in [STORE_FILE, BROKER_FILE] {
        while let Err(e) = idn_store::snapshot::ensure_closed(&dir.join(file)) {
            if !e.to_string().contains("already open") {
                break;
            }
            if Instant::now() >= until {
                return refused(format_args!("{file}: {e}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    while let Some(why) = voice_in_use(dir) {
        if Instant::now() >= until {
            return Err(Code::InUse.io_as(
                io::ErrorKind::Other,
                format_args!("a restore is staged in {}: {why}", dir.display()),
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// A staged restore put in place at start ([`idn_open_protocol::backup::apply_staged`]),
/// the site's machine list read where the Site Manager keeps it, and the storage locations
/// entered here kept ([`crate::backups::keep_locations`]). Refused, nothing changed, while a
/// Site Manager runs on the folder, and while the machine list can't be read.
pub(crate) fn apply_staged(dir: &Path) -> io::Result<bool> {
    // (Looked at only with one staged: any other start says itself what is in its way.)
    if !dir.join(idn_open_protocol::backup::STAGED).is_dir() {
        return Ok(false);
    }
    refuse_running(dir)?;
    // The count of the tries so far, which says the last one was cut off partway: when it
    // can't be read now, nothing is decided without it. (Taken for none, the half-restored
    // folder's machine list didn't match, and the restore was set aside halfway.)
    let tries = dir.join(APPLYING);
    if let Err(e) = std::fs::read(&tries)
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(io::Error::new(
            e.kind(),
            format!("{}: {e}", tries.display()),
        ));
    }
    let devices = devices_or_damaged(dir)?;
    // (Without them the site starts all the same: they are entered again.)
    if let Err(e) = crate::backups::keep_locations(dir) {
        idn_open_protocol::log::log(&format!(
            "restore: the storage locations entered here couldn't be kept: {e}"
        ));
    }
    // (Without this machine's own members, as it was staged: a service of the host that
    // joined since doesn't stop it.)
    idn_open_protocol::backup::apply_staged_with(dir, &|| crate::backups::others(dir, &devices))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_authority::{Authority, AuthorityConfig, DENIED_PART};

    /// A restore staged while no machine had joined, then one joined: a second start on the
    /// folder is refused while the site runs and changes nothing; once it stopped, the
    /// restore isn't used.
    #[test]
    fn a_staged_restore_is_not_put_under_a_running_site() {
        let dir = idn_common::testing::TempDir::new("idn-sm-staged-running");
        let files = [("ca.key".to_owned(), b"from a backup".to_vec())];
        std::fs::write(dir.join("ca.key"), b"the site's own").unwrap();
        idn_open_protocol::backup::stage_with(&files, &dir, b"").unwrap();
        let store = Store::open_redb(&dir.join(STORE_FILE)).unwrap();
        SiteLists::open(&store, &dir, None)
            .unwrap()
            .write(&[(DEVICES_PART, b"1\taa\tapp\t0\t0\tStage\n".as_slice())])
            .unwrap();
        let staged = dir.join(idn_open_protocol::backup::STAGED);
        assert!(devices_now(&dir).is_err(), "not an empty list");
        let e = apply_staged(&dir).unwrap_err();
        assert_eq!(idn_common::code::code_of(&e), Code::InUse);
        assert!(staged.is_dir(), "left for the next start");
        assert_eq!(
            std::fs::read(dir.join("ca.key")).unwrap(),
            b"the site's own"
        );
        drop(store);
        assert!(!apply_staged(&dir).unwrap());
        assert!(!staged.exists());
        assert_eq!(
            std::fs::read(dir.join("ca.key")).unwrap(),
            b"the site's own"
        );
    }

    /// Nor under a Voice server of its own that runs on the folder, its store open: the error
    /// says to stop that one.
    #[test]
    fn a_staged_restore_is_not_put_under_a_voice_server() {
        let dir = idn_common::testing::TempDir::new("idn-sm-staged-voice");
        std::fs::create_dir(dir.join("voice")).unwrap();
        let voice = Store::open_redb(&dir.join(VOICE_FILE)).unwrap();
        let files = [("ca.key".to_owned(), b"from a backup".to_vec())];
        idn_open_protocol::backup::stage_with(&files, &dir, b"").unwrap();
        let e = apply_staged(&dir).unwrap_err();
        assert_eq!(idn_common::code::code_of(&e), Code::InUse);
        assert!(e.to_string().contains("idn-voice-server"), "{e}");
        assert!(dir.join(idn_open_protocol::backup::STAGED).is_dir());
        assert!(!dir.join("ca.key").exists());
        drop(voice);
        assert!(apply_staged(&dir).unwrap());
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), b"from a backup");
    }

    /// Whether the last try was cut off can't be read: the start fails, the restore stays.
    #[test]
    fn a_staged_restore_waits_for_its_count_of_tries() {
        let dir = idn_common::testing::TempDir::new("idn-sm-staged-tries");
        let files = [("ca.key".to_owned(), b"from a backup".to_vec())];
        idn_open_protocol::backup::stage_with(&files, &dir, b"").unwrap();
        std::fs::create_dir(dir.join(APPLYING)).unwrap();
        let e = apply_staged(&dir).unwrap_err();
        assert!(e.to_string().contains(APPLYING), "{e}");
        assert!(dir.join(idn_open_protocol::backup::STAGED).is_dir());
        std::fs::remove_dir(dir.join(APPLYING)).unwrap();
        // (The library's own name for it: a count there means another try, whatever the
        // machine list.)
        idn_open_protocol::backup::stage_with(&files, &dir, b"another list").unwrap();
        std::fs::write(dir.join(APPLYING), "1").unwrap();
        assert!(apply_staged(&dir).unwrap());
    }

    /// A damaged store doesn't stop the restore that replaces it.
    #[test]
    fn a_staged_restore_replaces_a_damaged_store() {
        let dir = idn_common::testing::TempDir::new("idn-sm-staged-damaged");
        std::fs::write(dir.join(STORE_FILE), [b'x'; 5000]).unwrap();
        let files = [("ca.key".to_owned(), b"from a backup".to_vec())];
        idn_open_protocol::backup::stage_with(&files, &dir, b"").unwrap();
        assert!(apply_staged(&dir).unwrap());
        assert_eq!(std::fs::read(dir.join("ca.key")).unwrap(), b"from a backup");
    }

    /// The authority's lists live in the site's store: the files a Site Manager from
    /// before kept are moved in once and removed, a later start reads the store, and the
    /// staged restore's check reads the machine list there.
    #[test]
    fn the_lists_move_into_the_store_and_stay_there() {
        let dir = idn_common::testing::TempDir::new("idn-sm-site-lists");
        // A site from before: its lists as files.
        let fp = {
            let a = Authority::open(AuthorityConfig {
                state_dir: dir.to_path_buf(),
                passphrase: None,
            })
            .unwrap();
            let key = idn_open_protocol::trust::pki::KeyFile::load_or_create(&dir.join("dev.key"))
                .unwrap();
            a.enrol_approved(&key.spki(), "a machine", "app").unwrap();
            a.devices()[0].fingerprint.clone()
        };
        let before = std::fs::read(dir.join(DEVICES_PART)).unwrap();
        assert!(!before.is_empty());
        assert_eq!(devices_now(&dir).unwrap(), before);

        let open = || {
            let store = Store::open_redb(&dir.join(STORE_FILE)).unwrap();
            let settings = crate::site_settings::SiteSettings::open(&store).unwrap();
            let lists = SiteLists::open(&store, &dir, None).unwrap();
            let a = Authority::open_with_stores(
                AuthorityConfig {
                    state_dir: dir.to_path_buf(),
                    passphrase: None,
                },
                Arc::new(settings),
                lists.clone(),
            )
            .unwrap();
            (a, lists)
        };
        {
            let (a, lists) = open();
            // Moved as they were, the files gone.
            assert!(!dir.join(DEVICES_PART).exists());
            assert_eq!(lists.read(DEVICES_PART).unwrap().unwrap(), before);
            assert_eq!(a.devices().len(), 1);
            // A change is written to the store, never to a file again: the device list
            // and the deny list together.
            a.revoke(&fp).unwrap();
            assert!(!dir.join(DEVICES_PART).exists());
            assert!(!dir.join(DENIED_PART).exists());
            assert_ne!(lists.read(DEVICES_PART).unwrap().unwrap(), before);
            assert!(
                lists
                    .read(idn_authority::CRL_NUMBER_PART)
                    .unwrap()
                    .is_some()
            );
        }
        // The staged restore's check reads the store's file while nothing has it open.
        let now = devices_now(&dir).unwrap();
        assert_ne!(now, before);
        // The next start reads the store: the machine still revoked.
        let (a, lists) = open();
        assert_eq!(lists.read(DEVICES_PART).unwrap().unwrap(), now);
        assert!(a.devices().iter().all(|d| d.revoked));
        // A file that turns up again (an old backup restored beside a newer store) is
        // not read: the store's list stands.
        std::fs::write(dir.join(DEVICES_PART), &before).unwrap();
        drop((a, lists));
        let (a, _) = open();
        assert!(a.devices().iter().all(|d| d.revoked));
    }
}
