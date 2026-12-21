//! The segments made, kept on the library's disk, and the coding that makes them.
//!
//! - **Kept**: each segment a file of its own in the library's [`META_DIR`]
//!   ([`super::CACHE_DIR`]), named by what it is (the recording's version, the track, the
//!   index), so it is made once whoever asks. Its time is set again at each use: the least
//!   lately used go first once the folder holds more than its size allows (down to nine
//!   tenths of it), and any unused for the settings' days go at the next look.
//! - **Once**: two asks for a segment being made wait for the one coding.
//! - **At most so many at once**: the coding runs on a few threads of its own, below
//!   normal priority (at most the settings' `encodes`, ended when idle); what is asked
//!   beyond waits its turn. The thread that asked (a link's connection) waits for its
//!   segment up to the settings' `wait_s`, and is then answered "busy".
//!
//! [`META_DIR`]: crate::META_DIR

use idn_common::sync::LockOk as _;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How long an idle coding thread waits for work before it ends.
const IDLE: Duration = Duration::from_secs(30);
/// The folder is looked at for old segments at most this often (and whenever it holds
/// more than its size allows).
const SWEEP_EVERY: Duration = Duration::from_secs(3600);
/// A kept segment's ending.
const EXT: &str = "opus";

/// What a segment's ask came to, other than its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Miss {
    /// Not made within the wait (the coding is busy): ask again shortly.
    Busy,
    /// It can't be made: why.
    Failed(String),
}

type Made = Result<Arc<Vec<u8>>, String>;

/// One segment being made, and those waiting for it.
#[derive(Default)]
struct Flight {
    done: Mutex<Option<Made>>,
    cv: Condvar,
}

impl Flight {
    fn finish(&self, r: Made) {
        *self.done.lock_ok() = Some(r);
        self.cv.notify_all();
    }

    fn wait(&self, wait: Duration) -> Result<Arc<Vec<u8>>, Miss> {
        let end = Instant::now() + wait;
        let mut g = self.done.lock_ok();
        loop {
            if let Some(r) = g.as_ref() {
                return r.clone().map_err(Miss::Failed);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Miss::Busy);
            }
            g = self
                .cv
                .wait_timeout(g, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// The limits the cache keeps to ([`super::PlaySettings`]'s).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    pub(crate) bytes: u64,
    pub(crate) days: u32,
}

/// The segments kept, and the coding.
pub(crate) struct Cache {
    dir: PathBuf,
    limits: Mutex<Limits>,
    /// The bytes the folder holds, once counted.
    held: Mutex<Option<u64>>,
    flights: Mutex<HashMap<String, Arc<Flight>>>,
    pub(crate) pool: Arc<Pool>,
    /// When the folder was last looked at for old segments (one look at a time).
    swept: Mutex<Option<Instant>>,
}

impl Cache {
    pub(crate) fn new(dir: PathBuf, limits: Limits, encodes: usize) -> Cache {
        Cache {
            dir,
            limits: Mutex::new(limits),
            held: Mutex::new(None),
            flights: Mutex::new(HashMap::new()),
            pool: Arc::new(Pool::new(encodes)),
            swept: Mutex::new(None),
        }
    }

    pub(crate) fn set_limits(&self, limits: Limits, encodes: usize) {
        *self.limits.lock_ok() = limits;
        self.pool.set_max(encodes);
    }

    fn path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.{EXT}"))
    }

    /// Segment `key` as kept, its time set to now (used now).
    fn kept(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        let p = self.path(key);
        let b = std::fs::read(&p).ok()?;
        if let Ok(f) = std::fs::File::options().write(true).open(&p) {
            let _ = f.set_modified(SystemTime::now());
        }
        Some(Arc::new(b))
    }

    /// Segment `key` (a plain name: letters, digits, `-`): as kept, or made by `make` on the
    /// coding's threads, once however many ask. Waits up to `wait` for it.
    pub(crate) fn get(
        self: &Arc<Self>,
        key: &str,
        wait: Duration,
        make: impl FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
    ) -> Result<Arc<Vec<u8>>, Miss> {
        if let Some(b) = self.kept(key) {
            return Ok(b);
        }
        let (flight, first) = {
            let mut f = self.flights.lock_ok();
            match f.get(key) {
                Some(x) => (x.clone(), false),
                None => {
                    // (Made and kept between the look above and this one.)
                    if let Some(b) = self.kept(key) {
                        return Ok(b);
                    }
                    let x = Arc::new(Flight::default());
                    f.insert(key.to_owned(), x.clone());
                    (x, true)
                }
            }
        };
        if first {
            let me = self.clone();
            let key = key.to_owned();
            let fl = flight.clone();
            self.pool.submit(Box::new(move |run: bool| {
                let r: Made = if run {
                    // (A panic in the coding is this segment's failure, not the thread's
                    // end with its askers left waiting.)
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(make)) {
                        Ok(r) => r.map(Arc::new),
                        Err(_) => Err("the segment's coding failed".into()),
                    }
                } else {
                    Err("the library is closing".into())
                };
                if let Ok(b) = &r {
                    me.keep(&key, b);
                }
                fl.finish(r);
                me.flights.lock_ok().remove(&key);
            }));
        }
        flight.wait(wait)
    }

