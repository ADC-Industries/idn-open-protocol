//! Uploads from a program: pushes, retries after a cut and the upload's state.

use super::*;

/// How many times [`Library::upload`] pushes a file again after a cut (a connection lost,
/// a stall) before it gives up, each time after the bytes the library holds
/// ([`Library::set_upload_retries`]).
pub const UPLOAD_RETRIES: u32 = 5;
/// The wait before the first push again after a cut, doubled each time up to
/// [`UPLOAD_RETRY_WAIT_MOST`].
pub const UPLOAD_RETRY_WAIT: Duration = Duration::from_secs(1);
/// The longest wait between pushes again.
pub const UPLOAD_RETRY_WAIT_MOST: Duration = Duration::from_secs(8);

/// The wait before push again number `n` (from 0).
pub(super) fn retry_wait(n: u32) -> Duration {
    UPLOAD_RETRY_WAIT
        .saturating_mul(1 << n.min(16))
        .min(UPLOAD_RETRY_WAIT_MOST)
}

/// Whether an upload's push or state failed for a cut on the way (the connection lost
/// or stalled, the way down a moment): tried again. A refusal, a bad request or no room
/// is not.
pub(super) fn is_cut(kind: io::ErrorKind) -> bool {
    use io::ErrorKind as K;
    matches!(
        kind,
        K::ConnectionReset
            | K::ConnectionAborted
            | K::ConnectionRefused
            | K::NotConnected
            | K::BrokenPipe
            | K::TimedOut
            | K::WouldBlock
            | K::UnexpectedEof
            | K::Interrupted
            | K::NetworkDown
            | K::NetworkUnreachable
            | K::HostUnreachable
    )
}

/// An upload's state, done: the item's id and whether it was there already.
pub(super) fn upload_done(s: &Value) -> (String, bool) {
    (
        s["item"].as_str().unwrap_or("").to_owned(),
        s["existing"] == true,
    )
}

/// An upload's state, failed: why.
pub(super) fn upload_failed(s: &Value) -> io::Error {
    io::Error::other(
        s["error"]
            .as_str()
            .filter(|e| !e.is_empty())
            .unwrap_or("the upload failed")
            .to_owned(),
    )
}

impl Library {
    /// Puts the file at `path` into the library's `folder` ("" at the top), resumable and
    /// checked; `progress` gets (bytes, total) as the library receives it. The item's id,
    /// and whether it was there already (the same SHA-256: that item, nothing added).
    /// Refused when it won't fit on the library's disk.
    ///
    /// A push cut part way (a connection lost, a stall) is sent again after a short wait,
    /// from the bytes the library already holds, up to
    /// [`set_upload_retries`](Self::set_upload_retries) times. The same file put into the
    /// same folder again later (within 15 minutes of the cut or stall) also goes on from
    /// there; nothing is kept through a restart of the library. A refusal is not tried
    /// again.
    pub fn upload(
        &self,
        path: &Path,
        folder: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<(String, bool)> {
        let size = std::fs::metadata(path)?.len();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let v = self.ask_json(
            kinds::UPLOAD,
            json!({"name": name, "folder": folder, "size": size})
                .to_string()
                .as_bytes(),
        )?;
        self.push_offered(path, size, &v, progress)
            .map(|s| upload_done(&s))
    }

    /// The file at `path` (`size` bytes) pushed for the upload `offer` gave (`{"token",
    /// "file_id"}`: an upload, an item's new bytes, an entry's file), as
    /// [`upload`](Self::upload) pushes it: its `upload_state` once done.
    pub(crate) fn push_offered(
        &self,
        path: &Path,
        size: u64,
        offer: &Value,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<Value> {
        let (token, file_id) = (
            offer["token"].as_str().unwrap_or("").to_owned(),
            offer["file_id"].as_str().unwrap_or("").to_owned(),
        );
        let tries = self.upload_retries.load(Ordering::Relaxed);
        let mut cuts = 0;
        // After a cut: a wait, then once more (the error itself once the tries are used,
        // saying how to go on from what the library holds).
        let mut again = |e: io::Error| -> io::Result<()> {
            if cuts >= tries {
                let mins = server::UPLOAD_IDLE.as_secs() / 60;
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "{e} (the bytes sent are kept for {mins} minutes: upload again to go on)"
                    ),
                ));
            }
            std::thread::sleep(retry_wait(cuts));
            cuts += 1;
            Ok(())
        };
        loop {
            let pushed = match &self.way {
                Way::Channel(c) => c.push(&self.host, &file_id, path, Duration::from_secs(10)),
                Way::Streams(s) => s.push(&file_id, path),
            };
            match pushed {
                Ok(Reply::Ok(_)) => {}
                Ok(Reply::Error(e)) => return Err(io::Error::other(e)),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "the library refused the file",
                    ));
                }
                Err(e) if is_cut(e.kind()) => {
                    again(e)?;
                    // (What the library made of it first: in already, or failed for good.)
                    if let Ok(s) = self.upload_state(&token) {
                        match s["state"].as_str().unwrap_or("") {
                            "done" => return Ok(s),
                            "failed" => return Err(upload_failed(&s)),
                            _ => {}
                        }
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }
            if let Some(done) = self.upload_watch(&token, size, progress, &mut again)? {
                return Ok(done);
            }
        }
    }

    /// How many times [`upload`](Self::upload) pushes a file again after a cut before it
    /// gives up ([`UPLOAD_RETRIES`]; 0: never).
    pub fn set_upload_retries(&self, tries: u32) {
        self.upload_retries.store(tries, Ordering::Relaxed);
    }

    pub(super) fn upload_state(&self, token: &str) -> io::Result<Value> {
        self.ask_json(
            kinds::UPLOAD_STATE,
            json!({"token": token}).to_string().as_bytes(),
        )
    }

    /// An upload's state followed until it is in (its state then), failed (the error) or
    /// cut (`None`, after `again`: to be pushed again).
    pub(super) fn upload_watch(
        &self,
        token: &str,
        size: u64,
        progress: &mut dyn FnMut(u64, u64),
        again: &mut dyn FnMut(io::Error) -> io::Result<()>,
    ) -> io::Result<Option<Value>> {
        let mut quiet = Instant::now();
        let mut last = 0;
        loop {
            let s = match self.upload_state(token) {
                Ok(s) => s,
                // (The way to the library down a moment: asked again.)
                Err(e) if is_cut(e.kind()) => {
                    again(e)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            let done = s["done"].as_u64().unwrap_or(0);
            progress(done, size);
            match s["state"].as_str().unwrap_or("") {
                "done" => return Ok(Some(s)),
                "failed" => return Err(upload_failed(&s)),
                // Stopped part way, what arrived kept: pushed again.
                "cut" => {
                    let why = s["error"].as_str().unwrap_or("").to_owned();
                    again(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        format!("the upload was cut: {why}"),
                    ))?;
                    return Ok(None);
                }
                _ => {}
            }
            if done != last {
                (last, quiet) = (done, Instant::now());
            } else if quiet.elapsed() > server::UPLOAD_STALLED {
                let e = io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the upload made no progress for a minute",
                );
                // Bytes still to come and none arriving: pushed again (the push stalled
                // gives way to the new one). All in and being checked: not.
                if done < size {
                    again(e)?;
                    return Ok(None);
                }
                return Err(e);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}
