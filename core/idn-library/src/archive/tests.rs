use super::jobs::{Job, What};
use super::moves::NOT_WRITTEN;
use super::*;
use crate::index::Index;
use crate::listened::ListenedPick;
use crate::server::Caller;
use crate::{META_DIR, kinds};
use idn_common::code::Code;
use idn_open_protocol::channel::{Peer, Reply};
use idn_rclone::place::PutAs;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64};

/// A bucket in memory: told to be down (no answer), or to refuse deletes (as a bucket
/// that keeps versions or locks its objects does).
#[derive(Default)]
struct Mem {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    down: AtomicBool,
    refuse_deletes: AtomicBool,
    /// Every call is refused for its sign-in.
    refuse_sign_in: AtomicBool,
    /// It says no more of an object than its size.
    size_only: AtomicBool,
    /// Objects put.
    puts: AtomicU64,
    /// Puts of a key with this ending are refused.
    refuse_puts: Mutex<Option<String>>,
    /// Down as soon as the next put is done (its object there, nothing said after).
    down_after_put: AtomicBool,
    /// Done once, as the next put's object is there.
    after_put: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Done once, as the next delete is asked for.
    on_remove: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Fetches wait while it is set; how many were begun.
    hold_fetches: AtomicBool,
    /// A put or a fetch of a key with this in it waits half way, asking whether it goes on.
    hold_halfway: Mutex<Option<String>>,
    fetches: AtomicU64,
    /// Bytes given out by `fetch` (what a resumed fetch didn't ask again).
    fetched: AtomicU64,
    /// The type each object was sent with.
    types: Mutex<BTreeMap<String, String>>,
}

impl Mem {
    fn up(&self) -> io::Result<()> {
        if self.down.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "object store: connection refused",
            ));
        }
        if self.refuse_sign_in.load(Ordering::Relaxed) {
            return Err(io::Error::other(idn_s3::Refusal {
                status: 403,
                code: Some("InvalidAccessKeyId".into()),
                key_refused: false,
            }));
        }
        Ok(())
    }
    /// Waits while `key` is held half way: whether it goes on after `done` of `size` bytes.
    fn halfway(
        &self,
        key: &str,
        (done, size): (u64, u64),
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let held = || {
            let of = self.hold_halfway.lock_ok();
            of.as_ref().is_some_and(|of| key.contains(of.as_str()))
        };
        while held() {
            if !progress(done, size) {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
    fn hold(&self, of: &str) {
        *self.hold_halfway.lock_ok() = Some(of.to_owned());
    }
    fn let_go(&self) {
        *self.hold_halfway.lock_ok() = None;
    }
    fn has(&self, key: &str) -> bool {
        self.objects.lock_ok().contains_key(key)
    }
}

/// A store's refusal.
fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        idn_s3::Refusal {
            status: 403,
            code: Some("AccessDenied".into()),
            key_refused: false,
        },
    )
}

impl Bucket for Mem {}

impl Place for Mem {
    fn reach(&self, _folder: &str) -> io::Result<()> {
        self.up()
    }
    fn files(
        &self,
        dir: &str,
        each: &mut dyn FnMut(idn_rclone::place::Entry) -> io::Result<()>,
    ) -> io::Result<()> {
        self.up()?;
        let under = format!("{dir}/");
        for (k, b) in self.objects.lock_ok().iter() {
            if let Some(path) = k.strip_prefix(under.trim_start_matches('/')) {
                each(idn_rclone::place::Entry {
                    path: path.to_owned(),
                    size: b.len() as u64,
                    modified: 0,
                })?;
            }
        }
        Ok(())
    }
    fn folders(&self, _dir: &str) -> io::Result<Vec<String>> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn put(
        &self,
        key: &str,
        path: &Path,
        with: PutAs<'_>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.up()?;
        if let Some(ending) = self.refuse_puts.lock_ok().as_deref()
            && key.ends_with(ending)
        {
            return Err(denied());
        }
        let b = std::fs::read(path)?;
        let n = b.len() as u64;
        self.halfway(key, (n / 2, n), progress)?;
        if !progress(n, n) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        self.objects.lock_ok().insert(key.to_owned(), b);
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.types
            .lock_ok()
            .insert(key.to_owned(), with.content_type.to_owned());
        let then = self.after_put.lock_ok().take();
        if let Some(then) = then {
            then();
        }
        if self.down_after_put.swap(false, Ordering::Relaxed) {
            self.down.store(true, Ordering::Relaxed);
        }
        Ok(())
    }
    fn read_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        self.up()?;
        Ok(self.objects.lock_ok().get(key).map(|b| {
            let from = (start as usize).min(b.len());
            let to = (start.saturating_add(len) as usize).min(b.len());
            (b[from..to].to_vec(), b.len() as u64)
        }))
    }
    fn fetch(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.up()?;
        let Some(b) = self.objects.lock_ok().get(key).cloned() else {
            return Ok(false);
        };
        self.fetches.fetch_add(1, Ordering::Relaxed);
        idn_common::testing::wait_for("the fetch let go on", Duration::from_secs(60), || {
            !self.hold_fetches.load(Ordering::Relaxed)
        });
        // (As the store's client: carried on after what `PATH.part` holds.)
        let mut name = path.file_name().unwrap().to_os_string();
        name.push(".part");
        let part = path.with_file_name(name);
        let mut have = std::fs::read(&part).unwrap_or_default();
        if have.len() > b.len() {
            have.clear();
        }
        if have.len() < b.len() / 2 {
            let more = &b[have.len()..b.len() / 2];
            self.fetched.fetch_add(more.len() as u64, Ordering::Relaxed);
            have.extend_from_slice(more);
            std::fs::write(&part, &have)?;
        }
        self.halfway(key, (have.len() as u64, b.len() as u64), progress)?;
        let rest = &b[have.len()..];
        self.fetched.fetch_add(rest.len() as u64, Ordering::Relaxed);
        have.extend_from_slice(rest);
        std::fs::write(&part, &have)?;
        progress(b.len() as u64, b.len() as u64);
        std::fs::rename(&part, path)?;
        Ok(true)
    }
    fn size(&self, key: &str) -> io::Result<Option<u64>> {
        self.up()?;
        Ok(self.objects.lock_ok().get(key).map(|b| b.len() as u64))
    }
    fn check_kept(
        &self,
        key: &str,
        sent: &Sent<'_>,
        read: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<Found> {
        self.up()?;
        let Some(b) = self.objects.lock_ok().get(key).cloned() else {
            return Ok(Found::NotThere);
        };
        if !read(b.len() as u64) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        Ok(if b.len() as u64 != sent.size {
            Found::Differs
        } else if self.size_only.load(Ordering::Relaxed) {
            Found::SameSize
        } else if idn_common::hex::hex(&<sha2::Sha256 as sha2::Digest>::digest(&b)) == sent.sha256 {
            Found::Same("sha256".into())
        } else {
            Found::Differs
        })
    }
    fn rename(&self, _from: &str, _to: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn remove_all(&self, _dir: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn read(
        &self,
        key: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.up()?;
        let Some(b) = self.objects.lock_ok().get(key).cloned() else {
            return Ok(None);
        };
        sink(&b)?;
        Ok(Some(b.len() as u64))
    }
    fn keeps_times(&self) -> bool {
        false
    }
    fn remove(&self, key: &str) -> io::Result<()> {
        self.up()?;
        let first = self.on_remove.lock_ok().take();
        if let Some(first) = first {
            first();
        }
        if self.refuse_deletes.load(Ordering::Relaxed) {
            return Err(denied());
        }
        self.objects.lock_ok().remove(key);
        Ok(())
    }
}

/// The key of the item `id` of `Sunday/clip.mp4` with nothing random in it: another
/// library's, or one from before.
fn clip_key(id: &str) -> String {
    format!("Lib/Sunday/clip ({id}).mp4")
}

/// The key item `id` of `s` (here or in the trash) is archived under.
fn key_of(s: &LibraryServer, id: &str) -> String {
    let ix = s.index.lock_ok();
    let e = ix.get(id).or_else(|| ix.trash.get(id).map(|t| &t.entry));
    e.unwrap().archived.as_ref().unwrap().key.clone()
}

/// Whether `key` is `before (ID-RANDOM)after`, RANDOM 8 hex digits.
fn is_new_key(key: &str, before: &str, id: &str, after: &str) -> bool {
    key.strip_prefix(&format!("{before} ({id}-"))
        .and_then(|k| k.strip_suffix(&format!("){after}")))
        .is_some_and(|r| r.len() == 8 && r.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn settings() -> ArchiveSettings {
    ArchiveSettings {
        location: "loc-archive".into(),
        retry_min: Duration::from_secs(1),
        retry_max: Duration::from_secs(2),
        // (An item read a moment ago is archived all the same, but where a test asks.)
        drop_idle: Duration::ZERO,
        ..Default::default()
    }
}

/// When something went into the trash, for it to be past its days there: not before 2024, which
/// is taken as a clock with no date yet, and dated now.
const TRASHED_AT: u64 = 1_704_067_200;

/// A library with one item of `n` bytes at `Sunday/clip.mp4` (its time `mtime` when
/// given), served with the bucket `mem`: the server, the item's id and its bytes.
fn library(
    name: &str,
    mem: &Arc<Mem>,
    n: usize,
    mtime: Option<u64>,
) -> (
    idn_common::testing::TempDir,
    Arc<LibraryServer>,
    String,
    Vec<u8>,
) {
    let base = idn_common::testing::TempDir::new(name);
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    let id = add(&base, &s, "clip.mp4", n, mtime);
    let bytes = std::fs::read(s.path_of(&id).unwrap()).unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    (base, s, id, bytes)
}

/// A file of `n` bytes named `name` taken into `Sunday/` (moved in: its time kept). Its
/// bytes start with its name: files of other names are other items (the library takes a
/// file it holds already as that item).
fn add(base: &Path, s: &LibraryServer, name: &str, n: usize, mtime: Option<u64>) -> String {
    let src = base.join(name);
    let mut bytes: Vec<u8> = name.bytes().take(n).collect();
    bytes.extend((bytes.len()..n).map(|i| (i * 7 % 251) as u8));
    std::fs::write(&src, &bytes).unwrap();
    if let Some(t) = mtime {
        std::fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(t))
            .unwrap();
    }
    s.import(&src, "Sunday", false).unwrap().id
}

fn peer() -> Peer {
    Peer {
        fingerprint: "cd".repeat(32),
        name: "BOOTH".into(),
        kind: "app".into(),
    }
}

/// Archived: the object in the bucket under its plain name, the file gone from the
/// folder, the entry kept (size, SHA-256) and marked, its small files beside it kept, the
/// feed told; a look at the folder keeps it.
#[test]
fn an_archived_item_keeps_its_entry_and_side_files() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-one", &mem, 3000, None);
    let thumb = crate::thumb_file(s.dir(), &id);
    std::fs::create_dir_all(thumb.parent().unwrap()).unwrap();
    std::fs::write(&thumb, b"jpeg").unwrap();
    let before = s.item(&id).unwrap();
    let (_, seq, _) = s.changes(0, Duration::ZERO);

    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    assert!(is_new_key(&key, "Lib/Sunday/clip", &id, ".mp4"), "{key}");
    assert_eq!(mem.objects.lock_ok()[&key], bytes);
    assert_eq!(mem.types.lock_ok()[&key], "video/mp4");
    assert!(
        !s.dir().join("Sunday/clip.mp4").exists(),
        "gone from the folder"
    );
    assert!(thumb.exists(), "its thumbnail kept");
    let it = s.item(&id).unwrap();
    assert!(it.archived && it.archived_at > 0);
    assert_eq!((it.size, &it.sha256), (before.size, &before.sha256));
    assert!(it.rev > before.rev);
    let (c, _, _) = s.changes(seq, Duration::ZERO);
    assert!(c.iter().any(|c| c.kind == "archived" && c.id == id));

    // A look at the folder keeps it; the catalog lists it so, and filters by it.
    s.rescan();
    assert!(s.item(&id).unwrap().archived);
    let only = |filter: Value| -> usize {
        match s.request(&peer(), kinds::CATALOG, filter.to_string().as_bytes()) {
            Some(Reply::Ok(b)) => crate::Catalog::from_json(&serde_json::from_slice(&b).unwrap())
                .unwrap()
                .items
                .len(),
            _ => panic!("no catalog"),
        }
    };
    assert_eq!(only(json!({"archived": true})), 1);
    assert_eq!(only(json!({"archived": false})), 0);
    assert_eq!(only(json!({"pinned": true})), 0);

    // What needs the file here is refused with `archived`.
    assert!(s.local_path(&id).unwrap_err().starts_with(ARCHIVED));
    let e = s.local(&json!({"op": "file", "id": id})).unwrap_err();
    assert!(e.starts_with(ARCHIVED), "{e}");
    let other = s.dir().join("new.mp4");
    std::fs::write(&other, b"new bytes").unwrap();
    let e = s
        .replace_from(&id, &other, crate::merge::Rev::default(), "test")
        .unwrap_err();
    assert!(e.starts_with(ARCHIVED), "{e}");
    // A move changes its place, not its object.
    let path = s.move_item(&id, "Archive", None).unwrap().path;
    assert_eq!(path, "Archive/clip.mp4");
    assert_eq!(key_of(&s, &id), key);
    assert!(mem.has(&key));
}

/// What an archive keeps, byte for byte, of an item and of a recording of two tracks, one in
/// two parts: the names of the objects, what each was sent as, the index's record of it and
/// what the feed tells. Archives are in buckets already: none of these changes. Brought
/// back, the entry is as it was but for its last use and its place in the changes.
#[test]
fn what_an_archive_keeps_stays_as_it_is() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, clip, _) = library("lib-archive-layout", &mem, 3000, Some(1_600_000_000));
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let rec = s.id_of("Recordings/Sunday").unwrap();
    let entry = |id: &str| s.index.lock_ok().get(id).unwrap().clone();
    let plain = |mut e: Entry| {
        (e.rev, e.used) = (0, 0);
        e.to_json().to_string()
    };
    let files = ["01 Vox.wav", "02 Keys part 2.wav", "02 Keys.wav"].map(|f| {
        let at = dir.join(f);
        let m = std::fs::metadata(&at).unwrap();
        let sha = index::sha256_of(&at, 0).unwrap();
        (f, m.len(), index::mtime_of(&m), sha)
    });
    let small = [crate::recording::MARKERS, crate::recording::SESSION].map(|f| {
        let at = dir.join(f);
        let m = std::fs::metadata(&at).unwrap();
        let sha = index::sha256_of(&at, 0).unwrap();
        (f, m.len(), index::mtime_of(&m), sha)
    });
    let (mut before, rec_before) = (entry(&clip), entry(&rec));
    let mut facts = crate::recording::listing(&dir, rec_before.size, rec_before.mtime);
    facts.as_object_mut().unwrap().remove("growing");
    let (_, seq, _) = s.changes(0, Duration::ZERO);

    s.archive_one(&clip, &go).unwrap();
    s.archive_one(&rec, &go).unwrap();
    let (key, of) = (key_of(&s, &clip), key_of(&s, &rec));
    assert!(is_new_key(&key, "Lib/Sunday/clip", &clip, ".mp4"), "{key}");
    assert!(is_new_key(&of, "Lib/Recordings/Sunday", &rec, ""), "{of}");
    let mut names = vec![key.clone()];
    names.extend(
        files
            .iter()
            .chain(&small)
            .map(|(f, ..)| format!("{of}/{f}")),
    );
    names.sort();
    let sent: Vec<String> = mem.objects.lock_ok().keys().cloned().collect();
    assert_eq!(sent, names);
    let types = mem.types.lock_ok().clone();
    for (k, t) in &types {
        let want = match k.rsplit('.').next() {
            Some("mp4") => "video/mp4",
            Some("json") => "application/json",
            _ => "audio/wav",
        };
        assert_eq!(t, want, "{k}");
    }
    let (a, b) = (entry(&clip), entry(&rec));
    let at = a.archived.as_ref().unwrap().at;
    assert_eq!(
        a.to_json()["archived"].to_string(),
        format!(r#"{{"at":{at},"key":"{key}","verified":"sha256"}}"#)
    );
    let listed = |files: &[(&str, u64, u64, String)]| {
        let one = |(f, size, mtime, sha): &(&str, u64, u64, String)| {
            format!(r#"{{"file":"{f}","mtime":{mtime},"sha256":"{sha}","size":{size}}}"#)
        };
        files.iter().map(one).collect::<Vec<_>>().join(",")
    };
    let rec_at = b.archived.as_ref().unwrap().at;
    assert_eq!(
        b.to_json()["archived"].to_string(),
        format!(
            r#"{{"at":{rec_at},"facts":{facts},"files":[{}],"key":"{of}","small":[{}],"verified":"sha256"}}"#,
            listed(&files),
            listed(&small)
        )
    );
    let (c, seq, _) = s.changes(seq, Duration::ZERO);
    let told = |c: &[index::Change], kind: &str| -> Vec<(String, String)> {
        c.iter()
            .filter(|c| c.kind == kind)
            .map(|c| {
                let d = c.detail.clone().unwrap_or_default();
                (c.id.clone(), d.to_string())
            })
            .collect()
    };
    assert_eq!(
        told(&c, "archived"),
        [
            (clip.clone(), format!(r#"{{"at":{at},"key":"{key}"}}"#)),
            (
                rec.clone(),
                format!(r#"{{"at":{rec_at},"files":3,"key":"{of}"}}"#)
            ),
        ]
    );

    s.restore_one(&clip, &go).unwrap();
    s.restore_one(&rec, &go).unwrap();
    // (Its bytes were read before they were put back; a recording has no SHA-256.)
    before.sha_here = true;
    assert_eq!(plain(entry(&clip)), plain(before));
    assert_eq!(plain(entry(&rec)), plain(rec_before));
    for (f, size, mtime, sha) in &files {
        let m = std::fs::metadata(dir.join(f)).unwrap();
        assert_eq!((m.len(), index::mtime_of(&m)), (*size, *mtime), "{f}");
        assert_eq!(&index::sha256_of(&dir.join(f), 0).unwrap(), sha);
    }
    assert!(mem.objects.lock_ok().is_empty());
    let (c, _, _) = s.changes(seq, Duration::ZERO);
    let null = || "null".to_owned();
    assert_eq!(told(&c, "restored"), [(clip, null()), (rec, null())]);
}

/// A restore finds what an earlier try fetched whole: used when it is right, fetched again
/// when it isn't; the same for an item and for a recording's file.
#[test]
fn a_restore_checks_what_an_earlier_try_fetched() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, clip, bytes) = library("lib-archive-earlier", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let rec = s.id_of("Recordings/Sunday").unwrap();
    let vox = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    for (id, name, own) in [(&clip, "clip.mp4", &bytes), (&rec, "01 Vox.wav", &vox)] {
        for right in [true, false] {
            s.archive_one(id, &go).unwrap();
            let all: u64 = {
                let objects = mem.objects.lock_ok();
                objects.values().map(|b| b.len() as u64).sum()
            };
            let tmp = s.dir().join(META_DIR).join(ARCHIVE_DIR).join("restore");
            std::fs::create_dir_all(tmp.join(id)).unwrap();
            let left = if right {
                own.clone()
            } else {
                vec![9; own.len()]
            };
            std::fs::write(tmp.join(id).join(name), left).unwrap();
            // (A recording's small files are in its folder still: not fetched.)
            let small: u64 = {
                let ix = s.index.lock_ok();
                let a = ix.get(id).unwrap().archived.as_ref().unwrap();
                a.small.iter().map(|f| f.size).sum()
            };
            mem.fetched.store(0, Ordering::Relaxed);
            s.restore_one(id, &go).unwrap();
            let had = if right { own.len() as u64 } else { 0 };
            assert_eq!(
                mem.fetched.load(Ordering::Relaxed),
                all - had - small,
                "{name}"
            );
            assert!(!tmp.join(id).exists());
        }
    }
    assert_eq!(std::fs::read(s.path_of(&clip).unwrap()).unwrap(), bytes);
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), vox);
}

/// A recording's file an earlier try put at its place is neither fetched again nor asked room
/// for; the others are, and the recording is whole.
#[test]
fn a_restore_goes_on_after_the_files_already_at_their_places() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, _, _) = library("lib-archive-placed", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    let vox = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    let keys = std::fs::read(dir.join("02 Keys.wav")).unwrap();
    s.archive_one(&id, &go).unwrap();
    let files = s
        .index
        .lock_ok()
        .get(&id)
        .unwrap()
        .archived
        .clone()
        .unwrap()
        .files;
    let kept = files.iter().find(|f| f.file == "01 Vox.wav").unwrap();
    std::fs::write(dir.join("01 Vox.wav"), &vox).unwrap();
    set_time(&dir.join("01 Vox.wav"), kept.mtime);
    mem.fetched.store(0, Ordering::Relaxed);
    s.restore_one(&id, &go).unwrap();
    let all: u64 = files.iter().map(|f| f.size).sum();
    assert_eq!(mem.fetched.load(Ordering::Relaxed), all - kept.size);
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), vox);
    assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), keys);
}

