//! Turns taken by recording folder: changes of one recording's files one at a time, and a
//! disk that hangs under one recording holds up no other.

use idn_common::sync::LockOk as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

/// A lock for each recording folder in use.
pub(crate) struct Turns(Mutex<Vec<(PathBuf, Weak<Mutex<()>>)>>);

impl Turns {
    pub(crate) const fn new() -> Turns {
        Turns(Mutex::new(Vec::new()))
    }

    /// The lock of the recording in `dir`, however its folder is named: to be held over one
    /// change of its files.
    pub(crate) fn of(&self, dir: &Path) -> Arc<Mutex<()>> {
        let dir = super::recorder::canonical(dir);
        let mut all = self.0.lock_ok();
        all.retain(|(_, l)| l.strong_count() > 0);
        if let Some(l) = all
            .iter()
            .find(|(d, _)| *d == dir)
            .and_then(|(_, l)| l.upgrade())
        {
            return l;
        }
        let l = Arc::new(Mutex::new(()));
        all.push((dir, Arc::downgrade(&l)));
        l
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One recording's changes take turns; another's don't wait for them.
    #[test]
    fn each_recording_has_its_own_turn() {
        let t = Turns::new();
        let (a, b) = (Path::new("/none/a"), Path::new("/none/b"));
        let one = t.of(a);
        let held = one.lock_ok();
        assert!(t.of(a).try_lock().is_err());
        assert!(t.of(b).try_lock().is_ok());
        drop(held);
        assert!(t.of(a).try_lock().is_ok());
        drop(one);
        // (Those no longer in use are let go of.)
        let _c = t.of(b);
        assert_eq!(t.0.lock_ok().len(), 1);
    }
}
