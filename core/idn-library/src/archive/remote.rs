//! The archive's bucket in a Google Drive, on an SMB share or in a folder. A Drive or a
//! share is served as an S3 store by rclone on this machine ([`idn_rclone::ServeS3`]) and
//! reached with the object store client as any bucket; rclone is started on the archive's
//! thread ([`Bucket::start`]), kept while the library has this bucket, and stopped with
//! it. A folder is written directly ([`idn_rclone::FolderStore`]): no rclone program,
//! nothing to start.

use super::Bucket;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// rclone serving the destination, and the client that reaches it.
type Up = (Arc<idn_rclone::ServeS3>, Arc<idn_s3::Client>);

/// A destination reached through rclone, or a folder written directly, as the archive's
/// bucket.
pub(crate) struct RemoteBucket {
    remote: idn_rclone::Remote,
    bucket: String,
    /// The folder's store, for a folder destination (then nothing else here is used but
    /// `halted`).
    folder: Option<idn_rclone::FolderStore>,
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

/// What a call goes to: the folder written directly, or the client of rclone's store.
enum To<'a> {
    Folder(&'a idn_rclone::FolderStore),
    Served(Arc<idn_s3::Client>),
}

/// A folder's error as the archive classes it ([`super::unreachable`]): one the system
/// refused (`PermissionDenied`) a refusal ([`super::Refused`]), not tried again as a
/// bucket that doesn't answer; every other kind as it is (its share not mounted, the
/// folder not there, a disk failing: tried again later; a bad key: refused).
fn folder_error(e: io::Error) -> io::Error {
    if e.kind() == io::ErrorKind::PermissionDenied {
        io::Error::new(e.kind(), super::Refused(e.to_string()))
    } else {
        e
    }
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
            idn_rclone::Remote::Folder { .. } => {
                match idn_rclone::FolderStore::new(&remote, bucket) {
                    Ok(f) => (Some(f), String::new()),
                    Err(e) => (None, format!("the folder can't be used: {e}")),
                }
            }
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

    /// What a call goes to now: the folder (unless stopped), or rclone's store's client
    /// ([`RemoteBucket::client`]).
    fn to(&self) -> io::Result<To<'_>> {
        if let idn_rclone::Remote::Folder { .. } = self.remote {
            if self.halted.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "the folder's store was stopped",
                ));
            }
            return match &self.folder {
                Some(f) => Ok(To::Folder(f)),
                None => Err(idn_common::err::invalid_input(self.why.lock_ok().clone())),
            };
        }
        self.client().map(To::Served)
    }

    /// An error said without the destination's sign-in. A store's refusal is kept as it
    /// is (it carries only its status and code), so it is still told from no answer.
    fn hidden(&self, e: io::Error) -> io::Error {
        if idn_s3::refusal(&e).is_some() {
            return e;
        }
        io::Error::new(e.kind(), self.remote.hide(&e.to_string()))
    }

    /// The client, once rclone answers (its bucket made again after rclone was started
    /// again): asked before every call. An error otherwise (taken as the bucket not
    /// answering).
    fn client(&self) -> io::Result<Arc<idn_s3::Client>> {
        let up = self.up.lock_ok().clone();
        let Some((serve, client)) = up else {
            let why = self.why.lock_ok().clone();
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                format!("rclone's store for the {} isn't up ({why})", self.what()),
            ));
        };
        serve.ready().map_err(|e| self.hidden(e))?;
        Ok(client)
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

