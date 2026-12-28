//! A site's backup (idn-site-manager.md §SM.8, G8): a Site Manager's folder — the
//! site CA and its keys, the devices, the options, the site password's hash — in one
//! file, encrypted with a passphrase the user chooses, so a lost server doesn't mean
//! enrolling every machine again. The IDN Site Manager uses it.
//!
//! The file: `IDNBACKUP/1\n`, a 16-byte salt, a 12-byte nonce, then ChaCha20-Poly1305 over
//! the archive with a key from Argon2id (the passphrase and the salt). The archive: a JSON
//! line (what it is: `kind`, when, the build, its files with their sizes), then each file's
//! bytes in that order.

use idn_common::code::Code;
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};

const MAGIC: &[u8] = b"IDNBACKUP/1\n";
/// Passphrases shorter than this are refused.
pub const MIN_PASSPHRASE: usize = 8;
/// A backup's largest size (its files together).
pub const MAX_SIZE: u64 = 512 << 20;

/// What is wrong with a backup, or with what it was asked of.
fn invalid_data(why: impl std::fmt::Display) -> io::Error {
    Code::BadRequest.io_as(io::ErrorKind::InvalidData, why)
}

fn key(passphrase: &str, salt: &[u8]) -> io::Result<LessSafeKey> {
    let mut k = [0u8; 32];
    argon2::Argon2::default()
        .hash_password_into(passphrase.as_bytes(), salt, &mut k)
        .map_err(|e| invalid_data(format!("backup key: {e}")))?;
    Ok(LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, &k).expect("a 32-byte key"),
    ))
}

/// What a backup holds.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    /// What made it: `site-manager` (the one kind written and restored).
    pub kind: String,
    /// When (local time, `YYYY-MM-DD HH:MM`).
    pub created: String,
    /// The build that made it.
    pub build: String,
    /// The files, relative to the folder, with their sizes.
    pub files: Vec<(String, u64)>,
}

