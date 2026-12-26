//! A location kept open by a feature for as long as it uses it ([`Kept`]): opened when it is
//! first needed and again once it was changed, so a new address or sign-in is followed with
//! no restart; how it does told to its health. (Each feature that did this had its own copy,
//! and what one learnt the others didn't.)

use crate::{Opened, Storage};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{Trouble, refused_why, reworded, sign_in_refused, told, trouble};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// A folder of a location, kept open.
pub struct Kept {
    storage: Arc<Storage>,
    id: String,
    folder: String,
    /// What the feature is called among the location's users.
    feature: String,
    /// How long a call waits for another that is opening the location; `None`: as long as
    /// that takes.
    wait: Option<Duration>,
    now: Mutex<Option<Arc<Here>>>,
    /// Held by the one that opens the location.
    opening: Mutex<()>,
    /// Stopped for good: nothing is opened again.
    stop: Arc<AtomicBool>,
}

/// The location as [`Kept`] opened it.
pub struct Here {
    opened: Opened,
    /// Whether it was asked for since then and since its last failure.
    reached: AtomicBool,
}

impl std::ops::Deref for Here {
    type Target = Opened;
    fn deref(&self) -> &Opened {
        &self.opened
    }
}

impl Here {
    /// Whether it was asked for, and has not failed since.
    pub fn is_reached(&self) -> bool {
        self.reached.load(Ordering::SeqCst)
    }

    /// The location asked for (its folder made where it is to be), the first time and after a
    /// failure.
    pub fn reach_once(&self) -> io::Result<()> {
        if !self.is_reached() {
            self.opened.reach("")?;
            self.reached.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

impl Kept {
    /// The folder `folder` of the location `id`, for `feature`. Nothing is opened yet. `wait`:
    /// how long a call waits for another that is opening it (a kind reached through rclone may
    /// take a while to start) before it says so; `None`: until it is open.
    pub fn new(
        storage: Arc<Storage>,
        id: &str,
        folder: &str,
        feature: &str,
        wait: Option<Duration>,
    ) -> Kept {
        Kept {
            storage,
            id: id.to_owned(),
            folder: folder.to_owned(),
            feature: feature.to_owned(),
            wait,
            now: Mutex::new(None),
            opening: Mutex::new(()),
            stop: Arc::default(),
        }
    }

    /// Whether the machine has the location: one of a site's comes once the Site Manager has
    /// heard that it is used here.
    pub fn is_here(&self) -> bool {
        self.storage.locations().listed(&self.id).is_some()
    }

    /// What is under way ends, and nothing is opened again.
    pub fn halt(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let now = self.now.lock_ok().take();
        drop(now);
    }

    /// The one opened already, unless the location was changed since.
    pub fn opened(&self) -> Option<Arc<Here>> {
        let now = self.now.lock_ok();
        now.as_ref().filter(|n| !n.opened.stale()).cloned()
    }

    /// The location, opened as it is set now; a failure to is told to its health.
    pub fn place(&self) -> io::Result<Arc<Here>> {
        self.open().inspect_err(|e| self.failed(e))
    }

    fn open(&self) -> io::Result<Arc<Here>> {
        if let Some(n) = self.opened() {
            return self.not_stopped().map(|()| n);
        }
        self.not_stopped()?;
        let _turn = self.turn()?;
        // (Opened by the one waited for, or stopped meanwhile.)
        self.not_stopped()?;
        if let Some(n) = self.opened() {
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
            .open(&self.id, &self.folder, self.stop.clone())?;
        let n = Arc::new(Here {
            opened,
            reached: AtomicBool::new(false),
        });
        *self.now.lock_ok() = Some(n.clone());
        Ok(n)
    }

    fn not_stopped(&self) -> io::Result<()> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(told(
                Trouble::NotReached,
                format!("{} was stopped", self.feature),
            ));
        }
        Ok(())
    }

    /// The turn to open it, waited for while another call does.
    fn turn(&self) -> io::Result<MutexGuard<'_, ()>> {
        let Some(wait) = self.wait else {
            return Ok(self.opening.lock_ok());
        };
        let began = Instant::now();
        loop {
            match self.opening.try_lock() {
                Ok(t) => return Ok(t),
                Err(TryLockError::Poisoned(p)) => return Ok(PoisonError::into_inner(p)),
                Err(TryLockError::WouldBlock) if began.elapsed() < wait => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(told(Trouble::NotReached, "the location is being opened"));
                }
            }
        }
    }

