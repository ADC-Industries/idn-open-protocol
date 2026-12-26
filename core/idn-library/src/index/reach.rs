//! Whether an indexed folder is there now: mounted, and answering.
//!
//! A share that isn't mounted leaves its empty mount point, on the disk under it: taken for
//! the share, all its items looked deleted, and what was put there was hidden once it was
//! mounted. A share that hangs holds whoever asks it anything, so it is asked on a thread of
//! its own ([`ask`]) and left alone until that answers. So is what reads or removes a share's
//! files where nothing may wait for it ([`within`]).

use super::*;
use idn_common::code::LIBRARY_FOLDER_AWAY;
use idn_common::sync::LockOk as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long an indexed folder may take to answer whether it is there.
pub(crate) const ANSWER_WAIT: Duration = Duration::from_secs(3);

/// A folder asked that hasn't answered yet.
struct Waited {
    /// When it was asked.
    at: Instant,
    /// The thread that waits for it.
    thread: JoinHandle<()>,
    /// What it answered, for whoever else asks meanwhile.
    said: Arc<OnceLock<Answer>>,
}

/// The folders asked that haven't answered yet: not asked again until that ends.
static ASKED: Mutex<BTreeMap<PathBuf, Waited>> = Mutex::new(BTreeMap::new());

/// The steps some work on a share has done ([`within`]), each a file or a folder read.
#[derive(Debug, Default)]
pub(crate) struct Steps {
    done: AtomicU64,
    given_up: AtomicBool,
}

impl Steps {
    /// One more done. Whether to go on (`false`: nobody waits for the rest).
    pub(crate) fn one(&self) -> bool {
        self.done.fetch_add(1, Ordering::Relaxed);
        !self.given_up.load(Ordering::Relaxed)
    }
}

/// The threads given up waiting for ([`within`]), by their share's folder: until one ends,
/// nothing more is asked of that share.
static LEFT: Mutex<BTreeMap<PathBuf, JoinHandle<()>>> = Mutex::new(BTreeMap::new());

/// Whether work on the share at `share` was given up waiting for, and still hangs.
fn left_hanging(share: &Path) -> bool {
    let mut left = LEFT.lock_ok();
    left.retain(|_, t| !t.is_finished());
    left.contains_key(share)
}

/// What `work` on the files of the share at `share` gives, done on a thread of its own: as long
/// as it takes while it goes on ([`Steps::one`]), given up (`None`) once it has done no step for
/// [`ANSWER_WAIT`] (twice that at most). Its thread is then left to end by itself, and the share
/// isn't touched until it has: one thread hangs for a share, not one for each look.
pub(crate) fn within<T: Send + 'static>(
    share: &Path,
    work: impl FnOnce(&Steps) -> T + Send + 'static,
) -> Option<T> {
    within_limit(share, ANSWER_WAIT, work)
}

/// [`within`], a step taking `limit` at most.
fn within_limit<T: Send + 'static>(
    share: &Path,
    limit: Duration,
    work: impl FnOnce(&Steps) -> T + Send + 'static,
) -> Option<T> {
    if left_hanging(share) {
        return None;
    }
    let steps = Arc::new(Steps::default());
    let (tx, rx) = std::sync::mpsc::channel();
    let of = steps.clone();
    let thread = std::thread::Builder::new()
        .name("idn-library-look".into())
        .spawn(move || {
            let _ = tx.send(work(&of));
        })
        .ok()?;
    let mut seen = 0;
    loop {
        match rx.recv_timeout(limit) {
            Ok(got) => return Some(got),
            // (It ended by a fault of its own.)
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {
                let done = steps.done.load(Ordering::Relaxed);
                if done == seen {
                    steps.given_up.store(true, Ordering::Relaxed);
                    LEFT.lock_ok().insert(share.to_owned(), thread);
                    return None;
                }
                seen = done;
            }
        }
    }
}

/// What an indexed folder asked whether it is there ([`ask`]) answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Nothing in time.
    Silent,
    /// Not there, or no longer on its mount ([`Root::mounted`]).
    NotMounted,
    /// There, with nothing in it: a share not mounted, when it had items.
    Empty,
    There,
}

