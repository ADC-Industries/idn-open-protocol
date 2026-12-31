//! [`LibraryServer`](super::LibraryServer)'s state, grouped by the work it is for.

use super::uploads::Upload;
use super::{Entry, Holds, KeptMeta, Prober, RESCAN_EVERY, SAVE_EVERY};
use crate::proxy::make::{Copies, ThumbMaker};
use idn_common::sync::LockOk as _;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What other machines send in: uploads, the recordings' edit lists they hold open, and
/// files put into recordings.
pub(super) struct Inbound {
    pub(super) uploads: Mutex<BTreeMap<String, Upload>>,
    /// The edit lists of recordings open on other machines: by recording's id and list's
    /// name, the machine (its key's fingerprint, its name) and when it last said so.
    pub(super) holds: Mutex<Holds>,
    /// One file put into a recording at a time.
    pub(super) put_turn: Mutex<()>,
}

/// What is known of the files beyond the index: the host's prober and its facts, and the
/// facts [`crate::read_meta`] reads.
pub(crate) struct Known {
    pub(crate) prober: Mutex<Option<Prober>>,
    /// Facts the prober gave, by id: (size, mtime, facts), kept in `facts.json`.
    pub(crate) facts: Mutex<BTreeMap<String, (u64, u64, Value)>>,
    /// IDN Data's facts ([`crate::read_meta`]) as last read, with their file's stamp then
    /// (`None`: no file): read again only once the file changed (read
    /// and parsed whole for every catalog and every item asked for).
    pub(super) meta: Mutex<Option<KeptMeta>>,
}

/// A file as it was when it couldn't be read: its library path, size and time. What is
/// remembered of it counts for the item only while its file is that one: a file renamed just
/// before it was read is read at its new place at once.
#[derive(Clone)]
pub(super) struct FileThen {
    pub(super) path: String,
    pub(super) at: (u64, u64),
}

impl FileThen {
    pub(super) fn of(e: &Entry) -> FileThen {
        FileThen {
            path: e.path.clone(),
            at: (e.size, e.mtime),
        }
    }

    /// Whether item `e`'s file is still that one.
    pub(super) fn is(&self, e: &Entry) -> bool {
        self.path == e.path && self.at == (e.size, e.mtime)
    }
}

/// The background work: its stop, its threads, and what it changed and hasn't written.
pub(crate) struct Work {
    pub(crate) stop: Arc<AtomicBool>,
    pub(super) worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// The thread that follows the shares whose index is kept on them
    /// ([`background::follow`](super::background::follow)), and whether something was saved
    /// that they may not have yet.
    pub(super) follower: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) shares_due: AtomicBool,
    /// The thread that reads the files for their ends and SHA-256s, whether it has files to
    /// read now, and those that couldn't be read, by item: which file, and when.
    pub(super) hasher: Mutex<Option<std::thread::JoinHandle<()>>>,
    pub(super) hashing: AtomicBool,
    pub(super) hash_failed: Mutex<BTreeMap<String, (FileThen, Instant)>>,
    /// The index or the facts changed in the background and aren't written yet; and
    /// when they last were.
    pub(super) index_dirty: AtomicBool,
    pub(super) facts_dirty: AtomicBool,
    /// Goes up when the index or the facts change ([`Pass`]).
    changes: AtomicU64,
    pub(super) saved_at: Mutex<Instant>,
    /// Why the index's last write failed (`None`: it didn't), said in the log once.
    pub(super) save_error: Mutex<Option<String>>,
    /// Why the library's folder can't be looked at again now, said in the log once.
    pub(super) folder_error: Mutex<Option<String>>,
}

impl Work {
    pub(super) fn new(stop: Arc<AtomicBool>) -> Work {
        Work {
            stop,
            worker: Mutex::new(None),
            follower: Mutex::new(None),
            shares_due: AtomicBool::new(false),
            hasher: Mutex::new(None),
            hashing: AtomicBool::new(true),
            hash_failed: Mutex::new(BTreeMap::new()),
            index_dirty: AtomicBool::new(false),
            facts_dirty: AtomicBool::new(false),
            changes: AtomicU64::new(0),
            saved_at: Mutex::new(Instant::now()),
            save_error: Mutex::new(None),
            folder_error: Mutex::new(None),
        }
    }

    /// The index changed, or what is done with its items: they are to be looked through.
    pub(super) fn changed(&self) {
        self.changes.fetch_add(1, Ordering::Relaxed);
    }

    /// The facts changed: to be written, and the items to be looked through.
    pub(super) fn facts_changed(&self) {
        self.facts_dirty.store(true, Ordering::Relaxed);
        self.changed();
    }

