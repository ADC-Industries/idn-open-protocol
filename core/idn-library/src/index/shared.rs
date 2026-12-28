//! Indexed folders whose index is kept on the folder itself (a root's `shared_index`
//! switch, idn-extensions.md §E.12.11.3): several servers indexing one share see the same
//! items with the same ids, the same trash, aliases and holders' marks.
//!
//! The share's part of the index is written in the share's own `.library/` folder, in the
//! library's own form ([`super::journal`]), paths there relative to the share (each server
//! may name the share differently). The rest stays in the library's own files.
//!
//! Writing: under a lock file on the share ([`Lock`]: made only if missing; one older than
//! [`LOCK_STALE`] by the share's own clock is taken over), and only when nothing was
//! written there since this server last read it; else the write waits for the next
//! [`Index::follow_shares`], which reads what the others wrote first.
//!
//! Following ([`Index::follow_shares`], every few seconds): a share whose files changed
//! since is read again; what others changed is taken in (and told on the feed), except
//! what this server changed itself and hasn't written yet (that is written after: the last
//! writer wins). Two servers that took in the same new file each gave it an id: the one
//! already on the share stays, the other answers as it (an alias).
//!
//! A library's server reads and writes the shares' files on a thread of each share's own, with
//! its index let go ([`Index::begin_reads`], [`Index::begin_writes`], [`Index::take_done`]):
//! a share that hangs holds nothing but that thread.
//!
//! What this server changed is kept in the library's own files until it is in the share's
//! ([`Index::owe`]). (In neither when the share went between the two: a restart lost it.)
//!
//! Each server that may write to the share notes in its index how many days it keeps the
//! trash (the `servers` of its settings): the longest of them holds for the share's trash,
//! and a server that may not write there never empties it.
//!
//! Turned on where the share already has an index (another server's): this server's ids
//! for the same files become aliases of the share's, so what programs kept still answers.

use super::journal::{self, Written};
use super::reach::{ANSWER_WAIT, Lost};
use super::{Index, META_DIR, Replaced, Root, Trashed};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant, SystemTime};

/// How long a write waits for another server's lock on the share.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);
/// A lock older than this (by the share's clock) was left by a server that stopped.
pub const LOCK_STALE: Duration = Duration::from_secs(30);
/// A lock held is written again this often (its time by the share's clock), so a long
/// write isn't taken for one left by a server that stopped.
const LOCK_REFRESH: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(10)
};
/// How a server waits for another's lock: up to [`LOCK_WAIT`], or not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    Yes,
    No,
}
/// How often a share's part is compared with what its files hold though nothing said that it
/// changed.
const COMPARE_EVERY: Duration = Duration::from_secs(60);
/// The lock file in the share's [`META_DIR`].
const LOCK_FILE: &str = "index.lock";

/// What this server knows of a share's index files.
#[derive(Debug, Default)]
pub(crate) struct ShareState {
    /// The share's part as its files hold it (as last read or written).
    written: Written,
    /// Their sizes and times then; `None`: not read yet.
    seen: Option<Stamp>,
    /// When the share's part was last found to be as its files hold it, nothing changed
    /// since; `None`: it is to be compared with them, or a write of it may still be due.
    settled: Option<Instant>,
    /// They are being read or written now, on a thread of the share's own.
    busy: Option<Busy>,
    /// The share's items this server changed or marked that its files don't have yet: kept in
    /// the library's own files until they do ([`Index::owe`]).
    owed: BTreeSet<String>,
    /// The days each server that may write there keeps the trash, as its files last said
    /// ([`Index::servers`]).
    days: BTreeMap<String, u64>,
}

/// A share's index files being read or written ([`Index::begin_reads`]).
#[derive(Debug)]
struct Busy {
    done: Receiver<Done>,
    reads: bool,
    since: Instant,
}

/// What a share's thread did.
enum Done {
    Read(ShareNow),
    /// What the files hold now, their stamp, how another server's lock was waited for, and
    /// whether the write went well.
    Wrote(Box<Written>, Option<Stamp>, Wait, io::Result<()>),
}

impl ShareState {
    /// `work` begun on a thread of its own: what ends when it does (`None`: no thread to be
    /// had now, tried again at the next turn).
    fn begin(
        &mut self,
        reads: bool,
        work: impl FnOnce() -> Done + Send + 'static,
    ) -> Option<Receiver<()>> {
        let (tx, done) = channel();
        let (ended, wait) = channel::<()>();
        self.busy = Some(Busy {
            done,
            reads,
            since: Instant::now(),
        });
        // (Without a thread both ends are dropped, and the state begun afresh.)
        std::thread::Builder::new()
            .name("idn-library-share".into())
            .spawn(move || {
                let _ = tx.send(work());
                drop(ended);
            })
            .ok()
            .map(|_| wait)
    }

    fn hangs(&self) -> bool {
        let reads = self.busy.as_ref().filter(|b| b.reads);
        reads.is_some_and(|b| b.since.elapsed() >= ANSWER_WAIT)
    }
}

/// Waits until each of `begun` ([`Index::begin_reads`]) ended, `limit` at most in all.
pub(crate) fn wait_for(begun: Vec<Receiver<()>>, limit: Duration) {
    let end = Instant::now() + limit;
    for w in begun {
        let _ = w.recv_timeout(end.saturating_duration_since(Instant::now()));
    }
}

/// A share's write that failed said in the log (another server writing now isn't one, unless
/// it was waited for).
fn say_unwritten(name: &str, wait: Wait, wrote: io::Result<()>) {
    if let Err(e) = wrote
        && (wait == Wait::Yes || e.kind() != io::ErrorKind::TimedOut)
    {
        idn_open_protocol::log::log(&format!("library: share {name}: not written: {e}"));
    }
}

/// A share's index files to be read: all that is needed for it, so the index needn't be held.
struct ShareRead {
    root: Root,
    /// Their stamp as this server last read or wrote them.
    seen: Option<Stamp>,
    /// This server has items of the share (or trash): a damaged index there can be written
    /// anew from them.
    known: bool,
}

/// What a read of a share's index files found.
enum ShareNow {
    /// The share isn't mounted.
    Away,
    /// As this server last read or wrote them.
    Same,
    /// None there (`bare`: nor anything else).
    NoIndex {
        bare: bool,
    },
    /// They can't be read, and this server has nothing to put in their place.
    Damaged(Stamp, String),
    /// Damaged, and set aside; the stamp after it.
    SetAside(Stamp),
    /// Not read this time: tried again at the next look.
    NotRead,
    Read(Box<Index>, Stamp),
}

impl ShareRead {
    fn run(self) -> ShareNow {
        let share = &self.root.path;
        if !self.root.mounted() {
            return ShareNow::Away;
        }
        let now = stamp(share);
        if self.seen == Some(now) {
            return ShareNow::Same;
        }
        if now == Stamp::default() {
            let bare = super::empty_dir(share);
            return ShareNow::NoIndex { bare };
        }
        let read = Index::load(share);
        // (Read while another server folded its journal into its snapshot: the two may not
        // belong together. Read again at the next look.)
        if stamp(share) != now {
            return ShareNow::NotRead;
        }
        let e = match read {
            Ok(theirs) => return ShareNow::Read(Box::new(theirs), now),
            Err(e) => e,
        };
        if e.kind() != io::ErrorKind::InvalidData {
            idn_open_protocol::log::log(&format!(
                "library: share {}: not read: {e}",
                share.display()
            ));
            return ShareNow::NotRead;
        }
        // (Damaged: set aside, and this server's part written whole in its place, so the
        // share's ids go on rather than staying unread for good. When this server knows none
        // of them, there is nothing to put in its place: every file would come in with a new
        // id. Left as it is then, for a person.)
        idn_open_protocol::log::log(&format!("library: share {}: {e}", share.display()));
        if !self.known {
            return ShareNow::Damaged(now, e.to_string());
        }
        match set_aside(share, now) {
            Ok(true) => ShareNow::SetAside(stamp(share)),
            Ok(false) => ShareNow::NotRead,
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "library: share {}: its damaged index not set aside: {e}",
                    share.display()
                ));
                ShareNow::NotRead
            }
        }
    }
}