/// What was fetched on another disk than its place's is copied there with the index let go, and
/// stops when the job does; the restored files are whole, with no copy left beside them.
#[cfg(unix)]
#[test]
fn a_restore_to_another_disk_copies_beside_the_place() {
    use idn_common::testing::skip;
    /// A folder gone when dropped.
    struct Other(PathBuf);
    impl Drop for Other {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, id, bytes) = library("lib-archive-other-disk", &mem, 3000, LONG_AGO);
    let other = Path::new("/dev/shm").join(format!("idn-restore-{}", index::new_id()));
    if std::fs::create_dir(&other).is_err() {
        skip("host", "no /dev/shm to make a second disk of");
        return;
    }
    let other = Other(other);
    if !idn_common::fsutil::other_disk(&other.0, s.dir()) {
        skip("host", "the tests' folder is on /dev/shm itself");
        return;
    }
    s.archive_one(&id, &go).unwrap();
    let sunday = s.dir().join("Sunday");
    std::fs::create_dir_all(&sunday).unwrap();
    let left = || {
        let names = std::fs::read_dir(&sunday).unwrap().flatten();
        let names = names.map(|f| f.file_name().to_string_lossy().into_owned());
        names.collect::<Vec<_>>()
    };
    let from = other.0.join("one");
    std::fs::write(&from, &bytes).unwrap();
    let far = [(String::new(), from, sunday.join("clip.mp4"))];
    {
        let _held = s.index.lock_ok();
        let made = super::moves::Beside::made(&far, &go).unwrap();
        assert_eq!(left().len(), 1);
        drop(made);
        assert_eq!(left(), Vec::<String>::new());
        let r = super::moves::Beside::made(&far, &AtomicBool::new(true));
        assert_eq!(code_of(r.map(drop)), Code::Cancelled);
        assert_eq!(left(), Vec::<String>::new());
    }
    // (The folder files are fetched to is on the other disk.)
    let archive = s.dir().join(META_DIR).join(ARCHIVE_DIR);
    std::fs::create_dir_all(&archive).unwrap();
    let _ = std::fs::remove_dir_all(archive.join("restore"));
    std::os::unix::fs::symlink(&other.0, archive.join("restore")).unwrap();
    s.restore_one(&id, &go).unwrap();
    assert_eq!(std::fs::read(s.path_of(&id).unwrap()).unwrap(), bytes);
    assert_eq!(left(), ["clip.mp4"]);
}

/// A restore looks at the free space before anything is fetched; the item stays where it is, and
/// comes back once there is room.
#[test]
fn a_restore_with_no_room_fetches_nothing() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, id, bytes) = library("lib-archive-no-room", &mem, 3000, LONG_AGO);
    s.archive_one(&id, &go).unwrap();
    let size = |n: u64| s.index.lock_ok().items.get_mut(&id).unwrap().size = n;
    size(1 << 60);
    assert_eq!(code_of(s.restore_one(&id, &go)), Code::NoRoom);
    assert_eq!(mem.fetches.load(Ordering::Relaxed), 0);
    assert_eq!(state(&s, &id), "cloud");
    assert!(!s.dir().join("Sunday/clip.mp4").exists());
    size(3000);
    s.restore_one(&id, &go).unwrap();
    assert_eq!(std::fs::read(s.path_of(&id).unwrap()).unwrap(), bytes);
}

/// Every code an item is refused or a job fails with is one of the list told to programs.
#[test]
fn a_call_for_no_such_item_says_so_by_its_code() {
    let mem = Arc::new(Mem::default());
    let (_base, s, ..) = library("lib-archive-no-item", &mem, 100, None);
    for r in [
        s.archive(Some("0123456789abcdef"), None),
        s.archive_copy(Some("0123456789abcdef"), None),
        s.archive_restore(Some("0123456789abcdef"), None, None),
        s.archive_cancel(Some("0123456789abcdef"), None),
    ] {
        let why = r.unwrap_err();
        assert_eq!(idn_common::code::Refusal::from(why).code, Code::NoSuchItem);
    }
}

/// A file with an archived item's size and time at its place is not taken for the item by
/// them: the restore is refused, and the object stays.
#[test]
fn a_restore_never_takes_a_file_at_its_place_for_the_item() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let t = 1_600_000_000;
    let (_base, s, id, bytes) = library("lib-archive-place-taken", &mem, 3000, Some(t));
    s.archive_one(&id, &go).unwrap();
    let key = key_of(&s, &id);
    let file = s.dir().join("Sunday/clip.mp4");
    std::fs::write(&file, vec![9; 3000]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(t))
        .unwrap();
    let e = s.restore_one(&id, &go).unwrap_err();
    assert!(e.to_string().contains("move that away first"), "{e}");
    assert_eq!(mem.objects.lock_ok()[&key], bytes);
    assert!(s.is_archived(&id));
}

/// An archived item plays from the bucket through the library (ranges as asked; a link
/// as any other), and with bringing back on open off a fetch over the file channel gets
/// it whole from a copy.
#[test]
fn an_archived_item_plays_and_fetches_from_the_bucket() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-read", &mem, 5000, None);
    let off = ArchiveSettings {
        restore_on_open: false,
        ..settings()
    };
    s.set_archive_bucket(off, mem.clone()).unwrap();
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();

    let src = s.archived_source(&id).unwrap();
    assert_eq!(src.size(), bytes.len() as u64);
    assert_eq!(src.read(100, 50).unwrap(), &bytes[100..150]);
    let r = src.answer("GET", Some("bytes=10-19"), crate::proxy::CHUNK);
    assert_eq!(r.status, "206 Partial Content");
    assert_eq!(r.body, &bytes[10..20]);

    // A play link of the library's own links.
    let l = crate::links::Links::new("http://127.0.0.1:1");
    let v = l.make_target("clip.mp4", crate::links::Target::Archived(src));
    let url = v["url"].as_str().unwrap();
    let path = url.strip_prefix("http://127.0.0.1:1").unwrap();
    let r = l.answer(&idn_web::Request {
        method: "GET".into(),
        path: path.into(),
        query: String::new(),
        headers: Default::default(),
        body: Vec::new(),
        peer: std::net::Ipv4Addr::LOCALHOST.into(),
        tls: false,
    });
    // (No range asked for: the whole item.)
    assert_eq!(r.status, "200 OK");
    assert_eq!(r.body, bytes);

    // A fetch: a copy fetched first, then served (and checked) as a file.
    let p = s
        .file_for(&peer(), &format!("{}{id}", crate::FILE_PREFIX), None)
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), bytes);
    assert_eq!(p.file_name().unwrap(), "clip.mp4");
    assert!(s.is_archived(&id), "still archived");
}

/// Two opens of an archived item at once: it is fetched once, and both get it whole.
#[test]
fn an_archived_item_opened_twice_at_once_is_fetched_once() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-twice", &mem, 5000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let before = mem.fetches.load(Ordering::Relaxed);
    mem.hold_fetches.store(true, Ordering::Relaxed);
    let open = || {
        let (s, id) = (s.clone(), id.clone());
        std::thread::spawn(move || s.staged(&id, None))
    };
    let both = [open(), open()];
    // (The list's own hold on the fetch, and one for each open.)
    idn_common::testing::wait_for("both opens at the fetch", Duration::from_secs(30), || {
        let staging = s.archive.staging.lock_ok();
        staging.values().any(|t| Arc::strong_count(t) == 3)
    });
    mem.hold_fetches.store(false, Ordering::Relaxed);
    for t in both {
        let p = t.join().unwrap().unwrap();
        assert_eq!(std::fs::read(p).unwrap(), bytes);
    }
    assert_eq!(mem.fetches.load(Ordering::Relaxed), before + 1);
    assert!(s.archive.staging.lock_ok().is_empty());
    // One that failed is tried again by the next to ask.
    let staged = s.staged(&id, None).unwrap();
    std::fs::remove_file(staged).unwrap();
    mem.down.store(true, Ordering::Relaxed);
    assert!(s.staged(&id, None).is_err());
    mem.down.store(false, Ordering::Relaxed);
    assert!(s.staged(&id, None).is_ok());
}

/// A copy kept from before is served again only when it is the item's: one of its size with
/// other bytes is fetched again, a good one isn't, also after a restart.
#[test]
fn a_staged_copy_is_checked_before_it_is_used_again() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-staged-again", &mem, 5000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let staged = s.staged(&id, None).unwrap();
    let fetched = mem.fetches.load(Ordering::Relaxed);
    // (As after a restart: nothing known of it.)
    s.archive.staged_checked.lock_ok().clear();
    s.staged(&id, None).unwrap();
    assert_eq!(mem.fetches.load(Ordering::Relaxed), fetched);
    std::fs::write(&staged, vec![0xA5; bytes.len()]).unwrap();
    let f = std::fs::File::options().write(true).open(&staged).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000))
        .unwrap();
    drop(f);
    assert_eq!(std::fs::read(s.staged(&id, None).unwrap()).unwrap(), bytes);
    assert_eq!(mem.fetches.load(Ordering::Relaxed), fetched + 1);
}

/// Restored: the file back at its place with its bytes and time, the entry no longer
/// archived, the object deleted; a restore that stopped part way goes on after what it
/// had.
#[test]
fn a_restore_brings_the_file_back_and_goes_on_after_a_stop() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-restore", &mem, 4000, Some(1_600_000_000));
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    // What an earlier try left.
    let tmp = s
        .dir()
        .join(META_DIR)
        .join(ARCHIVE_DIR)
        .join("restore")
        .join(&id);
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("clip.mp4.part"), &bytes[..1000]).unwrap();

    s.restore_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        mem.fetched.load(Ordering::Relaxed),
        3000,
        "only the rest fetched"
    );
    let file = s.dir().join("Sunday/clip.mp4");
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert_eq!(
        index::mtime_of(&std::fs::metadata(&file).unwrap()),
        1_600_000_000
    );
    assert!(!s.item(&id).unwrap().archived);
    assert!(!mem.has(&key), "the object deleted");
    // A look at the folder finds it as kept: no change, its SHA-256 kept.
    assert!(!s.rescan());
    assert!(s.item(&id).unwrap().sha256.is_some());
    // Queued by the request: refused when not archived.
    let v = s.archive_restore(Some(&id), None, None).unwrap();
    assert_eq!(v["skipped"][0]["why"], "not archived");
}

/// The rule: old, big, unpinned items not held in use; never a pinned one, a small one, a
/// new one, one whose new bytes are coming in or a recording. Asked by hand, one held in use
/// by a mark is archived; a pinned one and a recording aren't.
#[test]
fn the_rule_archives_only_what_it_may() {
    let mem = Arc::new(Mem::default());
    let old = Some(1_500_000_000);
    let (base, s, id, _) = library("lib-archive-rule", &mem, 2 << 20, old);
    let pinned = add(&base, &s, "pinned.mp4", 2 << 20, old);
    let small = add(&base, &s, "small.mp4", 1000, old);
    let new = add(&base, &s, "new.mp4", 2 << 20, None);
    let held = add(&base, &s, "held.mp4", 2 << 20, old);
    let coming = add(&base, &s, "coming.mp4", 2 << 20, old);
    {
        let mut ix = s.index.lock_ok();
        for i in [&id, &pinned, &small, &held, &coming] {
            ix.items.get_mut(i.as_str()).unwrap().added = 1_500_000_000;
        }
    }
    s.pin(&pinned, true).unwrap();
    s.marks("show", "add", std::slice::from_ref(&held)).unwrap();
    // New bytes offered for one (an upload replacing it).
    let offer = json!({"id": coming, "size": 10});
    assert!(matches!(
        s.request(&peer(), kinds::REPLACE, offer.to_string().as_bytes()),
        Some(Reply::Ok(_))
    ));
    let rec = s.dir().join("Recordings/Sunday 1");
    std::fs::create_dir_all(&rec).unwrap();
    std::fs::write(rec.join("session.json"), br#"{"rate":48000,"tracks":[]}"#).unwrap();
    s.rescan();
    let rec_id = s.id_of("Recordings/Sunday 1").unwrap();

    // The rule off: nothing.
    assert!(s.archive_rule_now().unwrap().is_empty());
    let on = ArchiveSettings {
        after_days: 30,
        ..settings()
    };
    s.set_archive_bucket(on, mem.clone()).unwrap();
    let queued = s.archive_rule_now().unwrap();
    s.archive_stop();
    assert_eq!(queued, vec![id.clone()]);
    let _ = (&small, &new);

    // By hand: a marked item yes; a pinned one, a recording and one whose bytes are coming
    // in, no.
    let v = s.archive(Some(&held), None).unwrap();
    assert_eq!(v["queued"], json!([held]));
    let v = s.archive(Some(&pinned), None).unwrap();
    assert_eq!(v["skipped"][0]["code"], "pinned");
    let v = s.archive(Some(&rec_id), None).unwrap();
    assert!(
        v["skipped"][0]["why"]
            .as_str()
            .unwrap()
            .contains("recording")
    );
    let v = s.archive(Some(&coming), None).unwrap();
    assert!(
        v["skipped"][0]["why"]
            .as_str()
            .unwrap()
            .contains("coming in")
    );
    s.archive_stop();
}

/// Another item archived from a place one was archived from before (moved since, or in the
/// trash) gets an object of its own: each comes back as itself, and one leaving the trash
/// for good takes only its own.
#[test]
fn an_item_archived_from_anothers_old_place_never_takes_its_object() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, bytes) = library("lib-archive-same-place", &mem, 3000, None);
    let go = AtomicBool::new(false);
    s.archive_one(&id, &go).unwrap();
    s.move_item(&id, "Archive", None).unwrap();
    // Another file of the same name, at the place the first had.
    let next = |byte: u8| -> (String, Vec<u8>) {
        let src = base.join("clip.mp4");
        let b = vec![byte; 3000];
        std::fs::write(&src, &b).unwrap();
        let e = s.import(&src, "Sunday", false).unwrap();
        assert_eq!(e.path, "Sunday/clip.mp4");
        (e.id, b)
    };
    let (second, second_bytes) = next(2);
    s.archive_one(&second, &go).unwrap();
    let second_key = key_of(&s, &second);
    // That one deleted, a third there: archived too.
    s.delete(&second, "test", None).unwrap();
    let (third, third_bytes) = next(3);
    s.archive_one(&third, &go).unwrap();
    assert_eq!(mem.objects.lock_ok().len(), 3);
    // The second leaves the trash for good, with its own object alone.
    s.index.lock_ok().trash.get_mut(&second).unwrap().at = TRASHED_AT;
    s.delete_due();
    assert!(!mem.has(&second_key));
    assert_eq!(mem.objects.lock_ok().len(), 2);
    assert_ne!(second_bytes, third_bytes);
    for (i, want) in [(&id, &bytes), (&third, &third_bytes)] {
        s.restore_one(i, &go).unwrap();
        assert_eq!(&std::fs::read(s.path_of(i).unwrap()).unwrap(), want);
    }
    assert!(mem.objects.lock_ok().is_empty());
}

/// Deleted: into the trash with its object kept; once the trash's days are up the entry
/// goes, then the object. A bucket that refuses the delete is tried its times, counted,
/// and the object left.
#[test]
fn a_deleted_archived_item_goes_from_the_bucket_after_the_trash_days() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-archive-delete", &mem, 3000, None);
    no_tidying(&s);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    s.delete(&id, "test", None).unwrap();
    assert!(mem.has(&key), "kept for the trash's days");
    s.delete_due();
    assert!(mem.has(&key));
    // Restored from the trash: archived still, at its place.
    let e = s.restore(&id).unwrap();
    assert!(e.archived.is_some());
    s.delete(&id, "test", None).unwrap();
    s.index.lock_ok().trash.get_mut(&id).unwrap().at = TRASHED_AT;
    s.delete_due();
    assert!(!mem.has(&key));
    assert!(s.index.lock_ok().trash.is_empty());

    // Refused: tried 3 times, then left and counted.
    let other = add(&base, &s, "other.mp4", 3000, None);
    s.archive_one(&other, &AtomicBool::new(false)).unwrap();
    let other_key = key_of(&s, &other);
    s.delete(&other, "test", None).unwrap();
    s.index.lock_ok().trash.get_mut(&other).unwrap().at = TRASHED_AT;
    mem.refuse_deletes.store(true, Ordering::Relaxed);
    for _ in 0..3 {
        s.delete_due();
    }
    assert!(mem.has(&other_key), "left in the bucket");
    assert_eq!(s.archive_status()["delete_failed"], 1);
    assert!(s.index.lock_ok().trash.is_empty());
}

/// Restored from the trash as its object is being deleted: too late, and said so. (It was
/// listed again, its only bytes gone a moment later.) With the bucket out of reach the item
/// has left the trash all the same, its object noted; with the index not to be written, both
/// stay and it can be restored.
#[test]
fn a_restore_from_the_trash_comes_before_the_delete_or_is_refused() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-archive-restore-race", &mem, 3000, None);
    no_tidying(&s);
    let go = AtomicBool::new(false);
    let trashed = |id: &str| -> String {
        s.archive_one(id, &go).unwrap();
        let key = key_of(&s, id);
        s.delete(id, "test", None).unwrap();
        s.index.lock_ok().trash.get_mut(id).unwrap().at = TRASHED_AT;
        key
    };
    let key = trashed(&id);
    let writable = unwritable(&s);
    s.delete_due();
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    assert!(mem.has(&key) && s.index.lock_ok().trash.contains_key(&id));
    assert!(s.index.lock_ok().unneeded.is_empty());

    let said = Arc::new(Mutex::new(None));
    let (lib, late, to) = (Arc::downgrade(&s), id.clone(), said.clone());
    *mem.on_remove.lock_ok() = Some(Box::new(move || {
        *to.lock_ok() = Some(lib.upgrade().unwrap().restore(&late).err());
    }));
    s.delete_due();
    let e = said.lock_ok().take().expect("asked for").expect("refused");
    assert!(e.contains("not in the trash"), "{e}");
    assert!(!mem.has(&key));
    assert!(s.item(&id).is_none() && s.index.lock_ok().trash.is_empty());

    let other = add(&base, &s, "other.mp4", 3000, None);
    let key = trashed(&other);
    mem.down.store(true, Ordering::Relaxed);
    s.delete_due();
    assert!(s.restore(&other).is_err());
    assert!(mem.has(&key));
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    assert_eq!(Index::load(s.dir()).unwrap().unneeded.len(), 1);
    mem.down.store(false, Ordering::Relaxed);
    until_deleted(&s);
    assert!(!mem.has(&key));
}

/// The bucket down: a read fails at once, saying so; a job waits and is tried again once
/// it answers; items in the folder are not touched.
#[test]
fn a_bucket_down_is_said_and_waited_for() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-archive-down", &mem, 3000, None);
    let local = add(&base, &s, "local.mp4", 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    mem.down.store(true, Ordering::Relaxed);
    let e = s.archived_source(&id).unwrap().read(0, 10).unwrap_err();
    assert!(e.to_string().starts_with(BUCKET_UNREACHABLE), "{e}");
    let r = s
        .archived_source(&id)
        .unwrap()
        .answer("GET", None, crate::proxy::CHUNK);
    assert_eq!(r.status, "503 Service Unavailable");
    assert!(s.path_of(&local).is_some());

    // A job on the archive's thread: waits, said in the status, then done.
    assert_eq!(
        s.archive(Some(&local), None).unwrap()["queued"],
        json!([local])
    );
    let until = Instant::now() + Duration::from_secs(10);
    while s.archive_status()["waiting_s"].is_null() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    let st = s.archive_status();
    assert!(
        st["last_error"]
            .as_str()
            .unwrap()
            .starts_with(BUCKET_UNREACHABLE),
        "{st}"
    );
    // (Waiting, or being tried again just now.)
    assert!(st["queued"] == 1 || !st["running"].is_null(), "{st}");
    mem.down.store(false, Ordering::Relaxed);
    let until = Instant::now() + Duration::from_secs(20);
    while !s.is_archived(&local) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(s.is_archived(&local));
    // The job went through: the status says no error any more.
    let until = Instant::now() + Duration::from_secs(5);
    while !s.archive_status()["last_error"].is_null() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(s.archive_status()["last_error"].is_null());
}

/// Settings of an archive that are refused show in its status, until an archive is set.
#[test]
fn a_refused_setting_is_the_status_last_error() {
    let base = idn_common::testing::TempDir::new("idn-library-archive-refused");
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    assert!(s.archive_status()["last_error"].is_null());
    s.archive_refused("no such folder");
    let st = s.archive_status();
    let why = st["last_error"].as_str().unwrap();
    assert!(
        why.contains("no such folder") && st["location"].is_null(),
        "{st}"
    );
    let mem = Arc::new(Mem::default());
    s.set_archive_bucket(settings(), mem).unwrap();
    assert!(s.archive_status()["last_error"].is_null());
}

/// Protected: not deleted (nor in use, nor with its attachments), replaced or merged away
/// until unprotected; archived all the same. Unprotected by an administrator or by who
/// protected it.
#[test]
fn a_protected_item_is_kept_until_unprotected() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-protect", &mem, 3000, None);
    let it = s.protect(&id, true, "BOOTH (ann)").unwrap();
    assert_eq!(it.protected.as_ref().unwrap().by, "BOOTH (ann)");
    let e = s.delete(&id, "test", None).unwrap_err();
    assert!(e.starts_with(index::PROTECTED), "{e}");
    let e = s.delete(&id, "test", Some("clip.mp4")).unwrap_err();
    assert!(e.starts_with(index::PROTECTED), "{e}");
    let other = s.dir().join("new.mp4");
    std::fs::write(&other, b"new bytes").unwrap();
    let e = s
        .replace_from(&id, &other, crate::merge::Rev::default(), "test")
        .unwrap_err();
    assert!(e.starts_with(index::PROTECTED), "{e}");
    // A copy of it: the protected one isn't merged away.
    std::fs::write(s.dir().join("Sunday/copy.mp4"), &bytes).unwrap();
    s.rescan();
    let copy = s.id_of("Sunday/copy.mp4").unwrap();
    {
        let mut ix = s.index.lock_ok();
        let e = ix.items[&copy].clone();
        let sha = ix.items[&id].sha256.clone().unwrap();
        ix.set_sha(&copy, (e.size, e.mtime), sha);
        let who = Caller::local(&Value::Null);
        let (merged, refused) = ix
            .merge(&who, &copy, std::slice::from_ref(&id), "test", None, true)
            .unwrap();
        assert!(merged.is_empty());
        assert!(refused[0].1.starts_with(index::PROTECTED), "{refused:?}");
    }
    // Archived all the same.
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    // Unprotected: a viewer can't, another operator can't, an administrator can.
    let ask = |who: &Caller| request(&s, who, kinds::UNPROTECT, &json!({ "id": id }));
    let viewer = Caller {
        machine: "BOOTH".into(),
        fingerprint: String::new(),
        user: "ann".into(),
        role: "viewer".into(),
    };
    assert!(ask(&viewer).unwrap().is_err());
    let other_op = Caller {
        machine: "FOH".into(),
        fingerprint: String::new(),
        user: String::new(),
        role: "operator".into(),
    };
    assert!(ask(&other_op).unwrap().is_err());
    let admin = Caller::local(&Value::Null);
    let v = ask(&admin).unwrap().unwrap();
    assert!(v["protected"].is_null());
    s.delete(&id, "test", None).unwrap();
}