    /// How often anything changed so far.
    pub(super) fn changes(&self) -> u64 {
        self.changes.load(Ordering::Relaxed)
    }
}

/// How often all items are looked through for work though nothing said that they changed: a
/// file whose wait is over, facts another program wrote.
const PASS_EVERY: Duration = Duration::from_secs(5);

/// When a thread last looked through all items and found nothing to do. (Each did so twice a
/// second, for as long as the library was open.)
#[derive(Default)]
pub(super) struct Pass(Option<(u64, Instant)>);

impl Pass {
    /// Whether there may be something to do, [`Work::changes`] being at `changes`.
    pub(super) fn due(&self, changes: u64) -> bool {
        self.0
            .is_none_or(|(seen, at)| seen != changes || at.elapsed() >= PASS_EVERY)
    }

    /// Nothing found to do; `changes` as it was before the items were looked through.
    pub(super) fn done(&mut self, changes: u64) {
        self.0 = Some((changes, Instant::now()));
    }
}

/// How long one who asks for a look at the folder waits for one under way, before looking
/// beside it: it may be held up by a share that doesn't answer.
const LOOK_WAIT: Duration = Duration::from_secs(30);
/// A look that took less than this is had anew each time.
const LOOK_QUICK: Duration = Duration::from_millis(50);
/// The longest a look counts as one that has just ended.
const LOOK_FRESH: Duration = Duration::from_secs(5);
/// How long the library rests between two looks of its own, at least: this many times as long
/// as the last one took, up to [`LOOK_REST_MOST`].
const LOOK_REST: u32 = 10;
const LOOK_REST_MOST: Duration = Duration::from_secs(600);

/// How long the library rests after a look of its own that took `took`.
pub(super) fn look_rest(took: Duration) -> Duration {
    RESCAN_EVERY.max((took * LOOK_REST).min(LOOK_REST_MOST))
}

/// The looks at the library's folder, one at a time.
#[derive(Default)]
pub(super) struct Looks {
    now: Mutex<LooksNow>,
    ended: Condvar,
}

#[derive(Default)]
struct LooksNow {
    /// How many were begun, and how many are under way.
    begun: u64,
    running: u32,
    /// The number of the newest one that ended, whether it changed anything, when it ended
    /// and how long it took.
    done: u64,
    changed: bool,
    last: Option<(Instant, Duration)>,
}

impl LooksNow {
    /// Whether one has just ended: up to ten times as long ago as it took.
    fn fresh(&self) -> bool {
        self.last.is_some_and(|(at, took)| {
            took >= LOOK_QUICK && at.elapsed() < (took * LOOK_REST).min(LOOK_FRESH)
        })
    }
}

/// A look under way: over when dropped.
struct Looking<'a> {
    looks: &'a Looks,
    number: u64,
    began: Instant,
    /// Whether it changed anything; `None`: it didn't come to its end.
    changed: Option<bool>,
}

impl Drop for Looking<'_> {
    fn drop(&mut self) {
        let mut now = self.looks.now.lock_ok();
        now.running -= 1;
        if let Some(changed) = self.changed
            && self.number > now.done
        {
            (now.done, now.changed) = (self.number, changed);
            now.last = Some((Instant::now(), self.began.elapsed()));
        }
        drop(now);
        self.looks.ended.notify_all();
    }
}

