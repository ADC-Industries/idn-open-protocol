//! A program's state folder's files kept in Postgres as well (the `files` table), so a
//! backup of the application's database holds every piece of the program's state. For
//! the Site Manager: the site CA's folder (`authority/`: keys, the device list, the
//! denied list, the CRL number, reports and logs from machines), `settings.json`,
//! `users.json`, the site password's hash (`panel-password`), `updates.json`, kept
//! releases, Voice's folder's files.
//!
//! Libraries write some of these files themselves, so they are found by looking: each sync
//! compares the folder with what was sent last (size and time, then a SHA-256 when either
//! changed) and sends what changed, its mode too, removing what was removed; a file it can't
//! read is said ([`super::Store::files_unread`]). The caller syncs after
//! anything it knows wrote files, every little while for the rest
//! ([`super::Store::files_sync_every`]) and a last time as it stops
//! ([`super::Store::files_sync_last`]). A file caught while it is being written is sent as it
//! is then, and again at the next sync: the size and time kept are those from before it was
//! read, so what was written since shows.
//!
//! A sync is refused when the folder has no files left at all or, unless only a few are
//! kept here, lost all or a large share of those at once ([`held_back`]): a volume that
//! isn't mounted leaves an empty folder in its place, and the database's copy is then the
//! only one.
//!
//! Databases (`*.redb`) are not files here: a copy of one taken while it is open isn't one
//! moment. A program's databases are stores of their own (on Postgres, schemas beside
//! this one, [`super::Backend::sibling`]).

use super::pg::Pg;
use idn_common::sync::LockOk as _;
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime};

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

/// The share (percent) of the files kept that may be gone from the folder at once before a
/// sync is refused. [`Store::set_files_hold_back`](crate::Store::set_files_hold_back) puts
/// another in its place.
pub(crate) const HOLD_BACK_PERCENT: u32 = 50;

/// With fewer files kept than this the share of files gone doesn't count: with a handful
/// kept, a few removed at once are soon "most of them". A folder with none of the kept
/// files is held back at any number: a state folder's own files aren't all replaced at
/// once, and one stray file written into an empty mount point must not let the sync
/// through.
const HOLD_BACK_MIN_FILES: u64 = 10;

/// Whether a sync must leave the database as it is: the error saying so when `local` (the
/// folder `dir`'s files) has none of the files the database keeps (`db`), or, with
/// [`HOLD_BACK_MIN_FILES`] or more kept, lost more than `percent` in a hundred of them;
/// `percent` 0: only when the folder has no files at all. Rows never kept
/// now (under a folder in `skip`, a name left out) don't count.
fn held_back<D, L>(
    dir: &Path,
    db: &HashMap<String, D>,
    local: &HashMap<String, L>,
    skip: &[String],
    percent: u32,
) -> io::Result<()> {
    let (mut known, mut gone) = (0u64, 0u64);
    for rel in db.keys().filter(|rel| rel_ok(rel, skip)) {
        known += 1;
        gone += u64::from(!local.contains_key(rel));
    }
    let held = if percent == 0 {
        known > 0 && local.is_empty()
    } else {
        known > 0
            && (gone == known
                || (known >= HOLD_BACK_MIN_FILES && gone * 100 > known * u64::from(percent)))
    };
    if !held {
        return Ok(());
    }
    Err(idn_common::err::other(format!(
        "{gone} of the {known} files the database keeps are gone from {}: nothing was sent or \
         removed (is its volume mounted? A start writes the missing ones back from the \
         database)",
        dir.display()
    )))
}

/// A size as the log says it: whole megabytes where there are any, else bytes.
fn size_text(bytes: u64) -> String {
    match bytes >> 20 {
        0 => format!("{bytes} bytes"),
        mb => format!("{mb} MB"),
    }
}

/// In the state folder, how many syncs that changed something it has seen; the database
/// keeps the same number (`meta`, [`NUMBER_META`]). The folder's is raised first, so a
/// folder whose number is the lower one is an older copy of it (a volume's old copy put
/// back, another volume used before). In no copy of the folder, by its name.
const NUMBER_FILE: &str = "store-files-number.tmp";
const NUMBER_META: &str = "files_number";
/// The folder an older folder's own files are set aside in, before the time. In no copy.
const OLD_FILES: &str = "old-files.bad-";

