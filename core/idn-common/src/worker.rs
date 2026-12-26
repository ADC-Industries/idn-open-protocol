//! A thread owned by a value: started with a stop flag, stopped and waited for when the
//! value is dropped (or [`Worker::stop`]). What three dozen types had each written out
//! (a flag, an `Option<JoinHandle>`, a `Drop` setting one and joining the other).

use crate::sync::LockOk as _;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// A running thread and its stop flag; the thread checks the flag and returns once set.
#[derive(Debug)]
pub struct Worker {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts `f` on a thread named `name`, given its stop flag.
    pub fn spawn(
        name: &str,
        f: impl FnOnce(Arc<AtomicBool>) + Send + 'static,
    ) -> io::Result<Worker> {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || f(s))?;
        Ok(Worker {
            stop,
            thread: Some(thread),
        })
    }

    /// A worker for a thread already started with `stop` as its flag.
    pub fn from_parts(stop: Arc<AtomicBool>, thread: JoinHandle<()>) -> Worker {
        Worker {
            stop,
            thread: Some(thread),
        }
    }

    /// Whether it has been told to stop.
    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Whether its thread has returned.
    pub fn finished(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Tells it to stop and waits for its thread (not when called on that thread itself,
    /// where waiting would never end: it then ends by itself once it sees the flag).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take()
            && t.thread().id() != std::thread::current().id()
        {
            let _ = t.join();
        }
    }

    /// As [`stop`](Self::stop), waiting at most `limit` ([`join_within`]): a thread still
    /// in a call that doesn't return is left to end on its own. Whether it ended.
    pub fn stop_within(&mut self, limit: Duration) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        match self.thread.take() {
            Some(t) if t.thread().id() != std::thread::current().id() => join_within(t, limit),
            Some(_) => false,
            None => true,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Takes the thread out of `slot` and waits for its end, with the lock free again while it
/// waits (`if let Some(t) = slot.lock().take() { t.join() }` holds it to the end of the
/// block: a thread that takes the same lock before it ends would never end). Not waited
/// for on that thread itself; nothing to do when it was taken before.
pub fn join_taken<T>(slot: &Mutex<Option<JoinHandle<T>>>) {
    let t = slot.lock_ok().take();
    if let Some(t) = t
        && t.thread().id() != std::thread::current().id()
    {
        let _ = t.join();
    }
}

/// Waits at most `limit` for a thread to end, then leaves it to end on its own: a drop
/// must not hang the application while a thread sits in a connect, a device's read or a
/// blocked write to a half-dead peer (it notices its stop flag afterwards). Whether it
/// ended.
pub fn join_within<T>(t: JoinHandle<T>, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while !t.is_finished() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let ended = t.is_finished();
    if ended {
        let _ = t.join();
    }
    ended
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_that_doesnt_end_is_left_after_the_limit() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || wait.recv().is_err());
        let t0 = Instant::now();
        assert!(!join_within(t, Duration::from_millis(30)));
        assert!(t0.elapsed() >= Duration::from_millis(30));
        drop(go);
        assert!(join_within(
            std::thread::spawn(|| 1),
            Duration::from_secs(20)
        ));
    }

    /// A worker in a call that doesn't return holds neither the stop nor the drop after it.
    #[test]
    fn a_worker_is_waited_for_within_the_limit() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mut w = Worker::spawn("worker-hung", move |_| {
            let _ = wait.recv();
        })
        .unwrap();
        assert!(!w.stop_within(Duration::from_millis(30)));
        assert!(w.stopping());
        drop(w);
        drop(go);
        let mut w = Worker::spawn("worker-quick", |_| {}).unwrap();
        assert!(w.stop_within(Duration::from_secs(20)));
    }

    /// The slot's lock is free while its thread is waited for: here the thread takes it
    /// before it ends.
    #[test]
    fn a_taken_thread_is_joined_with_its_lock_free() {
        let slot = Arc::new(Mutex::new(None::<JoinHandle<()>>));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (s, ended) = (slot.clone(), Arc::new(AtomicBool::new(false)));
        let e = ended.clone();
        *slot.lock_ok() = Some(std::thread::spawn(move || {
            let _ = wait.recv();
            // (Until the one who waits for this thread has taken it out.)
            while s.lock_ok().is_some() {
                std::thread::sleep(Duration::from_millis(1));
            }
            e.store(true, Ordering::Relaxed);
        }));
        let s = slot.clone();
        let joiner = std::thread::spawn(move || join_taken(&s));
        drop(go);
        assert!(join_within(joiner, Duration::from_secs(20)));
        assert!(ended.load(Ordering::Relaxed), "waited for");
        // Taken before: nothing to wait for.
        join_taken(&slot);
    }

    /// On the thread itself it is let go, not waited for.
    #[test]
    fn a_thread_doesnt_join_itself() {
        let slot = Arc::new(Mutex::new(None::<JoinHandle<()>>));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (done, over) = std::sync::mpsc::channel();
        let s = slot.clone();
        let t = std::thread::spawn(move || {
            let _ = wait.recv();
            join_taken(&s);
            let _ = done.send(());
        });
        *slot.lock_ok() = Some(t);
        drop(go);
        assert!(over.recv_timeout(Duration::from_secs(20)).is_ok());
        assert!(slot.lock_ok().is_none());
    }

    #[test]
    fn stops_and_joins_on_drop() {
        let ran = Arc::new(AtomicBool::new(false));
        let r = ran.clone();
        let w = Worker::spawn("worker-test", move |stop| {
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
            r.store(true, Ordering::Relaxed);
        })
        .unwrap();
        assert!(!w.finished() && !w.stopping());
        drop(w);
        assert!(
            ran.load(Ordering::Relaxed),
            "the thread ran to its end before drop returned"
        );
    }
}
