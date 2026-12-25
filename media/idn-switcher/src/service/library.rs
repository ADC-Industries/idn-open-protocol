//! The libraries a `library:` name is looked for in: the one this machine's Node serves,
//! asked through it where a file is, and the site's, asked for its catalog by one at a time.

use super::*;
use idn_common::code::{Code, Refusal};
use idn_common::fsutil::file_inside;
use idn_common::sync::CondvarOk as _;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Condvar;

/// How long the site's library, as found with its catalog, is used.
const KEPT: Duration = Duration::from_secs(30);

/// How long nobody asks again for a library that couldn't be reached (less than
/// [`RETRY_EVERY`]: a saved input's next try asks).
const FAILURE_KEPT: Duration = Duration::from_secs(5);

/// How often one waiting for the answer looks whether it still wants it.
const LOOK_AGAIN: Duration = Duration::from_millis(500);

/// A library of the site and its catalog.
pub(super) type Found<L> = (Arc<L>, Arc<idn_library::Catalog>);

/// The libraries, as last looked at.
#[derive(Default)]
pub(super) struct Libraries {
    /// The site's.
    pub(super) site: Arc<Asked<Found<idn_library::Library>>>,
    /// The copies used while the site's library can't be reached: each is said once.
    copies: Mutex<BTreeSet<PathBuf>>,
}

/// What all ask for and one gets: the others wait for its answer and take it, a failure
/// too. (Each asked in turn, with a lock held: with the library away, five names took five
/// times as long.)
pub(super) struct Asked<T> {
    now: Mutex<Asking<T>>,
    ended: Condvar,
}

struct Asking<T> {
    under_way: bool,
    last: Option<Answer<T>>,
}

struct Answer<T> {
    what: Result<T, String>,
    /// When it was asked for, and when it came.
    asked: Instant,
    came: Instant,
}

/// Why there is no answer.
#[derive(Debug, PartialEq)]
pub(super) enum No {
    /// It is no longer waited for.
    Gone,
    Failed(String),
}

/// An ask under way: ended when this is dropped, with a failure unless it was answered.
struct Ending<T> {
    of: Arc<Asked<T>>,
    asked: Instant,
    what: Option<Result<T, String>>,
}

impl<T> Default for Asked<T> {
    fn default() -> Self {
        Asked {
            now: Mutex::new(Asking {
                under_way: false,
                last: None,
            }),
            ended: Condvar::new(),
        }
    }
}

impl<T> Drop for Ending<T> {
    fn drop(&mut self) {
        let answer = Answer {
            what: self
                .what
                .take()
                .unwrap_or_else(|| Err("it couldn't be asked".into())),
            asked: self.asked,
            came: Instant::now(),
        };
        let mut now = self.of.now.lock_ok();
        now.under_way = false;
        let before = now.last.replace(answer);
        drop(now);
        self.of.ended.notify_all();
        // (With no lock held: a library let go closes its connections.)
        drop(before);
    }
}

impl<T: Clone + Send + 'static> Asked<T> {
    /// The answer, and when it was asked for: the last one while it is kept, only one asked
    /// for at `since` or after when given; else `ask`'s, on a thread of its own (it is given
    /// the last answer when that was too old for `since` only). `gone` is asked while it is
    /// waited for. With `spare` (there is something to go on with) nothing is waited for
    /// while the last answer was a failure: that is the answer, the next one asked for
    /// meanwhile.
    pub(super) fn get(
        self: &Arc<Self>,
        since: Option<Instant>,
        spare: bool,
        gone: &dyn Fn() -> bool,
        ask: impl Fn(Option<T>) -> Result<T, String> + Clone + Send + 'static,
    ) -> Result<(T, Instant), No> {
        loop {
            // (Asked with nothing held: it looks at the service.)
            if gone() {
                return Err(No::Gone);
            }
            let mut now = self.now.lock_ok();
            if let Some(a) = &now.last
                && since.is_none_or(|s| a.asked >= s)
            {
                match &a.what {
                    Ok(t) if a.came.elapsed() < KEPT => return Ok((t.clone(), a.asked)),
                    Err(e) if a.came.elapsed() < FAILURE_KEPT => {
                        return Err(No::Failed(e.clone()));
                    }
                    _ => {}
                }
            }
            let failed = match &now.last {
                Some(Answer { what: Err(e), .. }) if spare => Some(e.clone()),
                _ => None,
            };
            if !now.under_way {
                now.under_way = true;
                let held = match &now.last {
                    Some(Answer { what: Ok(t), .. }) if since.is_some() => Some(t.clone()),
                    _ => None,
                };
                drop(now);
                let ending = Ending {
                    of: self.clone(),
                    asked: Instant::now(),
                    what: None,
                };
                let ask = ask.clone();
                // (Without a thread the ending goes with it: a failure.)
                let _ = std::thread::Builder::new()
                    .name("idn-switcher-library".into())
                    .spawn(move || {
                        let mut ending = ending;
                        ending.what = Some(ask(held));
                    });
                now = self.now.lock_ok();
            }
            if let Some(e) = failed {
                return Err(No::Failed(e));
            }
            if now.under_way {
                drop(self.ended.wait_timeout_ok(now, LOOK_AGAIN));
            }
        }
    }
}

