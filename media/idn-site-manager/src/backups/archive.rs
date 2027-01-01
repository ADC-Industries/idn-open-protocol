//! The site backup itself: made of the Site Manager's folder with its stores, and staged to take
//! its place at the next start.

use super::*;
use idn_cloud::site_names::PREFIX;

/// The database's file in the Site Manager's folder: in a backup as a consistent copy of
/// the open store, not the file as it is written ([`make`]).
const STORE_FILE: &str = "site.redb";

/// Voice's database in the Site Manager's folder (`voice/voice.redb`): in a backup as a
/// consistent copy of the open store while Voice runs.
const VOICE_STORE_FILE: &str = "voice/voice.redb";

/// Whether the Site Manager of `dir` keeps its state in Postgres (its running store's, else
/// `IDN_STORE` as set).
pub(crate) fn on_postgres(dir: &Path) -> bool {
    match crate::files::store_of(dir) {
        Some(s) => s.is_postgres(),
        None => idn_store::Backend::env_is_postgres(),
    }
}

/// Refuses a site backup or restore (§SM.8) when the state is in Postgres: the folder then
/// isn't the state; the application backs up and restores its database and marks it
/// restored (idn-store.md §ST.10.3), as the command line's `backup` and `restore` say.
pub(crate) fn only_on_redb(dir: &Path, what: &str) -> io::Result<()> {
    if on_postgres(dir) {
        return Err(Code::Conflict.io_as(
            io::ErrorKind::InvalidInput,
            format_args!(
                "{what}: the state is in Postgres (IDN_STORE): back up and restore the database \
                 instead, then mark it restored (idn-store.md §ST.10.3)"
            ),
        ));
    }
    Ok(())
}

/// A site's backup of `dir` (§SM.8), but `skip`'s names: the folder's files and, while its
/// Site Manager runs, a consistent copy of its store as `site.redb`
/// (`link::server::sidecar::backup_copy`: the audit left out) and of Voice's as
/// `voice/voice.redb`. Refused on Postgres ([`only_on_redb`]).
pub(crate) fn make(dir: &Path, skip: &[&str], passphrase: &str) -> io::Result<Vec<u8>> {
    only_on_redb(dir, "backup")?;
    let mut skip = skip.to_vec();
    let mut extra = Vec::new();
    if let Some(store) = crate::files::store_of(dir) {
        skip.push(STORE_FILE);
        extra.push((
            STORE_FILE.to_owned(),
            crate::link::server::sidecar::backup_copy(&store, dir)?,
        ));
    }
    voice_copy(dir, &mut skip, &mut extra)?;
    idn_open_protocol::backup::make_with(dir, "site-manager", &skip, &extra, passphrase)
}

/// Voice's store in a backup of `dir`: its copy among `extra`, or its file as it lies there; or
/// neither, which the log says.
fn voice_copy(
    dir: &Path,
    skip: &mut Vec<&str>,
    extra: &mut Vec<(String, Vec<u8>)>,
) -> io::Result<()> {
    match voice_store(&dir.join("voice"))? {
        VoiceStore::AsItIs => {}
        VoiceStore::Copy(b) => extra.push((VOICE_STORE_FILE.to_owned(), b)),
        VoiceStore::LeftOut => {
            skip.push(VOICE_STORE_FILE);
            idn_open_protocol::log::log(&format!("site manager: backup: {VOICE_LEFT_OUT}"));
        }
    }
    Ok(())
}

/// A site's backup staged to take the Site Manager's place at its next start
/// ([`Handle::stage_restore`](crate::host::Handle::stage_restore)). Read as its manifest too.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Staged {
    /// What the backup holds.
    pub backup: idn_open_protocol::backup::Manifest,
    /// What to stop before that start, in words: a Voice server in a program of its own runs on
    /// the folder, and while it does the start is refused (`in_use`). `None`: nothing.
    pub stop_first: Option<String>,
}

impl std::ops::Deref for Staged {
    type Target = idn_open_protocol::backup::Manifest;

    fn deref(&self) -> &Self::Target {
        &self.backup
    }
}

impl Staged {
    /// [`stop_first`](Self::stop_first) as the end of a log line that says to restart.
    pub(crate) fn but_first(&self) -> String {
        let first = self.stop_first.as_ref();
        first.map_or(String::new(), |why| format!("; {why}"))
    }
}

/// Said of a backup staged while a Voice server of its own runs on the folder.
const STOP_VOICE_FIRST: &str = "the Voice server (idn-voice-server) runs on this folder: stop it before the restart, which is \
     refused (in_use) while it runs, and start it again after";

