//! Snapshots of the state folder while the Site Manager runs (sidecar §SC.4): the
//! database copied table by table inside one read transaction (one moment, however long
//! the copy takes), then the site CA's folder and the other files, each written whole when
//! it changes. Written beside the target and renamed when complete
//! (`idn_store::snapshot::write_new_dir`), so a half-written snapshot is never taken for
//! one. What is the Site Manager's own here: which folders may hold snapshots, the files
//! left out, the manifest, the tables listed, and what a restore renews.

use super::*;
use crate::backups::{VOICE_LEFT_OUT, VoiceStore};
use idn_store::snapshot as snap;
use std::path::Path;

/// What every snapshot holds about itself.
const MANIFEST: &str = "snapshot.json";

/// Voice's folder and its database's file name in it.
const VOICE_DIR: &str = "voice";
const VOICE_STORE: &str = "voice.redb";

/// The site authority's own files (in the state folder, or in `authority/`): a snapshot
/// without one it had is worth nothing.
const CA_FILES: &[&str] = &[
    "ca.key",
    "server.key",
    "options.xml",
    "devices.tsv",
    "denied.txt",
    "relays.txt",
    "passphrases-spent.txt",
    "revoked.tsv",
    "crl.number",
];

/// The site's scheduled backups' folder: in no snapshot, so left where it is by a restore.
const BACKUPS_DIR: &str = "backups";

/// What a snapshot holds beside the state ([`SiteManager::snapshot_with`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotOptions {
    /// Voice's recordings that are on this machine's disk (`voice/rec`), which can be large:
    /// `true` unless they are kept safe some other way.
    pub voice_recordings: bool,
}

impl Default for SnapshotOptions {
    fn default() -> SnapshotOptions {
        SnapshotOptions {
            voice_recordings: true,
        }
    }
}

/// Whether `rel` is one of the site authority's files ([`CA_FILES`]).
fn of_the_ca(rel: &str) -> bool {
    CA_FILES.contains(&rel.strip_prefix("authority/").unwrap_or(rel))
}

/// Whether `rel` is Voice's recordings' folder, or lies in it.
fn voice_recording(rel: &str) -> bool {
    rel.strip_prefix(VOICE_REC_FOLDER)
        .is_some_and(|r| r.is_empty() || r.starts_with('/'))
}

/// What is never copied as a file, by its path in the state folder: the database and,
/// when `voice_open`, Voice's (each copied by its tables); files being written or set
/// aside, the site's backups, logs, and this machine's own keys and work folders
/// ([`idn_open_protocol::state_table::not_in_snapshot`]).
fn skipped(rel: &str, voice_open: bool) -> bool {
    rel == "site.redb"
        || (voice_open && rel.strip_prefix(VOICE_DIR) == Some("/voice.redb"))
        || idn_open_protocol::state_table::not_in_snapshot(rel)
}

impl SiteManager {
    /// Writes a consistent copy of the state folder to `path`, a new folder directly inside
    /// one of the snapshot folders ([`Config::snapshot_dirs`]; every Site Manager, the
    /// sidecar or not). Returns its summary (also its
    /// `snapshot.json`).
    ///
    /// Errors: `PermissionDenied` for a path not allowed (no snapshot folder set, or not
    /// directly inside one), `InvalidInput` for a bad name or one inside the state folder,
    /// `AlreadyExists` when the path is taken; anything that fails while writing is an
    /// error of its own kind (`Other`), whatever the system said, so a folder the Site
    /// Manager can't write isn't taken for a path the caller may not use.
    pub fn snapshot(&self, path: &Path) -> io::Result<serde_json::Value> {
        self.snapshot_with(path, SnapshotOptions::default())
    }

