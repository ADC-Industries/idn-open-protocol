//! A restore into an open media library ([`LibraryHost`]): what it replaces goes to the
//! library's trash, a file comes in at a place free among the library's items, and the
//! copy's items and recordings come back as themselves (their ids, titles, tags,
//! programs' data and sets) from the index the copy carries, with their transcripts,
//! thumbnails, preview copies and facts. The rest of the library's own folder is not
//! restored: the open library writes it.

use super::{Host, Mode, Plain};
use idn_common::code::Refusal;
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use idn_library::{recording, transcripts};
use idn_open_protocol::state_table::library_own;
use idn_rclone::path::under;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// What a restore of a library leaves out, beside what its backup leaves out: the
/// library's own folder ([`idn_open_protocol::state_table::library_own`]: its index, trash
/// and what it keeps per item), which the open library writes itself (what the copy keeps
/// there per item comes back with the items all the same: [`Host::side_files`]); each
/// recording being written in `library` now (one being made is neither fetched over nor
/// put aside); a switcher's recordings while the library's backup leaves them out (the copy
/// not having them says nothing of them); and the places of its archived items (their files are in the library's
/// bucket, not here), but not an archived recording an earlier restore still owes files of
/// (`owed`: [`owed_file`](super::owed_file)): its small files come with this one, nor another
/// item of an earlier restore's copy whose file it still owes (only in the bucket until it
/// comes, [`LibraryServer::archived_from_copy`]). Asked as a
/// restore begins, which is refused when what is owed can't be read now. Of a damaged list
/// nothing is known: of each archived recording only what is here already and its sound
/// files are left out then, so what is missing comes ([`unknown_owed`]).
pub fn library_skips(library: &LibraryServer, owed: &Path) -> io::Result<Vec<String>> {
    let mut rules: Vec<String> = library_own().into_iter().map(str::to_owned).collect();
    rules.extend(idn_library::recording::growing_excludes(library.dir()));
    rules.extend(library.backup_excludes());
    let Some(owed) = super::owed::owed_before(owed)? else {
        rules.extend(unknown_owed(library));
        return Ok(rules);
    };
    let owed: Vec<String> = owed
        .iter()
        .map(|p| format!("/{}", recording::glob_escaped(p)))
        .collect();
    let from_copy = library.archived_from_copy();
    let owes = |place: &str| match place.strip_suffix("**") {
        Some(folder) => owed.iter().any(|p| p.starts_with(folder)),
        None => owed.iter().any(|p| p == place) && from_copy.iter().any(|p| p == place),
    };
    rules.extend(library.archived_places().into_iter().filter(|p| !owes(p)));
    Ok(rules)
}

/// The rules for the archived items when it isn't known what an earlier restore still owes
/// of them: their places, but of a recording its files that are here and its sound files
/// (in the bucket), one by one. (Left out whole, its small files not yet back were in no
/// list, and the next copy took them for deleted.) Above [`OWED_EACH`](super::owed::OWED_EACH)
/// such rules, or when a folder can't be listed, the recordings left are left out whole.
fn unknown_owed(library: &LibraryServer) -> Vec<String> {
    let escaped = recording::glob_escaped;
    let mut recordings: HashMap<String, (String, Vec<String>)> = library
        .archived_recordings()
        .into_iter()
        .map(|(path, files)| (format!("/{}/**", escaped(&path)), (path, files)))
        .collect();
    let mut left = super::owed::OWED_EACH;
    let mut rules = Vec::new();
    for place in library.archived_places() {
        let Some((path, files)) = recordings.remove(&place) else {
            rules.push(place);
            continue;
        };
        let mut skip: BTreeSet<String> = files.into_iter().collect();
        let listed = files_below(&under(library.dir(), &path), "", &mut skip);
        if listed.is_err() || skip.len() > left {
            rules.push(place);
            continue;
        }
        left -= skip.len();
        rules.extend(
            skip.iter()
                .map(|f| format!("/{}/{}", escaped(&path), escaped(f))),
        );
    }
    rules
}

/// The paths of the files in folder `dir` and those below it, each after `at`; none where
/// there is no such folder. Links aren't followed.
fn files_below(dir: &Path, at: &str, out: &mut BTreeSet<String>) -> io::Result<()> {
    let list = match std::fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        list => list?,
    };
    for e in list {
        let e = e?;
        let path = format!("{at}{}", e.file_name().to_string_lossy());
        if e.file_type()?.is_dir() {
            files_below(&e.path(), &format!("{path}/"), out)?;
        } else {
            out.insert(path);
        }
    }
    Ok(())
}

/// The library's refusal `why` as an error with its code.
fn refused(why: String) -> io::Error {
    let r = Refusal::from(why);
    r.code.io(r.text)
}

/// The open library a restore is made into.
pub struct LibraryHost<'a> {
    library: &'a LibraryServer,
    /// Who the trash says deleted what the restore put aside.
    by: String,
    /// For a file the library has no item for.
    plain: Plain,
    /// The copy's archived items not listed, for what is at their place or in the trash
    /// here ([`Host::left`]).
    left: Mutex<Vec<String>>,
    /// Files with no item were put aside since the library last looked at its folder.
    moved_plain: AtomicBool,
}

impl<'a> LibraryHost<'a> {
    /// For `library`, in a restore begun now by `by`.
    pub fn new(library: &'a LibraryServer, by: &str) -> LibraryHost<'a> {
        library.coming_clear();
        LibraryHost {
            library,
            by: by.to_owned(),
            plain: Plain::new(library.dir()),
            left: Mutex::default(),
            moved_plain: AtomicBool::new(false),
        }
    }

    /// Refused before anything is changed when less than `keep` bytes would be left free
    /// ([`Host::room`]).
    pub fn keeping_free(mut self, keep: u64) -> LibraryHost<'a> {
        self.plain.keep_free = Some(keep);
        self
    }

    /// Asked for at `asked` (Unix seconds): see [`Plain::asked_at`].
    pub fn asked_at(mut self, asked: u64) -> LibraryHost<'a> {
        self.plain.asked = Some(asked);
        self
    }
}

impl Drop for LibraryHost<'_> {
    /// However the restore ended, nothing is listed as coming after it.
    fn drop(&mut self) {
        self.library.coming_end();
    }
}