/// This server's part of a share to be written to the share's files, with what they hold in
/// its `written`: all that is needed for it, so the index needn't be held.
struct ShareWrite {
    root: Root,
    part: Box<Index>,
    seen: Option<Stamp>,
    whole: bool,
    wait: Wait,
}

impl ShareWrite {
    /// What the files hold after it, their stamp, and whether it went well.
    fn run(self) -> (Written, Option<Stamp>, io::Result<()>) {
        let mut seen = self.seen;
        let wrote = self.write(&mut seen);
        (self.part.written.into_inner(), seen, wrote)
    }

    fn write(&self, seen: &mut Option<Stamp>) -> io::Result<()> {
        let share = &self.root.path;
        if !self.root.mounted() {
            return Ok(());
        }
        // (No index files there and nothing else either, or none any more: a share not
        // mounted, its mount point; nothing is written onto the disk under it. Written once
        // it's back.)
        let went = seen.is_some_and(|s| s != Stamp::default());
        if stamp(share) == Stamp::default() && (went || super::empty_dir(share)) {
            return Ok(());
        }
        let _lock = Lock::take(share, self.wait)?;
        // (Another server wrote there since: read first.)
        if seen.unwrap_or_default() != stamp(share) {
            return Ok(());
        }
        let wrote = journal::save(&self.part, &self.part.sets, self.whole);
        *seen = Some(stamp(share));
        wrote
    }
}

/// The index files' sizes and modification times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Stamp([u128; 4]);

fn stamp(share: &Path) -> Stamp {
    let meta = share.join(META_DIR);
    let of = |p: PathBuf| {
        std::fs::metadata(p).map_or((0, 0), |m| {
            let t = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            (m.len() as u128, t)
        })
    };
    let (a, b) = of(meta.join(super::INDEX_FILE));
    let (c, d) = of(meta.join(journal::JOURNAL_FILE));
    Stamp([a, b, c, d])
}

/// A lock on a share's index files, let go of when dropped; kept fresh while held
/// ([`LOCK_REFRESH`]).
pub(crate) struct Lock {
    path: PathBuf,
    mine: String,
    /// Dropped to stop the refreshing thread, which is then waited for.
    refresh: Option<(std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>)>,
}

/// Writes `mine` again into the lock at `path` every [`LOCK_REFRESH`] while it is still
/// this one's, until `stop` is dropped.
fn keep_fresh(path: PathBuf, mine: String, stop: std::sync::mpsc::Receiver<()>) {
    use std::sync::mpsc::RecvTimeoutError;
    while let Err(RecvTimeoutError::Timeout) = stop.recv_timeout(LOCK_REFRESH) {
        if std::fs::read_to_string(&path).ok().as_deref() != Some(mine.as_str()) {
            return;
        }
        // (The same bytes written over: the share sets the time by its own clock.)
        let wrote = std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .and_then(|mut f| f.write_all(mine.as_bytes()));
        if let Err(e) = wrote {
            idn_open_protocol::log::log(&format!(
                "library: {}: not kept fresh: {e}",
                path.display()
            ));
        }
    }
}

