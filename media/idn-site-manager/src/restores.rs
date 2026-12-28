//! What a restore of the Site Manager's folder leaves there for the next start, and the
//! folders a start refuses: one a restore was cut off in, and one that lost its store.
//!
//! A restore from the command line writes two marks before its first file: that it is under
//! way ([`UNDER_WAY`]), and that what follows a restore is still to do
//! ([`idn_open_protocol::backup::mark_renew`]). The first goes once its files are all there,
//! the second once the rest is done, by the command itself or by the next start. (Without
//! them a restore cut short left a folder that started as if nothing had happened: part of
//! the files, the backup's revoked keys and unused tokens working again.)

use idn_common::err::invalid_data;
use std::io;
use std::path::Path;

/// In a folder a restore from the command line is writing: it isn't a site until the restore
/// has run to its end.
pub(crate) const UNDER_WAY: &str = "restore-pending.under-way";
/// The mark of [`idn_open_protocol::backup::mark_renew`], left by a restore that empties the
/// folder first.
pub(crate) const RENEW: &str = "restore-pending.renew";
/// How the folder begins in which a restore set aside the state that was there before it.
pub(crate) const BEFORE: &str = "restore-pending.before-";

/// What a person must know after every restore: a backup doesn't hold what was revoked after
/// it was made (idn-site-manager-sidecar.md §SC.5).
pub const REVOKED_SINCE: &str = "machines revoked after it was made count as let in until a \
    machine that holds the newer revocation list connects again: revoke those you know of now; an \
    application that keeps its own list of revoked machines must apply it again";

/// The start of a restore into the stopped Site Manager's folder `dir` (made if missing),
/// before anything in it changes: both marks written, `note` saying what of the backup is
/// kept ([`crate::restore_note`]).
pub fn restore_begins(dir: &Path, note: &str) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    // (One cut off before left word of where the state before it is: kept.)
    let mark = dir.join(UNDER_WAY);
    if !there(&mark)? {
        idn_common::fsutil::write(mark, b"")?;
    }
    idn_open_protocol::backup::mark_renew(dir, note)
}

/// The marks of a restore in a folder, as they were at one moment.
pub(crate) struct Marks {
    under_way: Option<String>,
    renew: Option<String>,
}

impl Marks {
    /// Those in `dir` now.
    pub(crate) fn of(dir: &Path) -> io::Result<Marks> {
        Ok(Marks {
            under_way: mark(&dir.join(UNDER_WAY))?,
            renew: pending_renewal(dir)?,
        })
    }

    /// The folders in which restores cut off so far set aside what was there before each, the
    /// first one's first.
    pub(crate) fn set_aside(&self) -> Vec<String> {
        let names = self.under_way.iter().flat_map(|t| t.lines());
        names
            .filter(|n| n.starts_with(BEFORE) && !n.contains(['/', '\\']))
            .map(str::to_owned)
            .collect()
    }

    /// Put back in `dir` as they were.
    pub(crate) fn put_back(&self, dir: &Path) -> io::Result<()> {
        match &self.renew {
            Some(note) => idn_open_protocol::backup::mark_renew(dir, note)?,
            None => idn_open_protocol::backup::renewed(dir)?,
        }
        match &self.under_way {
            Some(names) => idn_common::fsutil::write(dir.join(UNDER_WAY), names),
            None => restore_in_place(dir),
        }
    }
}

/// The restore under way in `dir` sets the state that was there aside in its folder `name`:
/// noted before anything is moved.
pub(crate) fn note_set_aside(dir: &Path, name: &str) -> io::Result<()> {
    let path = dir.join(UNDER_WAY);
    let so_far = mark(&path)?.unwrap_or_default();
    idn_common::fsutil::write(path, format!("{so_far}{name}\n"))
}