/// The listened-to log: off by default; on, each link and fetch written with who asked;
/// read per item and per time range, a page at a time; administrators only.
#[test]
fn the_listened_log_says_who_played_what() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-archive-listened", &mem, 3000, None);
    let other = add(&base, &s, "other.mp4", 3000, None);
    s.note_played(&peer(), &Value::Null, &id, "link");
    let read = |id: Option<&str>, to: u64, after: u64, limit: usize| {
        s.listened(&ListenedPick {
            id: id.map(str::to_owned),
            to,
            after,
            limit,
            ..ListenedPick::default()
        })
    };
    let off = read(None, u64::MAX, 0, 10);
    assert!(off.is_empty() && !off.on);
    assert!(s.set_listened(true, 0).is_err());
    s.set_listened(true, 365).unwrap();
    s.note_played(&peer(), &Value::Null, &id, "link");
    s.note_played(&peer(), &Value::Null, &other, "link");
    s.file_for(&peer(), &format!("{}{id}", crate::FILE_PREFIX), None)
        .unwrap()
        .unwrap();
    let all = read(None, u64::MAX, 0, 2);
    assert!(all.on);
    assert_eq!(all.len(), 2);
    assert_eq!(all.entries[0].machine, "BOOTH");
    assert_eq!(all.entries[0].how, "link");
    let rest = read(None, u64::MAX, all.next.unwrap(), 2);
    assert_eq!(rest.len(), 1);
    assert_eq!(rest.entries[0].how, "fetch");
    assert_eq!(rest.next, None);
    assert_eq!(read(Some(&id), u64::MAX, 0, 10).len(), 2);
    assert!(read(None, 1, 0, 10).is_empty());
    // Asked over the site: the same page as JSON; a field of another kind is refused.
    let admin = Caller::local(&Value::Null);
    let ask = |v: Value| request(&s, &admin, kinds::LISTENED, &v).unwrap();
    let v = ask(json!({"id": id, "limit": 1})).unwrap();
    assert_eq!(v["entries"].as_array().unwrap().len(), 1);
    assert_eq!(v["next"], v["entries"][0]["seq"]);
    assert_eq!(
        ask(json!({"user": "nobody"})).unwrap()["entries"],
        json!([])
    );
    assert_eq!(
        ask(Value::Null).unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert!(ask(json!({"from": "yesterday"})).is_err());
    assert!(ask(json!({"since": 1})).is_err());
    let op = Caller {
        machine: "BOOTH".into(),
        fingerprint: String::new(),
        user: String::new(),
        role: "operator".into(),
    };
    assert!(
        request(&s, &op, kinds::LISTENED, &json!({}))
            .unwrap()
            .is_err()
    );
}

/// The settings are checked, a location named and each limit in its bounds; what the library
/// says names the location and its folder.
#[test]
fn settings_are_checked_and_name_the_location() {
    let e = ArchiveSettings::default().check().unwrap_err();
    assert!(e.contains("location"), "{e}");
    settings().check().unwrap();
    // (Its top.)
    ArchiveSettings {
        folder: String::new(),
        ..settings()
    }
    .check()
    .unwrap();
    for bad in [
        ArchiveSettings {
            after_days: 5000,
            ..settings()
        },
        ArchiveSettings {
            delete_tries: 0,
            ..settings()
        },
        ArchiveSettings {
            folder: "site/../other".into(),
            ..settings()
        },
        ArchiveSettings {
            recordings_after_days: 5000,
            ..settings()
        },
        ArchiveSettings {
            restore_on_open_max_mb: u64::MAX,
            ..settings()
        },
    ] {
        bad.check().unwrap_err();
    }
    assert_eq!(settings().folder, ARCHIVE_FOLDER);
    assert_eq!(settings().min_bytes, 1 << 20);
    assert!(settings().restore_on_open, "on by default");
    assert_eq!(settings().restore_on_open_max_mb, 0);
    assert_eq!(settings().recordings_after_days, 0);
    // The id before the ending; a recording's after its whole name; a name too long cut,
    // the id and the ending kept.
    let key_in = |lib: &str, path: &str, rec| settings().key_for(lib, path, "00ff", rec);
    assert_eq!(
        key_in("Main/Lib", "Sunday/a.mp4", false),
        "Main_Lib/Sunday/a (00ff).mp4"
    );
    let key = |path: &str, recording| key_in("Lib", path, recording);
    assert_eq!(key("README", false), "Lib/README (00ff)");
    assert_eq!(key("a.b/.hidden", false), "Lib/a.b/.hidden (00ff)");
    assert_eq!(key("Recordings/9.30", true), "Lib/Recordings/9.30 (00ff)");
    let long = key(&format!("x/{}.wav", "é".repeat(125)), false);
    let own = long.strip_prefix("Lib/x/").unwrap();
    assert!(own.len() <= 230 && own.ends_with("é (00ff).wav"), "{own}");

    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-archive-said", &mem, 3000, None);
    for said in [s.archive_settings().unwrap(), s.archive_status()] {
        assert_eq!(said["location"], "loc-archive", "{said}");
        assert_eq!(said["folder"], ARCHIVE_FOLDER, "{said}");
    }
    s.clear_archive();
    assert!(s.archive_settings().is_none());
    assert!(s.archive_status()["location"].is_null());
}

/// In a location: an item archived lies as a plain file in the archive's folder there, plays
/// from there in ranges, and a restore brings it back and leaves no emptied folder behind.
/// The location says the library uses it, and another feature that does shares its limit.
#[test]
fn a_location_archives_and_restores() {
    let base = idn_common::testing::TempDir::new("lib-archive-in-location");
    let dest = base.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let storage = Storage::at(&base.join("state"));
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    let id = add(&base, &s, "clip.mp4", 5000, None);
    let bytes = std::fs::read(s.path_of(&id).unwrap()).unwrap();
    s.set_archive(settings(), &storage).unwrap();
    // Not set up yet: waited for.
    let e = s.archive_one(&id, &AtomicBool::new(false)).unwrap_err();
    assert!(matches!(e, JobError::Wait(_)), "{e}");
    let location = idn_storage::Location {
        id: "loc-archive".into(),
        name: "Archive".into(),
        remote: idn_rclone::Remote::Folder {
            path: dest.display().to_string(),
            mount: None,
            create: false,
        },
        scope: idn_storage::Scope::Machine(idn_storage::THIS_MACHINE.into()),
        limit: "20M".into(),
    };
    storage.locations().add(location).unwrap();

    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let object = dest.join(ARCHIVE_FOLDER).join(key_of(&s, &id));
    assert_eq!(std::fs::read(&object).unwrap(), bytes);
    assert!(!s.dir().join("Sunday/clip.mp4").exists());
    assert!(s.item(&id).unwrap().archived);
    let src = s.archived_source(&id).unwrap();
    assert_eq!(src.read(100, 50).unwrap(), &bytes[100..150]);
    let st = s.archive_status();
    assert_eq!(st["location"], "loc-archive");
    assert_eq!(st["location_state"], "ok", "{st}");
    assert_eq!(
        storage.used_by("loc-archive"),
        ["media library archive (Lib)"]
    );
    assert!(storage.remove("loc-archive", &[]).is_err(), "in use");
    assert_eq!(storage.speed_of("loc-archive").limit(), "20M");

    s.restore_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        std::fs::read(s.dir().join("Sunday/clip.mp4")).unwrap(),
        bytes
    );
    assert!(!s.item(&id).unwrap().archived);
    assert!(!object.exists(), "the object deleted");
    assert!(!dest.join(ARCHIVE_FOLDER).join("Lib").exists());
    s.clear_archive();
    storage.remove("loc-archive", &[]).unwrap();
}

/// An outage of the location is no longer said once the location works again (a test of it,
/// another feature's use) or has another address, though no job has gone through since.
#[test]
fn an_outage_is_not_said_once_the_location_is_past_it() {
    let base = idn_common::testing::TempDir::new("lib-archive-outage-over");
    let dest = base.join("dest");
    let storage = Storage::at(&base.join("state"));
    let location = idn_storage::Location {
        id: "loc-archive".into(),
        name: "Archive".into(),
        remote: idn_rclone::Remote::Folder {
            path: dest.display().to_string(),
            mount: None,
            create: false,
        },
        scope: idn_storage::Scope::Machine(idn_storage::THIS_MACHINE.into()),
        limit: String::new(),
    };
    storage.locations().add(location).unwrap();
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    // (The next try far away: only the location's health can end the outage.)
    let set = ArchiveSettings {
        retry_min: Duration::from_secs(600),
        retry_max: Duration::from_secs(600),
        ..settings()
    };
    let said = |yes: bool| {
        let what = if yes { "the outage said" } else { "its end" };
        idn_common::testing::wait_for(what, Duration::from_secs(20), || {
            s.archive_status()["last_error"].is_null() != yes
        });
        s.archive_status()
    };
    s.set_archive(set.clone(), &storage).unwrap();
    let st = said(true);
    let why = st["last_error"].as_str().unwrap();
    assert!(why.starts_with(BUCKET_UNREACHABLE), "{st}");
    assert_eq!(st["location_state"], "not_there", "{st}");
    // Still so after more looks.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(!s.archive_status()["last_error"].is_null());
    // The folder there again, and the location tested.
    std::fs::create_dir_all(&dest).unwrap();
    storage.test("loc-archive").unwrap();
    let st = said(false);
    assert_eq!(st["location_state"], "ok", "{st}");
    // Gone once more, then another folder given.
    std::fs::remove_dir_all(&dest).unwrap();
    s.set_archive(set, &storage).unwrap();
    said(true);
    let other = base.join("other");
    std::fs::create_dir_all(&other).unwrap();
    storage
        .locations()
        .change(
            "loc-archive",
            &json!({"remote": {"path": other.display().to_string()}}),
        )
        .unwrap();
    said(false);
    s.clear_archive();
}

/// The wait for a location ends as soon as it is put right, not when its time is over: what is
/// queued goes on.
#[test]
fn a_location_put_right_ends_the_wait() {
    let base = idn_common::testing::TempDir::new("lib-archive-wait-ends");
    let storage = Storage::at(&base.join("state"));
    let location = idn_storage::Location {
        id: "loc-archive".into(),
        name: "Archive".into(),
        remote: idn_rclone::Remote::Folder {
            path: base.join("gone").display().to_string(),
            mount: None,
            create: false,
        },
        scope: idn_storage::Scope::Machine(idn_storage::THIS_MACHINE.into()),
        limit: String::new(),
    };
    storage.locations().add(location).unwrap();
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    let id = add(&base, &s, "clip.mp4", 3000, None);
    let set = ArchiveSettings {
        retry_min: Duration::from_secs(600),
        retry_max: Duration::from_secs(600),
        ..settings()
    };
    s.set_archive(set, &storage).unwrap();
    let wait = Duration::from_secs(20);
    idn_common::testing::wait_for("the wait", wait, || {
        s.archive_status()["waiting_s"].as_u64().is_some()
    });
    s.archive(Some(&id), None).unwrap();
    let dest = base.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    storage
        .locations()
        .change(
            "loc-archive",
            &json!({"remote": {"path": dest.display().to_string()}}),
        )
        .unwrap();
    idn_common::testing::wait_for("the job", wait, || s.is_archived(&id));
    idn_common::testing::wait_for("no wait", wait, || {
        let st = s.archive_status();
        st["waiting_s"].is_null() && st["location_state"] == "ok"
    });
    s.clear_archive();
}

/// A change of the location ends a wait at once; one only seen working by another use ends it
/// after a rest, and the next wait grows on.
#[test]
fn a_wait_ends_early_without_asking_all_the_time() {
    let set = settings();
    let long = Duration::from_secs(600);
    let mut j = Jobs::default();
    let wait = |j: &mut Jobs, state: &str| {
        j.wait_for_bucket(&set, json!(state), BUCKET_UNREACHABLE.into());
        assert!(j.waiting());
    };
    wait(&mut j, "refused");
    j.location_is_past_it(&json!("ok"), long);
    assert!(j.waiting(), "asked again at once");
    j.location_is_past_it(&json!("ok"), Duration::ZERO);
    assert!(!j.waiting() && j.wait_until.is_none());
    assert_eq!(j.backoff, set.retry_min);
    wait(&mut j, "refused");
    assert_eq!(j.backoff, set.retry_min * 2);
    j.location_is_past_it(&json!("never_used"), long);
    assert!(!j.waiting() && j.backoff.is_zero());
    // It was so as the wait began: no news.
    wait(&mut j, "never_used");
    j.location_is_past_it(&json!("never_used"), long);
    assert!(j.waiting());
}

/// How far a restore is, read back from its answer; an object's type by its name.
#[test]
fn restoring_answers_and_object_types_read() {
    assert_eq!(
        restoring_progress("restoring: 10 of 300 bytes back from the library's bucket"),
        Some((10, 300))
    );
    assert_eq!(restoring_progress("archived: restore it first"), None);
    assert_eq!(restoring_progress("restoring: soon"), None);
    assert_eq!(object_type("Sunday/Clip.MP4"), "video/mp4");
    assert_eq!(object_type("01 Vox.wav"), "audio/wav");
    assert_eq!(object_type("song.flac"), "audio/flac");
    assert_eq!(object_type("README"), "");
}

/// Waits (at most 20 s) until item `id` is no longer archived.
fn until_restored(s: &LibraryServer, id: &str) {
    let until = Instant::now() + Duration::from_secs(20);
    while s.is_archived(id) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!s.is_archived(id), "{}", s.archive_status());
}

/// A fetch of an archived item brings it back by itself: answered `restoring` with how
/// far it is until it is back, then served from the folder.
#[test]
fn an_open_brings_an_archived_item_back() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-open", &mem, 5000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    let fetch = format!("{}{id}", crate::FILE_PREFIX);
    let e = s.file_for(&peer(), &fetch, None).unwrap_err();
    assert!(e.starts_with(RESTORING), "{e}");
    let (done, total) = restoring_progress(&e).unwrap();
    assert!(done <= total && total == 5000, "{e}");
    until_restored(&s, &id);
    let p = s.file_for(&peer(), &fetch, None).unwrap().unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), bytes);
    // (Deleted once the item is back: a moment after it is no longer archived.)
    idn_common::testing::wait_for("the object deleted", Duration::from_secs(10), || {
        !mem.has(&key)
    });
}

/// Bigger than is brought back by itself: refused with `archived` (the application asks
/// first), nothing queued.
#[test]
fn an_open_of_a_big_archived_item_is_refused() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-open-max", &mem, 3 << 20, None);
    let max = ArchiveSettings {
        restore_on_open_max_mb: 1,
        ..settings()
    };
    s.set_archive_bucket(max, mem.clone()).unwrap();
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let e = s
        .file_for(&peer(), &format!("{}{id}", crate::FILE_PREFIX), None)
        .unwrap_err();
    assert!(
        e.starts_with(ARCHIVED) && e.contains("restore it first"),
        "{e}"
    );
    let st = s.archive_status();
    assert!(st["queued"] == 0 && st["running"].is_null(), "{st}");
    assert!(s.is_archived(&id));
}

/// The bucket down: an open says so (not "no such file"), with bringing back on open or
/// without.
#[test]
fn an_open_while_the_bucket_is_down_says_so() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-open-down", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    mem.down.store(true, Ordering::Relaxed);
    let fetch = format!("{}{id}", crate::FILE_PREFIX);
    let until = Instant::now() + Duration::from_secs(10);
    let mut e = s.file_for(&peer(), &fetch, None).unwrap_err();
    // (Answered restoring until its first try found the bucket down.)
    while !e.starts_with(BUCKET_UNREACHABLE) && Instant::now() < until {
        assert!(e.starts_with(RESTORING), "{e}");
        std::thread::sleep(Duration::from_millis(50));
        e = s.file_for(&peer(), &fetch, None).unwrap_err();
    }
    assert!(e.starts_with(BUCKET_UNREACHABLE), "{e}");
    assert!(s.is_archived(&id));

    let off = ArchiveSettings {
        restore_on_open: false,
        ..settings()
    };
    s.set_archive_bucket(off, mem.clone()).unwrap();
    let e = s.file_for(&peer(), &fetch, None).unwrap_err();
    assert!(e.starts_with(BUCKET_UNREACHABLE), "{e}");
    s.archive_stop();
}

/// A recording: its sound files into the bucket under its key, its other files kept in
/// its folder; listed as it was (its length, its markers), its tracks played from the
/// bucket; a fetch of a track brings it all back.
#[test]
fn an_archived_recording_keeps_its_small_files_and_comes_back_on_open() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-archive-recording", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 48_000);
    std::fs::write(dir.join("01 Vox.peaks"), b"peaks").unwrap();
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    let vox = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    let before = s.recording(&id).unwrap();
    let size = s.item(&id).unwrap().size;

    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let of = key_of(&s, &id);
    assert!(is_new_key(&of, "Lib/Recordings/Sunday", &id, ""), "{of}");
    for f in ["01 Vox.wav", "02 Keys.wav", "02 Keys part 2.wav"] {
        let key = format!("{of}/{f}");
        assert!(mem.has(&key), "{key}");
        assert_eq!(mem.types.lock_ok()[&key], "audio/wav");
        assert!(!dir.join(f).exists(), "{f} gone from the folder");
    }
    assert_eq!(mem.objects.lock_ok()[&format!("{of}/01 Vox.wav")], vox);
    for f in [
        crate::recording::SESSION,
        crate::recording::MARKERS,
        "01 Vox.peaks",
    ] {
        assert!(dir.join(f).exists(), "{f} kept");
    }
    assert!(!mem.has(&format!("{of}/01 Vox.peaks")));
    // A look at the folder keeps it as it was.
    s.rescan();
    let it = s.item(&id).unwrap();
    assert!(it.archived);
    assert_eq!(it.size, size);
    let st = s.archive_status();
    let sent = mem
        .objects
        .lock_ok()
        .iter()
        .filter(|(k, _)| k.ends_with(".wav"))
        .map(|(_, b)| b.len() as u64)
        .sum::<u64>();
    assert_eq!(st["archived_bytes"], sent);
    // Listed as it was, its tracks marked archived.
    let now = s.recording(&id).unwrap();
    assert_eq!(now["archived"], true);
    assert_eq!(now["recording"]["seconds"], before["recording"]["seconds"]);
    assert_eq!(now["recording"]["marker_count"], 2);
    assert_eq!(now["recording"]["growing"], false);
    let vox_listed = now["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["file"] == "01 Vox.wav")
        .cloned()
        .unwrap();
    assert_eq!(vox_listed["archived"], true);
    assert_eq!(vox_listed["bytes"], vox.len());
    // A track read from the bucket; read here, refused (a side file is read here).
    let src = s.archived_track(&id, "01 Vox.wav").unwrap();
    assert_eq!(src.read(0, 64).unwrap(), &vox[..64]);
    assert!(s.archived_source(&id).is_err());
    let e = s.recording_file(&id, "01 Vox.wav").unwrap_err();
    assert!(e.starts_with(ARCHIVED), "{e}");
    s.recording_file(&id, crate::recording::SESSION).unwrap();
    // A side file fetched as it is; a track fetched brings the recording back.
    let fetch = |f: &str| format!("{}{id}/{f}", crate::FILE_PREFIX);
    assert!(
        s.file_for(&peer(), &fetch("01 Vox.peaks"), None)
            .unwrap()
            .is_some()
    );
    let e = s.file_for(&peer(), &fetch("01 Vox.wav"), None).unwrap_err();
    assert!(e.starts_with(RESTORING), "{e}");
    until_restored(&s, &id);
    assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), vox);
    assert!(dir.join("02 Keys part 2.wav").exists());
    assert!(mem.objects.lock_ok().is_empty(), "the objects deleted");
    let p = s
        .file_for(&peer(), &fetch("01 Vox.wav"), None)
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(p).unwrap(), vox);
    assert_eq!(s.recording(&id).unwrap()["archived"], false);
}

/// An archived recording plays in a browser from the bucket: its tracks' headers and
/// sound read a range at a time (nothing fetched whole, nothing brought back), each
/// segment coded as it was before (another version: its links are others), a track in
/// two parts across their join; the reads noted, so the archive leaves it a while.
#[test]
fn an_archived_recording_plays_in_a_browser_from_the_bucket() {
    use crate::play::{Pick, make_segment};
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-archive-play", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 96_000);
    // (Sound in its first track: the fake's tracks are silence.)
    let mut vox = idn_common::wav::header(idn_common::pcm::Pcm::F32, 1, 48_000, 96_000 * 4);
    for i in 0..96_000 {
        let v = 0.2 * (2.0 * std::f64::consts::PI * 700.0 * i as f64 / 48_000.0).sin();
        vox.extend_from_slice(&(v as f32).to_le_bytes());
    }
    std::fs::write(dir.join("01 Vox.wav"), &vox).unwrap();
    s.set_play_settings(crate::PlaySettings {
        segment_ms: 1000,
        ..Default::default()
    })
    .unwrap();
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    let (here, _) = s.play_session(&id).unwrap();
    let before = make_segment(&here, Pick::Track(0), 1).unwrap();
    // (Its read just now would keep it from the archive.)
    s.archive.reads.lock_ok().clear();
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    assert!(!dir.join("01 Vox.wav").exists());
    let (away, fresh) = s.play_session(&id).unwrap();
    assert!(fresh);
    assert_ne!(away.ver, here.ver);
    assert_eq!(away.duration_ms, 2000);
    let after = make_segment(&away, Pick::Track(0), 1).unwrap();
    let packets = |b: &[u8]| idn_voice_audio::ogg::read(b).unwrap().packets;
    assert_eq!(packets(&after), packets(&before));
    // `02 Keys`: two parts of 0.5 s, its first segment across their join.
    let keys =
        idn_voice_audio::ogg::read(&make_segment(&away, Pick::Track(1), 0).unwrap()).unwrap();
    assert_eq!(keys.end - u64::from(keys.pre_skip), 48_000);
    // Nothing brought back; the reads noted.
    assert!(!dir.join("01 Vox.wav").exists());
    assert!(s.is_archived(&id));
    assert!(s.archive.read_ago(&id).is_some());
}