    /// Segment `key` kept: written whole (a reader never sees half of one), the folder
    /// tidied when it holds more than its size allows or was last looked at long ago.
    fn keep(&self, key: &str, bytes: &[u8]) {
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        if let Err(e) = idn_common::fsutil::write_atomic(&self.path(key), bytes) {
            idn_open_protocol::log::log(&format!(
                "library: a recording's segment not kept on the disk: {e}"
            ));
            return;
        }
        let over = {
            let mut h = self.held.lock_ok();
            let now = match *h {
                Some(n) => n + bytes.len() as u64,
                None => folder_bytes(&self.dir),
            };
            *h = Some(now);
            now > self.limits.lock_ok().bytes
        };
        let due = self
            .swept
            .lock_ok()
            .is_none_or(|t| t.elapsed() >= SWEEP_EVERY);
        if over || due {
            self.sweep();
        }
    }

    /// The folder tidied now: segments unused for the days allowed removed, then the
    /// least lately used until it holds nine tenths of its size at most. (One look at a
    /// time: another asked meanwhile is left to this one.)
    pub(crate) fn sweep(&self) {
        let Some(mut swept) = self.swept.try_lock_ok() else {
            return;
        };
        *swept = Some(Instant::now());
        let limits = *self.limits.lock_ok();
        let old = Duration::from_secs(u64::from(limits.days) * 86_400);
        let now = SystemTime::now();
        let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if !m.is_file() {
                continue;
            }
            let t = m.modified().unwrap_or(now);
            if now.duration_since(t).is_ok_and(|age| age > old) {
                let _ = std::fs::remove_file(e.path());
                continue;
            }
            files.push((t, m.len(), e.path()));
        }
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if total > limits.bytes {
            let keep = limits.bytes / 10 * 9;
            files.sort_by_key(|f| f.0);
            for (_, len, p) in &files {
                if total <= keep {
                    break;
                }
                if std::fs::remove_file(p).is_ok() {
                    total -= len;
                }
            }
        }
        *self.held.lock_ok() = Some(total);
    }
}

/// The bytes of the files directly in `dir`.
fn folder_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// A job: run (`true`), or told it won't be (`false`: the library is closing).
pub(crate) type Job = Box<dyn FnOnce(bool) + Send>;

#[derive(Default)]
struct PoolState {
    jobs: VecDeque<Job>,
    threads: usize,
    idle: usize,
    max: usize,
    stop: bool,
}

/// The coding's threads: at most `max` at once, started as work comes, ended when idle.
pub(crate) struct Pool {
    state: Mutex<PoolState>,
    cv: Condvar,
}

impl Pool {
    pub(crate) fn new(max: usize) -> Pool {
        Pool {
            state: Mutex::new(PoolState {
                max: max.max(1),
                ..Default::default()
            }),
            cv: Condvar::new(),
        }
    }

    /// At most `max` threads from now (those over it end after their job).
    pub(crate) fn set_max(&self, max: usize) {
        self.state.lock_ok().max = max.max(1);
        self.cv.notify_all();
    }

    /// The threads running now.
    #[cfg(test)]
    pub(crate) fn threads(&self) -> usize {
        self.state.lock_ok().threads
    }

    /// `job` run on one of the threads, after those asked before it.
    pub(crate) fn submit(self: &Arc<Self>, job: Job) {
        let mut s = self.state.lock_ok();
        if s.stop {
            drop(s);
            job(false);
            return;
        }
        s.jobs.push_back(job);
        if s.idle > 0 || s.threads >= s.max {
            self.cv.notify_one();
            return;
        }
        s.threads += 1;
        let me = self.clone();
        let started = std::thread::Builder::new()
            .name("idn-library-play".into())
            .spawn(move || me.work());
        if let Err(e) = started {
            s.threads -= 1;
            drop(s);
            idn_open_protocol::log::log(&format!(
                "library: a thread to code a recording's segments: {e}"
            ));
        }
    }

    fn work(self: Arc<Self>) {
        // (Below normal priority: the machine's live sound and pictures come first.)
        idn_common::rt::background_this_thread();
        let mut s = self.state.lock_ok();
        loop {
            if s.stop || s.threads > s.max {
                break;
            }
            if let Some(j) = s.jobs.pop_front() {
                drop(s);
                j(true);
                s = self.state.lock_ok();
                continue;
            }
            s.idle += 1;
            let (g, t) = self
                .cv
                .wait_timeout(s, IDLE)
                .unwrap_or_else(|e| e.into_inner());
            s = g;
            s.idle -= 1;
            if t.timed_out() && s.jobs.is_empty() {
                break;
            }
        }
        s.threads -= 1;
    }

    /// No more coding: the threads end after their job, those waiting are told so.
    pub(crate) fn stop(&self) {
        let jobs = {
            let mut s = self.state.lock_ok();
            s.stop = true;
            std::mem::take(&mut s.jobs)
        };
        self.cv.notify_all();
        for j in jobs {
            j(false);
        }
    }
}