/// A site's backup `data` staged in the Site Manager's folder `dir` to take its place at
/// the next start (§SM.8), with the site's machine list as it is now where the Site
/// Manager keeps it, and what the person restoring keeps of the backup's keys and tokens.
pub(crate) fn stage(
    dir: &Path,
    data: &[u8],
    passphrase: &str,
    keep_api_keys: bool,
    keep_login_tokens: bool,
) -> io::Result<Staged> {
    let (m, files) = idn_open_protocol::backup::open(data, passphrase)?;
    if m.kind != "site-manager" {
        return Err(io::Error::other(format!(
            "a backup of {:?}, not of a Site Manager",
            m.kind
        )));
    }
    let devices = crate::site_lists::devices_now(dir)?;
    idn_open_protocol::backup::stage_with(&files, dir, &others(dir, &devices))?;
    let note = crate::tokens::restore_note(keep_api_keys, keep_login_tokens);
    // (Which backup it is: told if it can't be put in place.)
    let from = format!("the backup of {}, made by {}", m.created, m.build);
    if let Err(e) = idn_open_protocol::backup::stage_note(dir, &note)
        .and_then(|()| idn_open_protocol::backup::stage_from(dir, &from))
    {
        // (Said to have failed: not put in place at the next start without that choice.)
        let _ = idn_open_protocol::backup::unstage(dir);
        return Err(e);
    }
    // (The program's own lock says it: Voice's store is open in this process too, where Voice
    // runs here, and then the stop closes it.)
    let stop_first = idn_voice_server::runs_on(dir).then(|| STOP_VOICE_FIRST.to_owned());
    Ok(Staged {
        backup: m,
        stop_first,
    })
}

/// The storage locations of the Site Manager in `dir` put into the list of the restore
/// staged there, just before that takes its place ([`crate::site_lists::apply_staged`]): so
/// one entered or changed at any time before the restart is kept. Of two with one id the one
/// here wins where its sign-in can be opened: it is the newer, and the backup's is mostly
/// sealed with another machine's key. One that is only here, or only there, is kept too.
pub(crate) fn keep_locations(dir: &Path) -> io::Result<()> {
    use idn_storage::locations::{FILE, Locations};
    let staged = dir.join(idn_open_protocol::backup::STAGED);
    if !staged.is_dir() {
        return Ok(());
    }
    let list_of = |file: &Path| -> io::Result<Vec<serde_json::Value>> {
        let v = idn_common::fsutil::load_json::<serde_json::Value>(file)?.unwrap_or_default();
        Ok(v["locations"].as_array().cloned().unwrap_or_default())
    };
    let ours = list_of(&dir.join(FILE))?;
    if ours.is_empty() {
        return Ok(());
    }
    let theirs = list_of(&staged.join(FILE))?;
    let opened = Locations::load(dir);
    let opens = |id: &serde_json::Value| {
        id.as_str()
            .and_then(|id| opened.listed(id))
            .is_some_and(|l| l.location.is_ok())
    };
    let has =
        |list: &[serde_json::Value], id: &serde_json::Value| list.iter().any(|l| l["id"] == *id);
    let mut all: Vec<serde_json::Value> = ours
        .into_iter()
        .filter(|l| opens(&l["id"]) || !has(&theirs, &l["id"]))
        .collect();
    for l in theirs {
        if !has(&all, &l["id"]) {
            all.push(l);
        }
    }
    let text = serde_json::to_vec_pretty(&serde_json::json!({ "locations": all }))
        .map_err(io::Error::other)?;
    idn_common::fsutil::write_private(&staged.join(FILE), &text)
}

/// A stopped Site Manager's backup of `dir` (the command line's `backup`): as [`make`],
/// its closed `site.redb` copied table by table so the audit is left out (§SM.3.3). (Its Voice
/// server may run on.)
pub(crate) fn make_stopped(dir: &Path, skip: &[&str], passphrase: &str) -> io::Result<Vec<u8>> {
    only_on_redb(dir, "backup")?;
    let mut skip = skip.to_vec();
    let mut extra = Vec::new();
    let file = dir.join(STORE_FILE);
    if file.is_file() {
        skip.push(STORE_FILE);
        let store = idn_store::Store::open_redb(&file)?;
        extra.push((
            STORE_FILE.to_owned(),
            crate::link::server::sidecar::backup_copy(&store, dir)?,
        ));
    }
    voice_copy(dir, &mut skip, &mut extra)?;
    idn_open_protocol::backup::make_with(dir, "site-manager", &skip, &extra, passphrase)
}