/// A recording in use is not archived, asked by hand or by the rule: being made, an edit
/// list of it open, its files read lately.
#[test]
fn a_recording_in_use_is_left() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-archive-recording-busy", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    let why = || -> String {
        let v = s.archive(Some(&id), None).unwrap();
        v["skipped"][0]["why"].as_str().unwrap_or("").to_owned()
    };
    crate::recording::mark_growing(&dir).unwrap();
    assert!(why().contains("being recorded"), "{}", why());
    crate::recording::clear_growing(&dir).unwrap();
    // An edit list open on this machine (its lock held).
    let lock = std::fs::File::create(dir.join("edit.Mix.lock")).unwrap();
    lock.lock().unwrap();
    assert!(why().contains("open on this machine"), "{}", why());
    drop(lock);
    // Its files read (followed by a machine).
    s.recording_file(&id, "01 Vox.wav").unwrap();
    assert!(why().contains("read"), "{}", why());
    assert!(!s.is_archived(&id));
    s.archive_stop();
}

/// The rule archives recordings only by their own days; items by theirs.
#[test]
fn the_rule_archives_recordings_by_their_own_days() {
    let mem = Arc::new(Mem::default());
    let (_base, s, clip, _) = library("lib-archive-recording-rule", &mem, 2 << 20, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    crate::recording::age(&dir, Duration::from_secs(400 * 86_400));
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    {
        let mut ix = s.index.lock_ok();
        for i in [&id, &clip] {
            let e = ix.items.get_mut(i.as_str()).unwrap();
            e.added = 1_500_000_000;
            e.used = 0;
        }
        // (The item as old as the recording: only the days tell them apart.)
        ix.items.get_mut(clip.as_str()).unwrap().mtime = 1_500_000_000;
    }
    let rule = |after_days: u32, recordings_after_days: u32| ArchiveSettings {
        after_days,
        recordings_after_days,
        min_bytes: 0,
        ..settings()
    };
    // Items only: the recording left.
    s.set_archive_bucket(rule(30, 0), mem.clone()).unwrap();
    let queued = s.archive_rule_now().unwrap();
    s.archive_stop();
    assert!(
        !queued.contains(&id) && queued.contains(&clip),
        "{queued:?}"
    );
    // Recordings only: the recording, not the item.
    s.set_archive_bucket(rule(0, 30), mem.clone()).unwrap();
    let queued = s.archive_rule_now().unwrap();
    s.archive_stop();
    assert_eq!(queued, vec![id.clone()]);
}

/// A deleted archived recording: into the trash with its small files and its objects
/// kept; restored from there archived still; once the trash's days are up it goes, then
/// its objects do.
#[test]
fn a_deleted_archived_recording_goes_from_the_bucket_after_the_trash_days() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-archive-recording-delete", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let n = mem.objects.lock_ok().len();
    assert_eq!(n, 5, "its three sound files, manifest and markers");
    s.delete(&id, "test", None).unwrap();
    assert!(!dir.exists(), "its folder into the trash");
    s.delete_due();
    assert_eq!(mem.objects.lock_ok().len(), n, "kept for the trash's days");
    let e = s.restore(&id).unwrap();
    assert!(e.archived.is_some());
    assert!(
        dir.join(crate::recording::SESSION).exists(),
        "its folder back"
    );
    s.delete(&id, "test", None).unwrap();
    s.index.lock_ok().trash.get_mut(&id).unwrap().at = TRASHED_AT;
    s.delete_due();
    assert!(mem.objects.lock_ok().is_empty());
    assert!(s.index.lock_ok().trash.is_empty());
    assert!(!dir.exists());
}

/// The index of `s` as its copy to the cloud carries it.
fn copy_of(s: &LibraryServer) -> Value {
    s.saved(&s.index.lock_ok());
    serde_json::from_str(&index::readable_index(s.dir()).unwrap()).unwrap()
}

/// An empty library of the same name on another machine, archiving to the same bucket.
fn new_machine(name: &str, mem: &Arc<Mem>) -> (idn_common::testing::TempDir, Arc<LibraryServer>) {
    let base = idn_common::testing::TempDir::new(name);
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    (base, s)
}

/// An archived item taken from a copy: its object stays in the bucket when it is brought
/// back and when it leaves the trash for good, and it is not sent over when the item is
/// archived again: the library the copy was made of still has its item there.
#[test]
fn the_object_of_an_item_taken_from_a_copy_is_never_deleted() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_a, first, id, bytes) = library("lib-archive-copy-first", &mem, 3000, None);
    first.archive_one(&id, &go).unwrap();
    let copy = copy_of(&first);
    let key = key_of(&first, &id);

    let (_b, second) = new_machine("lib-archive-copy-second", &mem);
    assert_eq!(second.expect_back(&copy, &[]).unwrap().archived, 1);
    let src = second.archived_source(&id).unwrap();
    assert_eq!(src.read(100, 50).unwrap(), &bytes[100..150]);
    second.restore_one(&id, &go).unwrap();
    let file = second.path_of(&id).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert!(!second.is_archived(&id));
    assert!(mem.has(&key), "the first library's");
    // Archived again: an object of its own, deleted as any once it is brought back.
    second.archive_one(&id, &go).unwrap();
    let own = key_of(&second, &id);
    assert_ne!(own, key);
    assert!(mem.has(&own) && mem.has(&key));
    second.restore_one(&id, &go).unwrap();
    assert!(!mem.has(&own) && mem.has(&key));

    // Another machine, restored from a copy of one restored from a copy; its trash runs
    // out.
    let (_c, between) = new_machine("lib-archive-copy-between", &mem);
    assert_eq!(between.expect_back(&copy, &[]).unwrap().archived, 1);
    let again = copy_of(&between);
    assert_eq!(again["items"][0]["archived"]["from_copy"], true);
    let (_d, third) = new_machine("lib-archive-copy-third", &mem);
    assert_eq!(third.expect_back(&again, &[]).unwrap().archived, 1);
    third.delete(&id, "test", None).unwrap();
    third.index.lock_ok().trash.get_mut(&id).unwrap().at = TRASHED_AT;
    third.delete_due();
    assert!(third.index.lock_ok().trash.is_empty());
    assert!(mem.has(&key), "the first library's still");

    // The first library's own: brought back, and the object goes.
    first.restore_one(&id, &go).unwrap();
    assert_eq!(std::fs::read(first.path_of(&id).unwrap()).unwrap(), bytes);
    assert!(mem.objects.lock_ok().is_empty());
}

/// Two libraries that have the same item (one restored from the other's copy), both at
/// sending it to the same bucket: each under a key of its own, and what one deletes later
/// is never the other's. (Both found one key free, and the object one of them brought back
/// was the other's only copy.) A later job of one library has another key too.
#[test]
fn two_jobs_for_the_same_item_have_different_keys() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_a, first, id, bytes) = library("lib-archive-both-first", &mem, 3000, None);
    first.archive_one(&id, &go).unwrap();
    let (_b, second) = new_machine("lib-archive-both-second", &mem);
    assert_eq!(
        second.expect_back(&copy_of(&first), &[]).unwrap().archived,
        1
    );
    second.restore_one(&id, &go).unwrap();
    first.restore_one(&id, &go).unwrap();
    assert!(mem.objects.lock_ok().is_empty());

    // Both ask before either has sent anything.
    let claim = |s: &LibraryServer| {
        let (e, file) = {
            let ix = s.index.lock_ok();
            let e = ix.get(&id).unwrap().clone();
            let file = ix.full(&e.path).unwrap();
            (e, file)
        };
        s.claim_key(&settings(), &e, &file, &*mem)
            .unwrap_or_else(|e| panic!("{e}"))
    };
    let (one, other) = (claim(&first), claim(&second));
    assert_ne!(one, other);
    assert_eq!(claim(&first), one, "kept while its job goes on");
    first.archive_one(&id, &go).unwrap();
    second.archive_one(&id, &go).unwrap();
    assert_eq!((key_of(&first, &id), key_of(&second, &id)), (one, other));
    second.restore_one(&id, &go).unwrap();
    assert_eq!(mem.objects.lock_ok().len(), 1);
    let src = first.archived_source(&id).unwrap();
    assert_eq!(src.read(100, 50).unwrap(), &bytes[100..150]);

    let before = key_of(&first, &id);
    first.restore_one(&id, &go).unwrap();
    first.archive_one(&id, &go).unwrap();
    assert_ne!(key_of(&first, &id), before);
}

/// An item archived under a key of another form goes on by it: read, brought back, its
/// object deleted.
#[test]
fn an_item_archived_under_an_older_key_keeps_it() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, id, bytes) = library("lib-archive-older-key", &mem, 3000, None);
    s.archive_one(&id, &go).unwrap();
    let old = format!("some/prefix/{}", clip_key(&id));
    {
        let mut objects = mem.objects.lock_ok();
        let b = objects.remove(&key_of(&s, &id)).unwrap();
        objects.insert(old.clone(), b);
    }
    {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        e.archived.as_mut().unwrap().key = old.clone();
    }
    let src = s.archived_source(&id).unwrap();
    assert_eq!(src.read(100, 50).unwrap(), &bytes[100..150]);
    s.restore_one(&id, &go).unwrap();
    assert_eq!(std::fs::read(s.path_of(&id).unwrap()).unwrap(), bytes);
    assert!(!mem.has(&old));
}

/// An archived recording of a copy comes back under its id once its small files are here,
/// archived with its facts and size as they were, and no second one beside it; brought
/// back, it is whole and its objects stay in the bucket.
#[test]
fn an_archived_recording_of_a_copy_comes_back_as_itself() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_a, first, _, _) = library("lib-archive-copy-recording", &mem, 3000, None);
    let dir = crate::recording::fake(first.dir(), "Sunday", 4800);
    first.rescan();
    let id = first.id_of("Recordings/Sunday").unwrap();
    let vox = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    first.archive_one(&id, &go).unwrap();
    let was = first.item(&id).unwrap();
    let copy = copy_of(&first);

    let (_b, second) = new_machine("lib-archive-copy-recording-new", &mem);
    let small = crate::recording::files(&dir);
    let pairs: Vec<(String, String)> = small
        .iter()
        .map(|(f, _)| format!("Recordings/Sunday/{f}"))
        .map(|p| (p.clone(), p))
        .collect();
    let r = second.expect_back(&copy, &pairs).unwrap();
    assert_eq!((r.expected, r.archived, r.skipped), (1, 0, 0));
    assert_eq!(r.times.len(), small.len(), "each small file's time told");
    let to = second.dir().join("Recordings/Sunday");
    std::fs::create_dir_all(&to).unwrap();
    for f in [crate::recording::SESSION, crate::recording::MARKERS] {
        std::fs::copy(dir.join(f), to.join(f)).unwrap();
        second.rescan();
        assert_eq!(second.id_of("Recordings/Sunday").as_ref(), Some(&id));
    }
    assert_eq!(second.index.lock_ok().items().count(), 1, "no second one");
    let it = second.item(&id).unwrap();
    assert!(it.archived);
    assert_eq!((it.size, it.duration), (was.size, was.duration));
    let src = second.archived_track(&id, "01 Vox.wav").unwrap();
    assert_eq!(src.read(0, 64).unwrap(), &vox[..64]);

    second.restore_one(&id, &go).unwrap();
    assert_eq!(std::fs::read(to.join("01 Vox.wav")).unwrap(), vox);
    assert!(!second.is_archived(&id));
    assert_eq!(mem.objects.lock_ok().len(), 5, "the first library's");
    // The first library's own go once it is brought back there.
    first.restore_one(&id, &go).unwrap();
    assert!(mem.objects.lock_ok().is_empty());
}

/// A copy with an archived recording `Recordings/Sunday` titled "Sunday service", and
/// another machine's library where only its small files came in, as a recording with no
/// sound under another id: the copy, the recording's id, that library and the other id.
fn with_no_sound(
    name: &str,
    mem: &Arc<Mem>,
) -> (
    [idn_common::testing::TempDir; 2],
    Value,
    String,
    Arc<LibraryServer>,
    String,
) {
    let (a, first, _, _) = library(&format!("{name}-first"), mem, 3000, None);
    let dir = crate::recording::fake(first.dir(), "Sunday", 4800);
    first.rescan();
    let id = first.id_of("Recordings/Sunday").unwrap();
    first
        .set_info(&id, "Sunday service", &["service".into()])
        .unwrap();
    first.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let copy = copy_of(&first);
    let (b, second) = new_machine(&format!("{name}-second"), mem);
    let to = second.dir().join("Recordings/Sunday");
    std::fs::create_dir_all(&to).unwrap();
    for f in [crate::recording::SESSION, crate::recording::MARKERS] {
        std::fs::copy(dir.join(f), to.join(f)).unwrap();
    }
    second.rescan();
    let other = second.id_of("Recordings/Sunday").unwrap();
    assert_ne!(other, id);
    assert!(!second.is_archived(&other));
    ([a, b], copy, id, second, other)
}

/// A recording that is only the small files of an archived one of the copy gives its place
/// to it: under its own id, archived, none of its files coming again.
#[test]
fn an_archived_recording_takes_the_place_of_its_small_files() {
    let mem = Arc::new(Mem::default());
    let (_d, copy, id, s, other) = with_no_sound("lib-archive-place", &mem);
    s.set_info(&other, "Mine", &["mine".into()]).unwrap();
    let r = s.expect_back(&copy, &[]).unwrap();
    assert_eq!((r.put_right, r.expected), (1, 0));
    assert!(r.left.is_empty(), "{:?}", r.left);
    s.rescan();
    assert_eq!(s.id_of("Recordings/Sunday").as_ref(), Some(&id));
    {
        let ix = s.index.lock_ok();
        let there = ix.items().filter(|e| e.path == "Recordings/Sunday");
        assert_eq!(there.count(), 1, "no second one");
        let e = ix.get(&id).unwrap();
        assert!(e.archived.as_ref().unwrap().from_copy);
        assert_eq!(e.title, "Sunday service", "its own title");
        assert_eq!(e.tags, ["service", "mine"]);
        assert_eq!(ix.resolve(&other), id);
        assert!(!ix.trash.contains_key(&other));
    }
    assert!(s.archived_track(&id, "01 Vox.wav").is_ok());
    // Asked again: nothing to put right.
    let r = s.expect_back(&copy, &[]).unwrap();
    assert_eq!((r.put_right, r.left.len()), (0, 0));
    // Brought back, it has its sound.
    s.restore_one(&id, &AtomicBool::new(false)).unwrap();
    assert!(s.dir().join("Recordings/Sunday/01 Vox.wav").exists());
}

/// The sets and marks of the one with no sound hold the archived recording then.
#[test]
fn what_held_the_small_files_holds_the_archived_recording() {
    let mem = Arc::new(Mem::default());
    let (_d, copy, id, s, other) = with_no_sound("lib-archive-place-set", &mem);
    let set = "5123456789abcdef";
    let sets = json!({"items": [], "top_sets": [set],
        "sets": [{"id": set, "name": "Sunday", "rev": 1, "items": [other]}]});
    assert_eq!(s.take_sets(&sets, false).unwrap(), 1);
    s.index
        .lock_ok()
        .mark("a program", "add", std::slice::from_ref(&other))
        .unwrap();
    assert_eq!(s.expect_back(&copy, &[]).unwrap().put_right, 1);
    let ix = s.index.lock_ok();
    assert_eq!(ix.sets()[set].items, std::slice::from_ref(&id));
    assert_eq!(ix.holders(&id), ["a program"]);
    assert_eq!(ix.aliases_of(&id), [other]);
}

/// A recording at that place with sound of its own is left as it is, and said.
#[test]
fn a_recording_with_its_own_sound_keeps_its_place() {
    let mem = Arc::new(Mem::default());
    let (_d, copy, id, s, other) = with_no_sound("lib-archive-place-sound", &mem);
    let own = s.dir().join("Recordings/Sunday/03 Own.wav");
    std::fs::write(&own, b"its own sound").unwrap();
    s.rescan();
    let r = s.expect_back(&copy, &[]).unwrap();
    assert_eq!((r.put_right, r.left.len()), (0, 1));
    assert!(r.left[0].starts_with("Recordings/Sunday: "), "{:?}", r.left);
    assert!(r.left[0].contains("sound of its own"), "{:?}", r.left);
    assert_eq!(s.id_of("Recordings/Sunday"), Some(other));
    assert!(s.item(&id).is_none());
    assert_eq!(std::fs::read(&own).unwrap(), b"its own sound");
}

/// One with no sound that may be another recording (its manifest says another start), or
/// is being made, is left as it is, and said.
#[test]
fn a_recording_that_may_be_another_keeps_its_place() {
    let mem = Arc::new(Mem::default());
    let (_d, copy, _, s, other) = with_no_sound("lib-archive-place-other", &mem);
    let dir = s.dir().join("Recordings/Sunday");
    crate::recording::mark_growing(&dir).unwrap();
    let r = s.expect_back(&copy, &[]).unwrap();
    assert_eq!((r.put_right, r.left.len()), (0, 1));
    assert!(r.left[0].contains("in use"), "{:?}", r.left);
    std::fs::remove_file(dir.join(crate::recording::LOCK)).unwrap();
    let manifest = dir.join(crate::recording::SESSION);
    let text = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(&manifest, text.replace("10:30:00", "18:00:00")).unwrap();
    let r = s.expect_back(&copy, &[]).unwrap();
    assert_eq!((r.put_right, r.left.len()), (0, 1));
    assert!(r.left[0].contains("may be another"), "{:?}", r.left);
    assert_eq!(s.id_of("Recordings/Sunday"), Some(other));
}

/// An object two items of one library are archived under is deleted with neither while the
/// other is there.
#[test]
fn an_object_another_item_is_archived_under_is_kept() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-shared-object", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    s.delete(&id, "test", None).unwrap();
    {
        let mut ix = s.index.lock_ok();
        let mut e = ix.trash[&id].entry.clone();
        e.id = "0123456789abcdef".into();
        ix.put(e);
        ix.trash.get_mut(&id).unwrap().at = TRASHED_AT;
    }
    s.delete_due();
    assert!(s.index.lock_ok().trash.is_empty());
    assert!(mem.has(&key));
}

/// A job that fails before anything is sent claims no key: the next try asks the bucket
/// again, and what another library has put there since is neither sent over nor removed.
#[test]
fn a_job_that_fails_before_sending_claims_no_key() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, id, bytes) = library("lib-archive-no-claim", &mem, 3000, Some(1_600_000_000));
    let file = s.path_of(&id).unwrap();
    // Other bytes of the same size and time: found by the SHA-256, before the sending.
    let write = |b: &[u8]| {
        std::fs::write(&file, b).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
            .unwrap();
    };
    write(&[9; 3000]);
    let e = s.archive_one(&id, &go).unwrap_err();
    assert!(e.to_string().contains("another SHA-256"), "{e}");
    assert!(s.archive.jobs.lock_ok().sending.is_empty());
    assert!(mem.objects.lock_ok().is_empty());

    let others = b"another library's".to_vec();
    mem.objects.lock_ok().insert(clip_key(&id), others.clone());
    write(&bytes);
    s.archive_one(&id, &go).unwrap();
    assert_eq!(mem.objects.lock_ok()[&clip_key(&id)], others);
    assert_eq!(mem.objects.lock_ok()[&key_of(&s, &id)], bytes);
    assert!(s.archive.jobs.lock_ok().sending.is_empty());
}

/// A put the bucket refuses leaves no claim either, and the failed job removes nothing it
/// didn't send.
#[test]
fn a_refused_job_leaves_anothers_object() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, id, bytes) = library("lib-archive-refused", &mem, 3000, None);
    *mem.refuse_puts.lock_ok() = Some(".mp4".into());
    assert!(matches!(s.archive_one(&id, &go), Err(JobError::Fail(_))));
    assert!(s.archive.jobs.lock_ok().sending.is_empty());

    let others = b"another library's".to_vec();
    mem.objects.lock_ok().insert(clip_key(&id), others.clone());
    assert!(matches!(s.archive_one(&id, &go), Err(JobError::Fail(_))));
    assert_eq!(mem.objects.lock_ok()[&clip_key(&id)], others);
    *mem.refuse_puts.lock_ok() = None;
    s.archive_one(&id, &go).unwrap();
    assert_eq!(mem.objects.lock_ok()[&clip_key(&id)], others);
    assert_eq!(mem.objects.lock_ok()[&key_of(&s, &id)], bytes);
}

/// A recording refused part way takes back what it sent, and only that: the objects
/// another library has put under its key since stay.
#[test]
fn a_refused_recording_takes_back_only_what_it_sent() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, _, _) = library("lib-archive-refused-recording", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    // (The last of its files refused: the others were sent before it.)
    let last = recordings::sound_files(&dir).pop().unwrap().0;
    *mem.refuse_puts.lock_ok() = Some(format!("/{last}"));
    assert!(matches!(s.archive_one(&id, &go), Err(JobError::Fail(_))));
    assert!(!mem.types.lock_ok().is_empty(), "some were sent");
    assert!(mem.objects.lock_ok().is_empty(), "and taken back");
    assert!(s.archive.jobs.lock_ok().sending.is_empty());

    let key = format!("Lib/Recordings/Sunday ({id})");
    let others: BTreeMap<String, Vec<u8>> = recordings::sound_files(&dir)
        .into_iter()
        .map(|(f, _)| (format!("{key}/{f}"), b"another library's".to_vec()))
        .collect();
    *mem.objects.lock_ok() = others.clone();
    assert!(matches!(s.archive_one(&id, &go), Err(JobError::Fail(_))));
    assert_eq!(*mem.objects.lock_ok(), others);
    assert!(dir.join(&last).exists());
}

