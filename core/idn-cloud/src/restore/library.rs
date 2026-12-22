//! A restore into an open media library ([`LibraryHost`]): what it replaces goes to the
//! library's trash, a file comes in at a place free among the library's items, and the
//! copy's items come back as themselves (their ids, titles, tags and sets) from the
//! index the copy carries. The library's own folder is not restored: the open library
//! writes it.

use super::{Host, Mode, Plain};
use idn_library::server::LibraryServer;
use serde_json::Value;
use std::collections::HashMap;
use std::io;

/// What a restore of a library leaves out, beside what its backup leaves out: the
/// library's own folder (its index, trash and what it keeps per item), which the open
/// library writes itself.
pub const LIBRARY_SKIP: &[&str] = &["/.library/**"];

/// [`LIBRARY_SKIP`], each recording being written in `library` now (one being made is
/// neither fetched over nor put aside) and the places of its archived items (their
/// files are in the library's bucket, not here). Asked as a restore begins.
pub fn library_skips(library: &LibraryServer) -> Vec<String> {
    let mut rules: Vec<String> = LIBRARY_SKIP.iter().map(|s| (*s).to_owned()).collect();
    rules.extend(idn_library::recording::growing_excludes(library.dir()));
    rules.extend(library.archived_places());
    rules
}

/// The open library a restore is made into.
pub struct LibraryHost<'a> {
    library: &'a LibraryServer,
    /// Who the trash says deleted what the restore put aside.
    by: String,
    /// For a file the library has no item for.
    plain: Plain,
}

impl<'a> LibraryHost<'a> {
    /// For `library`, in a restore begun now by `by`.
    pub fn new(library: &'a LibraryServer, by: &str) -> LibraryHost<'a> {
        LibraryHost {
            library,
            by: by.to_owned(),
            plain: Plain::new(library.dir()),
        }
    }
}

impl Host for LibraryHost<'_> {
    /// The item at `path` to the trash; when the copy's file takes its place, only its
    /// file (under an id of its own), the item kept for the file coming. A file the
    /// library has no item for is put aside as in a plain folder.
    fn aside(&self, path: &str, coming: bool) -> io::Result<()> {
        let Some(id) = self.library.id_at(path) else {
            return self.plain.aside(path, coming);
        };
        if coming {
            self.library.put_aside(path, &self.by).map(|_| ())
        } else {
            // (Held in use or not: the restore was asked for.)
            self.library.delete(&id, &self.by, Some(&id)).map(|_| ())
        }
        .map_err(io::Error::other)
    }

    fn free(&self, path: &str) -> String {
        self.library.free_place_for(path)
    }

    /// The copy's items expected back at the places their files come in at, its sets
    /// taken in (in place of those here when replacing): the time each file must have.
    fn expect(
        &self,
        index: Option<&Value>,
        files: &[(String, String)],
        mode: Mode,
    ) -> HashMap<String, u64> {
        let Some(index) = index else {
            return HashMap::new();
        };
        let back = self.library.expect_back(index, files);
        self.library.take_sets(index, mode == Mode::Replace);
        back.times
            .into_iter()
            .map(|(path, time, _)| (path, time))
            .collect()
    }

    fn end(&self) {
        self.library.rescan();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Remote;
    use crate::restore::{Ask, run};
    use serde_json::json;
    use std::path::Path;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, UNIX_EPOCH};

    fn put(dir: &Path, rel: &str, body: &str, modified: u64) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
        let f = std::fs::File::options().write(true).open(&p).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(modified))
            .unwrap();
    }

    fn ask(dest: &Path, target: &Path, mode: Mode) -> Ask {
        let mut exclude: Vec<String> = crate::LIBRARY_EXCLUDE
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        exclude.extend(LIBRARY_SKIP.iter().map(|s| (*s).to_owned()));
        Ask {
            remote: Remote::Folder {
                path: dest.to_string_lossy().into_owned(),
                mount: None,
                create: false,
            },
            base: "IDN/library/box".into(),
            target: target.to_owned(),
            exclude,
            mode,
            as_of: None,
            limit: String::new(),
            owed: None,
        }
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
            library_skips(&library),
            ["/.library/**", "/Recordings/Live/**"]
        );
        let mut a = ask(&dest, &target, Mode::Replace);
        a.exclude.extend(library_skips(&library));
        let host = LibraryHost::new(&library, "test");
        let done = run(
            &d.join("work"),
            &a,
            &host,
            &std::sync::atomic::AtomicBool::new(false),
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
        let stop = AtomicBool::new(false);
        // Lost from the disk; a merge brings it back as the same item.
        std::fs::remove_file(dir.join("a/x.wav")).unwrap();
        s.rescan();
        assert!(s.id_of("a/x.wav").is_none());
        let host = LibraryHost::new(&s, "cloud restore");
        let done = run(
            &d.join("work"),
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
            &d.join("work"),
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
        let stop = AtomicBool::new(false);
        std::fs::remove_file(dir.join("a/x.wav")).unwrap();
        s.rescan();
        let host = LibraryHost::new(&s, "cloud restore");
        let mut a = ask(&dest, &dir, Mode::Merge);
        a.as_of = Some("2030-01-02".into());
        let done = run(&d.join("work"), &a, &host, &stop, &mut |_| {}).unwrap();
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
        let done = run(&d.join("work"), &a, &host, &stop, &mut |_| {}).unwrap();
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
        // Lost here since, for good: not in the trash, not kept aside by its id.
        s.delete(&lost, "ann", None).unwrap();
        let stop = AtomicBool::new(false);

        // Merged: the copy's `b.wav` beside the one here; `lost.wav` back.
        let merged = d.join("merged");
        put(&merged, "a/b.wav", "the sound here", 500_000);
        let m = LibraryServer::open(&merged, "Lib").unwrap();
        let done = run(
            &d.join("work"),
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
            &d.join("work"),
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
        // and the one deleted before (the copy's doesn't take a trashed item's id).
        let trash = s.trash().to_string();
        assert!(trash.contains(&only), "{trash}");
        assert!(trash.contains("cloud restore"), "{trash}");
        assert!(!dir.join(".replaced").exists());
        assert!(dir.join("a/lost.wav").exists());
        // A second one finds nothing to do.
        let done = run(
            &d.join("work"),
            &ask(&dest, &dir, Mode::Replace),
            &LibraryHost::new(&s, "cloud restore"),
            &stop,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!((done.fetched, done.aside), (0, 0), "{:?}", done.failed);
    }
}
