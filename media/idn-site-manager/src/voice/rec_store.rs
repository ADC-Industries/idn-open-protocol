//! Voice's recordings in a storage location ([`idn_storage`]), as the bucket Voice sends
//! them to ([`ClipStore`]): plain Ogg Opus files under their names, whatever kind the
//! location is.
//!
//! The location is opened at the first use and again once it was changed, so a new address or
//! sign-in is followed with no restart. How it does goes to its health, which every feature
//! that uses it shares; its speed limit is the one they share too. While it can't be reached,
//! isn't set up, or transfers are paused, a recording's sending fails and Voice tries again
//! later. The network and the disk wait, so each call runs where waiting is allowed (they
//! come from Voice's own sender runtime, never from the hub's or the sound's threads).

use idn_common::code::Code;
use idn_common::sync::LockOk as _;
use idn_rclone::place::{PutAs, Trouble, sign_in_refused, trouble};
use idn_storage::{LiveMode, Opened, SITE_MANAGER, Storage};
use idn_voice::{ClipFuture, ClipStore};
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// What the recordings are called among a location's users.
pub(super) const USE: &str = "voice recordings";

/// The folder `folder` of the location `id`; dropped, what is under way in it ends.
pub(super) struct InLocation(Arc<Inner>);

struct Inner {
    storage: Arc<Storage>,
    id: String,
    folder: String,
    /// Where a recording's file is while it is sent.
    work: PathBuf,
    stop: Arc<AtomicBool>,
    now: Mutex<Option<Arc<Here>>>,
}

/// The location as opened, and whether it was asked for (its folder made where it is to be)
/// since then and since its last failure.
struct Here {
    opened: Opened,
    reached: AtomicBool,
}

impl InLocation {
    /// Nothing is opened yet.
    pub(super) fn new(storage: Arc<Storage>, id: &str, folder: &str, work: PathBuf) -> InLocation {
        InLocation(Arc::new(Inner {
            storage,
            id: id.to_owned(),
            folder: folder.to_owned(),
            work,
            stop: Arc::default(),
            now: Mutex::new(None),
        }))
    }

    fn off<T: Send + 'static>(
        &self,
        call: impl FnOnce(&Inner) -> io::Result<T> + Send + 'static,
    ) -> ClipFuture<'_, T> {
        let inner = self.0.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || call(&inner))
                .await
                .map_err(io::Error::other)?
        })
    }
}

impl Drop for InLocation {
    fn drop(&mut self) {
        self.0.stop.store(true, Ordering::SeqCst);
    }
}

impl Inner {
    /// The location, opened as it is set now.
    fn place(&self) -> io::Result<Arc<Here>> {
        let mut now = self.now.lock_ok();
        if let Some(p) = now.as_ref().filter(|p| !p.opened.stale()) {
            return Ok(p.clone());
        }
        // (The one before lets go first: its rclone isn't kept for nothing.)
        *now = None;
        let opened = self
            .storage
            .open(&self.id, &self.folder, self.stop.clone())?;
        if !opened.location().is_for(SITE_MANAGER) {
            return Err(idn_common::err::invalid_input(format!(
                "{} is another machine's",
                opened.location().name
            )));
        }
        let p = Arc::new(Here {
            opened,
            reached: AtomicBool::new(false),
        });
        *now = Some(p.clone());
        Ok(p)
    }

    /// `call` made in the location, how it went told to its health. A failure `own` says is
    /// no fault of the location's isn't told. The error never holds the sign-in.
    fn with<T>(
        &self,
        own: impl Fn(&io::Error) -> bool,
        call: impl FnOnce(&Here) -> io::Result<T>,
    ) -> io::Result<T> {
        let place = self.place().map_err(|e| {
            self.failed(&e);
            // (Out of reach as Voice takes it, whatever the reason: a removal stays owed.)
            if self.storage.locations().listed(&self.id).is_none() {
                return idn_voice::clips::no_location(&e);
            }
            Code::OutsideFailed.io_as(io::ErrorKind::NotConnected, &e)
        })?;
        match call(&place) {
            Ok(v) => {
                self.storage.report_ok(&self.id);
                Ok(v)
            }
            Err(e) => {
                place.reached.store(false, Ordering::SeqCst);
                if !own(&e) {
                    self.failed(&e);
                }
                let text = place.opened.location().remote.hide(&e.to_string());
                Err(io::Error::new(kind_for_voice(&e), text))
            }
        }
    }

