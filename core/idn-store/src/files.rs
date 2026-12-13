//! A program's state folder's files kept in Postgres as well (the `files` table), so a
//! backup of the application's database holds every piece of the program's state. For
//! the Site Manager: the site CA's folder (`authority/`: keys, the device list, the
//! denied list, the CRL number, reports and logs from machines), `settings.json`,
//! `users.json`, the site password's hash (`panel-password`), `updates.json`, kept
//! releases, Voice's folder's files.
//!
//! Libraries write some of these files themselves, so they are found by looking: each sync
//! compares the folder with what was sent last (size and time, then a SHA-256 when either
//! changed) and sends what changed, removing what was removed. The caller syncs after
//! anything it knows wrote files and every little while for the rest
//! ([`super::Store::files_sync_every`]).
//!
//! Databases (`*.redb`) are not files here: a copy of one taken while it is open isn't one
//! moment. A program's databases are stores of their own (on Postgres, schemas beside
//! this one, [`super::Backend::sibling`]).

use super::pg::Pg;
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A file larger than this stays in the folder only (logged): a row is read whole. Such a
/// file is never removed or written over from the database, and a copy of it from when it
/// was smaller is taken out of the database. [`Store::set_files_cap`](crate::Store::set_files_cap)
/// puts another figure in its place.
pub(crate) const MAX_FILE: u64 = 256 << 20;

/// The largest file this store holds a copy of. Read once at the start of a pass, so a
/// cap changed while one runs can't have the same file over it and under it.
fn cap(p: &Pg) -> u64 {
    p.files_cap.load(std::sync::atomic::Ordering::Relaxed)
}

/// A size as the log says it: whole megabytes where there are any, else bytes.
fn size_text(bytes: u64) -> String {
    match bytes >> 20 {
        0 => format!("{bytes} bytes"),
        mb => format!("{mb} MB"),
    }
}

/// A file as last sent or written.
pub(crate) struct FileSeen {
    len: u64,
    modified: Option<SystemTime>,
    sha: Vec<u8>,
}

/// Names never kept: databases (and those moved into Postgres, `*.redb.moved`), files
/// being written (the `tempfile` crate's `.tmpXXXXXX` too), files set aside, the
/// operator's start settings (`settings.env`, which a container is given: not the
/// program's to restore), a staged restore (`restore-pending*`).
fn skipped(name: &str) -> bool {
    name.ends_with(".redb")
        || name.ends_with(".redb.moved")
        || name.ends_with(".tmp")
        || name.starts_with(".tmp")
        || name.ends_with(".part")
        || name.contains(".bad-")
        || name.starts_with(".partial")
        || name == "settings.env"
        // A site backup staged for the next start (and one set aside after a failed
        // restore): the folder's own, never the database's to put back.
        || name == "restore-pending"
        || name.starts_with("restore-pending.")
}

/// The folder's top-level folder of large files over the link, never kept here.
const LINK_FILES: &str = "files";

/// A path from the database that may be written under the folder: relative, `/`
/// separated, no `.` or `..`, nothing a file system reads differently, nothing skipped.
fn rel_ok(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && rel.split('/').next() != Some(LINK_FILES)
        && rel.split('/').all(|c| {
            !c.is_empty()
                && c != "."
                && c != ".."
                && !c.contains(['\\', ':', '\0'])
                && !skipped(c)
        })
}

/// The folder's files kept here, by their `/`-separated path under it. The folder itself
/// missing (moved aside, its volume gone) is an error, not an empty folder: a sync would
/// take every file out of the database (bug run 2026-12).
fn walk(dir: &Path) -> io::Result<HashMap<String, (PathBuf, std::fs::Metadata)>> {
    let mut out = HashMap::new();
    let mut stack = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, prefix)) = stack.pop() {
        let rd = match std::fs::read_dir(&d) {
            Ok(rd) => rd,
            // A folder inside it gone since it was listed: the next sync sees it gone.
            Err(e) if e.kind() == io::ErrorKind::NotFound && !prefix.is_empty() => continue,
            Err(e) => return Err(e),
        };
        for e in rd {
            let e = e?;
            let name = e.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            // The large files machines and applications send over the link
            // (idn-link.md §L.9.2): on disk only, never rows.
            if skipped(name) || (prefix.is_empty() && name == LINK_FILES) {
                continue;
            }
            let rel = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            // Links aren't followed: what they point at isn't the folder's. A file gone
            // since the folder was listed is left out (the next sync sees it gone).
            let t = match e.file_type() {
                Ok(t) => t,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if t.is_dir() {
                stack.push((e.path(), rel));
            } else if t.is_file() {
                let m = match e.metadata() {
                    Ok(m) => m,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e),
                };
                out.insert(rel, (e.path(), m));
            }
        }
    }
    Ok(out)
}