impl Answer {
    fn of(root: &Root) -> Answer {
        if !root.mounted() {
            Answer::NotMounted
        } else if empty_dir(&root.path) {
            Answer::Empty
        } else {
            Answer::There
        }
    }
}

/// Why an indexed folder that answers is left as it is all the same ([`Index::out`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lost {
    pub(crate) why: String,
    /// Its own index is there and can't be read (`false`: it is there no more).
    pub(crate) damaged: bool,
}

impl Index {
    /// Why indexed folder `name` is out of reach now, not touched and its items kept as they
    /// are: it didn't answer when last asked, its own index is gone or can't be read, or it
    /// wasn't mounted when last asked.
    pub(crate) fn out(&self, name: &str) -> Option<String> {
        if self.silent.contains(name) || self.read_hangs(name) {
            return Some("it doesn't answer".into());
        }
        if let Some(l) = self.lost.get(name) {
            return Some(l.why.clone());
        }
        self.unmounted
            .contains(name)
            .then(|| NOT_MOUNTED.to_owned())
    }

    /// Refused while indexed folder `name` is [`out`](Self::out) of reach.
    pub(crate) fn root_in_reach(&self, name: &str) -> Result<(), String> {
        match (self.out(name), self.roots.get(name)) {
            (Some(why), Some(r)) => Err(r.away(name, &why)),
            _ => Ok(()),
        }
    }

    /// The indexed folder item `id` (here or in the trash) is in, by its name; `None`: it is
    /// in the library's own, or no item.
    pub(crate) fn root_of_item(&self, id: &str) -> Option<(String, Root)> {
        let id = self.resolve(id);
        let path = match self.items.get(id) {
            Some(e) => &e.path,
            None => &self.trash.get(id)?.entry.path,
        };
        let (n, _) = path.strip_prefix('@')?.split_once('/')?;
        Some((n.to_owned(), self.roots.get(n)?.clone()))
    }

    /// The indexed folders [`out`](Self::out) of reach.
    pub(crate) fn outs(&self) -> BTreeSet<String> {
        self.silent
            .iter()
            .chain(self.lost.keys())
            .chain(&self.unmounted)
            .cloned()
            .chain(self.hanging_reads())
            .collect()
    }

    /// What `look`, which asks the disk about the thing at library path `path`, says. For one
    /// in an indexed folder it is asked as [`within`] does; `None`: that folder is
    /// [`out`](Self::out) of reach, or doesn't answer.
    pub(crate) fn on_disk<T: Send + 'static>(
        &self,
        path: &str,
        look: impl FnOnce(&Steps) -> T + Send + 'static,
    ) -> Option<T> {
        let name = path
            .strip_prefix('@')
            .map(|r| r.split_once('/').map_or(r, |(n, _)| n));
        match name.and_then(|n| Some((n, self.roots.get(n)?))) {
            Some((n, _)) if self.out(n).is_some() => None,
            Some((_, r)) => within(&r.path, look),
            None => Some(look(&Steps::default())),
        }
    }

    /// Every indexed folder asked whether it is there. (For an index used alone: a library's
    /// server asks them with its index let go.)
    pub(super) fn ask_roots(&mut self) {
        let answers = ask(&self.roots);
        self.answered(&answers);
    }

    /// The indexed folders asked gave these `answers`: kept for [`out`](Self::out). Whether
    /// one is back.
    pub(crate) fn answered(&mut self, answers: &BTreeMap<String, Answer>) -> bool {
        let mut back = false;
        for (name, answer) in answers {
            if !self.roots.contains_key(name) {
                continue;
            }
            if *answer == Answer::Silent {
                if self.silent.insert(name.clone()) {
                    idn_open_protocol::log::log(&format!(
                        "library: the indexed folder {name} doesn't answer: its items are kept \
                         as they were until it does"
                    ));
                }
                continue;
            }
            back |= self.silent.remove(name);
            let gone = match answer {
                // (One with nothing in it is the share itself while it has no items.)
                Answer::Empty => self.has_items_in(name),
                a => *a == Answer::NotMounted,
            };
            // (Said nowhere, only looked at by some of the changes: the others were taken,
            // and lost when the program ended before the share was back.)
            if !gone {
                back |= self.unmounted.remove(name);
            } else if self.unmounted.insert(name.clone()) {
                idn_open_protocol::log::log(&format!(
                    "library: the indexed folder {name} isn't there now (its share not \
                     mounted?): its items are kept as they were until it is back"
                ));
            }
        }
        back
    }
}

