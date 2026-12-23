//! The archive's bucket in a Google Drive, on an SMB share or in a folder. A Drive or a
//! share is served as an S3 store by rclone on this machine ([`idn_rclone::ServeS3`]) and
//! reached with the object store client as any bucket; rclone is started on the archive's
//! thread ([`Bucket::start`]), kept while the library has this bucket, and stopped with
//! it. A folder is written directly ([`idn_rclone::FolderPlace`]): no rclone program,
//! nothing to start.

use super::Bucket;
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Entry, FolderPlace, Place, PutAs, S3Place, reworded};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// rclone serving the destination, and the store it serves.
type Up = (Arc<idn_rclone::ServeS3>, Arc<S3Place>);

/// A destination reached through rclone, or a folder written directly, as the archive's
/// bucket.
pub(crate) struct RemoteBucket {
    remote: idn_rclone::Remote,
    bucket: String,
    /// The folder, for a folder destination (then nothing else here is used but
    /// `halted`).
    folder: Option<Arc<FolderPlace>>,
    /// rclone's work folder (its cache).
    work: PathBuf,
    /// The longest one call may take (at least what rclone's store is given).
    timeout: Duration,
    /// rclone and its client, once started.
    up: Mutex<Option<Up>>,
    /// Why it isn't up: starting, or why the last start failed (said in the status).
    why: Mutex<String>,
    /// Stopped for good: nothing is started again.
    halted: AtomicBool,
}

/// (No sign-in is shown.)
impl std::fmt::Debug for RemoteBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteBucket")
            .field("remote", &self.remote.public_json().to_string())
            .field("bucket", &self.bucket)
            .finish()
    }
}

impl RemoteBucket {
    /// `remote` with its files in folder `bucket`, rclone's work (for a Drive or a share)
    /// in `work`; not started here ([`Bucket::start`]). A folder whose settings can't be
    /// used (checked before) has every call refused.
    pub(crate) fn new(
        remote: idn_rclone::Remote,
        bucket: &str,
        work: &Path,
        timeout: Duration,
    ) -> RemoteBucket {
        let (folder, why) = match &remote {
            idn_rclone::Remote::Folder { .. } => match FolderPlace::bucket(&remote, bucket) {
                Ok(f) => (Some(Arc::new(f)), String::new()),
                Err(e) => (None, format!("the folder can't be used: {e}")),
            },
            _ => (None, "starting".to_owned()),
        };
        RemoteBucket {
            remote,
            bucket: bucket.to_owned(),
            folder,
            work: work.to_owned(),
            timeout,
            up: Mutex::new(None),
            why: Mutex::new(why),
            halted: AtomicBool::new(false),
        }
    }

    /// The folder written directly, unless stopped; `None`: the destination isn't one.
    fn folder(&self) -> Option<io::Result<Arc<FolderPlace>>> {
        if !matches!(self.remote, idn_rclone::Remote::Folder { .. }) {
            return None;
        }
        Some(if self.halted.load(Ordering::Relaxed) {
            Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "the folder's store was stopped",
            ))
        } else {
            self.folder
                .clone()
                .ok_or_else(|| idn_common::err::invalid_input(self.why.lock_ok().clone()))
        })
    }

    /// `call` made of what the bucket is now: the folder, or the store rclone serves
    /// ([`RemoteBucket::served`]).
    fn with<T>(&self, call: impl FnOnce(&dyn Place) -> io::Result<T>) -> io::Result<T> {
        let place: Arc<dyn Place> = match self.folder() {
            Some(folder) => folder?,
            None => self.served()?,
        };
        call(place.as_ref()).map_err(|e| self.hidden(e))
    }

    /// An error said without the destination's sign-in. A store's refusal is kept as it
    /// is (it carries only its status and code), so it is still told from no answer.
    fn hidden(&self, e: io::Error) -> io::Error {
        let text = self.remote.hide(&e.to_string());
        reworded(e, text)
    }

    /// The store, once rclone answers (its bucket made again after rclone was started
    /// again): asked before every call. An error otherwise (taken as the bucket not
    /// answering).
    fn served(&self) -> io::Result<Arc<S3Place>> {
        let up = self.up.lock_ok().clone();
        let Some((serve, store)) = up else {
            let why = self.why.lock_ok().clone();
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("rclone's store for the {} isn't up ({why})", self.what()),
            ));
        };
        serve.ready().map_err(|e| self.hidden(e))?;
        Ok(store)
    }

    /// The destination in a few words.
    fn what(&self) -> &'static str {
        match self.remote.kind() {
            "drive" => "Google Drive",
            "smb" => "SMB share",
            _ => "destination",
        }
    }
}