fn sha256(data: &[u8]) -> Vec<u8> {
    ring::digest::digest(&ring::digest::SHA256, data)
        .as_ref()
        .to_vec()
}

#[cfg(unix)]
fn mode_of(m: &std::fs::Metadata) -> i32 {
    use std::os::unix::fs::PermissionsExt as _;
    (m.permissions().mode() & 0o7777) as i32
}

#[cfg(not(unix))]
fn mode_of(_: &std::fs::Metadata) -> i32 {
    0o644
}

/// A file modified less than this before it was read may be written again within the same
/// file-time tick at the same size: its time isn't trusted, and the next sync reads it
/// again (bug run 2026-12: such a second write never reached the database).
const RACY: Duration = Duration::from_secs(2);

fn seen_of(m: &std::fs::Metadata, sha: Vec<u8>) -> FileSeen {
    FileSeen {
        len: m.len(),
        // (A time in the future is not trusted either.)
        modified: m
            .modified()
            .ok()
            .filter(|t| t.elapsed().is_ok_and(|age| age >= RACY)),
        sha,
    }
}

/// The database's files: path → SHA-256.
fn listed(p: &Pg) -> io::Result<HashMap<String, Vec<u8>>> {
    p.on_writer(|c| {
        c.query("SELECT path, sha256 FROM files", &[])?
            .iter()
            .map(|r| Ok((r.try_get(0)?, r.try_get(1)?)))
            .collect()
    })
}

fn meta_has(p: &Pg, key: &'static str) -> io::Result<bool> {
    p.on_writer(move |c| {
        Ok(c.query_opt("SELECT 1 FROM meta WHERE key = $1", &[&key])?
            .is_some())
    })
}

/// The database's file at `rel`, its data and mode.
fn fetch(p: &Pg, rel: &str) -> io::Result<Option<(Vec<u8>, i32)>> {
    let rel = rel.to_owned();
    p.on_writer(move |c| {
        c.query_opt("SELECT data, mode FROM files WHERE path = $1", &[&rel])?
            .map(|r| Ok::<_, postgres::Error>((r.try_get::<_, Vec<u8>>(0)?, r.try_get::<_, i32>(1)?)))
            .transpose()
    })
}

