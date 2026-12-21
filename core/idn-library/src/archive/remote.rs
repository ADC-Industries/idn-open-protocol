//! The archive's bucket in a Google Drive, on an SMB share or in a folder: the destination
//! served as an S3 store by rclone on this machine ([`idn_rclone::ServeS3`]) and reached
//! with the object store client as any bucket. rclone is started on the archive's thread
//! ([`Bucket::start`]), kept while the library has this bucket, and stopped with it.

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

/// A destination reached through rclone, as the archive's bucket.
pub(crate) struct RemoteBucket {
    remote: idn_rclone::Remote,
    bucket: String,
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
    /// `remote` served with its files in folder `bucket`, rclone's work in `work`; not
    /// started here ([`Bucket::start`]).
    pub(crate) fn new(
        remote: idn_rclone::Remote,
        bucket: &str,
        work: &Path,
        timeout: Duration,
    ) -> RemoteBucket {
        RemoteBucket {
            remote,
            bucket: bucket.to_owned(),
            work: work.to_owned(),
            timeout,
            up: Mutex::new(None),
            why: Mutex::new("starting".into()),
            halted: AtomicBool::new(false),
        }
    }

    /// An error said without the destination's sign-in. A store's refusal is kept as it
    /// is (it carries only its status and code), so it is still told from no answer.
    fn hidden(&self, e: io::Error) -> io::Error {
        if idn_s3::refusal(&e).is_some() {
            return e;
        }
        io::Error::new(e.kind(), self.remote.hide(&e.to_string()))
    }

    /// The client, once rclone answers and the folder's share (if it names one) is
    /// mounted: asked before every call, so nothing lands on the disk under a share that
    /// dropped. An error otherwise (taken as the bucket not answering).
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
            _ => "folder",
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
        self.client()?
            .put_file(key, path, content_type, progress)
            .map_err(|e| self.hidden(e))
    }

    fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        self.client()?
            .get_range(key, start, len)
            .map_err(|e| self.hidden(e))
    }

    fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.client()?
            .get_to_file(key, path, progress)
            .map_err(|e| self.hidden(e))
    }

    fn head(&self, key: &str) -> io::Result<Option<u64>> {
        self.client()?.head(key).map_err(|e| self.hidden(e))
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        self.client()?.delete(key).map_err(|e| self.hidden(e))
    }

    /// rclone started when it isn't running (or gave up after stopping too often): blocks
    /// until it answers or its start fails (rclone missing or not the version IDN ships,
    /// the folder's share not mounted, the destination refusing).
    fn start(&self) -> io::Result<()> {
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

    /// `{"remote": its public form, "bucket", "running", "why"}` (`why`: why it isn't up,
    /// or the folder's share not mounted).
    fn state(&self) -> Value {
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
}
