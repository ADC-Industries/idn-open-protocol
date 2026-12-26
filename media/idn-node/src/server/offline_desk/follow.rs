//! The life of a mirror for the offline desk (idn-node.md §N.49), on a thread of its own:
//! [`Follow`] from the recording found in the site's library to the desk started on it,
//! [`Following`] from then until the desk stops, one round after the other.

use super::{Hold, NodeCore, Start, State, Wanted, fetched_root, kept, mirror};
use idn_common::sync::LockOk as _;
use idn_library::{self as lib, recording};
use idn_open_protocol::trust::Enrollment;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::{Duration, Instant};

/// How long a name stays held for the desk that asked about it before it has the list
/// open: time to make it. The library is then told what is open here, without it.
const CLAIM_FOR: Duration = Duration::from_secs(2);

/// A recording's mirror and the desk started on it: what was asked for, whom it is told to
/// and what ends it.
pub(super) struct Follow<'a> {
    /// The Node, held only while it is used: one that ends ends the mirror.
    pub node: &'a Weak<NodeCore>,
    pub e: &'a Arc<Enrollment>,
    /// The recording as it was asked for (its library item's id, or its name).
    pub asked: &'a str,
    pub wanted: &'a Wanted,
    pub progress: &'a Arc<mirror::Progress>,
    /// Set when the desk stops, or is given up.
    pub stop: &'a Arc<AtomicBool>,
}