impl Looks {
    /// `look` done, which says whether it changed anything; or another's waited for that
    /// begins from now on, which sees all that is there now. `recent`: one that has just
    /// ended will do ([`LooksNow::fresh`]).
    pub(super) fn look(&self, recent: bool, look: impl FnOnce() -> bool) -> bool {
        let mut now = self.now.lock_ok();
        let wanted = now.begun + 1;
        let until = Instant::now() + LOOK_WAIT;
        loop {
            if now.done >= wanted || (recent && now.fresh()) {
                return now.changed;
            }
            let left = until.saturating_duration_since(Instant::now());
            if now.running == 0 || left.is_zero() {
                break;
            }
            now = self
                .ended
                .wait_timeout(now, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        now.begun += 1;
        now.running += 1;
        let mut looking = Looking {
            looks: self,
            number: now.begun,
            began: Instant::now(),
            changed: None,
        };
        drop(now);
        let changed = look();
        looking.changed = Some(changed);
        changed
    }
}

/// How long the facts wait to be written while files are still being read, by the size of
/// their file (`bytes`): it is written whole. (A large library's was, every
/// [`SAVE_EVERY`] for hours, as its files were probed.)
pub(super) fn facts_wait(bytes: usize) -> Duration {
    const MOST: Duration = Duration::from_secs(60);
    /// A second more for each of these.
    const BYTES: u64 = 100_000;
    (SAVE_EVERY + Duration::from_secs(bytes as u64 / BYTES)).min(MOST)
}

/// Preview copies made here.
pub(super) struct PreviewCopies {
    /// Preview copies made here
    /// ([`make_previews`](super::LibraryServer::make_previews)): the videos to look at
    /// (from the first time it is turned on), whether it is on, the plan to be made again
    /// (the settings changed), why none can be made, and its thread.
    pub(super) copies: OnceLock<Arc<Copies>>,
    pub(super) previews_on: AtomicBool,
    pub(super) previews_replan: AtomicBool,
    pub(super) previews_waiting: Mutex<Option<String>>,
    pub(super) previews_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Thumbnails made here.
pub(super) struct Thumbs {
    /// Thumbnails made here
    /// ([`make_thumbnails`](super::LibraryServer::make_thumbnails)): whether it is on,
    /// whether it has been in this run (`idn.library.thumb` answered here), whether it is
    /// to be looked at again now that they can be made, why none can be, and a stand-in for
    /// what makes them (tests).
    pub(super) thumbs_on: AtomicBool,
    pub(super) thumbs_served: AtomicBool,
    pub(super) thumbs_recheck: AtomicBool,
    pub(super) thumbs_waiting: Mutex<Option<String>>,
    pub(super) thumb_maker: Mutex<Option<ThumbMaker>>,
}

/// Play links served here.
pub(super) struct PlayLinks {
    /// Play links served here ([`serve_links`](super::LibraryServer::serve_links)), and
    /// their server's thread.
    pub(super) links: Mutex<Option<Arc<crate::links::Links>>>,
    pub(super) links_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    /// Many who ask for a look while one is under way have one look between them, begun after
    /// they asked; one that comes to no end serves nobody.
    #[test]
    fn looks_asked_for_at_once_are_one_look() {
        let looks = &Looks::default();
        let count = &AtomicU32::new(0);
        let (go, held) = std::sync::mpsc::channel::<()>();
        std::thread::scope(|t| {
            let first = t.spawn(move || {
                looks.look(false, || {
                    count.fetch_add(1, Ordering::SeqCst);
                    let _ = held.recv();
                    false
                })
            });
            while count.load(Ordering::SeqCst) == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            let others: Vec<_> = (0..5)
                .map(|_| {
                    t.spawn(move || {
                        looks.look(false, || {
                            count.fetch_add(1, Ordering::SeqCst);
                            // (The others are all waiting by its end.)
                            std::thread::sleep(Duration::from_millis(200));
                            true
                        })
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(200));
            go.send(()).unwrap();
            assert!(!first.join().unwrap());
            for o in others {
                assert!(o.join().unwrap(), "told what the look they had found");
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // The next one asked for is a look of its own.
        looks.look(false, || {
            count.fetch_add(1, Ordering::SeqCst);
            false
        });
        assert_eq!(count.load(Ordering::SeqCst), 3);
        let fault = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            looks.look(false, || panic!("a fault"))
        }));
        assert!(fault.is_err());
        assert!(looks.look(false, || true), "looked again after it");
    }

    /// One that has just ended is good enough for who says so, where a look takes long.
    #[test]
    fn a_look_just_ended_is_used_where_looks_take_long() {
        let looks = Looks::default();
        let ended = |took: Duration| {
            looks.now.lock_ok().last = Some((Instant::now(), took));
        };
        ended(Duration::from_secs(20));
        assert!(!looks.look(true, || panic!("one has just ended")));
        assert!(looks.look(false, || true), "asked for anew all the same");
        ended(Duration::from_millis(10));
        assert!(looks.look(true, || true), "a quick one is had anew");
    }

    #[test]
    fn long_looks_and_large_files_come_less_often() {
        let s = Duration::from_secs;
        assert_eq!(look_rest(Duration::from_millis(80)), RESCAN_EVERY);
        assert_eq!(look_rest(s(25)), s(250));
        assert_eq!(look_rest(s(3600)), LOOK_REST_MOST);
        assert_eq!(facts_wait(0), SAVE_EVERY);
        assert_eq!(facts_wait(2_500_000), s(30));
        assert_eq!(facts_wait(50_000_000), s(60));
    }

    /// Items are looked through again once something changed, or changed while they were.
    #[test]
    fn a_change_makes_a_pass_due() {
        let work = Work::new(Arc::default());
        let mut pass = Pass::default();
        assert!(pass.due(work.changes()));
        let before = work.changes();
        pass.done(before);
        assert!(!pass.due(work.changes()));
        work.facts_changed();
        assert!(pass.due(work.changes()));
        // (Changed after it began: not missed.)
        let before = work.changes();
        work.changed();
        pass.done(before);
        assert!(pass.due(work.changes()));
    }
}