    /// `call` made of `here`, how it went told to the location's health. A path that is none
    /// is no fault of the location's, nor is a failure `own` says is the caller's. A refusal
    /// that doesn't say why is asked about ([`refused_why`]). The error says what it was,
    /// without the sign-in.
    pub fn ask<T>(
        &self,
        here: &Here,
        own: impl Fn(&io::Error) -> bool,
        call: impl FnOnce(&Here) -> io::Result<T>,
    ) -> io::Result<T> {
        // (The top is asked for: what a call is about may not be there yet.)
        let r = call(here).map_err(|e| refused_why(e, || here.opened.reach("")));
        self.noted(here, |e| trouble(e) == Trouble::BadPath || own(e), r)
    }

    /// The file at `path` removed. (A store with an object lock refuses a removal and works
    /// all the same; one that refuses the sign-in doesn't. Which of the two it is the place
    /// has asked itself, with the file.)
    pub fn remove(&self, here: &Here, path: &str) -> io::Result<()> {
        self.noted(here, removal_only, here.opened.remove(path))
            .inspect_err(|e| self.removal_failed(e))
    }

    /// A removal owed there failed with `e` ([`Storage::removal_failed`]).
    pub fn removal_failed(&self, e: &io::Error) {
        self.storage.removal_failed(&self.feature, &self.id, e);
    }

    /// The outcome `r` of a call told to the health; `own`: a failure that says nothing of it.
    fn noted<T>(
        &self,
        here: &Here,
        own: impl Fn(&io::Error) -> bool,
        r: io::Result<T>,
    ) -> io::Result<T> {
        match r {
            Ok(v) => {
                self.storage.report_ok(&self.id);
                Ok(v)
            }
            Err(e) => {
                here.reached.store(false, Ordering::SeqCst);
                // (Changed meanwhile: that says nothing of the location as it is now.)
                if !own(&e) && !here.opened.changed() {
                    self.failed(&e);
                }
                let text = here.opened.location().remote.hide(&e.to_string());
                Err(reworded(e, text))
            }
        }
    }

    /// The location said to fail with `e`.
    pub fn failed(&self, e: &io::Error) {
        // (Ended by the feature's own stop, not by the location.)
        if !self.stop.load(Ordering::SeqCst) {
            self.storage.report_failed(&self.id, e);
        }
    }
}

/// Whether `e`, a removal's failure, says nothing of the location: it won't allow that one, and
/// works all the same.
pub fn removal_only(e: &io::Error) -> bool {
    matches!(trouble(e), Trouble::BadPath | Trouble::Refused) && !sign_in_refused(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Location, SITE_MANAGER, Scope, State};
    use idn_common::testing::TempDir;
    use std::path::Path;

    fn listed(storage: &Storage, at: &Path) {
        let l = Location {
            id: "loc-kept".into(),
            name: "Kept".into(),
            remote: idn_rclone::Remote::Folder {
                path: at.display().to_string(),
                mount: None,
                create: false,
            },
            scope: Scope::Machine(SITE_MANAGER.into()),
            limit: String::new(),
        };
        storage.locations().put(l).unwrap();
    }

    /// A call begun with the old settings that fails once they were changed says nothing of
    /// the location as it is now; one of the new settings does.
    #[test]
    fn a_failure_of_settings_changed_meanwhile_isnt_told() {
        let d = TempDir::new("storage-kept-changed");
        for n in ["one", "two"] {
            std::fs::create_dir(d.join(n)).unwrap();
        }
        let storage = Storage::at(&d.join("state"));
        listed(&storage, &d.join("one"));
        for wait in [None, Some(Duration::from_secs(5))] {
            let k = Kept::new(storage.clone(), "loc-kept", "", "a feature", wait);
            let refuse = |_: &Here| Err::<(), _>(told(Trouble::Refused, "no"));
            let health = || storage.health("loc-kept").state;
            let fine = || matches!(health(), State::Ok | State::NeverUsed);
            let here = k.place().unwrap();
            k.ask(&here, |_| false, |h| h.reach_once()).unwrap();
            assert!(here.is_reached() && health() == State::Ok);
            k.ask(
                &here,
                |_| false,
                |h| {
                    listed(&storage, &d.join("two"));
                    refuse(h)
                },
            )
            .unwrap_err();
            assert!(fine());
            assert!(!here.is_reached() && k.opened().is_none());
            let here = k.place().unwrap();
            // The caller's own, a path that is none, a removal not allowed: neither.
            k.ask(&here, |_| true, refuse).unwrap_err();
            k.ask(&here, |_| false, |h| h.size("../x")).unwrap_err();
            assert!(removal_only(&told(Trouble::Refused, "locked")));
            assert!(fine());
            k.ask(&here, |_| false, refuse).unwrap_err();
            assert_eq!(health(), State::Refused);
            k.ask(&here, |_| false, |h| h.reach_once()).unwrap();
            assert_eq!(health(), State::Ok);
            // Stopped: nothing is opened again, and that is no outage.
            k.halt();
            assert!(k.place().is_err() && fine());
            listed(&storage, &d.join("one"));
        }
    }
}