impl Host for LibraryHost<'_> {
    fn aside(&self, path: &str, coming: bool) -> io::Result<()> {
        self.aside_all(&[(path, coming)]).remove(0)
    }

    /// The folder looked at once, so every file here has its item before the first is put
    /// aside. (It was looked at again for each file with no item: every file of every
    /// recording.)
    fn putting_aside(&self) {
        self.library.rescan();
    }

    /// Each item at its path to the trash; when the copy's file takes its place, only its
    /// file (under an id of its own), the item kept for the file coming. The library's
    /// index is written once for them all. A file the library has no item for is put aside
    /// as in a plain folder; one gone already (an item attached to another goes to the trash
    /// with it) is done.
    fn aside_all(&self, files: &[(&str, bool)]) -> Vec<io::Result<()>> {
        let took = self.library.put_aside_all(files, &self.by);
        files
            .iter()
            .zip(took)
            .map(|((path, coming), took)| {
                if let Some(r) = took {
                    return r.map_err(io::Error::other);
                }
                let gone = under(self.library.dir(), path)
                    .symlink_metadata()
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound);
                if gone {
                    return Ok(());
                }
                self.moved_plain.store(true, Ordering::Relaxed);
                self.plain.aside(path, *coming)
            })
            .collect()
    }

    fn in_use(&self, path: &str) -> Option<String> {
        self.plain.in_use(path)
    }

    fn free(&self, path: &str) -> String {
        self.library.free_place_for(path)
    }

    fn room(&self, need: u64) -> io::Result<()> {
        self.plain.room(need)
    }

    /// The copy's items listed at once, before their files are here.
    fn coming(&self, files: &[(String, u64)]) -> io::Result<()> {
        self.library.coming_begin(files).map_err(refused)
    }

    fn arriving(&self, path: &str, here: Option<u64>) {
        self.library.coming_arriving(path, here);
    }

    fn fetched(&self, path: &str) {
        self.library.coming_fetched(path);
    }

    fn turns(&self) -> u64 {
        self.library.coming_said()
    }

    fn turn(&self, path: &str) -> usize {
        self.library.coming_turn(path)
    }

    /// The copy's items expected back at the places their files come in at, its archived
    /// ones listed at once, archived as they were (no file comes for them), as those with a
    /// copy in the bucket whose files the copy doesn't have, its sets
    /// taken in (in place of those here when replacing): the time each file must have.
    fn expect(
        &self,
        index: Option<&Value>,
        files: &[(String, String)],
        mode: Mode,
    ) -> io::Result<HashMap<String, u64>> {
        let Some(index) = index else {
            return Ok(HashMap::new());
        };
        // (A recording whose files were put aside is no item any more: the copy's may come
        // back as itself at another place.)
        if self.moved_plain.swap(false, Ordering::Relaxed) {
            self.library.rescan();
        }
        let back = self.library.expect_back(index, files).map_err(refused)?;
        *self.left.lock_ok() = back.left;
        self.library
            .take_sets(index, mode == Mode::Replace)
            .map_err(refused)?;
        Ok(back
            .times
            .into_iter()
            .map(|(path, time, _)| (path, time))
            .collect())
    }

    fn left(&self) -> Vec<String> {
        self.left.lock_ok().clone()
    }

    /// A recording's files together: its manifest first (its folder is a recording from
    /// then on, not a folder of sounds), its transcripts last (they are of its sound,
    /// taken for stale while it isn't here).
    fn order(&self, path: &str) -> String {
        let mut parts = path.splitn(3, '/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(top), Some(name), Some(file)) if top == recording::FOLDER => {
                let turn = if file == recording::SESSION {
                    0
                } else if file.starts_with(&format!("{}/", transcripts::RECORDING_DIR)) {
                    2
                } else {
                    1
                };
                format!("{top}/{name}/{turn}{file}")
            }
            _ => path.to_owned(),
        }
    }

    fn side_file(&self, path: &str) -> bool {
        LibraryServer::is_side_file(path)
    }

    fn side_files(&self, index: &Value, there: &[String]) -> io::Result<Vec<(String, String)>> {
        self.library
            .side_files_wanted(index, there)
            .map_err(refused)
    }

    fn side_files_done(&self) -> io::Result<()> {
        self.library.sidecars_changed().map_err(refused)
    }

    /// What came taken in; an item with a copy in the bucket whose file didn't come is only
    /// in the bucket then ([`LibraryServer::coming_end`]).
    fn end(&self) {
        self.library.rescan();
        self.library.coming_end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::restore::{Ask, run};
    use crate::sources::unlisted;
    use crate::{Remote, Storage};
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    fn put(dir: &Path, rel: &str, body: &str, modified: u64) {
        idn_common::testing::put_file(dir, rel, body, Some(modified));
    }

    fn ask(dest: &Path, target: &Path, mode: Mode) -> Ask {
        let mut exclude: Vec<String> = crate::library_exclude()
            .into_iter()
            .map(str::to_owned)
            .collect();
        exclude.extend(library_own().into_iter().map(str::to_owned));
        Ask {
            location: unlisted(
                Remote::Folder {
                    path: dest.to_string_lossy().into_owned(),
                    mount: None,
                    create: false,
                },
                "",
            ),
            base: "IDN/library/box".into(),
            own: Some("IDN/library/box".into()),
            target: target.to_owned(),
            exclude,
            mode,
            as_of: None,
            owed: None,
            known: crate::restore::Known::default(),
        }
    }

    /// With switchers' recordings left out of the library's backup, a replace doesn't put
    /// them aside for not being in the copy; other videos it does.
    #[test]
    fn recordings_left_out_of_the_backup_are_left_alone() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-left-out");
        let (dest, target) = (d.join("dest"), d.join("media"));
        put(&dest.join("IDN/library/box"), "current/a.mp4", "kept", 5);
        put(&target, "a.mp4", "kept", 5);
        put(&target, "Recordings/cam.mp4", "camera", 9);
        put(&target, "Recordings/Sunday/cam.MKV", "camera", 9);
        put(&target, "Recordings/notes.txt", "notes", 9);
        put(&target, "Videos/cam.mp4", "camera", 9);
        let library = LibraryServer::open(&target, "Lib").unwrap();
        library.set_backup_switcher_recordings(false).unwrap();
        let mut a = ask(&dest, &target, Mode::Replace);
        a.exclude
            .extend(library_skips(&library, &d.join("owed.json")).unwrap());
        let host = LibraryHost::new(&library, "test");
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &host,
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (0, 2), "{:?}", done.failed);
        assert!(target.join("Recordings/cam.mp4").is_file());
        assert!(target.join("Recordings/Sunday/cam.MKV").is_file());
        assert!(!target.join("Videos/cam.mp4").exists());
    }

    /// A replace leaves a recording being made as it is: not put aside, and the copy's
    /// older files of it not fetched over it.
    #[test]
    fn a_recording_being_made_is_left_alone() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-growing");
        let (dest, target) = (d.join("dest"), d.join("media"));
        let base = dest.join("IDN/library/box");
        put(&base, "current/Recordings/Live/01 Vox.wav", "old", 5);
        put(&base, "current/Recordings/Done/01 Vox.wav", "kept", 5);
        put(&target, "Recordings/Live/01 Vox.wav", "longer now", 9);
        put(&target, "Recordings/Live/02 Keys.wav", "new", 9);
        idn_library::recording::mark_growing(&target.join("Recordings/Live")).unwrap();
        let library = LibraryServer::open(&target, "Lib").unwrap();
        assert_eq!(
            library_skips(&library, &d.join("owed.json")).unwrap(),
            ["/.library/**", "/Recordings/Live/**"]
        );
        let mut a = ask(&dest, &target, Mode::Replace);
        a.exclude
            .extend(library_skips(&library, &d.join("owed.json")).unwrap());
        let host = LibraryHost::new(&library, "test");
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &host,
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (1, 0), "{:?}", done.failed);
        let read = |rel: &str| std::fs::read_to_string(target.join(rel)).ok();
        assert_eq!(
            read("Recordings/Live/01 Vox.wav").as_deref(),
            Some("longer now")
        );
        assert_eq!(read("Recordings/Live/02 Keys.wav").as_deref(), Some("new"));
        assert_eq!(read("Recordings/Done/01 Vox.wav").as_deref(), Some("kept"));
    }

    /// An archived recording's folder is left alone by a restore, unless an earlier one
    /// still owes files of it: those come then.
    #[test]
    fn what_is_owed_of_an_archived_recording_comes_with_the_next_restore() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-archived-owed");
        let (dest, dir) = (d.join("dest"), d.join("library"));
        let base = dest.join("IDN/library/box/current");
        let session = json!({"rate": 48_000, "tracks": []}).to_string();
        let markers = json!({"rate": 48_000, "next_id": 1, "markers": []}).to_string();
        let id = "0123456789abcdef";
        let index = json!({"items": [{"id": id, "path": "Recordings/Easter", "size": 900,
            "mtime": 700_000, "title": "Easter", "tags": [], "kind": "recording",
            "archived": {"at": 5, "key": "Lib/Recordings/Easter", "facts": {"seconds": 1.0},
                "files": [{"file": "01 Vox.wav", "size": 800, "mtime": 700_000,
                    "sha256": "ab".repeat(32)}]}}]});
        put(&base, "Recordings/Easter/session.json", &session, 700_000);
        put(&base, "Recordings/Easter/markers.json", &markers, 700_000);
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        std::fs::create_dir_all(&dir).unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        // A restore that ended after the first file.
        let (first, left) = (
            "Recordings/Easter/session.json",
            "Recordings/Easter/markers.json",
        );
        let pair = |p: &str| (p.to_owned(), p.to_owned());
        assert_eq!(
            s.expect_back(&index, &[pair(first), pair(left)])
                .unwrap()
                .expected,
            1
        );
        put(&dir, first, &session, 700_000);
        s.rescan();
        assert_eq!(s.id_of("Recordings/Easter").as_deref(), Some(id));
        assert!(s.is_archived(id));
        let owed = d.join("owed.json");
        let place = "/Recordings/Easter/**".to_owned();
        assert!(
            library_skips(&s, &owed).unwrap().contains(&place),
            "nothing owed"
        );
        std::fs::write(&owed, json!([left]).to_string()).unwrap();
        assert!(!library_skips(&s, &owed).unwrap().contains(&place));
        let blocked = d.join("blocked.json");
        std::fs::create_dir(&blocked).unwrap();
        assert!(library_skips(&s, &blocked).is_err());
        let mut a = ask(&dest, &dir, Mode::Merge);
        a.exclude.extend(library_skips(&s, &owed).unwrap());
        a.owed = Some(owed.clone());
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &LibraryHost::new(&s, "cloud restore"),
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!((done.fetched, done.owed), (1, 0));
        assert_eq!(std::fs::read_to_string(dir.join(left)).unwrap(), markers);
        assert!(s.is_archived(id));
        assert!(!owed.exists() && library_skips(&s, &owed).unwrap().contains(&place));
    }

    /// Items in both places of a copy, on an empty machine: one whose file the copy has not is
    /// only in the bucket, and so is one whose file a restore that was cut short didn't bring;
    /// the next restore brings that one, and it is in both places.
    #[test]
    fn an_item_with_a_copy_in_the_bucket_is_never_missing() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-both");
        let (dest, dir) = (d.join("dest"), d.join("library"));
        let base = dest.join("IDN/library/box/current");
        put(&base, "a.wav", "the first sound", 700_000);
        put(&d, "b.wav", "the second one", 700_000);
        let (a, b) = ("aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb");
        let item = |id: &str, name: &str, from: &Path| {
            let sha = idn_library::index::sha256_of(&from.join(name), 0).unwrap();
            let size = std::fs::metadata(from.join(name)).unwrap().len();
            json!({"id": id, "path": name, "size": size, "mtime": 700_000, "sha256": sha,
                "title": name, "tags": [], "kind": "sound",
                "copy": {"at": 5, "key": format!("Lib/{name}"), "verified": "sha256",
                    "files": [{"file": "", "size": size, "mtime": 700_000, "sha256": sha}]}})
        };
        let index = json!({"items": [item(a, "a.wav", &base), item(b, "b.wav", &d)]});
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        std::fs::create_dir_all(&dir).unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let state = |id: &str| s.item(id).unwrap().cloud.state;
        // A restore that ended before its file.
        s.coming_clear();
        let pair = ("a.wav".to_owned(), "a.wav".to_owned());
        assert_eq!(s.expect_back(&index, &[pair]).unwrap().expected, 1);
        s.coming_end();
        assert_eq!((state(a).as_str(), state(b).as_str()), ("cloud", "cloud"));

        let owed = d.join("owed.json");
        std::fs::write(&owed, json!(["a.wav"]).to_string()).unwrap();
        let rules = library_skips(&s, &owed).unwrap();
        assert!(!rules.contains(&"/a.wav".to_owned()), "{rules:?}");
        assert!(rules.contains(&"/b.wav".to_owned()), "{rules:?}");
        let mut asked = ask(&dest, &dir, Mode::Merge);
        asked.exclude.extend(rules);
        asked.owed = Some(owed.clone());
        let done = run(
            &Storage::at(&d.join("state")),
            &asked,
            &LibraryHost::new(&s, "cloud restore"),
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.owed), (1, 0), "{:?}", done.failed);
        assert_eq!((state(a).as_str(), state(b).as_str()), ("both", "cloud"));
        assert_eq!(s.catalog().items.len(), 2);
    }

    /// The list of what is owed damaged: of an archived recording, the files not here come with
    /// the next restore; those here, and its sound files, are left as they are.
    #[test]
    fn a_damaged_list_brings_what_an_archived_recording_misses() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-archived-damaged");
        let (dest, dir) = (d.join("dest"), d.join("library"));
        let base = dest.join("IDN/library/box/current");
        let session = json!({"rate": 48_000, "tracks": []}).to_string();
        let markers = json!({"rate": 48_000, "next_id": 1, "markers": []}).to_string();
        let id = "0123456789abcdef";
        let index = json!({"items": [{"id": id, "path": "Recordings/Easter", "size": 900,
            "mtime": 700_000, "title": "Easter", "tags": [], "kind": "recording",
            "archived": {"at": 5, "key": "Lib/Recordings/Easter", "facts": {"seconds": 1.0},
                "files": [{"file": "01 Vox.wav", "size": 800, "mtime": 700_000,
                    "sha256": "ab".repeat(32)}]}}]});
        let (first, left) = (
            "Recordings/Easter/session.json",
            "Recordings/Easter/markers.json",
        );
        let sound = "Recordings/Easter/01 Vox.wav";
        put(&base, first, "of an older copy", 600_000);
        put(&base, left, &markers, 700_000);
        put(&base, sound, "from before it was archived", 600_000);
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        std::fs::create_dir_all(&dir).unwrap();
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let pair = |p: &str| (p.to_owned(), p.to_owned());
        s.expect_back(&index, &[pair(first), pair(left)]).unwrap();
        put(&dir, first, &session, 700_000);
        s.rescan();
        assert!(s.is_archived(id));
        let owed = d.join("owed.json");
        std::fs::write(&owed, "[\"Recordings/Eas").unwrap();
        let rules = library_skips(&s, &owed).unwrap();
        assert!(!rules.contains(&"/Recordings/Easter/**".to_owned()));
        for here in [first, sound] {
            assert!(rules.contains(&format!("/{here}")), "{here}: {rules:?}");
        }
        let mut a = ask(&dest, &dir, Mode::Merge);
        a.exclude.extend(rules);
        a.owed = Some(owed.clone());
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &LibraryHost::new(&s, "cloud restore"),
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!((done.fetched, done.owed), (1, 0));
        let read = |rel: &str| std::fs::read_to_string(dir.join(rel)).ok();
        assert_eq!(read(left).as_deref(), Some(markers.as_str()));
        assert_eq!(read(first).as_deref(), Some(session.as_str()));
        assert_eq!(read(sound), None, "in the bucket");
        assert!(s.is_archived(id) && !owed.exists());
    }

    /// A recording with no sound that an archived one's small files came in as gives it its
    /// place when a merge runs again; one with sound of its own is left, and said.
    #[test]
    fn an_archived_recording_s_place_is_put_right_by_a_merge_run_again() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-archived-place");
        let dest = d.join("dest");
        let base = dest.join("IDN/library/box/current");
        let session = json!({"rate": 48_000, "started": "2026-12-13 10:30:00", "tracks": [
            {"channel": 1, "name": "Vox", "input": 1, "file": "01 Vox.wav"}]})
        .to_string();
        let manifest = "Recordings/Easter/session.json";
        let id = "0123456789abcdef";
        let index = json!({"items": [{"id": id, "path": "Recordings/Easter", "size": 900,
            "mtime": 700_000, "title": "Easter", "tags": [], "kind": "recording",
            "archived": {"at": 5, "key": "Lib/Recordings/Easter",
                "facts": {"seconds": 1.0, "start": "2026-12-13 10:30:00",
                    "tracks": [{"channel": 1, "name": "Vox", "file": "01 Vox.wav"}]},
                "files": [{"file": "01 Vox.wav", "size": 800, "mtime": 700_000,
                    "sha256": "ab".repeat(32)}]}}]});
        put(&base, manifest, &session, 700_000);
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        for sound in [false, true] {
            let dir = d.join(if sound { "sound" } else { "none" });
            put(&dir, manifest, &session, 700_000);
            if sound {
                put(&dir, "Recordings/Easter/02 Own.wav", "its own", 700_000);
            }
            let s = LibraryServer::open(&dir, "Lib").unwrap();
            s.rescan();
            let was = s.id_of("Recordings/Easter").unwrap();
            assert_ne!(was, id);
            let mut a = ask(&dest, &dir, Mode::Merge);
            a.exclude
                .extend(library_skips(&s, &d.join("owed.json")).unwrap());
            let done = run(
                &Storage::at(&d.join("state")),
                &a,
                &LibraryHost::new(&s, "cloud restore"),
                &Arc::default(),
                &mut |_| {},
            )
            .unwrap();
            assert!(done.failed.is_empty(), "{:?}", done.failed);
            assert_eq!(done.left.len(), usize::from(sound), "{:?}", done.left);
            assert_eq!(done.to_json()["left_count"], usize::from(sound));
            assert_eq!(s.is_archived(id), !sound);
            let now = s.id_of("Recordings/Easter").unwrap();
            assert_eq!(now, if sound { was.as_str() } else { id });
        }
    }

    /// An item a merge brought back keeps its id when a replace then puts the copy's
    /// file in the place of one changed here since.
    #[test]
    fn an_item_brought_back_by_a_merge_is_still_itself_after_a_replace() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-twice");
        let dir = d.join("library");
        put(&dir, "a/x.wav", "the first sound", 700_000);
        put(&dir, "a/y.wav", "another sound!!", 700_000);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let x = s.id_of("a/x.wav").unwrap();
        let y = s.id_of("a/y.wav").unwrap();
        s.set_info(&x, "X", &[]).unwrap();
        s.set_info(&y, "Y", &[]).unwrap();
        let dest = d.join("dest");
        let base = dest.join("IDN/library/box/current");
        put(&base, "a/x.wav", "the first sound", 700_000);
        put(&base, "a/y.wav", "another sound!!", 700_000);
        let index = json!({"items": [
            {"id": x, "path": "a/x.wav", "size": 15, "mtime": 700_000,
                "title": "X", "tags": [], "kind": "sound"},
            {"id": y, "path": "a/y.wav", "size": 15, "mtime": 700_000,
                "title": "Y", "tags": [], "kind": "sound"},
        ]});
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        let stop = Arc::new(AtomicBool::new(false));
        // Lost from the disk; a merge brings it back as the same item.
        std::fs::remove_file(dir.join("a/x.wav")).unwrap();
        s.rescan();
        assert!(s.id_of("a/x.wav").is_none());
        let host = LibraryHost::new(&s, "cloud restore");
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Merge),
            &host,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(done.fetched, 1, "{:?}", done.failed);
        assert_eq!(s.id_of("a/x.wav"), Some(x.clone()));
        // Both changed here since; a replace puts the copy's back: the same items.
        put(&dir, "a/x.wav", "the FIRST sound", 800_000);
        put(&dir, "a/y.wav", "ANOTHER sound!!", 800_000);
        s.rescan();
        assert_eq!(s.id_of("a/x.wav"), Some(x.clone()));
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Replace),
            &host,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (2, 2), "{:?}", done.failed);
        assert_eq!(s.id_of("a/y.wav"), Some(y.clone()));
        assert_eq!(s.id_of("a/x.wav"), Some(x.clone()));
        assert_eq!(s.item(&x).unwrap().title, "X");
    }

    /// Every item of the copy is listed before its file is here, and one asked for while
    /// the restore runs comes before the others left.
    #[test]
    fn items_are_listed_before_their_files_and_one_asked_for_comes_first() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-coming");
        let (dest, dir) = (d.join("dest"), d.join("library"));
        let base = dest.join("IDN/library/box/current");
        std::fs::create_dir_all(&dir).unwrap();
        let names = ["a", "b", "c", "d"];
        for n in names {
            put(&base, &format!("{n}.wav"), "a sound", 700_000);
        }
        let items: Vec<Value> = names
            .iter()
            .map(|n| {
                json!({"id": format!("{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}{n}"), "path": format!("{n}.wav"), "size": 7,
                    "mtime": 700_000, "title": n, "tags": [], "kind": "sound"})
            })
            .collect();
        put(
            &base,
            ".library/index-readable.json",
            &json!({"items": items}).to_string(),
            1,
        );
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let host = LibraryHost::new(&s, "cloud restore");
        let mut came: Vec<String> = Vec::new();
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Merge),
            &host,
            &Arc::default(),
            &mut |p| {
                if came.is_empty() {
                    let c = s.catalog();
                    assert_eq!(c.items.len(), 4, "all listed at once");
                    let last = c.item("dddddddddddddddd").unwrap();
                    assert_eq!((last.title.as_str(), last.size), ("d", 7));
                    assert_eq!(last.coming.unwrap().owed_files, 1);
                    assert_eq!(s.coming_first(&["dddddddddddddddd".into()]), Ok(1));
                }
                if !p.file.is_empty() && came.last() != Some(&p.file) {
                    came.push(p.file.clone());
                }
            },
        )
        .unwrap();
        assert_eq!(done.fetched, 4, "{:?}", done.failed);
        assert_eq!(came, ["a.wav", "d.wav", "b.wav", "c.wav"]);
        let n = s.coming_counts();
        assert_eq!((n.items, n.here, n.owed_bytes), (4, 4, 0));
        assert!(s.catalog().items.iter().all(|i| i.coming.is_none()));
        assert_eq!(s.id_of("d.wav").as_deref(), Some("dddddddddddddddd"));
    }

    /// What is owed of an item falls while its file comes, ends at nothing, and the item
    /// fetched now is the one asked for first.
    #[test]
    fn what_is_owed_of_an_item_falls_while_its_file_comes() {
        const PIECE: usize = 256 << 10;
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-arriving");
        let (dest, dir) = (d.join("dest"), d.join("library"));
        let base = dest.join("IDN/library/box/current");
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b, c) = ("aaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbb", "cccccccccccccccc");
        let mut items = Vec::new();
        for (id, name, size) in [(a, "a.wav", 2 * PIECE), (b, "b.wav", 7), (c, "c.wav", 7)] {
            put(&base, name, &"x".repeat(size), 700_000);
            items.push(
                json!({"id": id, "path": name, "size": size, "mtime": 700_000,
                "title": name, "tags": [], "kind": "sound"}),
            );
        }
        put(
            &base,
            ".library/index-readable.json",
            &json!({"items": items}).to_string(),
            1,
        );
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let host = LibraryHost::new(&s, "cloud restore");
        let (whole, all) = (2 * PIECE as u64, 2 * PIECE as u64 + 14);
        let mut owed: Vec<u64> = Vec::new();
        let mut turns: Vec<String> = Vec::new();
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Merge),
            &host,
            &Arc::default(),
            &mut |p| {
                let Some((here, of)) = p.now else {
                    return;
                };
                let now = s.coming_item_at(&p.file).unwrap();
                let listed = s.catalog();
                let fetched: Vec<&str> = listed
                    .items
                    .iter()
                    .filter(|i| i.coming.is_some_and(|c| c.fetching))
                    .map(|i| i.id.as_str())
                    .collect();
                assert_eq!(fetched, [now.as_str()], "the others wait");
                if turns.last() != Some(&now) {
                    turns.push(now.clone());
                }
                if now != a {
                    return;
                }
                assert_eq!(of, whole);
                let state = s.item(a).unwrap().coming.unwrap();
                assert_eq!((state.bytes, state.owed_bytes), (whole, whole - here));
                assert_eq!((state.files, state.owed_files), (1, 1));
                assert_eq!(s.coming_counts().owed_bytes, all - here);
                owed.push(state.owed_bytes);
                if here == 0 {
                    assert_eq!(s.coming_first(&[c.into()]), Ok(1));
                }
                // (The next piece is told of again.)
                std::thread::sleep(crate::restore::SAY_EVERY + Duration::from_millis(10));
            },
        )
        .unwrap();
        assert_eq!(done.fetched, 3, "{:?}", done.failed);
        assert_eq!(owed.first(), Some(&whole));
        assert_eq!(owed.last(), Some(&0));
        assert!(
            owed.len() > 2 && owed.is_sorted_by(|x, y| x > y),
            "{owed:?}"
        );
        assert_eq!(turns, [a, c, b]);
        let n = s.coming_counts();
        assert_eq!((n.items, n.here, n.owed_bytes), (3, 3, 0));
        assert!(s.catalog().items.iter().all(|i| i.coming.is_none()));
    }

    /// While the library's disk is away a restore fetches nothing into the empty folder: it
    /// ends with why, all still owed.
    #[test]
    fn nothing_is_fetched_while_the_librarys_disk_is_away() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-disk-away");
        let (dest, dir) = (d.join("dest"), d.join("library"));
        let base = dest.join("IDN/library/box/current");
        std::fs::create_dir_all(&dir).unwrap();
        put(&base, "a.wav", "a sound", 700_000);
        let index = json!({"items": [{"id": "aaaaaaaaaaaaaaaa", "path": "a.wav", "size": 7,
            "mtime": 700_000, "title": "A", "tags": [], "kind": "sound"}]});
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let restored = || {
            run(
                &Storage::at(&d.join("state")),
                &ask(&dest, &dir, Mode::Merge),
                &LibraryHost::new(&s, "cloud restore"),
                &Arc::default(),
                &mut |_| {},
            )
            .unwrap()
        };
        // (A library that has saved its index: only then is its folder known as its own.)
        std::fs::write(dir.join("kept.wav"), "kept").unwrap();
        s.rescan();
        let away = d.join("away");
        std::fs::rename(&dir, &away).unwrap();
        std::fs::create_dir(&dir).unwrap();
        s.rescan();
        let done = restored();
        assert_eq!((done.fetched, done.owed), (0, 1));
        assert_eq!(done.failed, [idn_common::code::LIBRARY_AWAY]);
        assert!(!dir.join("a.wav").exists());
        std::fs::remove_dir(&dir).unwrap();
        std::fs::rename(&away, &dir).unwrap();
        s.rescan();
        let done = restored();
        assert_eq!((done.fetched, done.owed), (1, 0), "{:?}", done.failed);
        assert_eq!(s.id_of("a.wav").as_deref(), Some("aaaaaaaaaaaaaaaa"));
    }

    /// The same as of a past day, the copy holding each later run's `removed`.
    #[test]
    fn an_item_brought_back_by_a_merge_is_still_itself_after_a_replace_as_of_a_day() {
        // 2030-01-02 00:00:00.
        const DAY: u64 = 21_916 * 86_400;
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-twice-as-of");
        let dir = d.join("library");
        put(&dir, "a/x.wav", "the first sound", DAY - 10);
        put(&dir, "a/y.wav", "another sound!!", DAY - 10);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let x = s.id_of("a/x.wav").unwrap();
        let y = s.id_of("a/y.wav").unwrap();
        s.set_info(&x, "X", &[]).unwrap();
        s.set_info(&y, "Y", &[]).unwrap();
        let index = |x_mtime: u64| {
            json!({"items": [
                {"id": x, "path": "a/x.wav", "size": 15, "mtime": x_mtime,
                    "title": "X", "tags": [], "kind": "sound"},
                {"id": y, "path": "a/y.wav", "size": 15, "mtime": x_mtime,
                    "title": "Y", "tags": [], "kind": "sound"},
            ]})
            .to_string()
        };
        // The copy after the run that saw `x.wav` gone (the day after): merged from.
        let dest = d.join("dest");
        let base = dest.join("IDN/library/box");
        let next = DAY + 86_400;
        put(&base, "current/a/y.wav", "another sound!!", DAY - 10);
        put(
            &base,
            "current/.library/index-readable.json",
            &index(DAY - 10),
            next + 100,
        );
        put(
            &base,
            "removed/2030-01-03/010000/a/x.wav",
            "the first sound",
            DAY - 10,
        );
        // (Written before that run, the day after: its time is after the day asked for.)
        put(
            &base,
            "removed/2030-01-03/010000/.library/index-readable.json",
            &index(DAY - 10),
            next + 50,
        );
        let stop = Arc::new(AtomicBool::new(false));
        std::fs::remove_file(dir.join("a/x.wav")).unwrap();
        s.rescan();
        let host = LibraryHost::new(&s, "cloud restore");
        let mut a = ask(&dest, &dir, Mode::Merge);
        a.as_of = Some("2030-01-02".into());
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &host,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(done.fetched, 1, "{:?}", done.failed);
        assert_eq!(s.id_of("a/x.wav"), Some(x.clone()));
        // Both changed here; two more runs of the copy (x back, then both changed).
        put(&dir, "a/x.wav", "the FIRST sound", next + 500);
        put(&dir, "a/y.wav", "ANOTHER sound!!", next + 500);
        s.rescan();
        put(&base, "current/a/x.wav", "the FIRST sound", next + 500);
        put(&base, "current/a/y.wav", "ANOTHER sound!!", next + 500);
        put(
            &base,
            "current/.library/index-readable.json",
            &index(next + 500),
            next + 600,
        );
        put(
            &base,
            "removed/2030-01-03/020000/.library/index-readable.json",
            &index(DAY - 10),
            next + 100,
        );
        put(
            &base,
            "removed/2030-01-03/030000/a/x.wav",
            "the first sound",
            DAY - 10,
        );
        put(
            &base,
            "removed/2030-01-03/030000/a/y.wav",
            "another sound!!",
            DAY - 10,
        );
        put(
            &base,
            "removed/2030-01-03/030000/.library/index-readable.json",
            &index(DAY - 10),
            next + 300,
        );
        a.mode = Mode::Replace;
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &host,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (2, 2), "{:?}", done.failed);
        assert_eq!(
            std::fs::read_to_string(dir.join("a/x.wav")).unwrap(),
            "the first sound"
        );
        assert_eq!(s.id_of("a/y.wav"), Some(y.clone()));
        assert_eq!(s.id_of("a/x.wav"), Some(x.clone()));
    }

    /// A copy put in place of an open library: an item whose file the copy has otherwise
    /// stays that item, with the copy's file and title, the file that was here in the
    /// trash; an item only the copy has comes back with its id and title; an item only
    /// here goes to the trash. Merged instead, the copy's file comes in beside the one
    /// here, as an item of its own.
    #[test]
    fn a_copy_restored_into_an_open_library() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-library");
        let dir = d.join("library");
        put(&dir, "a/b.wav", "the sound here", 500_000);
        put(&dir, "a/only.wav", "only here", 500_000);
        put(&dir, "a/lost.wav", "it was lost", 700_000);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let b = s.id_of("a/b.wav").unwrap();
        let only = s.id_of("a/only.wav").unwrap();
        let lost = s.id_of("a/lost.wav").unwrap();
        s.set_info(&b, "Here", &[]).unwrap();
        // The copy: made when `lost.wav` was here, and `b.wav` another.
        let dest = d.join("dest");
        let base = dest.join("IDN/library/box/current");
        put(&base, "a/b.wav", "the copy's sound", 1_000_000);
        put(&base, "a/lost.wav", "it was lost", 700_000);
        let index = json!({"items": [
            {"id": b, "path": "a/b.wav", "size": 16, "mtime": 1_000_000,
                "title": "From the copy", "tags": ["old"], "kind": "sound"},
            {"id": lost, "path": "a/lost.wav", "size": 11, "mtime": 700_000,
                "title": "Lost", "tags": [], "kind": "sound"},
        ]});
        put(&base, ".library/index-readable.json", &index.to_string(), 1);
        // Deleted here since: in the trash.
        s.delete(&lost, "ann", None).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        // Merged: the copy's `b.wav` beside the one here; `lost.wav` back.
        let merged = d.join("merged");
        put(&merged, "a/b.wav", "the sound here", 500_000);
        let m = LibraryServer::open(&merged, "Lib").unwrap();
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &merged, Mode::Merge),
            &LibraryHost::new(&m, "cloud restore"),
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (2, 0), "{:?}", done.failed);
        assert_eq!(
            done.beside,
            [("a/b.wav".to_owned(), "a/b (2).wav".to_owned())]
        );
        // (The id is free there: the copy's item comes in under the other name.)
        assert_eq!(m.id_of("a/b (2).wav"), Some(b.clone()));
        assert_eq!(m.item(&lost).unwrap().title, "Lost");
        assert!(m.id_of("a/b.wav").is_some_and(|id| id != b));

        // In place of what is here.
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Replace),
            &LibraryHost::new(&s, "cloud restore"),
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!((done.fetched, done.aside), (2, 2));
        assert_eq!(s.id_of("a/b.wav"), Some(b.clone()));
        assert_eq!(s.item(&b).unwrap().title, "From the copy");
        assert_eq!(
            std::fs::read_to_string(dir.join("a/b.wav")).unwrap(),
            "the copy's sound"
        );
        assert!(s.id_of("a/only.wav").is_none() && !dir.join("a/only.wav").exists());
        // The trash: the item only here under its id, the file replaced under another,
        // and the one deleted before under another too (the copy's is that item again).
        assert_eq!(s.id_of("a/lost.wav"), Some(lost.clone()));
        assert_eq!(s.item(&lost).unwrap().title, "Lost");
        let trash = s.trash().to_string();
        assert!(!trash.contains(&lost), "{trash}");
        assert!(trash.contains(&only), "{trash}");
        assert!(trash.contains("cloud restore"), "{trash}");
        assert!(!dir.join(".replaced").exists());
        assert!(dir.join("a/lost.wav").exists());
        // A second one finds nothing to do.
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Replace),
            &LibraryHost::new(&s, "cloud restore"),
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (0, 0), "{:?}", done.failed);
    }

    /// The library at `dir` copied to `dest` as its nightly copy is, its readable index
    /// with it.
    fn back_up(dir: &Path, dest: &Path) {
        std::fs::create_dir_all(dest).unwrap();
        crate::backup::put_readable_index(dir, idn_library::index::readable_index(dir));
        let remote = ask(dest, dir, Mode::Merge).location.remote;
        crate::own::sync(
            idn_rclone::place::open(&remote).unwrap().unwrap().as_ref(),
            None,
            &crate::own::Limiter::new(""),
            dir,
            &crate::own::Filter::new(&crate::library_exclude()),
            "IDN/library/box",
            "2030-01-02/030405",
            50,
            &mut crate::own::Sent::default(),
            &mut |_| false,
        )
        .unwrap();
    }

    /// Request `op` of the library `s` with `v`'s fields.
    fn op(s: &LibraryServer, op: &str, mut v: Value) -> Value {
        v["op"] = json!(op);
        s.local(&v).unwrap()
    }

    /// An item deleted here since the copy, and one moved: each comes back as itself, with
    /// its title, tags, programs' data and place in its set. (Moved: when replacing, where
    /// what is only here goes to the trash.)
    #[test]
    fn a_deleted_and_a_moved_item_come_back_as_themselves() {
        for mode in [Mode::Merge, Mode::Replace] {
            let d = idn_common::testing::TempDir::new("idn-cloud-restore-same-item");
            let (dir, dest) = (d.join("library"), d.join("dest"));
            put(&dir, "a/gone.wav", "it was deleted", 700_000);
            put(&dir, "a/moved.wav", "it was moved", 700_100);
            put(&dir, "a/kept.wav", "it stays", 700_200);
            let s = LibraryServer::open(&dir, "Lib").unwrap();
            let gone = s.id_of("a/gone.wav").unwrap();
            let moved = s.id_of("a/moved.wav").unwrap();
            for (id, title) in [(&gone, "Gone"), (&moved, "Moved")] {
                s.set_info(id, title, &["sunday".into()]).unwrap();
                op(
                    &s,
                    "item_data",
                    json!({"id": id, "holder": "show", "data": {"cue": title}}),
                );
            }
            let set = op(&s, "set_make", json!({"name": "Sunday"}))["id"].clone();
            op(
                &s,
                "set_items",
                json!({"id": set, "how": "set", "ids": [gone, moved]}),
            );
            back_up(&dir, &dest);
            s.delete(&gone, "ann", None).unwrap();
            let mut back = vec![(&gone, "a/gone.wav", "Gone")];
            if mode == Mode::Replace {
                s.move_item(&moved, "b", None).unwrap();
                back.push((&moved, "a/moved.wav", "Moved"));
            }
            let done = run(
                &Storage::at(&d.join("state")),
                &ask(&dest, &dir, mode),
                &LibraryHost::new(&s, "cloud restore"),
                &Arc::default(),
                &mut |_| {},
            )
            .unwrap();
            assert!(done.failed.is_empty(), "{:?}", done.failed);
            assert_eq!(done.fetched, back.len() as u64);
            for (id, path, title) in back {
                assert_eq!(s.id_of(path).as_ref(), Some(id), "{mode:?}");
                let it = s.item(id).unwrap();
                assert_eq!((it.title.as_str(), it.tags), (title, vec!["sunday".into()]));
                let copy = idn_library::index::readable_index(&dir).unwrap();
                let copy: Value = serde_json::from_str(&copy).unwrap();
                let items = copy["items"].as_array().unwrap();
                let e = items.iter().find(|e| e["id"] == json!(id)).unwrap();
                assert_eq!(e["data"]["show"]["cue"], title);
            }
            assert_eq!(
                op(&s, "sets", json!({ "id": set }))["items"],
                json!([gone, moved])
            );
            // What was here is in the trash still, under an id of its own.
            assert!(s.trash().to_string().contains("a/gone.wav"));
        }
    }

    /// A film only here goes to the trash when replacing, and what is attached to it with
    /// it: one only here is no failure at its own turn, and one that was as in the copy
    /// comes back as itself.
    #[test]
    fn what_went_to_the_trash_with_a_film_is_no_failure_and_comes_back() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-with-film");
        let (dir, dest) = (d.join("library"), d.join("dest"));
        put(&dir, "film.srt", "what is said", 700_000);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let words = s.id_of("film.srt").unwrap();
        back_up(&dir, &dest);
        put(&dir, "film.mp4", "the film", 700_100);
        put(&dir, "notes.srt", "what is noted", 700_200);
        s.rescan();
        let film = s.id_of("film.mp4").unwrap();
        let notes = s.id_of("notes.srt").unwrap();
        for id in [&words, &notes] {
            op(
                &s,
                "attach",
                json!({"id": id, "to": film, "role": "subtitle"}),
            );
        }
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Replace),
            &LibraryHost::new(&s, "cloud restore"),
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!((done.preview.same, done.preview.only_here), (1, 2));
        assert_eq!((done.aside, done.fetched, done.owed), (2, 1, 0));
        assert_eq!(s.id_of("film.srt"), Some(words));
        assert!(!dir.join("film.mp4").exists() && !dir.join("notes.srt").exists());
        let trash = s.trash().to_string();
        assert!(trash.contains(&film) && trash.contains(&notes), "{trash}");
    }

    /// A replace of many files, among them a recording's (files with no item) and one with
    /// something attached: every one is in the library's trash or, with no item, in the
    /// folder for those, and the copy's come in as themselves.
    #[test]
    fn many_files_are_put_aside_together() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-many-aside");
        let (dir, dest) = (d.join("library"), d.join("dest"));
        for n in 0..30 {
            put(&dir, &format!("a/{n:02}.wav"), "as copied", 700_000 + n);
        }
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let ids: Vec<String> = (0..30)
            .map(|n| s.id_of(&format!("a/{n:02}.wav")).unwrap())
            .collect();
        back_up(&dir, &dest);
        // Since: ten changed, a film with its words, a recording.
        for n in 0..10 {
            put(&dir, &format!("a/{n:02}.wav"), "changed since", 800_000 + n);
        }
        put(&dir, "film.mp4", "the film", 800_100);
        put(&dir, "film.srt", "what is said", 800_100);
        let session = json!({"rate": 48_000, "tracks": []}).to_string();
        put(&dir, "Recordings/New/session.json", &session, 800_200);
        put(&dir, "Recordings/New/01 Vox.wav", "the voice", 800_200);
        s.rescan();
        let film = s.id_of("film.mp4").unwrap();
        let words = s.id_of("film.srt").unwrap();
        op(
            &s,
            "attach",
            json!({"id": words, "to": film, "role": "subtitle"}),
        );
        let done = run(
            &Storage::at(&d.join("state")),
            &ask(&dest, &dir, Mode::Replace),
            &LibraryHost::new(&s, "cloud restore"),
            &Arc::default(),
            &mut |_| {},
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!((done.aside, done.fetched, done.owed), (14, 10, 0));
        for (n, id) in ids.iter().enumerate() {
            let path = format!("a/{n:02}.wav");
            assert_eq!(s.id_of(&path).as_ref(), Some(id));
            assert_eq!(
                std::fs::read_to_string(dir.join(path)).unwrap(),
                "as copied"
            );
        }
        let trash = s.trash().to_string();
        assert!(trash.contains(&film) && trash.contains(&words), "{trash}");
        assert_eq!(trash.matches("cloud restore").count(), 12, "{trash}");
        assert!(s.id_of("Recordings/New").is_none());
        let kept = std::fs::read_dir(dir.join(".replaced"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(kept.join("Recordings/New/01 Vox.wav").exists());
        assert!(!dir.join(".library/aside.json").exists());
    }

    /// A recording lost here comes back as itself, its title, tags, programs' data and
    /// place in its set with it, and its transcripts; a sound item with its transcript
    /// and thumbnail. A restore stopped before those goes on with them the next time, and
    /// the copy keeps them meanwhile.
    #[test]
    fn a_recording_comes_back_as_itself_with_what_is_kept_beside_it() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-recording");
        let (dir, dest) = (d.join("library"), d.join("dest"));
        let session = json!({"rate": 48_000, "tracks": [
            {"channel": 1, "name": "Vox", "input": 1, "file": "01 Vox.wav"}]})
        .to_string();
        put(&dir, "Recordings/Easter/01 Vox.wav", "the voice", 700_000);
        put(&dir, "Recordings/Easter/session.json", &session, 700_010);
        // (Of a track that isn't there: never taken for stale.)
        let words = "Recordings/Easter/Transcripts/track-7.en.json";
        put(&dir, words, r#"{"text": "risen", "of": {}}"#, 700_020);
        put(&dir, "talk.wav", "the talk", 700_030);
        put(&dir, "stays.wav", "it stays", 700_040);
        put(&dir, "stays too.wav", "it stays too", 700_050);
        put(&dir, "stays also.wav", "it stays also", 700_050);
        let s = LibraryServer::open(&dir, "Lib").unwrap();
        let rec = s.id_of("Recordings/Easter").unwrap();
        let talk = s.id_of("talk.wav").unwrap();
        s.set_info(&rec, "Easter morning", &["easter".into()])
            .unwrap();
        op(
            &s,
            "item_data",
            json!({"id": rec, "holder": "show", "data": {"cue": 7}}),
        );
        let set = op(&s, "set_make", json!({"name": "Easter"}))["id"].clone();
        op(
            &s,
            "set_items",
            json!({"id": set, "how": "set", "ids": [talk, rec]}),
        );
        let transcript = format!(".library/transcripts/{talk}.en.json");
        let text = json!({"language": "en", "model": "small", "made_ms": 1, "text": "hello",
            "segments": [], "of": {"id": talk, "size": 8, "modified": 700_030}})
        .to_string();
        put(&dir, &transcript, &text, 700_060);
        let thumb = idn_library::thumb_file(&dir, &talk);
        std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
        std::fs::write(&thumb, "a picture").unwrap();
        back_up(&dir, &dest);

        // The recording deleted; the talk's file lost with what was kept of it.
        s.delete(&rec, "ann", None).unwrap();
        for f in [&dir.join("talk.wav"), &dir.join(&transcript), &thumb] {
            std::fs::remove_file(f).unwrap();
        }
        s.rescan();
        let owed = d.join("owed.json");
        let mut a = ask(&dest, &dir, Mode::Merge);
        a.owed = Some(owed.clone());
        let host = LibraryHost::new(&s, "cloud restore");
        // Stopped once the files are here, before what is kept per item.
        let stop = Arc::new(AtomicBool::new(false));
        let done = run(&Storage::at(&d.join("state")), &a, &host, &stop, &mut |p| {
            if p.file.starts_with(".library/") {
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        })
        .unwrap();
        assert!(done.stopped && done.owed > 0, "{done:?}");
        assert_eq!((done.fetched, done.side_files), (4, 0), "{done:?}");
        let rules = crate::restore::owed_rules(&owed).unwrap();
        assert!(rules.contains(&format!("/{transcript}")), "{rules:?}");
        // Run again: only what was left.
        let stop = Arc::new(AtomicBool::new(false));
        let done = run(
            &Storage::at(&d.join("state")),
            &a,
            &host,
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert!(done.failed.is_empty(), "{:?}", done.failed);
        assert_eq!((done.fetched, done.side_files, done.owed), (0, 2, 0));
        assert_eq!(done.to_json()["side_files"], 2);
        assert!(!owed.exists());

        assert_eq!(s.id_of("Recordings/Easter"), Some(rec.clone()));
        let it = s.item(&rec).unwrap();
        assert_eq!(
            (it.title.as_str(), it.tags),
            ("Easter morning", vec!["easter".into()])
        );
        assert_eq!(s.id_of("talk.wav"), Some(talk.clone()));
        assert_eq!(
            op(&s, "sets", json!({ "id": set }))["items"],
            json!([talk, rec])
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(words)).unwrap(),
            r#"{"text": "risen", "of": {}}"#
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(&transcript)).unwrap(),
            text
        );
        assert_eq!(std::fs::read(&thumb).unwrap(), b"a picture");
        let copy = idn_library::index::readable_index(&dir).unwrap();
        let copy: Value = serde_json::from_str(&copy).unwrap();
        let items = copy["items"].as_array().unwrap();
        let e = items.iter().find(|e| e["id"] == json!(rec)).unwrap();
        assert_eq!(e["data"]["show"]["cue"], 7);
    }

    /// A recording's manifest comes first, its transcripts last; other files as they were.
    #[test]
    fn a_recordings_files_come_in_an_order_that_keeps_it_one() {
        let d = idn_common::testing::TempDir::new("idn-cloud-restore-order");
        let s = LibraryServer::open(&d.join("library"), "Lib").unwrap();
        let host = LibraryHost::new(&s, "test");
        let mut files = [
            "Recordings/A/01.wav",
            "Recordings/A/Transcripts/mix.en.json",
            "Recordings/A/session.json",
            "Recordings/B/01.wav",
            "Recordings/B/session.json",
            "a.wav",
        ];
        files.sort_by_cached_key(|f| host.order(f));
        assert_eq!(
            files,
            [
                "Recordings/A/session.json",
                "Recordings/A/01.wav",
                "Recordings/A/Transcripts/mix.en.json",
                "Recordings/B/session.json",
                "Recordings/B/01.wav",
                "a.wav",
            ]
        );
    }
}
