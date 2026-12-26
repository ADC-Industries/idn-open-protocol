//! Snapshots of a store while its program runs, and the pieces of putting one back.
//!
//! - [`copy_tables`]: every table of a store, as one read transaction sees it (one moment,
//!   however long the copy takes), into another store (a new redb file, for a snapshot),
//!   a commit every [`ROWS_PER_COMMIT`] rows so the copy never holds a whole table in
//!   memory. A table the caller didn't list fails the copy rather than being left out.
//! - [`write_new_dir`]: a snapshot's folder written beside its target under a name of its
//!   own, synced to the disk and renamed when complete, so a half-written snapshot is
//!   never taken for one.
//! - [`copy_dir`]: a folder's files copied and synced, links not followed (each logged),
//!   names the caller skips left out; a name it can't copy fails it. [`copy_dir_in_use`]
//!   the same of a folder a program works in, whose files may go while it is copied.
//! - For a restore: [`ensure_closed`] (no program has the redb file open), [`is_empty_dir`]
//!   and [`empty_dir`].
//!
//! What a snapshot holds about itself, which tables it lists and what a restore renews
//! belong to the program (the Site Manager's sidecar API, §SC.4).

use crate::{Codec, KeyCodec, Read, Store, Table, Write};
use idn_common::fsutil::{sync_dir, sync_file};
use std::io;
use std::path::Path;

/// Rows copied per commit: one commit of the whole store held all of it in memory until
/// the end.
pub const ROWS_PER_COMMIT: usize = 10_000;