/// Why an indexed folder that isn't on its mount, or has nothing in it any more, is out of
/// reach.
pub(crate) const NOT_MOUNTED: &str = "it isn't mounted";

impl Root {
    /// What a change in this indexed folder, `name`, is refused with while it is out of reach
    /// (`why`).
    pub(crate) fn away(&self, name: &str, why: &str) -> String {
        format!(
            "{LIBRARY_FOLDER_AWAY}: {name} ({}): {why}",
            self.path.display()
        )
    }

    /// Whether the folder is there now: not an empty one (a share not mounted leaves its
    /// mount point), and still on the mount it was on when it was indexed or last looked at.
    pub(crate) fn there(&self) -> bool {
        self.mounted() && !empty_dir(&self.path)
    }

    /// [`there`](Self::there), or a folder with nothing in it on the right mount.
    pub(crate) fn mounted(&self) -> bool {
        #[cfg(test)]
        hang::wait(&self.path);
        self.path.is_dir() && self.mount.as_deref().is_none_or(is_mount_point)
    }
}

/// The mount point the folder `path` is under (itself, or a folder above it), when that
/// isn't the system's own disk. `None` where that can't be told.
pub(crate) fn mount_of(path: &Path) -> Option<PathBuf> {
    let path = path.canonicalize().ok()?;
    path.ancestors()
        .find(|p| is_mount_point(p))
        .map(Path::to_owned)
}

/// Whether another disk or share than its parent folder's is at `path`. (`/` is not one
/// here.)
#[cfg(unix)]
fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    path.parent()
        .is_some_and(|up| dev(path).is_some() && dev(path) != dev(up))
}

/// (Not told on this system, where a share that is away has no folder at all.)
#[cfg(not(unix))]
fn is_mount_point(_path: &Path) -> bool {
    false
}

/// What each of the indexed folders `roots` answers within [`ANSWER_WAIT`] (all asked at
/// once): a silent one isn't to be touched now.
pub(crate) fn ask(roots: &BTreeMap<String, Root>) -> BTreeMap<String, Answer> {
    ask_within(roots, ANSWER_WAIT, Answer::of)
}

/// [`ask`], each folder asked by `how`, within `limit`.
fn ask_within(
    roots: &BTreeMap<String, Root>,
    limit: Duration,
    how: fn(&Root) -> Answer,
) -> BTreeMap<String, Answer> {
    let end = Instant::now() + limit;
    let mut out = BTreeMap::new();
    let (mut waits, mut again) = (Vec::new(), Vec::new());
    for (name, root) in roots {
        if left_hanging(&root.path) {
            out.insert(name.clone(), Answer::Silent);
            continue;
        }
        let mut asked = ASKED.lock_ok();
        if let Some(w) = asked.get(&root.path)
            && !w.thread.is_finished()
        {
            // (Asked a moment ago for another look: it may answer yet.)
            again.push((name, root, w.at + limit, w.said.clone()));
            continue;
        }
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let said = Arc::new(OnceLock::new());
        let (of, to) = (root.clone(), said.clone());
        let thread = std::thread::Builder::new()
            .name("idn-library-ask".into())
            .spawn(move || {
                let _ = to.set(how(&of));
                drop(tx);
            });
        match thread {
            Ok(thread) => {
                let w = Waited {
                    at: Instant::now(),
                    thread,
                    said: said.clone(),
                };
                asked.insert(root.path.clone(), w);
                waits.push((name, root, rx, said));
            }
            // (No thread to be had now: not asked, so not touched.)
            Err(_) => {
                out.insert(name.clone(), Answer::Silent);
            }
        }
    }
    let answer = |said: &OnceLock<Answer>| said.get().copied().unwrap_or(Answer::Silent);
    for (name, root, rx, said) in waits {
        // (Its end of the channel dropped: it answered.)
        let left = end.saturating_duration_since(Instant::now());
        if matches!(rx.recv_timeout(left), Err(RecvTimeoutError::Timeout)) {
            out.insert(name.clone(), Answer::Silent);
        } else {
            ASKED.lock_ok().remove(&root.path);
            out.insert(name.clone(), answer(&said));
        }
    }
    for (name, root, until, said) in again {
        let busy = || {
            let asked = ASKED.lock_ok();
            asked
                .get(&root.path)
                .is_some_and(|w| !w.thread.is_finished())
        };
        while said.get().is_none() && busy() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        out.insert(name.clone(), answer(&said));
    }
    out
}