/// What a copy of the site has of Voice's store (its redb file in Voice's folder).
pub(crate) enum VoiceStore {
    /// The file as it lies there: nobody has it open, or there is none.
    AsItIs,
    /// These bytes in its place: a consistent copy of the open store.
    Copy(Vec<u8>),
    /// Nothing: a Voice server has it open and gives no copy of it now, and the file as it is
    /// written is none.
    LeftOut,
}

/// The longest a Voice server is waited for with a copy of its store.
const VOICE_SERVER_WITHIN: std::time::Duration = std::time::Duration::from_secs(55);

/// Voice's store in Voice's folder `vdir` for a backup or a snapshot: copied here while Voice
/// runs in this process, by its server while one runs there. Copies are made through a file
/// of their own in `vdir` (`.part`: never in a backup or a snapshot), removed after.
pub(crate) fn voice_store(vdir: &Path) -> io::Result<VoiceStore> {
    use idn_voice_server::{asks, wire};
    if let Some(v) = crate::files::voice_store_of(vdir) {
        return if v.is_postgres() {
            Ok(VoiceStore::AsItIs)
        } else {
            copied(&v, vdir)
        };
    }
    let file = vdir.join("voice.redb");
    if !vdir.join(wire::SERVER_FILE).exists() || !file.exists() {
        return Ok(VoiceStore::AsItIs);
    }
    let way = wire::Loopback::to_server(vdir);
    match asks::Server::new(&way, VOICE_SERVER_WITHIN).store(vdir) {
        Ok(Some(bytes)) => Ok(VoiceStore::Copy(bytes)),
        Ok(None) => Ok(VoiceStore::AsItIs),
        // (It was killed, or its Voice doesn't run: the file is nobody's then, and can be
        // opened here.)
        Err(_) => match idn_store::Store::open_redb(&file) {
            Ok(v) => copied(&v, vdir),
            Err(_) => Ok(VoiceStore::LeftOut),
        },
    }
}

fn copied(v: &idn_store::Store, vdir: &Path) -> io::Result<VoiceStore> {
    let path = idn_voice_server::asks::copy_store(v, vdir)?;
    let bytes = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    bytes.map(VoiceStore::Copy)
}

/// What is said of a copy of the site without Voice's store.
pub(crate) const VOICE_LEFT_OUT: &str = "Voice's messages, settings and recordings' entries are not in it: the Voice server didn't \
     give a copy of its store (is it running?)";