/// The bucket gone once the object is there: the job that waits keeps its key and goes on
/// under it; stopped while it waits, or another bucket set, the key is let go of.
#[test]
fn a_job_waiting_for_the_bucket_keeps_its_key() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (base, s, id, bytes) = library("lib-archive-claim-waits", &mem, 3000, None);
    let cut_off = |id: &str| {
        mem.down_after_put.store(true, Ordering::Relaxed);
        assert!(matches!(s.archive_one(id, &go), Err(JobError::Wait(_))));
        mem.down.store(false, Ordering::Relaxed);
    };
    cut_off(&id);
    let key = s.archive.jobs.lock_ok().sending[&id].clone();
    s.archive_one(&id, &go).unwrap();
    assert_eq!(key_of(&s, &id), key);
    assert_eq!(mem.objects.lock_ok().len(), 1);
    assert_eq!(mem.objects.lock_ok()[&key], bytes);
    assert!(s.archive.jobs.lock_ok().sending.is_empty());

    let other = add(&base, &s, "other.mp4", 3000, None);
    cut_off(&other);
    {
        let mut j = s.archive.jobs.lock_ok();
        j.wait_until = Some(Instant::now() + Duration::from_secs(600));
        j.up.queue.push_front(Job {
            id: other.clone(),
            what: What::Archive,
        });
        assert!(j.sending.contains_key(&other));
    }
    assert_eq!(s.archive_stop()["dropped"], json!([other]));
    assert!(s.archive.jobs.lock_ok().sending.is_empty());

    cut_off(&other);
    s.set_archive_bucket(settings(), Arc::new(Mem::default()))
        .unwrap();
    assert!(s.archive.jobs.lock_ok().sending.is_empty());
}

/// Gives the file at `path` the time `t`.
fn set_time(path: &Path, t: u64) {
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(t))
        .unwrap();
}

/// Another file put by hand at an archived item's place is a new item, whatever its size: the
/// archived one keeps its id, title, marks and object, and goes beside it, from where it is
/// brought back. Not while the file is still being written there: the item's own, copied back,
/// is another file until it is whole.
#[test]
fn another_file_at_an_archived_items_place_is_a_new_item() {
    for (name, same_size, from_copy) in [
        ("lib-archive-taken", false, false),
        ("lib-archive-taken-same-size", true, false),
        ("lib-archive-taken-copy", false, true),
    ] {
        let mem = Arc::new(Mem::default());
        let (_base, s, id, bytes) = library(name, &mem, 3000, None);
        {
            let mut ix = s.index.lock_ok();
            ix.set_info(&id, "The clip", &["easter".into()]).unwrap();
            ix.mark("show", "set", std::slice::from_ref(&id)).unwrap();
        }
        s.archive_one(&id, &AtomicBool::new(false)).unwrap();
        let key = key_of(&s, &id);
        if from_copy {
            let mut ix = s.index.lock_ok();
            let e = ix.items.get_mut(&id).unwrap();
            e.archived.as_mut().unwrap().from_copy = true;
        }
        let file = s.dir().join("Sunday/clip.mp4");
        // Half of its own bytes there yet: nothing changes.
        std::fs::write(&file, &bytes[..1500]).unwrap();
        s.rescan();
        assert_eq!(state(&s, &id), "cloud");
        assert_eq!(s.item(&id).unwrap().path, "Sunday/clip.mp4");

        let other = vec![9u8; if same_size { 3000 } else { 40 }];
        std::fs::write(&file, &other).unwrap();
        set_time(&file, 1_700_000_000);
        if same_size {
            // (Not read yet: it may be the item's own.)
            s.index.lock_ok().rescan();
            assert_eq!(s.item(&id).unwrap().path, "Sunday/clip.mp4");
        }
        assert!(s.rescan(), "{name}");
        let new = s.id_of("Sunday/clip.mp4").unwrap();
        assert_ne!(new, id, "{name}");
        s.rescan();
        assert_eq!(s.id_of("Sunday/clip.mp4").as_ref(), Some(&new));
        assert_eq!(state(&s, &new), "local");
        assert_eq!(s.item(&new).unwrap().size, other.len() as u64);
        let it = s.item(&id).unwrap();
        assert_eq!(
            (it.cloud.state.as_str(), it.path.as_str(), it.size),
            ("cloud", "Sunday/clip (2).mp4", 3000)
        );
        assert_eq!(it.title, "The clip");
        assert_eq!(s.index.lock_ok().holders(&id), ["show"]);
        assert_eq!(s.index.lock_ok().items.len(), 2);
        s.delete_due();
        assert_eq!(key_of(&s, &id), key);
        assert_eq!(mem.objects.lock_ok()[&key], bytes);

        s.restore_one(&id, &AtomicBool::new(false)).unwrap();
        let back = s.dir().join("Sunday/clip (2).mp4");
        assert_eq!(std::fs::read(back).unwrap(), bytes);
        assert_eq!(std::fs::read(&file).unwrap(), other);
    }
}

/// A recording in both places whose whole folder is deleted by hand is only in the bucket, and
/// is brought back from there whole: its sound, its manifest and what people made in it.
#[test]
fn a_recording_whose_folder_is_gone_comes_back_whole() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, _, _) = library("lib-cloud-folder-gone", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.copy_one(&id, &go).unwrap();
    let names = [
        crate::recording::SESSION,
        crate::recording::MARKERS,
        "01 Vox.wav",
    ];
    let read = || names.map(|f| std::fs::read(dir.join(f)).unwrap());
    let before = read();
    std::fs::remove_dir_all(&dir).unwrap();
    s.rescan();
    assert_eq!(state(&s, &id), "cloud");

    s.restore_from_cloud(&id, Some(true), &go).unwrap();
    assert_eq!(read(), before);
    s.rescan();
    assert_eq!(state(&s, &id), "both");
    assert_eq!(s.id_of("Recordings/Sunday").as_ref(), Some(&id));
    assert_eq!(s.index.lock_ok().items.len(), 2, "no track an item");
    s.recording(&id).unwrap();
}

/// A recording's small files brought back only with its folder gone: one deleted, or changed,
/// in a folder that is there stays so. With its manifest in neither place it isn't brought
/// back, and its objects stay.
#[test]
fn a_recordings_small_files_come_back_only_with_its_folder() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, _, _) = library("lib-cloud-small-files", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.archive_one(&id, &go).unwrap();
    std::fs::remove_file(dir.join(crate::recording::MARKERS)).unwrap();
    s.restore_from_cloud(&id, Some(true), &go).unwrap();
    assert!(dir.join("01 Vox.wav").exists());
    assert!(!dir.join(crate::recording::MARKERS).exists());

    std::fs::remove_dir_all(&dir).unwrap();
    s.rescan();
    assert_eq!(state(&s, &id), "cloud");
    {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        e.archived.as_mut().unwrap().small.clear();
    }
    let n = mem.objects.lock_ok().len();
    let r = s.restore_from_cloud(&id, None, &go);
    assert!(matches!(r, Err(JobError::Fail(_))), "{r:?}");
    assert_eq!(state(&s, &id), "cloud");
    assert_eq!(mem.objects.lock_ok().len(), n);
    assert!(!dir.exists());
}

/// An archived item's own file put back at its place by hand, with another time: the item is in
/// both places under its id with nothing fetched, its object kept; also one taken from a copy of
/// a library.
#[test]
fn an_archived_items_own_file_put_back_is_that_item() {
    for (name, from_copy) in [
        ("lib-archive-by-hand", false),
        ("lib-archive-by-hand-copy", true),
    ] {
        let mem = Arc::new(Mem::default());
        let (_base, s, id, bytes) = library(name, &mem, 3000, LONG_AGO);
        s.archive_one(&id, &AtomicBool::new(false)).unwrap();
        let key = key_of(&s, &id);
        if from_copy {
            let mut ix = s.index.lock_ok();
            let e = ix.items.get_mut(&id).unwrap();
            e.archived.as_mut().unwrap().from_copy = true;
        }
        let file = s.dir().join("Sunday/clip.mp4");
        std::fs::write(&file, &bytes).unwrap();
        let (_, seq, _) = s.changes(0, Duration::ZERO);

        assert!(s.rescan());
        assert_eq!(s.id_of("Sunday/clip.mp4").as_ref(), Some(&id));
        let it = s.item(&id).unwrap();
        assert_eq!(it.cloud.state, "both");
        assert!(!it.archived && it.sha256.is_some());
        let time = index::mtime_of(&std::fs::metadata(&file).unwrap());
        assert_eq!(s.index.lock_ok().get(&id).unwrap().mtime, time);
        assert_eq!(s.index.lock_ok().items.len(), 1);
        assert_eq!(told(&s, seq, "restored", &id), [json!({"copy": true})]);
        assert!(!s.rescan());
        assert_eq!(copy_key(&s, &id), key);
        s.delete_due();
        assert!(mem.has(&key));
        assert_eq!(mem.fetches.load(Ordering::Relaxed), 0);
        // Its copy is as good as any: dropped again with nothing sent.
        s.archive_one(&id, &AtomicBool::new(false)).unwrap();
        assert_eq!(state(&s, &id), "cloud");
        assert_eq!(mem.puts.load(Ordering::Relaxed), 1);
    }
}

/// The sound files of an archived recording put back by hand: in both places once all of them
/// are there with the bytes they had, not before.
#[test]
fn an_archived_recordings_sound_put_back_is_that_recording() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-archive-sound-by-hand", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    let sound: Vec<(String, Vec<u8>)> = sound_files(&dir)
        .into_iter()
        .map(|(f, _)| (f.clone(), std::fs::read(dir.join(f)).unwrap()))
        .collect();
    assert!(sound.len() > 1);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let put = |n: usize, bytes: &[u8]| std::fs::write(dir.join(&sound[n].0), bytes).unwrap();
    for (n, (_, bytes)) in sound.iter().enumerate().skip(1) {
        put(n, bytes);
    }
    s.rescan();
    assert_eq!(state(&s, &id), "cloud", "one is missing");
    let mut wrong = sound[0].1.clone();
    *wrong.last_mut().unwrap() ^= 1;
    put(0, &wrong);
    set_time(&dir.join(&sound[0].0), 1_600_000_000);
    s.rescan();
    s.rescan();
    assert_eq!(state(&s, &id), "cloud", "one has other bytes");
    put(0, &sound[0].1);
    s.rescan();
    assert_eq!(state(&s, &id), "both");
    s.rescan();
    assert_eq!(state(&s, &id), "both");
    assert_eq!(mem.fetches.load(Ordering::Relaxed), 0);
}

/// The file of an item in both places deleted by hand: the item is only in the cloud, which the
/// status says once for them all, and plays from there.
#[test]
fn a_file_gone_from_the_folder_leaves_its_item_in_the_cloud() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, bytes) = library("lib-cloud-file-gone", &mem, 3000, LONG_AGO);
    let other = add(&base, &s, "other.mp4", 2000, LONG_AGO);
    for i in [&id, &other] {
        s.copy_one(i, &AtomicBool::new(false)).unwrap();
    }
    assert_eq!(s.archive_status()["problems"], json!([]));
    s.rescan();
    let (_, seq, _) = s.changes(0, Duration::ZERO);
    for f in ["clip.mp4", "other.mp4"] {
        std::fs::remove_file(s.dir().join("Sunday").join(f)).unwrap();
    }
    s.rescan();
    for i in [&id, &other] {
        assert_eq!(state(&s, i), "cloud");
        assert_eq!(told(&s, seq, "archived", i)[0]["file_gone"], true);
        assert!(told(&s, seq, "removed", i).is_empty());
    }
    let problems = s.archive_status()["problems"].clone();
    assert_eq!(problems.as_array().unwrap().len(), 1, "{problems}");
    assert_eq!(problems[0]["problem"], "files_gone");
    assert_eq!(problems[0]["items"], 2);
    let src = s.archived_source(&id).unwrap();
    assert_eq!(src.read(0, 100).unwrap(), &bytes[..100]);
}

/// A copy of a library with items in both places taken in on an empty machine: one whose file
/// comes is in both places, one whose file doesn't is only in the cloud once the restore is over
/// and not before, as is one whose file the copy doesn't have. None's object is deleted until
/// the library takes them over; then they are its own, also after it is opened again.
#[test]
fn a_restored_librarys_items_are_where_their_bytes_are() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (base, first, id, bytes) = library("lib-cloud-new-pc-first", &mem, 3000, LONG_AGO);
    let late = add(&base, &first, "late.mp4", 2000, LONG_AGO);
    let unheld = add(&base, &first, "unheld.mp4", 1000, LONG_AGO);
    for i in [&id, &late, &unheld] {
        first.copy_one(i, &go).unwrap();
    }
    let copy = copy_of(&first);
    first.close().unwrap();

    let (_b, s) = new_machine("lib-cloud-new-pc-second", &mem);
    let pair = |f: &str| (format!("Sunday/{f}"), format!("Sunday/{f}"));
    s.coming_clear();
    let r = s
        .expect_back(&copy, &[pair("clip.mp4"), pair("late.mp4")])
        .unwrap();
    assert_eq!((r.expected, r.archived), (2, 1));
    assert_eq!(state(&s, &unheld), "cloud");
    let to = s.dir().join("Sunday");
    std::fs::create_dir_all(&to).unwrap();
    std::fs::write(to.join("clip.mp4"), &bytes).unwrap();
    set_time(&to.join("clip.mp4"), 1_600_000_000);
    s.rescan();
    assert_eq!(state(&s, &id), "both");
    assert!(s.item(&late).is_none(), "it may still come");
    s.coming_end();
    assert_eq!(state(&s, &late), "cloud");
    assert_eq!(state(&s, &id), "both");
    assert_eq!(s.archive_status()["problems"][0]["items"], 1);
    assert_eq!(s.archived_from_copy().len(), 2);

    // Forgotten here: another library may have it.
    let key = copy_key(&s, &id);
    s.archive_forget_copy(Some(&id), None).unwrap();
    s.delete_due();
    assert!(mem.has(&key));

    let who = |role: &str| Caller {
        machine: "pc".into(),
        fingerprint: "ab".into(),
        user: "ann".into(),
        role: role.into(),
    };
    let ask = |role: &str| request(&s, &who(role), kinds::ARCHIVE_TAKE_OVER, &json!({})).unwrap();
    assert!(ask("operator").is_err() && ask("viewer").is_err());
    assert_eq!(ask("admin").unwrap(), json!({"taken": 2}));
    assert_eq!(ask("admin").unwrap(), json!({"taken": 0}));
    assert!(s.archived_from_copy().is_empty());
    let dir = s.dir().to_owned();
    s.close().unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    let key = key_of(&s, &late);
    s.delete(&late, "test", None).unwrap();
    s.index.lock_ok().trash.get_mut(&late).unwrap().at = TRASHED_AT;
    until_deleted(&s);
    assert!(!mem.has(&key));
}

/// Item `id` of `s` (`Sunday/clip.mp4`) copied, then its copy let go of while its bucket is out
/// of reach (`gone` makes it so): its key.
fn copy_let_go_of(s: &LibraryServer, id: &str, gone: impl FnOnce()) -> String {
    s.copy_one(id, &AtomicBool::new(false)).unwrap();
    let key = copy_key(s, id);
    gone();
    s.archive_forget_copy(Some(id), None).unwrap();
    assert_eq!(state(s, id), "local");
    key
}

/// Waits until no object of `s` is still to be deleted.
fn until_deleted(s: &LibraryServer) {
    idn_common::testing::wait_for("the objects deleted", Duration::from_secs(60), || {
        s.delete_due();
        s.archive_status()["delete_waiting"] == 0
    });
}

/// The bucket out of reach when an item's copy is let go of: its object still
/// waits to be deleted after a restart, is counted, and is deleted once the bucket answers.
/// (It was kept in memory only, and stayed in the bucket for good.)
#[test]
fn an_unneeded_object_is_deleted_after_a_restart() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-unneeded-restart", &mem, 3000, None);
    let key = copy_let_go_of(&s, &id, || mem.down.store(true, Ordering::Relaxed));
    s.delete_due();
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    let dir = s.dir().to_owned();
    s.close().unwrap();

    let s = LibraryServer::open(&dir, "Lib").unwrap();
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    s.delete_due();
    assert!(mem.has(&key));
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    mem.down.store(false, Ordering::Relaxed);
    until_deleted(&s);
    assert!(!mem.has(&key));
    assert_eq!(s.archive_status()["delete_failed"], 0);
    // Not noted in the files either.
    s.close().unwrap();
    assert!(Index::load(&dir).unwrap().unneeded.is_empty());
}

/// One that is gone from the bucket already is done; one the bucket refuses to delete is
/// tried as often as set, then counted and left; one noted with no archive set is in the
/// one set next.
#[test]
fn an_unneeded_object_gone_already_is_done_and_a_refused_one_is_counted() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-unneeded-gone", &mem, 3000, None);
    let key = copy_let_go_of(&s, &id, || mem.down.store(true, Ordering::Relaxed));
    mem.objects.lock_ok().remove(&key);
    mem.down.store(false, Ordering::Relaxed);
    until_deleted(&s);
    assert_eq!(s.archive_status()["delete_failed"], 0);

    let key = copy_let_go_of(&s, &id, || {
        mem.refuse_deletes.store(true, Ordering::Relaxed);
    });
    until_deleted(&s);
    assert!(mem.has(&key), "left there");
    assert_eq!(s.archive_status()["delete_failed"], 1);

    mem.refuse_deletes.store(false, Ordering::Relaxed);
    let key = copy_let_go_of(&s, &id, || s.clear_archive());
    s.delete_due();
    assert!(mem.has(&key));
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    until_deleted(&s);
    assert!(!mem.has(&key));
}

/// A store that refuses the sign-in is waited for as one that doesn't answer, and the status
/// says why: a job isn't failed, and no delete is given up on. (Both were, so the object
/// stayed in the bucket for good once the key was put right.)
#[test]
fn a_refused_sign_in_is_waited_out() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-archive-sign-in", &mem, 3000, None);
    let other = add(&base, &s, "other.mp4", 3000, None);
    let refuse = |on: bool| mem.refuse_sign_in.store(on, Ordering::Relaxed);
    let key = copy_let_go_of(&s, &id, || refuse(true));
    // (More often than a refused delete is tried.)
    for _ in 0..5 {
        s.delete_due();
    }
    let st = s.archive_status();
    assert_eq!(
        (&st["delete_waiting"], &st["delete_failed"]),
        (&json!(1), &json!(0))
    );
    let e = s.archive_one(&other, &AtomicBool::new(false)).unwrap_err();
    assert!(matches!(e, JobError::Wait(_)), "{e}");
    let said = format!("{BUCKET_UNREACHABLE}: the sign-in is refused: ");
    assert!(e.to_string().starts_with(&said), "{e}");
    assert!(e.to_string().contains("InvalidAccessKeyId"), "{e}");
    assert!(
        st["last_error"].as_str().unwrap().starts_with(&said),
        "{st}"
    );
    refuse(false);
    until_deleted(&s);
    assert!(!mem.has(&key));
    s.archive_one(&other, &AtomicBool::new(false)).unwrap();
}

/// The archive set to another location while an object waits to be deleted: it is deleted in
/// the one it is in, never in the other, and waits while that one doesn't answer or isn't in
/// the list.
#[test]
fn an_unneeded_object_is_deleted_where_it_is() {
    let base = idn_common::testing::TempDir::new("lib-archive-unneeded-elsewhere");
    let storage = Storage::at(&base.join("state"));
    let list = |id: &str| {
        let location = idn_storage::Location {
            id: id.into(),
            name: id.into(),
            remote: idn_rclone::Remote::Folder {
                path: base.join(id).display().to_string(),
                mount: None,
                create: false,
            },
            scope: idn_storage::Scope::Machine(idn_storage::THIS_MACHINE.into()),
            limit: String::new(),
        };
        storage.locations().add(location).unwrap();
    };
    for id in ["loc-a", "loc-b"] {
        std::fs::create_dir_all(base.join(id)).unwrap();
        list(id);
    }
    let at = |location: &str| ArchiveSettings {
        location: location.into(),
        ..settings()
    };
    let s = LibraryServer::open(&base.join("library"), "Lib").unwrap();
    let id = add(&base, &s, "clip.mp4", 3000, None);
    s.set_archive(at("loc-a"), &storage).unwrap();
    let away = base.join("away");
    let key = copy_let_go_of(&s, &id, || {
        std::fs::rename(base.join("loc-a"), &away).unwrap();
    });
    // Another file under the same key in the other location.
    let other = base.join("loc-b").join(ARCHIVE_FOLDER).join(&key);
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&other, b"another").unwrap();

    s.set_archive(at("loc-b"), &storage).unwrap();
    s.delete_due();
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    assert_eq!(storage.used_by("loc-a"), ["media library archive (Lib)"]);
    // Out of the list: it waits.
    storage.remove_in_use("loc-a").unwrap();
    std::fs::rename(&away, base.join("loc-a")).unwrap();
    s.delete_due();
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    let object = base.join("loc-a").join(ARCHIVE_FOLDER).join(&key);
    assert!(object.exists());
    // In it again.
    list("loc-a");
    until_deleted(&s);
    assert!(!object.exists());
    assert!(other.exists(), "not the other location's");
    idn_common::testing::wait_for("its use ended", Duration::from_secs(60), || {
        storage.used_by("loc-a").is_empty()
    });
}

/// A folder made at an archived item's place: the item is listed beside it, so that it can
/// be brought back; what is in the folder comes in as always.
#[test]
fn a_folder_at_an_archived_items_place_moves_the_item_beside_it() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-folder-there", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let folder = s.dir().join("Sunday/clip.mp4");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("in.mp4"), b"inside").unwrap();
    assert!(s.rescan());
    assert_eq!(s.item(&id).unwrap().path, "Sunday/clip (2).mp4");
    assert!(s.id_of("Sunday/clip.mp4/in.mp4").is_some());
    s.restore_one(&id, &AtomicBool::new(false)).unwrap();
    let back = s.dir().join("Sunday/clip (2).mp4");
    assert_eq!(std::fs::read(back).unwrap(), bytes);
}