/// Folders made to hang for a test: whoever asks one whether it is mounted waits.
#[cfg(test)]
pub(crate) mod hang {
    use super::*;

    static HANGING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

    /// The folder answers again once this is dropped.
    pub(crate) struct Hangs(PathBuf);

    pub(crate) fn hang(path: &Path) -> Hangs {
        HANGING.lock_ok().insert(path.to_owned());
        Hangs(path.to_owned())
    }

    impl Drop for Hangs {
        fn drop(&mut self) {
            HANGING.lock_ok().remove(&self.0);
        }
    }

    pub(super) fn wait(path: &Path) {
        while HANGING.lock_ok().contains(path) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work on a share is waited for while it goes on, given up once it hangs, and nothing
    /// more is asked of that share until its thread has ended.
    #[test]
    fn work_that_hangs_is_given_up() {
        let share = Path::new("/a share that hangs");
        let limit = Duration::from_millis(500);
        let slow = within_limit(share, limit, |steps| {
            for _ in 0..15 {
                std::thread::sleep(Duration::from_millis(100));
                steps.one();
            }
            "done"
        });
        assert_eq!(slow, Some("done"));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let hung = within_limit(share, limit, move |_| {
            let _ = wait.recv();
        });
        assert_eq!(hung, None);
        assert_eq!(within_limit(share, limit, |_| "asked"), None);
        drop(go);
        idn_common::testing::wait_for("the share to answer", Duration::from_secs(20), || {
            within_limit(share, limit, |_| ()).is_some()
        });
    }

    /// A folder that doesn't answer is told within the limit, and isn't asked again while
    /// it still doesn't; another one asked with it is not held up.
    #[test]
    fn a_folder_that_hangs_is_silent() {
        let base = idn_common::testing::TempDir::new("lib-reach-hang");
        let root = |n: &str| Root {
            path: base.join(n),
            ..Default::default()
        };
        let roots = BTreeMap::from([
            ("HANGS".to_owned(), root("hangs")),
            ("FINE".to_owned(), root("fine")),
        ]);
        let ask: fn(&Root) -> Answer = |r| {
            if r.path.ends_with("hangs") {
                std::thread::sleep(Duration::from_secs(2));
            }
            Answer::There
        };
        let said = BTreeMap::from([
            ("HANGS".to_owned(), Answer::Silent),
            ("FINE".to_owned(), Answer::There),
        ]);
        let limit = Duration::from_millis(300);
        assert_eq!(ask_within(&roots, limit, ask), said);
        let at = Instant::now();
        assert_eq!(ask_within(&roots, limit, ask), said);
        assert!(at.elapsed() < Duration::from_secs(1));
        idn_common::testing::wait_for("the folder to answer", Duration::from_secs(20), || {
            let now = ask_within(&roots, limit, |_| Answer::There);
            now.values().all(|a| *a == Answer::There)
        });
    }

    /// An indexed folder that was on a mount is there only while something is mounted; a
    /// plain folder that was never on one is there as long as it holds something.
    #[test]
    fn a_folder_no_longer_mounted_is_not_there() {
        let base = idn_common::testing::TempDir::new("lib-reach-mount");
        std::fs::write(base.join("a.mp4"), b"a").unwrap();
        let mut r = Root {
            path: base.to_path_buf(),
            ..Default::default()
        };
        assert!(r.there());
        assert_eq!(Answer::of(&r), Answer::There);
        // (A folder that is no mount point stands for the mount point left bare.)
        r.mount = Some(base.to_path_buf());
        assert!(!r.there());
        assert_eq!(Answer::of(&r), Answer::NotMounted);
        r.mount = None;
        std::fs::remove_file(base.join("a.mp4")).unwrap();
        assert!(!r.there());
        assert_eq!(Answer::of(&r), Answer::Empty);
    }
}
