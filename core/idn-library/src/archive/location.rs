//! The archive's bucket in a storage location ([`idn_storage`]): a folder, an S3-compatible
//! store, a share, a Google Drive, whatever kind it is, the files plain files under their
//! keys. The location is opened when it is first needed and again once it was changed; how it
//! does goes to its health, which every feature that uses it shares, and so is its speed
//! limit ([`Pace`]).

use super::Bucket;
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Entry, Place, PutAs, Trouble, reworded, told, trouble};
use idn_storage::speed::Busy;
use idn_storage::{Opened, Storage};
use serde_json::{Value, json};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

/// How long a call waits for another that is opening the location (a kind reached through
/// rclone may take a while to start): after that it says so.
const OPEN_WAIT: Duration = Duration::from_secs(5);
/// How often a wait looks whether it was stopped.
const STEP: Duration = Duration::from_millis(200);

/// A folder of a storage location as the archive's bucket.
pub(crate) struct LocationBucket {
    storage: Arc<Storage>,
    id: String,
    folder: String,
    /// What the archive is called among the location's users.
    feature: String,
    /// Which one of that name (another library's, or this one's before it was set anew).
    which: String,
    now: Mutex<Option<Arc<Now>>>,
    /// Held by the one that opens the location.
    opening: Mutex<()>,
    /// Stopped for good: nothing is opened again.
    halted: Arc<AtomicBool>,
}

/// The location as opened, and whether it was asked for since then and since its last
/// failure.
struct Now {
    opened: Opened,
    reached: AtomicBool,
}

impl LocationBucket {
    /// The folder `folder` of the location `id`, used by `feature` from now on. Nothing is
    /// opened yet.
    pub(crate) fn new(
        storage: Arc<Storage>,
        id: &str,
        folder: &str,
        feature: String,
    ) -> LocationBucket {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        LocationBucket {
            storage,
            id: id.to_owned(),
            folder: folder.to_owned(),
            feature,
            which: NEXT.fetch_add(1, Ordering::Relaxed).to_string(),
            now: Mutex::new(None),
            opening: Mutex::new(()),
            halted: Arc::default(),
        }
    }

    /// The location said to be in use by the archive.
    pub(crate) fn used(&self) {
        self.storage
            .set_use_of(&self.feature, &self.which, Some(&self.id));
    }

    /// Whether the machine has the location: one of a site's comes once the Site Manager has
    /// heard that it is used here.
    fn is_here(&self) -> bool {
        self.storage.locations().listed(&self.id).is_some()
    }

    /// The one opened already, unless the location was changed since.
    fn kept(&self) -> Option<Arc<Now>> {
        let now = self.now.lock_ok();
        now.as_ref().filter(|n| !n.opened.stale()).cloned()
    }

    /// The location, opened as it is set now.
    fn place(&self) -> io::Result<Arc<Now>> {
        if self.halted.load(Ordering::SeqCst) {
            return Err(told(
                Trouble::NotReached,
                "the library's archive was stopped",
            ));
        }
        if let Some(n) = self.kept() {
            return Ok(n);
        }
        let began = Instant::now();
        let _turn = loop {
            match self.opening.try_lock() {
                Ok(t) => break t,
                Err(TryLockError::Poisoned(p)) => break p.into_inner(),
                Err(TryLockError::WouldBlock) if began.elapsed() < OPEN_WAIT => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(told(Trouble::NotReached, "the location is being opened"));
                }
            }
        };
        // (Opened by the one waited for.)
        if let Some(n) = self.kept() {
            return Ok(n);
        }
        // (The one before lets go first: its rclone isn't kept for nothing.)
        *self.now.lock_ok() = None;
        if !self.is_here() {
            return Err(told(
                Trouble::NotReached,
                format!(
                    "the storage location {} isn't on this machine yet: waited for",
                    self.id
                ),
            ));
        }
        let opened = self
            .storage
            .open(&self.id, &self.folder, self.halted.clone())?;
        let n = Arc::new(Now {
            opened,
            reached: AtomicBool::new(false),
        });
        *self.now.lock_ok() = Some(n.clone());
        Ok(n)
    }

    /// `call` made of the location, how it went told to its health. A failure `own` says is
    /// no fault of the location's isn't told. The error says what it was, without the
    /// sign-in.
    fn with<T>(
        &self,
        own: impl Fn(&io::Error) -> bool,
        call: impl FnOnce(&Now) -> io::Result<T>,
    ) -> io::Result<T> {
        let now = self.place().inspect_err(|e| self.failed(e))?;
        match call(&now) {
            Ok(v) => {
                self.storage.report_ok(&self.id);
                Ok(v)
            }
            Err(e) => {
                now.reached.store(false, Ordering::SeqCst);
                if !own(&e) {
                    self.failed(&e);
                }
                let text = now.opened.location().remote.hide(&e.to_string());
                Err(reworded(e, text))
            }
        }
    }

    /// [`LocationBucket::with`], where a path that is none is no fault of the location's.
    fn ask<T>(&self, call: impl FnOnce(&Now) -> io::Result<T>) -> io::Result<T> {
        self.with(|e| trouble(e) == Trouble::BadPath, call)
    }

    fn failed(&self, e: &io::Error) {
        // (Ended by the archive's own stop, not by the location.)
        if !self.halted.load(Ordering::SeqCst) {
            self.storage.report_failed(&self.id, e);
        }
    }
}

