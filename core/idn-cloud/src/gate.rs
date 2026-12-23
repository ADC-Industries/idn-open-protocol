//! A copy and a restore never at the same time ([`Gate`]): one of a runner
//! ([`crate::Runner`]), shared by its copies (one being replaced too) and its restores. A
//! copy of a folder asks before it reads anything there ([`Gate::copy`]); a restore holds
//! the copies ([`Gate::hold`]) and waits until none reads. Both are looked at under one
//! lock: a copy about to run is one that runs.

use idn_common::sync::LockOk as _;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Default)]
struct State {
    /// Restores holding the copies.
    holds: usize,
    /// Folders being copied.
    copying: usize,
}

/// Between a runner's copies and its restores.
#[derive(Default)]
pub struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}

impl Gate {
    /// The copies held until what it gives is dropped: one under way ends at its next look
    /// ([`Hold::idle`] says when), none begins.
    pub fn hold(self: &Arc<Self>) -> Hold {
        self.state.lock_ok().holds += 1;
        self.changed.notify_all();
        Hold(self.clone())
    }

    /// Whether the copies are held.
    pub fn held(&self) -> bool {
        self.state.lock_ok().holds > 0
    }

    /// A folder's copy begins, and lasts until what it gives is dropped; `None` while the
    /// copies are held.
    pub(crate) fn copy(self: &Arc<Self>) -> Option<Copying> {
        let mut s = self.state.lock_ok();
        if s.holds > 0 {
            return None;
        }
        s.copying += 1;
        Some(Copying(self.clone()))
    }

    /// Waits while the copies are held, `most` at most.
    pub(crate) fn wait_free(&self, most: Duration) {
        let s = self.state.lock_ok();
        let _ = self
            .changed
            .wait_timeout_while(s, most, |s| s.holds > 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// The copies held ([`Gate::hold`]).
pub struct Hold(Arc<Gate>);

impl Hold {
    /// Waits until no folder is being copied, `most` at most: whether none is.
    pub fn idle(&self, most: Duration) -> bool {
        let s = self.0.state.lock_ok();
        let (s, _) = self
            .0
            .changed
            .wait_timeout_while(s, most, |s| s.copying > 0)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        s.copying == 0
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        self.0.state.lock_ok().holds -= 1;
        self.0.changed.notify_all();
    }
}

/// A folder being copied ([`Gate::copy`]).
pub(crate) struct Copying(Arc<Gate>);

impl Drop for Copying {
    fn drop(&mut self) {
        self.0.state.lock_ok().copying -= 1;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_about_to_run_is_waited_for_and_none_begins_while_held() {
        let g = Arc::new(Gate::default());
        let copying = g.copy().expect("nothing holds it");
        let hold = g.hold();
        assert!(!hold.idle(Duration::from_millis(1)));
        assert!(g.copy().is_none());
        drop(copying);
        assert!(hold.idle(Duration::ZERO));
        // Two holds: free once both are gone.
        let second = g.hold();
        drop(hold);
        assert!(g.held() && g.copy().is_none());
        drop(second);
        g.wait_free(Duration::from_secs(5));
        assert!(!g.held() && g.copy().is_some());
    }
}