/// At the start (see [`super::Store::files_start`]). When the application marked a
/// restore, the folder takes the database's files and loses those the backup didn't have
/// (files over the cap excepted: never in the database, they stay as they are).
/// Otherwise the folder is as new as the database or newer (the program writes the folder
/// first): only the files it lacks are written from the database (a new container's empty
/// volume), none written over or removed, and then what changed is sent. The first start
/// on a database sends everything.
pub(super) fn start(p: &Pg, dir: &Path) -> io::Result<u64> {
    std::fs::create_dir_all(dir)?;
    if !meta_has(p, "files_seeded")? {
        let n = sync(p, dir)?;
        p.on_writer(|c| {
            c.execute(
                "INSERT INTO meta (key, value) VALUES ('files_seeded', '1') \
                 ON CONFLICT (key) DO NOTHING",
                &[],
            )
            .map(drop)
        })?;
        idn_common::log::log(&format!(
            "store: the state folder's files sent to Postgres ({n})"
        ));
        return Ok(n);
    }
    let restored = meta_has(p, "restored")?;
    let db = listed(p)?;
    let local = walk(dir)?;
    if !restored {
        let mut n = 0u64;
        for rel in db.keys() {
            if !rel_ok(rel) || local.contains_key(rel) || dir.join(rel).exists() {
                continue;
            }
            let Some((data, mode)) = fetch(p, rel)? else {
                continue;
            };
            put(&dir.join(rel), &data, mode)?;
            n += 1;
        }
        if n > 0 {
            idn_common::log::log(&format!(
                "store: {n} files missing from the state folder written from Postgres"
            ));
        }
        return Ok(n + sync(p, dir)?);
    }
    let cap = cap(p);
    let mut seen = p.files_seen.lock_ok();
    seen.clear();
    let mut n = 0u64;
    for (rel, sha) in &db {
        if !rel_ok(rel) {
            idn_common::log::log(&format!(
                "store: files: {rel:?} in the database isn't a path in the state folder; left out"
            ));
            continue;
        }
        let path = dir.join(rel);
        if let Some((_, m)) = local.get(rel) {
            // Grown past the cap since the database's copy: the folder's stays.
            if m.len() > cap {
                continue;
            }
            if let Ok(data) = std::fs::read(&path)
                && &sha256(&data) == sha
            {
                seen.insert(rel.clone(), seen_of(m, sha.clone()));
                continue;
            }
        }
        let Some((data, mode)) = fetch(p, rel)? else {
            continue;
        };
        put(&path, &data, mode)?;
        let m = std::fs::metadata(&path)?;
        seen.insert(rel.clone(), seen_of(&m, sha256(&data)));
        n += 1;
    }
    for (rel, (path, m)) in &local {
        if db.contains_key(rel) || m.len() > cap {
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
        idn_common::log::log(&format!(
            "store: files: {rel} removed (not in the restored database)"
        ));
        n += 1;
    }
    idn_common::log::log(&format!(
        "store: {n} files of the state folder written from Postgres (restored)"
    ));
    Ok(n)
}

/// A file from the database written whole, with its mode; a private one (no access for
/// group or others) private from its first byte, in a private folder.
fn put(path: &Path, data: &[u8], mode: i32) -> io::Result<()> {
    let private = mode & 0o077 == 0;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        if private {
            idn_common::fsutil::private_dir(parent)?;
        }
    }
    if private {
        idn_common::fsutil::write_private(path, data)?;
    } else {
        idn_common::fsutil::write(path, data)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode((mode & 0o7777) as u32))?;
    }
    Ok(())
}