    /// [`snapshot`](Self::snapshot), holding what `with` says.
    pub fn snapshot_with(
        &self,
        path: &Path,
        with: SnapshotOptions,
    ) -> io::Result<serde_json::Value> {
        // The audit's lines written before it in the table it copies (they are committed
        // by the audit's own thread).
        self.audit_settled();
        let roots = self.0.cfg.snapshot_dirs.clone();
        if roots.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no folder is allowed for snapshots (IDN_SNAPSHOT_DIR)",
            ));
        }
        let bad = || {
            idn_common::err::invalid_input(
                "the snapshot goes to a new folder directly inside the snapshot folder",
            )
        };
        let not_allowed = || {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the snapshot goes to a new folder directly inside a snapshot folder \
                 (IDN_SNAPSHOT_DIR)",
            )
        };
        // Directly inside one of the folders, not in a folder below one (the spec's rule;
        // `dir_inside` alone takes any depth). It also refuses network paths and links
        // that lead out.
        let allowed: Vec<PathBuf> = roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
        let dir = path
            .parent()
            .and_then(|p| idn_common::fsutil::dir_inside(&roots, p, None))
            .filter(|d| allowed.contains(d))
            .ok_or_else(not_allowed)?;
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty() && !n.starts_with('.'))
            .ok_or_else(bad)?;
        let target = dir.join(name);
        if target.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is there already", target.display()),
            ));
        }
        let data = self.data_dir().canonicalize()?;
        if target.starts_with(&data) {
            return Err(idn_common::err::invalid_input(
                "a snapshot can't go inside the state folder",
            ));
        }
        // A folder of its own while written: two snapshots asked for the same path at
        // once each write their own, and the second finds the path taken.
        let mut s = snap::write_new_dir(&dir, name, "the snapshot", |partial| {
            self.snapshot_into(&data, partial, with)
        })?;
        self.log(&format!(
            "site manager: snapshot written to {}",
            target.display()
        ));
        s["path"] = target.display().to_string().into();
        Ok(s)
    }

    fn snapshot_into(
        &self,
        data: &Path,
        out: &Path,
        with: SnapshotOptions,
    ) -> io::Result<serde_json::Value> {
        // The database first, then the CA's folder: a machine revoked meanwhile is revoked
        // in the copy's CA list at least; one enrolled meanwhile is recovered (§SC.6).
        // Whichever store the Site Manager keeps (redb or an application's Postgres), the
        // snapshot holds a redb copy of it.
        let copy_path = out.join("site.redb");
        let (rows, inbox_last, journal_last, stream) = self.0.store.read(|r| {
            let copy = idn_store::Store::open_redb(&copy_path)?;
            let rows = snap::copy_tables(r, &copy, SNAPSHOT_TABLES, snap::ROWS_PER_COMMIT)?;
            let inbox_last = r.get(COUNTS, "inbox")?.unwrap_or(0);
            let journal_last = r.get(COUNTS, crate::journal::EVENTS_COUNT)?.unwrap_or(0);
            // A new stream id: a Site Manager restored from this snapshot is another stream
            // (and each restore of it gets yet another, `renew_after_restore`).
            let stream = idn_open_protocol::random::token_hex(16);
            copy.write(|w| w.insert(STREAM_META, "stream_id", stream.as_str()))?;
            // The copy is closed here, before the files are copied.
            drop(copy);
            Ok((rows, inbox_last, journal_last, stream))
        })?;
        // Voice's open database as one read transaction sees it, not its file while
        // Voice writes it (a torn copy).
        let log_name = self.log_name();
        let (voice, voice_open) =
            match crate::backups::voice_store(&self.data_dir().join(VOICE_DIR))? {
                VoiceStore::AsItIs => (None, false),
                VoiceStore::Copy(b) => (Some(b), true),
                VoiceStore::LeftOut => {
                    self.log(&format!("site manager: snapshot: {VOICE_LEFT_OUT}"));
                    (None, true)
                }
            };
        let voice_left_out = voice_open && voice.is_none();
        let (mut files, mut bytes) = snap::copy_dir_in_use(
            data,
            out,
            &|rel: &str| {
                skipped(rel, voice_open) || (!with.voice_recordings && voice_recording(rel))
            },
            &of_the_ca,
            log_name.as_deref(),
        )?;
        if let Some(v) = voice {
            let vdir = out.join(VOICE_DIR);
            std::fs::create_dir_all(&vdir)?;
            std::fs::write(vdir.join(VOICE_STORE), &v)?;
            files += 1;
            bytes += v.len() as u64;
        }
        let (files, bytes) = (
            files + 1,
            bytes + std::fs::metadata(out.join("site.redb"))?.len(),
        );
        let summary = serde_json::json!({
            "ok": true,
            "created_ms": wire::now_ms(),
            "version": env!("CARGO_PKG_VERSION"),
            "ca": self.ca_fingerprint(),
            "stream": stream,
            "inbox_last": inbox_last,
            "events_last": journal_last,
            "rows": rows,
            "files": files + 1,
            "bytes": bytes,
            "voice_recordings": with.voice_recordings,
            "voice_left_out": voice_left_out,
        });
        idn_common::fsutil::write(
            out.join(MANIFEST),
            serde_json::to_vec_pretty(&summary).map_err(err)?,
        )?;
        Ok(summary)
    }
}

/// The Site Manager's store as a site's backup carries it (§SM.8): a redb file's bytes,
/// every table as one read transaction sees it (a consistent copy of the open database,
/// not its file copied while it is written), the audit left out (§SM.3.3). Made through a
/// file of its own in `dir` (`.part`: never in a backup or a snapshot), removed after.
pub fn backup_copy(store: &Store, dir: &Path) -> io::Result<Vec<u8>> {
    let path = dir.join(format!(
        "site-backup-{}.redb.part",
        idn_open_protocol::random::token_hex(8)
    ));
    let made = store
        .read(|r| {
            let copy = idn_store::Store::open_redb(&path)?;
            // One commit, the audit made empty rather than copied and cleared: a commit
            // per table synced the file some thirty times (about 41 s for
            // a two-machine site).
            snap::copy_tables_in_one(r, &copy, SNAPSHOT_TABLES, &[AUDIT.name()]).map(drop)
            // (The copy closed here, before its file is read.)
        })
        .and_then(|()| std::fs::read(&path));
    let _ = std::fs::remove_file(&path);
    made
}

