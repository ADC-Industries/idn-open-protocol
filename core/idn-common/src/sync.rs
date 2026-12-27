//! Locks that a panic elsewhere doesn't take down with it. A thread that panics while it
//! holds a `Mutex` leaves it "poisoned", and `lock().unwrap()` then panicked in every
//! other thread that touched it after: one bug in a status report took a whole Node (or a
//! desk, a switcher) down mid-service. These take the lock anyway; the panic itself is
//! still reported where it happened (the crash report, idn-node.md §N.16).

use std::sync::{
    Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
};

pub mod boost;
pub use boost::{BoostGuard, BoostMutex};

/// `lock`, `read` and `write` that go on past a poisoned lock.
pub trait LockOk<T: ?Sized> {
    /// The guard, as `lock().unwrap()` gave it, also after a panic elsewhere.
    fn lock_ok(&self) -> MutexGuard<'_, T>;
    /// `try_lock().ok()`, except that a poisoned lock is taken (`try_lock` called it
    /// "busy" for ever: an audio thread skipping every block). `None` only while another
    /// thread holds it.
    fn try_lock_ok(&self) -> Option<MutexGuard<'_, T>>;
}

impl<T: ?Sized> LockOk<T> for Mutex<T> {
    fn lock_ok(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn try_lock_ok(&self) -> Option<MutexGuard<'_, T>> {
        match self.try_lock() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

/// [`LockOk`] for a `RwLock`.
pub trait RwLockOk<T: ?Sized> {
    /// `read().unwrap()`, also after a panic elsewhere.
    fn read_ok(&self) -> RwLockReadGuard<'_, T>;
    /// `write().unwrap()`, also after a panic elsewhere.
    fn write_ok(&self) -> RwLockWriteGuard<'_, T>;
}

impl<T: ?Sized> RwLockOk<T> for RwLock<T> {
    fn read_ok(&self) -> RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(PoisonError::into_inner)
    }
    fn write_ok(&self) -> RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A condition variable's waits that go on after a panic elsewhere (as [`LockOk`]): the
/// guard back, never a panic for a poisoned lock.
pub trait CondvarOk {
    fn wait_ok<'a, T>(&self, g: MutexGuard<'a, T>) -> MutexGuard<'a, T>;
    fn wait_timeout_ok<'a, T>(
        &self,
        g: MutexGuard<'a, T>,
        d: std::time::Duration,
    ) -> (MutexGuard<'a, T>, bool);
    fn wait_timeout_while_ok<'a, T, F: FnMut(&mut T) -> bool>(
        &self,
        g: MutexGuard<'a, T>,
        d: std::time::Duration,
        f: F,
    ) -> (MutexGuard<'a, T>, bool);
}

impl CondvarOk for std::sync::Condvar {
    fn wait_ok<'a, T>(&self, g: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        self.wait(g).unwrap_or_else(|e| e.into_inner())
    }
    /// (guard, timed out)
    fn wait_timeout_ok<'a, T>(
        &self,
        g: MutexGuard<'a, T>,
        d: std::time::Duration,
    ) -> (MutexGuard<'a, T>, bool) {
        let (g, r) = self.wait_timeout(g, d).unwrap_or_else(|e| e.into_inner());
        (g, r.timed_out())
    }
    /// (guard, timed out)
    fn wait_timeout_while_ok<'a, T, F: FnMut(&mut T) -> bool>(
        &self,
        g: MutexGuard<'a, T>,
        d: std::time::Duration,
        f: F,
    ) -> (MutexGuard<'a, T>, bool) {
        let (g, r) = self
            .wait_timeout_while(g, d, f)
            .unwrap_or_else(|e| e.into_inner());
        (g, r.timed_out())
    }
}

/// A number that goes up with every change, and a wait for the next: what long polls and
/// push channels watch (`?since=N` answered when the state moves past `N`). One copy of
/// the `Mutex<u64>` + `Condvar` pair four services had each written out; poison-tolerant
/// as [`LockOk`], so a panic in one handler doesn't stop every poll after it.
#[derive(Debug, Default)]
pub struct Version {
    n: Mutex<u64>,
    changed: std::sync::Condvar,
}

