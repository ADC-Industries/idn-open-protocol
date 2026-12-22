//! Snapshots of the state folder while the Site Manager runs (sidecar §SC.4): the
//! database copied table by table inside one read transaction (one moment, however long
//! the copy takes), then the site CA's folder and the other files, each written whole when
//! it changes. Written beside the target and renamed when complete
//! (`idn_store::snapshot::write_new_dir`), so a half-written snapshot is never taken for
//! one. What is the Site Manager's own here: which folders may hold snapshots, the files
//! left out, the manifest, the tables listed, and what a restore renews.

use super::*;
use idn_store::snapshot as snap;
use std::path::Path;

/// What every snapshot holds about itself.
const MANIFEST: &str = "snapshot.json";

/// Voice's folder and its database's file name in it.
const VOICE_DIR: &str = "voice";
const VOICE_STORE: &str = "voice.redb";

/// Files never copied (`depth` 0: the state folder's own entries): the MQTT broker's
/// database (its sessions; the sidecar has none), the database (copied by its tables),
/// Voice's open database when `voice_open` (copied by its tables too), databases moved
/// into Postgres (`*.redb.moved`), and files being written or set aside.
fn skipped(name: &str, depth: usize, voice_open: bool) -> bool {
    name == "site.redb"
        || (voice_open && depth == 1 && name == VOICE_STORE)
        || name == "mqtt.redb"
        || name.ends_with(".redb.moved")
        || name.ends_with(".tmp")
        || name.ends_with(".part")
        || name.contains(".bad-")
        || name.starts_with(".partial")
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
            self.snapshot_into(&data, partial)
        })?;
        self.log(&format!(
            "site manager: snapshot written to {}",
            target.display()
        ));
        s["path"] = target.display().to_string().into();
        Ok(s)
    }

    fn snapshot_into(&self, data: &Path, out: &Path) -> io::Result<serde_json::Value> {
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
        let voice = crate::backups::voice_store_copy(&self.data_dir().join(VOICE_DIR))?;
        let voice_open = voice.is_some();
        let log_name = self.log_name();
        let (mut files, mut bytes) = snap::copy_dir(
            data,
            out,
            &|n: &str, depth: usize| skipped(n, depth, voice_open),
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
    &SEEN,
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
/// move cut off partway is refused at the next start). Returns the rows copied, `None` when there was nothing to move.
pub fn move_redb_into(store: &Store, data: &Path) -> io::Result<Option<u64>> {
    snap::move_from_redb(store, &data.join("site.redb"), SNAPSHOT_TABLES)
}

/// Puts a snapshot back into a stopped Site Manager's state folder `data` (empty, or
/// emptied first with `replace`): every file of it, the manifest checked first. Returns
/// how many files were copied. The Site Manager then starts as usual (§SC.4.2).
///
/// Refused, the folder left as it is: while a Site Manager runs on it (in this process
/// or another), and when its database was moved into Postgres (`site.redb.moved`), whose
/// state is restored by restoring the database.
pub fn restore_snapshot(from: &Path, data: &Path, replace: bool) -> io::Result<u64> {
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
        return Err(err(
            "stop the Site Manager first (it runs on this folder in this process)",
        ));
    }
    for file in ["site.redb", "mqtt.redb"] {
        snap::ensure_closed(&data.join(file))
            .map_err(|e| err(format!("stop the Site Manager first ({file}: {e})")))?;
    }
    // A folder whose database was moved into Postgres isn't the state: the snapshot's
    // database would never reach the store, and the folder's files come back from the
    // store at the next start.
    refuse_moved_into_postgres(data)?;
    if !snap::is_empty_dir(data)? {
        if !replace {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} isn't empty (restore-snapshot … --replace)",
                    data.display()
                ),
            ));
        }
        snap::empty_dir(data)?;
    }
    // The database too at the top (the snapshot's own copy, made by the snapshot), not the
    // manifest; below, what a snapshot never copies.
    let (files, _) = snap::copy_dir(
        from,
        data,
        &|n: &str, depth: usize| {
            // (Voice's database in a snapshot is its consistent copy: put back.)
            if depth == 0 {
                n == MANIFEST
            } else {
                skipped(n, depth, false)
            }
        },
        None,
    )?;
    renew_after_restore(data)?;
    Ok(files)
}

/// The name `site.redb` is given once moved into Postgres (`snap::move_from_redb`).
const MOVED_STORE: &str = "site.redb.moved";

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
/// ([`renew_after_restore_store`]). Returns how many tokens were voided (none without a
/// database).
pub fn renew_after_restore(data: &Path) -> io::Result<usize> {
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
            let unused =
                serde_json::from_slice::<TokenRecord>(v).is_ok_and(|r| r.used_by.is_none());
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
        let skipped = |n: &str| skipped(n, 0, false);
        assert!(skipped("site.redb"));
        assert!(skipped("mqtt.redb"));
        assert!(skipped("mqtt.json.123.0.abc.tmp"));
        assert!(skipped("release-upload-ab.part"));
        assert!(skipped("mqtt.json.bad-1-2-3"));
        assert!(!skipped("mqtt.json"));
        assert!(!skipped("ca.key"));
    }

    /// Voice's open database is left to its consistent copy; closed, its file is copied.
    #[test]
    fn voice_database_left_to_its_copy_while_open() {
        assert!(skipped("voice.redb", 1, true));
        assert!(!skipped("voice.redb", 1, false));
        assert!(!skipped("voice.redb", 0, true));
        // Its copy's temporary file is never in a snapshot.
        assert!(skipped("voice-backup-0123abcd.redb.part", 1, true));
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