/// Removes the copies of the stores and the backups that a stop or a crash left half made in
/// the Site Manager's folder `dir` (a store's copy there isn't sealed). At the start, with
/// the store open: none is being made then, by a command line either, as that needs the
/// store too.
pub(crate) fn sweep_half_made(dir: &Path) {
    let places = [
        (dir.to_path_buf(), PREFIX, ".redb.part"),
        (dir.join("voice"), "voice-backup-", ".redb.part"),
        (dir.join(DEFAULT_FOLDER), PREFIX, ".idnsite.part"),
    ];
    for (folder, start, end) in places {
        for e in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(start)
                && name.ends_with(end)
                && e.file_type().is_ok_and(|t| t.is_file())
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the names of half-made copies and backups go at the start.
    #[test]
    fn half_made_backups_are_swept() {
        let d = idn_common::testing::TempDir::new("idn-sm-half-made");
        let gone = [
            "site-backup-0123abcd.redb.part",
            "voice/voice-backup-0123abcd.redb.part",
            "backups/site-backup-host-ab-20260101-000000.idnsite.part",
        ];
        let stay = [
            "site.redb",
            "site-backup-0123abcd.redb",
            "voice/voice.redb",
            "voice/r1.part",
            "backups/site-backup-host-ab-20260101-000000.idnsite",
        ];
        for n in gone.iter().chain(&stay) {
            let p = d.join(n);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"x").unwrap();
        }
        sweep_half_made(d.path());
        assert!(gone.iter().all(|n| !d.join(n).exists()));
        assert!(stay.iter().all(|n| d.join(n).exists()));
    }

    /// What this machine can open wins over the backup's of the same id; one it can't gives
    /// way; the rest of both lists is kept.
    #[test]
    fn the_locations_here_go_into_the_staged_site() {
        use idn_storage::{Location, Locations, SITE_MANAGER, locations::FILE};
        let location = |id: &str, name: &str, key: &str| {
            Location::from_call(
                &serde_json::json!({"id": id, "name": name, "remote": {"kind": "s3",
                    "endpoint": "https://s3.lan", "access_key": "AKIDEXAMPLE1234",
                    "secret_key": key, "bucket": "idn"}}),
                SITE_MANAGER,
            )
            .unwrap()
        };
        let d = idn_common::testing::TempDir::new("idn-sm-staged-locations");
        let staged = d.join(idn_open_protocol::backup::STAGED);
        // Nothing staged: nothing made.
        keep_locations(d.path()).unwrap();
        assert!(!staged.exists());
        std::fs::create_dir_all(&staged).unwrap();
        // None here: the backup's list is left as it is.
        keep_locations(d.path()).unwrap();
        assert!(!staged.join(FILE).exists());
        // (The lost machine's, sealed with its own key.)
        let lost = idn_common::testing::TempDir::new("idn-sm-lost-locations");
        let theirs = Locations::load(lost.path());
        for (id, name) in [("loc-a", "Store"), ("loc-b", "Second"), ("loc-c", "Third")] {
            theirs.add(location(id, name, "old")).unwrap();
        }
        std::fs::copy(lost.join(FILE), staged.join(FILE)).unwrap();
        let ours = Locations::load(d.path());
        ours.add(location("loc-a", "Store", "new")).unwrap();
        ours.add(location("loc-new", "New", "new")).unwrap();
        ours.add(location("loc-c", "Old name", "new")).unwrap();
        // (One here that can't be opened any more.)
        let mut v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(d.join(FILE)).unwrap()).unwrap();
        v["locations"][2]["sealed"] = "bm90IG91cnM=".into();
        std::fs::write(d.join(FILE), v.to_string()).unwrap();
        // (Twice: a start cut short does it again.)
        keep_locations(d.path()).unwrap();
        keep_locations(d.path()).unwrap();
        // The restart: the staged files over this folder's.
        std::fs::copy(staged.join(FILE), d.join(FILE)).unwrap();
        let now = Locations::load(d.path());
        assert_eq!(now.list().len(), 4);
        for (id, name) in [("loc-a", "Store"), ("loc-new", "New")] {
            assert_eq!(now.get(id).unwrap(), location(id, name, "new"));
        }
        assert!(now.listed("loc-b").is_some_and(|l| l.location.is_err()));
        assert!(now.listed("loc-c").is_some_and(|l| l.name == "Third"));
    }

    /// A backup made while Voice runs has Voice's store whole, once: a copy of the open
    /// store with what is in it, and nothing of the making left in the folder.
    #[test]
    fn a_backup_has_the_store_of_a_voice_that_runs() {
        let d = idn_common::testing::TempDir::new("idn-sm-backup-voice");
        let vdir = d.join("voice");
        std::fs::create_dir_all(&vdir).unwrap();
        let kv = idn_store::Store::open_redb(&vdir.join("voice.redb")).unwrap();
        let voice = idn_voice::store::Store::open_store(kv.clone(), None).unwrap();
        let kept = crate::files::keep_voice_store(&vdir, &kv);
        for i in 0..3 {
            voice
                .add_message("c:1", "ann", &format!("m{i}"), i)
                .unwrap();
        }
        assert_eq!(voice.history("c:1", 10).unwrap().len(), 3);
        let b = make(&d, &crate::backup_skip(), "a-backup-passphrase").unwrap();
        let left: Vec<_> = std::fs::read_dir(&vdir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|n| n.to_string_lossy().contains("voice-backup-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let (m, files) = idn_open_protocol::backup::open(&b, "a-backup-passphrase").unwrap();
        assert_eq!(m.kind, "site-manager");
        let mut copies = files.iter().filter(|(n, _)| n == VOICE_STORE_FILE);
        let (_, bytes) = copies.next().expect("Voice's store in the backup");
        assert!(copies.next().is_none());
        let restored = d.join("restored");
        std::fs::create_dir_all(&restored).unwrap();
        std::fs::write(restored.join("voice.redb"), bytes).unwrap();
        let again = idn_voice::store::Store::open(&restored, None).unwrap();
        let texts: Vec<String> = again
            .history("c:1", 10)
            .unwrap()
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(texts, ["m0", "m1", "m2"]);
        // (Voice stopped: nothing to copy from.)
        drop(kept);
        assert!(matches!(voice_store(&vdir), Ok(VoiceStore::AsItIs)));
        // A Voice server has it open and doesn't answer: left out, not copied as it is
        // written; killed, its file is read here.
        std::fs::write(vdir.join(idn_voice_server::wire::SERVER_FILE), b"{}").unwrap();
        assert!(matches!(voice_store(&vdir), Ok(VoiceStore::LeftOut)));
        let closed = kv.probe();
        drop((voice, kv));
        idn_common::testing::wait_for("closed", std::time::Duration::from_secs(20), || {
            closed.is_closed()
        });
        assert!(matches!(voice_store(&vdir), Ok(VoiceStore::Copy(_))));
    }
}