/// Every table of the Site Manager's database, in the order a snapshot copies them
/// (`snap::copy_tables`): one not listed here (added without being listed) fails the
/// snapshot rather than being left out.
const SNAPSHOT_TABLES: &[&dyn snap::AnyTable] = &[
    &TOKENS,
    &MACHINES,
    // The tags of machines on the LAN only (§SM.4.5).
    &LAN_TAGS,
    // Every machine's level in the MQTT topics.
    &crate::topics::TOPICS,
    &SEEN,
    // The same by machine and time, for its limit.
    &SEEN_BY,
    &INBOX,
    &OUTBOUND,
    &SETTINGS,
    &COMMANDS,
    &DEAD,
    &RECENT,
    &RECENT_IDS,
    &INBOX_TAGS,
    // The inbox by machine, for its limit.
    &INBOX_BY,
    &AUDIT,
    &COUNTS,
    &STREAM_EVENTS,
    &STREAM_META,
    &STREAM_RETRIES,
    &REVOKED,
    // The rollout under way.
    &crate::updates::JOB,
    // The site authority's lists.
    &crate::site_lists::AUTHORITY_LISTS,
    // The Site Manager's own small state and the releases offered over the link, which
    // were files beside the store.
    &crate::site_state::SITE_STATE,
    &crate::site_state::UPDATE_OFFERS,
    // The record of login tokens issued, to revoke one by one (§SM.3.5): never the
    // tokens themselves.
    &crate::tokens::ISSUED,
];

/// Moves a state folder's `site.redb` into a Postgres store at start (idn-store.md §ST.10.3), when the
/// store has none of a Site Manager's rows yet: every table copied as a snapshot copies
/// them (`snap::move_from_redb`, done once, the file then renamed `site.redb.moved`; a
/// move cut off partway is made again from the start). Returns the rows copied, `None` when
/// there was nothing to move.
pub fn move_redb_into(store: &Store, data: &Path) -> io::Result<Option<u64>> {
    snap::move_from_redb(store, &data.join("site.redb"), SNAPSHOT_TABLES)
}

/// Puts a snapshot back into a stopped Site Manager's state folder `data` (empty, or with
/// `replace` in the place of what is there, which is set aside first and kept, but for the
/// site's backups there, which no snapshot holds: see [`put_snapshot`]; the log says where):
/// every file of it, the manifest checked first. Returns how many files were copied. The Site Manager then starts as usual (§SC.4.2). Its named API keys are switched
/// off here and its login tokens at the next start (§SM.8: those revoked since it was made
/// would work again).
///
/// Refused, the folder left as it is: while a Site Manager runs on it (in this process
/// or another), and when its database was moved into Postgres (`site.redb.moved`), whose
/// state is restored by restoring the database.
pub fn restore_snapshot(from: &Path, data: &Path, replace: bool) -> io::Result<u64> {
    // (As the command line's `restore-snapshot` does, nothing kept.)
    let done = put_snapshot(from, data, replace, &crate::restore_note(false, false))?;
    crate::switch_off_api_keys(data)?;
    crate::mark_logins_off(data)?;
    crate::restores::restore_ends(data)?;
    for line in done.said() {
        idn_open_protocol::log::log(&format!("site manager: snapshot restored: {line}"));
    }
    Ok(done.files)
}

/// What [`put_snapshot`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SnapshotRestored {
    /// Files copied from the snapshot.
    pub files: u64,
    /// Voice's recordings that were in the folder and not in the snapshot, kept in place.
    pub recordings_kept: u64,
    /// Those left with the state set aside: the snapshot holds a recording of the same
    /// number, or the file couldn't be moved back (the log says so).
    pub recordings_left: u64,
    /// Where the state that was in the folder is now, whole but for the recordings kept in
    /// place; `None`: there was none. Nothing deletes it.
    pub set_aside: Option<PathBuf>,
}

impl SnapshotRestored {
    /// What a person should know of it, beside the files copied.
    pub fn said(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.recordings_kept > 0 {
            out.push(format!(
                "{} of Voice's recordings that the snapshot doesn't hold kept in {VOICE_REC_FOLDER}",
                self.recordings_kept
            ));
        }
        if let Some(at) = &self.set_aside {
            out.push(format!(
                "what was in the folder before is in {}: delete it once the site runs as it \
                 should (it holds the site's keys)",
                at.display()
            ));
        }
        if self.recordings_left > 0 {
            out.push(format!(
                "{} of Voice's recordings stayed with what was set aside (the snapshot has others \
                 of their numbers, or they couldn't be moved)",
                self.recordings_left
            ));
        }
        out.push(crate::REVOKED_SINCE.to_owned());
        out
    }
}