    fn failed(&self, e: &io::Error) {
        // (Ended by a stop, not by the location.)
        if !self.stop.load(Ordering::SeqCst) && trouble(e) != Trouble::Stopped {
            self.storage.report_failed(&self.id, e);
        }
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str) -> io::Result<()> {
        // (Said at once, not waited out: it is tried again after a while.)
        if let Some(live) = self.storage.live()
            && live.mode == LiveMode::Pause
        {
            return Err(idn_common::err::other("transfers are paused"));
        }
        let name = format!("{}.part", idn_open_protocol::random::token_hex(16));
        let file = self.work.join(name);
        // (This machine's own disk, not the location.)
        let own = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", self.work.display()));
        std::fs::create_dir_all(&self.work).map_err(own)?;
        let _gone = Gone(&file);
        std::fs::write(&file, body).map_err(own)?;
        self.with(
            |_| false,
            |p| {
                if !p.reached.load(Ordering::SeqCst) {
                    p.opened.reach("")?;
                    p.reached.store(true, Ordering::SeqCst);
                }
                let with = PutAs {
                    content_type,
                    ..Default::default()
                };
                p.opened.send(key, &file, with, &mut |_, _| true)
            },
        )
    }

    /// Someone waits to hear it: held up by no limit and no pause.
    fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        self.with(
            |e| e.kind() == io::ErrorKind::InvalidData,
            |p| {
                let mut out = Vec::new();
                let there = p.opened.read(key, &mut |b| {
                    if out.len() + b.len() > idn_s3::GET_MAX {
                        return Err(idn_common::err::invalid_data(format!(
                            "{key}: larger than a recording is ({} MiB)",
                            idn_s3::GET_MAX >> 20
                        )));
                    }
                    out.extend_from_slice(b);
                    Ok(())
                })?;
                Ok(there.map(|_| out))
            },
        )
    }

    fn has(&self, key: &str) -> io::Result<bool> {
        self.with(|_| false, |p| Ok(p.opened.size(key)?.is_some()))
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        // (An object lock refuses a removal in a location that works; a refused sign-in is
        // the location's.)
        let locked = |e: &io::Error| trouble(e) == Trouble::Refused && !sign_in_refused(e);
        self.with(locked, |p| {
            p.opened.remove(key).inspect_err(|e| {
                self.storage.removal_failed(USE, &self.id, e);
            })
        })
    }
}

/// The kind Voice tells a refusal from a location out of reach by. A refused sign-in is the
/// second: a removal stays owed until the location has the right one. (It was given up after a
/// few tries when a key was replaced before the location had the new one.)
fn kind_for_voice(e: &io::Error) -> io::ErrorKind {
    match trouble(e) {
        Trouble::Refused if !sign_in_refused(e) => io::ErrorKind::PermissionDenied,
        Trouble::Refused | Trouble::NotMounted | Trouble::NotReached | Trouble::NotThere => {
            io::ErrorKind::NotConnected
        }
        _ => e.kind(),
    }
}

/// A file removed once done with.
struct Gone<'a>(&'a std::path::Path);

impl Drop for Gone<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}

impl ClipStore for InLocation {
    fn put(&self, key: &str, body: Vec<u8>, content_type: &str) -> ClipFuture<'_, ()> {
        let (key, content_type) = (key.to_owned(), content_type.to_owned());
        self.off(move |s| s.put(&key, &body, &content_type))
    }

    fn get(&self, key: &str) -> ClipFuture<'_, Option<Vec<u8>>> {
        let key = key.to_owned();
        self.off(move |s| s.get(&key))
    }

    fn has(&self, key: &str) -> ClipFuture<'_, bool> {
        let key = key.to_owned();
        self.off(move |s| s.has(&key))
    }

    fn delete(&self, key: &str) -> ClipFuture<'_, ()> {
        let key = key.to_owned();
        self.off(move |s| s.delete(&key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_sign_in_is_a_location_out_of_reach_to_voice() {
        let of = |status: u16, code: &str| {
            kind_for_voice(&io::Error::other(idn_s3::Refusal {
                status,
                code: Some(code.to_owned()),
                key_refused: false,
            }))
        };
        for (status, code) in [
            (403, "InvalidAccessKeyId"),
            (403, "SignatureDoesNotMatch"),
            (401, "Unauthorized"),
            (429, "TooManyRequests"),
            (503, "SlowDown"),
        ] {
            assert_eq!(of(status, code), io::ErrorKind::NotConnected, "{code}");
        }
        assert_eq!(of(403, "AccessDenied"), io::ErrorKind::PermissionDenied);
        // Through rclone too; the location's health says that it was refused.
        let told = |why: &str| idn_rclone::place::told(Trouble::Refused, why);
        let expired = told("oauth2: \"invalid_grant\" \"Token has been expired\"");
        assert_eq!(kind_for_voice(&expired), io::ErrorKind::NotConnected);
        let shown = idn_storage::health::of_error(&expired);
        assert_eq!(shown.map(|s| s.1), Some("refused"));
        let denied = told("googleapi: Error 403: insufficientFilePermissions");
        assert_eq!(kind_for_voice(&denied), io::ErrorKind::PermissionDenied);
    }
}