impl Place for LocationBucket {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.ask(|n| n.opened.reach(folder))
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.ask(|n| n.opened.files(dir, each))
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.ask(|n| n.opened.folders(dir))
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.ask(|n| n.opened.size(path))
    }

    /// (The caller keeps to the limit: [`Pace`].)
    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.ask(|n| n.opened.put(path, from, with, moved))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.ask(|n| n.opened.rename(from, to))
    }

    /// (A store with an object lock refuses a removal and works all the same.)
    fn remove(&self, path: &str) -> io::Result<()> {
        self.with(
            |e| matches!(trouble(e), Trouble::BadPath | Trouble::Refused),
            |n| n.opened.remove(path),
        )
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        self.ask(|n| n.opened.remove_all(dir))
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.ask(|n| n.opened.read(path, sink))
    }

    fn keeps_times(&self) -> bool {
        self.kept().is_some_and(|n| n.opened.keeps_times())
    }

    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        self.ask(|n| n.opened.read_range(path, start, len))
    }

    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.ask(|n| n.opened.fetch(path, to, moved))
    }
}

impl Bucket for LocationBucket {
    /// The location opened (its rclone started, for a kind that needs one) and asked for,
    /// the first time and after a failure.
    fn start(&self) -> io::Result<()> {
        if self
            .kept()
            .is_some_and(|n| n.reached.load(Ordering::SeqCst))
        {
            return Ok(());
        }
        self.ask(|n| {
            n.opened.reach("")?;
            n.reached.store(true, Ordering::SeqCst);
            Ok(())
        })
    }

    fn halt(&self) {
        self.halted.store(true, Ordering::SeqCst);
        self.storage.set_use_of(&self.feature, &self.which, None);
        let now = self.now.lock_ok().take();
        drop(now);
    }

    /// The state of the location's health (`ok`, `failing`, …); `not_here`: the machine
    /// doesn't have the location yet.
    fn state(&self) -> Value {
        if !self.is_here() {
            return json!("not_here");
        }
        json!(self.storage.health(&self.id).state.as_str())
    }

    fn owe(&self, up: bool, bytes: u64) -> Duration {
        let Some(n) = self.kept() else {
            return Duration::ZERO;
        };
        if up {
            n.opened.limiter().owe(bytes)
        } else {
            n.opened.limiter_down().owe(bytes)
        }
    }

    fn busy(&self, up: bool) -> Option<Busy> {
        let n = self.kept()?;
        if up {
            n.opened.sending()
        } else {
            n.opened.fetching()
        }
    }
}

/// A job's file on its way to or from the bucket, kept within its location's limit (which
/// every use of the location on this machine shares) and waiting while transfers are paused.
pub(crate) struct Pace<'a> {
    bucket: &'a dyn Bucket,
    up: bool,
    /// The bytes accounted for.
    done: u64,
    _busy: Option<Busy>,
}

