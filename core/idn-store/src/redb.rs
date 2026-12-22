//! The store over redb: a program's redb file as it has always kept it. Each table is
//! opened with redb's own types for it ([`Codec::Redb`]), so a file written before the
//! store existed opens unchanged, and one written through the store opens in an older
//! build of the program.
//!
//! A table is opened for each operation and closed after it: redb refuses a table opened
//! twice in one write transaction, and nothing returned here borrows one, so a caller may
//! change a table while it walks it.

use super::{Codec, KeyCodec, Row, Table};
use ::redb::{
    ReadOnlyTable, ReadTransaction, ReadableTable, ReadableTableMetadata as _, TableDefinition,
    TableError, TableHandle as _, WriteTransaction,
};
use std::borrow::Borrow;
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{PoisonError, RwLock, TryLockError};

pub(super) fn db_err(e: impl std::fmt::Display) -> io::Error {
    idn_common::err::other(format!("database: {e}"))
}

/// What redb answers to everything once a read or a write of its file failed (a full
/// disk, a disk gone for a moment): the file must be closed and opened again.
const NEEDS_REOPEN: &str = "Previous I/O error";

/// A redb file, opened again by itself after a disk error: redb takes nothing more on a
/// database whose file failed once, so the first read or write after such an answer
/// closes it and opens it again (what was committed before is all there; redb repairs
/// the file as at a start after a crash). While the disk still fails, that opening
/// fails too and is tried at each next read or write.
pub(super) struct File {
    path: PathBuf,
    /// `None`: closed after a disk error, not opened again yet.
    db: RwLock<Option<::redb::Database>>,
    /// The database answered [`NEEDS_REOPEN`]: to be opened again before the next use.
    failed: AtomicBool,
}

impl File {
    /// Opens the file, making it if missing.
    pub(super) fn open(path: &Path) -> io::Result<File> {
        let db = ::redb::Database::create(path).map_err(db_err)?;
        Ok(File {
            path: path.to_owned(),
            db: RwLock::new(Some(db)),
            failed: AtomicBool::new(false),
        })
    }

    /// Runs `f` on the database, opened again first if its file failed before.
    pub(super) fn with<T>(
        &self,
        f: impl FnOnce(&::redb::Database) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.failed.load(Ordering::Acquire) {
            self.reopen()?;
        }
        let out = {
            let db = self.db.read().unwrap_or_else(PoisonError::into_inner);
            match db.as_ref() {
                Some(db) => f(db),
                None => return Err(self.closed("it is not open again yet")),
            }
        };
        if let Err(e) = &out
            && e.to_string().contains(NEEDS_REOPEN)
        {
            self.failed.store(true, Ordering::Release);
        }
        out
    }

    fn closed(&self, why: impl std::fmt::Display) -> io::Error {
        db_err(format!(
            "{} was closed after a disk error: {why}",
            self.path.display()
        ))
    }

    /// Closes the database and opens it again. Never waits for the reads and writes
    /// going on (one of them may be this thread's own): while there are any, it is an
    /// error and tried at the next use.
    fn reopen(&self) -> io::Result<()> {
        let mut db = match self.db.try_write() {
            Ok(db) => db,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
            Err(TryLockError::WouldBlock) => {
                return Err(self.closed("it is still in use, opened again once it isn't"));
            }
        };
        // (Another thread did it meanwhile.)
        if db.is_some() && !self.failed.load(Ordering::Acquire) {
            return Ok(());
        }
        // Closed first: the file's lock is let go of.
        *db = None;
        match ::redb::Database::create(&self.path) {
            Ok(new) => {
                *db = Some(new);
                self.failed.store(false, Ordering::Release);
                idn_common::log::log(&format!(
                    "store: {} opened again after a disk error",
                    self.path.display()
                ));
                Ok(())
            }
            Err(e) => Err(self.closed(format!("opening it again failed ({e})"))),
        }
    }
}

fn def<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    t: Table<K, V>,
) -> TableDefinition<'static, K::Redb, V::Redb> {
    TableDefinition::new(t.name())
}

/// A table in a read transaction; `None`: never made (read as empty, as a new table is).
fn open_r<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    r: &ReadTransaction,
    t: Table<K, V>,
) -> io::Result<Option<ReadOnlyTable<K::Redb, V::Redb>>> {
    match r.open_table(def(t)) {
        Ok(tb) => Ok(Some(tb)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(db_err(e)),
    }
}

/// A table in a write transaction, made if missing.
fn open_w<'t, K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &'t WriteTransaction,
    t: Table<K, V>,
) -> io::Result<::redb::Table<'t, K::Redb, V::Redb>> {
    w.open_table(def(t)).map_err(db_err)
}