/// The files of `dir` (all of its folders), but those under the top-level names in
/// `skip` (a name with a `/`: that path under the folder): (relative path with `/`, full path).
fn files_of(dir: &Path, skip: &[&str]) -> io::Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let e = e?;
            let p = e.path();
            let rel: Vec<String> = p
                .strip_prefix(dir)
                .map_err(|_| invalid_data("a path outside the folder"))?
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            // A name to skip, and what was set aside under it (`restore-pending.failed-…`:
            // another site's keys came back with each later backup).
            // A name with a `/` skips that path under the folder (`voice/rec`).
            let joined = rel.join("/");
            if rel.first().is_some_and(|f| {
                skip.iter().any(|s| {
                    if s.contains('/') {
                        joined == *s || joined.starts_with(&format!("{s}/"))
                    } else {
                        f == s || f.strip_prefix(s).is_some_and(|r| r.starts_with('.'))
                    }
                })
            }) {
                continue;
            }
            // (Not a file on its way or set aside: an upload half done, a save's temporary
            // file, a database moved elsewhere.)
            if rel
                .last()
                .is_some_and(|n| crate::state_table::temporary_name(n))
            {
                continue;
            }
            let t = e.file_type()?;
            if t.is_dir() {
                stack.push(p);
            } else if t.is_file() {
                out.push((rel.join("/"), p));
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Makes a backup of `dir` (but `skip`'s top-level names), encrypted with `passphrase`.
pub fn make(dir: &Path, kind: &str, skip: &[&str], passphrase: &str) -> io::Result<Vec<u8>> {
    make_with(dir, kind, skip, &[], passphrase)
}

/// [`make`], with files made by the caller beside the folder's (path relative to the
/// folder, bytes): a consistent copy of a database held open, in place of its file
/// (which the caller puts in `skip`). A file of the folder with an extra's path is left
/// out. Restored like the others.
pub fn make_with(
    dir: &Path,
    kind: &str,
    skip: &[&str],
    extra: &[(String, Vec<u8>)],
    passphrase: &str,
) -> io::Result<Vec<u8>> {
    if passphrase.chars().count() < MIN_PASSPHRASE {
        return Err(idn_common::err::invalid_input(format!(
            "the backup's passphrase: at least {MIN_PASSPHRASE} characters"
        )));
    }
    let mut files = files_of(dir, skip)?;
    files.retain(|(rel, _)| !extra.iter().any(|(e, _)| e == rel));
    let mut sizes = Vec::new();
    let mut body = Vec::new();
    let mut total = 0u64;
    for (rel, b) in extra {
        if Path::new(rel)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(invalid_data(format!("{rel}: not a path inside the folder")));
        }
        total += b.len() as u64;
        if total > MAX_SIZE {
            return Err(invalid_data("the folder is too large for a backup"));
        }
        sizes.push(serde_json::json!([rel, b.len()]));
        body.extend_from_slice(b);
    }
    // A file gone since the folder was listed (a save's temporary file, renamed over its
    // target meanwhile) is left out: it failed the whole backup.
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    for (rel, p) in &files {
        // The size looked at before the file is read (a large file was
        // read whole first, on a host short of memory).
        let len = match std::fs::metadata(p) {
            Ok(m) => m.len(),
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e),
        };
        if total + len > MAX_SIZE {
            return Err(invalid_data("the folder is too large for a backup"));
        }
        // Read onto the end of the archive itself, not whole and then copied (one byte
        // past the limit is enough to see it passed).
        let f = match std::fs::File::open(p) {
            Ok(f) => f,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(e),
        };
        let start = body.len();
        f.take(MAX_SIZE - total + 1).read_to_end(&mut body)?;
        let n = body.len() - start;
        total += n as u64;
        if total > MAX_SIZE {
            return Err(invalid_data("the folder is too large for a backup"));
        }
        sizes.push(serde_json::json!([rel, n]));
    }
    let t = crate::localtime::now();
    let head = serde_json::json!({
        "kind": kind,
        "created": format!("{} {:02}:{:02}", t.date(), t.hour, t.minute),
        "build": crate::build_line(),
        "files": sizes,
    });
    let salt = crate::random::secure_random::<16>();
    let nonce = crate::random::secure_random::<12>();
    // The file is put together in `body` itself: what goes before the files moved in ahead
    // of them, the archive sealed in place (the files were held three times at once, near
    // 1.5 GB at the largest).
    let mut front = MAGIC.to_vec();
    front.extend_from_slice(&salt);
    front.extend_from_slice(&nonce);
    let sealed_from = front.len();
    front.extend_from_slice(head.to_string().as_bytes());
    front.push(b'\n');
    let n = body.len();
    body.reserve_exact(front.len() + CHACHA20_POLY1305.tag_len());
    body.resize(n + front.len(), 0);
    body.copy_within(..n, front.len());
    body[..front.len()].copy_from_slice(&front);
    let tag = key(passphrase, &salt)?
        .seal_in_place_separate_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(MAGIC),
            &mut body[sealed_from..],
        )
        .map_err(|_| invalid_data("sealing the backup"))?;
    body.extend_from_slice(tag.as_ref());
    Ok(body)
}

/// A backup's files: (path relative to the folder, bytes).
pub type Files = Vec<(String, Vec<u8>)>;

/// A backup opened: what it holds and its files' bytes.
pub fn open(data: &[u8], passphrase: &str) -> io::Result<(Manifest, Files)> {
    let rest = data
        .strip_prefix(MAGIC)
        .ok_or_else(|| invalid_data("not an IDN backup"))?;
    if rest.len() < 28 + 16 {
        return Err(invalid_data("the backup is cut short"));
    }
    let (salt, rest) = rest.split_at(16);
    let (nonce, sealed) = rest.split_at(12);
    let mut buf = sealed.to_vec();
    let plain = key(passphrase, salt)?
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid_data("nonce"))?,
            Aad::from(MAGIC),
            &mut buf,
        )
        .map_err(|_| {
            Code::CodeWrong.io_as(
                io::ErrorKind::InvalidData,
                "wrong passphrase, or the backup is damaged",
            )
        })?;
    let nl = plain
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| invalid_data("the backup has no index"))?;
    let head: serde_json::Value = serde_json::from_slice(&plain[..nl])
        .map_err(|e| invalid_data(format!("the backup's index: {e}")))?;
    let s = |k: &str| head[k].as_str().unwrap_or("").to_owned();
    let mut at = nl + 1;
    // Where each file is in `buf`, all checked before any is copied out.
    let mut places = Vec::new();
    let mut list = Vec::new();
    for f in head["files"]
        .as_array()
        .ok_or_else(|| invalid_data("the backup lists no files"))?
    {
        let rel = f[0]
            .as_str()
            .ok_or_else(|| invalid_data("a file without a name"))?
            .to_owned();
        let n = f[1]
            .as_u64()
            .ok_or_else(|| invalid_data("a file without a size"))? as usize;
        let end = at
            .checked_add(n)
            .filter(|&end| end <= plain.len())
            .ok_or_else(|| invalid_data("the backup is cut short"))?;
        safe_relative(&rel)?;
        list.push((rel.clone(), n as u64));
        places.push((rel, at));
        at = end;
    }
    // The files copied out from the last, `buf` cut back behind each: the archive and its
    // files are not held whole at once (with the backup itself, three copies of it).
    // Its memory given back once a quarter of it is free.
    buf.truncate(at);
    let mut files = Vec::with_capacity(places.len());
    for (rel, from) in places.into_iter().rev() {
        files.push((rel, buf[from..].to_vec()));
        buf.truncate(from);
        if buf.capacity() - buf.len() >= buf.capacity() / 4 {
            buf.shrink_to_fit();
        }
    }
    files.reverse();
    Ok((
        Manifest {
            kind: s("kind"),
            created: s("created"),
            build: s("build"),
            files: list,
        },
        files,
    ))
}