/// The restored files are all in `dir`; what follows a restore may still be to do (the next
/// start does it).
pub fn restore_in_place(dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(dir.join(UNDER_WAY)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The restore into `dir` is done, and what follows it too: both marks gone.
pub fn restore_ends(dir: &Path) -> io::Result<()> {
    restore_in_place(dir)?;
    idn_open_protocol::backup::renewed(dir)
}

/// Whether `path` is there; an error, naming it, when that can't be told now.
fn there(path: &Path) -> io::Result<bool> {
    path.try_exists()
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Refuses a start on a folder a restore was cut off in.
pub(crate) fn refuse_under_way(dir: &Path) -> io::Result<()> {
    if !there(&dir.join(UNDER_WAY))? {
        return Ok(());
    }
    // (Not known: said without it.)
    let before = match Marks::of(dir).map(|m| m.set_aside()) {
        Ok(names) if !names.is_empty() => {
            format!(" (what was there before is in {} there)", names.join(", "))
        }
        _ => String::new(),
    };
    Err(invalid_data(format!(
        "a restore into {} was cut off before its end, so the folder holds only a part of the \
         site: run the restore again, with --replace{before}",
        dir.display()
    )))
}

/// The note of a restore into `dir` whose renewal is still to do, `None` when there is none.
/// A mark that can't be read now is an error (taken for none, the backup's API keys and
/// unused tokens stayed good); one that isn't text keeps nothing of the backup's.
pub(crate) fn pending_renewal(dir: &Path) -> io::Result<Option<String>> {
    mark(&dir.join(RENEW))
}

/// The text of the mark at `path`, `None` when it isn't there.
fn mark(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read(path) {
        Ok(b) => Ok(Some(String::from_utf8(b).unwrap_or_default())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// The events that waited for the store before a restore, taken away: another moment's, or
/// another site's.
pub(crate) fn forget_late_events(dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(dir.join(crate::journal::LATE_FILE)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The last of what follows a restore into `dir`, at the start after it: the backup's login
/// tokens marked to be switched off and its API keys switched off, unless `note` keeps them;
/// then the mark goes, when the store was renewed too (`renewed`). What fails is said with
/// `say`, and tried again at the next start. Whether all of it is done.
pub(crate) fn finish(
    dir: &Path,
    note: &str,
    mut renewed: bool,
    say: &(dyn Fn(String) + Send + Sync),
) -> bool {
    say(format!("restored from a backup: {REVOKED_SINCE}"));
    // Every person's tokens, unless kept: marked here, withdrawn once the site authority
    // is open (`tokens::switch_off_logins`).
    if !crate::tokens::note_has(note, crate::tokens::KEEP_LOGIN_TOKENS)
        && let Err(e) = crate::tokens::mark_logins_off(dir)
    {
        renewed = false;
        say(format!(
            "restored: the backup's login tokens not marked to be switched off (tried \
             again at the next start): {e}"
        ));
    }
    // Listed as revoked here, stopped once the site authority is open
    // (`tokens::stop_revoked_keys_at_start`).
    if !crate::tokens::note_has(note, crate::tokens::KEEP_API_KEYS) {
        match crate::tokens::switch_off_api_keys(dir) {
            Ok(0) => {}
            Ok(n) => say(format!(
                "restored: the backup's {n} API keys switched off (make new ones)"
            )),
            Err(e) => {
                renewed = false;
                say(format!(
                    "restored: the backup's API keys not switched off (tried again at \
                     the next start): {e}"
                ));
            }
        }
    }
    if renewed && let Err(e) = idn_open_protocol::backup::renewed(dir) {
        say(format!("the restore's mark not cleared: {e}"));
    }
    renewed
}

/// [`finish`] after a restore of the site's database, which the application marked
/// ([`idn_store::Store::mark_restored`]), its files put back in `dir` by the start: nothing
/// of the backup is kept, and the database's mark goes once all is done, what was changed in
/// the folder sent to the database first. (Only the store was renewed: a named API key
/// revoked after the backup, and every login token withdrawn since, worked again.)
pub(crate) fn finish_database(
    store: &idn_store::Store,
    dir: &Path,
    renewed: bool,
    say: &(dyn Fn(String) + Send + Sync),
) {
    if !finish(dir, "", renewed, say) {
        return;
    }
    // (In this order: the mark gone first, a stop here left the database with the backup's
    // keys as working ones, and the next start put them back.)
    if let Err(e) = store.files_sync(dir).and_then(|_| store.clear_restored()) {
        say(format!("the database's restore mark not cleared: {e}"));
    }
}

/// Refuses a start that would make a new, empty store beside a site authority that has
/// members: its store's file `file` (in the built-in database) is gone from the folder
/// `data`. `authority` is the site authority's folder. (Started all the same, the site had
/// its keys and no machines, and an empty revocation list: a revoked machine was accepted
/// again.)
///
/// A folder with the authority's lists as files beside its keys isn't one: they are moved
/// into the store at its first start. Nor is a new site cut short in its first start: its
/// store is made before its keys.
pub(crate) fn refuse_lost_store(file: &Path, data: &Path, authority: &Path) -> io::Result<()> {
    if there(file)? {
        return Ok(());
    }
    let named = |what: &str| {
        invalid_data(format!(
            "{}: the site's store is missing: {what}",
            file.display()
        ))
    };
    if file == data.join(crate::site_lists::STORE_FILE)
        && there(&data.join(crate::link::server::sidecar::MOVED_STORE))?
    {
        return Err(named(
            "it was moved into Postgres: start with that database (IDN_STORE)",
        ));
    }
    if !there(&authority.join("ca.key"))? {
        return Ok(());
    }
    for part in idn_authority::PARTS {
        if there(&authority.join(part))? {
            return Ok(());
        }
    }
    Err(named(
        "put the file back, or restore a backup; for a new site instead, use an empty folder",
    ))
}

/// The error of a start that must find a site in `dir` and finds none
/// ([`crate::host::start_existing`]).
pub(crate) fn no_site(dir: &Path) -> io::Error {
    idn_common::code::Code::NoSite.io_as(
        io::ErrorKind::NotFound,
        format_args!(
            "no site in {} (its folder missing or empty?)",
            dir.display()
        ),
    )
}

/// The redb file `backend` names for a full Site Manager's store, checked to be the one in
/// its folder `dir`: its backups, its restores and its stop go by that file.
pub(crate) fn refuse_other_file(backend: &idn_store::Backend, dir: &Path) -> io::Result<()> {
    match backend.redb_file() {
        Some(p) if p != dir.join(crate::site_lists::STORE_FILE) => {
            Err(idn_common::err::invalid_input(format!(
                "store.at: {}: a full Site Manager's own database is {} in its folder (leave \
                 store.at out, or name a Postgres)",
                p.display(),
                crate::site_lists::STORE_FILE
            )))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;
    use idn_open_protocol::backup;

    #[test]
    fn a_restore_cut_off_is_refused_until_it_ends() {
        let d = TempDir::new("idn-sm-restore-marks");
        let dir = d.join("site");
        restore_begins(&dir, "a note").unwrap();
        let e = refuse_under_way(&dir).unwrap_err();
        assert!(e.to_string().contains("run the restore again"), "{e}");
        // The library's own mark, by its name here.
        assert_eq!(backup::renew_pending(&dir).as_deref(), Some("a note"));
        assert_eq!(pending_renewal(&dir).unwrap().as_deref(), Some("a note"));
        restore_in_place(&dir).unwrap();
        refuse_under_way(&dir).unwrap();
        assert!(pending_renewal(&dir).unwrap().is_some(), "still to renew");
        restore_ends(&dir).unwrap();
        assert_eq!(pending_renewal(&dir).unwrap(), None);
    }

    /// A mark that can't be read isn't none.
    #[test]
    fn a_renewal_that_cant_be_read_is_an_error() {
        let d = TempDir::new("idn-sm-restore-unread");
        std::fs::create_dir(d.join(RENEW)).unwrap();
        let e = pending_renewal(&d).unwrap_err();
        assert!(e.to_string().contains(RENEW), "{e}");
        std::fs::remove_dir(d.join(RENEW)).unwrap();
        std::fs::write(d.join(RENEW), [0xff, 0xfe]).unwrap();
        assert_eq!(pending_renewal(&d).unwrap().as_deref(), Some(""));
    }

    /// After a restore of the database nothing of the backup's keys and login tokens is
    /// kept; one not renewed yet keeps the folder's mark for the next start.
    #[test]
    fn a_restored_database_ends_its_keys_and_logins() {
        let d = TempDir::new("idn-sm-restore-database");
        let store = idn_store::Store::open(&idn_store::Backend::Redb(
            d.join(crate::site_lists::STORE_FILE),
        ))
        .unwrap();
        let keys = d.join("api_keys.json");
        std::fs::write(&keys, r#"[{"id": "k1", "created": 1}]"#).unwrap();
        // (A folder's note doesn't keep them: it is of another restore.)
        backup::mark_renew(&d, &crate::restore_note(true, true)).unwrap();
        finish_database(&store, &d, false, &|_| {});
        assert!(pending_renewal(&d).unwrap().is_some(), "to do again");
        finish_database(&store, &d, true, &|_| {});
        let list: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&keys).unwrap()).unwrap();
        assert_eq!(list[0]["revoked"], true);
        assert!(d.join("logins-off.pending").exists());
        assert_eq!(pending_renewal(&d).unwrap(), None);
    }

    #[test]
    fn a_site_whose_store_is_gone_is_refused() {
        let d = TempDir::new("idn-sm-lost-store");
        let file = d.join(crate::site_lists::STORE_FILE);
        // A new folder.
        refuse_lost_store(&file, &d, &d).unwrap();
        std::fs::write(d.join("ca.key"), b"x").unwrap();
        assert!(refuse_lost_store(&file, &d, &d).is_err());
        // One whose lists are files still.
        std::fs::write(d.join(idn_authority::DEVICES_PART), b"").unwrap();
        refuse_lost_store(&file, &d, &d).unwrap();
        std::fs::remove_file(d.join(idn_authority::DEVICES_PART)).unwrap();
        // Its store in Postgres, started without it.
        std::fs::write(d.join(crate::link::server::sidecar::MOVED_STORE), b"").unwrap();
        let e = refuse_lost_store(&file, &d, &d).unwrap_err();
        assert!(e.to_string().contains("IDN_STORE"), "{e}");
        std::fs::write(&file, b"").unwrap();
        refuse_lost_store(&file, &d, &d).unwrap();
    }
}