impl Follow<'_> {
    /// The mirror's whole life: the recording found in the site's library, taken until
    /// every track has its first seconds here, the desk started on it, then kept up with
    /// the recording (one still being made: until it is finished) while the desk's
    /// versions stored in the library go back, until the desk stops (`stop`) or the Node
    /// ends. `before`: a whole copy fetched before, played as it is when the library
    /// can't be reached ([`Self::play_before`]).
    pub fn run(&self, before: Option<(String, PathBuf)>) -> Result<(), String> {
        let (folders, moving, in_use) = {
            let n = self.node.upgrade().ok_or("ending")?;
            let o = &n.offline;
            (o.folders.clone(), o.moving.clone(), o.in_use.clone())
        };
        let Some(_alone) = self.alone(&folders) else {
            return Ok(());
        };
        let (library, id, name) = match (find_in_library(self.e, self.asked), before) {
            (Ok(found), _) => found,
            (Err(x), Some((name, dir))) => return self.play_before(&name, &dir, &in_use, &x),
            (Err(x), None) => return Err(x),
        };
        let library = Arc::new(library);
        let item = kept::Item {
            id,
            name: name.clone(),
        };
        // (In use until this mirror has done its last send: it is dropped before.)
        let (dir, _in_use) = self.room(&library, &item, &moving, &in_use)?;
        let mut m = Following::begin(self, library, &item.id, name, dir)?;
        m.until_ready()?;
        self.start_desk(&m.name, &m.dir, false)?;
        m.keep_up();
        m.end();
        Ok(())
    }

    /// Whether the mirror is to end: stopped, or the Node ending.
    fn ended(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.node.strong_count() == 0
    }

    fn log(&self, line: &str) {
        if let Some(n) = self.node.upgrade() {
            n.log(line);
        }
    }

    /// What of the desk's files in `dir` the library doesn't have, said.
    fn say_left(&self, left: &kept::Left) {
        if let Some(n) = self.node.upgrade() {
            n.offline_desk_unsent(left);
        }
    }

    /// The fetched recordings' folders for this mirror alone: the one before it ends first
    /// (its last send is of the same folders). `None`: ended meanwhile.
    fn alone<'f>(&self, folders: &'f Mutex<()>) -> Option<MutexGuard<'f, ()>> {
        loop {
            match folders.try_lock() {
                Ok(g) => return Some(g),
                Err(TryLockError::Poisoned(g)) => return Some(g.into_inner()),
                Err(TryLockError::WouldBlock) if self.ended() => return None,
                Err(TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// The desk started on `dir` (the Node's state the desk's, unless stopped meanwhile).
    /// `away`: the library is, and nothing is mirrored.
    fn start_desk(&self, name: &str, dir: &Path, away: bool) -> Result<(), String> {
        let n = self.node.upgrade().ok_or("ending")?;
        {
            let mut now = n.offline.now.lock_ok();
            // (Given up meanwhile.)
            if !now.is_of(self.stop) {
                return Ok(());
            }
            let by = now.by().map(str::to_owned);
            *now = State::Starting(Start {
                recording: name.to_owned(),
                asked: self.asked.to_owned(),
                by,
                stop: self.stop.clone(),
            });
        }
        let hold = Hold {
            away,
            progress: self.progress.clone(),
            stop: self.stop.clone(),
        };
        n.offline_desk_run(name, dir, self.wanted, Some(hold), self.stop)
    }

    /// The library away (`why`): the copy in `dir`, fetched before, played as it is. What
    /// the desk makes is sent once the library is back ([`send_when_back`]).
    fn play_before(
        &self,
        name: &str,
        dir: &Path,
        in_use: &kept::InUse,
        why: &str,
    ) -> Result<(), String> {
        self.log(&format!(
            "offline desk on {:?}: {why}; the copy fetched before is played",
            self.asked
        ));
        // (Until the last send: the desk has ended by then.)
        let _in_use = in_use.hold(dir);
        self.start_desk(name, dir, true)?;
        send_when_back(self.e, name, dir, &|l| self.log(l), &|| self.ended());
        if let Some(left) = kept::Left::of(dir) {
            self.say_left(&left);
        }
        Ok(())
    }

    /// Room made for `item`: one is kept, other recordings fetched before are removed,
    /// what the library doesn't have of them sent first or kept ([`kept::make_room`]). The
    /// folder it goes in, held in use.
    fn room(
        &self,
        library: &Arc<lib::Library>,
        item: &kept::Item,
        moving: &Mutex<()>,
        in_use: &kept::InUse,
    ) -> Result<(PathBuf, kept::Held), String> {
        let root = fetched_root(self.node.upgrade().ok_or("ending")?.state_dir());
        let mut send = |old: &Path, of: &str| self.send_rest(library, old, of);
        // (No unsent work is discarded while it is sent; nor this recording's until its
        // mirror has done its last send.)
        let (dir, left, held) = {
            let _moving = moving.lock_ok();
            let (dir, left) = kept::make_room(&root, item, &mut send, &|l| self.log(l))?;
            let held = in_use.hold(&dir);
            (dir, left, held)
        };
        left.iter().for_each(|l| self.say_left(l));
        Ok((dir, held))
    }

    /// The desk's files in `old`, a recording fetched before, that the library doesn't have
    /// sent to its item `of`.
    fn send_rest(&self, library: &Arc<lib::Library>, old: &Path, of: &str) -> Result<(), String> {
        if self.ended() {
            return Err("stopped".into());
        }
        let mut puts = mirror::Puts::begun(old).ok_or("what was sent before can't be read")?;
        let src = mirror::LibrarySource::new(library.clone(), of);
        let name = kept::Item::of(old).map_or_else(|| of.to_owned(), |i| i.name);
        let mut theirs = BTreeMap::new();
        hold_lists(&src, old, &[], &mut theirs)?;
        let log = |l: &str| self.log(l);
        send_back(&src, &mut puts, old, &name, &[], &theirs, true, &log)
    }
}

/// A mirror begun, its desk about to start or playing it.
struct Following<'a> {
    follow: &'a Follow<'a>,
    /// The recording's name, and the mirror's folder.
    name: String,
    dir: PathBuf,
    /// The mark kept fresh while the mirror goes on, whatever its reads take: the desk
    /// follows it.
    _marked: mirror::KeepMarked,
    m: mirror::Mirror<mirror::LibrarySource>,
    puts: mirror::Puts,
    /// The edit lists open on other machines (name → machine), as the library last said,
    /// each marked here for the desk.
    theirs: BTreeMap<String, String>,
    /// The lists open here as last said to the library, and when.
    said: Option<(Vec<String>, Instant)>,
    /// When a name was last held for a desk that asked about it: said again without it
    /// soon after, so one the desk didn't make after all (refused, or made on this
    /// machine only) is another machine's to make.
    claimed: Option<Instant>,
    /// The last line [`Self::once`] logged.
    logged: String,
    /// The mirror's last step failed (said once).
    failing: bool,
}

impl<'a> Following<'a> {
    /// The mirror of library item `id` begun in `dir`, what an earlier one kept there gone
    /// on from.
    fn begin(
        follow: &'a Follow<'a>,
        library: Arc<lib::Library>,
        id: &str,
        name: String,
        dir: PathBuf,
    ) -> Result<Self, String> {
        let source = mirror::LibrarySource::new(library, id);
        let mut m = mirror::Mirror::new(source, &dir, follow.progress.clone());
        // (A list deleted here just before an earlier mirror ended is not taken back: the
        // library is told at the first send.)
        m.had_here(mirror::Puts::taken_away(&dir));
        m.begin()?;
        let marked = mirror::KeepMarked::start(&dir, follow.progress.clone());
        let (listed, taken) = m.desk_files_listed();
        let puts = mirror::Puts::resume(&dir, &listed, &taken);
        // (Without it nobody could tell later what the desk made here.)
        if !dir.join(mirror::SENT).is_file() {
            return Err(format!("{}: can't be written", dir.display()));
        }
        Ok(Following {
            follow,
            name,
            dir,
            _marked: marked,
            m,
            puts,
            theirs: BTreeMap::new(),
            said: None,
            claimed: None,
            logged: String::new(),
            failing: false,
        })
    }

    /// The recording taken until the desk can start on it.
    fn until_ready(&mut self) -> Result<(), String> {
        while !self.m.ready() {
            if self.follow.ended() {
                return Err("stopped".into());
            }
            if !self.m.step()? {
                self.pause(None);
            }
        }
        Ok(())
    }

    /// Round after round while the desk plays; the last once it stopped: its versions and
    /// edit lists stored in the library as it left them, its lists let go.
    fn keep_up(&mut self) {
        loop {
            let last = self.follow.ended();
            // The lists the desk asks about before it makes or opens one: the library's
            // files listed now, and each name held for this machine if nobody has it.
            let asked = recording::asked(&self.dir);
            let more = self.step(&asked);
            self.take_in();
            let open = recording::locked(&self.dir);
            self.tell_lists(&open, &asked, last);
            // (Answered: the desk finds the mark of a list open elsewhere, and the list
            // when the library has it; with the library away, what is here.)
            for n in &asked {
                recording::ask_done(&self.dir, n);
            }
            self.m.keep_only(self.puts.busy(&self.dir, &open));
            self.send(&open, last);
            if last {
                break;
            }
            if !more {
                self.pause(Some(&open));
            }
        }
    }

    /// One step of the mirror; whether there is more to take now. A failure is said once
    /// and tried again each time: the desk plays what is here meanwhile.
    fn step(&mut self, asked: &[String]) -> bool {
        if !asked.is_empty() {
            self.m.look_now();
        }
        match self.m.step() {
            Ok(more) => {
                self.failing = false;
                more
            }
            Err(x) => {
                if !self.failing {
                    self.follow
                        .log(&format!("offline desk on {:?}: the mirror: {x}", self.name));
                }
                self.failing = true;
                false
            }
        }
    }

    /// What the step found: a version or edit list taken away at the library is no longer
    /// the recording's here; one taken from it is in step with it.
    fn take_in(&mut self) {
        self.puts.dropped(&self.dir, &self.m.take_dropped());
        for (f, copy) in self.m.take_fetched() {
            self.puts.fetched(&self.dir, &f, copy);
        }
    }

    /// The library told which edit lists the desk here has `open`, as soon as that changes
    /// and again while it lasts, and the names it has `asked` about; those open elsewhere
    /// marked for the desk. At the `last` round: none is open here any more.
    fn tell_lists(&mut self, open: &[String], asked: &[String], last: bool) {
        let changed = self.said.as_ref().is_none_or(|(o, _)| o != open);
        let again = changed
            || !asked.is_empty()
            || self.claimed.is_some_and(|at| at.elapsed() >= CLAIM_FOR)
            || self
                .said
                .as_ref()
                .is_none_or(|(_, at)| at.elapsed() >= mirror::PUT_EVERY);
        if changed {
            self.puts.hurry();
        }
        if !(again || last) {
            return;
        }
        let mut wanted = open.to_vec();
        wanted.extend(asked.iter().filter(|n| !open.contains(n)).cloned());
        let now_open = if last { &[][..] } else { &wanted[..] };
        // (The library away: the marks here run out by themselves.)
        if let Err(x) = hold_lists(self.m.source(), &self.dir, now_open, &mut self.theirs) {
            self.once(format!("offline desk on {:?}: {x}", self.name));
        }
        self.said = Some((open.to_vec(), Instant::now()));
        self.claimed = (!asked.is_empty()).then(Instant::now);
    }

    /// The desk's files changed here sent back, when that is due or this is the `last`
    /// round.
    fn send(&mut self, open: &[String], last: bool) {
        if !(self.puts.due() || last) {
            return;
        }
        let follow = self.follow;
        let sent = send_back(
            self.m.source(),
            &mut self.puts,
            &self.dir,
            &self.name,
            open,
            &self.theirs,
            last,
            &|l| follow.log(l),
        );
        if let Err(x) = sent {
            self.once(format!(
                "offline desk on {:?}: a mix version or edit list not sent back: {x}",
                self.name
            ));
        }
    }

    /// The marks of the lists open elsewhere taken away; what the library doesn't have
    /// said.
    fn end(&self) {
        for n in self.theirs.keys() {
            recording::hold_clear(&self.dir, n);
        }
        if let Some(left) = kept::Left::of(&self.dir) {
            self.follow.say_left(&left);
        }
    }

    /// `line` logged, unless it was the last one logged so.
    fn once(&mut self, line: String) {
        if line != self.logged {
            self.follow.log(&line);
            self.logged = line;
        }
    }

    /// Waits for the source ([`mirror::POLL`] at most). With the lists `open` here: no
    /// waiting once the desk asks about a list, or opens or lets go of one (the library is
    /// told, and asked, at once).
    fn pause(&self, open: Option<&[String]>) {
        let until = Instant::now() + mirror::POLL;
        while Instant::now() < until && !self.follow.ended() {
            std::thread::sleep(Duration::from_millis(50));
            if open.is_some_and(|o| {
                !recording::asked(&self.dir).is_empty() || recording::locked(&self.dir) != o
            }) {
                break;
            }
        }
    }
}

/// The library told which edit lists of the recording in `dir` are `open` on this machine;
/// those open on other machines (`theirs`: name → machine) marked there for the desk.
fn hold_lists(
    src: &mirror::LibrarySource,
    dir: &Path,
    open: &[String],
    theirs: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let now: BTreeMap<String, String> = src
        .hold(open)?
        .into_iter()
        .filter(|(_, _, mine)| !mine)
        .map(|(n, by, _)| (n, by))
        .collect();
    for n in theirs.keys().filter(|n| !now.contains_key(*n)) {
        recording::hold_clear(dir, n);
    }
    for (n, by) in &now {
        recording::hold_mark(dir, n, by);
    }
    *theirs = now;
    Ok(())
}

/// The desk's files in `dir` changed since they were last sent, sent to the library
/// ([`mirror::Puts::send`]). `last`: nothing is sent after this, so a list kept under a new
/// name (changed here and in the library) goes at once too.
#[allow(clippy::too_many_arguments)]
fn send_back(
    src: &mirror::LibrarySource,
    puts: &mut mirror::Puts,
    dir: &Path,
    name: &str,
    open: &[String],
    theirs: &BTreeMap<String, String>,
    last: bool,
    log: &dyn Fn(&str),
) -> Result<(), String> {
    let held: BTreeSet<String> = theirs.keys().cloned().collect();
    let mut put = |f: &str, b: Option<&[u8]>, from: mirror::From| src.put(f, b, from);
    let mut look = |f: &str| src.copy(f);
    for _ in 0..if last { 3 } else { 1 } {
        let sent = puts.send(dir, open, &held, &mut put, &mut look)?;
        for (was, kept) in &sent.aside {
            log(&format!(
                "offline desk on {name:?}: the edit list {was} was changed here \
                 and in the library: this machine's is kept as {kept}"
            ));
        }
        if sent.aside.is_empty() {
            break;
        }
    }
    Ok(())
}

/// While a desk plays the copy in `dir` with the library away, and once more when it stops:
/// what the desk makes there sent as soon as the library answers, and the edit lists open
/// here and elsewhere told as on a mirror. Nothing is taken from the library.
fn send_when_back(
    e: &Arc<idn_open_protocol::trust::Enrollment>,
    name: &str,
    dir: &Path,
    log: &dyn Fn(&str),
    ended: &dyn Fn() -> bool,
) {
    let (Some(item), Some(mut puts)) = (kept::Item::of(dir), mirror::Puts::begun(dir)) else {
        return;
    };
    let mut src: Option<mirror::LibrarySource> = None;
    let mut theirs: BTreeMap<String, String> = BTreeMap::new();
    let mut said = String::new();
    let mut tried = Instant::now();
    loop {
        let last = ended();
        if last || tried.elapsed() >= mirror::PUT_EVERY {
            if src.is_none() {
                src = lib::Library::find(e.clone(), Duration::from_secs(5))
                    .ok()
                    .map(|l| mirror::LibrarySource::new(Arc::new(l), &item.id));
            }
            if let Some(s) = &src {
                let open = recording::locked(dir);
                let sent = hold_lists(s, dir, &open, &mut theirs)
                    .and_then(|()| send_back(s, &mut puts, dir, name, &open, &theirs, last, log));
                if let Err(x) = sent {
                    if x != said {
                        log(&format!(
                            "offline desk on {name:?}: a mix version or edit list not sent back: {x}"
                        ));
                        said = x;
                    }
                    // (Looked for again: it may be on another machine by then.)
                    src = None;
                }
            }
            tried = Instant::now();
        }
        if last {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for n in theirs.keys() {
        recording::hold_clear(dir, n);
    }
}

/// Recording `asked` (an item's id, or a recording's name) in the site's library: the
/// library, the recording's item id and its name as a folder's.
fn find_in_library(
    e: &Arc<idn_open_protocol::trust::Enrollment>,
    asked: &str,
) -> Result<(lib::Library, String, String), String> {
    let missing = || format!("no recording {asked:?} on this machine or in the site's library");
    let library = lib::Library::find(e.clone(), Duration::from_secs(5)).map_err(|x| {
        format!("no recording {asked:?} on this machine, and no library found in the site ({x})")
    })?;
    let item = match library.item(asked) {
        Ok(i) => i,
        Err(_) => library
            .catalog_of(&[recording::KIND])
            .map_err(|x| format!("the library's catalog: {x}"))?
            .items
            .into_iter()
            .find(|i| i.name() == asked)
            .ok_or_else(missing)?,
    };
    if item.kind != recording::KIND {
        return Err(format!("{asked:?} isn't a recording"));
    }
    let name = lib::safe_file_name(item.name()).ok_or_else(missing)?;
    Ok((library, item.id, name))
}