/// A path that stays in its folder: relative, no `..`, no root or drive.
fn safe_relative(rel: &str) -> io::Result<PathBuf> {
    let p = PathBuf::from(rel);
    if rel.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(invalid_data(format!(
            "a file the backup may not write: {rel}"
        )));
    }
    Ok(p)
}

/// Writes a backup's files into `dir` (made if missing). The folder must hold none of
/// them already unless `replace`: a restore is for a fresh server.
pub fn restore(files: &[(String, Vec<u8>)], dir: &Path, replace: bool) -> io::Result<()> {
    if !replace && let Some((rel, _)) = files.iter().find(|(rel, _)| dir.join(rel).exists()) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} already exists: restore into a fresh server",
                dir.join(rel).display()
            ),
        ));
    }
    for (rel, bytes) in files {
        // Keys and hashes for the server's user alone from the first byte, written whole
        // and moved into place (they were written readable by others, then narrowed,
        // the narrowing's failure ignored).
        let path = dir.join(safe_relative(rel)?);
        idn_common::fsutil::write_private(&path, bytes)?;
    }
    Ok(())
}

/// Where a restore waits for the next start, inside the folder it restores.
pub const STAGED: &str = "restore-pending";

/// The machine a Site Manager runs on, as its IDN Node says (`IDN_SITE_HOST_SPKI`, hex;
/// `IDN_SITE_HOST_NAME`): (its key, its name). The site restores itself:
/// that machine, in the site already, doesn't stop a restore, and is given a
/// certificate from the restored keys.
pub fn site_host() -> Option<(Vec<u8>, String)> {
    let spki = idn_common::hex::unhex(idn_common::switches::value("IDN_SITE_HOST_SPKI")?.trim())?;
    let name = idn_common::switches::value("IDN_SITE_HOST_NAME").unwrap_or_default();
    Some((spki, name))
}

/// In a Site Manager's folder after a restore: the restored site's CA, for the machine it
/// runs on (its Node takes it in, with [`HOST_CERT`]).
pub const HOST_CA: &str = "host-issued-ca.der";
/// The certificate issued from the restored keys to the machine the Site Manager runs on.
pub const HOST_CERT: &str = "host-issued.der";

/// Stages a backup's files in `dir` to take the folder's place at the next start (a
/// running server can't swap its own keys): [`apply_staged`] does it. For a folder whose
/// machine list is `devices.tsv` in it; not for an IDN Site Manager's folder (its list is
/// in its store: the Site Manager stages its own restores, from its panel or its host).
pub fn stage(files: &[(String, Vec<u8>)], dir: &Path) -> io::Result<()> {
    stage_with(files, dir, &devices_now(dir))
}

/// [`stage`] by an application that keeps the site's machine list elsewhere than
/// `devices.tsv` in `dir` (the IDN Site Manager: in its store): `devices` is the list as
/// it is now, for [`apply_staged_with`] to hold the list then against. One staged before
/// gives way to it; on an error nothing is staged ([`unstage`]).
pub fn stage_with(files: &[(String, Vec<u8>)], dir: &Path, devices: &[u8]) -> io::Result<()> {
    unstage(dir)?;
    let _ = std::fs::remove_file(dir.join(STAGED_UNUSED));
    restore(files, &dir.join(STAGED), false)
        // The machines the site had when it was staged (none, as the panel allows it).
        .and_then(|()| std::fs::write(dir.join(STAGED_GUARD), devices))
        .inspect_err(|_| {
            let _ = unstage(dir);
        })
}

