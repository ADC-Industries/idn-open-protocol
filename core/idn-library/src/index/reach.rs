//! Whether an indexed folder is there now: mounted, and answering.
//!
//! A share that isn't mounted leaves its empty mount point, on the disk under it: taken for
//! the share, all its items looked deleted, and what was put there was hidden once it was
//! mounted. A share that hangs holds whoever asks it anything, so it is asked on a thread of
//! its own ([`ask`]) and left alone until that answers. So is what reads or removes a share's
//! files where nothing may wait for it ([`within`]), and each step a change makes on a share's
//! disk with the index held ([`Index::reached`]): one that takes too long is given up, the
//! change refused as for a folder that is away, and whatever that step still does once the
//! share answers is taken up before the next look at the folder ([`Index::settle_late`]), as what
//! a program that stopped in the middle of a change left.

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

thread_local! {
    /// The steps of the work this thread does for [`within`].
    static MINE: std::cell::RefCell<Option<Arc<Steps>>> = const { std::cell::RefCell::new(None) };
}

/// One more piece done of what this thread does on a share ([`within`], [`Index::reached`]): a
/// long copy says so for each piece, and is waited for while it goes on. Nothing on any other
/// thread.
pub(crate) fn tick() {
    MINE.with(|m| {
        if let Some(s) = &*m.borrow() {
            s.one();
        }
    });
}

/// How long one step on an indexed folder's disk, made as part of a change with the index
/// held, may take without going on (`IDN_LIBRARY_SHARE_WAIT_S`: 10 s by default, 3 to 120).
pub(crate) fn change_wait() -> Duration {
    static WAIT: OnceLock<Duration> = OnceLock::new();
    *WAIT.get_or_init(|| {
        // (Short in the tests, which make a folder hang.)
        let default = if cfg!(test) { 2 } else { 10 };
        let s = std::env::var("IDN_LIBRARY_SHARE_WAIT_S")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(default, |s| s.clamp(3, 120));
        Duration::from_secs(s)
    })
}

/// The threads given up waiting for ([`within`]), by their share's folder: until one ends,
/// nothing more is asked of that share.
static LEFT: Mutex<BTreeMap<PathBuf, JoinHandle<()>>> = Mutex::new(BTreeMap::new());

