//! The archive's bucket in a storage location ([`idn_storage`]): a folder, an S3-compatible
//! store, a share, a Google Drive, whatever kind it is, the files plain files under their
//! keys. The location is opened when it is first needed and again once it was changed; how it
//! does goes to its health, which every feature that uses it shares, and so is its speed
//! limit ([`Pace`]).

use super::Bucket;
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Entry, Place, PutAs, Trouble, reworded, sign_in_refused, told, trouble};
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
    pub(crate) fn is_here(&self) -> bool {
        self.storage.locations().listed(&self.id).is_some()
    }

    /// A removal owed there failed with `e` ([`Storage::removal_failed`]).
    pub(crate) fn removal_failed(&self, e: &io::Error) {
        self.storage.removal_failed(&self.feature, &self.id, e);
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
        self.with_as(own, true, call)
    }

    /// [`LocationBucket::with`]; `asks`: whether a refusal that doesn't say why is asked
    /// about ([`why_refused`]). A removal isn't: the place has asked for the object itself.
    fn with_as<T>(
        &self,
        own: impl Fn(&io::Error) -> bool,
        asks: bool,
        call: impl FnOnce(&Now) -> io::Result<T>,
    ) -> io::Result<T> {
        let now = self.place().inspect_err(|e| self.failed(e))?;
        match call(&now) {
            Ok(v) => {
                self.storage.report_ok(&self.id);
                Ok(v)
            }
            Err(e) => {
                let e = if asks { why_refused(&now, e) } else { e };
                now.reached.store(false, Ordering::SeqCst);
                // (Changed meanwhile: that says nothing of the location as it is now.)
                if !own(&e) && !now.opened.stale() {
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

/// `e`, or where a store refused a question about one file without saying why (its answer has
/// no body to say it in), its refusal of the sign-in when that is why: the store is asked for,
/// which it answers with a reason. (A restore begins with such a question, and failed at once
/// after a key was replaced.)
fn why_refused(now: &Now, e: io::Error) -> io::Error {
    // (A store may also answer a key it doesn't know with the code it gives for a call the
    // key isn't allowed: an archive job was ended by it, and stayed undone after the key was
    // put right. So that code is asked about too.)
    let unclear = idn_s3::refusal(&e).is_some_and(|r| {
        r.status == 403 && !r.key_refused && r.code.as_deref().is_none_or(|c| c == "AccessDenied")
    });
    if !unclear {
        return e;
    }
    match now.opened.reach("") {
        Err(why) if sign_in_refused(&why) => why,
        // (Refused there as well, in the same words: the key is what the store refuses.)
        Err(why) if idn_s3::refusal(&why).is_some_and(|r| matches!(r.status, 401 | 403)) => {
            let mut r = idn_s3::refusal(&e).cloned().expect("a refusal");
            r.key_refused = true;
            io::Error::new(io::ErrorKind::PermissionDenied, r)
        }
        _ => e,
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

    /// (A store with an object lock refuses a removal and works all the same; one that
    /// refuses the sign-in doesn't.)
    fn remove(&self, path: &str) -> io::Result<()> {
        self.with_as(
            |e| matches!(trouble(e), Trouble::BadPath | Trouble::Refused) && !sign_in_refused(e),
            false,
            |n| n.opened.remove(path),
        )
        .inspect_err(|e| self.removal_failed(e))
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

    /// A store that answers every call 403 `AccessDenied`, as one does that gives a key it
    /// doesn't know that code: its address.
    fn refusing_every_call() -> String {
        use std::io::{BufRead as _, Read as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut r = io::BufReader::new(s.unwrap());
                let (mut first, mut length) = (String::new(), 0usize);
                r.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    match r.read_line(&mut line) {
                        Ok(n) if n > 0 && line != "\r\n" => {
                            if let Some((k, v)) = line.trim().split_once(": ")
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                length = v.parse().unwrap();
                            }
                        }
                        _ => break,
                    }
                }
                let mut body = vec![0u8; length];
                r.read_exact(&mut body).unwrap();
                let said = "<Error><Code>AccessDenied</Code></Error>";
                let said = if first.starts_with("HEAD") { "" } else { said };
                let _ = write!(
                    r.get_mut(),
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{said}",
                    said.len()
                );
            }
        });
        address
    }

    /// A put refused by a store that refuses the key in the words of a call not allowed is
    /// waited out, not given up.
    #[test]
    fn a_key_refused_in_the_words_of_a_call_not_allowed_is_waited_out() {
        let base = idn_common::testing::TempDir::new("lib-archive-key-refused");
        let storage = Storage::at(&base.join("state"));
        let l = Location {
            id: "loc-archive".into(),
            name: "Archive".into(),
            remote: idn_rclone::Remote::S3 {
                provider: String::new(),
                endpoint: refusing_every_call(),
                region: "garage".into(),
                access_key: "AKIAEXAMPLE".into(),
                secret_key: "a-secret-key".into(),
                bucket: "copies".into(),
                path: String::new(),
                path_style: None,
                ca: None,
            },
            scope: Scope::Machine(SITE_MANAGER.into()),
            limit: String::new(),
        };
        storage.locations().put(l).unwrap();
        let b = bucket(&storage);
        b.used();
        let src = base.join("clip.bin");
        std::fs::write(&src, b"0123456789").unwrap();
        let e = b
            .put("Lib/clip.bin", &src, PutAs::default(), &mut |_, _| true)
            .unwrap_err();
        assert!(sign_in_refused(&e) && super::super::unreachable(&e), "{e}");
        // A removal is asked about by the place itself, with the object.
        let e = b.remove("Lib/clip.bin").unwrap_err();
        assert!(sign_in_refused(&e), "{e}");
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
        waited_for(State::NoLocation);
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
        for (status, code, waited_for) in [
            (408, None, true),
            (429, None, true),
            (503, Some("SlowDown"), true),
            (401, None, true),
            (403, Some("InvalidAccessKeyId"), true),
            (403, Some("RequestTimeTooSkewed"), true),
            (403, Some("AccessDenied"), false),
            (403, None, false),
            (404, Some("NoSuchBucket"), false),
        ] {
            let code = code.map(str::to_owned);
            let e = io::Error::other(idn_s3::Refusal {
                status,
                code,
                key_refused: false,
            });
            assert_eq!(super::super::unreachable(&e), waited_for, "{e}");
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