/// The restore staged in `dir`, whole or in part, is gone, if there is one. Its markers go
/// first: whatever this can't remove is not put in place at the next start. (Part of a
/// second backup was, after its staging failed: the first one's marks were still there.)
pub fn unstage(dir: &Path) -> io::Result<()> {
    let gone = |r: io::Result<()>| match r {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    };
    for marker in [STAGED_GUARD, STAGED_APPLYING, STAGED_NOTE, STAGED_FROM] {
        gone(std::fs::remove_file(dir.join(marker)))?;
    }
    gone(std::fs::remove_dir_all(dir.join(STAGED)))
}

/// Beside a staged restore: the site's machine list as it was then.
const STAGED_GUARD: &str = "restore-pending.devices";
/// Beside a staged restore while it is being put in place: one cut short (a power cut,
/// a full disk) is put in place again at the next start (its machine list
/// already written no longer matched, and the folder stayed half restored, the whole copy
/// set aside). It holds the tries so far: one that fails every time is set aside after
/// [`APPLY_TRIES`] (each failure stops the start).
const STAGED_APPLYING: &str = "restore-pending.applying";
/// How many starts try to put a staged restore in place.
const APPLY_TRIES: u32 = 3;
/// How long a staged restore waits for a start.
const STAGED_FOR: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// In the folder after a staged restore was set aside instead of put in place: why
/// ([`staged_unused`]). Gone when another is staged.
const STAGED_UNUSED: &str = "restore-pending.unused.json";

/// The staged restore that was set aside at a start instead of put in place, if the last
/// one was: `{"at": Unix seconds, "reason": "machines_joined" | "too_old" | "part_restored",
/// "kept": the folder it was set aside in, "backup": which backup it was ([`stage_from`]; ""
/// not known)}`. Until another is staged. With `machines_joined` and `too_old` nothing in the
/// folder was changed. With `part_restored` it could not be put in place at any of its tries,
/// and the folder may hold part of the backup and part of what was there before.
pub fn staged_unused(dir: &Path) -> Option<serde_json::Value> {
    idn_common::fsutil::load_json(&dir.join(STAGED_UNUSED))
        .ok()
        .flatten()
}

/// Notes why the staged restore set aside in `aside` wasn't put in place.
fn note_unused(dir: &Path, reason: &str, aside: &Path, backup: &str) {
    let v = serde_json::json!({
        "at": idn_common::epoch::secs(),
        "reason": reason,
        "kept": aside.file_name().map(|n| n.to_string_lossy().into_owned()),
        "backup": backup,
    });
    if let Err(e) = idn_common::fsutil::write(dir.join(STAGED_UNUSED), v.to_string()) {
        crate::log::log(&format!(
            "restore: why it wasn't used couldn't be noted: {e}"
        ));
    }
}

/// Beside a staged restore: its application's note ([`stage_note`]).
const STAGED_NOTE: &str = "restore-pending.note";
/// Beside a staged restore: which backup it is ([`stage_from`]).
const STAGED_FROM: &str = "restore-pending.from";
/// In a folder that was restored and whose application hasn't yet done what follows a
/// restore ([`mark_renew`]): it holds the application's note.
const RENEW_PENDING: &str = "restore-pending.renew";

/// A note of the application's kept with the restore staged in `dir` (a choice made when
/// it was staged): given back by [`renew_pending`] once the restore is in place.
pub fn stage_note(dir: &Path, note: &str) -> io::Result<()> {
    idn_common::fsutil::write(dir.join(STAGED_NOTE), note)
}

/// Which backup the restore staged in `dir` is, for people (when it was made, by which
/// build): told if it can't be put in place ([`staged_unused`]).
pub fn stage_from(dir: &Path, backup: &str) -> io::Result<()> {
    idn_common::fsutil::write(dir.join(STAGED_FROM), backup)
}

/// Marks `dir` as restored, with what follows a restore still to do by its application
/// (new ids, what the backup can't know voided), and the application's `note`. The mark
/// stays until [`renewed`], over restarts: kept only in memory, a renewal that failed or
/// was cut short was never tried again.
pub fn mark_renew(dir: &Path, note: &str) -> io::Result<()> {
    idn_common::fsutil::write(dir.join(RENEW_PENDING), note)
}

/// Whether `dir` was restored and not yet renewed ([`mark_renew`]): the note.
pub fn renew_pending(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(RENEW_PENDING)).ok()
}