impl Version {
    /// At 0.
    pub fn new() -> Version {
        Version::default()
    }

    /// At `n`: a state that starts at 1, so a first poll with `since=0` is answered at
    /// once.
    pub fn at(n: u64) -> Version {
        Version {
            n: Mutex::new(n),
            changed: std::sync::Condvar::new(),
        }
    }

    /// One change more: the new value, and every waiter woken.
    pub fn bump(&self) -> u64 {
        let mut g = self.n.lock_ok();
        *g += 1;
        let v = *g;
        drop(g);
        self.changed.notify_all();
        v
    }

    /// The value now.
    pub fn current(&self) -> u64 {
        *self.n.lock_ok()
    }

    /// Waits up to `timeout` for the value to pass `seen`; the value then (still `seen`,
    /// or below it, when nothing changed in time).
    pub fn wait_past(&self, seen: u64, timeout: std::time::Duration) -> u64 {
        let g = self.n.lock_ok();
        let (g, _) = self
            .changed
            .wait_timeout_while_ok(g, timeout, |v| *v <= seen);
        *g
    }
}

#[cfg(test)]
mod tests {
    /// A wait goes on after another thread panicked holding the lock.
    #[test]
    fn condvar_waits_survive_a_poisoned_lock() {
        use super::CondvarOk;
        let m = std::sync::Arc::new(std::sync::Mutex::new(0u32));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poisoning on purpose");
        })
        .join();
        assert!(m.is_poisoned());
        let cv = std::sync::Condvar::new();
        let g = super::LockOk::lock_ok(&*m);
        let (g, timed_out) =
            cv.wait_timeout_while_ok(g, std::time::Duration::from_millis(10), |v| *v == 0);
        assert!(timed_out);
        let (_g, timed_out) = cv.wait_timeout_ok(g, std::time::Duration::from_millis(1));
        assert!(timed_out);
    }

    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_panic_holding_the_lock_doesnt_spread() {
        let m = Arc::new(Mutex::new(1));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock_ok();
            panic!("a bug while holding it");
        })
        .join();
        assert!(m.is_poisoned());
        *m.lock_ok() += 1;
        assert_eq!(*m.lock_ok(), 2);
        assert_eq!(m.try_lock_ok().map(|g| *g), Some(2), "poisoned is not busy");
        let g = m.lock_ok();
        assert!(m.try_lock_ok().is_none(), "held is busy");
        drop(g);
        let r = RwLock::new(5);
        assert_eq!(*r.read_ok(), 5);
        *r.write_ok() = 6;
        assert_eq!(*r.read_ok(), 6);
    }

    #[test]
    fn version_wakes_a_waiter_and_times_out_without_a_change() {
        use std::time::{Duration, Instant};
        let v = Arc::new(Version::new());
        assert_eq!(v.current(), 0);
        let t = Instant::now();
        assert_eq!(v.wait_past(0, Duration::from_millis(20)), 0);
        assert!(t.elapsed() >= Duration::from_millis(20));
        assert_eq!(v.bump(), 1);
        // Already past: back at once.
        assert_eq!(v.wait_past(0, Duration::from_secs(10)), 1);
        let v2 = v.clone();
        let waiter = std::thread::spawn(move || v2.wait_past(1, Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        v.bump();
        assert_eq!(waiter.join().unwrap(), 2);
        assert_eq!(v.current(), 2);
        assert_eq!(Version::at(1).wait_past(0, Duration::from_secs(10)), 1);
    }

    #[test]
    fn version_goes_on_after_a_panic_holding_it() {
        let v = Arc::new(Version::new());
        let v2 = v.clone();
        let _ = std::thread::spawn(move || {
            let _g = v2.n.lock_ok();
            panic!("poisoning on purpose");
        })
        .join();
        assert_eq!(v.bump(), 1);
        assert_eq!(v.wait_past(0, std::time::Duration::from_millis(1)), 1);
    }
}