/// [`restore_snapshot`], with the folder left marked as being restored
/// ([`crate::restore_begins`], written before anything in it changes; `note`: what of the
/// snapshot is kept, [`crate::restore_note`]): the caller does what is left to do, then
/// takes the marks away ([`crate::restore_ends`]). Cut off anywhere before that, the folder
/// doesn't start until the restore is run again, or the next start does the rest.
///
/// With `replace`, what is in the folder is never deleted: it is moved into a new folder
/// `restore-pending.before-DATE-TIME` in it (in it, as the folder may be a disk of its own),
/// which is in no backup and no snapshot. A copy that fails puts it all back, and the folder is
/// as it was. Voice's recordings that the snapshot doesn't hold go back in place at the end.
/// There must be room for the snapshot beside what is there.
pub fn put_snapshot(
    from: &Path,
    data: &Path,
    replace: bool,
    note: &str,
) -> io::Result<SnapshotRestored> {
    let manifest: serde_json::Value = serde_json::from_slice(&std::fs::read(from.join(MANIFEST))?)
        .map_err(|e| idn_common::err::invalid_data(format!("{MANIFEST}: {e}")))?;
    if manifest.get("stream").and_then(|s| s.as_str()).is_none() {
        return Err(idn_common::err::invalid_data(format!(
            "{} isn't a Site Manager snapshot",
            from.display()
        )));
    }
    std::fs::create_dir_all(data)?;
    // Running, in this process or another, it holds its databases open: `site.redb`
    // when its store is that file, and the broker's `mqtt.redb` whatever its store (a
    // sidecar's broker is always the file), so a running Site Manager on Postgres, with
    // no `site.redb`, is refused too.
    if crate::files::runs_in(data) {
        return Err(idn_common::code::Code::InUse.io_as(
            io::ErrorKind::Other,
            "stop the Site Manager first (it runs on this folder in this process)",
        ));
    }
    for file in ["site.redb", "mqtt.redb"] {
        snap::ensure_closed(&data.join(file)).map_err(|e| {
            idn_common::code::Code::InUse.io_as(
                io::ErrorKind::Other,
                format_args!("stop the Site Manager first ({file}: {e})"),
            )
        })?;
    }
    // Voice's store is set aside with the rest: not from under a Voice server of its own.
    if let Some(why) = crate::site_lists::voice_in_use(data) {
        return Err(idn_common::code::Code::InUse.io_as(io::ErrorKind::Other, why));
    }
    // A folder whose database was moved into Postgres isn't the state: the snapshot's
    // database would never reach the store, and the folder's files come back from the
    // store at the next start.
    refuse_moved_into_postgres(data)?;
    if !replace && !snap::is_empty_dir(data)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} isn't empty (restore-snapshot … --replace)",
                data.display()
            ),
        ));
    }
    let before = crate::restores::Marks::of(data)?;
    crate::restores::restore_begins(data, note)?;
    let aside = set_state_aside(data, &before)?;
    // The database too (the snapshot's own copy), not the manifest, nor what a snapshot
    // never copies.
    let copied = snap::copy_dir(
        from,
        data,
        // (Voice's database in a snapshot is its consistent copy: put back.)
        &|rel: &str| rel == MANIFEST || (rel != "site.redb" && skipped(rel, false)),
        None,
    )
    .and_then(|(files, _)| renew_after_restore(data).map(|_| files));
    let files = match (copied, &aside) {
        (Ok(files), _) => files,
        (Err(e), Some(aside)) => return Err(copy_undone(&e, data, aside, &before)),
        // (Nothing was there: marked as cut off, it isn't started as a new site.)
        (Err(e), None) => return Err(e),
    };
    let mut done = SnapshotRestored {
        files,
        ..Default::default()
    };
    // (A restore cut off before this one set the state itself aside: its recordings first,
    // then those the cut-off one had in place already.)
    let theirs = recording_numbers(&data.join(VOICE_REC_FOLDER));
    let earlier = before.set_aside().into_iter().map(|n| data.join(n));
    for from in earlier.chain(aside.clone()) {
        recordings_back(&from, data, &theirs, &mut done);
    }
    done.set_aside = aside;
    Ok(done)
}

/// Whether the entry `name` at the top of the state folder stays there while a snapshot is
/// put back.
fn stays(name: &str) -> bool {
    [
        BACKUPS_DIR,
        crate::restores::UNDER_WAY,
        crate::restores::RENEW,
    ]
    .contains(&name)
        || name.starts_with(crate::restores::BEFORE)
}

/// Everything in `from` moved into `to` (on the same disk: a rename each), but what `keep`
/// says stays, by its name.
fn move_entries(from: &Path, to: &Path, keep: &dyn Fn(&str) -> bool) -> io::Result<()> {
    let all: Vec<_> = std::fs::read_dir(from)?.collect::<io::Result<_>>()?;
    for e in all {
        let name = e.file_name();
        if name.to_str().is_some_and(keep) {
            continue;
        }
        std::fs::rename(e.path(), to.join(&name)).map_err(|why| {
            io::Error::new(
                why.kind(),
                format!("{} can't be moved: {why}", e.path().display()),
            )
        })?;
    }
    Ok(())
}