/// What follows a restore is done in `dir`: the mark goes.
pub fn renewed(dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(dir.join(RENEW_PENDING)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn devices_now(dir: &Path) -> Vec<u8> {
    std::fs::read(dir.join("devices.tsv")).unwrap_or_default()
}

/// At start, before the folder is used: a staged restore takes its place (its files over
/// the folder's). Whether there was one. Not when machines joined the site since it was
/// staged, nor a week later (it replaced the site's keys at whatever start came next, and
/// every machine that joined meanwhile dropped off): then set aside
/// (`restore-pending.not-used-TIME`) and said.
pub fn apply_staged(dir: &Path) -> io::Result<bool> {
    apply_staged_with(dir, &|| devices_now(dir))
}

/// [`apply_staged`] by an application that keeps the site's machine list elsewhere than
/// `devices.tsv` in `dir`: `devices` reads the list as it is now (asked only when a
/// restore is staged), as [`stage_with`] was given it.
pub fn apply_staged_with(dir: &Path, devices: &dyn Fn() -> Vec<u8>) -> io::Result<bool> {
    let s = dir.join(STAGED);
    if !s.is_dir() {
        return Ok(false);
    }
    let guard = dir.join(STAGED_GUARD);
    let applying = dir.join(STAGED_APPLYING);
    let backup = std::fs::read_to_string(dir.join(STAGED_FROM)).unwrap_or_default();
    let tries = std::fs::read_to_string(&applying)
        .ok()
        .map(|t| t.trim().parse::<u32>().unwrap_or(1));
    let resuming = tries.is_some_and(|n| n < APPLY_TRIES);
    let same = resuming || std::fs::read(&guard).is_ok_and(|g| g == devices());
    let fresh = std::fs::metadata(&guard)
        .and_then(|m| m.modified())
        // (Staged at a time still to come: the clock was set back since. It counted as too
        // old.)
        .is_ok_and(|t| !t.elapsed().is_ok_and(|e| e >= STAGED_FOR));
    if tries.is_some_and(|n| n >= APPLY_TRIES) {
        let aside = dir.join(format!("{STAGED}.failed-{}", idn_common::epoch::secs()));
        // Part of the backup may be in the folder (each try wrote its files in order):
        // marked for what follows a restore, as one put in place whole is (it counted as
        // not restored: the backup's unused tokens stayed good).
        mark_renew(dir, &staged_note(dir))?;
        std::fs::rename(&s, &aside)?;
        let _ = std::fs::remove_file(&guard);
        let _ = std::fs::remove_file(&applying);
        let _ = std::fs::remove_file(dir.join(STAGED_NOTE));
        let _ = std::fs::remove_file(dir.join(STAGED_FROM));
        note_unused(dir, "part_restored", &aside, &backup);
        crate::log::log(&format!(
            "the restore staged in the panel ({}) failed {APPLY_TRIES} times: set aside in {} \
             (the folder may be part restored)",
            if backup.is_empty() {
                "a backup"
            } else {
                &backup
            },
            aside.display()
        ));
        return Ok(false);
    }
    if !resuming && (!same || !fresh) {
        let aside = dir.join(format!("{STAGED}.not-used-{}", idn_common::epoch::secs()));
        std::fs::rename(&s, &aside)?;
        let _ = std::fs::remove_file(&guard);
        let _ = std::fs::remove_file(dir.join(STAGED_NOTE));
        let _ = std::fs::remove_file(dir.join(STAGED_FROM));
        note_unused(
            dir,
            if same { "too_old" } else { "machines_joined" },
            &aside,
            &backup,
        );
        crate::log::log(&format!(
            "the restore staged in the panel was not used ({}): set aside in {}",
            if same {
                "staged over a week ago"
            } else {
                "machines joined the site since"
            },
            aside.display()
        ));
        return Ok(false);
    }
    let files: Vec<(String, Vec<u8>)> = files_of(&s, &[])?
        .into_iter()
        .map(|(rel, p)| std::fs::read(&p).map(|b| (rel, b)))
        .collect::<io::Result<_>>()?;
    idn_common::fsutil::write(&applying, (tries.unwrap_or(0) + 1).to_string())?;
    restore(&files, dir, true)?;
    // Marked before the staged copy goes: a start cut short from here on still renews.
    mark_renew(dir, &staged_note(dir))?;
    std::fs::remove_dir_all(&s)?;
    let _ = std::fs::remove_file(&guard);
    let _ = std::fs::remove_file(&applying);
    let _ = std::fs::remove_file(dir.join(STAGED_NOTE));
    let _ = std::fs::remove_file(dir.join(STAGED_FROM));
    Ok(true)
}

fn staged_note(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(STAGED_NOTE)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_round_trips_and_keeps_its_secrets() {
        let base = idn_common::testing::TempDir::new("backup");
        let (from, to) = (base.join("from"), base.join("to"));
        std::fs::create_dir_all(from.join("sub")).unwrap();
        std::fs::create_dir_all(from.join("reports/x")).unwrap();
        std::fs::write(from.join("ca.key"), b"secret key bytes").unwrap();
        std::fs::write(from.join("sub/devices.tsv"), b"a\tb\n").unwrap();
        std::fs::write(from.join("reports/x/crash.txt"), b"skipped").unwrap();
        // A path with a `/` skips only that path (`voice/rec`, not `voice`).
        std::fs::create_dir_all(from.join("sub/rec")).unwrap();
        std::fs::write(from.join("sub/rec/take.vfr"), b"recorded").unwrap();
        assert!(
            make(&from, "site-manager", &[], "short").is_err(),
            "a short passphrase"
        );
        let b = make(
            &from,
            "site-manager",
            &["reports", "sub/rec"],
            "volunteers!",
        )
        .unwrap();
        assert!(b.starts_with(MAGIC));
        assert!(
            !b.windows(16).any(|w| w == b"secret key bytes"),
            "encrypted"
        );
        let e = open(&b, "wrong passphrase").unwrap_err();
        assert_eq!(idn_common::code::code_of(&e), Code::CodeWrong);
        let (m, files) = open(&b, "volunteers!").unwrap();
        assert_eq!(m.kind, "site-manager");
        assert_eq!(
            m.files,
            vec![("ca.key".into(), 16), ("sub/devices.tsv".into(), 4)]
        );
        restore(&files, &to, false).unwrap();
        assert_eq!(
            std::fs::read(to.join("ca.key")).unwrap(),
            b"secret key bytes"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(to.join("ca.key"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the server's user alone");
        }
        assert_eq!(
            std::fs::read(to.join("sub/devices.tsv")).unwrap(),
            b"a\tb\n"
        );
        assert!(!to.join("reports").exists());
        // Not over a server that has its own.
        assert_eq!(
            restore(&files, &to, false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        restore(&files, &to, true).unwrap();
        // A tampered file is refused; paths that leave the folder too.
        let mut t = b.clone();
        let last = t.len() - 1;
        t[last] ^= 1;
        assert!(open(&t, "volunteers!").is_err());
        assert!(safe_relative("../etc/passwd").is_err() && safe_relative("/etc/passwd").is_err());
        assert!(safe_relative("a/b").is_ok());
        // Staged, then applied at the next start over what is there.
        std::fs::write(to.join("ca.key"), b"the fresh server's own").unwrap();
        stage(&files, &to).unwrap();
        assert_eq!(
            std::fs::read(to.join("ca.key")).unwrap(),
            b"the fresh server's own"
        );
        assert!(apply_staged(&to).unwrap());
        assert_eq!(
            std::fs::read(to.join("ca.key")).unwrap(),
            b"secret key bytes"
        );
        assert!(!to.join(STAGED).exists() && !apply_staged(&to).unwrap());
        // Staged, then a machine joined before the start: not applied, set aside.
        std::fs::write(to.join("ca.key"), b"the site's key now").unwrap();
        stage(&files, &to).unwrap();
        std::fs::write(to.join("devices.tsv"), b"a machine that joined\n").unwrap();
        assert!(!apply_staged(&to).unwrap());
        assert_eq!(
            std::fs::read(to.join("ca.key")).unwrap(),
            b"the site's key now"
        );
        assert!(!to.join(STAGED).exists());
        assert!(std::fs::read_dir(&to).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("restore-pending.not-used-")
        }));
        // Why is noted, until another is staged.
        let why = staged_unused(&to).expect("noted");
        assert_eq!(why["reason"], "machines_joined");
        assert!(
            why["kept"]
                .as_str()
                .is_some_and(|k| k.starts_with("restore-pending.not-used-") && to.join(k).is_dir())
        );
        std::fs::remove_file(to.join("devices.tsv")).unwrap();
        stage(&files, &to).unwrap();
        assert!(staged_unused(&to).is_none());
    }

    /// A second staging that fails part-way leaves nothing staged: neither its part nor the
    /// first one's marks, by which that part would be put in place at the next start.
    #[test]
    fn a_staging_that_fails_leaves_nothing_staged() {
        let to = idn_common::testing::TempDir::new("backup-stage-fails");
        std::fs::write(to.join("ca.key"), b"the site's own").unwrap();
        let file = |rel: &str| (rel.to_owned(), b"from a backup".to_vec());
        stage(&[file("ca.key")], &to).unwrap();
        // (A file under a file can't be written.)
        assert!(stage(&[file("ca.key"), file("x"), file("x/y")], &to).is_err());
        assert!(!to.join(STAGED).exists() && !to.join(STAGED_GUARD).exists());
        assert!(!apply_staged(&to).unwrap());
        assert_eq!(std::fs::read(to.join("ca.key")).unwrap(), b"the site's own");
        // Nothing to remove is no error, and the next one is staged as ever.
        unstage(&to).unwrap();
        stage(&[file("ca.key")], &to).unwrap();
        assert!(apply_staged(&to).unwrap());
    }

    /// The clock set back after the staging: put in place all the same; one staged over a
    /// week ago isn't.
    #[test]
    fn a_restore_staged_at_a_time_to_come_is_used() {
        let to = idn_common::testing::TempDir::new("backup-clock-back");
        let files = [("ca.key".to_owned(), b"from a backup".to_vec())];
        let day = std::time::Duration::from_secs(24 * 3600);
        let now = std::time::SystemTime::now();
        for (at, used) in [(now + day, true), (now - 8 * day, false)] {
            stage(&files, &to).unwrap();
            std::fs::OpenOptions::new()
                .write(true)
                .open(to.join(STAGED_GUARD))
                .unwrap()
                .set_modified(at)
                .unwrap();
            assert_eq!(apply_staged(&to).unwrap(), used);
        }
    }

    /// Files of all sizes (empty ones too) and a caller's extra come back whole and in
    /// order: the backup put together and opened in place, not copied whole.
    #[test]
    fn a_backup_of_many_files_comes_back_whole_in_order() {
        let from = idn_common::testing::TempDir::new("backup-many");
        std::fs::create_dir_all(&*from).unwrap();
        let sizes = [0usize, 1, 100_000, 3, 0, 70_000, 5];
        let mut want = vec![("db.sqlite".to_owned(), b"a copy held open".to_vec())];
        for (i, n) in sizes.iter().enumerate() {
            let bytes: Vec<u8> = (0..*n).map(|k| (k * 7 + i) as u8).collect();
            let rel = format!("f{i}");
            std::fs::write(from.join(&rel), &bytes).unwrap();
            want.push((rel, bytes));
        }
        let extra = vec![want[0].clone()];
        let b = make_with(&from, "site-manager", &["db.sqlite"], &extra, "volunteers!").unwrap();
        let (m, files) = open(&b, "volunteers!").unwrap();
        assert_eq!(files, want);
        let listed: Vec<(String, u64)> = want
            .iter()
            .map(|(r, b)| (r.clone(), b.len() as u64))
            .collect();
        assert_eq!(m.files, listed);
    }

    /// A staged restore put in place leaves the folder marked "restored, not yet renewed"
    /// with the application's note, until the application says it is done; one given up
    /// after its tries (the folder part restored) is marked too.
    #[test]
    fn a_restore_stays_marked_until_its_application_renewed() {
        let to = idn_common::testing::TempDir::new("backup-renew-mark");
        std::fs::create_dir_all(&*to).unwrap();
        let files = vec![("ca.key".to_owned(), b"key".to_vec())];
        assert_eq!(renew_pending(&to), None);
        stage(&files, &to).unwrap();
        stage_note(&to, "a note").unwrap();
        assert_eq!(renew_pending(&to), None, "not before it is in place");
        assert!(apply_staged(&to).unwrap());
        assert_eq!(renew_pending(&to).as_deref(), Some("a note"));
        // Over later starts, until done.
        assert!(!apply_staged(&to).unwrap());
        assert_eq!(renew_pending(&to).as_deref(), Some("a note"));
        renewed(&to).unwrap();
        assert_eq!(renew_pending(&to), None);
        renewed(&to).unwrap();
        // A new one staged without a note doesn't take the last one's.
        stage(&files, &to).unwrap();
        assert!(apply_staged(&to).unwrap());
        assert_eq!(renew_pending(&to).as_deref(), Some(""));
        renewed(&to).unwrap();
        // Given up after its tries: the folder may hold part of the backup.
        stage(&files, &to).unwrap();
        std::fs::write(to.join(STAGED_APPLYING), APPLY_TRIES.to_string()).unwrap();
        assert!(!apply_staged(&to).unwrap());
        assert_eq!(renew_pending(&to).as_deref(), Some(""));
        // The mark is not part of a backup.
        assert!(
            files_of(&to, &[STAGED])
                .unwrap()
                .iter()
                .all(|(rel, _)| !rel.starts_with(STAGED))
        );
    }

    /// A staged backup that can't be put in place whole is given up after its tries, and what
    /// is told of it says so, and which backup it was.
    #[test]
    fn a_restore_given_up_says_the_folder_may_be_part_restored() {
        let to = idn_common::testing::TempDir::new("backup-part-restored");
        std::fs::write(to.join("ca.key"), b"the site's own").unwrap();
        // (A folder that isn't empty in the store's place: it can't be written.)
        std::fs::create_dir_all(to.join("site.redb/x")).unwrap();
        let file = |rel: &str| (rel.to_owned(), b"from a backup".to_vec());
        stage(&[file("ca.key"), file("site.redb")], &to).unwrap();
        stage_from(&to, "the backup of 2026-12-20 01:00").unwrap();
        for _ in 0..APPLY_TRIES {
            assert!(apply_staged(&to).is_err());
            assert!(staged_unused(&to).is_none());
        }
        assert!(!apply_staged(&to).unwrap());
        assert_eq!(std::fs::read(to.join("ca.key")).unwrap(), b"from a backup");
        let why = staged_unused(&to).expect("noted");
        assert_eq!(why["reason"], "part_restored");
        assert_eq!(why["backup"], "the backup of 2026-12-20 01:00");
        assert!(!to.join(STAGED_FROM).exists());
    }

    /// A backup put together here from the format's description (§SM.8), not by [`make`]:
    /// the archive `head` and `body`, its key's parameters written out.
    fn sealed(head: &str, body: &[u8], passphrase: &str) -> Vec<u8> {
        let (salt, nonce) = ([3u8; 16], [5u8; 12]);
        let params = argon2::Params::new(19 * 1024, 2, 1, Some(32)).unwrap();
        let mut k = [0u8; 32];
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password_into(passphrase.as_bytes(), &salt, &mut k)
            .unwrap();
        let mut archive = format!("{head}\n").into_bytes();
        archive.extend_from_slice(body);
        LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &k).unwrap())
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(b"IDNBACKUP/1\n"),
                &mut archive,
            )
            .unwrap();
        let mut out = b"IDNBACKUP/1\n".to_vec();
        out.extend_from_slice(&salt);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&archive);
        out
    }

    /// A backup is opened years after it was made, by another build: a change of the key's
    /// parameters (the library's defaults), of the layout or of the index would leave every
    /// site's backups unreadable.
    #[test]
    fn a_backup_of_the_described_format_opens() {
        let head = r#"{"kind":"site-manager","created":"2026-11-18 09:30","build":"b","files":[["ca.key",3],["sub/devices.tsv",4]]}"#;
        let b = sealed(head, b"keya\tb\n", "volunteers!");
        let (m, files) = open(&b, "volunteers!").unwrap();
        assert_eq!(
            (m.kind.as_str(), m.created.as_str(), m.build.as_str()),
            ("site-manager", "2026-11-18 09:30", "b")
        );
        assert_eq!(
            files,
            [
                ("ca.key".to_owned(), b"key".to_vec()),
                ("sub/devices.tsv".to_owned(), b"a\tb\n".to_vec()),
            ]
        );
    }

    /// A made backup that names a file outside its folder is refused whole, and the files of
    /// one given to `restore` never leave the folder.
    #[test]
    fn a_backup_cannot_write_outside_its_folder() {
        let dir = idn_common::testing::TempDir::new("backup-outside");
        let to = dir.join("site");
        std::fs::create_dir_all(&to).unwrap();
        for rel in ["../x", "a/../../x", "/tmp/idn-backup-outside-x"] {
            let head = serde_json::json!({
                "kind": "site-manager", "created": "", "build": "",
                "files": [["ca.key", 1], [rel, 1]],
            });
            let b = sealed(&head.to_string(), b"ab", "volunteers!");
            let e = open(&b, "volunteers!").unwrap_err();
            assert!(e.to_string().contains("may not write"), "{rel}: {e}");
            let files = [(rel.to_owned(), b"b".to_vec())];
            assert!(restore(&files, &to, true).is_err(), "{rel}");
        }
        assert!(!dir.join("x").exists());
        assert!(!Path::new("/tmp/idn-backup-outside-x").exists());
        assert_eq!(std::fs::read_dir(&to).unwrap().count(), 0);
    }
}