/// A table of any key and value types, so a program lists all of its tables in one slice
/// (`&[&TOKENS, &INBOX, …]`) for [`copy_tables`].
pub trait AnyTable {
    /// The table's name.
    fn name(&self) -> &'static str;
    /// Copies it as `from` sees it into `to`; how many rows ([`crate::copy_table`]).
    fn copy(&self, from: &Read<'_>, to: &Store, per_commit: usize) -> io::Result<u64>;
    /// Copies it as `from` sees it into the write transaction `to`; how many rows
    /// ([`crate::copy_table_in`]).
    fn copy_in(&self, from: &Read<'_>, to: &Write<'_>) -> io::Result<u64>;
    /// Makes it, empty, in the write transaction `to`.
    fn make_in(&self, to: &Write<'_>) -> io::Result<()>;
    /// Makes it in the write transaction `to`, every row it has there removed.
    fn clear_in(&self, to: &Write<'_>) -> io::Result<()>;
    /// How many rows it has as `r` sees it (0 for a table not made yet).
    fn rows(&self, r: &Read<'_>) -> io::Result<u64>;
}

impl<K: KeyCodec + ?Sized, V: Codec + ?Sized> AnyTable for Table<K, V> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn copy(&self, from: &Read<'_>, to: &Store, per_commit: usize) -> io::Result<u64> {
        crate::copy_table(from, to, *self, per_commit)
    }

    fn copy_in(&self, from: &Read<'_>, to: &Write<'_>) -> io::Result<u64> {
        crate::copy_table_in(from, to, *self)
    }

    fn make_in(&self, to: &Write<'_>) -> io::Result<()> {
        to.create_table(*self)
    }

    fn clear_in(&self, to: &Write<'_>) -> io::Result<()> {
        to.create_table(*self)?;
        to.clear(*self).map(drop)
    }

    fn rows(&self, r: &Read<'_>) -> io::Result<u64> {
        r.len(*self)
    }
}

/// Moves a redb file a program kept before into `to`, a Postgres store, at the program's
/// start (idn-store.md §ST.4 "Moving in"): done when `to` has no rows in any of `tables`
/// and was never moved into; every table copied as [`copy_tables`] copies them. Returns
/// the rows copied, `None` when there was nothing to move (no file, a redb store, moved
/// already, or rows of its own). The move is marked in the store's `meta`
/// (`moved_from_redb`: `copying`, then `done`), so it happens once; one cut off partway
/// is made again from the start (its tables were empty before it, and no program runs on
/// them until it is done). The file is then renamed `NAME.moved`
/// (`site.redb.moved`), so a schema dropped and made again, or a backup from before the
/// move put back, never takes in its old rows unseen; a rename that fails is logged (the
/// mark still keeps the move from happening twice).
pub fn move_from_redb(
    to: &Store,
    file: &Path,
    tables: &[&dyn AnyTable],
) -> io::Result<Option<u64>> {
    if !to.is_postgres() || !file.exists() {
        return Ok(None);
    }
    let mut again = false;
    match to.meta_get(MOVED)?.as_deref() {
        Some("done") => {
            // Said, not silent: a file there again after its move (put
            // back from a backup, or its rename failed) is left alone, every start.
            to.log(&not_moved_line(
                file,
                "the database already holds what was moved from it before",
            ));
            return Ok(None);
        }
        Some(_) => again = true,
        None => {}
    }
    let used = !again
        && to.read(|r| {
            for t in tables {
                if t.rows(r)? > 0 {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
    if used {
        // Said, not silent: a file left beside a database with rows of its own is either
        // an old one or a move that came too late.
        to.log(&not_moved_line(
            file,
            "the database already holds rows of its own (a site or a service already there)",
        ));
        return Ok(None);
    }
    let from = Store::open_redb(file)?;
    // A table the program doesn't list fails the move here, before anything is written
    // (found after the copy, it left the move marked as cut off for good).
    from.read(|r| known_tables(r, tables))?;
    if again {
        to.log(&format!(
            "store: moving {} into Postgres was cut off partway: copied again",
            file.display()
        ));
        to.write(|w| tables.iter().try_for_each(|t| t.clear_in(w)))?;
    } else {
        to.meta_set(MOVED, "copying")?;
    }
    let rows = from.read(|r| copy_tables(r, to, tables, ROWS_PER_COMMIT))?;
    to.meta_set(MOVED, "done")?;
    // The source closed before it is renamed (Windows refuses an open file's rename).
    drop(from);
    let mut moved = file.as_os_str().to_owned();
    moved.push(".moved");
    let moved = std::path::PathBuf::from(moved);
    match std::fs::rename(file, &moved) {
        Ok(()) => to.log(&format!(
            "store: {} moved into Postgres ({rows} rows); the file is now {}",
            file.display(),
            moved.display()
        )),
        Err(e) => to.log(&format!(
            "store: {} moved into Postgres ({rows} rows); renaming it to {} failed ({e}), \
             left as it was",
            file.display(),
            moved.display()
        )),
    }
    Ok(Some(rows))
}

/// The `meta` key marking a move from redb ([`move_from_redb`]).
const MOVED: &str = "moved_from_redb";

/// The log line for a redb file found at start and not moved into Postgres, `why` being
/// the reason: what was found, that it was not moved, and that it is left as it is.
fn not_moved_line(file: &Path, why: &str) -> String {
    format!(
        "store: found {}, not moved into Postgres: {why}; the file is left as it is",
        file.display()
    )
}

/// Copies every table `from` has into `to`, in the order `tables` lists them, a commit
/// every `per_commit` rows (an empty table is made all the same); how many rows. A table
/// `from` has that `tables` doesn't list fails the copy (added to the program without
/// being added to its list): a snapshot never leaves a table out unseen.
pub fn copy_tables(
    from: &Read<'_>,
    to: &Store,
    tables: &[&dyn AnyTable],
    per_commit: usize,
) -> io::Result<u64> {
    let names = known_tables(from, tables)?;
    let mut rows = 0u64;
    for t in tables {
        if names.iter().any(|n| n == t.name()) {
            rows += t.copy(from, to, per_commit)?;
        }
    }
    Ok(rows)
}

/// [`copy_tables`] in one write transaction of `to`: one commit in all. The tables named
/// in `empty` are made, empty, not copied (a backup leaves the audit out). For a copy
/// that is read back whole at once (a backup's copy of an open store): a commit per table
/// synced the new file to the disk some thirty times, about 41 s for a two-machine site
/// on the lab's disk. Not for a store of any size: the whole copy is one
/// transaction.
pub fn copy_tables_in_one(
    from: &Read<'_>,
    to: &Store,
    tables: &[&dyn AnyTable],
    empty: &[&str],
) -> io::Result<u64> {
    let names = known_tables(from, tables)?;
    to.write(|w| {
        let mut rows = 0u64;
        for t in tables {
            if !names.iter().any(|n| n == t.name()) {
                continue;
            }
            if empty.contains(&t.name()) {
                t.make_in(w)?;
            } else {
                rows += t.copy_in(from, w)?;
            }
        }
        Ok(rows)
    })
}

/// The tables `from` has, checked before anything is copied: one `tables` doesn't list
/// is an error.
fn known_tables(from: &Read<'_>, tables: &[&dyn AnyTable]) -> io::Result<Vec<String>> {
    let names = from.tables()?;
    if let Some(other) = names
        .iter()
        .find(|n| !tables.iter().any(|t| t.name() == *n))
    {
        return Err(idn_common::err::other(format!(
            "the copy doesn't know the table {other:?}: add it to the list of tables"
        )));
    }
    Ok(names)
}

/// Writes a new folder `dir/name`: `fill` writes it as `.NAME.partial-RANDOM` beside it
/// (a name of its own, so two asked for the same name at once each write their own), then
/// it is synced to the disk (every file and folder in it) and renamed, and `dir` synced
/// too. `AlreadyExists` when `dir/name` is taken, before or meanwhile (never
/// replaced); anything else that fails is an error of its own kind (`Other`, "writing
/// WHAT: …"), whatever the system said, so a folder that can't be written isn't taken for
/// a name the caller may not use. The partial folder is removed on failure.
pub fn write_new_dir<T>(
    dir: &Path,
    name: &str,
    what: &str,
    fill: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    let target = dir.join(name);
    let taken = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is there already", target.display()),
        )
    };
    if target.symlink_metadata().is_ok() {
        return Err(taken());
    }
    let writing = |e: io::Error| io::Error::other(format!("writing {what}: {e}"));
    // Nothing is removed before; `create_dir` fails rather than use one there.
    let partial = dir.join(format!(
        ".{name}.partial-{}",
        idn_open_protocol::random::token_hex(8)
    ));
    // For this user alone, whatever `dir` allows: a store's copy holds what the store
    // holds (a site's unused enrolment tokens), and the files in it are made with the
    // system's default mode (any local account could read them).
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&partial)
            .map_err(writing)?;
    }
    #[cfg(not(unix))]
    std::fs::create_dir(&partial).map_err(writing)?;
    let r = fill(&partial).map_err(writing).and_then(|out| {
        // On the disk before it is renamed: a power cut after "done" left a snapshot of
        // empty files.
        sync_tree(&partial).map_err(writing)?;
        // The other of two at once may have finished first: never replaced (a rename
        // onto its folder, not empty, would fail anyway).
        if target.symlink_metadata().is_ok() {
            return Err(taken());
        }
        std::fs::rename(&partial, &target).map_err(|e| {
            if target.symlink_metadata().is_ok() {
                taken()
            } else {
                writing(e)
            }
        })?;
        sync_dir(dir).map_err(writing)?;
        Ok(out)
    });
    if r.is_err() {
        let _ = std::fs::remove_dir_all(&partial);
    }
    r
}

/// Copies every file under `from` into `to` (which exists), folders made as found, each
/// file and folder synced to the disk, a key or another secret for this user only
/// ([`idn_open_protocol::state_table::private_file`]); links not followed (each logged as
/// left out, after `log_name` when there is one, the name of what the copy is for);
/// `skip(path)` leaves a file or a folder out (its path under `from`, with `/`). A name that isn't UTF-8 fails the copy (it can't be shown to `skip`,
/// and a copy never leaves a file out unseen). Returns the files and bytes copied.
pub fn copy_dir(
    from: &Path,
    to: &Path,
    skip: &dyn Fn(&str) -> bool,
    log_name: Option<&str>,
) -> io::Result<(u64, u64)> {
    let mut c = CopyDir {
        skip,
        must: &|_| true,
        log_name,
        files: 0,
        bytes: 0,
    };
    c.copy(from, to, "")?;
    Ok((c.files, c.bytes))
}

/// [`copy_dir`] of a folder a program works in: a file or a folder removed between its
/// listing and its copy (a recording sent on, a backup pruned) is one that is gone, not a
/// failure, unless `must(path)` says the copy is worth nothing without it.
pub fn copy_dir_in_use(
    from: &Path,
    to: &Path,
    skip: &dyn Fn(&str) -> bool,
    must: &dyn Fn(&str) -> bool,
    log_name: Option<&str>,
) -> io::Result<(u64, u64)> {
    let mut c = CopyDir {
        skip,
        must,
        log_name,
        files: 0,
        bytes: 0,
    };
    c.copy(from, to, "")?;
    Ok((c.files, c.bytes))
}

/// A folder's copy under way.
struct CopyDir<'a> {
    skip: &'a dyn Fn(&str) -> bool,
    /// Whether one that is gone meanwhile fails the copy.
    must: &'a dyn Fn(&str) -> bool,
    log_name: Option<&'a str>,
    files: u64,
    bytes: u64,
}

impl CopyDir<'_> {
    /// Whether `e`, met at `path` (`rel` under the folder), says only that it was removed
    /// meanwhile.
    fn gone(&self, e: &io::Error, path: &Path, rel: &str) -> bool {
        let missing = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
        // (Looked at again: a missing folder of the copy says the same.)
        missing(e) && !(self.must)(rel) && path.symlink_metadata().is_err_and(|e| missing(&e))
    }

    /// The folder `from` (`under` in the whole) into `to`, which exists.
    fn copy(&mut self, from: &Path, to: &Path, under: &str) -> io::Result<()> {
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let name = e.file_name();
            let Some(n) = name.to_str() else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} has a name that isn't UTF-8: rename or remove it, then copy again",
                        e.path().display()
                    ),
                ));
            };
            let rel = if under.is_empty() {
                n.to_owned()
            } else {
                format!("{under}/{n}")
            };
            if (self.skip)(&rel) {
                continue;
            }
            let path = e.path();
            match self.entry(&e, &path, &to.join(&name), &rel) {
                Err(e) if self.gone(&e, &path, &rel) => {}
                r => r?,
            }
        }
        sync_dir(to)
    }

    /// One entry of a folder, `e` at `path`, to `dest`.
    fn entry(
        &mut self,
        e: &std::fs::DirEntry,
        path: &Path,
        dest: &Path,
        rel: &str,
    ) -> io::Result<()> {
        let t = e.file_type()?;
        if t.is_dir() {
            std::fs::create_dir(dest)?;
            return self.copy(path, dest, rel);
        }
        if t.is_file() {
            self.bytes += if idn_open_protocol::state_table::private_file(rel) {
                copy_private(path, dest)?
            } else {
                std::fs::copy(path, dest)?
            };
            sync_file(dest)?;
            self.files += 1;
            return Ok(());
        }
        idn_common::log::log_as(
            self.log_name,
            &format!(
                "store: {} left out of the copy (a link, or not a file)",
                path.display()
            ),
        );
        Ok(())
    }
}