/// A file at the place of an archived item that is in the trash: a new item; the trash's
/// goes beside it when it is restored, archived still.
#[test]
fn a_file_at_a_trashed_archived_items_place_is_a_new_item() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-trash-there", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    s.delete(&id, "test", None).unwrap();
    std::fs::write(s.dir().join("Sunday/clip.mp4"), b"another").unwrap();
    assert!(s.rescan());
    let new = s.id_of("Sunday/clip.mp4").unwrap();
    assert_ne!(new, id);
    let e = s.restore(&id).unwrap();
    assert!(e.archived.is_some());
    assert_eq!(e.path, "Sunday/clip (2).mp4");
    assert_eq!(s.id_of("Sunday/clip.mp4"), Some(new));
}

/// A file whose name differs from an archived item's only in case: where the disk takes the
/// two for one name the archived item goes beside it, elsewhere it keeps its place.
#[test]
fn a_file_with_an_archived_items_name_in_another_case() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-case", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    std::fs::write(s.dir().join("Sunday/CLIP.mp4"), b"another").unwrap();
    let one_name = s.dir().join("Sunday/clip.mp4").exists();
    assert!(s.rescan());
    assert!(s.id_of("Sunday/CLIP.mp4").is_some());
    let place = if one_name {
        "Sunday/clip (2).mp4"
    } else {
        "Sunday/clip.mp4"
    };
    let it = s.item(&id).unwrap();
    assert!(it.archived);
    assert_eq!(it.path, place);
}

/// Objects waiting to be deleted in a storage location: the log says whether it isn't in the
/// list, was taken out of it, or is in it and out of reach, once each.
#[test]
fn where_deletes_wait_is_said_as_it_is() {
    let line = |now: Owing, was| now.line(was, "loc-a", 2).unwrap_or_default();
    let (gone, away) = (Owing::NotListed, Owing::OutOfReach);
    assert!(line(gone, None).contains("isn't in this machine's list"));
    assert!(line(away, None).contains("in the list but out of reach"));
    for was in [away, Owing::Refuses, Owing::Answers] {
        assert!(line(gone, Some(was)).contains("taken out of the list"));
    }
    for same in [gone, away, Owing::Refuses, Owing::Answers] {
        assert_eq!(line(same, Some(same)), "");
    }
    assert_eq!(line(Owing::Answers, Some(away)), "");
    // By the error a call ended with.
    use idn_rclone::place::told;
    assert_eq!(Owing::of(&told(Trouble::NotReached, "no route")), away);
    let refused = told(Trouble::Refused, "oauth2: \"invalid_grant\"");
    assert_eq!(Owing::of(&refused), Owing::Refuses);
}

/// The archive's own thread of `s`, just opened, past its first tidying and with no other to
/// come: only the test deletes what is due. (On a busy machine the first came late, and
/// deleted it between two steps of a test.)
fn no_tidying(s: &LibraryServer) {
    idn_common::testing::wait_for("the first tidying", Duration::from_secs(60), || {
        let mut j = s.archive.jobs.lock_ok();
        // (Set once the deletes of that round are over.)
        let over = j.cleared_at.is_some();
        if over {
            j.tidy_at = Some(Instant::now() + Duration::from_secs(3600));
        }
        over
    });
}

/// The index of `s` made one that can't be written (a folder in its journal's place), until
/// what this gives is called.
fn unwritable(s: &Arc<LibraryServer>) -> impl FnOnce() + use<> {
    // (No write under way while it is swapped, here and back.)
    let _ix = s.index.lock_ok();
    let log = s.dir().join(META_DIR).join(index::JOURNAL_FILE);
    let aside = log.with_extension("log.aside");
    let was = log.is_file();
    if was {
        std::fs::rename(&log, &aside).unwrap();
    }
    std::fs::create_dir(&log).unwrap();
    let s = s.clone();
    move || {
        let _ix = s.index.lock_ok();
        std::fs::remove_dir(&log).unwrap();
        if was {
            std::fs::rename(&aside, &log).unwrap();
        }
    }
}

/// Archived while the index can't be written: the job fails, the file stays and the item is
/// one with its file here, now and after a restart. Nothing is sent when it can't be written
/// before; what was sent when it can't after is deleted once it is written, not before.
#[test]
fn nothing_is_archived_while_the_index_cant_be_written() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-unsaved", &mem, 3000, None);
    let not_written = || {
        let e = s.archive_one(&id, &AtomicBool::new(false)).unwrap_err();
        assert!(
            matches!(&e, JobError::Fail(w) if w.text == NOT_WRITTEN),
            "{e}"
        );
    };
    let writable = unwritable(&s);
    not_written();
    assert!(mem.objects.lock_ok().is_empty(), "nothing sent");
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    let writable = Arc::new(Mutex::new(None));
    let (lib, w) = (Arc::downgrade(&s), writable.clone());
    *mem.after_put.lock_ok() = Some(Box::new(move || {
        let undo: Box<dyn FnOnce() + Send> = Box::new(unwritable(&lib.upgrade().unwrap()));
        *w.lock_ok() = Some(undo);
    }));
    not_written();
    let writable = writable.lock_ok().take().unwrap();
    let file = s.dir().join("Sunday/clip.mp4");
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert!(!s.is_archived(&id));
    s.delete_due();
    assert_eq!(mem.objects.lock_ok().len(), 1, "kept for now");
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    s.delete_due();
    assert!(mem.objects.lock_ok().is_empty());
    let back = Index::load(s.dir()).unwrap();
    assert!(back.get(&id).unwrap().archived.is_none());
    // Asked again: archived.
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    assert!(!file.exists() && s.is_archived(&id));
}

/// Restored while the index can't be written: the file is back, and its object stays until
/// the index says so on the disk.
#[test]
fn a_restores_object_stays_until_the_index_is_written() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-restore-unsaved", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    let writable = unwritable(&s);
    s.restore_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        std::fs::read(s.dir().join("Sunday/clip.mp4")).unwrap(),
        bytes
    );
    s.delete_due();
    assert!(mem.has(&key));
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    s.delete_due();
    assert!(!mem.has(&key));
}

/// A write of the index that fails just after the deletes' thread looked whether it is
/// written: what was noted in it isn't deleted.
#[test]
fn nothing_is_deleted_by_an_index_not_written_since_it_was_looked_at() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-unsaved-between", &mem, 3000, None);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let key = key_of(&s, &id);
    let writable = unwritable(&s);
    // (The object noted as needed no more, in memory only.)
    s.restore_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(s.archive_status()["delete_waiting"], 1);
    // (What `delete_due` does once it has looked.)
    assert!(!s.delete_unneeded(&settings(), &settings().place(), mem.as_ref()));
    assert!(mem.has(&key));
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    until_deleted(&s);
    assert!(!mem.has(&key));
}

/// The index not to be written any more from the first of several deletes on: the others wait
/// until it is.
#[test]
fn deletes_stop_where_the_index_cant_be_written_any_more() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-archive-unsaved-midway", &mem, 3000, None);
    no_tidying(&s);
    let other = add(&base, &s, "other.mp4", 3000, None);
    for i in [&id, &other] {
        s.archive_one(i, &AtomicBool::new(false)).unwrap();
        s.delete(i, "test", None).unwrap();
        s.index.lock_ok().trash.get_mut(i).unwrap().at = TRASHED_AT;
    }
    let writable = Arc::new(Mutex::new(None));
    let (lib, w) = (Arc::downgrade(&s), writable.clone());
    *mem.on_remove.lock_ok() = Some(Box::new(move || {
        let undo: Box<dyn FnOnce() + Send> = Box::new(unwritable(&lib.upgrade().unwrap()));
        *w.lock_ok() = Some(undo);
    }));
    s.delete_due();
    assert_eq!(mem.objects.lock_ok().len(), 1, "the second left");
    let writable = writable.lock_ok().take().unwrap();
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    until_deleted(&s);
    assert!(mem.objects.lock_ok().is_empty());
}

/// A program that ends with an item's object sent and the item not marked yet: the object is
/// deleted after the next start, the item's file stays.
#[test]
fn an_object_sent_and_never_recorded_is_deleted_after_a_restart() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-archive-cut-between", &mem, 3000, None);
    mem.down_after_put.store(true, Ordering::Relaxed);
    let r = s.archive_one(&id, &AtomicBool::new(false));
    assert!(matches!(r, Err(JobError::Wait(_))));
    mem.down.store(false, Ordering::Relaxed);
    // (Its job still sends it: not touched.)
    s.delete_due();
    assert_eq!(mem.objects.lock_ok().len(), 1);
    let dir = s.dir().to_owned();
    s.close().unwrap();

    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    until_deleted(&s);
    assert!(mem.objects.lock_ok().is_empty());
    assert!(!s.is_archived(&id));
    assert_eq!(std::fs::read(s.path_of(&id).unwrap()).unwrap(), bytes);
    // Archived after all: noted no more.
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(s.archive_status()["delete_waiting"], 0);
    assert!(mem.has(&key_of(&s, &id)));
}

/// An object noted while it was sent is left when it may be the only copy: its item isn't
/// known here, or its file isn't to be seen; and one of an archived recording is that
/// recording's.
#[test]
fn an_object_that_may_be_the_only_copy_is_never_deleted() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-archive-only-copy", &mem, 3000, None);
    let place = settings().place();
    let file = s.path_of(&id).unwrap();
    crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let take = s.id_of("Recordings/Sunday").unwrap();
    s.archive_one(&take, &AtomicBool::new(false)).unwrap();
    let sound = mem.objects.lock_ok().keys().next().unwrap().clone();
    assert!(sound.starts_with(&format!("{}/", key_of(&s, &take))));
    std::fs::rename(&file, file.with_extension("aside")).unwrap();
    {
        let mut ix = s.index.lock_ok();
        ix.note_unneeded(sound.clone(), Some(place.clone()));
        ix.note_sending("Lib/unknown.mp4".into(), place.clone(), "0123456789abcdef");
        ix.note_sending("Lib/unseen.mp4".into(), place.clone(), &id);
    }
    for k in ["Lib/unknown.mp4", "Lib/unseen.mp4"] {
        mem.objects.lock_ok().insert(k.into(), b"bytes".to_vec());
    }
    s.delete_due();
    assert!(mem.has(&sound) && mem.has("Lib/unknown.mp4") && mem.has("Lib/unseen.mp4"));
    // The item's file is seen again: its object goes.
    std::fs::rename(file.with_extension("aside"), &file).unwrap();
    s.rescan();
    until_deleted(&s);
    assert!(mem.has(&sound) && mem.has("Lib/unknown.mp4") && !mem.has("Lib/unseen.mp4"));
}

/// Where item `id`'s bytes are, as it is listed.
fn state(s: &LibraryServer, id: &str) -> String {
    s.item(id).unwrap().cloud.state
}

/// The details of the events of `kind` item `id` had since `seq`.
fn told(s: &LibraryServer, seq: u64, kind: &str, id: &str) -> Vec<Value> {
    let (c, _, _) = s.changes(seq, Duration::ZERO);
    c.iter()
        .filter(|c| c.kind == kind && c.id == id)
        .map(|c| c.detail.clone().unwrap_or_default())
        .collect()
}

/// The key of the copy of item `id`, which is in both places.
fn copy_key(s: &LibraryServer, id: &str) -> String {
    let ix = s.index.lock_ok();
    ix.get(id).unwrap().copy.as_ref().unwrap().key.clone()
}

/// The code a job failed with.
fn code_of(r: Result<(), JobError>) -> Code {
    match r {
        Err(JobError::Fail(why)) => why.code,
        r => panic!("{r:?}"),
    }
}

/// A file's time long ago: any write changes it.
const LONG_AGO: Option<u64> = Some(1_600_000_000);

/// Copied, dropped, brought back with and without its copy: each state listed and told, one
/// upload in all; the same for an item and for a recording.
#[test]
fn a_copy_is_dropped_and_brought_back_with_no_second_upload() {
    let mem = Arc::new(Mem::default());
    let (_base, s, clip, _) = library("lib-cloud-round", &mem, 3000, LONG_AGO);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let rec = s.id_of("Recordings/Sunday").unwrap();
    for (id, file, n) in [
        (&clip, s.dir().join("Sunday/clip.mp4"), 1),
        (&rec, dir.join("01 Vox.wav"), 5),
    ] {
        let bytes = std::fs::read(&file).unwrap();
        mem.puts.store(0, Ordering::Relaxed);
        let (_, seq, _) = s.changes(0, Duration::ZERO);
        assert_eq!(state(&s, id), "local");
        s.copy_one(id, &AtomicBool::new(false)).unwrap();
        let it = s.item(id).unwrap();
        assert_eq!(it.cloud.state, "both");
        assert_eq!(it.cloud.verified.as_deref(), Some("sha256"));
        assert!(!it.archived && file.exists());
        s.local_path(id).unwrap();
        let key = copy_key(&s, id);
        let d = told(&s, seq, "copied", id);
        assert_eq!((d.len(), &d[0]["key"]), (1, &json!(key)));
        // A look at the folder changes nothing; a second copy neither.
        s.rescan();
        s.copy_one(id, &AtomicBool::new(false)).unwrap();
        assert_eq!(state(&s, id), "both");

        s.archive_one(id, &AtomicBool::new(false)).unwrap();
        assert_eq!(state(&s, id), "cloud");
        assert!(!file.exists() && s.is_archived(id));
        assert_eq!(key_of(&s, id), key);
        assert_eq!(told(&s, seq, "archived", id).len(), 1);

        s.restore_from_cloud(id, Some(true), &AtomicBool::new(false))
            .unwrap();
        assert_eq!(state(&s, id), "both");
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        assert_eq!(copy_key(&s, id), key);
        s.rescan();
        assert_eq!(state(&s, id), "both", "its file is the one that was sent");
        s.archive_one(id, &AtomicBool::new(false)).unwrap();
        assert_eq!(mem.puts.load(Ordering::Relaxed), n, "sent once");

        s.restore_from_cloud(id, None, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(state(&s, id), "local");
        assert_eq!(told(&s, seq, "restored", id).len(), 2);
        assert!(mem.objects.lock_ok().is_empty());
        assert_eq!(s.archive_status()["delete_waiting"], 0);
    }
    // As the settings say, where the call doesn't.
    let keep = ArchiveSettings {
        keep_copy_on_restore: true,
        ..settings()
    };
    s.set_archive_bucket(keep, mem.clone()).unwrap();
    s.archive_one(&clip, &AtomicBool::new(false)).unwrap();
    s.restore_from_cloud(&clip, None, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(state(&s, &clip), "both");
    s.archive_one(&clip, &AtomicBool::new(false)).unwrap();
    s.restore_from_cloud(&clip, Some(false), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(state(&s, &clip), "local");
}

/// A file changed behind the library's back is never removed on the strength of its old
/// copy: it is sent as it is now under a key of its own, and the old object stays for the
/// trash's days.
#[test]
fn a_changed_file_is_sent_again_before_it_is_dropped() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-cloud-changed", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let old = copy_key(&s, &id);
    let file = s.dir().join("Sunday/clip.mp4");
    // Refused while it is sent: the file stays, the item is only here.
    std::fs::write(&file, vec![5; 2000]).unwrap();
    *mem.refuse_puts.lock_ok() = Some(".mp4".into());
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::RefusedByStore
    );
    assert_eq!(state(&s, &id), "local");
    assert_eq!(std::fs::read(&file).unwrap(), vec![5; 2000]);
    *mem.refuse_puts.lock_ok() = None;

    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let new = key_of(&s, &id);
    assert_ne!(new, old);
    assert_eq!(mem.objects.lock_ok()[&new], vec![5; 2000]);
    assert!(!file.exists());
    s.delete_due();
    assert!(mem.has(&old) && mem.has(&new));
    trash_days_go_by(&s);
    until_deleted(&s);
    assert!(!mem.has(&old) && mem.has(&new));
}

/// The trash's days gone by for what is kept by count, and the trash emptied.
fn trash_days_go_by(s: &LibraryServer) {
    let mut ix = s.index.lock_ok();
    ix.purge_trash();
    ix.trash_age.counted += ix.trash_days() * 86_400;
    ix.purge_trash();
    s.saved(&ix);
}

/// The versions of item `id` kept in the bucket.
fn in_store(s: &LibraryServer, id: &str) -> Vec<Value> {
    let v = s.replaced(&Caller::local(&json!({})), Some(id));
    let all = v["versions"].as_array().unwrap().iter();
    all.filter(|r| r["in_store"] == true).cloned().collect()
}

/// A file changed by damage or mistake: its good copy stays in the bucket through a restart, is
/// listed, and is brought back to the item's place, the changed file kept as a version.
#[test]
fn a_changed_files_old_copy_is_kept_and_brought_back() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-cloud-kept", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let old = copy_key(&s, &id);
    let dir = s.dir().to_owned();
    let file = dir.join("Sunday/clip.mp4");
    std::fs::write(&file, b"damaged").unwrap();
    s.rescan();
    assert_eq!(state(&s, &id), "local");
    s.delete_due();
    assert!(mem.has(&old));
    s.close().unwrap();

    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    s.delete_due();
    assert!(mem.has(&old));
    let v = in_store(&s, &id);
    assert_eq!((v.len(), &v[0]["size"]), (1, &json!(3000)));
    assert!(v[0]["since"].is_null());
    let version = v[0]["id"].as_str().unwrap();
    let admin = Caller::local(&json!({}));
    let back = || s.replaced_restore(&admin, version, Default::default(), None);
    // The bucket out of reach, or the object gone: nothing changes.
    mem.down.store(true, Ordering::Relaxed);
    assert!(back().is_err());
    mem.down.store(false, Ordering::Relaxed);
    let object = mem.objects.lock_ok().remove(&old).unwrap();
    assert!(back().is_err());
    mem.objects.lock_ok().insert(old, object);
    assert_eq!(std::fs::read(&file).unwrap(), b"damaged");
    assert_eq!(in_store(&s, &id).len(), 1);

    back().unwrap();
    until_restored(&s, &id);
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    assert!(in_store(&s, &id).is_empty());
    let v = s.replaced(&admin, Some(&id));
    assert_eq!(v["versions"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["versions"][0]["file"], true);
    // And that one in turn.
    let damaged = v["versions"][0]["id"].as_str().unwrap();
    s.replaced_restore(&admin, damaged, Default::default(), None)
        .unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"damaged");
}

/// A recording whose sound changed: its copy comes back as a recording of its own beside it.
#[test]
fn a_changed_recordings_old_copy_comes_back_beside_it() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-cloud-kept-recording", &mem, 3000, LONG_AGO);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let vox = std::fs::read(dir.join("01 Vox.wav")).unwrap();
    std::fs::write(dir.join("01 Vox.wav"), &vox[..vox.len() - 400]).unwrap();
    s.rescan();
    assert_eq!(state(&s, &id), "local");
    let v = in_store(&s, &id);
    assert_eq!(v.len(), 1);
    let admin = Caller::local(&json!({}));
    let it = s
        .replaced_restore(
            &admin,
            v[0]["id"].as_str().unwrap(),
            Default::default(),
            None,
        )
        .unwrap();
    let new = it["id"].as_str().unwrap();
    assert_ne!(new, id);
    until_restored(&s, new);
    assert_eq!(s.id_of("Recordings/Sunday (2)").as_deref(), Some(new));
    let back = s.dir().join("Recordings/Sunday (2)/01 Vox.wav");
    assert_eq!(std::fs::read(back).unwrap(), vox);
    assert_eq!(state(&s, &id), "local");
}

/// A file replaced through the library, its old bytes kept here: its copy goes at once.
#[test]
fn a_replaced_files_copy_goes_at_once() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-cloud-replaced", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let old = copy_key(&s, &id);
    let new = base.join("new.mp4");
    std::fs::write(&new, b"new bytes").unwrap();
    s.replace_from(&id, &new, Default::default(), "test")
        .unwrap();
    assert!(in_store(&s, &id).is_empty());
    until_deleted(&s);
    assert!(!mem.has(&old));
}

/// The object gone, cut short or another in the store: said, the item sent again, its file
/// there until that is done.
#[test]
fn an_object_that_isnt_what_was_sent_is_said_and_sent_again() {
    for (name, code) in [
        ("lib-cloud-missing", "copy_missing"),
        ("lib-cloud-short", "copy_differs"),
        ("lib-cloud-other", "copy_differs"),
    ] {
        let mem = Arc::new(Mem::default());
        let (_base, s, id, bytes) = library(name, &mem, 3000, LONG_AGO);
        s.copy_one(&id, &AtomicBool::new(false)).unwrap();
        let old = copy_key(&s, &id);
        {
            let mut objects = mem.objects.lock_ok();
            match name {
                "lib-cloud-missing" => objects.remove(&old),
                "lib-cloud-short" => objects.insert(old.clone(), bytes[..10].to_vec()),
                _ => objects.insert(old.clone(), vec![1; 3000]),
            };
        }
        let file = s.dir().join("Sunday/clip.mp4");
        let (_, seq, _) = s.changes(0, Duration::ZERO);
        *mem.refuse_puts.lock_ok() = Some(".mp4".into());
        assert!(s.archive_one(&id, &AtomicBool::new(false)).is_err());
        assert_eq!(state(&s, &id), "local");
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
        let d = told(&s, seq, "archive_failed", &id);
        assert_eq!(
            (&d[0]["what"], &d[0]["code"]),
            (&json!("archive"), &json!(code))
        );
        *mem.refuse_puts.lock_ok() = None;
        s.archive_one(&id, &AtomicBool::new(false)).unwrap();
        assert!(!file.exists());
        assert_eq!(mem.objects.lock_ok()[&key_of(&s, &id)], bytes);
    }
}

/// A store that doesn't answer: the job waits, the file stays and the item is in both places.
#[test]
fn a_drop_waits_for_the_store() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-cloud-drop-down", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    mem.down.store(true, Ordering::Relaxed);
    let r = s.archive_one(&id, &AtomicBool::new(false));
    assert!(matches!(r, Err(JobError::Wait(_))), "{r:?}");
    assert_eq!(state(&s, &id), "both");
    assert_eq!(std::fs::read(s.path_of(&id).unwrap()).unwrap(), bytes);
}