impl Place for RemoteBucket {
    fn reach(&self, folder: &str) -> io::Result<()> {
        self.with(|p| p.reach(folder))
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        self.with(|p| p.files(dir, each))
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        self.with(|p| p.folders(dir))
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.with(|p| p.size(path))
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.with(|p| p.put(path, from, with, moved))
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        self.with(|p| p.rename(from, to))
    }

    fn remove(&self, path: &str) -> io::Result<()> {
        self.with(|p| p.remove(path))
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        self.with(|p| p.remove_all(dir))
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.with(|p| p.read(path, sink))
    }

    fn keeps_times(&self) -> bool {
        matches!(self.remote, idn_rclone::Remote::Folder { .. })
    }

    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        self.with(|p| p.read_range(path, start, len))
    }

    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.with(|p| p.fetch(path, to, moved))
    }
}

impl Bucket for RemoteBucket {
    /// A folder: nothing to start, only asked whether it can be used now (its share
    /// mounted, the folder there). A Drive or a share: rclone started when it isn't
    /// running (or gave up after stopping too often); blocks until it answers or its start
    /// fails (rclone missing or not the version IDN ships, the destination refusing).
    fn start(&self) -> io::Result<()> {
        if let Some(folder) = self.folder() {
            return folder?.ready();
        }
        if self.halted.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "rclone's store was stopped",
            ));
        }
        {
            let mut up = self.up.lock_ok();
            match up.as_ref() {
                Some((serve, _)) if !serve.gave_up() => return Ok(()),
                Some((serve, _)) => {
                    serve.halt();
                    *up = None;
                }
                None => {}
            }
        }
        // (Not under the hold: the start waits for the store to answer, and every call
        // meanwhile is answered at once that it isn't up.)
        *self.why.lock_ok() = "starting".into();
        let started =
            idn_rclone::ServeS3::start(&self.work, &self.remote, &self.bucket).and_then(|serve| {
                let mut set = serve.settings().clone();
                set.timeout = set.timeout.max(self.timeout);
                let client = idn_s3::Client::new(set)?;
                Ok((Arc::new(serve), Arc::new(S3Place::over(client, ""))))
            });
        match started {
            Ok((serve, store)) => {
                // (Stopped while it started: stopped again.)
                if self.halted.load(Ordering::Relaxed) {
                    serve.halt();
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "rclone's store was stopped",
                    ));
                }
                *self.up.lock_ok() = Some((serve, store));
                self.why.lock_ok().clear();
                Ok(())
            }
            Err(e) => {
                let e = self.hidden(e);
                *self.why.lock_ok() = e.to_string();
                Err(e)
            }
        }
    }

    fn halt(&self) {
        self.halted.store(true, Ordering::Relaxed);
        let up = self.up.lock_ok().take();
        if let Some((serve, _)) = up {
            serve.halt();
        }
        *self.why.lock_ok() = "stopped".into();
    }

    /// `{"remote": its public form, "bucket", "running", "why"}` (`why`: why it isn't up;
    /// a folder is up while it can be used: its share mounted, the folder there).
    fn state(&self) -> Value {
        if let Some(folder) = self.folder() {
            let (running, why) = match folder.and_then(|f| f.ready()) {
                Ok(()) => (true, String::new()),
                Err(e) => (false, e.to_string()),
            };
            return json!({"remote": self.remote.public_json(), "bucket": self.bucket,
                "running": running, "why": why});
        }
        let up = self.up.lock_ok().clone();
        let (running, why) = match &up {
            Some((serve, _)) => match serve.ready() {
                Ok(()) if serve.running() => (true, String::new()),
                Ok(()) => (false, "rclone stopped: started again by itself".into()),
                Err(e) => (false, self.remote.hide(&e.to_string())),
            },
            None => (false, self.why.lock_ok().clone()),
        };
        json!({"remote": self.remote.public_json(), "bucket": self.bucket,
            "running": running, "why": why})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Until rclone is started, every call says the store isn't up (taken as the bucket
    /// not answering), and nothing it says shows the destination's sign-in.
    #[test]
    fn not_started_is_unreachable_and_shows_no_sign_in() {
        let base = idn_common::testing::TempDir::new("lib-archive-remote");
        let b = RemoteBucket::new(
            idn_rclone::Remote::Smb {
                host: "nas.local".into(),
                port: 0,
                user: "idn".into(),
                pass: "hunter2hunter2".into(),
                domain: String::new(),
                share: "media".into(),
                path: "idn".into(),
            },
            "idn-library",
            &base.join("rclone"),
            Duration::from_secs(30),
        );
        let e = b.size("a/b").unwrap_err();
        assert!(super::super::unreachable(&e), "{e}");
        assert!(e.to_string().contains("isn't up"), "{e}");
        let st = b.state().to_string();
        assert!(!st.contains("hunter2"), "{st}");
        assert!(!format!("{b:?}").contains("hunter2"));
        assert_eq!(b.state()["running"], false);
        b.halt();
        assert!(b.start().is_err());
    }

    /// A folder is written directly, with no rclone program: started at once, its files
    /// plain files under the bucket's folder; stopped, every call fails.
    #[test]
    fn a_folder_needs_no_rclone_and_stops_with_the_bucket() {
        let base = idn_common::testing::TempDir::new("lib-archive-remote-folder");
        let dest = base.join("dest");
        std::fs::create_dir_all(&dest).unwrap();
        let b = RemoteBucket::new(
            idn_rclone::Remote::Folder {
                path: dest.display().to_string(),
                mount: None,
                create: false,
            },
            "idn-library",
            &base.join("rclone"),
            Duration::from_secs(30),
        );
        b.start().unwrap();
        assert_eq!(b.state()["running"], true, "{}", b.state());
        let src = base.join("clip.bin");
        std::fs::write(&src, b"0123456789").unwrap();
        b.put(
            "Lib/Sunday/clip.bin",
            &src,
            PutAs::default(),
            &mut |_, _| true,
        )
        .unwrap();
        assert_eq!(
            std::fs::read(dest.join("idn-library/Lib/Sunday/clip.bin")).unwrap(),
            b"0123456789"
        );
        assert_eq!(b.size("Lib/Sunday/clip.bin").unwrap(), Some(10));
        assert_eq!(
            b.read_range("Lib/Sunday/clip.bin", 2, 3).unwrap(),
            Some((b"234".to_vec(), 10))
        );
        let to = base.join("back.bin");
        assert!(
            b.fetch("Lib/Sunday/clip.bin", &to, &mut |_, _| true)
                .unwrap()
        );
        assert_eq!(std::fs::read(&to).unwrap(), b"0123456789");
        b.remove("Lib/Sunday/clip.bin").unwrap();
        assert_eq!(b.size("Lib/Sunday/clip.bin").unwrap(), None);
        assert!(!dest.join("idn-library/Lib").exists());
        assert!(!base.join("rclone").exists(), "no rclone work folder");
        b.halt();
        let e = b.size("Lib/Sunday/clip.bin").unwrap_err();
        assert!(super::super::unreachable(&e), "{e}");
        assert!(b.start().is_err());
        assert_eq!(b.state()["running"], false);
    }

    /// A folder whose share isn't mounted, or that isn't there, is waited for (the
    /// bucket not answering, said in the state); one the system refuses is a refusal.
    #[test]
    fn a_folder_that_cant_be_reached_is_waited_for_and_a_refusal_is_not() {
        let base = idn_common::testing::TempDir::new("lib-archive-remote-folder-down");
        let unmounted = RemoteBucket::new(
            idn_rclone::Remote::Folder {
                path: base.join("share/idn").display().to_string(),
                mount: Some(base.join("share").display().to_string()),
                create: false,
            },
            "idn-library",
            &base.join("rclone"),
            Duration::from_secs(30),
        );
        let gone = RemoteBucket::new(
            idn_rclone::Remote::Folder {
                path: base.join("gone").display().to_string(),
                mount: None,
                create: false,
            },
            "idn-library",
            &base.join("rclone"),
            Duration::from_secs(30),
        );
        for b in [&unmounted, &gone] {
            let e = b.start().unwrap_err();
            assert!(super::super::unreachable(&e), "{e}");
            let e = b.size("a/b").unwrap_err();
            assert!(super::super::unreachable(&e), "{e}");
            let st = b.state();
            assert_eq!(st["running"], false);
            assert_ne!(st["why"], "", "{st}");
        }
        assert!(!base.join("gone").exists(), "nothing made");
        // (A path that is none is no bucket that doesn't answer either.)
        let e = unmounted.size("a/../b").unwrap_err();
        assert!(!super::super::unreachable(&e), "{e}");
    }

    /// One the system refuses is a refusal: not tried again as a bucket that doesn't
    /// answer.
    #[test]
    fn a_refusal_is_told_from_no_answer() {
        use idn_rclone::place::{Trouble, told};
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
}