/// The file `from` copied to `to`, there for this user only from the first byte, whatever the
/// mode of `from` (a snapshot kept where files have no modes came back with its keys open to
/// others). Returns its bytes.
fn copy_private(from: &Path, to: &Path) -> io::Result<u64> {
    let mut src = std::fs::File::open(from)?;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        o.mode(0o600);
    }
    let mut dest = o.open(to)?;
    // (One there already keeps its mode when opened.)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        dest.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    io::copy(&mut src, &mut dest)
}

/// Every file and folder under `dir` (and `dir`) synced to the disk; links left alone.
fn sync_tree(dir: &Path) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let t = e.file_type()?;
        if t.is_dir() {
            sync_tree(&e.path())?;
        } else if t.is_file() {
            sync_file(&e.path())?;
        }
    }
    sync_dir(dir)
}

/// Fails when a program has the redb file at `path` open (a running program holds its
/// database open, and redb opens a file once): the error is redb's. A missing file is
/// closed.
pub fn ensure_closed(path: &Path) -> io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    ::redb::Database::open(path)
        .map(drop)
        .map_err(idn_common::err::other)
}

/// Whether the folder has nothing in it.
pub fn is_empty_dir(dir: &Path) -> io::Result<bool> {
    Ok(std::fs::read_dir(dir)?.next().is_none())
}