/// Sends what changed in the folder since the last sync, removes what was removed (see
/// [`super::Store::files_sync`]).
pub(super) fn sync(p: &Pg, dir: &Path) -> io::Result<u64> {
    // One sync at a time: the list of what was sent is held throughout.
    let cap = cap(p);
    let mut seen = p.files_seen.lock_ok();
    let db = listed(p)?;
    let local = walk(dir)?;
    let mut n = 0u64;
    for (rel, (path, m)) in &local {
        if m.len() > cap {
            // Said when the file first goes over, not merely the first time it is seen:
            // one that grew past the cap is the case that matters, and it was already
            // in `seen` from when it was small. An empty sha marks it as over.
            if seen.get(rel).is_none_or(|s| !s.sha.is_empty()) {
                idn_common::log::log(&format!(
                    "store: files: {rel} is over {}; kept in the state folder only",
                    size_text(cap)
                ));
            }
            seen.insert(rel.clone(), seen_of(m, Vec::new()));
            // A copy from when it was smaller would be written back over it.
            if db.contains_key(rel) {
                let rel2 = rel.clone();
                p.on_writer(move |c| {
                    c.execute("DELETE FROM files WHERE path = $1", &[&rel2])
                        .map(drop)
                })?;
                n += 1;
            }
            continue;
        }
        let unchanged = seen.get(rel).is_some_and(|s| {
            s.len == m.len() && s.modified.is_some() && s.modified == m.modified().ok()
        });
        if unchanged && seen.get(rel).map(|s| &s.sha) == db.get(rel) {
            continue;
        }
        // Gone or being replaced since the folder was listed: the next sync has it.
        let Ok(data) = std::fs::read(path) else {
            continue;
        };
        let sha = sha256(&data);
        if db.get(rel) != Some(&sha) {
            let (rel2, sha2, mode) = (rel.clone(), sha.clone(), mode_of(m));
            let now = idn_common::epoch::millis() as i64;
            p.on_writer(move |c| {
                c.execute(
                    "INSERT INTO files (path, data, sha256, mode, updated_ms) \
                     VALUES ($1, $2, $3, $4, $5) \
                     ON CONFLICT (path) DO UPDATE SET data = EXCLUDED.data, \
                     sha256 = EXCLUDED.sha256, mode = EXCLUDED.mode, \
                     updated_ms = EXCLUDED.updated_ms",
                    &[&rel2, &data, &sha2, &mode, &now],
                )
                .map(drop)
            })?;
            n += 1;
        }
        seen.insert(rel.clone(), seen_of(m, sha));
    }
    for rel in db.keys() {
        if !local.contains_key(rel) {
            let rel2 = rel.clone();
            p.on_writer(move |c| {
                c.execute("DELETE FROM files WHERE path = $1", &[&rel2])
                    .map(drop)
            })?;
            seen.remove(rel);
            n += 1;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_from_the_database_stay_in_the_folder() {
        assert!(rel_ok("authority/ca.key"));
        assert!(rel_ok("settings.json"));
        assert!(!rel_ok("../etc/passwd"));
        assert!(!rel_ok("/etc/passwd"));
        assert!(!rel_ok("a//b"));
        assert!(!rel_ok("a/./b"));
        assert!(!rel_ok("c:\\x"));
        assert!(!rel_ok("site.redb"));
        assert!(!rel_ok(""));
    }

    #[test]
    fn databases_and_files_being_written_are_left_out() {
        assert!(skipped("site.redb"));
        assert!(skipped("voice.redb"));
        assert!(skipped("settings.json.1.tmp"));
        assert!(skipped(".tmpAbC123"));
        assert!(skipped("site.redb.moved"));
        assert!(skipped("settings.json.bad-1-2-3"));
        assert!(!skipped("ca.key"));
        assert!(!skipped("devices.tsv"));
        // A staged restore and one set aside: the folder's own.
        assert!(skipped("restore-pending"));
        assert!(skipped("restore-pending.not-used-1"));
        assert!(!skipped("restore-pendings"));
    }

    #[test]
    fn the_walk_lists_files_by_slash_paths() {
        let d = idn_common::testing::TempDir::new("kv-files-walk");
        std::fs::create_dir_all(d.join("authority/reports")).unwrap();
        std::fs::write(d.join("authority/ca.key"), b"k").unwrap();
        std::fs::write(d.join("authority/reports/x.txt"), b"r").unwrap();
        std::fs::write(d.join("site.redb"), b"db").unwrap();
        std::fs::write(d.join("settings.json"), b"{}").unwrap();
        let mut names: Vec<String> = walk(d.path()).unwrap().into_keys().collect();
        names.sort();
        assert_eq!(
            names,
            ["authority/ca.key", "authority/reports/x.txt", "settings.json"]
        );
    }

    /// A state folder that is gone is not an empty one: a sync then removed every file
    /// from the database (bug run 2026-12).
    #[test]
    fn a_missing_folder_is_not_an_empty_one() {
        let d = idn_common::testing::TempDir::new("kv-files-gone");
        std::fs::create_dir_all(d.path()).unwrap();
        let e = walk(&d.join("moved-aside")).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(walk(d.path()).unwrap().is_empty(), "an empty one is");
    }

    /// A file written just now isn't taken as unchanged by its size and time at the next
    /// sync: a second write in the same file-time tick has both the same (bug run 2026-12).
    #[test]
    fn a_file_just_written_is_read_again_at_the_next_sync() {
        let d = idn_common::testing::TempDir::new("kv-files-racy");
        std::fs::create_dir_all(d.path()).unwrap();
        let path = d.join("counter");
        std::fs::write(&path, b"41").unwrap();
        let seen = seen_of(&std::fs::metadata(&path).unwrap(), sha256(b"41"));
        assert!(seen.modified.is_none(), "its time not trusted yet");
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        drop(f);
        let seen = seen_of(&std::fs::metadata(&path).unwrap(), sha256(b"41"));
        assert!(seen.modified.is_some(), "an older file's time is");
    }
}