/// What is in `data`, but for what stays ([`stays`]), moved into a new folder in it, which is
/// given back; `None` when there is nothing to move. On an error all is as it was, the marks
/// as in `before`.
fn set_state_aside(data: &Path, before: &crate::restores::Marks) -> io::Result<Option<PathBuf>> {
    let mut any = false;
    for e in std::fs::read_dir(data)? {
        any |= !e?.file_name().to_str().is_some_and(stays);
    }
    if !any {
        return Ok(None);
    }
    let stamp = idn_open_protocol::localtime::now().file_stamp();
    let mut name = format!("{}{stamp}", crate::restores::BEFORE);
    let mut n = 2;
    while data.join(&name).symlink_metadata().is_ok() {
        name = format!("{}{stamp}-{n}", crate::restores::BEFORE);
        n += 1;
    }
    let aside = data.join(&name);
    let moved = crate::restores::note_set_aside(data, &name)
        .and_then(|()| std::fs::create_dir(&aside))
        // (As closed to others as the folder itself, at least.)
        .and_then(|()| idn_common::fsutil::private_dir(&aside).map(|_| ()))
        .and_then(|()| move_entries(data, &aside, &stays));
    match moved {
        Ok(()) => {
            let _ = idn_common::fsutil::sync_dir(&aside);
            let _ = idn_common::fsutil::sync_dir(data);
            Ok(Some(aside))
        }
        Err(e) => Err(put_back(&e, data, &aside, before)),
    }
}

/// The copy into `data` failed with `e`: what it put there is removed, and the state in
/// `aside` is back in its place. The error to give.
fn copy_undone(
    e: &io::Error,
    data: &Path,
    aside: &Path,
    before: &crate::restores::Marks,
) -> io::Error {
    let emptied = std::fs::read_dir(data)
        .and_then(|l| l.collect::<io::Result<Vec<_>>>())
        .and_then(|l| {
            let keep: Vec<String> = l
                .iter()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| stays(n))
                .collect();
            snap::empty_dir(data, &keep.iter().map(String::as_str).collect::<Vec<_>>())
        });
    match emptied {
        Ok(()) => put_back(e, data, aside, before),
        Err(why) => not_put_back(e, aside, &why),
    }
}

/// What was moved from `data` into `aside` moved back, and the marks as in `before`; the
/// error to give for `e`, which stopped the restore.
fn put_back(
    e: &io::Error,
    data: &Path,
    aside: &Path,
    before: &crate::restores::Marks,
) -> io::Error {
    let back = match aside.symlink_metadata() {
        Err(gone) if gone.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => move_entries(aside, data, &|_| false).and_then(|()| std::fs::remove_dir(aside)),
    };
    match back.and_then(|()| before.put_back(data)) {
        Ok(()) => io::Error::new(
            e.kind(),
            format!(
                "{e} (nothing was restored: {} is as it was)",
                data.display()
            ),
        ),
        Err(why) => not_put_back(e, aside, &why),
    }
}

/// The error of a restore stopped by `e` whose state set aside in `aside` couldn't be put back
/// because of `why`.
fn not_put_back(e: &io::Error, aside: &Path, why: &io::Error) -> io::Error {
    io::Error::new(
        e.kind(),
        format!(
            "{e}; what was there before couldn't be put back whole ({why}): the rest of it is in \
             {}",
            aside.display()
        ),
    )
}

/// The number of the recording a file of Voice's belongs to, as text: the sound `ID.vfr`, and
/// what goes with it, `ID.…`.
fn recording_number(name: &str) -> String {
    name.split('.').next().unwrap_or_default().to_owned()
}

/// The numbers of the recordings in the folder `dir` ([`recording_number`]).
fn recording_numbers(dir: &Path) -> std::collections::HashSet<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        .map(|e| recording_number(&e.file_name().to_string_lossy()))
        .collect()
}

/// Voice's recordings in the state set aside in `aside` moved back into `data`, but those of a
/// number the snapshot has (`theirs`), or that are there already; counted in `done`. What can't
/// be moved stays, and is logged.
fn recordings_back(
    aside: &Path,
    data: &Path,
    theirs: &std::collections::HashSet<String>,
    done: &mut SnapshotRestored,
) {
    let (from, to) = (aside.join(VOICE_REC_FOLDER), data.join(VOICE_REC_FOLDER));
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        let list = match std::fs::read_dir(from.join(&folder)) {
            Ok(list) => list,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "site manager: {}: {e}",
                    from.join(&folder).display()
                ));
                continue;
            }
        };
        for e in list.flatten() {
            let rel = folder.join(e.file_name());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                folders.push(rel);
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            let sound = u64::from(name.ends_with(".vfr"));
            let at = to.join(&rel);
            let taken = at.symlink_metadata().is_ok()
                || (folder.as_os_str().is_empty() && theirs.contains(&recording_number(&name)));
            let moved = !taken
                && std::fs::create_dir_all(to.join(&folder))
                    .and_then(|()| std::fs::rename(e.path(), &at))
                    .inspect_err(|why| {
                        idn_open_protocol::log::log(&format!(
                            "site manager: {} not moved back: {why}",
                            e.path().display()
                        ));
                    })
                    .is_ok();
            if moved {
                done.recordings_kept += sound;
            } else {
                done.recordings_left += sound;
            }
        }
    }
}