impl Lock {
    /// The lock on the index files in `share`, another's waited for as `wait` says. Its
    /// [`META_DIR`] is made if missing, the share's folder never. (One whose mount was gone
    /// was made on the disk under it.)
    pub(crate) fn take(share: &Path, wait: Wait) -> io::Result<Lock> {
        let meta = share.join(META_DIR);
        match std::fs::create_dir(&meta) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let path = meta.join(LOCK_FILE);
        let mine = format!(
            "{} {} {}",
            std::process::id(),
            super::new_id(),
            idn_common::epoch::secs()
        );
        let end = Instant::now()
            + match wait {
                Wait::Yes => LOCK_WAIT,
                Wait::No => Duration::ZERO,
            };
        loop {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    // (A full share may say so only once the bytes are synced. The empty lock
                    // it left held up every write until it was stale.)
                    if let Err(e) = f.write_all(mine.as_bytes()).and_then(|()| f.sync_all()) {
                        drop(f);
                        let _ = std::fs::remove_file(&path);
                        return Err(e);
                    }
                    let (tx, rx) = std::sync::mpsc::channel();
                    let (p, m) = (path.clone(), mine.clone());
                    let refresh = std::thread::Builder::new()
                        .name("idn-library-lock".into())
                        .spawn(move || keep_fresh(p, m, rx))
                        .ok()
                        .map(|h| (tx, h));
                    return Ok(Lock {
                        path,
                        mine,
                        refresh,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // (Removed only if it is still the stale one looked at: another server
                    // may have taken it over and made its own meanwhile.)
                    let held = std::fs::read_to_string(&path).ok();
                    if stale(&meta, &path)
                        && held.is_some()
                        && std::fs::read_to_string(&path).ok() == held
                    {
                        idn_open_protocol::log::log(&format!(
                            "library: {}: taken over (left by a server that stopped)",
                            path.display()
                        ));
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                }
                Err(e) => return Err(e),
            }
            if Instant::now() >= end {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{}: another server is writing the index", path.display()),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Some((stop, thread)) = self.refresh.take() {
            drop(stop);
            let _ = thread.join();
        }
        // (Only if still this one's: one taken over as stale isn't removed from its new
        // holder.)
        if std::fs::read_to_string(&self.path).is_ok_and(|s| s == self.mine) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether the lock at `lock` is older than [`LOCK_STALE`] by the share's own clock (a
/// file written there now: servers' clocks differ).
fn stale(meta: &Path, lock: &Path) -> bool {
    let Ok(locked) = std::fs::metadata(lock).and_then(|m| m.modified()) else {
        return false;
    };
    let probe = meta.join(format!(".clock-{}-{}", std::process::id(), super::new_id()));
    let now = std::fs::write(&probe, b"")
        .and_then(|()| std::fs::metadata(&probe))
        .and_then(|m| m.modified());
    let _ = std::fs::remove_file(&probe);
    now.ok()
        .and_then(|n| n.duration_since(locked).ok())
        .is_some_and(|age| age > LOCK_STALE)
}

/// A share's damaged index files moved aside (`….damaged-SECS`), under the share's lock,
/// so a whole one can be written in their place. `false`: they are no longer those looked at
/// (`seen`; another server put them right), and are left.
fn set_aside(share: &Path, seen: Stamp) -> io::Result<bool> {
    let _lock = Lock::take(share, Wait::Yes)?;
    if stamp(share) != seen {
        return Ok(false);
    }
    let meta = share.join(META_DIR);
    let at = idn_common::epoch::secs();
    for f in [super::INDEX_FILE, journal::JOURNAL_FILE] {
        let from = meta.join(f);
        if from.is_file() {
            std::fs::rename(&from, meta.join(format!("{f}.damaged-{at}")))?;
        }
    }
    Ok(true)
}

/// `path` (`@NAME/…`) relative to share `name`, if it is in it.
fn inside<'a>(name: &str, path: &'a str) -> Option<&'a str> {
    path.strip_prefix('@')?
        .strip_prefix(name)?
        .strip_prefix('/')
}

impl Index {
    /// The indexed folders whose index is kept on themselves.
    pub(crate) fn shared_roots(&self) -> Vec<String> {
        self.roots
            .iter()
            .filter(|(_, r)| r.shared_index)
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// The share whose index keeps the thing at library path `path`, if any.
    pub(crate) fn share_of_path(&self, path: &str) -> Option<String> {
        let (n, _) = path.strip_prefix('@')?.split_once('/')?;
        self.roots
            .get(n)
            .filter(|r| r.shared_index)
            .map(|_| n.to_owned())
    }

    /// The share whose index keeps item `id` (here or in the trash), if any.
    pub(super) fn share_of_item(&self, id: &str) -> Option<String> {
        let path = match self.items.get(id) {
            Some(e) => &e.path,
            None => &self.trash.get(id)?.entry.path,
        };
        self.share_of_path(path)
    }

    /// Whether the thing at `path` belongs to `part` (`None`: the library's own files).
    fn in_part(&self, part: Option<&str>, share: Option<String>) -> bool {
        share.as_deref() == part
    }

    /// The part of the index kept in `part`'s files (`None`: the library's own), as an
    /// index of its own. A share's part: its items, trash, aliases to its items, holders'
    /// marks on them and versions of them, paths relative to the share; the library's
    /// part: everything else, with its settings, the items kept aside, and the shares' items
    /// their files don't have as they are yet ([`owe`](Self::owe)). (Not the sets,
    /// which are all the library's: written from this index's own, not copied.)
    pub(crate) fn part(&self, part: Option<&str>) -> Index {
        let rel = |path: &str| match part {
            Some(n) => inside(n, path).unwrap_or(path).to_owned(),
            None => path.to_owned(),
        };
        let mut p = Index {
            dir: match part {
                Some(n) => self
                    .roots
                    .get(n)
                    .map_or_else(PathBuf::new, |r| r.path.clone()),
                None => self.dir.clone(),
            },
            ..Default::default()
        };
        let owed: BTreeSet<String> = match part {
            Some(_) => BTreeSet::new(),
            None => {
                let shares = self.shares.borrow();
                shares.values().flat_map(|st| &st.owed).cloned().collect()
            }
        };
        for e in self.items.values() {
            if self.in_part(part, self.share_of_path(&e.path)) || owed.contains(&e.id) {
                let mut e = e.clone();
                e.path = rel(&e.path);
                p.items.insert(e.id.clone(), e);
            }
        }
        for t in self.trash.values() {
            if self.in_part(part, self.share_of_path(&t.entry.path)) {
                let mut t = t.clone();
                t.entry.path = rel(&t.entry.path);
                p.trash.insert(t.entry.id.clone(), t);
            }
        }
        for r in self.replaced.values() {
            // (One kept by count is the library's own: a share has none of its objects.)
            let share = (r.what == "item" && !r.by_count())
                .then(|| self.share_of_item(&r.of))
                .flatten();
            if self.in_part(part, share) {
                let mut r = r.clone();
                if let Some(path) = r.was["path"].as_str().map(rel) {
                    r.was["path"] = json!(path);
                }
                p.replaced.insert(r.id.clone(), r);
            }
        }
        for (from, to) in &self.aliases {
            if self.in_part(part, self.share_of_item(self.resolve(to))) {
                p.aliases.insert(from.clone(), to.clone());
            }
        }
        for (h, ids) in &self.marks {
            let mine: BTreeSet<String> = ids
                .iter()
                .filter(|id| {
                    self.in_part(part, self.share_of_item(id)) || owed.contains(id.as_str())
                })
                .cloned()
                .collect();
            // (A holder with no marks in a share isn't written there.)
            if !mine.is_empty() || (part.is_none() && ids.is_empty()) {
                p.marks.insert(h.clone(), mine);
            }
        }
        if part.is_none() {
            p.seq = self.seq;
            p.trash_days = self.trash_days;
            p.trash_age = self.trash_age;
            p.previews = self.previews;
            p.switcher_recordings_out = self.switcher_recordings_out;
            p.uploads_held = self.uploads_held;
            p.roots = self.roots.clone();
            p.top_sets = self.top_sets.clone();
            p.gone = self.gone.clone();
            p.unneeded = self.unneeded.clone();
        }
        if let Some(n) = part {
            p.servers = self.other_servers(n);
            if self.roots.get(n).is_some_and(|r| r.write) {
                p.servers.insert(self.server_id(), self.trash_days());
            }
        }
        p
    }

    /// This server as a share's index names it: made of the machine's name and the library's
    /// folder, so two libraries never have one, a copied one neither.
    fn server_id(&self) -> String {
        let who = format!(
            "{}\n{}",
            idn_open_protocol::discovery::hostname(),
            self.dir.display()
        );
        let mut id = idn_open_protocol::hash::sha256_hex(who.as_bytes());
        id.truncate(16);
        id
    }

    /// The other servers that may write to share `name`, each with the days it keeps the
    /// trash, as the share's files last said.
    fn other_servers(&self, name: &str) -> BTreeMap<String, u64> {
        let shares = self.shares.borrow();
        let mut days = shares
            .get(name)
            .map_or_else(BTreeMap::new, |st| st.days.clone());
        days.remove(&self.server_id());
        days
    }

    /// The days the trash of share `name` is kept: the longest of any server that may write
    /// there, this one's own too. `None`: not this server's to empty (it may not write there),
    /// or its index isn't read yet.
    pub(super) fn share_trash_days(&self, name: &str) -> Option<u64> {
        self.roots.get(name).filter(|r| r.write)?;
        self.shares.borrow().get(name)?.seen?;
        let others = self.other_servers(name).into_values();
        others.chain([self.trash_days()]).max()
    }

    /// Item `id` was changed or marked here: when it is of a share whose index is on it, kept
    /// in the library's own files too until the share's have it as it is
    /// ([`pay`](Self::pay)). (Answered as done, it was lost when the share went before the
    /// write and the program ended before it was back.)
    pub(super) fn owe(&self, id: &str) {
        if let Some(n) = self.share_of_item(id) {
            let mut shares = self.shares.borrow_mut();
            shares.entry(n).or_default().owed.insert(id.to_owned());
        }
    }

    /// What was owed to share `name` ([`owe`](Self::owe)) and its files have now, as last read
    /// or written, is owed no more.
    fn pay(&self, name: &str) {
        let mut shares = self.shares.borrow_mut();
        let Some(ShareState { written, owed, .. }) = shares.get_mut(name) else {
            return;
        };
        let before = owed.len();
        owed.retain(|id| {
            let Some(e) = self.items.get(id) else {
                return false;
            };
            let Some(path) = inside(name, &e.path) else {
                return false;
            };
            let has = written.items().get(id).is_some_and(|w| {
                let mut e = e.clone();
                e.path = path.to_owned();
                *w == e
            });
            let marked = |h: &String| written.marks().get(h).is_some_and(|ids| ids.contains(id));
            !has || self.marks.iter().any(|(h, m)| m.contains(id) && !marked(h))
        });
        if owed.len() < before {
            self.owed_paid.set(true);
        }
    }

    /// Writes share `name`'s part to its files, under its lock, if nothing was written
    /// there since this server last read them (else after the next follow). `whole`: the
    /// whole snapshot. Nothing is written, and no lock taken, when its files have it all, nor
    /// while the share is out of reach ([`Index::out`], [`Root::mounted`]): what is left is
    /// written once it is back.
    pub(crate) fn write_share(&self, name: &str, whole: bool, wait: Wait) -> io::Result<()> {
        let Some(w) = self.to_write(name, whole, wait) else {
            return Ok(());
        };
        let (written, seen, wrote) = w.run();
        {
            let mut shares = self.shares.borrow_mut();
            let st = shares.entry(name.to_owned()).or_default();
            (st.written, st.seen) = (written, seen);
        }
        self.pay(name);
        wrote
    }

    /// Share `name`'s part to be written, with what its files hold moved into it (to be put
    /// back after the write); `None`: nothing to write, or not now. Nothing on the share is
    /// touched.
    fn to_write(&self, name: &str, whole: bool, wait: Wait) -> Option<ShareWrite> {
        let root = self.roots.get(name).filter(|r| r.shared_index)?;
        if self.out(name).is_some() {
            return None;
        }
        let part = self.part(Some(name));
        let mut shares = self.shares.borrow_mut();
        let st = shares.entry(name.to_owned()).or_default();
        st.settled = None;
        if st.busy.is_some() {
            return None;
        }
        if !whole && st.seen.is_some() && !journal::differs(&part, &st.written) {
            st.settled = Some(Instant::now());
            return None;
        }
        *part.written.borrow_mut() = std::mem::take(&mut st.written);
        Some(ShareWrite {
            root: root.clone(),
            part: Box::new(part),
            seen: st.seen,
            whole,
            wait,
        })
    }

    /// Reads again the shares whose index files others changed, takes in what they
    /// changed (told on the feed), and writes what this server changed since. Whether
    /// anything was taken in. (For an index used alone: a library's server reads and writes
    /// them with its index let go, [`Index::begin_reads`].)
    pub fn follow_shares(&mut self) -> bool {
        self.ask_roots();
        let mut changed = false;
        for n in self.kept_shares() {
            changed |= self.follow_share(&n);
            // (Another server writing now: at the next turn, not waited for here.)
            say_unwritten(&n, Wait::No, self.write_share(&n, false, Wait::No));
        }
        changed
    }

    /// The shares whose index is kept on them, what was known of others forgotten.
    fn kept_shares(&self) -> Vec<String> {
        let names = self.shared_roots();
        self.shares.borrow_mut().retain(|n, _| names.contains(n));
        names
    }

    /// Each share's index files begun to be read again, on a thread of the share's own, and
    /// taken in by [`Index::take_done`]. What to wait for ([`wait_for`]), with the index let
    /// go: a share that begins to hang holds its own thread only, and is
    /// [`out`](Self::out) of reach until that ends. (It held the index, and every request
    /// with it.)
    pub(crate) fn begin_reads(&self) -> Vec<Receiver<()>> {
        let mut waits = Vec::new();
        for n in self.kept_shares() {
            let Some(r) = self.to_read(&n) else { continue };
            let mut shares = self.shares.borrow_mut();
            let st = shares.entry(n).or_default();
            if st.busy.is_none() {
                waits.extend(st.begin(true, move || Done::Read(r.run())));
            }
        }
        waits
    }

    /// What this server changed begun to be written to each share, as
    /// [`Index::begin_reads`] reads them. A share is compared with what its files hold only
    /// once something may have changed ([`Index::shares_changed`], a read that found its
    /// files otherwise), until a comparison finds nothing left to write (a write that another
    /// server came before writes nothing), and every [`COMPARE_EVERY`]. (Each was compared
    /// whole every two seconds.)
    pub(crate) fn begin_writes(&self, whole: bool, wait: Wait) -> Vec<Receiver<()>> {
        let mut waits = Vec::new();
        for n in self.kept_shares() {
            let settled = self.shares.borrow().get(&n).and_then(|st| st.settled);
            if !whole && settled.is_some_and(|t| t.elapsed() < COMPARE_EVERY) {
                continue;
            }
            let Some(w) = self.to_write(&n, whole, wait) else {
                continue;
            };
            let mut shares = self.shares.borrow_mut();
            waits.extend(shares.entry(n).or_default().begin(false, move || {
                let (written, seen, wrote) = w.run();
                Done::Wrote(Box::new(written), seen, wait, wrote)
            }));
        }
        waits
    }

    /// Something of the index was changed: every share's part is to be compared again.
    pub(crate) fn shares_changed(&self) {
        for st in self.shares.borrow_mut().values_mut() {
            st.settled = None;
        }
    }

    /// What the shares' threads have done by now taken in (one still at it is left to it).
    /// Whether anything others changed was.
    pub(crate) fn take_done(&mut self) -> bool {
        let mut changed = false;
        for n in self.kept_shares() {
            let done = {
                let mut shares = self.shares.borrow_mut();
                let Some(st) = shares.get_mut(&n) else {
                    continue;
                };
                let Some(b) = &st.busy else { continue };
                match b.done.try_recv() {
                    Ok(d) => {
                        st.busy = None;
                        d
                    }
                    Err(TryRecvError::Empty) => continue,
                    // (Its thread ended by a fault of its own: what the files hold isn't
                    // known any more. Read again as for the first time.)
                    Err(TryRecvError::Disconnected) => {
                        *st = ShareState {
                            owed: std::mem::take(&mut st.owed),
                            days: std::mem::take(&mut st.days),
                            ..Default::default()
                        };
                        continue;
                    }
                }
            };
            match done {
                Done::Read(now) => changed |= self.apply_read(&n, now),
                Done::Wrote(written, seen, wait, wrote) => {
                    if let Some(st) = self.shares.borrow_mut().get_mut(&n) {
                        (st.written, st.seen) = (*written, seen);
                    }
                    self.pay(&n);
                    say_unwritten(&n, wait, wrote);
                }
            }
        }
        changed
    }

    /// Whether share `name`'s index has been read for longer than a folder may take to
    /// answer.
    pub(super) fn read_hangs(&self, name: &str) -> bool {
        self.shares
            .borrow()
            .get(name)
            .is_some_and(ShareState::hangs)
    }

    /// The shares [`read_hangs`](Self::read_hangs) is true of.
    pub(super) fn hanging_reads(&self) -> Vec<String> {
        let shares = self.shares.borrow();
        let hang = shares.iter().filter(|(_, st)| st.hangs());
        hang.map(|(n, _)| n.clone()).collect()
    }

    /// The shares whose index is kept on them read (at load), each waited for as long as a
    /// folder may take to answer: one that takes longer is [`out`](Self::out) of reach, and
    /// taken in once its read ends ([`take_done`](Self::take_done)).
    pub(super) fn follow_all(&mut self) {
        self.ask_roots();
        for n in self.shared_roots() {
            // (Those the library's own files had: not yet in the share's when it closed.)
            let ids = self.items.values();
            let owed: Vec<String> = ids
                .filter(|e| inside(&n, &e.path).is_some())
                .map(|e| e.id.clone())
                .collect();
            for id in owed {
                self.owe(&id);
            }
        }
        wait_for(self.begin_reads(), ANSWER_WAIT);
        self.take_done();
    }

    /// Share `name`'s files read again if they changed: what others changed taken in.
    pub(super) fn follow_share(&mut self, name: &str) -> bool {
        match self.to_read(name) {
            Some(r) => self.apply_read(name, r.run()),
            None => false,
        }
    }

    /// Share `name`'s index files to be read; `None`: not now. Nothing on the share is
    /// touched.
    fn to_read(&self, name: &str) -> Option<ShareRead> {
        let root = self.roots.get(name).filter(|r| r.shared_index)?;
        if self.silent.contains(name) {
            return None;
        }
        let shares = self.shares.borrow();
        let abs = format!("@{name}/");
        let st = shares.get(name);
        let seen = st.and_then(|st| st.seen);
        // (The few kept here for a share not read since the start aren't its items: an index
        // written anew from them would give all the others new ids.)
        let mut mine = self.items.values().filter(|e| {
            e.path.starts_with(&abs)
                && (seen.is_some_and(|s| s != Stamp::default())
                    || st.is_none_or(|st| !st.owed.contains(&e.id)))
        });
        let mut trash = self.trash.values().map(|t| &t.entry.path);
        Some(ShareRead {
            root: root.clone(),
            seen,
            known: mine.next().is_some() || trash.any(|p| p.starts_with(&abs)),
        })
    }

    /// What the read of share `name`'s index files found (`now`) taken in.
    fn apply_read(&mut self, name: &str, now: ShareNow) -> bool {
        let Some(path) = self.roots.get(name).map(|r| r.path.clone()) else {
            return false;
        };
        let (was, theirs, now) = {
            let mut shares = self.shares.borrow_mut();
            let st = shares.entry(name.to_owned()).or_default();
            let damaged = self.lost.get(name).is_some_and(|l| l.damaged);
            if !matches!(now, ShareNow::Away | ShareNow::Same) {
                st.settled = None;
            }
            match now {
                ShareNow::Away => return false,
                ShareNow::Same => {
                    if !damaged {
                        self.lost.remove(name);
                    }
                    return false;
                }
                ShareNow::NoIndex { bare } => {
                    if st.seen.is_some() && !damaged && !st.written.never_read() {
                        // (Its index was there and isn't now: the folder under a mount point,
                        // most likely. Taken for the share, its items looked deleted, and that
                        // was written into its index once it was back.)
                        if !bare && !self.lost.contains_key(name) {
                            let why = format!(
                                "its index is no longer in {} (the share not mounted? to begin a \
                                 new index there, index the folder again)",
                                path.join(META_DIR).display()
                            );
                            idn_open_protocol::log::log(&format!("library: share {name}: {why}"));
                            let damaged = false;
                            self.lost.insert(name.to_owned(), Lost { why, damaged });
                        }
                        return false;
                    }
                    // (Nothing there yet: this server's write makes it.)
                    self.lost.remove(name);
                    st.seen = Some(Stamp::default());
                    return false;
                }
                ShareNow::Damaged(now, why) => {
                    let damaged = true;
                    self.lost.insert(name.to_owned(), Lost { why, damaged });
                    st.seen = Some(now);
                    return false;
                }
                ShareNow::SetAside(now) => {
                    self.lost.remove(name);
                    st.written = Written::default();
                    st.seen = Some(now);
                    return false;
                }
                ShareNow::NotRead => {
                    self.lost.remove(name);
                    return false;
                }
                ShareNow::Read(theirs, now) => {
                    self.lost.remove(name);
                    (std::mem::take(&mut st.written), theirs, now)
                }
            }
        };
        // (Never read nor written: a write that failed leaves what was there before, unknown
        // only in that the next write is whole, and isn't a first read.)
        let first = was.never_read();
        let mine = self.part(Some(name));
        let changed = self.take_in(name, &theirs, &was, &mine, first);
        {
            let mut shares = self.shares.borrow_mut();
            let st = shares.entry(name.to_owned()).or_default();
            st.written = Written::as_read(&theirs);
            st.days.clone_from(&theirs.servers);
            st.seen = Some(now);
        }
        self.pay(name);
        changed
    }

    /// What `theirs` (share `name`'s files now) changed since `was` (as last read),
    /// taken in where this server hasn't changed it itself (`mine`: its part now). `first`:
    /// the share read for the first time since this server turned it on or started.
    fn take_in(
        &mut self,
        name: &str,
        theirs: &Index,
        was: &Written,
        mine: &Index,
        first: bool,
    ) -> bool {
        let abs = |path: &str| format!("@{name}/{path}");
        let mut changed = false;
        if first {
            // This server's own ids for files the share already has: aliases of the
            // share's (what programs kept still answers).
            for e in mine.items.values() {
                let Some(t) = theirs.by_path(&e.path) else {
                    continue;
                };
                if t.id != e.id && !theirs.items.contains_key(&e.id) {
                    self.answer_as(&e.id, &t.id);
                    changed = true;
                }
            }
            // One kept here for the share that another server deleted or merged since: as the
            // share has it.
            let owed = self.shares.borrow().get(name).map(|st| st.owed.clone());
            for id in owed.unwrap_or_default() {
                let went = theirs.aliases.contains_key(&id)
                    || theirs.trash.get(&id).is_some_and(|t| {
                        let mine = mine.items.get(&id);
                        mine.is_some_and(|m| m.rev <= t.entry.rev)
                    });
                if went && self.take(&id).is_some() {
                    self.tell("removed", &id, None);
                    changed = true;
                }
            }
        }
        // Items.
        let ids: BTreeSet<String> = theirs
            .items
            .keys()
            .chain(was.items().keys())
            .cloned()
            .collect();
        for id in ids {
            let (t, w, m) = (
                theirs.items.get(&id),
                was.items().get(&id),
                mine.items.get(&id),
            );
            // (Changed here before the start, and not written there yet: the later one.)
            let later = first && t.zip(m).is_some_and(|(t, m)| m.rev > t.rev);
            if later || !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(t) => {
                    let mut e = t.clone();
                    e.path = abs(&e.path);
                    let kind = if self.items.contains_key(&id) {
                        "changed"
                    } else {
                        "added"
                    };
                    self.put(e);
                    self.tell(kind, &id, None);
                }
                None => {
                    if self.take(&id).is_some() {
                        self.tell("removed", &id, None);
                    }
                }
            }
            changed = true;
        }
        // The trash.
        let ids: BTreeSet<String> = theirs
            .trash
            .keys()
            .chain(was.trash().keys())
            .cloned()
            .collect();
        for id in ids {
            let (t, w, m) = (
                theirs.trash.get(&id),
                was.trash().get(&id),
                mine.trash.get(&id),
            );
            // (Put back here, and that not written there yet.)
            let back = first && self.items.contains_key(&id);
            if back || !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(t) => {
                    let mut t: Trashed = t.clone();
                    t.entry.path = abs(&t.entry.path);
                    self.trash.insert(id, t);
                }
                None => {
                    self.trash.remove(&id);
                }
            }
            changed = true;
        }
        // Versions overwrites replaced.
        let ids: BTreeSet<String> = theirs
            .replaced
            .keys()
            .chain(was.replaced().keys())
            .cloned()
            .collect();
        for id in ids {
            let (t, w, m) = (
                theirs.replaced.get(&id),
                was.replaced().get(&id),
                mine.replaced.get(&id),
            );
            if !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(t) => {
                    let mut r: Replaced = t.clone();
                    if let Some(p) = r.was["path"].as_str().map(abs) {
                        r.was["path"] = json!(p);
                    }
                    self.replaced.insert(id, r);
                }
                None => {
                    self.replaced.remove(&id);
                }
            }
            changed = true;
        }
        // Aliases.
        let froms: BTreeSet<String> = theirs
            .aliases
            .keys()
            .chain(was.aliases().keys())
            .cloned()
            .collect();
        for from in froms {
            let (t, w, m) = (
                theirs.aliases.get(&from),
                was.aliases().get(&from),
                mine.aliases.get(&from),
            );
            if !take(t, w, m, first) {
                continue;
            }
            match t {
                Some(to) => self.put_alias(&from, to),
                None => self.remove_alias(&from),
            }
            changed = true;
        }
        // Holders' marks on the share's items.
        let holders: BTreeSet<String> = theirs
            .marks
            .keys()
            .chain(was.marks().keys())
            .cloned()
            .collect();
        for h in holders {
            let (t, w, m) = (
                theirs.marks.get(&h),
                was.marks().get(&h),
                mine.marks.get(&h),
            );
            if !take(t, w, m, first) {
                continue;
            }
            // (Only the share's ids replaced: the holder's others are the library's. The
            // first read adds to this server's own, not yet written there.)
            let share_ids: Vec<String> = if first {
                Vec::new()
            } else {
                self.marks
                    .get(&h)
                    .into_iter()
                    .flatten()
                    .filter(|id| self.share_of_item(id).as_deref() == Some(name))
                    .cloned()
                    .collect()
            };
            let all = self.marks.entry(h).or_default();
            for id in share_ids {
                all.remove(&id);
            }
            all.extend(t.into_iter().flatten().cloned());
            changed = true;
        }
        // Two servers that took in the same new file: the one on the share stays.
        let mut by_path: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in self.items.values() {
            if inside(name, &e.path).is_some() {
                by_path
                    .entry(e.path.as_str())
                    .or_default()
                    .push(e.id.as_str());
            }
        }
        let twins: Vec<(String, String)> = by_path
            .into_values()
            .filter(|ids| ids.len() > 1)
            .flat_map(|ids| {
                let keep = ids
                    .iter()
                    .find(|id| theirs.items.contains_key(**id))
                    .unwrap_or(&ids[0])
                    .to_string();
                ids.into_iter()
                    .filter(|id| **id != keep)
                    .map(|id| (id.to_owned(), keep.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (from, keep) in twins {
            self.answer_as(&from, &keep);
            changed = true;
        }
        changed
    }

    /// Item `from` answers as item `keep` from now on (the same file, given two ids): an
    /// alias, its holders' marks moved over, told on the feed as merged.
    pub(super) fn answer_as(&mut self, from: &str, keep: &str) {
        self.take(from);
        for ids in self.marks.values_mut() {
            if ids.remove(from) {
                ids.insert(keep.to_owned());
            }
        }
        self.put_alias(from, keep);
        self.tell("merged", from, Some(json!({ "into": keep })));
    }

    /// Turns share `name`'s index on its own files on or off. On where the share has one
    /// already: its ids taken (this server's for the same files answer as them); on where
    /// it has none: made from this server's at the next write. Off: its items are kept in
    /// the library's own files from then on.
    pub fn set_shared_index(&mut self, name: &str, on: bool) -> Result<(), String> {
        let r = self.roots.get_mut(name).ok_or("no such indexed folder")?;
        if r.shared_index == on {
            return Ok(());
        }
        r.shared_index = on;
        self.shares.borrow_mut().remove(name);
        self.lost.remove(name);
        if on && !self.shares_apart {
            self.follow_share(name);
        }
        Ok(())
    }

    /// Where the trash keeps the file of an item at library path `path`: the share's own
    /// trash for a share whose index is on it (so any server can put it back), else the
    /// library's.
    pub(crate) fn trash_dir_of(&self, path: &str) -> PathBuf {
        match self.share_of_path(path).and_then(|n| self.roots.get(&n)) {
            Some(r) => r.path.join(META_DIR).join(super::TRASH_DIR),
            None => self.dir.join(META_DIR).join(super::TRASH_DIR),
        }
    }

    /// Where the trash holds item `id`'s files (at library path `path` when deleted):
    /// where it would go now, else where it went when its share's index switch was the
    /// other way (turned on or off since). (Where it would go now, too, while its indexed
    /// folder is out of reach.)
    pub(crate) fn trashed_at(&self, path: &str, id: &str) -> PathBuf {
        let now = self.trash_dir_of(path).join(id);
        let root = path
            .strip_prefix('@')
            .and_then(|r| r.split_once('/'))
            .and_then(|(n, _)| self.roots.get(n));
        let other = match root {
            Some(r) if !r.shared_index => r.path.join(META_DIR).join(super::TRASH_DIR),
            Some(_) => self.dir.join(META_DIR).join(super::TRASH_DIR),
            None => return now,
        }
        .join(id);
        let place = now.clone();
        self.on_disk(path, move |_| {
            if !place.exists() && other.exists() {
                other
            } else {
                place
            }
        })
        .unwrap_or(now)
    }
}

/// Whether a share's state `t` for one thing is taken in, `w` being what was read before
/// and `m` this server's now. `first`: nothing read before (this server's own not yet
/// written there: kept, and the share's taken where it has one).
fn take<T: PartialEq>(t: Option<&T>, w: Option<&T>, m: Option<&T>, first: bool) -> bool {
    if m == t {
        return false;
    }
    if first {
        return t.is_some();
    }
    t != w && m == w
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    fn dir(t: &str) -> TempDir {
        TempDir::new(&format!("lib-shared-{t}"))
    }

    /// A server indexing share `nas` as "NAS", writing on, its index kept there.
    fn server(lib: &Path, nas: &Path) -> Index {
        let mut ix = Index::open(lib);
        ix.add_root("NAS", nas).unwrap();
        ix.set_share("NAS", Some(true), None).unwrap();
        ix.set_shared_index("NAS", true).unwrap();
        ix.rescan();
        ix.save().unwrap();
        ix
    }

    fn id_of(ix: &Index, path: &str) -> String {
        ix.by_path(path).unwrap().id.clone()
    }

    /// Two servers on one share see the same ids, marks and trash; the share's part is
    /// in the share (paths relative to it), not in the libraries' own files.
    #[test]
    fn two_servers_on_one_share_see_the_same_items() {
        let (la, lb, nas) = (dir("a"), dir("b"), dir("nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        std::fs::write(nas.join("w.mp4"), b"wwww").unwrap();
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        a.follow_shares();
        let x = id_of(&a, "@NAS/x.mp4");
        assert_eq!(id_of(&b, "@NAS/x.mp4"), x);
        let kept = Index::load(&nas).unwrap();
        assert_eq!(kept.by_path("x.mp4").unwrap().id, x);
        assert!(Index::load(&la).is_ok_and(|i| i.part(None).items.is_empty()));

        // Marks: one server's seen by the other.
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        assert!(b.follow_shares());
        assert_eq!(b.holders(&x), vec!["show".to_owned()]);
        assert!(!b.follow_shares());

        // Deleted on one: in the share's trash; put back from the other.
        let w = id_of(&a, "@NAS/w.mp4");
        a.delete(&w, "a").unwrap();
        a.save().unwrap();
        assert!(
            nas.join(META_DIR)
                .join(super::super::TRASH_DIR)
                .join(&w)
                .is_dir()
        );
        assert!(b.follow_shares());
        assert!(b.get(&w).is_none());
        assert_eq!(b.restore(&w).unwrap().path, "@NAS/w.mp4");
        assert!(nas.join("w.mp4").is_file());
        b.save().unwrap();
        assert!(a.follow_shares());
        assert_eq!(id_of(&a, "@NAS/w.mp4"), w);
        assert!(a.trash().is_empty());

        // Started again: the share's items read from the share.
        drop(b);
        let b = Index::open(&lb);
        assert_eq!(id_of(&b, "@NAS/x.mp4"), x);
        assert_eq!(b.holders(&x), vec!["show".to_owned()]);
    }

    /// Turned on where another server's index is already on the share: this server's ids
    /// for the same files answer as the share's.
    #[test]
    fn turned_on_later_its_own_ids_become_aliases() {
        let (la, lb, nas) = (dir("adopt-a"), dir("adopt-b"), dir("adopt-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        let mut b = Index::open(&lb);
        b.add_root("NAS", &nas).unwrap();
        b.rescan();
        let mine = id_of(&b, "@NAS/x.mp4");
        assert_ne!(mine, x);
        b.mark("show", "add", std::slice::from_ref(&mine)).unwrap();
        b.save().unwrap();
        b.set_shared_index("NAS", true).unwrap();
        assert_eq!(id_of(&b, "@NAS/x.mp4"), x);
        assert_eq!(b.resolve(&mine), x);
        assert_eq!(b.holders(&x), vec!["show".to_owned()]);
        assert!(!b.items.contains_key(&mine));
        b.save().unwrap();
        let mut a = a;
        assert!(a.follow_shares());
        assert_eq!(a.resolve(&mine), x);
        assert_eq!(a.holders(&x), vec!["show".to_owned()]);
    }

    /// A change this server made and hasn't written yet isn't undone by another's
    /// earlier one: written after it (the last writer wins); a write while behind waits.
    #[test]
    fn this_servers_unwritten_change_wins() {
        let (la, lb, nas) = (dir("last-a"), dir("last-b"), dir("last-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        std::fs::write(nas.join("y.mp4"), b"yyyy").unwrap();
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        a.follow_shares();
        let (x, y) = (id_of(&a, "@NAS/x.mp4"), id_of(&a, "@NAS/y.mp4"));
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        b.follow_shares();

        a.mark("show", "remove", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        b.mark("show", "add", std::slice::from_ref(&y)).unwrap();
        // (Behind: not written over the other's.)
        b.save().unwrap();
        assert!(Index::load(&nas).unwrap().holders(&x).is_empty());
        b.follow_shares();
        let mut both = b.marks["show"].iter().cloned().collect::<Vec<_>>();
        both.sort();
        let mut want = vec![x.clone(), y.clone()];
        want.sort();
        assert_eq!(both, want);
        assert!(a.follow_shares());
        assert_eq!(a.holders(&x), vec!["show".to_owned()]);
        assert_eq!(a.holders(&y), vec!["show".to_owned()]);
    }

    /// A share's part is compared with its files until nothing is left to write, then only once
    /// something changed: a write that another server came before is still made.
    #[test]
    fn a_share_is_compared_until_it_has_all() {
        let (la, lb, nas) = (dir("due-a"), dir("due-b"), dir("due-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        std::fs::write(nas.join("y.mp4"), b"yyyy").unwrap();
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        a.follow_shares();
        let (x, y) = (id_of(&a, "@NAS/x.mp4"), id_of(&a, "@NAS/y.mp4"));
        let turn = |ix: &mut Index| {
            wait_for(ix.begin_reads(), ANSWER_WAIT);
            ix.take_done();
            wait_for(ix.begin_writes(false, Wait::No), ANSWER_WAIT);
            ix.take_done();
        };
        let settled = |ix: &Index| ix.shares.borrow()["NAS"].settled.is_some();
        b.shares_changed();
        turn(&mut b);
        assert!(settled(&b), "its files have it all");

        // The other server writes first: nothing written, and still due.
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        b.mark("hall", "add", std::slice::from_ref(&y)).unwrap();
        b.shares_changed();
        wait_for(b.begin_writes(false, Wait::No), ANSWER_WAIT);
        b.take_done();
        assert!(Index::load(&nas).unwrap().holders(&y).is_empty());
        assert!(!settled(&b));
        // (With nothing said to have changed since.)
        turn(&mut b);
        assert_eq!(Index::load(&nas).unwrap().holders(&y), ["hall"]);
        assert_eq!(b.holders(&x), ["show"]);
        turn(&mut b);
        assert!(settled(&b));

        // Forgotten to be told: found all the same once it was long ago.
        b.mark("hall", "add", std::slice::from_ref(&x)).unwrap();
        turn(&mut b);
        assert_eq!(Index::load(&nas).unwrap().holders(&x), ["show"]);
        let long_ago = Instant::now().checked_sub(COMPARE_EVERY).unwrap();
        b.shares.borrow_mut().get_mut("NAS").unwrap().settled = Some(long_ago);
        turn(&mut b);
        assert_eq!(Index::load(&nas).unwrap().holders(&x), ["hall", "show"]);
    }

    /// A new file both servers took in before either read the other's: the id written
    /// first stays; the other's answers as it, on both.
    #[test]
    fn a_file_both_took_in_keeps_one_id() {
        let (la, lb, nas) = (dir("twin-a"), dir("twin-b"), dir("twin-nas"));
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        a.follow_shares();
        std::fs::write(nas.join("z.mp4"), b"zzzz").unwrap();
        a.rescan();
        a.save().unwrap();
        b.rescan();
        let (za, zb) = (id_of(&a, "@NAS/z.mp4"), id_of(&b, "@NAS/z.mp4"));
        assert_ne!(za, zb);
        assert!(b.follow_shares());
        assert_eq!(id_of(&b, "@NAS/z.mp4"), za);
        assert_eq!(b.resolve(&zb), za);
        assert_eq!(b.items.len(), 1);
        assert!(a.follow_shares());
        assert_eq!(a.resolve(&zb), za);
        assert_eq!(a.items.len(), 1);
    }

    /// A deleted set is a version in the library's own files, never in a share's, and stays
    /// when the share's are followed.
    #[test]
    fn a_deleted_set_is_kept_by_the_library_alone() {
        let (la, nas) = (dir("set-gone-a"), dir("set-gone-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let id = "00112233445566aa";
        let was = serde_json::json!({"id": id, "name": "Sunday", "deleted": true});
        let v = a.keep_replaced("set", id, was, "a");
        a.save().unwrap();
        a.follow_shares();
        assert!(a.replaced.contains_key(&v));
        assert!(Index::load(&nas).unwrap().replaced.is_empty());
        assert!(Index::load(&la).unwrap().replaced[&v].deleted());
    }

    /// The trash of a share is kept for the longest days of the servers that may write there,
    /// and emptied by none that may not.
    #[test]
    fn a_shares_trash_is_kept_for_the_longest_days() {
        let (la, lb, nas) = (dir("days-a"), dir("days-b"), dir("days-nas"));
        for f in ["x.mp4", "y.mp4"] {
            std::fs::write(nas.join(f), f).unwrap();
        }
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        b.set_trash_days(1).unwrap();
        b.save().unwrap();
        a.follow_shares();
        let trashed = |a: &mut Index, name: &str| {
            let id = id_of(a, &format!("@NAS/{name}"));
            a.delete(&id, "a").unwrap();
            a.trash.get_mut(&id).unwrap().at = idn_common::epoch::secs() - 2 * 86_400;
            a.save().unwrap();
            let kept = nas.join(META_DIR).join("trash").join(&id);
            assert!(kept.is_dir());
            (id, kept)
        };
        let (x, kept) = trashed(&mut a, "x.mp4");
        assert!(b.follow_shares());
        b.purge_trash();
        assert!(kept.is_dir() && b.trash.contains_key(&x));
        // The other's days made as few: emptied.
        a.set_trash_days(1).unwrap();
        a.save().unwrap();
        b.follow_shares();
        b.purge_trash();
        assert!(!kept.exists());
        b.save().unwrap();
        assert!(a.follow_shares());
        assert!(a.trash.is_empty());

        // One that may no longer write there: its days don't count, and it empties nothing.
        b.set_trash_days(30).unwrap();
        b.set_share("NAS", Some(false), None).unwrap();
        b.save().unwrap();
        assert_eq!(Index::load(&nas).unwrap().servers.len(), 1);
        a.follow_shares();
        let (y, kept) = trashed(&mut a, "y.mp4");
        b.set_trash_days(1).unwrap();
        b.follow_shares();
        b.purge_trash();
        assert!(kept.is_dir() && b.trash.contains_key(&y));
        a.purge_trash();
        assert!(!kept.exists());
    }

    /// A lock left by a server that stopped is taken over; a live one is waited for.
    #[test]
    fn a_stale_lock_is_taken_over() {
        let (la, nas) = (dir("lock-a"), dir("lock-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let lock = nas.join(META_DIR).join(LOCK_FILE);
        std::fs::write(&lock, b"gone").unwrap();
        let old = SystemTime::now() - LOCK_STALE - Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let x = id_of(&a, "@NAS/x.mp4");
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        assert!(!lock.exists());
        assert_eq!(
            Index::load(&nas).unwrap().holders(&x),
            vec!["show".to_owned()]
        );

        let held = Lock::take(&nas, Wait::Yes).unwrap();
        let busy =
            |wait| Lock::take(&nas, wait).is_err_and(|e| e.kind() == io::ErrorKind::TimedOut);
        let t = Instant::now();
        assert!(busy(Wait::No));
        assert!(t.elapsed() < LOCK_WAIT);
        assert!(busy(Wait::Yes));
        assert!(t.elapsed() >= LOCK_WAIT);
        drop(held);
        assert!(!lock.exists());
    }

    /// A lock held through a long write is kept fresh: not taken for a stale one.
    #[test]
    fn a_held_lock_is_kept_fresh() {
        let nas = dir("fresh-nas");
        let held = Lock::take(&nas, Wait::Yes).unwrap();
        let (meta, lock) = (nas.join(META_DIR), nas.join(META_DIR).join(LOCK_FILE));
        let old = SystemTime::now() - LOCK_STALE - Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&lock)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(stale(&meta, &lock));
        std::thread::sleep(LOCK_REFRESH * 4);
        assert!(!stale(&meta, &lock));
        drop(held);
        assert!(!lock.exists());
    }

    /// A share whose folder is suddenly empty (not mounted): its items kept, nothing
    /// written onto the disk under it; what changed meanwhile written once it's back.
    #[test]
    fn an_emptied_share_is_taken_for_one_not_mounted() {
        let (la, nas, away) = (
            dir("unmounted-a"),
            dir("unmounted-nas"),
            dir("unmounted-away"),
        );
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        let move_all = |from: &Path, to: &Path| {
            for e in std::fs::read_dir(from).unwrap() {
                let e = e.unwrap();
                std::fs::rename(e.path(), to.join(e.file_name())).unwrap();
            }
        };
        move_all(&nas, &away);
        a.rescan();
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        a.follow_shares();
        assert!(super::super::empty_dir(&nas));

        move_all(&away, &nas);
        a.follow_shares();
        assert_eq!(
            Index::load(&nas).unwrap().holders(&x),
            vec!["show".to_owned()]
        );
    }

    /// What this server changed and the share hasn't yet when it goes is kept over a restart,
    /// is written there once the share is back, and then goes from the library's own files.
    #[test]
    fn a_change_the_share_never_got_outlives_a_restart() {
        let (la, base) = (dir("owed-a"), dir("owed-nas"));
        let nas = base.join("nas");
        std::fs::create_dir(&nas).unwrap();
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        std::fs::write(nas.join("y.mp4"), b"yyyy").unwrap();
        let mut a = server(&la, &nas);
        let (x, y) = (id_of(&a, "@NAS/x.mp4"), id_of(&a, "@NAS/y.mp4"));
        assert!(a.part(None).items.is_empty());
        // (Saved as a library's server does: the share's own files written later.)
        a.shares_apart = true;
        a.set_info(&x, "New", &[]).unwrap();
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        drop(a);
        std::fs::rename(&nas, base.join("away")).unwrap();
        std::fs::create_dir(&nas).unwrap();

        let mut b = Index::load(&la).unwrap();
        assert!(b.out("NAS").is_some());
        assert_eq!(b.get(&x).unwrap().title, "New");
        b.rescan();
        b.save().unwrap();
        assert!(super::super::empty_dir(&nas));
        drop(b);
        let mut b = Index::load(&la).unwrap();
        assert_eq!(b.holders(&x), ["show"]);

        std::fs::remove_dir(&nas).unwrap();
        std::fs::rename(base.join("away"), &nas).unwrap();
        b.follow_shares();
        assert!(b.out("NAS").is_none());
        assert_eq!(id_of(&b, "@NAS/y.mp4"), y);
        let there = Index::load(&nas).unwrap();
        assert_eq!(there.get(&x).unwrap().title, "New");
        assert_eq!(there.holders(&x), ["show"]);
        assert!(b.owed_paid.get() && b.part(None).items.is_empty());
    }

    /// A share whose folder went (its mount gone) isn't made again on the disk under it.
    #[test]
    fn a_share_that_went_is_not_made_again() {
        let (la, base) = (dir("went-a"), dir("went-nas"));
        let nas = base.join("nas");
        std::fs::create_dir(&nas).unwrap();
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        std::fs::rename(&nas, base.join("away")).unwrap();
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        a.follow_shares();
        assert!(a.move_to(&x, "@NAS/Sub", None).is_err());
        assert!(a.delete_in_use(&x, "me", &x).is_err());
        assert!(!nas.exists());
        a.rescan();
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
        std::fs::rename(base.join("away"), &nas).unwrap();
        a.follow_shares();
        assert!(!Index::load(&nas).unwrap().holders(&x).is_empty());
    }

    /// Something else in the folder where the share was (the mount point's own files): its
    /// items are kept, and nothing is written there.
    #[test]
    fn a_folder_without_the_shares_index_is_not_the_share() {
        let (la, base) = (dir("bare-a"), dir("bare-nas"));
        let nas = base.join("nas");
        std::fs::create_dir(&nas).unwrap();
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        std::fs::rename(&nas, base.join("away")).unwrap();
        std::fs::create_dir(&nas).unwrap();
        std::fs::write(nas.join("readme.txt"), b"mount point").unwrap();
        a.follow_shares();
        a.rescan();
        a.save().unwrap();
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
        assert!(!nas.join(META_DIR).exists());
        std::fs::remove_dir_all(&nas).unwrap();
        std::fs::rename(base.join("away"), &nas).unwrap();
        a.follow_shares();
        assert!(a.out("NAS").is_none());
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
        assert!(Index::load(&nas).unwrap().items.contains_key(&x));
    }

    /// A share's damaged index met at a start, by a server that has none of its items: left
    /// as it is, the share out of reach, until the file is put right.
    #[test]
    fn a_damaged_share_index_is_not_replaced_at_a_start() {
        let (la, nas) = (dir("hurt-a"), dir("hurt-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let a = server(&la, &nas);
        a.save_whole().unwrap();
        let x = id_of(&a, "@NAS/x.mp4");
        drop(a);
        let file = nas.join(META_DIR).join(super::super::INDEX_FILE);
        let good = std::fs::read(&file).unwrap();
        std::fs::write(&file, &good[..good.len() - 4]).unwrap();
        let mut a = Index::load(&la).unwrap();
        a.rescan();
        a.save().unwrap();
        a.follow_shares();
        assert!(a.out("NAS").is_some_and(|w| w.contains("index.cbor")));
        assert!(a.by_path("@NAS/x.mp4").is_none());
        assert_eq!(std::fs::read(&file).unwrap(), good[..good.len() - 4]);
        std::fs::write(&file, &good).unwrap();
        a.follow_shares();
        a.rescan();
        assert!(a.out("NAS").is_none());
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
    }

    /// A share that is as its files say has no lock taken on it.
    #[test]
    fn nothing_to_write_takes_no_lock() {
        let (la, nas) = (dir("idle-a"), dir("idle-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        a.follow_shares();
        let _held = Lock::take(&nas, Wait::Yes).unwrap();
        assert!(a.write_share("NAS", false, Wait::No).is_ok());
        let x = id_of(&a, "@NAS/x.mp4");
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        assert!(a.write_share("NAS", false, Wait::No).is_err());
    }

    /// A share's index damaged while the server runs: set aside, and written anew from what
    /// the server knows, with the same ids.
    #[test]
    fn a_damaged_share_index_is_set_aside_and_written_anew() {
        let (la, nas) = (dir("mend-a"), dir("mend-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let x = id_of(&a, "@NAS/x.mp4");
        a.save_whole().unwrap();
        let meta = nas.join(META_DIR);
        let file = meta.join(super::super::INDEX_FILE);
        let good = std::fs::read(&file).unwrap();
        let hurt = &good[..good.len() - 4];
        std::fs::write(&file, hurt).unwrap();
        a.follow_shares();
        a.follow_shares();
        assert!(a.out("NAS").is_none());
        assert_eq!(id_of(&a, "@NAS/x.mp4"), x);
        assert_eq!(Index::load(&nas).unwrap().by_path("x.mp4").unwrap().id, x);
        let aside: Vec<PathBuf> = std::fs::read_dir(&meta)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains("index.cbor.damaged-"))
            .collect();
        assert_eq!(aside.len(), 1, "{aside:?}");
        assert_eq!(std::fs::read(&aside[0]).unwrap(), hurt);
    }

    /// The index no longer kept on the share: its items are in the library's own files, with
    /// their ids; and what was deleted before the switch was turned, on or off, comes back.
    #[test]
    fn a_shares_index_is_taken_back_and_its_trash_still_answers() {
        let (la, nas) = (dir("back-a"), dir("back-nas"));
        for f in ["x.mp4", "y.mp4", "z.mp4"] {
            std::fs::write(nas.join(f), f).unwrap();
        }
        let mut a = server(&la, &nas);
        let [x, y, z] = ["x", "y", "z"].map(|n| id_of(&a, &format!("@NAS/{n}.mp4")));
        a.delete(&y, "me").unwrap();
        assert!(nas.join(META_DIR).join("trash").join(&y).exists());
        a.set_shared_index("NAS", false).unwrap();
        a.save().unwrap();
        let own = Index::load(&la).unwrap();
        assert_eq!(id_of(&own, "@NAS/x.mp4"), x);
        assert!(own.trash.contains_key(&y));
        assert_eq!(a.restore(&y).unwrap().path, "@NAS/y.mp4");
        assert_eq!(std::fs::read(nas.join("y.mp4")).unwrap(), b"y.mp4");

        // (The other way: into the library's own trash, then the switch turned on, on a share
        // with no index of its own.)
        a.delete(&z, "me").unwrap();
        assert!(la.join(META_DIR).join("trash").join(&z).exists());
        std::fs::remove_dir_all(nas.join(META_DIR)).unwrap();
        a.set_shared_index("NAS", true).unwrap();
        a.save().unwrap();
        assert!(Index::load(&nas).unwrap().trash.contains_key(&z));
        assert_eq!(a.restore(&z).unwrap().path, "@NAS/z.mp4");
        assert_eq!(std::fs::read(nas.join("z.mp4")).unwrap(), b"z.mp4");
    }

    /// Read and written on the share's own thread, the index let go: the same as at once.
    #[test]
    fn a_share_is_followed_on_a_thread_of_its_own() {
        let (la, lb, nas) = (dir("apart-a"), dir("apart-b"), dir("apart-nas"));
        std::fs::write(nas.join("x.mp4"), b"xxxx").unwrap();
        let mut a = server(&la, &nas);
        let mut b = server(&lb, &nas);
        b.shares_apart = true;
        a.follow_shares();
        let x = id_of(&a, "@NAS/x.mp4");
        a.mark("show", "add", std::slice::from_ref(&x)).unwrap();
        a.save().unwrap();
        wait_for(b.begin_reads(), LOCK_WAIT);
        assert!(b.take_done());
        assert_eq!(b.holders(&x), ["show"]);

        b.mark("other", "add", std::slice::from_ref(&x)).unwrap();
        b.save().unwrap();
        assert!(!a.follow_shares());
        // (What changes while it is written goes with the next write.)
        let writes = b.begin_writes(false, Wait::Yes);
        b.mark("third", "add", std::slice::from_ref(&x)).unwrap();
        assert!(b.begin_writes(false, Wait::Yes).is_empty());
        wait_for(writes, LOCK_WAIT);
        assert!(!b.take_done());
        assert!(a.follow_shares());
        assert_eq!(a.holders(&x), ["other", "show"]);
        wait_for(b.begin_writes(false, Wait::Yes), LOCK_WAIT);
        b.take_done();
        assert!(a.follow_shares());
        assert_eq!(a.holders(&x).len(), 3);
    }
}