/// A copy checked by its size alone is not dropped, unless the settings allow it.
#[test]
fn a_copy_checked_by_size_alone_is_not_dropped() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-cloud-size-only", &mem, 3000, LONG_AGO);
    mem.size_only.store(true, Ordering::Relaxed);
    let file = s.dir().join("Sunday/clip.mp4");
    // Sent, and in both places: its file stays.
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::CopyUnverified
    );
    let it = s.item(&id).unwrap();
    assert_eq!(it.cloud.state, "both");
    assert_eq!(it.cloud.verified.as_deref(), Some("size"));
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::CopyUnverified
    );
    assert!(file.exists());
    assert_eq!(mem.puts.load(Ordering::Relaxed), 1);
    let any = ArchiveSettings {
        drop_needs_content_check: false,
        ..settings()
    };
    s.set_archive_bucket(any, mem.clone()).unwrap();
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    assert!(!file.exists());
    assert_eq!(mem.puts.load(Ordering::Relaxed), 1);
}

/// A file with other bytes than were sent, though the same size and time (a bad disk): found
/// by its SHA-256 worked out again, and neither it nor its copy is removed. Without that
/// setting its size and time are gone by.
#[test]
fn a_damaged_file_and_its_copy_both_stay() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-cloud-damaged", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let key = copy_key(&s, &id);
    let file = s.dir().join("Sunday/clip.mp4");
    std::fs::write(&file, vec![5; 3000]).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000))
        .unwrap();
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::CopyDiffers
    );
    assert!(file.exists());
    assert_eq!(state(&s, &id), "both");
    assert_eq!(mem.objects.lock_ok()[&key], bytes);
}

/// A drop while the index can't be written: the file stays, the item is in both places, now
/// and after a restart; and a copy sent then is no copy, its object deleted later.
#[test]
fn nothing_is_dropped_while_the_index_cant_be_written() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-cloud-unsaved", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let key = copy_key(&s, &id);
    let file = s.dir().join("Sunday/clip.mp4");
    let writable = unwritable(&s);
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::Failed
    );
    assert!(file.exists());
    assert_eq!(state(&s, &id), "both");
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    let back = Index::load(s.dir()).unwrap();
    assert_eq!(back.get(&id).unwrap().cloud_state(), "both");
    s.delete_due();
    assert!(mem.has(&key));

    let other = add(&base, &s, "other.mp4", 3000, LONG_AGO);
    let writable = Arc::new(Mutex::new(None));
    let (lib, w) = (Arc::downgrade(&s), writable.clone());
    *mem.after_put.lock_ok() = Some(Box::new(move || {
        let undo: Box<dyn FnOnce() + Send> = Box::new(unwritable(&lib.upgrade().unwrap()));
        *w.lock_ok() = Some(undo);
    }));
    assert_eq!(
        code_of(s.copy_one(&other, &AtomicBool::new(false))),
        Code::Failed
    );
    assert_eq!(state(&s, &other), "local");
    let writable = writable.lock_ok().take().unwrap();
    writable();
    assert!(s.saved_whether(&s.index.lock_ok()));
    until_deleted(&s);
    assert_eq!(mem.objects.lock_ok().len(), 1);
}

/// A program that ends between the index saying an item is only in the cloud and its file
/// being removed: the file is found at its place, and nothing is lost either way.
#[test]
fn a_file_left_by_a_drop_cut_short_is_the_item_again() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-cloud-drop-cut", &mem, 3000, LONG_AGO);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    let dir = s.dir().to_owned();
    s.close().unwrap();
    // (As such an end leaves it.)
    let file = dir.join("Sunday/clip.mp4");
    std::fs::write(&file, &bytes).unwrap();
    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.rescan();
    assert_eq!(s.id_of("Sunday/clip.mp4"), Some(id.clone()));
    assert_eq!(state(&s, &id), "both");
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
}

/// The copy let go of: the item only here again, its object deleted; also after a restart
/// that came between. A folder's are let go of together; one with no copy is said when asked
/// for by itself.
#[test]
fn a_forgotten_copy_is_deleted_and_the_file_stays() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-cloud-forget", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let (_, seq, _) = s.changes(0, Duration::ZERO);
    mem.down.store(true, Ordering::Relaxed);
    let v = s.archive_forget_copy(None, Some("Sunday")).unwrap();
    assert_eq!(v["forgotten"], json!([id]));
    assert_eq!(state(&s, &id), "local");
    assert_eq!(told(&s, seq, "copy_forgotten", &id).len(), 1);
    let v = s.archive_forget_copy(Some(&id), None).unwrap();
    assert_eq!(v["skipped"][0]["id"], json!(id));
    let dir = s.dir().to_owned();
    s.close().unwrap();
    mem.down.store(false, Ordering::Relaxed);

    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    until_deleted(&s);
    assert!(mem.objects.lock_ok().is_empty());
    assert_eq!(std::fs::read(s.path_of(&id).unwrap()).unwrap(), bytes);
}

/// A copy is let go of only while the item's file is here with the bytes that were sent: not
/// with the file gone though no look has found that yet, with other bytes of the same size and
/// time, nor with its disk away. The copy stays then, and its object.
#[test]
fn a_copy_that_may_be_the_only_one_is_not_forgotten() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, bytes) = library("lib-cloud-forget-only", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let key = copy_key(&s, &id);
    let file = s.dir().join("Sunday/clip.mp4");
    let refused = |code: &str| {
        let v = s.archive_forget_copy(Some(&id), None).unwrap();
        assert_eq!(v["forgotten"], json!([]), "{v}");
        assert_eq!(v["skipped"][0]["code"], code, "{v}");
        assert_eq!(copy_key(&s, &id), key);
        s.delete_due();
        assert!(mem.has(&key));
    };
    std::fs::remove_file(&file).unwrap();
    refused("cloud");
    std::fs::write(&file, vec![5; 3000]).unwrap();
    set_time(&file, 1_600_000_000);
    refused("copy_differs");
    std::fs::write(&file, &bytes).unwrap();
    set_time(&file, 1_600_000_000);
    let disk = |d: Option<index::OnDisk>| {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        std::mem::replace(&mut e.copy.as_mut().unwrap().disk, d)
    };
    let was = disk(Some(index::OnDisk {
        folder: "Sunday".into(),
        device: 77,
    }));
    refused("busy");
    disk(was);
    let v = s.archive_forget_copy(Some(&id), None).unwrap();
    assert_eq!(v["forgotten"], json!([id]));

    // The file gone before the object is: the object stays.
    std::fs::remove_file(&file).unwrap();
    s.delete_due();
    assert!(mem.has(&key));
    std::fs::write(&file, &bytes).unwrap();
    set_time(&file, 1_600_000_000);
    until_deleted(&s);
    assert!(!mem.has(&key));
}

/// An item whose copy was let go of deleted before the object is: its file is in the trash,
/// and the object goes.
#[test]
fn a_forgotten_copy_of_an_item_in_the_trash_is_deleted() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-cloud-forget-trash", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    s.archive_forget_copy(Some(&id), None).unwrap();
    s.delete(&id, "test", None).unwrap();
    until_deleted(&s);
    assert!(mem.objects.lock_ok().is_empty());
    s.restore(&id).unwrap();
    assert!(s.path_of(&id).is_some());
}

/// The disk a recording is on gone between its job being queued and being done, its folder left
/// empty: the job fails, and its copy, now the only one, stays. The same with the disk there and
/// a sound file missing.
#[test]
fn a_job_never_lets_go_of_the_copy_of_a_recording_whose_disk_is_away() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (base, s, _, _) = library("lib-cloud-disk-away", &mem, 3000, LONG_AGO);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.copy_one(&id, &go).unwrap();
    let n = mem.objects.lock_ok().len();
    let stays = || {
        assert_eq!(code_of(s.archive_one(&id, &go)), Code::Busy);
        assert_eq!(state(&s, &id), "both");
        s.delete_due();
        assert_eq!(mem.objects.lock_ok().len(), n);
    };
    let aside = base.join("aside.wav");
    std::fs::rename(dir.join("01 Vox.wav"), &aside).unwrap();
    stays();
    std::fs::rename(&aside, dir.join("01 Vox.wav")).unwrap();

    let disk = |d: Option<index::OnDisk>| {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        std::mem::replace(&mut e.copy.as_mut().unwrap().disk, d)
    };
    // (As if a disk had been mounted there: only its empty folder is left.)
    let was = disk(Some(index::OnDisk {
        folder: "Recordings/Sunday".into(),
        device: 77,
    }));
    let away = base.join("away");
    std::fs::rename(&dir, &away).unwrap();
    std::fs::create_dir(&dir).unwrap();
    stays();
    s.send_small(&id, &go).unwrap();
    assert_eq!(mem.objects.lock_ok().len(), n);
    // The disk back: the job is done, with nothing sent.
    std::fs::remove_dir(&dir).unwrap();
    std::fs::rename(&away, &dir).unwrap();
    disk(was);
    let puts = mem.puts.load(Ordering::Relaxed);
    s.archive_one(&id, &go).unwrap();
    assert_eq!(state(&s, &id), "cloud");
    assert_eq!(mem.puts.load(Ordering::Relaxed), puts);
}

/// A recording's copy stays while one of its sound files, or its manifest, isn't here.
#[test]
fn a_recordings_copy_is_forgotten_only_with_all_its_files_here() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-cloud-forget-recording", &mem, 3000, LONG_AGO);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    for f in ["01 Vox.wav", crate::recording::SESSION] {
        let aside = s.dir().with_extension("aside");
        std::fs::rename(dir.join(f), &aside).unwrap();
        let v = s.archive_forget_copy(Some(&id), None).unwrap();
        assert_eq!(v["skipped"][0]["code"], "cloud", "{f}: {v}");
        std::fs::rename(&aside, dir.join(f)).unwrap();
    }
    let v = s.archive_forget_copy(Some(&id), None).unwrap();
    assert_eq!(v["forgotten"], json!([id]));
    s.rescan();
    until_deleted(&s);
    assert!(mem.objects.lock_ok().is_empty());
}

/// Asked over the site: a copy, a restore that keeps it, and what is wrong with a request;
/// how a job goes is said with the item.
#[test]
fn the_requests_copy_and_keep() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-cloud-requests", &mem, 3000, LONG_AGO);
    let who = Caller::local(&Value::Null);
    let ask = |kind: &str, v: Value| request(&s, &who, kind, &v).unwrap();
    let until = |to: &str| {
        idn_common::testing::wait_for(to, Duration::from_secs(20), || state(&s, &id) == to);
    };
    let v = ask(kinds::ARCHIVE_COPY, json!({"id": id})).unwrap();
    assert_eq!(v["queued"], json!([id]));
    until("both");
    let v = ask(kinds::ARCHIVE_COPY, json!({"id": id})).unwrap();
    assert_eq!(v["skipped"][0]["why"], "copied already");
    assert_eq!(v["skipped"][0]["code"], "failed");
    let v = ask(kinds::ARCHIVE_COPY, json!({"folder": ""})).unwrap();
    assert_eq!(v, json!({"queued": [], "skipped": []}));
    ask(kinds::ARCHIVE, json!({"id": id})).unwrap();
    until("cloud");
    assert!(ask(kinds::ARCHIVE_RESTORE, json!({"id": id, "keep": "yes"})).is_err());
    ask(kinds::ARCHIVE_RESTORE, json!({"id": id, "keep": true})).unwrap();
    until("both");
    // One that fails says so with the item, until one works.
    mem.objects.lock_ok().clear();
    *mem.refuse_puts.lock_ok() = Some(".mp4".into());
    ask(kinds::ARCHIVE, json!({"id": id})).unwrap();
    idn_common::testing::wait_for("the failure", Duration::from_secs(20), || {
        let f = s.item(&id).unwrap().cloud.failed;
        f.is_some_and(|f| (f.what.as_str(), f.code.as_str()) == ("archive", "refused_by_store"))
    });
    *mem.refuse_puts.lock_ok() = None;
    ask(kinds::ARCHIVE_COPY, json!({"id": id})).unwrap();
    until("both");
    assert!(s.item(&id).unwrap().cloud.failed.is_none());
}

/// Waits until item `id` is in the state `to`.
fn until_state(s: &LibraryServer, id: &str, to: &str) {
    idn_common::testing::wait_for(to, Duration::from_secs(20), || state(s, id) == to);
}

/// Waits until item `id` is being moved the way `way`.
fn until_moving(s: &LibraryServer, id: &str, way: &str) {
    idn_common::testing::wait_for(way, Duration::from_secs(20), || {
        s.item(id).unwrap().cloud.moving.as_deref() == Some(way)
    });
}

/// A restore asked for while an upload is half way: brought back at once, the upload resting
/// meanwhile and then going on under its key; nothing half sent looks whole, and no failure is
/// told of it.
#[test]
fn a_restore_runs_beside_an_upload_which_rests() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, bytes) = library("lib-lanes-beside", &mem, 3000, LONG_AGO);
    let other = add(&base, &s, "other.mp4", 2000, LONG_AGO);
    s.archive_one(&other, &AtomicBool::new(false)).unwrap();
    let (_, seq, _) = s.changes(0, Duration::ZERO);
    mem.hold(&id);
    s.archive_copy(Some(&id), None).unwrap();
    until_moving(&s, &id, "up");
    // (Read by range beside it all.)
    let src = s.archived_source(&other).unwrap();
    assert_eq!(src.read(0, 5).unwrap(), b"other");
    s.archive_restore(Some(&other), None, None).unwrap();
    until_state(&s, &other, "local");
    assert_eq!(state(&s, &id), "local");
    assert!(!mem.objects.lock_ok().keys().any(|k| k.contains(&id)));
    let begun = || s.archive.jobs.lock_ok().sending.get(&id).cloned();
    idn_common::testing::wait_for("its key", Duration::from_secs(20), || begun().is_some());
    let key = begun().unwrap();
    mem.let_go();
    until_state(&s, &id, "both");
    assert_eq!(copy_key(&s, &id), key);
    assert_eq!(mem.objects.lock_ok()[&key], bytes);
    assert!(told(&s, seq, "archive_failed", &id).is_empty());
}

/// A recording's upload that rested between two of its files doesn't send the first again.
#[test]
fn an_upload_goes_on_after_the_files_it_has_sent() {
    let mem = Arc::new(Mem::default());
    let (_base, s, _, _) = library("lib-lanes-goes-on", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    let sound = recordings::sound_files(&dir);
    let last = &sound.last().unwrap().0;
    mem.hold(&format!("/{last}"));
    s.archive_copy(Some(&id), None).unwrap();
    idn_common::testing::wait_for("the first files", Duration::from_secs(20), || {
        mem.puts.load(Ordering::Relaxed) == sound.len() as u64 + 1
    });
    s.archive_hold_uploads(true).unwrap();
    idn_common::testing::wait_for("the rest", Duration::from_secs(20), || {
        let c = s.item(&id).unwrap().cloud;
        c.waiting && c.moving.is_none()
    });
    mem.let_go();
    s.archive_hold_uploads(false).unwrap();
    until_state(&s, &id, "both");
    // (Its manifest and markers too.)
    assert_eq!(mem.puts.load(Ordering::Relaxed), sound.len() as u64 + 2);
}

/// A small restore put ahead of a large one that is half way: it is brought back first, and the
/// large one goes on from what it has.
#[test]
fn an_ordered_restore_makes_the_one_under_way_wait() {
    let mem = Arc::new(Mem::default());
    let (base, s, large, bytes) = library("lib-lanes-order", &mem, 4000, LONG_AGO);
    let small = add(&base, &s, "small.mp4", 100, LONG_AGO);
    let third = add(&base, &s, "third.mp4", 200, LONG_AGO);
    for id in [&large, &small, &third] {
        s.archive_one(id, &AtomicBool::new(false)).unwrap();
    }
    mem.hold(&large);
    for id in [&large, &third, &small] {
        s.archive_restore(Some(id), None, None).unwrap();
    }
    until_moving(&s, &large, "down");
    let (_, seq, _) = s.changes(0, Duration::ZERO);
    let v = s.archive_order(&[small.clone(), "nothing-here".into()]);
    assert_eq!(v["order"], json!([small, large, third]));
    until_state(&s, &small, "local");
    assert_eq!(state(&s, &third), "cloud");
    until_moving(&s, &large, "down");
    mem.let_go();
    until_state(&s, &third, "local");
    assert_eq!(state(&s, &large), "local");
    assert_eq!(std::fs::read(s.path_of(&large).unwrap()).unwrap(), bytes);
    assert_eq!(mem.fetched.load(Ordering::Relaxed), 4300, "nothing twice");
    assert!(told(&s, seq, "archive_failed", &large).is_empty());
}

/// Given up: a job under way stops and says so, one that waits is taken out, and the items stay
/// where they were, with nothing left of what was sent or fetched.
#[test]
fn a_job_given_up_leaves_its_item_where_it_was() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-lanes-cancel", &mem, 3000, LONG_AGO);
    let other = add(&base, &s, "other.mp4", 2000, LONG_AGO);
    let cloud = add(&base, &s, "cloud.mp4", 1000, LONG_AGO);
    s.archive_one(&cloud, &AtomicBool::new(false)).unwrap();
    let (_, seq, _) = s.changes(0, Duration::ZERO);
    let given_up = |id: &str, what: &str| {
        idn_common::testing::wait_for("the end", Duration::from_secs(20), || {
            let t = told(&s, seq, "archive_failed", id);
            t.iter()
                .any(|t| t["code"] == "cancelled" && t["what"] == what)
        });
    };
    mem.hold(&id);
    s.archive(Some(&id), None).unwrap();
    s.archive(Some(&other), None).unwrap();
    until_moving(&s, &id, "up");
    let v = s.archive_cancel(Some(&other), None).unwrap();
    assert_eq!(v, json!({"stopped": [], "dropped": [other]}));
    let v = s.archive_cancel(None, Some("Sunday")).unwrap();
    assert_eq!(v, json!({"stopped": [id], "dropped": []}));
    given_up(&id, "archive");
    mem.hold(&cloud);
    s.archive_restore(Some(&cloud), None, None).unwrap();
    until_moving(&s, &cloud, "down");
    assert_eq!(
        s.archive_cancel(Some(&cloud), None).unwrap()["stopped"],
        json!([cloud])
    );
    given_up(&cloud, "restore");
    mem.let_go();
    for (id, to) in [(&id, "local"), (&other, "local"), (&cloud, "cloud")] {
        let c = s.item(id).unwrap().cloud;
        assert_eq!((c.state.as_str(), c.waiting), (to, false));
        assert!(c.moving.is_none() && c.failed.is_none());
    }
    assert!(told(&s, seq, "archive_failed", &other).is_empty());
    assert_eq!(mem.objects.lock_ok().len(), 1);
    let left = s.dir().join(META_DIR).join(ARCHIVE_DIR).join("restore");
    assert!(!left.join(&cloud).exists());
}

/// Uploads held: nothing is sent, also after the library is opened anew, while a file whose
/// bytes are in the bucket still goes and a restore still runs.
#[test]
fn held_uploads_wait_until_they_are_let_go_on() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-lanes-held", &mem, 3000, LONG_AGO);
    let both = add(&base, &s, "both.mp4", 2000, LONG_AGO);
    s.copy_one(&both, &AtomicBool::new(false)).unwrap();
    let who = Caller::local(&Value::Null);
    let ask =
        |s: &LibraryServer, v: Value| request(s, &who, kinds::ARCHIVE_HOLD_UPLOADS, &v).unwrap();
    assert!(ask(&s, json!({})).is_err());
    assert_eq!(ask(&s, json!({"on": true})).unwrap()["uploads_held"], true);
    s.archive_copy(Some(&id), None).unwrap();
    s.archive(Some(&both), None).unwrap();
    until_state(&s, &both, "cloud");
    s.archive_restore(Some(&both), None, None).unwrap();
    until_state(&s, &both, "local");
    assert!(s.item(&id).unwrap().cloud.waiting);
    assert_eq!(mem.puts.load(Ordering::Relaxed), 1);
    let dir = s.dir().to_owned();
    s.close().unwrap();

    let s = LibraryServer::open(&dir, "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    assert_eq!(s.archive_status()["uploads_held"], true);
    s.archive_copy(Some(&id), None).unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(state(&s, &id), "local");
    assert_eq!(
        ask(&s, json!({"on": false})).unwrap()["uploads_held"],
        false
    );
    until_state(&s, &id, "both");
}

/// The library closed half way through an upload and a restore: opened anew, nothing half sent
/// is there, the items are where they were, and a restore asked for again goes on from what it
/// has. What was fetched of an item that is back by now goes.
#[test]
fn a_close_half_way_leaves_the_items_where_they_were() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-lanes-closed", &mem, 3000, LONG_AGO);
    let cloud = add(&base, &s, "cloud.mp4", 1000, LONG_AGO);
    s.archive_one(&cloud, &AtomicBool::new(false)).unwrap();
    let dir = s.dir().to_owned();
    mem.hold("mp4");
    s.archive_copy(Some(&id), None).unwrap();
    until_moving(&s, &id, "up");
    s.archive_restore(Some(&cloud), None, None).unwrap();
    until_moving(&s, &cloud, "down");
    idn_common::testing::wait_for("half of it", Duration::from_secs(20), || {
        mem.fetched.load(Ordering::Relaxed) == 500
    });
    s.close().unwrap();
    mem.let_go();

    let s = LibraryServer::open(&dir, "Lib").unwrap();
    let left = dir.join(META_DIR).join(ARCHIVE_DIR).join("restore");
    std::fs::create_dir_all(left.join(&id)).unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    assert_eq!(
        (state(&s, &id), state(&s, &cloud)),
        ("local".into(), "cloud".into())
    );
    assert_eq!(mem.objects.lock_ok().len(), 1);
    idn_common::testing::wait_for("the old rest", Duration::from_secs(20), || {
        !left.join(&id).exists()
    });
    assert!(left.join(&cloud).exists(), "a young one is kept");
    s.archive_restore(Some(&cloud), None, None).unwrap();
    until_state(&s, &cloud, "local");
    assert_eq!(mem.fetched.load(Ordering::Relaxed), 1000, "nothing twice");
}

/// The code item `id` is left out of an asked archive with; `None`: it is queued (and taken
/// out again).
fn left_with(s: &LibraryServer, id: &str) -> Option<String> {
    let v = s.archive(Some(id), None).unwrap();
    s.archive_stop();
    v["skipped"][0]["code"].as_str().map(str::to_owned)
}