/// The name `site.redb` is given once moved into Postgres (`snap::move_from_redb`).
pub(crate) const MOVED_STORE: &str = "site.redb.moved";

/// Refuses a restore into a state folder whose database was moved into Postgres (its
/// `site.redb.moved` there and no `site.redb`): the state is the database's, restored by restoring the
/// database, as the command line's `restore-snapshot` says on Postgres.
fn refuse_moved_into_postgres(data: &Path) -> io::Result<()> {
    // (A folder gone back to its own database has both: its state is the folder's.)
    if data.join(MOVED_STORE).symlink_metadata().is_ok() && !data.join("site.redb").exists() {
        return Err(idn_common::err::invalid_input(format!(
            "restore-snapshot: {} holds {MOVED_STORE}: the state is in Postgres: back up \
             and restore the database instead, then mark it restored (idn-store.md §ST.10.3)",
            data.display()
        )));
    }
    Ok(())
}

/// After any restore into the stopped Site Manager's state folder `data` (a snapshot's,
/// `restore-snapshot`, or the backup's, `restore`): its `site.redb` renewed
/// ([`renew_after_restore_store`]), and the events that waited for the database before it
/// removed (another moment's, or another site's). Returns how many tokens were voided (none without a
/// database).
pub fn renew_after_restore(data: &Path) -> io::Result<usize> {
    crate::restores::forget_late_events(data)?;
    let path = data.join("site.redb");
    if !path.exists() {
        return Ok(0);
    }
    let store = idn_store::Store::open_redb(&path)?;
    // (A stopped Site Manager's folder: no server to name its line.)
    renew_after_restore_store(&store, None)
}