/// What the library this machine's Node serves has for a name.
#[derive(Debug, PartialEq)]
pub(super) enum Own {
    /// Its file, links followed.
    File(PathBuf),
    /// The item, but not its file: why.
    NoFile(String),
    /// No such item.
    Nothing,
    /// Not known: it couldn't be asked, for this.
    Unread(String),
}

/// Whether `name` can be an item's id (16 hex digits).
fn may_be_id(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What the library in the folder `dir`, which this machine's Node serves, has for `name`:
/// the item with that id, else the one at that place in it. `ask` puts a request to that
/// library ([`idn_library::server::LibraryServer::local`]). (The site's machines never list
/// the asking one: its own library is not found by asking them. Its index is the Node's
/// account's alone to read: ids weren't found from another.)
pub(super) fn on_this_machine(
    dir: &Path,
    name: &str,
    ask: &dyn Fn(Value) -> Result<Value, Refusal>,
) -> Own {
    let file_of = |v: Value| match ask(v) {
        Ok(v) => match v["file"].as_str() {
            Some(file) => Own::File(file.into()),
            None => Own::Unread("its answer names no file".into()),
        },
        Err(e) if e.code != Code::BadRequest => Own::Unread(e.text),
        Err(e) if e.text == idn_library::NO_SUCH_ITEM => Own::Nothing,
        Err(e) => Own::NoFile(e.text),
    };
    if may_be_id(name) {
        let own = file_of(json!({"op": "file", "id": name}));
        if own != Own::Nothing {
            return own;
        }
    }
    // (A file there is the library's, in its index yet or not.)
    if !name.starts_with('@')
        && let Some(file) = file_inside(&[dir.to_owned()], &dir.join(name), None)
    {
        return Own::File(file);
    }
    file_of(json!({"op": "file", "path": name}))
}

impl Libraries {
    /// Notes that the copy `at` is used without its library: whether that is new.
    pub(super) fn copy_used(&self, at: &Path) -> bool {
        self.copies.lock_ok().insert(at.to_owned())
    }

    /// The site's library answered: copies used from now on without it are said again.
    pub(super) fn answered(&self) {
        self.copies.lock_ok().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::channel;

    fn never() -> bool {
        false
    }

    /// Two that ask at once are answered by one ask, with its failure too.
    #[test]
    fn one_asks_and_the_others_take_its_answer() {
        let asked = Arc::new(Asked::<u32>::default());
        let asks = Arc::new(AtomicUsize::new(0));
        let (begun_tx, begun) = channel();
        let (go, go_rx) = channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let n = asks.clone();
        let ask = move |_: Option<u32>| {
            n.fetch_add(1, Ordering::Relaxed);
            let _ = begun_tx.send(());
            let _ = go_rx.lock_ok().recv();
            Err("away".to_owned())
        };
        std::thread::scope(|s| {
            let first = s.spawn(|| asked.get(None, false, &never, ask.clone()));
            begun.recv().unwrap();
            let second = s.spawn(|| asked.get(None, false, &never, ask.clone()));
            // (One no longer wanted doesn't wait for the answer.)
            let gone = asked.get(None, false, &|| true, ask.clone());
            assert_eq!(gone, Err(No::Gone));
            go.send(()).unwrap();
            // (A second ask, were there one, ends too.)
            drop(go);
            for t in [first, second] {
                assert_eq!(t.join().unwrap(), Err(No::Failed("away".into())));
            }
        });
        assert_eq!(asks.load(Ordering::Relaxed), 1);
    }

    /// An answer is kept, and asked for again only for one who needs a newer one; the ask
    /// then has the last.
    #[test]
    fn a_newer_answer_is_asked_for_once() {
        let asked = Arc::new(Asked::<u32>::default());
        let ask = |last: Option<u32>| Ok(last.map_or(1, |n| n + 1));
        let get = |since| asked.get(since, false, &never, ask).unwrap();
        let (n, at) = get(None);
        assert_eq!((n, get(None)), (1, (1, at)));
        let since = Instant::now();
        let (n, at) = get(Some(since));
        assert_eq!((n, at >= since), (2, true));
        assert_eq!(get(Some(since)), (2, at));
        assert_eq!(get(None), (2, at));
    }

    /// One with something to go on with doesn't wait for a library that was away at the last
    /// ask.
    #[test]
    fn with_a_spare_a_failure_is_not_waited_out() {
        let asked = Arc::new(Asked::<u32>::default());
        let away = |_: Option<u32>| Err("away".to_owned());
        assert!(asked.get(None, true, &never, away).is_err());
        let (go, go_rx) = channel::<()>();
        let go_rx = Arc::new(Mutex::new(go_rx));
        let slow = move |_: Option<u32>| {
            let _ = go_rx.lock_ok().recv();
            Ok(7)
        };
        let since = Some(Instant::now());
        let r = asked.get(since, true, &never, slow.clone());
        assert_eq!(r, Err(No::Failed("away".into())));
        // Asked for meanwhile: there for the next.
        go.send(()).unwrap();
        let r = asked.get(since, false, &never, slow);
        assert_eq!(r.map(|(n, _)| n), Ok(7));
    }

    /// The library of this machine's Node gives its files by id and by place, as they are
    /// now, those of a folder indexed in place too: asked for, its index not read.
    #[test]
    fn this_machines_library_gives_its_own_files() {
        use idn_library::server::LibraryServer;
        let base = idn_common::testing::TempDir::new("switcher-own-library");
        let (dir, disk) = (base.join("media"), base.join("disk"));
        for d in [dir.join("co"), disk.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(dir.join("co/a.mp4"), b"a video").unwrap();
        std::fs::write(disk.join("b.mp4"), b"another video").unwrap();
        let lib = LibraryServer::open(&dir, "Lib").unwrap();
        lib.add_root("Disk", &disk).unwrap();
        let id = |path: &str| lib.id_of(path).unwrap();
        let (a, b) = (id("co/a.mp4"), id("@Disk/b.mp4"));
        // (As the Node answers its `library` request.)
        let ask = |v: Value| lib.local(&v).map_err(Refusal::from);
        let own = |name: &str| on_this_machine(&dir, name, &ask);
        let file = |p: PathBuf| Own::File(p.canonicalize().unwrap());
        for name in [a.as_str(), "co/a.mp4"] {
            assert_eq!(own(name), file(dir.join("co/a.mp4")));
        }
        for name in [b.as_str(), "@Disk/b.mp4"] {
            assert_eq!(own(name), file(disk.join("b.mp4")));
        }
        for name in ["0123456789abcdef", "co/none.mp4", "@Disk/none.mp4"] {
            assert_eq!(own(name), Own::Nothing, "{name}");
        }
        // One put there since: by its place at once, by its id once it has one.
        std::fs::write(dir.join("c.mp4"), b"a third one").unwrap();
        assert_eq!(own("c.mp4"), file(dir.join("c.mp4")));
        lib.rescan();
        let c = id("c.mp4");
        assert_eq!(own(&c), file(dir.join("c.mp4")));
        std::fs::remove_file(dir.join("c.mp4")).unwrap();
        assert!(matches!(own(&c), Own::NoFile(_)));
    }

    /// A Node that doesn't answer for its library is said so, not taken for one without the
    /// item; a file at the place named is found all the same.
    #[test]
    fn a_library_that_cannot_be_asked_is_said() {
        let dir = idn_common::testing::TempDir::new("switcher-own-library-away");
        std::fs::write(dir.join("a.mp4"), b"a video").unwrap();
        let ask = |_: Value| -> Result<Value, Refusal> {
            Err(Code::NeedsApproval.why("waits for approval"))
        };
        let own = |name: &str| on_this_machine(&dir, name, &ask);
        let why = || Own::Unread("waits for approval".into());
        assert_eq!(own("0123456789abcdef"), why());
        assert_eq!(own("@Disk/b.mp4"), why());
        let a = dir.join("a.mp4").canonicalize().unwrap();
        assert_eq!(own("a.mp4"), Own::File(a));
    }
}