/// Removes everything in the folder (it stays) but what is named `keep` there.
pub fn empty_dir(dir: &Path, keep: &[&str]) -> io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        if keep.iter().any(|k| e.file_name() == *k) {
            continue;
        }
        if e.file_type()?.is_dir() {
            std::fs::remove_dir_all(e.path())?;
        } else {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    const NUMS: Table<u64, [u8]> = Table::new("nums");
    const NAMES: Table<str, u64> = Table::new("names");
    const EMPTY: Table<u32, [u8]> = Table::new("empty");

    #[test]
    fn a_store_is_copied_with_its_empty_tables_in_small_commits() {
        let d = TempDir::new("store-snap-copy");
        let a = Store::open_redb(&d.join("a.redb")).unwrap();
        a.write(|w| {
            for i in 0..2500u64 {
                w.insert(NUMS, &i, &i.to_be_bytes()[..])?;
            }
            w.insert(NAMES, "x", &7)?;
            w.create_table(EMPTY)
        })
        .unwrap();
        let b = Store::open_redb(&d.join("b.redb")).unwrap();
        let rows = a
            .read(|r| copy_tables(r, &b, &[&NUMS, &NAMES, &EMPTY], 1000))
            .unwrap();
        assert_eq!(rows, 2501);
        b.read(|r| {
            assert_eq!(r.len(NUMS)?, 2500);
            assert_eq!(r.get(NAMES, "x")?, Some(7));
            assert!(r.tables()?.iter().any(|n| n == "empty"));
            Ok(())
        })
        .unwrap();
    }

    /// The copy in one commit copies as [`copy_tables`] does (empty tables made too, rows
    /// counted); a table named to be left empty is made, none of its rows copied.
    #[test]
    fn a_copy_in_one_commit_is_the_same_copy() {
        let d = TempDir::new("store-snap-one");
        let a = Store::open_redb(&d.join("a.redb")).unwrap();
        a.write(|w| {
            for i in 0..1500u64 {
                w.insert(NUMS, &i, &i.to_be_bytes()[..])?;
            }
            w.insert(NAMES, "x", &7)?;
            w.create_table(EMPTY)
        })
        .unwrap();
        let b = Store::open_redb(&d.join("b.redb")).unwrap();
        let rows = a
            .read(|r| copy_tables_in_one(r, &b, &[&NUMS, &NAMES, &EMPTY], &["names"]))
            .unwrap();
        assert_eq!(rows, 1500);
        b.read(|r| {
            assert_eq!(r.len(NUMS)?, 1500);
            assert_eq!(r.get(NUMS, &1499)?, Some(1499u64.to_be_bytes().to_vec()));
            assert_eq!(r.len(NAMES)?, 0, "left empty");
            let made = r.tables()?;
            assert!(made.iter().any(|n| n == "names"), "{made:?}");
            assert!(made.iter().any(|n| n == "empty"), "{made:?}");
            Ok(())
        })
        .unwrap();
        // A table not listed fails it, nothing written.
        let c = Store::open_redb(&d.join("c.redb")).unwrap();
        let e = a
            .read(|r| copy_tables_in_one(r, &c, &[&NUMS], &[]))
            .unwrap_err();
        assert!(e.to_string().contains("doesn't know the table"), "{e}");
        assert_eq!(c.read(|r| r.len(NUMS)).unwrap(), 0);
    }

    /// A redb file not moved says what was found, why it was not moved, and that it is
    /// left as it is (the skip was silent).
    #[test]
    fn a_file_not_moved_is_said_plainly() {
        let line = not_moved_line(
            Path::new("/data/site.redb"),
            "the database already holds rows",
        );
        assert!(line.contains("found /data/site.redb"), "{line}");
        assert!(line.contains("not moved into Postgres"), "{line}");
        assert!(line.contains("the database already holds rows"), "{line}");
        assert!(line.ends_with("the file is left as it is"), "{line}");
        // An info line, not a warning: nothing is wrong.
        assert_eq!(idn_open_protocol::log::level_of(&line), "info");
    }

    /// A new folder is for this user alone, whatever its parent allows.
    #[cfg(unix)]
    #[test]
    fn a_new_folder_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = TempDir::new("store-snap-private");
        std::fs::create_dir_all(&*d).unwrap();
        write_new_dir(&d, "snap", "a snapshot", |p| {
            std::fs::write(p.join("f"), b"x")
        })
        .unwrap();
        let mode = std::fs::metadata(d.join("snap"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_table_not_listed_fails_the_copy() {
        let d = TempDir::new("store-snap-unlisted");
        let a = Store::open_redb(&d.join("a.redb")).unwrap();
        a.write(|w| {
            w.insert(NUMS, &1, &[1u8][..])?;
            w.insert(NAMES, "x", &1)
        })
        .unwrap();
        let b = Store::open_redb(&d.join("b.redb")).unwrap();
        let e = a.read(|r| copy_tables(r, &b, &[&NUMS], 10)).unwrap_err();
        assert!(e.to_string().contains("\"names\""));
        // Found before anything is copied: nothing written.
        let made = b.read(|r| r.tables()).unwrap();
        assert!(!made.iter().any(|n| n == "nums"), "{made:?}");
    }

    #[test]
    fn an_open_database_is_not_closed() {
        let d = TempDir::new("store-snap-closed");
        let path = d.join("x.redb");
        assert!(ensure_closed(&path).is_ok());
        let s = Store::open_redb(&path).unwrap();
        assert!(ensure_closed(&path).is_err());
        drop(s);
        assert!(ensure_closed(&path).is_ok());
    }

    #[test]
    fn a_new_folder_appears_whole_or_not_at_all() {
        let d = TempDir::new("store-snap-dir");
        let n = write_new_dir(d.path(), "snap", "the snapshot", |p| {
            std::fs::write(p.join("f"), b"x")?;
            Ok(1)
        })
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(std::fs::read(d.join("snap/f")).unwrap(), b"x");
        let e = write_new_dir(d.path(), "snap", "the snapshot", |_| Ok(())).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        let e = write_new_dir(d.path(), "bad", "the snapshot", |_| -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "no"))
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Other);
        assert!(!d.join("bad").exists());
        // Only the finished folder is left.
        let left: Vec<_> = std::fs::read_dir(d.path()).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn folders_are_copied_and_emptied() {
        let d = TempDir::new("store-snap-files");
        let from = d.join("from");
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::write(from.join("a"), b"12").unwrap();
        std::fs::write(from.join("skip.me"), b"x").unwrap();
        std::fs::write(from.join("sub/b"), b"345").unwrap();
        std::fs::write(from.join("sub/a"), b"x").unwrap();
        let to = d.join("to");
        std::fs::create_dir(&to).unwrap();
        assert!(is_empty_dir(&to).unwrap());
        let (files, bytes) =
            copy_dir(&from, &to, &|p: &str| p == "skip.me" || p == "sub/a", None).unwrap();
        assert_eq!((files, bytes), (2, 5));
        assert!(to.join("sub/b").exists() && !to.join("sub/a").exists());
        assert!(!is_empty_dir(&to).unwrap());
        empty_dir(&to, &["sub"]).unwrap();
        assert!(to.join("sub/b").exists() && !to.join("a").exists());
        empty_dir(&to, &[]).unwrap();
        assert!(is_empty_dir(&to).unwrap());
    }

    /// Keys and secrets are for this user only in the copy, whatever mode they come with.
    #[cfg(unix)]
    #[test]
    fn a_copied_key_is_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let d = TempDir::new("store-snap-keys");
        let (from, to) = (d.join("from"), d.join("to"));
        std::fs::create_dir_all(from.join("authority")).unwrap();
        std::fs::create_dir(&to).unwrap();
        for rel in ["authority/ca.key", "server.key", "users.json", "notes.txt"] {
            std::fs::write(from.join(rel), b"abc").unwrap();
            let open = std::fs::Permissions::from_mode(0o644);
            std::fs::set_permissions(from.join(rel), open).unwrap();
        }
        let copied = copy_dir(&from, &to, &|_: &str| false, None).unwrap();
        assert_eq!(copied, (4, 12));
        let mode = |rel: &str| {
            let m = std::fs::metadata(to.join(rel)).unwrap();
            m.permissions().mode() & 0o777
        };
        for rel in ["authority/ca.key", "server.key", "users.json"] {
            assert_eq!(mode(rel), 0o600, "{rel}");
            assert_eq!(std::fs::read(to.join(rel)).unwrap(), b"abc");
        }
        assert_eq!(mode("notes.txt"), 0o644);
    }

    /// A file or a folder that goes while a folder in use is copied is left out, unless the
    /// copy is worth nothing without it; one of a folder at rest fails the copy.
    #[test]
    fn a_file_gone_meanwhile_is_left_out_of_a_folder_in_use() {
        let d = TempDir::new("store-snap-gone");
        let from = d.join("from");
        // (Removed as it is looked at: after its listing, before its copy.)
        let going = |rel: &str| {
            let p = from.join(rel);
            if rel == "goes" {
                std::fs::remove_file(p).unwrap();
            } else if rel == "sub" {
                std::fs::remove_dir_all(p).unwrap();
            }
            false
        };
        let copy = |to: &str, must: Option<&dyn Fn(&str) -> bool>| {
            std::fs::create_dir_all(from.join("sub")).unwrap();
            for f in ["stays", "goes", "sub/c"] {
                std::fs::write(from.join(f), b"12").unwrap();
            }
            let to = d.join(to);
            std::fs::create_dir(&to).unwrap();
            match must {
                Some(must) => copy_dir_in_use(&from, &to, &going, must, None),
                None => copy_dir(&from, &to, &going, None),
            }
        };
        assert_eq!(copy("a", Some(&|_| false)).unwrap(), (1, 2));
        assert_eq!(std::fs::read(d.join("a/stays")).unwrap(), b"12");
        assert!(!d.join("a/goes").exists());
        let e = copy("b", Some(&|rel| rel == "goes")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let e = copy("c", None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    /// A name that isn't UTF-8 fails the copy, rather than being left out unseen.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_cant_be_copied_fails_the_copy() {
        use std::os::unix::ffi::OsStrExt as _;
        let d = TempDir::new("store-snap-name");
        let from = d.join("from");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("a"), b"12").unwrap();
        let odd = std::ffi::OsStr::from_bytes(b"odd\xff");
        std::fs::write(from.join(odd), b"x").unwrap();
        let to = d.join("to");
        std::fs::create_dir(&to).unwrap();
        let e = copy_dir(&from, &to, &|_: &str| false, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("isn't UTF-8"), "{e}");
    }
}