/// The number `dir` keeps; `None`: none (or nothing readable as one). One that can't be read
/// now is an error: which of the two is newer isn't guessed.
fn number_of(dir: &Path) -> io::Result<Option<u64>> {
    let path = dir.join(NUMBER_FILE);
    match std::fs::read(&path) {
        Ok(b) => Ok(String::from_utf8(b)
            .ok()
            .and_then(|t| t.trim().parse().ok())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// The number the database keeps.
fn number_kept(p: &Pg) -> io::Result<Option<u64>> {
    Ok(p.meta_get(NUMBER_META)?.and_then(|t| t.parse().ok()))
}

/// Whether the folder with number `here` is older than the database with `kept`. A folder
/// with none is a new volume, or one from before the numbers: not known to be.
fn is_older(here: Option<u64>, kept: Option<u64>) -> bool {
    matches!((here, kept), (Some(h), Some(k)) if h < k)
}

/// Raises both numbers after a sync that changed something: the folder's first, so one cut
/// off between the two never makes this folder look old.
fn raise_number(p: &Pg, dir: &Path) -> io::Result<()> {
    let next = number_of(dir)?.max(number_kept(p)?).unwrap_or(0) + 1;
    idn_common::fsutil::write(dir.join(NUMBER_FILE), next.to_string())?;
    p.meta_set(NUMBER_META, &next.to_string())
}

/// The folder is as the database is now: its number is the database's, when it had a lower
/// one or none.
fn take_number(p: &Pg, dir: &Path) -> io::Result<()> {
    let kept = number_kept(p)?;
    if kept > number_of(dir)?
        && let Some(n) = kept
    {
        idn_common::fsutil::write(dir.join(NUMBER_FILE), n.to_string())?;
    }
    Ok(())
}

/// Moves `rel` out of the state folder into its folder `aside`.
fn set_aside(dir: &Path, aside: &str, rel: &str) -> io::Result<()> {
    let to = dir.join(aside).join(rel);
    if let Some(parent) = to.parent() {
        // (It may hold keys.)
        idn_common::fsutil::private_dir(&dir.join(aside))?;
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::rename(dir.join(rel), &to) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// The first bytes of a file's data sealed under a key.
const SEALED: &[u8; 8] = b"IDNSEAL1";
/// A sealed row's bytes before the sealed data: [`SEALED`], then the nonce.
const SEAL_HEAD: usize = SEALED.len() + ring::aead::NONCE_LEN;
/// The `meta` row saying how the files' data is kept: absent, as it is; `CHECK`, every
/// row sealed under the key with that check; `TO+FROM`, on the way from one to the other
/// (either side empty for "not sealed"), cut off partway and taken up at the next start.
const SEAL_META: &str = "files_sealed";

/// A key the files' data is sealed under ([`crate::PgConfig::files_key`]): what is made of
/// its 32 bytes, each for one use.
pub(crate) struct Sealer {
    seal: ring::aead::LessSafeKey,
    mac: ring::hmac::Key,
    /// Which key this is, as [`SEAL_META`] names it: nothing of the key can be told from it.
    check: String,
}

impl Sealer {
    pub(crate) fn new(key: &[u8; 32]) -> Sealer {
        let root = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
        let part = |label: &[u8]| ring::hmac::sign(&root, label);
        let seal = ring::aead::UnboundKey::new(
            &ring::aead::CHACHA20_POLY1305,
            part(b"idn-store files seal").as_ref(),
        )
        .expect("a 32-byte key");
        Sealer {
            seal: ring::aead::LessSafeKey::new(seal),
            mac: ring::hmac::Key::new(
                ring::hmac::HMAC_SHA256,
                part(b"idn-store files digest").as_ref(),
            ),
            check: idn_common::hex::hex(&part(b"idn-store files check").as_ref()[..8]),
        }
    }

    /// Which key this is, as the store's `meta` names it.
    #[cfg(test)]
    pub(crate) fn check(&self) -> &str {
        &self.check
    }

    /// `data` sealed as the row of `rel` (a row moved to another path doesn't open).
    fn seal(&self, rel: &str, data: &[u8]) -> io::Result<Vec<u8>> {
        use ring::rand::SecureRandom as _;
        let mut nonce = [0u8; ring::aead::NONCE_LEN];
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| idn_common::err::other("store: files: no random bytes"))?;
        let mut out = Vec::with_capacity(SEAL_HEAD + data.len() + 16);
        out.extend_from_slice(SEALED);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(data);
        let tag = self
            .seal
            .seal_in_place_separate_tag(
                ring::aead::Nonce::assume_unique_for_key(nonce),
                ring::aead::Aad::from(rel.as_bytes()),
                &mut out[SEAL_HEAD..],
            )
            .map_err(|_| idn_common::err::other("store: files: sealing failed"))?;
        out.extend_from_slice(tag.as_ref());
        Ok(out)
    }

    /// What [`seal`](Self::seal) sealed; `None`: not sealed under this key as `rel`'s row.
    fn open(&self, rel: &str, row: &[u8]) -> Option<Vec<u8>> {
        if row.len() < SEAL_HEAD || &row[..SEALED.len()] != SEALED {
            return None;
        }
        let nonce =
            ring::aead::Nonce::try_assume_unique_for_key(&row[SEALED.len()..SEAL_HEAD]).ok()?;
        let mut data = row[SEAL_HEAD..].to_vec();
        let len = self
            .seal
            .open_in_place(nonce, ring::aead::Aad::from(rel.as_bytes()), &mut data)
            .ok()?
            .len();
        data.truncate(len);
        Some(data)
    }
}

/// What the `sha256` column holds for `data`: its SHA-256, or under a key a keyed digest
/// (so the column says nothing of a sealed file).
fn digest(key: Option<&Sealer>, data: &[u8]) -> Vec<u8> {
    match key {
        Some(k) => ring::hmac::sign(&k.mac, data).as_ref().to_vec(),
        None => sha256(data),
    }
}

/// A row's bytes as the database keeps them: sealed under `key`, or as they are.
fn kept(key: Option<&Sealer>, rel: &str, data: Vec<u8>) -> io::Result<Vec<u8>> {
    match key {
        Some(k) => k.seal(rel, &data),
        None => Ok(data),
    }
}

/// In the state folder once its rows are sealed: which key they are sealed under (as
/// [`SEAL_META`] names it). The database's own mark is only as good as who can write there:
/// with it taken out, rows written in the clear were taken as good and sealed. In no copy of
/// the folder, by its name.
const SEAL_FILE: &str = "store-files-sealed.tmp";

/// The key the folder's rows were last sealed under ([`SEAL_FILE`]), if they were.
fn sealed_before(dir: &Path) -> io::Result<Option<String>> {
    let path = dir.join(SEAL_FILE);
    match std::fs::read_to_string(&path) {
        Ok(t) => Ok(Some(t.trim().to_owned()).filter(|t| !t.is_empty())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

/// The folder knows its rows are sealed under `check` ("": not sealed) from now on.
fn note_sealed(dir: &Path, check: &str) -> io::Result<()> {
    if sealed_before(dir)?.as_deref().unwrap_or("") == check {
        return Ok(());
    }
    if check.is_empty() {
        return std::fs::remove_file(dir.join(SEAL_FILE));
    }
    idn_common::fsutil::write(dir.join(SEAL_FILE), check)
}

/// The key every row is sealed under, when [`SEAL_META`] agrees with the key given;
/// else the rows are brought to it first (sealed, sealed under the new key, or opened),
/// one row at a time, the way marked so one cut off partway is taken up again. Rows that may
/// be unsealed by that mark, in a folder that knows they are sealed ([`SEAL_FILE`]), are
/// refused, unless the application says they are to be sealed again.
fn seal_as_asked(p: &Pg, dir: &Path) -> io::Result<()> {
    let (key, old) = p.files_keys();
    let want = key.map_or("", |k| k.check.as_str());
    let have = p.meta_get(SEAL_META)?.unwrap_or_default();
    if have == want && !want.is_empty() {
        return note_sealed(dir, want);
    }
    if want.is_empty() && old.is_some() {
        // (Asked to be unsealed: rows in the clear are right from here on, also when this is
        // cut off partway.)
        note_sealed(dir, "")?;
    } else if have.split('+').any(str::is_empty)
        && !p.files_seal_again()
        && sealed_before(dir)?.is_some()
        && !listed(p)?.is_empty()
    {
        return Err(idn_common::err::invalid_data(format!(
            "store: the state folder's files in the database were sealed and are no longer \
             marked so: rows in it may be someone else's. If the database was put back from \
             before the sealing, say so (PgConfig::files_seal_again) or remove {SEAL_FILE} \
             from {}",
            dir.display()
        )));
    }
    if have == want {
        return Ok(());
    }
    // What a row may be under now: the state the mark names, or, a change having been
    // cut off partway (`TO+FROM+…`), where it was going and everything it came from.
    // "" is unsealed. A change begun now adds to that list rather than starting it
    // over, so that rows left by one cut off earlier are never taken for unsealed ones.
    let mut under: Vec<&str> = have.split('+').collect();
    under.sort_unstable();
    under.dedup();
    let given = |check: &str| [key, old].into_iter().flatten().find(|k| k.check == check);
    if under.iter().any(|u| !u.is_empty() && given(u).is_none()) {
        if key.is_none() && old.is_none() {
            return Err(idn_common::err::invalid_input(
                "store: the state folder's files in the database are sealed: a key is \
                 needed (the key they were sealed under)",
            ));
        }
        return Err(idn_common::err::invalid_input(
            "store: the state folder's files in the database are sealed under another \
             key: give that key (as the key, or as the old key beside a new one)",
        ));
    }
    let mut mark = want.to_owned();
    for u in &under {
        mark.push('+');
        mark.push_str(u);
    }
    p.meta_set(SEAL_META, &mark)?;
    let mut n = 0u64;
    for rel in listed(p)?.into_keys() {
        let Some((row, _)) = fetch_row(p, &rel)? else {
            continue;
        };
        // Already there (a way taken up again)?
        if key.is_some_and(|k| k.open(&rel, &row).is_some()) {
            continue;
        }
        // Under one of the keys it may be under, else unsealed where that may be.
        let opened = under
            .iter()
            .filter_map(|u| given(u))
            .find_map(|k| k.open(&rel, &row));
        let data = match opened {
            Some(d) => d,
            None if under.contains(&"") => {
                // Sealed by its look and opened by no key given: damaged, or under a
                // key the mark doesn't know of. Never taken for a file's own bytes.
                if row.starts_with(SEALED) {
                    return Err(idn_common::err::invalid_data(format!(
                        "store: files: {rel} in the database is sealed and doesn't open \
                         under the keys given"
                    )));
                }
                if key.is_none() {
                    continue;
                }
                row
            }
            None => {
                return Err(idn_common::err::invalid_data(format!(
                    "store: files: {rel} in the database doesn't open under the key it was \
                     sealed with"
                )));
            }
        };
        let sum = digest(key, &data);
        let row = kept(key, &rel, data)?;
        p.on_writer(move |c| {
            c.execute(
                "UPDATE files SET data = $2, sha256 = $3 WHERE path = $1",
                &[&rel, &row, &sum],
            )
            .map(drop)
        })?;
        n += 1;
    }
    if want.is_empty() {
        p.on_writer(|c| {
            c.execute("DELETE FROM meta WHERE key = $1", &[&SEAL_META])
                .map(drop)
        })?;
        p.log(&format!(
            "store: the state folder's files in Postgres are no longer sealed ({n})"
        ));
    } else {
        p.meta_set(SEAL_META, want)?;
        note_sealed(dir, want)?;
        p.log(&format!(
            "store: the state folder's files in Postgres sealed under the key given ({n})"
        ));
    }
    Ok(())
}

/// A file as last sent or written.
pub(crate) struct FileSeen {
    len: u64,
    modified: Option<SystemTime>,
    sha: Vec<u8>,
}

/// What is never kept, by its path under the folder: files being written or set aside, a
/// machine's own keys and work folders, databases, the start settings, large files
/// ([`idn_open_protocol::state_table`], and the `tempfile` crate's `.tmpXXXXXX`).
fn skipped(rel: &str) -> bool {
    idn_open_protocol::state_table::not_in_rows(rel)
}

/// Whether `rel` is in (or is) one of the folders the opener said are never kept
/// ([`Store::files_skip`](crate::Store::files_skip)).
fn left_out(skip: &[String], rel: &str) -> bool {
    skip.iter().any(|s| {
        rel.strip_prefix(s.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Which files under one folder are kept, asked file by file
/// ([`Store::files_keep_if`](crate::Store::files_keep_if)).
#[derive(Clone)]
pub(crate) struct Rule {
    /// `/`-separated under the state folder, no slash at either end.
    pub(crate) folder: String,
    pub(crate) keep: Arc<KeepIf>,
}

/// Whether the file at this path under the folder is kept, and whether the folder has it now.
type KeepIf = dyn Fn(&str, bool) -> bool + Send + Sync;

impl Rule {
    /// Whether the file `rel` is kept; `there`: the state folder has it now.
    fn keeps(&self, rel: &str, there: bool) -> bool {
        rel.strip_prefix(self.folder.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .is_none_or(|file| (self.keep)(file, there))
    }
}

/// Takes the files `rule` doesn't keep out of both lists, the folder's (`local`) and the
/// database's (`db`): the rows to take out, which are no loss of the folder's.
fn ruled_out<D, L>(
    rule: Option<&Rule>,
    db: &mut HashMap<String, D>,
    local: &mut HashMap<String, L>,
) -> Vec<String> {
    let Some(rule) = rule else {
        return Vec::new();
    };
    local.retain(|rel, _| rule.keeps(rel, true));
    let out: Vec<String> = db
        .keys()
        .filter(|rel| !local.contains_key(*rel) && !rule.keeps(rel, false))
        .cloned()
        .collect();
    for rel in &out {
        db.remove(rel);
    }
    out
}

/// A path from the database that may be written under the folder: relative, `/`
/// separated, no `.` or `..`, nothing a file system reads differently, nothing skipped
/// (by name, or under a folder in `skip`).
fn rel_ok(rel: &str, skip: &[String]) -> bool {
    !rel.is_empty()
        && !rel.starts_with('/')
        && !skipped(rel)
        && !left_out(skip, rel)
        && rel
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != ".." && !c.contains(['\\', ':', '\0']))
}

/// The folder's files kept here, by their `/`-separated path under it; nothing under a
/// folder in `skip`. The folder itself missing (moved aside, its volume gone) is an error,
/// not an empty folder: a sync would take every file out of the database.
fn walk(dir: &Path, skip: &[String]) -> io::Result<HashMap<String, (PathBuf, std::fs::Metadata)>> {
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
            let rel = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if skipped(&rel) || left_out(skip, &rel) {
                continue;
            }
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

pub(crate) fn sha256(data: &[u8]) -> Vec<u8> {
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

/// The mode a file at `rel` is kept and written with, `mode` being the folder's or the row's:
/// a key or another secret is for its owner only (a row from a system without modes said
/// 0644 of a key too, and the key was written so).
fn kept_mode(rel: &str, mode: i32) -> i32 {
    if mode & 0o077 != 0 && idn_open_protocol::state_table::private_file(rel) {
        0o600
    } else {
        mode
    }
}

/// A file modified less than this before it was read may be written again within the same
/// file-time tick at the same size: its time isn't trusted, and the next sync reads it
/// again (such a second write never reached the database).
const RACY: Duration = Duration::from_secs(2);

/// `looked`: when `m` was taken, or a moment before. (Not the time now: sending the file
/// may have taken longer than [`RACY`] since.)
fn seen_of(m: &std::fs::Metadata, sha: Vec<u8>, looked: SystemTime) -> FileSeen {
    FileSeen {
        len: m.len(),
        // (A time in the future is not trusted either.)
        modified: m
            .modified()
            .ok()
            .filter(|t| looked.duration_since(*t).is_ok_and(|age| age >= RACY)),
        sha,
    }
}

/// A file as the database has it.
struct Row {
    /// Its data's digest ([`digest`]).
    sha: Vec<u8>,
    mode: i32,
}

/// The database's files, by their path.
fn listed(p: &Pg) -> io::Result<HashMap<String, Row>> {
    p.ask_writer(|c| {
        c.query("SELECT path, sha256, mode FROM files", &[])?
            .iter()
            .map(|r| {
                Ok((
                    r.try_get(0)?,
                    Row {
                        sha: r.try_get(1)?,
                        mode: r.try_get(2)?,
                    },
                ))
            })
            .collect()
    })
}

/// Whether a file of mode `now` in the folder is to be kept with another than the row's
/// `kept`. Never where files have no mode of their own (Windows): there the row's stays.
fn other_mode(kept: i32, now: i32) -> bool {
    cfg!(unix) && kept & 0o7777 != now
}

fn meta_has(p: &Pg, key: &'static str) -> io::Result<bool> {
    p.ask_writer(move |c| {
        Ok(c.query_opt("SELECT 1 FROM meta WHERE key = $1", &[&key])?
            .is_some())
    })
}

/// The database's file at `rel`, its data and mode; sealed data opened.
fn fetch(p: &Pg, rel: &str) -> io::Result<Option<(Vec<u8>, i32)>> {
    let Some((row, mode)) = fetch_row(p, rel)? else {
        return Ok(None);
    };
    let Some(key) = p.files_keys().0 else {
        return Ok(Some((row, kept_mode(rel, mode))));
    };
    match key.open(rel, &row) {
        Some(data) => Ok(Some((data, kept_mode(rel, mode)))),
        None => Err(idn_common::err::invalid_data(format!(
            "store: files: {rel} in the database doesn't open under the key given"
        ))),
    }
}

/// The database's row at `rel` as it is kept (sealed or not), and its mode.
fn fetch_row(p: &Pg, rel: &str) -> io::Result<Option<(Vec<u8>, i32)>> {
    let rel = rel.to_owned();
    p.ask_writer(move |c| {
        c.query_opt("SELECT data, mode FROM files WHERE path = $1", &[&rel])?
            .map(|r| {
                Ok::<_, postgres::Error>((r.try_get::<_, Vec<u8>>(0)?, r.try_get::<_, i32>(1)?))
            })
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
///
/// A folder known to be older than the database ([`is_older`]) takes the database's files as
/// after a restore, its own that differ set aside. (Sent as if it were the newer one, an old
/// copy of the volume put users, passwords and keys back that had long been changed.)
pub(super) fn start(p: &Pg, dir: &Path) -> io::Result<u64> {
    std::fs::create_dir_all(dir)?;
    seal_as_asked(p, dir)?;
    let key = p.files_keys().0;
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
        take_number(p, dir)?;
        p.log(&format!(
            "store: the state folder's files sent to Postgres ({n})"
        ));
        return Ok(n);
    }
    let restored = meta_has(p, "restored")?;
    let aside = is_older(number_of(dir)?, number_kept(p)?)
        .then(|| format!("{OLD_FILES}{}", idn_common::epoch::secs()));
    let skip = p.files_skip.lock_ok().clone();
    let db = listed(p)?;
    let looked = SystemTime::now();
    let local = walk(dir, &skip)?;
    if !restored && aside.is_none() {
        let mut n = 0u64;
        for rel in db.keys() {
            if !rel_ok(rel, &skip) || local.contains_key(rel) || dir.join(rel).exists() {
                continue;
            }
            let Some((data, mode)) = fetch(p, rel)? else {
                continue;
            };
            put(&dir.join(rel), &data, mode)?;
            n += 1;
        }
        if n > 0 {
            p.log(&format!(
                "store: {n} files missing from the state folder written from Postgres"
            ));
        }
        n += sync(p, dir)?;
        take_number(p, dir)?;
        return Ok(n);
    }
    if let Some(aside) = &aside {
        p.log(&format!(
            "store: the state folder {} is older than the database: the database's files are \
             taken, the folder's own that differ are kept in {aside}",
            dir.display()
        ));
    }
    let cap = cap(p);
    let mut seen = p.files_seen.lock_ok();
    seen.clear();
    let mut n = 0u64;
    for (rel, row) in &db {
        // A folder the opener keeps out: its rows go at the next sync, the folder's files
        // stay as they are.
        if left_out(&skip, rel) {
            continue;
        }
        if !rel_ok(rel, &skip) {
            p.log(&format!(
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
                && digest(key, &data) == row.sha
            {
                let mode = kept_mode(rel, row.mode);
                if other_mode(mode, mode_of(m))
                    && let Err(e) = set_mode(&path, mode)
                {
                    p.log(&format!("store: files: {rel}: its mode not put back: {e}"));
                }
                seen.insert(rel.clone(), seen_of(m, row.sha.clone(), looked));
                continue;
            }
        }
        let Some((data, mode)) = fetch(p, rel)? else {
            continue;
        };
        if let Some(aside) = &aside {
            set_aside(dir, aside, rel)?;
        }
        put(&path, &data, mode)?;
        let looked = SystemTime::now();
        let m = std::fs::metadata(&path)?;
        seen.insert(rel.clone(), seen_of(&m, digest(key, &data), looked));
        n += 1;
    }
    for (rel, (path, m)) in &local {
        if db.contains_key(rel) || m.len() > cap {
            continue;
        }
        if let Some(aside) = &aside {
            set_aside(dir, aside, rel)?;
            n += 1;
            continue;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
        p.log(&format!(
            "store: files: {rel} removed (not in the restored database)"
        ));
        n += 1;
    }
    p.log(&format!(
        "store: {n} files of the state folder written from Postgres ({})",
        if aside.is_some() {
            "an older folder"
        } else {
            "restored"
        }
    ));
    take_number(p, dir)?;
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
    set_mode(path, mode)
}

/// Gives the file at `path` the mode it was kept with; nothing where files have none.
fn set_mode(path: &Path, mode: i32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode((mode & 0o7777) as u32),
        )?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Keeps which files the sync that just ended couldn't read (`now`, with why), and says
/// so when that changed: such a file is missing from the database, or there as it was
/// before, and a new container would start without it.
fn unread(p: &Pg, now: BTreeMap<String, String>) {
    let mut was = p.files_unread.lock_ok();
    for (rel, why) in &now {
        if !was.contains_key(rel) {
            p.log(&format!(
                "store: files: {rel} can't be read ({why}): the database has no copy of it as it \
                 is now (tried again at each sync)"
            ));
        }
    }
    for rel in was.keys().filter(|rel| !now.contains_key(*rel)) {
        p.log(&format!("store: files: {rel} is no longer unreadable"));
    }
    *was = now;
}

/// Sends what changed in the folder since the last sync, removes what was removed (see
/// [`super::Store::files_sync`]); neither when too much is gone at once ([`held_back`]).
pub(super) fn sync(p: &Pg, dir: &Path) -> io::Result<u64> {
    pass(p, dir, Asked::Now)
}

/// The sync made every little while: nothing once the last one was asked for
/// ([`sync_last`]).
pub(super) fn sync_now_and_then(p: &Pg, dir: &Path) -> io::Result<u64> {
    pass(p, dir, Asked::NowAndThen)
}

/// The last sync of a stop (see [`super::Store::files_sync_last`]): the ones made every
/// little while end, one that runs now finishes first, and no file is begun after `until`.
pub(super) fn sync_last(p: &Pg, dir: &Path, until: Instant) -> io::Result<u64> {
    // (Before the wait for one that runs: one about to begin sees it once it has its turn,
    // or was before this one.)
    p.files_over.store(true, Ordering::SeqCst);
    p.files_stop.lock_ok().clear();
    pass(p, dir, Asked::Last(until))
}

/// Which sync a [`pass`] is.
#[derive(Clone, Copy)]
enum Asked {
    Now,
    NowAndThen,
    Last(Instant),
}

impl Asked {
    /// The error once a last sync's time is over, `sent` changes made by then.
    fn in_time(self, sent: u64) -> io::Result<()> {
        match self {
            Asked::Last(until) if Instant::now() >= until => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("not all sent in time ({sent} changes were)"),
            )),
            _ => Ok(()),
        }
    }
}

/// How many files one sync fails to send before it leaves the rest to the next.
const FAILED_MOST: u64 = 3;

fn pass(p: &Pg, dir: &Path, asked: Asked) -> io::Result<u64> {
    // One sync at a time: the list of what was sent is held throughout.
    let mut seen = p.files_seen.lock_ok();
    if matches!(asked, Asked::NowAndThen) && p.files_over.load(Ordering::SeqCst) {
        return Ok(0);
    }
    let mut unsent = 0;
    let done = pass_over(p, dir, asked, &mut seen, &mut unsent);
    // Whether the database's copy is whole now, and since when it isn't.
    let lacks = unsent + p.files_unread.lock_ok().len() as u64;
    let mut behind = p.files_behind.lock_ok();
    *behind = (done.is_err() || lacks > 0).then(|| crate::FilesBehind {
        since_ms: behind
            .as_ref()
            .map_or_else(|| idn_common::epoch::millis() as i64, |b| b.since_ms),
        files: lacks,
    });
    done
}

/// One pass over the folder: what changed sent, what was removed removed. A file that can't
/// be sent doesn't hold up the others: counted in `unsent`, the first one's error the
/// answer; after [`FAILED_MOST`] of them, or with the server gone, the rest is left to the
/// next pass.
fn pass_over(
    p: &Pg,
    dir: &Path,
    asked: Asked,
    seen: &mut HashMap<String, FileSeen>,
    unsent: &mut u64,
) -> io::Result<u64> {
    asked.in_time(0)?;
    let cap = cap(p);
    let skip = p.files_skip.lock_ok().clone();
    let rule = p.files_rule.lock_ok().clone();
    let mut db = listed(p)?;
    // Rows under a folder kept out aren't in this list: taken out below.
    let looked = SystemTime::now();
    let mut local = walk(dir, &skip)?;
    let not_kept = ruled_out(rule.as_ref(), &mut db, &mut local);
    let percent = p.files_hold_back.load(std::sync::atomic::Ordering::Relaxed);
    held_back(dir, &db, &local, &skip, percent)?;
    let mut n = 0u64;
    let mut not_read = BTreeMap::new();
    let mut first = None;
    // Whether the pass ends here; `Some`: the error of what wasn't sent.
    let mut give_up = |e: io::Error| {
        *unsent += 1;
        first.get_or_insert(e);
        *unsent >= FAILED_MOST
            || matches!(asked, Asked::Last(_))
            || p.away_since_ms().is_some()
            || p.gave_up()
    };
    let mut cut = false;
    for (rel, (path, m)) in &local {
        if m.len() > cap {
            // Said when the file first goes over, not merely the first time it is seen:
            // one that grew past the cap is the case that matters, and it was already
            // in `seen` from when it was small. An empty sha marks it as over.
            if seen.get(rel).is_none_or(|s| !s.sha.is_empty()) {
                p.log(&format!(
                    "store: files: {rel} is over {}; kept in the state folder only",
                    size_text(cap)
                ));
            }
            seen.insert(rel.clone(), seen_of(m, Vec::new(), looked));
            // A copy from when it was smaller would be written back over it.
            if db.contains_key(rel) {
                match asked.in_time(n).and_then(|()| take_out(p, rel)) {
                    Ok(()) => n += 1,
                    Err(e) => cut = give_up(e),
                }
            }
        } else {
            match send_changed(
                p,
                (rel, path.as_path(), m),
                db.get(rel),
                seen,
                (looked, asked, n),
            ) {
                Ok(Sent::Changed) => n += 1,
                Ok(Sent::Same) => {}
                Ok(Sent::Unread(why)) => {
                    not_read.insert(rel.clone(), why);
                }
                Err(e) => cut = give_up(e),
            }
        }
        if cut {
            break;
        }
    }
    if !cut {
        for rel in db.keys().chain(&not_kept) {
            if !local.contains_key(rel) {
                match asked.in_time(n).and_then(|()| take_out(p, rel)) {
                    Ok(()) => {
                        seen.remove(rel);
                        n += 1;
                    }
                    Err(e) => cut = give_up(e),
                }
            }
            if cut {
                break;
            }
        }
    }
    if cut {
        // (Those it didn't come to are as the pass before found them.)
        for (rel, why) in p.files_unread.lock_ok().iter() {
            not_read.entry(rel.clone()).or_insert_with(|| why.clone());
        }
    }
    unread(p, not_read);
    if n > 0
        && let Err(e) = raise_number(p, dir)
    {
        first.get_or_insert(e);
    }
    match first {
        None => Ok(n),
        Some(e) => Err(e),
    }
}

/// What became of one file in a pass.
enum Sent {
    Changed,
    Same,
    /// It can't be read, and why.
    Unread(String),
}

/// Sends the folder's file `rel` when it isn't as the database's `row`. `seen`: as each file
/// was last sent; `looked`: when the folder was looked at, in the sync `asked` for, which
/// has made `n` changes.
fn send_changed(
    p: &Pg,
    (rel, path, m): (&String, &Path, &std::fs::Metadata),
    row: Option<&Row>,
    seen: &mut HashMap<String, FileSeen>,
    (looked, asked, n): (SystemTime, Asked, u64),
) -> io::Result<Sent> {
    let key = p.files_keys().0;
    let unchanged = seen.get(rel).is_some_and(|s| {
        s.len == m.len() && s.modified.is_some() && s.modified == m.modified().ok()
    });
    let mode = kept_mode(rel, mode_of(m));
    // Its mode alone changed (a key made private): that is sent alone.
    let new_mode = row.is_some_and(|r| other_mode(r.mode, mode));
    if unchanged && row.is_some_and(|r| seen.get(rel).is_some_and(|s| s.sha == r.sha)) {
        if !new_mode {
            return Ok(Sent::Same);
        }
        send_mode(p, rel, mode)?;
        return Ok(Sent::Changed);
    }
    asked.in_time(n)?;
    let data = match std::fs::read(path) {
        Ok(data) => data,
        // Gone or being replaced since the folder was listed: the next sync has it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Sent::Same),
        Err(e) => return Ok(Sent::Unread(e.to_string())),
    };
    let sha = digest(key, &data);
    let same = row.is_some_and(|r| r.sha == sha);
    if !same {
        let (rel2, sha2) = (rel.clone(), sha.clone());
        let data = kept(key, rel, data)?;
        let now = idn_common::epoch::millis() as i64;
        p.on_writer_sending(data.len(), move |c| {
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
    } else if new_mode {
        send_mode(p, rel, mode)?;
    }
    seen.insert(rel.clone(), seen_of(m, sha, looked));
    Ok(match same && !new_mode {
        true => Sent::Same,
        false => Sent::Changed,
    })
}

/// Takes the row of `rel` out of the database.
fn take_out(p: &Pg, rel: &str) -> io::Result<()> {
    let rel = rel.to_owned();
    p.on_writer(move |c| {
        c.execute("DELETE FROM files WHERE path = $1", &[&rel])
            .map(drop)
    })
}

/// Sends a file's mode, its data as it is.
fn send_mode(p: &Pg, rel: &str, mode: i32) -> io::Result<()> {
    let (rel, now) = (rel.to_owned(), idn_common::epoch::millis() as i64);
    p.on_writer(move |c| {
        c.execute(
            "UPDATE files SET mode = $2, updated_ms = $3 WHERE path = $1",
            &[&rel, &mode, &now],
        )
        .map(drop)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_row_opens_under_its_key_and_path_alone() {
        let (a, b) = (Sealer::new(&[1; 32]), Sealer::new(&[2; 32]));
        let row = a.seal("authority/ca.key", b"the key").unwrap();
        assert!(row.starts_with(SEALED));
        assert!(!row.windows(7).any(|w| w == b"the key"));
        assert_eq!(
            a.open("authority/ca.key", &row).as_deref(),
            Some(&b"the key"[..])
        );
        assert_eq!(a.open("authority/server.key", &row), None);
        assert_eq!(b.open("authority/ca.key", &row), None);
        let mut bent = row.clone();
        *bent.last_mut().unwrap() ^= 1;
        assert_eq!(a.open("authority/ca.key", &bent), None);
        assert_eq!(a.open("x", b"IDNSEAL1"), None);
        assert_eq!(a.open("x", b"plain"), None);
        // Sealed twice, two rows: a nonce each.
        assert_ne!(row, a.seal("authority/ca.key", b"the key").unwrap());
        // An empty file too.
        let empty = a.seal("e", b"").unwrap();
        assert_eq!(a.open("e", &empty).as_deref(), Some(&b""[..]));
    }

    #[test]
    fn an_older_folder_is_told_by_its_number() {
        let d = idn_common::testing::TempDir::new("kv-files-number");
        assert_eq!(number_of(&d).unwrap(), None);
        std::fs::write(d.join(NUMBER_FILE), "7").unwrap();
        assert_eq!(number_of(&d).unwrap(), Some(7));
        std::fs::write(d.join(NUMBER_FILE), [0xff]).unwrap();
        assert_eq!(number_of(&d).unwrap(), None);
        std::fs::remove_file(d.join(NUMBER_FILE)).unwrap();
        std::fs::create_dir(d.join(NUMBER_FILE)).unwrap();
        assert!(number_of(&d).is_err(), "not taken for none");
        assert!(is_older(Some(6), Some(7)));
        for (here, kept) in [
            (Some(7), Some(7)),
            (Some(8), Some(7)),
            (None, Some(7)),
            (Some(7), None),
        ] {
            assert!(!is_older(here, kept));
        }
        // Neither the number nor what is set aside is ever sent.
        assert!(skipped(NUMBER_FILE));
        assert!(skipped(&format!("{OLD_FILES}1/users.json")));
        // Set aside whole, with its folders.
        std::fs::create_dir(d.join("authority")).unwrap();
        std::fs::write(d.join("authority/ca.key"), b"old").unwrap();
        set_aside(&d, "old-files.bad-1", "authority/ca.key").unwrap();
        assert!(!d.join("authority/ca.key").exists());
        let kept = std::fs::read(d.join("old-files.bad-1/authority/ca.key"));
        assert_eq!(kept.unwrap(), b"old");
    }

    #[test]
    fn a_keys_mode_is_private_whatever_its_row_says() {
        assert_eq!(kept_mode("authority/ca.key", 0o644), 0o600);
        assert_eq!(kept_mode("server.key", 0o660), 0o600);
        assert_eq!(kept_mode("server.key", 0o400), 0o400);
        assert_eq!(kept_mode("devices.tsv", 0o644), 0o644);
    }

    #[test]
    fn the_digest_is_keyed_under_a_key() {
        let (a, b) = (Sealer::new(&[1; 32]), Sealer::new(&[2; 32]));
        assert_eq!(digest(None, b"x"), sha256(b"x"));
        assert_ne!(digest(Some(&a), b"x"), sha256(b"x"));
        assert_ne!(digest(Some(&a), b"x"), digest(Some(&b), b"x"));
        assert_eq!(
            digest(Some(&a), b"x"),
            digest(Some(&Sealer::new(&[1; 32])), b"x")
        );
        assert_ne!(a.check, b.check);
        assert_eq!(a.check.len(), 16);
    }

    #[test]
    fn paths_from_the_database_stay_in_the_folder() {
        assert!(rel_ok("authority/ca.key", &[]));
        assert!(rel_ok("settings.json", &[]));
        assert!(!rel_ok("../etc/passwd", &[]));
        assert!(!rel_ok("/etc/passwd", &[]));
        assert!(!rel_ok("a//b", &[]));
        assert!(!rel_ok("a/./b", &[]));
        assert!(!rel_ok("c:\\x", &[]));
        assert!(!rel_ok("site.redb", &[]));
        assert!(!rel_ok("", &[]));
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
        let mut names: Vec<String> = walk(d.path(), &[]).unwrap().into_keys().collect();
        names.sort();
        assert_eq!(
            names,
            [
                "authority/ca.key",
                "authority/reports/x.txt",
                "settings.json"
            ]
        );
    }

    /// A folder the opener keeps out is neither walked nor written from the database; a
    /// folder whose name merely starts the same is.
    #[test]
    fn a_folder_kept_out_is_left_alone() {
        let d = idn_common::testing::TempDir::new("kv-files-skip");
        std::fs::create_dir_all(d.join("voice/rec")).unwrap();
        std::fs::create_dir_all(d.join("voice/recent")).unwrap();
        std::fs::write(d.join("voice/rec/1.vfr"), b"s").unwrap();
        std::fs::write(d.join("voice/recent/a"), b"a").unwrap();
        std::fs::write(d.join("voice/keys.json"), b"{}").unwrap();
        let skip = vec!["voice/rec".to_owned()];
        let mut names: Vec<String> = walk(d.path(), &skip).unwrap().into_keys().collect();
        names.sort();
        assert_eq!(names, ["voice/keys.json", "voice/recent/a"]);
        assert!(!rel_ok("voice/rec/1.vfr", &skip));
        assert!(!rel_ok("voice/rec", &skip));
        assert!(rel_ok("voice/recent/a", &skip));
        assert!(rel_ok("voice/rec/1.vfr", &[]));
    }

    /// Files a rule doesn't keep are in neither list and count as no loss; those it keeps,
    /// and every file outside its folder, are as they were.
    #[test]
    fn a_rule_says_which_files_of_its_folder_are_kept() {
        let rule = Rule {
            folder: "voice/rec".into(),
            keep: Arc::new(|file: &str, there: bool| file == "1.vfr" || (there && file == "note")),
        };
        let all = |names: &[&str]| -> HashMap<String, ()> {
            names.iter().map(|n| ((*n).to_owned(), ())).collect()
        };
        let sorted = |m: &HashMap<String, ()>| {
            let mut l: Vec<String> = m.keys().cloned().collect();
            l.sort();
            l
        };
        let rows = ["voice/rec/1.vfr", "voice/rec/2.vfr", "voice/rec/3.vfr", "a"];
        let (mut db, mut local) = (
            all(&rows),
            all(&["voice/rec/2.vfr", "voice/rec/note", "voice/recent", "b"]),
        );
        let mut out = ruled_out(Some(&rule), &mut db, &mut local);
        out.sort();
        assert_eq!(out, ["voice/rec/2.vfr", "voice/rec/3.vfr"]);
        assert_eq!(sorted(&db), ["a", "voice/rec/1.vfr"]);
        assert_eq!(sorted(&local), ["b", "voice/rec/note", "voice/recent"]);
        let mut db = all(&rows);
        assert!(ruled_out(None, &mut db, &mut local).is_empty());
        assert_eq!(db.len(), 4);
    }

    /// A state folder that is gone is not an empty one: a sync then removed every file
    /// from the database.
    #[test]
    fn a_missing_folder_is_not_an_empty_one() {
        let d = idn_common::testing::TempDir::new("kv-files-gone");
        std::fs::create_dir_all(d.path()).unwrap();
        let e = walk(&d.join("moved-aside"), &[]).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(walk(d.path(), &[]).unwrap().is_empty(), "an empty one is");
    }

    /// An empty folder, or one that lost most of the files kept, is held back; a few files
    /// removed aren't, and rows no longer kept don't count.
    #[test]
    fn a_folder_that_lost_its_files_is_held_back() {
        let db: HashMap<String, Vec<u8>> = (0..10)
            .map(|n| format!("authority/{n}"))
            .chain(["voice/rec/1.vfr".to_owned(), "old.tmp".to_owned()])
            .map(|rel| (rel, Vec::new()))
            .collect();
        let skip = ["voice/rec".to_owned()];
        // The folder with `n` of the ten, and one the database doesn't have.
        let look = |n: u64, other: bool, percent: u32| {
            let mut local: HashMap<String, ()> =
                (0..n).map(|n| (format!("authority/{n}"), ())).collect();
            if other {
                local.insert("new.json".into(), ());
            }
            held_back(Path::new("/state"), &db, &local, &skip, percent)
        };
        for (n, other, percent, ok) in [
            (10, false, 50, true),
            (5, false, 50, true),
            (4, false, 50, false),
            (0, false, 50, false),
            (0, true, 50, false),
            (1, false, 100, true),
            (0, true, 100, false),
            (1, false, 0, true),
            (0, true, 0, true),
            (0, false, 0, false),
        ] {
            let r = look(n, other, percent);
            assert_eq!(r.is_ok(), ok, "{n} left, {other}, {percent}%: {r:?}");
        }
        let e = look(3, false, 50).unwrap_err().to_string();
        assert!(e.contains("7 of the 10 files"), "{e}");
        // Few kept: the share gone doesn't count, but a folder with none of them is held
        // back at any number, a stray new file in it or not.
        let kept = |n: usize| -> HashMap<String, Vec<u8>> {
            (0..n).map(|n| (format!("{n}.json"), Vec::new())).collect()
        };
        for (known, left, new, ok) in [
            (2, 0, 2, false),
            (9, 0, 1, false),
            (9, 2, 0, true),
            (10, 0, 1, false),
            (12, 5, 0, false),
            (12, 6, 0, true),
            (1, 0, 0, false),
            (2, 0, 0, false),
            (12, 0, 0, false),
        ] {
            let local: HashMap<String, ()> = (0..left)
                .map(|n| (format!("{n}.json"), ()))
                .chain((0..new).map(|n| (format!("new-{n}.json"), ())))
                .collect();
            let r = held_back(Path::new("/state"), &kept(known), &local, &[], 50);
            assert_eq!(r.is_ok(), ok, "{known} kept, {left} left, {new} new: {r:?}");
        }
        // Nothing kept yet: nothing to lose.
        let none: HashMap<String, ()> = HashMap::new();
        assert!(held_back(Path::new("/state"), &kept(0), &none, &[], 50).is_ok());
    }

    /// A file written just now isn't taken as unchanged by its size and time at the next
    /// sync: a second write in the same file-time tick has both the same.
    #[test]
    fn a_file_just_written_is_read_again_at_the_next_sync() {
        let d = idn_common::testing::TempDir::new("kv-files-racy");
        std::fs::create_dir_all(d.path()).unwrap();
        let path = d.join("counter");
        std::fs::write(&path, b"41").unwrap();
        let looked = SystemTime::now();
        let of = |looked| seen_of(&std::fs::metadata(&path).unwrap(), sha256(b"41"), looked);
        let seen = of(looked);
        assert!(seen.modified.is_none(), "its time not trusted yet");
        let f = std::fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        drop(f);
        assert!(of(looked).modified.is_some(), "an older file's time is");
        // As old as it was when it was looked at, however long it took to send since.
        let then = SystemTime::now() - Duration::from_secs(60);
        assert!(of(then).modified.is_none(), "just written then");
    }

    /// What is made of a key, and a row sealed under it before, as bytes: a store that made
    /// them otherwise would refuse its own key at the start, and open none of its files.
    #[test]
    fn a_row_sealed_before_opens_and_its_key_is_known() {
        let key = Sealer::new(&[7; 32]);
        assert_eq!(key.check(), "534661bf0efda6da");
        // `IDNSEAL1`, the nonce (1 to 12), the sealed bytes, their tag.
        let mut row = b"IDNSEAL1\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c".to_vec();
        row.extend_from_slice(&[
            0x93, 0xc9, 0xf3, 0x2b, 0x3b, 0x4c, 0xeb, 0x4e, 0xe9, 0x0d, 0x6b, 0x3a, 0xb7, 0x82,
            0xb0, 0x3e, 0x71, 0x34, 0x6e, 0x6e, 0x31, 0xc0,
        ]);
        let opened = key.open("authority/ca.key", &row);
        assert_eq!(opened.as_deref(), Some(&b"secret"[..]));
        let hex = |b: Vec<u8>| idn_common::hex::hex(&b);
        assert_eq!(
            hex(digest(Some(&key), b"x")),
            "8a7671a30b877b40f84c3f950be0343c03827eb0b22585bac5845f4b860a38f7"
        );
        assert_eq!(
            hex(digest(None, b"x")),
            "2d711642b726b04401627ca9fbac32f5c8530fb1903cc4db02258717921a4881"
        );
    }
}