/// Whether work on the share at `share` was given up waiting for, and still hangs.
pub(super) fn left_hanging(share: &Path) -> bool {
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
            MINE.with(|m| *m.borrow_mut() = Some(of.clone()));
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
            return Some(NO_ANSWER.into());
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

    /// The indexed folder the place `at` on the disk is in.
    fn root_at(&self, at: &Path) -> Option<(&String, &Root)> {
        let in_it = self.roots.iter().filter(|(_, r)| at.starts_with(&r.path));
        in_it.max_by_key(|(_, r)| r.path.as_os_str().len())
    }

    /// What `step` gives: one step of a change, or a look for it, on the disk at the places
    /// `at`, made with the index held. With none of them in an indexed folder it is made here.
    /// Else on a thread of its own, waited for while it goes on ([`tick`]) and given up once it
    /// has done nothing for [`change_wait`]: refused then as for a folder that is away
    /// ([`Root::away`], `TimedOut`), and at once for as long as that thread hangs. The folder
    /// is out of reach from the next time it is asked, and looked at again once it answers:
    /// what the step did after all is taken up first ([`settle_late`](Self::settle_late)). (A share that hung in the middle of a
    /// change held the index, and with it every request, until it answered.)
    pub(crate) fn reached<T: Send + 'static>(
        &self,
        at: &[&Path],
        step: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> std::io::Result<T> {
        let Some((name, root)) = at.iter().find_map(|p| self.root_at(p)) else {
            return step();
        };
        #[cfg(test)]
        let (hangs, places) = (root.path.clone(), at.len());
        let done = within_limit(&root.path, change_wait(), move |_| {
            #[cfg(test)]
            hang::wait_step(&hangs, places);
            step()
        });
        done.unwrap_or_else(|| {
            self.late.borrow_mut().folders.insert(name.clone());
            let why = root.away(name, NO_ANSWER);
            Err(std::io::Error::new(std::io::ErrorKind::TimedOut, why))
        })
    }

    /// What is at the place `at` ([`reached`](Self::reached)), links followed. `None`: nothing,
    /// or nothing that can be looked at. An error only when its indexed folder doesn't answer.
    pub(crate) fn seen(&self, at: &Path) -> std::io::Result<Option<std::fs::Metadata>> {
        let p = at.to_owned();
        self.reached(&[at], move || Ok(std::fs::metadata(p).ok()))
    }

    /// Whether the file at `at` is as `f` is kept ([`is_as_kept`]); not when its indexed folder
    /// doesn't answer.
    pub(crate) fn as_kept(&self, at: &Path, f: &ArchivedFile) -> bool {
        let (p, f) = (at.to_owned(), f.clone());
        self.reached(&[at], move || Ok(is_as_kept(&p, &f)))
            .unwrap_or(false)
    }

    /// A free name for `name` in the folder `into` ([`free_place`]).
    pub(crate) fn free_place_in(&self, into: &Path, name: &str) -> std::io::Result<PathBuf> {
        let (dir, name) = (into.to_owned(), name.to_owned());
        self.reached(&[into], move || Ok(free_place(&dir, &name)))
    }

    /// The names of the font in `file`, an item's of kind `kind`. (None from a folder that
    /// doesn't answer: read later, as those of a font found in it.)
    pub(crate) fn font_at(&self, kind: &str, file: &Path) -> Option<FontNames> {
        if kind != "font" {
            return None;
        }
        let (kind, f) = (kind.to_owned(), file.to_owned());
        self.reached(&[file], move || {
            Ok(crate::filekinds::names_if_font(&kind, &f))
        })
        .ok()
        .flatten()
    }

    /// Whether `from` is on another disk than the folder `to`
    /// ([`other_disk`](idn_common::fsutil::other_disk)); `false` when an indexed folder
    /// doesn't answer: the change itself is refused then.
    pub(crate) fn other_disk(&self, from: &Path, to: &Path) -> bool {
        let at = if self.root_at(from).is_some() {
            from
        } else {
            to
        };
        let (from, to) = (from.to_owned(), to.to_owned());
        self.reached(&[at], move || {
            Ok(idn_common::fsutil::other_disk(&from, &to))
        })
        .unwrap_or(false)
    }

    /// The file at `at` removed, if it can be now.
    pub(crate) fn remove_file(&self, at: &Path) {
        let p = at.to_owned();
        let _ = self.reached(&[at], move || std::fs::remove_file(p));
    }

    /// The folder `at` removed, if it is empty and can be now.
    pub(crate) fn remove_empty(&self, at: &Path) {
        let p = at.to_owned();
        let _ = self.reached(&[at], move || std::fs::remove_dir(p));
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
/// Why one that said nothing in time is.
pub(crate) const NO_ANSWER: &str = "it doesn't answer";

/// The refusal for what failed at the place `at` with `e`: the place, then why; for an indexed
/// folder that didn't answer ([`Index::reached`]) that alone, which begins with its code.
pub(crate) fn why_at(at: &Path, e: &std::io::Error) -> String {
    let why = e.to_string();
    if why.starts_with(LIBRARY_FOLDER_AWAY) {
        why
    } else {
        format!("{}: {why}", at.display())
    }
}

/// The mount ([`mount_of`]) of `path`, a folder to be indexed; `None`: it is no folder, or not a
/// full path.
pub(crate) fn folder_at(path: &Path) -> Option<Option<PathBuf>> {
    (path.is_absolute() && path.is_dir()).then(|| mount_of(path))
}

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
    idn_common::fsutil::is_mount_point(path)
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

/// Folders made to hang for a test: whoever asks one whether it is mounted waits ([`hang`]), or
/// only the steps a change makes on its disk do ([`steps`], [`moves`]).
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

    /// The folders whose steps hang: those made at so many places or more.
    static STEPS: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());

    /// The folder's steps go on once this is dropped.
    pub(crate) struct HangingSteps(PathBuf);

    /// The folder at `path` still says that it is there, but each step of a change on it hangs
    /// ([`Index::reached`]): a share that stops answering in the middle of a change.
    pub(crate) fn steps(path: &Path) -> HangingSteps {
        STEPS.lock_ok().insert(path.to_owned(), 1);
        HangingSteps(path.to_owned())
    }

    /// [`steps`], only those from one place to another: the change gets as far as its move.
    pub(crate) fn moves(path: &Path) -> HangingSteps {
        STEPS.lock_ok().insert(path.to_owned(), 2);
        HangingSteps(path.to_owned())
    }

    impl Drop for HangingSteps {
        fn drop(&mut self) {
            STEPS.lock_ok().remove(&self.0);
        }
    }

    /// Before a step at `places` places on the folder at `path`.
    pub(super) fn wait_step(path: &Path, places: usize) {
        while STEPS.lock_ok().get(path).is_some_and(|n| places >= *n) {
            std::thread::sleep(Duration::from_millis(20));
        }
        wait(path);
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