/// The tables a write transaction has been seen to hold, so a table's reads in it list the
/// file's tables once, not at every read. Only grows: the store removes
/// no table.
pub(super) type Made = std::sync::Mutex<std::collections::HashSet<&'static str>>;

/// A table in a write transaction for a read; `None`: never made (read as empty, and not
/// made by the read, as on Postgres).
fn open_w_existing<'t, K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &'t WriteTransaction,
    made: &Made,
    t: Table<K, V>,
) -> io::Result<Option<::redb::Table<'t, K::Redb, V::Redb>>> {
    use idn_common::sync::LockOk as _;
    if !made.lock_ok().contains(t.name()) {
        let listed = w
            .list_tables()
            .map_err(db_err)?
            .any(|h| h.name() == t.name());
        if !listed {
            return Ok(None);
        }
        made.lock_ok().insert(t.name());
    }
    open_w(w, t).map(Some)
}

fn get_in<K, V, T>(tb: &T, k: &K) -> io::Result<Option<V::Owned>>
where
    K: KeyCodec + ?Sized,
    V: Codec + ?Sized,
    T: ReadableTable<K::Redb, V::Redb>,
{
    Ok(tb
        .get(K::to_redb(k))
        .map_err(db_err)?
        .map(|g| V::from_redb(g.value())))
}

fn page_in<K, V, T>(
    tb: &T,
    lo: Bound<&K>,
    hi: Bound<&K>,
    rev: bool,
    limit: usize,
) -> io::Result<Vec<Row<K, V>>>
where
    K: KeyCodec + ?Sized,
    V: Codec + ?Sized,
    T: ReadableTable<K::Redb, V::Redb>,
{
    let lo = lo.map(|k| K::to_redb(k));
    let hi = hi.map(|k| K::to_redb(k));
    let range = tb.range((lo, hi)).map_err(db_err)?;
    let mut out = Vec::new();
    if rev {
        for e in range.rev() {
            let (k, v) = e.map_err(db_err)?;
            out.push((K::from_redb(k.value()), V::from_redb(v.value())));
            if out.len() >= limit {
                break;
            }
        }
    } else {
        for e in range {
            let (k, v) = e.map_err(db_err)?;
            out.push((K::from_redb(k.value()), V::from_redb(v.value())));
            if out.len() >= limit {
                break;
            }
        }
    }
    Ok(out)
}

pub(super) fn get_r<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    r: &ReadTransaction,
    t: Table<K, V>,
    k: &K,
) -> io::Result<Option<V::Owned>> {
    match open_r(r, t)? {
        Some(tb) => get_in::<K, V, _>(&tb, k),
        None => Ok(None),
    }
}

pub(super) fn get_w<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    made: &Made,
    t: Table<K, V>,
    k: &K,
) -> io::Result<Option<V::Owned>> {
    match open_w_existing(w, made, t)? {
        Some(tb) => get_in::<K, V, _>(&tb, k),
        None => Ok(None),
    }
}

pub(super) fn page_r<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    r: &ReadTransaction,
    t: Table<K, V>,
    lo: Bound<&K>,
    hi: Bound<&K>,
    rev: bool,
    limit: usize,
) -> io::Result<Vec<Row<K, V>>> {
    match open_r(r, t)? {
        Some(tb) => page_in::<K, V, _>(&tb, lo, hi, rev, limit),
        None => Ok(Vec::new()),
    }
}

pub(super) fn page_w<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    made: &Made,
    t: Table<K, V>,
    lo: Bound<&K>,
    hi: Bound<&K>,
    rev: bool,
    limit: usize,
) -> io::Result<Vec<Row<K, V>>> {
    match open_w_existing(w, made, t)? {
        Some(tb) => page_in::<K, V, _>(&tb, lo, hi, rev, limit),
        None => Ok(Vec::new()),
    }
}

pub(super) fn len_r<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    r: &ReadTransaction,
    t: Table<K, V>,
) -> io::Result<u64> {
    match open_r(r, t)? {
        Some(tb) => tb.len().map_err(db_err),
        None => Ok(0),
    }
}

pub(super) fn len_w<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    made: &Made,
    t: Table<K, V>,
) -> io::Result<u64> {
    match open_w_existing(w, made, t)? {
        Some(tb) => tb.len().map_err(db_err),
        None => Ok(0),
    }
}