impl<'a> Pace<'a> {
    /// A file being sent.
    pub(crate) fn sending(bucket: &'a dyn Bucket) -> Pace<'a> {
        Pace {
            bucket,
            up: true,
            done: 0,
            _busy: bucket.busy(true),
        }
    }

    /// A file being fetched to `to`: what an earlier try left of it (`NAME.part`) isn't
    /// fetched again.
    pub(crate) fn fetching(bucket: &'a dyn Bucket, to: &Path) -> Pace<'a> {
        let mut part = to.as_os_str().to_owned();
        part.push(".part");
        Pace {
            bucket,
            up: false,
            done: std::fs::metadata(Path::new(&part)).map_or(0, |m| m.len()),
            _busy: bucket.busy(false),
        }
    }

    /// `done` bytes of it moved: what the limit asks for waited, unless `go_on` says no
    /// (asked meanwhile too). Whether it goes on.
    pub(crate) fn keep(&mut self, done: u64, go_on: &dyn Fn() -> bool) -> bool {
        let mut wait = self.bucket.owe(self.up, done.saturating_sub(self.done));
        self.done = done;
        while go_on() {
            if wait.is_zero() {
                return true;
            }
            let step = wait.min(STEP);
            std::thread::sleep(step);
            wait -= step;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_storage::{Location, SITE_MANAGER, Scope, State};

    /// The folder `at` of this machine as the location `loc-archive` of `storage`.
    fn listed(storage: &Storage, at: &Path, mount: Option<&Path>) {
        let l = Location {
            id: "loc-archive".into(),
            name: "Archive".into(),
            remote: idn_rclone::Remote::Folder {
                path: at.display().to_string(),
                mount: mount.map(|m| m.display().to_string()),
                create: false,
            },
            scope: Scope::Machine(SITE_MANAGER.into()),
            limit: String::new(),
        };
        storage.locations().put(l).unwrap();
    }

    fn bucket(storage: &Arc<Storage>) -> LocationBucket {
        LocationBucket::new(
            storage.clone(),
            "loc-archive",
            "idn-library",
            "media library archive".into(),
        )
    }

    /// Files lie plain in the location's folder; stopped, every call fails and the location
    /// is no longer in use.
    #[test]
    fn files_lie_plain_in_the_location_until_it_is_stopped() {
        let base = idn_common::testing::TempDir::new("lib-archive-location");
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let storage = Storage::at(&base.join("state"));
        listed(&storage, &dest, None);
        let b = bucket(&storage);
        b.used();
        b.start().unwrap();
        assert_eq!(b.state(), "ok");
        let src = base.join("clip.bin");
        std::fs::write(&src, b"0123456789").unwrap();
        let clip = "Lib/Sunday/clip.bin";
        b.put(clip, &src, PutAs::default(), &mut |_, _| true)
            .unwrap();
        assert_eq!(
            std::fs::read(dest.join("idn-library").join(clip)).unwrap(),
            b"0123456789"
        );
        assert_eq!(b.size(clip).unwrap(), Some(10));
        assert_eq!(
            b.read_range(clip, 2, 3).unwrap(),
            Some((b"234".to_vec(), 10))
        );
        let to = base.join("back.bin");
        assert!(b.fetch(clip, &to, &mut |_, _| true).unwrap());
        assert_eq!(std::fs::read(&to).unwrap(), b"0123456789");
        b.remove(clip).unwrap();
        assert_eq!(b.size(clip).unwrap(), None);
        assert!(!dest.join("idn-library/Lib").exists());
        assert_eq!(storage.used_by("loc-archive"), ["media library archive"]);
        b.halt();
        assert!(storage.used_by("loc-archive").is_empty());
        let e = b.size(clip).unwrap_err();
        assert!(super::super::unreachable(&e), "{e}");
        assert!(b.start().is_err());
        // (Stopped by the library: no outage of the location.)
        assert_eq!(storage.health("loc-archive").state, State::Ok);
    }

    /// Two archives called alike (two libraries, or one set anew) each have their own use of
    /// the location: the end of one leaves the other's.
    #[test]
    fn one_archive_stopped_leaves_the_others_use() {
        let base = idn_common::testing::TempDir::new("lib-archive-location-alike");
        let storage = Storage::at(&base.join("state"));
        let (a, b) = (bucket(&storage), bucket(&storage));
        a.used();
        b.used();
        a.halt();
        assert_eq!(storage.used_by("loc-archive"), ["media library archive"]);
        b.halt();
        assert!(storage.used_by("loc-archive").is_empty());
    }

    /// A location that isn't set up, whose folder isn't there or whose share isn't mounted
    /// is waited for, nothing made under it; put right, it is followed with no restart.
    #[test]
    fn a_location_put_right_is_followed() {
        let base = idn_common::testing::TempDir::new("lib-archive-location-changed");
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let storage = Storage::at(&base.join("state"));
        let b = bucket(&storage);
        let waited_for = |state: State| {
            for e in [b.start().unwrap_err(), b.size("a/b").unwrap_err()] {
                assert!(super::super::unreachable(&e), "{e}");
            }
            assert_eq!(storage.health("loc-archive").state, state);
        };
        waited_for(State::NeverUsed);
        assert_eq!(b.state(), "not_here");
        let e = b.start().unwrap_err();
        assert!(e.to_string().contains("isn't on this machine yet"), "{e}");
        listed(&storage, &base.join("gone"), None);
        assert_eq!(b.state(), "never_used");
        waited_for(State::NotThere);
        assert!(!base.join("gone").exists(), "nothing made");
        let share = base.join("share");
        std::fs::create_dir_all(share.join("idn")).unwrap();
        listed(&storage, &share.join("idn"), Some(&share));
        waited_for(State::NotMounted);
        // (A path that is none is no location that doesn't answer either.)
        let e = b.size("a/../b").unwrap_err();
        assert!(!super::super::unreachable(&e), "{e}");
        listed(&storage, &dest, None);
        b.start().unwrap();
        assert_eq!(b.size("a/b").unwrap(), None);
        assert_eq!(storage.health("loc-archive").state, State::Ok);
    }

    /// Which troubles are waited for, and which are a refusal.
    #[test]
    fn a_refusal_is_told_from_no_answer() {
        for (trouble, waited_for) in [
            (Trouble::NotMounted, true),
            (Trouble::NotReached, true),
            (Trouble::NotThere, true),
            (Trouble::Other, true),
            (Trouble::Refused, false),
            (Trouble::BadPath, false),
            (Trouble::Stopped, false),
        ] {
            let e = told(trouble, "folder /srv/x: why");
            assert_eq!(super::super::unreachable(&e), waited_for, "{trouble:?}");
            assert_eq!(e.to_string(), "folder /srv/x: why");
        }
    }

    /// A file on its way keeps to what its bucket asks for, what an earlier try fetched left
    /// out, and stops when told to while it waits.
    #[test]
    fn a_file_on_its_way_keeps_to_the_limit() {
        let base = idn_common::testing::TempDir::new("lib-archive-pace");
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let storage = Storage::at(&base.join("state"));
        listed(&storage, &dest, None);
        let l = storage.locations().get("loc-archive").unwrap();
        storage
            .locations()
            .put(Location {
                limit: "100K".into(),
                ..l
            })
            .unwrap();
        let b = bucket(&storage);
        b.start().unwrap();
        // 50 KiB at 100 KiB a second.
        let began = Instant::now();
        assert!(Pace::sending(&b).keep(50 << 10, &|| true));
        assert!(began.elapsed() >= Duration::from_millis(200));
        // Gone on from 10 MiB fetched before: only what is new counts.
        let to = base.join("back.bin");
        let part = std::fs::File::create(base.join("back.bin.part")).unwrap();
        part.set_len(10 << 20).unwrap();
        let began = Instant::now();
        assert!(Pace::fetching(&b, &to).keep(10 << 20, &|| true));
        assert!(began.elapsed() < Duration::from_secs(20));
        // Told to stop: a wait of minutes ends at once.
        let began = Instant::now();
        assert!(!Pace::sending(&b).keep(100 << 20, &|| began.elapsed() < STEP));
        assert!(began.elapsed() < Duration::from_secs(20));
    }
}