/// After any restore of the Site Manager's store (its `site.redb` put back, or an
/// application's Postgres marked restored, `idn_store::Store::restored`): the store
/// gets a new stream id, every enrolment token still unused in it is voided, and the
/// site's options get a version newer than any machine holds. Returns how many tokens were
/// voided.
///
/// - The stream id: the journal's numbers go back to the restored moment, so an
///   application whose cursor came from after it would wait for numbers it already has
///   and miss the events given them anew. Another id tells it to read from the start
///   (§SC.3.4); a fresh one each time, so restoring the same snapshot twice is two streams.
/// - The tokens: one used after the snapshot comes back unused, and could enrol a second
///   machine. The application mints new ones (§SC.4.2).
/// - The options' version: machines hold those set after the backup, and pass over any
///   that aren't newer ([`crate::site_settings::renew_options_version`]).
///
/// What was voided said after `log_name` when there is one (the link server's
/// `Config::log_name`).
pub fn renew_after_restore_store(
    store: &idn_store::Store,
    log_name: Option<&str>,
) -> io::Result<usize> {
    let voided = store.write(|w| {
        // (Made here too: a Site Manager without the link component renews its store.)
        w.create_table(TOKENS)?;
        w.create_table(STREAM_META)?;
        let voided = w.retain(TOKENS, |_, v| {
            // A record that can't be read is left as it is (it can't enrol anything).
            let unused = serde_json::from_slice::<TokenRecord>(v)
                .is_ok_and(|r| r.used_by.is_none() && !r.withdrawn);
            !unused
        })?;
        let stream = idn_open_protocol::random::token_hex(16);
        w.insert(STREAM_META, "stream_id", stream.as_str())?;
        crate::site_settings::renew_options_version(w)?;
        Ok(voided as usize)
    })?;
    if voided > 0 {
        crate::link::server::log_as(
            log_name,
            &format!(
                "site manager: restored; {voided} enrolment tokens unused at the restored \
                 moment voided (mint new ones)"
            ),
        );
    }
    Ok(voided)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_being_written_or_set_aside_are_left_out() {
        let skipped = |n: &str| skipped(n, false);
        assert!(skipped("site.redb"));
        assert!(skipped("mqtt.redb"));
        assert!(skipped("mqtt.json.123.0.abc.tmp"));
        assert!(skipped("release-upload-ab.part"));
        assert!(skipped("mqtt.json.bad-1-2-3"));
        assert!(!skipped("mqtt.json"));
        assert!(!skipped("ca.key"));
        // The key the sign-ins are sealed with stays with them.
        assert!(!skipped("cloud.key"));
        // What lies in this machine's work folders.
        assert!(skipped("cloud/done.json"));
        assert!(skipped("voice/rec-store/rclone.conf"));
        // Copies of the state itself, and logs.
        assert!(skipped("backups/site-backup-a.idnsite"));
        assert!(skipped("authority/node-logs/ab/1/idn.log"));
    }

    #[test]
    fn the_authoritys_files_and_voices_recordings_are_known() {
        assert!(of_the_ca("ca.key") && of_the_ca("authority/devices.tsv"));
        assert!(!of_the_ca("files/ca.key") && !of_the_ca("voice/rec/1.vfr"));
        assert!(voice_recording("voice/rec") && voice_recording("voice/rec/1.vfr"));
        assert!(!voice_recording("voice/recent") && !voice_recording("voice/waiting.jsonl"));
    }

    /// A snapshot holds no backups and no logs, and Voice's recordings only as asked; put
    /// back over a folder, the backups lying there stay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_snapshot_holds_what_it_is_asked_to() {
        let d = idn_common::testing::TempDir::new("idn-sm-snapshot-holds");
        let (data, snaps) = (d.join("site"), d.join("snaps"));
        std::fs::create_dir_all(&snaps).unwrap();
        let put = |rel: &str| {
            let p = data.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        };
        for f in ["backups/a.idnsite", "node-logs/ab/1.log", "voice/rec/1.vfr"] {
            put(f);
        }
        std::fs::write(
            data.join("api_keys.json"),
            r#"[{"id": "k1", "created": 1}]"#,
        )
        .unwrap();
        let sm = SiteManager::start(Config {
            data_dir: data.clone(),
            snapshot_dirs: vec![snaps.clone()],
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let me = sm.clone();
        let (all, few) = (snaps.join("all"), snaps.join("few"));
        let (to_all, to_few) = (all.clone(), few.clone());
        tokio::task::spawn_blocking(move || {
            let made = me.snapshot(&to_all).unwrap();
            assert_eq!(made["voice_recordings"], true);
            assert_eq!(crate::dts::interface("Snapshot"), crate::dts::keys(&made));
            let with = SnapshotOptions {
                voice_recordings: false,
            };
            let made = me.snapshot_with(&to_few, with).unwrap();
            assert_eq!(made["voice_recordings"], false);
        })
        .await
        .unwrap();
        sm.shutdown().await;
        assert!(all.join("voice/rec/1.vfr").is_file());
        assert!(!few.join("voice/rec").exists());
        for s in [&all, &few] {
            assert!(!s.join("backups").exists() && !s.join("node-logs").exists());
        }
        // (Another folder: this one's store may still be closing.)
        let other = d.join("other");
        std::fs::create_dir_all(other.join("backups")).unwrap();
        std::fs::write(other.join("backups/b.idnsite"), b"kept").unwrap();
        std::fs::write(other.join("old.json"), b"{}").unwrap();
        restore_snapshot(&all, &other, true).unwrap();
        assert_eq!(
            std::fs::read(other.join("backups/b.idnsite")).unwrap(),
            b"kept"
        );
        assert!(!other.join("old.json").exists());
        // Its API keys switched off, its login tokens at the next start.
        let keys: serde_json::Value =
            serde_json::from_slice(&std::fs::read(other.join("api_keys.json")).unwrap()).unwrap();
        assert_eq!(keys[0]["revoked"], true);
        assert!(other.join("logins-off.pending").exists());
        // Its marks gone; cut off partway, they stay, and the folder is no site until then.
        assert!(!other.join(crate::restores::UNDER_WAY).exists());
        assert!(!other.join(crate::restores::RENEW).exists());
        put_snapshot(&all, &other, true, "").unwrap();
        assert!(crate::restores::refuse_under_way(&other).is_err());
        let again = SiteManager::start(Config {
            data_dir: other.clone(),
            ..Default::default()
        });
        assert!(again.await.is_err());
        crate::restores::restore_ends(&other).unwrap();
        assert!(other.join("voice/rec/1.vfr").is_file());
    }

    /// A small snapshot in `d` and a state folder with a site in it: both folders.
    fn snapshot_and_state(d: &Path) -> (PathBuf, PathBuf) {
        let (from, data) = (d.join("snapshot"), d.join("site"));
        let put = idn_common::testing::put_file;
        put(&from, MANIFEST, r#"{"stream":"0123"}"#, None);
        put(&from, "ca.key", "the snapshot's", None);
        put(&from, "voice/rec/7.vfr", "seven of the snapshot", None);
        put(&data, "ca.key", "the present one", None);
        put(&data, "old.json", "{}", None);
        put(&data, "backups/a.idnsite", "kept", None);
        put(&data, "voice/rec/7.vfr", "seven", None);
        put(&data, "voice/rec/8.vfr", "eight", None);
        put(&data, "voice/rec/8.json", "its note", None);
        put(&data, "voice/rec/unlisted/3.vfr", "three", None);
        (from, data)
    }

    /// The state a snapshot takes the place of is set aside, not deleted, and the recordings
    /// the snapshot doesn't hold stay where they were.
    #[test]
    fn a_restore_keeps_the_state_before_it_and_the_recordings() {
        let d = idn_common::testing::TempDir::new("idn-sm-restore-aside");
        let (from, data) = snapshot_and_state(&d);
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
        let done = put_snapshot(&from, &data, true, "").unwrap();
        assert_eq!((done.files, done.recordings_kept), (2, 2));
        assert_eq!(done.recordings_left, 1);
        let aside = done.set_aside.clone().unwrap();
        assert!(done.said()[1].contains(&aside.display().to_string()));
        assert_eq!(read(data.join("ca.key")), "the snapshot's");
        assert!(!data.join("old.json").exists());
        assert_eq!(read(data.join("backups/a.idnsite")), "kept");
        let rec = data.join("voice/rec");
        assert_eq!(read(rec.join("7.vfr")), "seven of the snapshot");
        assert_eq!(read(rec.join("8.vfr")), "eight");
        assert_eq!(read(rec.join("8.json")), "its note");
        assert_eq!(read(rec.join("unlisted/3.vfr")), "three");
        assert_eq!(read(aside.join("ca.key")), "the present one");
        assert_eq!(read(aside.join("voice/rec/7.vfr")), "seven");
        assert!(aside.join("old.json").exists());
        // In no backup and no snapshot.
        assert!(skipped(aside.file_name().unwrap().to_str().unwrap(), false));
        // Cut off here (its mark still there) and run again: what the first one set aside is
        // left alone, and its recordings come back though the cut-off one had moved none.
        std::fs::rename(rec.join("8.vfr"), aside.join("voice/rec/8.vfr")).unwrap();
        let again = put_snapshot(&from, &data, true, "").unwrap();
        assert_eq!(read(rec.join("8.vfr")), "eight");
        assert_eq!(read(rec.join("8.json")), "its note");
        assert_eq!(read(rec.join("unlisted/3.vfr")), "three");
        assert_ne!(again.set_aside.unwrap(), aside);
        assert_eq!(read(aside.join("ca.key")), "the present one");
        let e = crate::restores::refuse_under_way(&data).unwrap_err();
        assert!(e.to_string().contains(crate::restores::BEFORE), "{e}");
    }

    /// A snapshot that can't be copied whole leaves the folder as it was, with no mark.
    #[cfg(unix)]
    #[test]
    fn a_restore_that_fails_puts_the_state_back() {
        use std::os::unix::ffi::OsStrExt as _;
        let d = idn_common::testing::TempDir::new("idn-sm-restore-undone");
        let (from, data) = snapshot_and_state(&d);
        // (A name no copy takes: the copy fails there, for any user.)
        let odd = std::ffi::OsStr::from_bytes(b"zz\xff");
        if std::fs::write(from.join(odd), b"x").is_err() {
            return;
        }
        let list = |dir: &Path| {
            let mut all: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            all.sort();
            all
        };
        let before = list(&data);
        let e = put_snapshot(&from, &data, true, "").unwrap_err();
        assert!(e.to_string().contains("as it was"), "{e}");
        assert_eq!(list(&data), before);
        assert_eq!(
            std::fs::read(data.join("ca.key")).unwrap(),
            b"the present one"
        );
        assert_eq!(
            std::fs::read(data.join("voice/rec/7.vfr")).unwrap(),
            b"seven"
        );
        crate::restores::refuse_under_way(&data).unwrap();
    }

    /// Voice's open database is left to its consistent copy; closed, its file is copied.
    #[test]
    fn voice_database_left_to_its_copy_while_open() {
        assert!(skipped("voice/voice.redb", true));
        assert!(!skipped("voice/voice.redb", false));
        assert!(!skipped("voice.redb", true));
        // Its copy's temporary file is never in a snapshot.
        assert!(skipped("voice/voice-backup-0123abcd.redb.part", true));
    }

    /// A folder whose database was moved into Postgres is refused, `replace` or not, and
    /// nothing in it is touched.
    #[test]
    fn a_folder_moved_into_postgres_is_refused() {
        let root = std::env::temp_dir().join(format!(
            "idn-sm-restore-moved-{}",
            idn_open_protocol::random::token_hex(8)
        ));
        let (from, data) = (root.join("snapshot"), root.join("site"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(from.join(MANIFEST), br#"{"stream":"0123"}"#).unwrap();
        std::fs::write(from.join("settings.json"), b"{}").unwrap();
        std::fs::write(data.join(MOVED_STORE), b"moved").unwrap();
        std::fs::write(data.join("ca.key"), b"kept").unwrap();
        for replace in [false, true] {
            let e = restore_snapshot(&from, &data, replace).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
            assert!(e.to_string().contains("restore the database"), "{e}");
        }
        assert_eq!(std::fs::read(data.join("ca.key")).unwrap(), b"kept");
        assert!(data.join(MOVED_STORE).is_file());
        assert!(!data.join("settings.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