/// An item a program holds stays here until the last hold is released, said with the item; one
/// whose file isn't here, or about to be another, gives no hold.
#[test]
fn a_held_item_stays_until_the_last_hold_is_released() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, bytes) = library("lib-hold", &mem, 3000, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    let droppable = || s.archive_status()["totals"]["droppable_bytes"].clone();
    assert_eq!(droppable(), 3000);
    let one = s.hold(&id, "the wall").unwrap();
    let two = s.hold(&id, "the stage").unwrap();
    assert_eq!(std::fs::read(one.path()).unwrap(), bytes);
    assert_eq!(droppable(), 0);
    assert_eq!(s.item(&id).unwrap().held_by.len(), 2);
    drop(one);
    assert_eq!(left_with(&s, &id).as_deref(), Some("in_use"));
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::InUse
    );
    let held = s.item(&id).unwrap().held_by;
    assert_eq!(held[0].why, "the stage");
    drop(two);
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(state(&s, &id), "cloud");
    assert_eq!(s.hold(&id, "").unwrap_err().code, Code::Cloud);
    assert_eq!(
        s.hold("0011223344556677", "").unwrap_err().code,
        Code::NoSuchItem
    );
    let coming = add(&base, &s, "coming.mp4", 2000, None);
    let offer = json!({"id": coming, "size": 10});
    assert!(matches!(
        s.request(&peer(), kinds::REPLACE, offer.to_string().as_bytes()),
        Some(Reply::Ok(_))
    ));
    assert_eq!(s.hold(&coming, "").unwrap_err().code, Code::Busy);
}

/// A hold given while the item is being sent wins: its file stays, in both places then.
#[test]
fn a_hold_given_during_an_upload_keeps_the_file() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-hold-wins", &mem, 3000, LONG_AGO);
    let given = Arc::new(Mutex::new(None));
    let (lib, of, to) = (s.clone(), id.clone(), given.clone());
    *mem.after_put.lock_ok() = Some(Box::new(move || {
        *to.lock_ok() = Some(lib.hold(&of, "played").unwrap());
    }));
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::InUse
    );
    assert_eq!(state(&s, &id), "both");
    let hold = given.lock_ok().take().unwrap();
    assert!(hold.path().is_file());
}

/// Asked by request: a hold is whoever's asked for it, released by them or an administrator,
/// and a program's end as it goes.
#[test]
fn holds_by_request_end_with_their_program() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-hold-request", &mem, 3000, LONG_AGO);
    let site = |kind: &str, v: Value| -> Value {
        match s.request(&peer(), kind, v.to_string().as_bytes()) {
            Some(Reply::Ok(b)) => serde_json::from_slice(&b).unwrap(),
            r => panic!("{r:?}"),
        }
    };
    let here = |v: Value| s.local_of(7, &v).unwrap();
    let there = site(kinds::HOLD, json!({"id": id, "why": "booth"}));
    assert_eq!(
        there["path"],
        json!(s.path_of(&id).unwrap().display().to_string())
    );
    let own = here(json!({"op": "hold", "id": id, "why": "panel"}));
    let who: Vec<String> = s
        .item(&id)
        .unwrap()
        .held_by
        .into_iter()
        .map(|h| h.machine)
        .collect();
    assert_eq!(who.len(), 2);
    assert!(who.contains(&"BOOTH".to_owned()) && who.contains(&String::new()));
    let release = json!({"hold": own["hold"]});
    assert_eq!(site(kinds::RELEASE, release)["released"], false);
    s.program_gone(7);
    assert_eq!(s.item(&id).unwrap().held_by.len(), 1);
    assert_eq!(left_with(&s, &id).as_deref(), Some("in_use"));
    let release = json!({"hold": there["hold"]});
    assert_eq!(site(kinds::RELEASE, release)["released"], true);
    assert_eq!(left_with(&s, &id), None);
}

/// Read through the library a moment ago, by a fetch or a link: left, a copy of it sent all the
/// same.
#[test]
fn an_item_read_lately_is_left() {
    let mem = Arc::new(Mem::default());
    let (base, s, id, _) = library("lib-read-lately", &mem, 3000, LONG_AGO);
    let other = add(&base, &s, "other.mp4", 2000, LONG_AGO);
    let set = ArchiveSettings {
        drop_idle: Duration::from_secs(60),
        ..settings()
    };
    s.set_archive_bucket(set, mem.clone()).unwrap();
    s.file_for(&peer(), &format!("{}{id}", crate::FILE_PREFIX), None)
        .unwrap()
        .unwrap();
    let asked = json!({"op": "file", "id": other});
    s.local(&asked).unwrap();
    for i in [&id, &other] {
        assert_eq!(left_with(&s, i).as_deref(), Some("in_use"));
    }
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        code_of(s.archive_one(&id, &AtomicBool::new(false))),
        Code::InUse
    );
    assert!(s.path_of(&id).unwrap().is_file());
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    s.archive_one(&id, &AtomicBool::new(false)).unwrap();
}

/// The jobs waiting to go up, by their items.
fn waiting_up(s: &LibraryServer) -> Vec<(String, What)> {
    let j = s.archive.jobs.lock_ok();
    j.up.queue.iter().map(|q| (q.id.clone(), q.what)).collect()
}

/// A copy of each item that came in or changed long enough ago, whatever its size, pinned or
/// marked too; not one that just came, one of another kind, one with a copy, or one whose job
/// was given up a moment ago. A recording only when its kind is named.
#[test]
fn the_rule_copies_what_came_in_a_while_ago() {
    let mem = Arc::new(Mem::default());
    let (base, s, small, _) = library("lib-rule-copy", &mem, 100, LONG_AGO);
    let pinned = add(&base, &s, "pinned.mp4", 3000, LONG_AGO);
    let new = add(&base, &s, "new.mp4", 3000, None);
    let has = add(&base, &s, "has.mp4", 3000, LONG_AGO);
    let other = add(&base, &s, "notes.txt", 3000, LONG_AGO);
    let given_up = add(&base, &s, "given-up.mp4", 3000, LONG_AGO);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    crate::recording::age(&dir, Duration::from_secs(400 * 86_400));
    s.rescan();
    let rec = s.id_of("Recordings/Sunday").unwrap();
    {
        let mut ix = s.index.lock_ok();
        for i in [&small, &pinned, &has, &other, &given_up, &rec] {
            ix.items.get_mut(i.as_str()).unwrap().added = 1_500_000_000;
        }
    }
    s.pin(&pinned, true).unwrap();
    s.copy_one(&has, &AtomicBool::new(false)).unwrap();
    s.archive_hold_uploads(true).unwrap();
    s.archive_copy(Some(&given_up), None).unwrap();
    s.archive_cancel(Some(&given_up), None).unwrap();
    let left = || s.archive.jobs.lock_ok().left_alone(settings().rule_every);
    let mut set = ArchiveSettings {
        copy_after_min: 10,
        copy_kinds: vec!["video".into()],
        ..settings()
    };
    s.copy_by_rule(&set, &left());
    let due = |ids: &[&String]| {
        let mut ids: Vec<_> = ids.iter().map(|i| ((*i).clone(), What::Copy)).collect();
        ids.sort_by(|a, b| a.0.cmp(&b.0));
        ids
    };
    let queued = || {
        let mut q = waiting_up(&s);
        q.sort_by(|a, b| a.0.cmp(&b.0));
        q
    };
    assert_eq!(queued(), due(&[&small, &pinned]));
    let _ = (&new, &other);
    set.copy_kinds = vec!["recording".into()];
    s.copy_by_rule(&set, &left());
    assert_eq!(queued(), due(&[&small, &pinned, &rec]));
    set.copy_after_min = 0;
    s.archive_stop();
    s.copy_by_rule(&set, &HashSet::new());
    assert!(waiting_up(&s).is_empty());
}

/// By default a recording is not copied by itself, everything else is; a kind there isn't is
/// refused by name.
#[test]
fn the_kinds_copied_by_themselves() {
    let set = ArchiveSettings {
        location: "loc-archive".into(),
        ..Default::default()
    };
    assert!(set.copy_kinds.iter().any(|k| k == "video"));
    assert!(!set.copy_kinds.iter().any(|k| k == "recording"));
    set.check().unwrap();
    let odd = ArchiveSettings {
        copy_kinds: vec!["recording".into(), "vidoe".into()],
        ..set
    };
    assert!(odd.check().unwrap_err().contains("vidoe"));
}

/// The disk short of room: items in both places go, the longest unread first and no more than
/// it takes, with nothing sent; never one pinned, held, marked, small, only here, or whose copy
/// was checked by its size alone.
#[test]
fn room_is_made_of_the_longest_unread() {
    let mem = Arc::new(Mem::default());
    let (base, s, local, _) = library("lib-rule-room", &mem, 5000, LONG_AGO);
    let go = AtomicBool::new(false);
    let mut all = Vec::new();
    for (i, name) in ["pinned", "held", "marked", "by-size", "a", "b", "c"]
        .into_iter()
        .enumerate()
    {
        let id = add(&base, &s, &format!("{name}.mp4"), 2000, LONG_AGO);
        mem.size_only.store(name == "by-size", Ordering::Relaxed);
        s.copy_one(&id, &go).unwrap();
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        e.added = 1_500_000_000;
        e.used = 1_600_000_000 + i as u64;
        all.push(id);
    }
    mem.size_only.store(false, Ordering::Relaxed);
    let tiny = add(&base, &s, "tiny.mp4", 10, LONG_AGO);
    s.copy_one(&tiny, &go).unwrap();
    s.pin(&all[0], true).unwrap();
    let _hold = s.hold(&all[1], "").unwrap();
    s.marks("show", "add", std::slice::from_ref(&all[2]))
        .unwrap();
    let puts = mem.puts.load(Ordering::Relaxed);
    let set = ArchiveSettings {
        free_min_gb: 1,
        min_bytes: 1000,
        ..settings()
    };
    s.make_room(&set, 1 << 30, &HashSet::new());
    assert!(waiting_up(&s).is_empty());
    s.make_room(&set, (1 << 30) - 2500, &HashSet::new());
    until_state(&s, &all[4], "cloud");
    until_state(&s, &all[5], "cloud");
    std::thread::sleep(Duration::from_millis(700));
    for i in [0, 1, 2, 3, 6] {
        assert_eq!(state(&s, &all[i]), "both", "{i}");
    }
    assert_eq!(state(&s, &local), "local");
    // Far too little: all that may go does.
    s.make_room(&set, 0, &HashSet::new());
    until_state(&s, &all[6], "cloud");
    assert_eq!(state(&s, &all[0]), "both");
    assert_eq!(mem.puts.load(Ordering::Relaxed), puts);
}

/// The rules ask the disk only about the items that may be due: for the days those old and big
/// enough, for room the longest unread, until there is enough.
#[test]
fn the_rules_ask_the_disk_about_few_items() {
    use super::jobs::ASKED;
    let mem = Arc::new(Mem::default());
    let (base, s, new, _) = library("lib-rule-asks", &mem, 2000, None);
    let go = AtomicBool::new(false);
    let old: Vec<String> = ["a", "b", "c"]
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let id = add(&base, &s, &format!("{name}.mp4"), 2000, LONG_AGO);
            s.copy_one(&id, &go).unwrap();
            let mut ix = s.index.lock_ok();
            let e = ix.items.get_mut(&id).unwrap();
            (e.added, e.used) = (1_500_000_000, 1_600_000_000 + i as u64);
            id
        })
        .collect();
    let tiny = add(&base, &s, "tiny.mp4", 10, LONG_AGO);
    s.index.lock_ok().items.get_mut(&tiny).unwrap().added = 1_500_000_000;
    s.pin(&old[2], true).unwrap();
    let set = ArchiveSettings {
        after_days: 30,
        free_min_gb: 1,
        min_bytes: 1000,
        ..settings()
    };
    ASKED.set(0);
    s.make_room(&set, (1 << 30) - 1500, &HashSet::new());
    assert_eq!(ASKED.get(), 1);
    until_state(&s, &old[0], "cloud");

    let set = ArchiveSettings {
        free_min_gb: 0,
        ..set
    };
    s.set_archive_bucket(set, mem.clone()).unwrap();
    ASKED.set(0);
    assert_eq!(s.archive_rule_now().unwrap(), vec![old[1].clone()]);
    assert_eq!(ASKED.get(), 1);
    assert_eq!(state(&s, &new), "local");
}

/// Unread for the rule's days, an item in both places is archived with no upload.
#[test]
fn the_rule_of_days_sends_nothing_twice() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-rule-days-both", &mem, 2 << 20, LONG_AGO);
    s.copy_one(&id, &AtomicBool::new(false)).unwrap();
    s.index.lock_ok().items.get_mut(&id).unwrap().added = 1_500_000_000;
    let set = ArchiveSettings {
        after_days: 30,
        ..settings()
    };
    s.set_archive_bucket(set, mem.clone()).unwrap();
    assert_eq!(s.archive_rule_now().unwrap(), vec![id.clone()]);
    until_state(&s, &id, "cloud");
    assert_eq!(mem.puts.load(Ordering::Relaxed), 1);
}

/// A hold is a use of its item, when it is given and for as long as it lasts: one held till a
/// moment ago isn't unread for the rule's days, however long ago it was fetched.
#[test]
fn a_held_item_counts_as_used() {
    let mem = Arc::new(Mem::default());
    let (_base, s, id, _) = library("lib-hold-used", &mem, 2 << 20, LONG_AGO);
    let used = |at: Option<u64>| {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        e.used = at.unwrap_or(e.used);
        e.used
    };
    s.index.lock_ok().items.get_mut(&id).unwrap().added = 1_500_000_000;
    let long_ago = 1_600_000_000;
    let lately = || used(None) + 60 > idn_common::epoch::secs();
    used(Some(long_ago));
    let hold = s.hold(&id, "the wall").unwrap();
    assert!(lately());
    // Held since long ago: used still, at the next look (this one, or the archive's own).
    used(Some(long_ago));
    s.archive.jobs.lock_ok().looked_at = None;
    s.look_at_rules(&settings());
    idn_common::testing::wait_for("its use", Duration::from_secs(20), lately);
    drop(hold);
    let day = 86_400;
    let set = ArchiveSettings {
        after_days: 30,
        ..settings()
    };
    s.set_archive_bucket(set, mem.clone()).unwrap();
    assert!(s.archive_rule_now().unwrap().is_empty());
    // Held yesterday; then not for longer than the days.
    let now = idn_common::epoch::secs();
    used(Some(now - day));
    assert!(s.archive_rule_now().unwrap().is_empty());
    used(Some(now - 31 * day));
    s.archive_rule_now().unwrap();
    until_state(&s, &id, "cloud");
}

/// The files an index in its readable form says are in the bucket alone: an item's own and a
/// recording's sound, each as it was in the folder; none of an item in both places.
#[test]
fn the_files_in_the_bucket_alone_are_known_from_the_index() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (base, s, clip, _) = library("lib-in-bucket", &mem, 3000, LONG_AGO);
    let both = add(&base, &s, "both.mp4", 2000, LONG_AGO);
    let dir = crate::recording::fake(s.dir(), "Easter", 4800);
    s.rescan();
    let rec = s.id_of("Recordings/Easter").unwrap();
    let there = || index::files_in_bucket(&index::readable_index(s.dir()).unwrap());
    let mut want: Vec<_> = ["01 Vox.wav", "02 Keys part 2.wav", "02 Keys.wav"]
        .into_iter()
        .map(|f| {
            let m = std::fs::metadata(dir.join(f)).unwrap();
            let path = format!("Recordings/Easter/{f}");
            (path, m.len(), index::mtime_of(&m))
        })
        .collect();
    want.push(("Sunday/clip.mp4".into(), 3000, 1_600_000_000));
    s.copy_one(&both, &go).unwrap();
    assert!(there().is_empty());
    s.archive_one(&clip, &go).unwrap();
    s.archive_one(&rec, &go).unwrap();
    let mut told = there();
    told.sort();
    assert_eq!(told, want);
    assert!(index::files_in_bucket("not an index").is_empty());
}

/// The small files of recording `id` that the index says are in the bucket.
fn small_of(s: &LibraryServer, id: &str) -> Vec<index::ArchivedFile> {
    let ix = s.index.lock_ok();
    let e = ix.get(id).unwrap();
    let a = e.archived.as_ref().or(e.copy.as_ref()).unwrap();
    a.small.clone()
}

/// Waits until the bucket and the index have small file `file` of recording `id` as `bytes`
/// (`None`: not at all).
fn until_small(s: &LibraryServer, mem: &Mem, id: &str, key: &str, file: &str, bytes: Option<&str>) {
    let object = format!("{key}/{file}");
    let sha = bytes.map(|b| idn_common::hex::hex(&<sha2::Sha256 as sha2::Digest>::digest(b)));
    idn_common::testing::wait_for(
        "the small file in the bucket",
        Duration::from_secs(60),
        || {
            let there = mem.objects.lock_ok().get(&object).cloned();
            let listed = small_of(s, id).into_iter().find(|f| f.file == file);
            there.as_deref() == bytes.map(str::as_bytes) && listed.map(|f| f.sha256) == sha
        },
    );
}

/// What is changed in a recording whose sound is in the bucket is sent there again by itself, its
/// sound not: once it has stayed as it is for a while, also when it was changed while the library
/// was closed. With its folder gone it comes back as it was last.
#[test]
fn a_recordings_changed_small_files_are_sent_again() {
    const EDIT: &str = "edit.Main.json";
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, _, _) = library("lib-small-again", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.copy_one(&id, &go).unwrap();
    let key = copy_key(&s, &id);
    let puts = || mem.puts.load(Ordering::Relaxed);
    let before = puts();
    let markers = dir.join(crate::recording::MARKERS);
    let look = |s: &LibraryServer| {
        let left = s.archive.jobs.lock_ok().left_alone(settings().rule_every);
        s.queue_changed_small(&settings(), &left);
    };

    // Nothing has changed; then a change made just now.
    s.archive_hold_uploads(true).unwrap();
    look(&s);
    assert!(waiting_up(&s).is_empty());
    let first = r#"{"rate": 48000, "next_id": 1, "markers": []}"#;
    std::fs::write(&markers, first).unwrap();
    look(&s);
    assert!(waiting_up(&s).is_empty());

    // Left alone since, and an edit list made: one job, once.
    set_time(&markers, 1_700_000_000);
    crate::recording::put(&dir, EDIT, b"{}").unwrap();
    set_time(&dir.join(EDIT), 1_700_000_000);
    look(&s);
    look(&s);
    assert_eq!(waiting_up(&s), [(id.clone(), What::Small)]);
    s.archive_hold_uploads(false).unwrap();
    until_small(&s, &mem, &id, &key, crate::recording::MARKERS, Some(first));
    until_small(&s, &mem, &id, &key, EDIT, Some("{}"));
    assert_eq!(puts(), before + 2, "no sound sent");
    let last = small_of(&s, &id).pop().unwrap();
    assert_eq!(last.file, crate::recording::SESSION);
    assert_eq!(state(&s, &id), "both");

    // An edit list deleted: its copy too. (The job before is over first.)
    idn_common::testing::wait_for("the job over", Duration::from_secs(60), || {
        s.archive.jobs.lock_ok().up.running.is_none()
    });
    crate::recording::take_out(&dir, EDIT).unwrap();
    look(&s);
    until_small(&s, &mem, &id, &key, EDIT, None);

    // Changed while the library is closed.
    let at = s.dir().to_owned();
    s.close().unwrap();
    let second = r#"{"rate": 48000, "next_id": 2, "markers": []}"#;
    std::fs::write(&markers, second).unwrap();
    set_time(&markers, 1_700_000_100);
    let s = LibraryServer::open(&at, "Lib").unwrap();
    s.set_archive_bucket(settings(), mem.clone()).unwrap();
    until_small(&s, &mem, &id, &key, crate::recording::MARKERS, Some(second));
    assert_eq!(puts(), before + 3);

    std::fs::remove_dir_all(&dir).unwrap();
    s.rescan();
    assert_eq!(state(&s, &id), "cloud");
    s.restore_from_cloud(&id, Some(true), &go).unwrap();
    assert_eq!(std::fs::read_to_string(&markers).unwrap(), second);
    assert!(!dir.join(EDIT).exists());
    assert!(dir.join("01 Vox.wav").exists());
}

/// A changed small file the bucket refuses leaves the copy sent before. Nothing is sent over an
/// object that may be another library's.
#[test]
fn a_refused_small_file_leaves_the_one_before() {
    let mem = Arc::new(Mem::default());
    let go = AtomicBool::new(false);
    let (_base, s, _, _) = library("lib-small-refused", &mem, 3000, None);
    let dir = crate::recording::fake(s.dir(), "Sunday", 4800);
    s.rescan();
    let id = s.id_of("Recordings/Sunday").unwrap();
    s.archive_one(&id, &go).unwrap();
    let object = format!("{}/{}", key_of(&s, &id), crate::recording::MARKERS);
    let (old, was) = (mem.objects.lock_ok()[&object].clone(), small_of(&s, &id));
    let markers = dir.join(crate::recording::MARKERS);
    std::fs::write(&markers, "{}").unwrap();

    *mem.refuse_puts.lock_ok() = Some(crate::recording::MARKERS.to_owned());
    assert!(matches!(s.send_small(&id, &go), Err(JobError::Fail(_))));
    assert_eq!(mem.objects.lock_ok()[&object], old);
    assert_eq!(small_of(&s, &id), was);
    *mem.refuse_puts.lock_ok() = None;

    let from_copy = |yes: bool| {
        let mut ix = s.index.lock_ok();
        let e = ix.items.get_mut(&id).unwrap();
        e.archived.as_mut().unwrap().from_copy = yes;
    };
    from_copy(true);
    s.send_small(&id, &go).unwrap();
    assert_eq!(mem.objects.lock_ok()[&object], old);
    from_copy(false);
    s.send_small(&id, &go).unwrap();
    assert_eq!(mem.objects.lock_ok()[&object], b"{}");
    assert_eq!(state(&s, &id), "cloud");
}