pub(super) fn tables_r(r: &ReadTransaction) -> io::Result<Vec<String>> {
    Ok(r.list_tables()
        .map_err(db_err)?
        .map(|h| h.name().to_owned())
        .collect())
}

pub(super) fn tables_w(w: &WriteTransaction) -> io::Result<Vec<String>> {
    Ok(w.list_tables()
        .map_err(db_err)?
        .map(|h| h.name().to_owned())
        .collect())
}

pub(super) fn create_table<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    t: Table<K, V>,
) -> io::Result<()> {
    open_w(w, t).map(drop)
}

pub(super) fn insert<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    t: Table<K, V>,
    k: &K,
    v: &V,
) -> io::Result<()> {
    let mut tb = open_w(w, t)?;
    tb.insert(K::to_redb(k), V::to_redb(v)).map_err(db_err)?;
    Ok(())
}

pub(super) fn remove<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    t: Table<K, V>,
    k: &K,
) -> io::Result<Option<V::Owned>> {
    let mut tb = open_w(w, t)?;
    let old = tb
        .remove(K::to_redb(k))
        .map_err(db_err)?
        .map(|g| V::from_redb(g.value()));
    Ok(old)
}

pub(super) fn pop<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    t: Table<K, V>,
    last: bool,
) -> io::Result<Option<Row<K, V>>> {
    let mut tb = open_w(w, t)?;
    let row = if last {
        tb.pop_last()
            .map_err(db_err)?
            .map(|(k, v)| (K::from_redb(k.value()), V::from_redb(v.value())))
    } else {
        tb.pop_first()
            .map_err(db_err)?
            .map(|(k, v)| (K::from_redb(k.value()), V::from_redb(v.value())))
    };
    Ok(row)
}

pub(super) fn remove_keys<K: KeyCodec + ?Sized, V: Codec + ?Sized>(
    w: &WriteTransaction,
    t: Table<K, V>,
    keys: &[K::Owned],
) -> io::Result<u64> {
    let mut tb = open_w(w, t)?;
    let mut n = 0u64;
    for k in keys {
        let k: &K = k.borrow();
        if tb.remove(K::to_redb(k)).map_err(db_err)?.is_some() {
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    const T: TableDefinition<'static, u32, u32> = TableDefinition::new("t");

    fn put(f: &File, k: u32) -> io::Result<()> {
        f.with(|db| {
            let w = db.begin_write().map_err(db_err)?;
            w.open_table(T)
                .map_err(db_err)?
                .insert(k, k)
                .map_err(db_err)?;
            w.commit().map_err(db_err)
        })
    }

    fn len(f: &File) -> io::Result<u64> {
        f.with(|db| {
            use ::redb::ReadableDatabase as _;
            let r = db.begin_read().map_err(db_err)?;
            r.open_table(T).map_err(db_err)?.len().map_err(db_err)
        })
    }

    #[test]
    fn the_answer_after_a_disk_error_is_known() {
        assert!(
            ::redb::StorageError::PreviousIo
                .to_string()
                .contains(NEEDS_REOPEN)
        );
    }

    #[test]
    fn a_file_that_failed_is_opened_again_at_the_next_use() {
        let d = TempDir::new("kv-reopen");
        let f = File::open(&d.join("a.redb")).unwrap();
        put(&f, 1).unwrap();
        // The database's answer after its file failed: this use fails, the next one
        // works on the file opened again, with what was committed before.
        let e = f
            .with(|_| Err::<(), _>(db_err(::redb::StorageError::PreviousIo)))
            .unwrap_err();
        assert!(e.to_string().contains(NEEDS_REOPEN), "{e}");
        put(&f, 2).unwrap();
        assert_eq!(len(&f).unwrap(), 2);
        assert!(!f.failed.load(Ordering::Acquire));
        // Any other error leaves it open as it is.
        let _ = f.with(|_| Err::<(), _>(db_err("no")));
        assert!(!f.failed.load(Ordering::Acquire));
    }

    #[test]
    fn a_file_in_use_is_opened_again_once_it_is_not() {
        let d = TempDir::new("kv-reopen-used");
        let f = File::open(&d.join("a.redb")).unwrap();
        put(&f, 1).unwrap();
        // Asked inside a use of this thread's own: refused, never waited for.
        f.with(|_| {
            f.failed.store(true, Ordering::Release);
            let e = len(&f).unwrap_err();
            assert!(e.to_string().contains("still in use"), "{e}");
            Ok(())
        })
        .unwrap();
        assert_eq!(len(&f).unwrap(), 1);
    }
}