impl Bucket for RemoteBucket {
    fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        match self.to()? {
            To::Folder(f) => f
                .put_file(key, path, content_type, progress)
                .map_err(folder_error),
            To::Served(c) => c
                .put_file(key, path, content_type, progress)
                .map_err(|e| self.hidden(e)),
        }
    }

    fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        match self.to()? {
            To::Folder(f) => f.get_range(key, start, len).map_err(folder_error),
            To::Served(c) => c.get_range(key, start, len).map_err(|e| self.hidden(e)),
        }
    }

    fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        match self.to()? {
            To::Folder(f) => f.get_to_file(key, path, progress).map_err(folder_error),
            To::Served(c) => c
                .get_to_file(key, path, progress)
                .map_err(|e| self.hidden(e)),
        }
    }

    fn head(&self, key: &str) -> io::Result<Option<u64>> {
        match self.to()? {
            To::Folder(f) => f.head(key).map_err(folder_error),
            To::Served(c) => c.head(key).map_err(|e| self.hidden(e)),
        }
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        match self.to()? {
            To::Folder(f) => f.delete(key).map_err(folder_error),
            To::Served(c) => c.delete(key).map_err(|e| self.hidden(e)),
        }
    }

    /// A folder: nothing to start, only asked whether it can be used now (its share
    /// mounted, the folder there). A Drive or a share: rclone started when it isn't
    /// running (or gave up after stopping too often); blocks until it answers or its start
    /// fails (rclone missing or not the version IDN ships, the destination refusing).
    fn start(&self) -> io::Result<()> {
        if let idn_rclone::Remote::Folder { .. } = self.remote {
            return match self.to()? {
                To::Folder(f) => f.ready().map_err(folder_error),
                To::Served(_) => Ok(()),
            };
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
                Ok((Arc::new(serve), Arc::new(client)))
            });
        match started {
            Ok((serve, client)) => {
                // (Stopped while it started: stopped again.)
                if self.halted.load(Ordering::Relaxed) {
                    serve.halt();
                    return Err(io::Error::new(
                        io::ErrorKind::NotConnected,
                        "rclone's store was stopped",
                    ));
                }
                *self.up.lock_ok() = Some((serve, client));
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
        if let idn_rclone::Remote::Folder { .. } = self.remote {
            let (running, why) = match self.to().and_then(|t| match t {
                To::Folder(f) => f.ready(),
                To::Served(_) => Ok(()),
            }) {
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
        let e = b.head("a/b").unwrap_err();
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
        b.put_file("Lib/Sunday/clip.bin", &src, "video/mp4", &mut |_, _| true)
            .unwrap();
        assert_eq!(
            std::fs::read(dest.join("idn-library/Lib/Sunday/clip.bin")).unwrap(),
            b"0123456789"
        );
        assert_eq!(b.head("Lib/Sunday/clip.bin").unwrap(), Some(10));
        assert_eq!(
            b.get_range("Lib/Sunday/clip.bin", 2, 3).unwrap(),
            Some((b"234".to_vec(), 10))
        );
        let to = base.join("back.bin");
        assert!(
            b.get_to_file("Lib/Sunday/clip.bin", &to, &mut |_, _| true)
                .unwrap()
        );
        assert_eq!(std::fs::read(&to).unwrap(), b"0123456789");
        b.delete("Lib/Sunday/clip.bin").unwrap();
        assert_eq!(b.head("Lib/Sunday/clip.bin").unwrap(), None);
        assert!(!dest.join("idn-library/Lib").exists());
        assert!(!base.join("rclone").exists(), "no rclone work folder");
        b.halt();
        let e = b.head("Lib/Sunday/clip.bin").unwrap_err();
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
            let e = b.head("a/b").unwrap_err();
            assert!(super::super::unreachable(&e), "{e}");
            let st = b.state();
            assert_eq!(st["running"], false);
            assert_ne!(st["why"], "", "{st}");
        }
        assert!(!base.join("gone").exists(), "nothing made");
        let refused = folder_error(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "folder /srv/x: permission denied",
        ));
        assert!(!super::super::unreachable(&refused));
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(refused.to_string(), "folder /srv/x: permission denied");
        for kind in [io::ErrorKind::NotConnected, io::ErrorKind::NotFound] {
            assert!(super::super::unreachable(&folder_error(io::Error::new(
                kind, "x"
            ))));
        }
        assert!(!super::super::unreachable(&folder_error(
            idn_common::err::invalid_input("bad key")
        )));
    }
}
