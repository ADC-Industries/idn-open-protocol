//! File and list inputs played by a program of their own each (idn-switcher.md §S.18): a
//! clip whose decoding ends the process it runs in ends that one, never the switcher.
//!
//! `idn-codec clip-player` plays the clip as a source at a fixed port of this machine, which
//! the switcher takes like any input: its pictures and sound come through shared memory. It
//! is told what to do on its standard input and says how it is doing on its standard output
//! (`idn_ffmpeg::player::{Command, Report}`), and is kept running by the shared rules
//! (`idn_common::supervisor`), but for one that ran: the next begins at once. A player that
//! died goes on where it was, a list with the item it was at; meanwhile the input keeps its
//! last picture, as one whose source is lost does.
//!
//! A file that ended its player [`BadClip::deaths`] times within [`BadClip::within`] is
//! marked bad: it isn't opened again until it changes, or someone asks for it by hand. A list
//! goes on without it. The marks are kept over the switcher's restart. Only its own fault marks
//! it: players that ended together count once ([`BadClip::together`]), one that somebody
//! stopped not at all, and the last try before the mark is decoded in software, as the file is
//! from then on until it, or the graphics driver, is another.
//!
//! A player says all the time that it is alive, as long as what plays in it gets on; one that
//! stops saying so is ended ([`BadClip::silent`]), and counted. One that waits for its file says
//! that instead, and nothing is held against the file.
//!
//! A player opens the graphics device before it says that it is there, unless it is to decode in
//! software, and says when it begins to: one that ends from there on, or isn't there within
//! [`READY_WITHIN`], is followed by one without the device, and so are all others for a while
//! ([`NO_GPU_FOR`]).
//!
//! Pictures are read by such a program too, one each ([`Clips::picture`]).

use crate::engine::FileStamp;
use crate::service::{BadClip, ClipNodeAway, PictureBounds};
use idn_common::supervisor::{ChildSpec, Event, Keeper, Kept};
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_ffmpeg::player::{
    CLIP_PLAYER, Command, FilePlay, FilePlayer, ListConfig, ListItem, ListPlayer, ListStatus,
    MAX_ITEMS, PlayerState, PlayerStatus, Refused, Report, number_items, show_paths,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

mod driver;
mod marks;
mod pictures;
pub use pictures::PictureFailure;

/// The files that ended their players, by path: when, and which are marked bad.
#[derive(Default)]
struct BadFiles {
    files: BTreeMap<String, Known>,
    /// The graphics driver when a file was last found to need software ([`driver::now`]).
    driver: String,
}

struct Known {
    /// The file as it was then (`None`: an address, or it couldn't be looked at).
    stamp: Option<FileStamp>,
    deaths: VecDeque<Death>,
    bad: bool,
    /// It ended its players wherever a GPU may have decoded it, so often that it is decoded in
    /// software from now on.
    software: bool,
}

/// One time a file ended its player, or several players together.
struct Death {
    at: Instant,
    /// Whose players: each has a number of its own.
    of: Vec<u64>,
}

/// How a player ended.
#[derive(Clone, Copy)]
struct Died {
    /// Whose it was ([`next_number`]).
    of: u64,
    at: Instant,
    /// Nothing but this machine's processor decoded the file: no GPU to blame.
    software: bool,
}

/// A number for whoever plays or reads files: another one each time.
fn next_number() -> u64 {
    static N: AtomicU64 = AtomicU64::new(1);
    N.fetch_add(1, Ordering::Relaxed)
}

/// The most files known; past it the one whose last player ended first is forgotten.
const FILES_MAX: usize = 1000;
/// The most deaths of a file remembered, where fewer than that don't make it bad.
const DEATHS_MAX: usize = 100;

impl BadFiles {
    /// Forgets `path` when it is another file by now.
    fn look(&mut self, path: &str, stamp: Option<FileStamp>) {
        // (One that can't be looked at now hasn't changed: its disk may be back.)
        if stamp.is_some() && self.files.get(path).is_some_and(|k| k.stamp != stamp) {
            self.files.remove(path);
        }
    }

    /// The file `path`, being `stamp`, ended a player: how often it did within `rule`'s time
    /// (several at one moment: once), and whether it is marked bad.
    fn died(
        &mut self,
        path: &str,
        stamp: Option<FileStamp>,
        died: Died,
        rule: BadClip,
    ) -> (u32, bool) {
        self.look(path, stamp);
        if !self.files.contains_key(path) && self.files.len() >= FILES_MAX {
            let oldest = self
                .files
                .iter()
                .min_by_key(|(_, k)| k.deaths.back().map(|d| d.at));
            if let Some(p) = oldest.map(|(p, _)| p.clone()) {
                self.files.remove(&p);
            }
        }
        let k = self.files.entry(path.to_owned()).or_insert(Known {
            stamp,
            deaths: VecDeque::new(),
            bad: false,
            software: false,
        });
        let since = |d: &Death| died.at.saturating_duration_since(d.at);
        k.deaths.retain(|d| since(d) <= rule.within);
        // (The same player again is another death, however soon.)
        let last = k.deaths.back_mut();
        match last.filter(|d| since(d) <= rule.together && !d.of.contains(&died.of)) {
            Some(d) => d.of.push(died.of),
            None => k.deaths.push_back(Death {
                at: died.at,
                of: vec![died.of],
            }),
        }
        let deaths = k.deaths.len() as u32;
        k.software |= !died.software && deaths >= software_after(rule);
        // (With one try, none is left for software.)
        k.bad |= rule.deaths > 0 && deaths >= rule.deaths && (died.software || rule.deaths == 1);
        // (Bounded, also where it is never given up.)
        while k.deaths.len() > (rule.deaths as usize).max(DEATHS_MAX) {
            k.deaths.pop_front();
        }
        (deaths, k.bad)
    }

    /// Whether the next player of `path` at `now` decodes it in software: the last try before
    /// it is marked bad, and any after that.
    fn in_software(&self, path: &str, now: Instant, rule: BadClip) -> bool {
        let lately = |d: &&Death| now.saturating_duration_since(d.at) <= rule.within;
        let deaths = |k: &Known| k.deaths.iter().filter(lately).count() as u32;
        self.files
            .get(path)
            .is_some_and(|k| k.software || deaths(k) >= software_after(rule))
    }

    /// The graphics driver is `now`: with another one the GPU may decode every file again.
    fn driver_is(&mut self, now: String) {
        if self.driver != now {
            for k in self.files.values_mut() {
                k.software = false;
            }
            self.driver = now;
        }
    }

    /// Whether the file `path`, being `stamp` now, is marked bad.
    fn is_bad(&mut self, path: &str, stamp: Option<FileStamp>) -> bool {
        self.look(path, stamp);
        self.files.get(path).is_some_and(|k| k.bad)
    }

    /// Someone asks for it, being `stamp` now: counted anew. (That it needs software stands, if
    /// it is the same file still.)
    fn forget(&mut self, path: &str, stamp: Option<FileStamp>) {
        self.look(path, stamp);
        match self.files.get_mut(path) {
            Some(k) if k.software => {
                k.deaths.clear();
                k.bad = false;
            }
            _ => {
                self.files.remove(path);
            }
        }
    }
}

/// After so many ends of its players a file is decoded in software.
fn software_after(rule: BadClip) -> u32 {
    let tries = match rule.deaths {
        0 => TRIES_AT_ONCE.0,
        n => n.min(TRIES_AT_ONCE.1),
    };
    tries.saturating_sub(1).max(1)
}

/// Told the address of a player whose program ended.
type Ended = Box<dyn Fn(&str) + Send + Sync>;

/// Told the address of a player, and whether it sends unencrypted.
type Unencrypted = Box<dyn Fn(&str, bool) + Send + Sync>;

/// How the switcher's clips are played, and the files marked bad, for all its inputs.
#[derive(Default)]
pub struct Clips {
    in_process: bool,
    no_node: bool,
    node_away: ClipNodeAway,
    rule: BadClip,
    /// The program; `None`: `idn-codec` next to this one.
    exe: Option<PathBuf>,
    bad: Mutex<BadFiles>,
    ended: OnceLock<Ended>,
    unencrypted: OnceLock<Unencrypted>,
    /// The graphics device ended a player as it was opened: when, and the driver then.
    no_gpu: Mutex<Option<(Instant, String)>>,
    /// Where those marked bad are kept.
    marks: Option<Arc<marks::Marks>>,
    /// The largest pictures read, and how long one may take.
    pictures: PictureBounds,
    /// The pictures that failed, by path.
    pictures_failed: Mutex<BTreeMap<String, PictureFailure>>,
    /// Those read in this process that nobody waits for any more, still under way.
    pictures_left: Mutex<Vec<pictures::Left>>,
}

impl Clips {
    /// `in_process`: decoded in the switcher's own process instead; `no_node`: without the
    /// machine's IDN Node; `pictures`: the largest pictures read.
    pub fn new(in_process: bool, no_node: bool, rule: BadClip, pictures: PictureBounds) -> Clips {
        Clips {
            in_process,
            no_node,
            rule,
            pictures,
            ..Default::default()
        }
    }

    /// `what` its players do that start while the machine's IDN Node is away.
    pub fn node_away(mut self, what: ClipNodeAway) -> Clips {
        self.node_away = what;
        self
    }

    /// What its players do that start while the machine's IDN Node is away.
    pub fn when_node_away(&self) -> ClipNodeAway {
        self.node_away
    }

    /// The files marked bad are those kept in `file`, and are kept there.
    pub fn kept_in(mut self, file: PathBuf) -> Clips {
        // (Where none is ever given up, none was.)
        if self.rule.deaths > 0 {
            let (marks, bad) = marks::Marks::read(file);
            self.bad = Mutex::new(bad);
            self.marks = Some(Arc::new(marks));
        }
        self
    }

    /// `f` told the address of each player whose program ended, just before the next one is
    /// started there: whoever takes it needn't find out by its silence.
    pub fn when_ended(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.ended.set(Box::new(f));
    }

    /// `f` told of each player that was to send with the site's encryption, as it is there,
    /// whether it sends without it: the machine's IDN Node didn't answer it. Whoever takes it
    /// refuses it otherwise. Told `false` too once the Node answers such a player (who connects
    /// from then on is encrypted, a connection there is goes on), and when it is gone for good.
    pub fn when_unencrypted(&self, f: impl Fn(&str, bool) + Send + Sync + 'static) {
        let _ = self.unencrypted.set(Box::new(f));
    }

    /// Those of `paths` whose next player decodes them in software.
    fn in_software(&self, paths: impl IntoIterator<Item = String>) -> Vec<String> {
        let driver = driver::now();
        let (mut bad, now) = (self.bad.lock_ok(), Instant::now());
        bad.driver_is(driver);
        let soft = |p: &String| bad.in_software(p, now, self.rule);
        paths.into_iter().filter(soft).collect()
    }

    /// A player was there without the graphics device, after one that opened it wasn't.
    fn gpu_failed(&self, now: Instant) {
        *self.no_gpu.lock_ok() = Some((now, driver::now()));
    }

    /// Whether players that begin at `now` leave the graphics device alone: it ended one lately,
    /// and the driver is the same.
    fn without_gpu(&self, now: Instant) -> bool {
        let mut no = self.no_gpu.lock_ok();
        let over = |n: &mut (Instant, String)| {
            now.saturating_duration_since(n.0) >= NO_GPU_FOR || n.1 != driver::now()
        };
        let _ = no.take_if(over);
        no.is_some()
    }

    /// Whether clips are decoded in the switcher's own process.
    pub fn in_process(&self) -> bool {
        self.in_process
    }

    fn exe(&self) -> PathBuf {
        self.exe
            .clone()
            .unwrap_or_else(|| idn_common::paths::program_or_name("idn-codec"))
    }

    /// Why a file marked bad isn't played.
    fn refusal(&self) -> String {
        format!(
            "it ended its player {} times within {} s, so it isn't played until it changes or \
             is started by hand",
            self.rule.deaths,
            self.rule.within.as_secs()
        )
    }

    fn is_bad(&self, path: &str) -> bool {
        let stamp = stamp_of(path);
        self.change(|b| b.is_bad(path, stamp))
    }

    /// `change` made to what is known of the files, those marked bad kept.
    fn change<R>(&self, change: impl FnOnce(&mut BadFiles) -> R) -> R {
        let mut bad = self.bad.lock_ok();
        let r = change(&mut bad);
        if let Some(m) = &self.marks {
            m.keep(&bad);
        }
        r
    }
}

/// The file `path` as it is now (`None` too for an address). A disk or share that doesn't answer
/// keeps the caller waiting for as long as that takes: never with a lock held that others need,
/// nor on a command's thread.
fn stamp_of(path: &str) -> Option<FileStamp> {
    #[cfg(test)]
    tests::disk_answers(path);
    (!path.contains("://"))
        .then(|| FileStamp::of(Path::new(path)))
        .flatten()
}

/// A file that ended its player, or whose player can't run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub path: String,
    /// How the player ended.
    pub error: String,
    /// The players it ended within [`BadClip::within`] (0: none, its player can't run).
    pub deaths: u32,
    /// The players it ended in all, on this input.
    pub all: u64,
    /// Marked bad.
    pub bad: bool,
    at: Instant,
}

/// How long a player's program has to end once its input is closed.
const GOODBYE: Duration = Duration::from_secs(1);
/// How long a player's program has to be there, before opening its file fails.
const HERE_WITHIN: Duration = Duration::from_secs(20);
/// How long a player has to be there from its start, and again from where it begins to open the
/// graphics device; the Node isn't counted. One that takes longer is ended. (So there is time
/// for the next one, without the device.)
const READY_WITHIN: Duration = Duration::from_secs(10);
/// How often one waiting for its file to open looks whether it is still wanted.
const STILL_WANTED: Duration = Duration::from_millis(100);
/// So long before its end a file that had ended is opened: its last picture is there (at the
/// end itself there is none).
const LAST_PICTURE: Duration = Duration::from_millis(100);
/// How often a file marked bad is looked at for a change.
const LOOK_EVERY: Duration = Duration::from_secs(2);
/// A file that ended its player is played again at once, so many times at least, and at most,
/// whatever [`BadClip::deaths`].
const TRIES_AT_ONCE: (u32, u32) = (3, 10);

/// After the graphics device ended a player as it was opened, players leave it alone for this
/// long.
const NO_GPU_FOR: Duration = Duration::from_secs(600);
/// A list goes on without a file whose player the system kills each time, for this long.
const LEFT_FOR: Duration = Duration::from_secs(600);

/// Said while a player waits for its file.
const FILE_AWAY: &str = "its player waits for the file (its disk, share, server or sender)";
/// Said of a player that was killed and is still there.
const WONT_END: &str = "its player hangs and can't be ended: the system holds it, in a disk's or \
                        the graphics driver's code; the input is back once it ends, or after a \
                        restart of the machine";
/// Said while a player waits for the Node.
const NODE_AWAY: &str = "its player waits for this machine's IDN Node";

/// How often a player says that it is alive, where it may be silent for `silent` (none: as
/// the player has it by itself).
fn alive_every(silent: Duration) -> Duration {
    match silent.is_zero() {
        true => Duration::from_secs(1),
        false => (silent / 5).max(Duration::from_millis(10)),
    }
}

/// Whose player stays at one place for so long is replaced when it is asked for by hand, each
/// of its pictures showing for `picture`: by then the player has said so if it waits for its file
/// (at its second look, where it may be silent for `silent`).
fn stands_after(silent: Duration, picture: Duration) -> Duration {
    (alive_every(silent) * 5 / 2).max(picture.saturating_mul(2))
}

/// How a program ends that was stopped by somebody, by the signals for that (a
/// machine shutting down sends them to all of its programs, in any order; Ctrl+C to all of a
/// terminal's): no file ends one so. A player that handles them ends with 128 and the signal;
/// on Windows, Ctrl+C, its window closed or the session's end give a status of their own.
const STOPPED: [&str; 6] = [
    "signal 15",
    "status 143",
    "signal 2",
    "status 130",
    "status 0xc000013a",
    "status 1073807364",
];
/// Killed, not by its keeper: by the system when memory runs out, say.
const KILLED: [&str; 2] = ["signal 9", "status 137"];

/// Who ended a player's program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// It ended by itself, or hung.
    Itself,
    /// Somebody stopped it ([`STOPPED`]).
    Stopped,
    /// Something killed it ([`KILLED`]).
    Killed,
}

impl By {
    /// Of a program that ended as `exit` says, because of `why`.
    fn of(exit: Option<&str>, why: &str) -> By {
        match exit {
            Some(e) if STOPPED.contains(&e) => By::Stopped,
            // (Its keeper kills one that hangs, and says so.)
            Some(e) if KILLED.contains(&e) && !why.starts_with("hung") => By::Killed,
            _ => By::Itself,
        }
    }
}

/// What a player plays, as asked for, and how it was last said to do.
enum What {
    File {
        path: String,
        /// `None`: only opened so far.
        play: Option<FilePlay>,
        /// Whether it could be opened, once known.
        opened: Option<Result<(), String>>,
        status: PlayerStatus,
        /// It had played to its end when its player died: the next one only shows the last
        /// picture again, until it is told where to go.
        rests: bool,
    },
    List {
        /// Each with its id.
        items: Vec<ListItem>,
        cfg: ListConfig,
        /// The item opened last, by its id.
        at: Option<u64>,
        status: ListStatus,
    },
}

impl What {
    /// Told to a player that begins: what it plays, from where it was.
    /// `software`: the files decoded so.
    fn first_words(&self, software: &[String]) -> Command {
        match self {
            What::File {
                path,
                play,
                status,
                rests,
                ..
            } => Command::File {
                path: path.clone(),
                play: play.clone().map(|p| FilePlay {
                    // (A stream has no place to go on from.)
                    at: match status.duration {
                        Some(_) if *rests => status.position.saturating_sub(LAST_PICTURE),
                        Some(_) => status.position,
                        None => p.at,
                    },
                    paused: p.paused || *rests,
                    software: software.contains(path),
                    ..p
                }),
            },
            What::List { items, cfg, .. } => Command::List {
                items: items.clone(),
                looped: cfg.looped,
                shuffle: cfg.shuffle,
                paused: cfg.paused,
                ten_bit: cfg.ten_bit,
                first: cfg.first,
                refused: cfg.refused.clone(),
                software: software.to_vec(),
            },
        }
    }

    /// Its player waits for the machine's Node: nothing plays, and one being opened is still
    /// waited for.
    fn waits(&mut self) {
        match self {
            What::File { status, .. } => status.state = PlayerState::Failed(NODE_AWAY.into()),
            What::List { status, .. } => {
                status.player = None;
                status.error = Some(NODE_AWAY.into());
            }
        }
    }

    /// The Node answered: what [`waits`](Self::waits) said is over, until its player says
    /// how it does.
    fn goes_on(&mut self) {
        match self {
            What::File {
                status,
                play,
                rests,
                ..
            } => {
                status.state = match play {
                    _ if *rests => PlayerState::Ended,
                    Some(p) if !p.paused => PlayerState::Playing,
                    _ => PlayerState::Paused,
                };
            }
            What::List { status, .. } => status.error = None,
        }
    }

    /// The paths it was given, by the numbers its player says them by.
    fn paths(&self) -> Vec<(u64, String)> {
        match self {
            What::File { path, .. } => vec![(0, path.clone())],
            What::List { items, .. } => items
                .iter()
                .map(|i| (i.id.unwrap_or(0), i.path.clone()))
                .collect(),
        }
    }

    /// The file being played or opened: the one to blame if the player dies.
    fn blamed(&self) -> Option<String> {
        match self {
            What::File { path, .. } => Some(path.clone()),
            What::List { items, at, .. } => {
                let item = items.iter().find(|i| at.is_some() && i.id == *at);
                item.map(|i| i.path.clone())
            }
        }
    }

    /// The file it was at, or begins with.
    fn current(&self) -> Option<String> {
        match self {
            What::File { path, .. } => Some(path.clone()),
            What::List { items, cfg, .. } => {
                items.get(cfg.first.unwrap_or(0)).map(|i| i.path.clone())
            }
        }
    }

    /// Whether it is a list with an item that may play, other than the file `path`: none that is
    /// refused, nor one of `cant_play`.
    fn has_another(&self, path: &str, cant_play: &BTreeSet<u64>) -> bool {
        let What::List { items, cfg, .. } = self else {
            return false;
        };
        let other = |i: &&ListItem| i.path != path;
        items
            .iter()
            .filter(other)
            .any(|i| may_play(i, cfg, cant_play))
    }

    /// At its end: nothing is left to play until it is told to.
    fn at_rest(&self) -> bool {
        match self {
            What::File { status, .. } => status.state == PlayerState::Ended,
            What::List { status, .. } => status.ended,
        }
    }

    /// It can't be played now, because of `why`.
    fn failed(&mut self, why: &str) {
        match self {
            What::File { opened, status, .. } => {
                status.state = PlayerState::Failed(why.to_owned());
                opened.get_or_insert_with(|| Err(why.to_owned()));
            }
            What::List { status, .. } => {
                status.player = None;
                status.error = Some(why.to_owned());
            }
        }
    }
}

/// Whether the item `i` of a list isn't refused, nor one of `cant_play`.
fn may_play(i: &ListItem, cfg: &ListConfig, cant_play: &BTreeSet<u64>) -> bool {
    let skipped = i.id.is_some_and(|id| cant_play.contains(&id));
    !skipped && !cfg.refused.iter().any(|r| r.path == i.path)
}

struct St {
    what: What,
    keeper: Option<Keeper>,
    /// Which keeper: what an earlier one still says is not heard.
    run: u64,
    /// Its program runs and was told what to play: commands go to it.
    told: bool,
    /// Its program said it is there.
    here: bool,
    /// It couldn't send, and why.
    cant: Option<String>,
    /// It asks the machine's IDN Node, and has no answer yet.
    asks_node: bool,
    /// It waits for the machine's IDN Node, before it is there.
    node_away: bool,
    /// It sends without the site's encryption, the Node being away.
    unencrypted: bool,
    /// It waits for its file.
    file_away: bool,
    /// The files it was told to decode in software.
    software: Vec<String>,
    /// It was started without the graphics device.
    no_gpu: bool,
    /// Because its file needs software.
    alone: bool,
    /// Because the one before, with it, was never there.
    gpu_failed: bool,
    /// It began to open the graphics device.
    opens_device: bool,
    /// How long each picture of its file shows (zero: not known).
    picture: Duration,
    /// When the place it says last moved.
    moved: Instant,
    /// Someone asked for another in its place, and it is being ended.
    renewed: bool,
    /// When its players were ended from outside, lately.
    outside: VecDeque<Instant>,
    /// The file whose players the system killed last, and how many one after the other.
    killed: Option<(String, u32)>,
    /// The files a list goes on without for now, because of that: since when.
    left: Vec<(String, Instant)>,
    /// A list's items, by their ids, that couldn't be played when they were last tried (their
    /// files missing, say).
    cant_play: BTreeSet<u64>,
    /// Which skip its player said last (`ListReport::skips`).
    skips: u64,
    /// The place in the list asked for by hand, until it is moved on.
    wants: Option<usize>,
    /// The files being looked at because someone asked for them ([`Shared::look_behind`]).
    looking: Vec<String>,
    /// Its program ended and is started again after a wait.
    waits: bool,
    /// The blamed file as it was when it was opened.
    stamp: Option<FileStamp>,
    failures: Vec<Failure>,
    /// A thread looks for a change of its files marked bad, and for the end of [`LEFT_FOR`].
    looks: bool,
    closed: bool,
}

struct Shared {
    clips: Arc<Clips>,
    /// Whose players these are, where deaths are counted.
    number: u64,
    name: String,
    port: u16,
    /// Sent with the site's encryption.
    site: bool,
    st: Mutex<St>,
    changed: Condvar,
}

/// A file or a list played by a program of its own. Dropping it ends the program.
pub struct ClipPlayer {
    shared: Arc<Shared>,
}

impl ClipPlayer {
    fn make(clips: Arc<Clips>, name: String, with_node: bool, what: What) -> ClipPlayer {
        let site = with_node && !clips.no_node;
        let shared = Arc::new(Shared {
            clips,
            number: next_number(),
            name,
            // (Its own for as long as it is here: the input finds a player started again.)
            port: idn_common::net::kept_port(),
            site,
            st: Mutex::new(St {
                what,
                keeper: None,
                run: 0,
                told: false,
                here: false,
                cant: None,
                asks_node: false,
                node_away: false,
                unencrypted: false,
                file_away: false,
                software: Vec::new(),
                no_gpu: false,
                alone: false,
                gpu_failed: false,
                opens_device: false,
                picture: Duration::ZERO,
                moved: Instant::now(),
                renewed: false,
                outside: VecDeque::new(),
                killed: None,
                left: Vec::new(),
                cant_play: BTreeSet::new(),
                skips: 0,
                wants: None,
                looking: Vec::new(),
                waits: false,
                stamp: None,
                failures: Vec::new(),
                looks: false,
                closed: false,
            }),
            changed: Condvar::new(),
        });
        shared.start(&mut shared.st.lock_ok());
        ClipPlayer { shared }
    }

    /// Opens the file or address `path` in a player named `name`: it plays once
    /// [`play`](Self::play) says so. Waits until it is open, can't be, or `gone` says that
    /// nobody waits for it any more. `asked`: someone asks for it now, so one marked bad is
    /// tried anew. `with_node`: the machine's IDN Node is there, for its encryption.
    pub fn open(
        clips: Arc<Clips>,
        name: String,
        with_node: bool,
        path: &str,
        asked: bool,
        gone: &dyn Fn() -> bool,
    ) -> Result<ClipPlayer, String> {
        if asked {
            let stamp = stamp_of(path);
            clips.change(|b| b.forget(path, stamp));
        } else if clips.is_bad(path) {
            return Err(clips.refusal());
        }
        let what = What::File {
            path: path.to_owned(),
            play: None,
            opened: None,
            status: PlayerStatus {
                state: PlayerState::Paused,
                position: Duration::ZERO,
                duration: None,
                video: None,
                pass_through: Err("off".into()),
                decoder: None,
                decode_ms: 0.0,
                shifted: Duration::ZERO,
                late_pictures: 0,
                caught_up: 0,
                video_errors: 0,
                paced_by: "own",
            },
            rests: false,
        };
        let p = ClipPlayer::make(clips, name, with_node, what);
        let begun = Instant::now();
        let mut st = p.shared.st.lock_ok();
        loop {
            if let What::File {
                opened: Some(r), ..
            } = &st.what
            {
                let r = r.clone();
                drop(st);
                return r.map(|()| p);
            }
            if !st.here && begun.elapsed() >= HERE_WITHIN {
                return Err(match st.node_away || st.asks_node {
                    true => NODE_AWAY.into(),
                    false => "its player doesn't start".into(),
                });
            }
            st = p.shared.changed.wait_timeout_ok(st, STILL_WANTED).0;
            // (Asked without the lock: it is someone else's to answer.)
            drop(st);
            if gone() {
                return Err("no longer waited for".into());
            }
            st = p.shared.st.lock_ok();
        }
    }

    /// Plays the file opened.
    pub fn play(&self, mut how: FilePlay) {
        let mut st = self.shared.st.lock_ok();
        let st = &mut *st;
        if let What::File {
            path, play, status, ..
        } = &mut st.what
        {
            how.software = st.software.contains(path);
            if status.state == PlayerState::Paused && !how.paused {
                status.state = PlayerState::Playing;
            }
            *play = Some(how.clone());
        }
        st.tell(&Command::Play(how));
    }

    /// Plays `items` as a list, in a player named `name`; files marked bad are left out
    /// until they change.
    pub fn list(
        clips: Arc<Clips>,
        name: String,
        with_node: bool,
        mut items: Vec<ListItem>,
        mut cfg: ListConfig,
    ) -> Result<ClipPlayer, String> {
        few_enough(&items)?;
        number_items(&mut items, &[]);
        cfg.refused = refused_of(&clips, &items);
        let failures = cfg.refused.iter().map(|r| marked(&r.path, &r.why));
        let failures: Vec<Failure> = failures.collect();
        let status = ListStatus {
            index: 0,
            count: items.len(),
            item: None,
            player: None,
            paused: cfg.paused,
            ended: false,
            error: None,
            skipped: None,
        };
        let what = What::List {
            items,
            cfg,
            at: None,
            status,
        };
        let p = ClipPlayer::make(clips, name, with_node, what);
        {
            let mut st = p.shared.st.lock_ok();
            st.failures.extend(failures);
            p.shared.look_for_changes(&mut st);
        }
        Ok(p)
    }

    /// Where the switcher takes it from.
    pub fn address(&self) -> String {
        self.shared.address()
    }

    pub fn pause(&self) {
        self.set_paused(true);
    }

    pub fn resume(&self) {
        self.set_paused(false);
    }

    fn set_paused(&self, on: bool) {
        let mut st = self.shared.st.lock_ok();
        let mut starts = false;
        match &mut st.what {
            What::File { play, rests, .. } => {
                if let Some(p) = play {
                    p.paused = on;
                }
                // (At its end, where neither moves it: its player only shows the last
                // picture.)
                if *rests {
                    return;
                }
            }
            What::List { cfg, status, .. } => {
                cfg.paused = on;
                // (Played again after its end: from the start.)
                if !on && status.ended {
                    cfg.first = None;
                    starts = true;
                }
            }
        }
        st.tell(&if on { Command::Pause } else { Command::Resume });
        if starts {
            self.shared.wake(&mut st);
        }
    }

    /// Jumps to `to` in the file.
    pub fn seek(&self, to: Duration) {
        let mut st = self.shared.st.lock_ok();
        let mut goes_on = false;
        if let What::File {
            play,
            status,
            rests,
            ..
        } = &mut st.what
        {
            if let Some(p) = play {
                p.at = to;
                goes_on = *rests && !p.paused;
            }
            *rests = false;
            status.position = to;
        }
        st.tell(&Command::Seek(to));
        if goes_on {
            // (Its player was opened paused, to show the last picture.)
            st.tell(&Command::Resume);
            if st.waits {
                self.shared.start(&mut st);
            }
        }
        self.shared.wake(&mut st);
    }

    pub fn next(&self) {
        self.step(Command::Next, |at, n| (at + 1) % n);
    }

    pub fn previous(&self) {
        self.step(Command::Previous, |at, n| (at + n - 1) % n);
    }

    /// Plays the item at `place`; nothing when there is none.
    pub fn goto(&self, place: usize) {
        self.step(
            Command::Goto(place),
            |at, n| {
                if place < n { place } else { at }
            },
        );
    }

    /// The list's item showing, from its start.
    pub fn restart(&self) {
        self.step(Command::Restart, |at, _| at);
    }

    /// The list moved by `c`; without a player to tell, `to` gives the place it starts at,
    /// from the one it was at and the number of items.
    fn step(&self, c: Command, to: impl FnOnce(usize, usize) -> usize) {
        let mut st = self.shared.st.lock_ok();
        st.wants = st.wants.filter(|w| c == Command::Goto(*w));
        if st.tell(&c) {
            return;
        }
        if let What::List {
            items, cfg, status, ..
        } = &mut st.what
            && !items.is_empty()
        {
            let was = cfg.first.unwrap_or(status.index).min(items.len() - 1);
            cfg.first = Some(to(was, items.len()));
        }
        self.shared.wake(&mut st);
    }

    /// Replaces the list's items, as [`ListPlayer::set_items`] does. No disk is asked: a file
    /// marked bad that is another by now is played once the next look finds that
    /// ([`LOOK_EVERY`]).
    pub fn set_items(&self, mut new: Vec<ListItem>) -> Result<(), String> {
        few_enough(&new)?;
        let bad = marked_of(&self.shared.clips, &new);
        let mut st = self.shared.st.lock_ok();
        let st = &mut *st;
        let What::List {
            items, cfg, status, ..
        } = &mut st.what
        else {
            return Err("not a list".into());
        };
        number_items(&mut new, items);
        if let Some(id) = cfg.first.and_then(|f| items.get(f)).and_then(|i| i.id) {
            cfg.first = new.iter().position(|i| i.id == Some(id));
        }
        items.clone_from(&new);
        status.count = items.len();
        let gone = |path: &str| !new.iter().any(|i| i.path == path);
        st.failures.retain(|f| !gone(&f.path));
        for r in &bad {
            if !st.failures.iter().any(|f| f.path == r.path) {
                st.failures.push(marked(&r.path, &r.why));
            }
        }
        cfg.refused = bad;
        // (Those left for now are tried again.)
        st.left.clear();
        st.cant_play.clear();
        st.wants = None;
        let refused = Command::Refused(cfg.refused.clone());
        st.tell(&refused);
        st.tell(&Command::Items(new));
        self.shared.look_for_changes(st);
        Ok(())
    }

    /// The list's items as last given, each with its id.
    pub fn items(&self) -> Vec<ListItem> {
        match &self.shared.st.lock_ok().what {
            What::List { items, .. } => items.clone(),
            What::File { .. } => Vec::new(),
        }
    }

    /// Someone asks for the file, or for the list's item at `place`, by hand: one marked bad
    /// is tried anew, a player that waits to be started again is started now, and one whose
    /// file should play but stays where it is is replaced. So is one that decodes the file in
    /// software because of what it was before, once its disk has answered
    /// ([`Shared::look_behind`]): this waits for no disk.
    pub fn asked(&self, place: Option<usize>) {
        let mut st = self.shared.st.lock_ok();
        let st = &mut *st;
        let path = match &mut st.what {
            What::File { path, .. } => path.clone(),
            What::List { items, cfg, .. } => {
                let Some(item) = place.and_then(|p| items.get(p)) else {
                    return;
                };
                let path = item.path.clone();
                cfg.refused.retain(|r| r.path != path);
                path
            }
        };
        st.wants = place;
        // (What it is now isn't known yet.)
        self.shared.clips.change(|b| b.forget(&path, None));
        self.shared.look_behind(st, &path, place);
        st.failures.retain(|f| f.path != path || !f.bad);
        st.left.retain(|l| l.0 != path);
        let plays = matches!(
            &st.what,
            What::File { play: Some(p), status, .. }
                if !p.paused && status.state == PlayerState::Playing
        );
        let after = stands_after(self.shared.clips.rule.silent, st.picture);
        let stands = plays && !st.file_away && st.moved.elapsed() >= after;
        if stands && st.told && st.here {
            if let Some(k) = &st.keeper {
                st.renewed = true;
                k.renew();
            }
            return;
        }
        self.shared.try_again(st);
    }

    /// A file's status.
    pub fn file_status(&self) -> Option<PlayerStatus> {
        let st = self.shared.st.lock_ok();
        match &st.what {
            What::File { status, .. } => Some(PlayerStatus {
                state: match st.wont_end() {
                    true => PlayerState::Failed(WONT_END.into()),
                    false => status.state.clone(),
                },
                ..status.clone()
            }),
            What::List { .. } => None,
        }
    }

    /// A list's status.
    pub fn list_status(&self) -> Option<ListStatus> {
        let st = self.shared.st.lock_ok();
        match &st.what {
            What::List { status, .. } if st.wont_end() => Some(ListStatus {
                player: None,
                error: Some(WONT_END.into()),
                ..status.clone()
            }),
            What::List { status, .. } => Some(status.clone()),
            What::File { .. } => None,
        }
    }

    /// The files that ended its player, at `now`: those marked bad, and the others until the
    /// player runs again and [`BadClip::within`] is over; and the one whose player waits for the
    /// machine's Node or for the file, or can't be ended.
    pub fn failures(&self, now: Instant) -> Vec<Failure> {
        let mut st = self.shared.st.lock_ok();
        let st = &mut *st;
        let within = self.shared.clips.rule.within;
        let runs = !st.waits;
        st.failures
            .retain(|f| f.bad || !runs || now.saturating_duration_since(f.at) <= within);
        let mut all = st.failures.clone();
        let all_is = [
            (st.wont_end(), WONT_END),
            (st.node_away, NODE_AWAY),
            (st.file_away, FILE_AWAY),
        ];
        if let Some((_, what)) = all_is.into_iter().find(|w| w.0) {
            // (Beside what is known of its deaths, which stands.)
            let path = st.what.blamed().or_else(|| st.what.current());
            let path = path.unwrap_or_default();
            match all.iter_mut().find(|f| f.path == path) {
                Some(f) => f.error = what.into(),
                None => all.push(Failure {
                    path,
                    error: what.into(),
                    deaths: 0,
                    all: 0,
                    bad: false,
                    at: now,
                }),
            }
        }
        all
    }
}

impl Drop for ClipPlayer {
    fn drop(&mut self) {
        let (keeper, unencrypted) = {
            let mut st = self.shared.st.lock_ok();
            st.closed = true;
            st.told = false;
            (st.keeper.take(), std::mem::take(&mut st.unencrypted))
        };
        // (Its port may be another's soon.)
        if unencrypted {
            self.shared.says_unencrypted(false);
        }
        // (Without the lock: its last words wait for it.)
        if let Some(k) = keeper {
            k.stop();
        }
    }
}

fn few_enough(items: &[ListItem]) -> Result<(), String> {
    match items.len() > MAX_ITEMS {
        true => Err(format!("at most {MAX_ITEMS} items")),
        false => Ok(()),
    }
}

/// The files of `items` marked bad.
fn refused_of(clips: &Clips, items: &[ListItem]) -> Vec<Refused> {
    let mut out: Vec<Refused> = Vec::new();
    // (Nothing is marked, mostly: no disk is asked.)
    if clips.bad.lock_ok().files.is_empty() {
        return out;
    }
    for i in items {
        if !out.iter().any(|r| r.path == i.path) && clips.is_bad(&i.path) {
            out.push(Refused {
                path: i.path.clone(),
                why: clips.refusal(),
            });
        }
    }
    out
}

/// As [`refused_of`], by the marks alone: no disk is asked whether a file is another by now.
fn marked_of(clips: &Clips, items: &[ListItem]) -> Vec<Refused> {
    let bad = clips.bad.lock_ok();
    let is_bad = |i: &&ListItem| bad.files.get(&i.path).is_some_and(|k| k.bad);
    let paths: BTreeSet<&str> = items.iter().filter(is_bad).map(|i| &*i.path).collect();
    let refused = |path: &str| Refused {
        path: path.to_owned(),
        why: clips.refusal(),
    };
    paths.into_iter().map(refused).collect()
}

/// A file marked bad already, by another input or before.
fn marked(path: &str, why: &str) -> Failure {
    Failure {
        path: path.to_owned(),
        error: why.to_owned(),
        deaths: 0,
        all: 0,
        bad: true,
        at: Instant::now(),
    }
}

impl St {
    /// Tells its player `c`, if one is there to be told.
    fn tell(&self, c: &Command) -> bool {
        self.told && self.keeper.as_ref().is_some_and(|k| k.tell(c.line()))
    }

    /// Whether any of its files isn't played: marked bad, or left for now.
    fn has_left_out(&self) -> bool {
        self.failures.iter().any(|f| f.bad) || !self.left.is_empty()
    }

    /// Whether its program was killed and is still there.
    fn wont_end(&self) -> bool {
        self.keeper.as_ref().is_some_and(Keeper::wont_end)
    }

    /// `path` ended its player, or (`count` `None`) its player can't run.
    fn note(&mut self, path: String, error: String, count: Option<(u32, bool)>, now: Instant) {
        let was = self.failures.iter().position(|f| f.path == path);
        let was = was.map(|i| self.failures.remove(i));
        let (deaths, bad) = count.unwrap_or((0, false));
        self.failures.push(Failure {
            path,
            error,
            deaths,
            all: was.map_or(0, |f| f.all) + u64::from(count.is_some()),
            bad,
            at: now,
        });
    }
}

impl Shared {
    /// Where its player is taken from.
    fn address(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// Starts its program, in place of the one there was.
    fn start(self: &Arc<Self>, st: &mut St) {
        if st.closed {
            return;
        }
        st.run += 1;
        (st.told, st.here, st.waits) = (false, false, false);
        (st.cant, st.node_away, st.opens_device) = (None, false, false);
        st.asks_node = false;
        (st.file_away, st.renewed, st.moved) = (false, false, Instant::now());
        // (A list's other files may want the GPU: it is told which don't.)
        let alone = match &st.what {
            What::File { path, .. } => !self.clips.in_software([path.clone()]).is_empty(),
            What::List { .. } => false,
        };
        st.alone = alone;
        st.no_gpu = st.gpu_failed || alone || self.clips.without_gpu(Instant::now());
        let (run, me) = (st.run, Arc::downgrade(self));
        let silent = self.clips.rule.silent;
        let needs_node = self.site && self.clips.node_away == ClipNodeAway::Wait;
        let mut spec = ChildSpec::new(self.clips.exe())
            .args([
                CLIP_PLAYER.to_owned(),
                "--name".to_owned(),
                self.name.clone(),
                "--port".to_owned(),
                self.port.to_string(),
            ])
            .args(self.site.then(|| "--site".to_owned()))
            .args(needs_node.then(|| "--needs-node".to_owned()))
            .args(st.no_gpu.then(|| "--software".to_owned()))
            .args([
                "--alive-ms".to_owned(),
                alive_every(silent).as_millis().to_string(),
            ])
            .talks(GOODBYE)
            .ready_within(READY_WITHIN)
            // (Why it ended is its last line: not a report. An address in one is shown
            // without its secrets where the state and the events are made.)
            .mask(|line| match line.starts_with(Report::MARK) {
                true => String::new(),
                false => line.to_owned(),
            })
            .watch(move |kept, e| {
                let Some(shared) = me.upgrade() else { return };
                match e {
                    Event::Started => shared.started(run, kept),
                    Event::Line {
                        text,
                        error_output: false,
                    } => {
                        if let Some(r) = Report::from_line(text) {
                            shared.hears(run, kept, r);
                        }
                    }
                    Event::Line { .. } => {}
                    Event::Ended { why } => {
                        let exit = kept.state().last_exit;
                        shared.ended(run, why, By::of(exit.as_deref(), why), Instant::now());
                    }
                }
            });
        if !silent.is_zero() {
            spec = spec.silent_most(silent);
        }
        st.keeper = Some(Keeper::start(spec));
    }

    /// The state, when `run` is the player there is.
    fn of_run(&self, run: u64) -> Option<MutexGuard<'_, St>> {
        let st = self.st.lock_ok();
        (st.run == run && !st.closed).then_some(st)
    }

    /// Its program runs: told what to play.
    fn started(&self, run: u64, kept: &Kept) {
        let Some((path, paths)) = self
            .of_run(run)
            .map(|st| (st.what.blamed(), st.what.paths()))
        else {
            return;
        };
        // (Without the lock: a disk that doesn't answer holds up this player alone.)
        let stamp = path.as_deref().and_then(stamp_of);
        if let Some(p) = &path {
            self.clips.change(|b| b.look(p, stamp));
        }
        let software = self.clips.in_software(paths.into_iter().map(|p| p.1));
        if let Some(mut st) = self.of_run(run) {
            st.stamp = stamp;
            if st.alone && software.is_empty() {
                // (Another file than the one that needed software: the next one may use the
                // graphics device.)
                st.renewed = true;
                kept.renew();
                return;
            }
            // (None of a list's items is opened yet, so none is to blame.)
            if let What::List { at, .. } = &mut st.what {
                *at = None;
            }
            st.waits = false;
            // (It counts its skips from the first again, and asks the Node anew.)
            st.skips = 0;
            st.told = true;
            let words = st.what.first_words(&software);
            st.software = software;
            st.tell(&words);
        }
    }

    /// Looks whether `path`, asked for by hand (at `place`, in a list), is still the file that
    /// needed software, on a thread of its own: a disk that doesn't answer holds up that thread
    /// alone. No disk is asked where nothing is known of the file.
    fn look_behind(self: &Arc<Self>, st: &mut St, path: &str, place: Option<usize>) {
        let known = self.clips.bad.lock_ok().files.contains_key(path);
        let looks = st.looking.iter().any(|p| p == path);
        if looks || path.contains("://") || !(known || st.software.iter().any(|p| p == path)) {
            return;
        }
        let (me, of) = (Arc::downgrade(self), path.to_owned());
        let started = std::thread::Builder::new()
            .name("idn-clip-asked".into())
            .spawn(move || {
                let stamp = stamp_of(&of);
                if let Some(s) = me.upgrade() {
                    s.looked(&of, place, stamp);
                }
            });
        if started.is_ok() {
            st.looking.push(path.to_owned());
        }
    }

    /// The file `path`, asked for by hand, is `stamp` now: where it is another than the one that
    /// needed software, a player that decodes it so is replaced, unless its list was moved on
    /// meanwhile.
    fn looked(&self, path: &str, place: Option<usize>, stamp: Option<FileStamp>) {
        self.clips.change(|b| b.look(path, stamp));
        let soft = !self.clips.in_software([path.to_owned()]).is_empty();
        let mut st = self.st.lock_ok();
        let st = &mut *st;
        st.looking.retain(|p| p != path);
        // (One that isn't told what to play yet looks by itself.)
        if soft || st.closed || !st.told || !st.software.iter().any(|p| p == path) {
            return;
        }
        if let What::List { items, cfg, .. } = &mut st.what {
            let at = place.filter(|_| st.wants == place);
            if at.and_then(|p| items.get(p)).is_none_or(|i| i.path != path) {
                return;
            }
            // (Its next player begins there.)
            cfg.first = place;
        }
        if let Some(k) = &st.keeper {
            st.renewed = true;
            k.renew();
        }
    }

    /// Whoever takes it is told whether it sends without the site's encryption. (Without the
    /// lock: it goes to the switcher's inputs.)
    fn says_unencrypted(&self, on: bool) {
        if let Some(f) = self.clips.unencrypted.get() {
            f(&self.address(), on);
        }
    }

    /// Its program says `r`.
    fn hears(&self, run: u64, kept: &Kept, r: Report) {
        // (Its keeper heard it, which is what it is for.)
        if matches!(r, Report::Alive | Report::Waits) {
            if let Some(mut st) = self.of_run(run) {
                st.file_away = r == Report::Waits;
            }
            return;
        }
        if matches!(r, Report::Hello | Report::AsksNode | Report::NodeAway) {
            // (The Node is waited for as long as it takes.)
            kept.ready();
        }
        if r == Report::OpensDevice {
            // (However long it took to get this far.)
            kept.ready_anew();
        }
        if let Report::Opening { id } = r {
            let path = {
                let Some(mut st) = self.of_run(run) else {
                    return;
                };
                let What::List { items, at, cfg, .. } = &mut st.what else {
                    return;
                };
                *at = Some(id);
                let place = items.iter().position(|i| i.id == Some(id));
                cfg.first = place.or(cfg.first);
                let path = place.map(|p| items[p].path.clone());
                st.wants = st.wants.filter(|_| st.wants == place);
                path
            };
            let stamp = path.as_deref().and_then(stamp_of);
            if let Some(mut st) = self.of_run(run) {
                st.stamp = stamp;
                if st.killed.as_ref().map(|k| &k.0) != path.as_ref() {
                    st.killed = None;
                }
            }
            return;
        }
        let Some(mut held) = self.of_run(run) else {
            return;
        };
        let st = &mut *held;
        let paths = st.what.paths();
        let r = r.errors(|e| show_paths(e, &paths));
        let mut sends = None;
        let plays =
            |s: &PlayerStatus| matches!(s.state, PlayerState::Playing | PlayerState::Paused);
        match (r, &mut st.what) {
            (Report::NodeAway, what) => {
                st.node_away = true;
                what.waits();
            }
            (Report::AsksNode, _) => {
                // (What the one before did says nothing of this one.)
                (st.asks_node, st.unencrypted) = (true, false);
            }
            (Report::Unencrypted, _) => st.unencrypted = true,
            (Report::Encrypted, _) => {
                if std::mem::take(&mut st.unencrypted) {
                    sends = Some(false);
                }
            }
            (Report::OpensDevice, what) => {
                (st.opens_device, st.asks_node) = (true, false);
                if std::mem::take(&mut st.node_away) {
                    what.goes_on();
                }
            }
            (Report::Hello, what) => {
                (st.here, st.asks_node) = (true, false);
                sends = self.site.then_some(st.unencrypted);
                if std::mem::take(&mut st.gpu_failed) {
                    self.clips.gpu_failed(Instant::now());
                }
                if std::mem::take(&mut st.node_away) {
                    what.goes_on();
                }
            }
            (Report::Opened { picture }, What::File { opened, .. }) => {
                *opened = Some(Ok(()));
                st.picture = picture;
            }
            (Report::Refused { error }, What::File { opened, status, .. }) => {
                opened.get_or_insert_with(|| Err(error.clone()));
                status.state = PlayerState::Failed(error);
            }
            (Report::File(s), What::File { status, rests, .. }) => {
                let shows = plays(&s);
                if shows {
                    kept.ran_well();
                }
                if (s.position, &s.state) != (status.position, &status.state) {
                    st.moved = Instant::now();
                }
                // (Its last picture shown again: still at its end.)
                *status = match *rests && shows {
                    true => PlayerStatus {
                        state: PlayerState::Ended,
                        position: status.position,
                        ..s
                    },
                    false => s,
                };
            }
            (
                Report::List(l),
                What::List {
                    items, status, cfg, ..
                },
            ) => {
                // (The one skipped last is said for as long as others play. One that is refused
                // is skipped too.)
                // (The same one skipped again is said by another number.)
                let new = std::mem::replace(&mut st.skips, l.skips) != l.skips;
                if new
                    && let Some((id, _)) = &l.skipped
                    && let Some(i) = items.iter().find(|i| i.id == Some(*id))
                    && may_play(i, cfg, &st.cant_play)
                {
                    st.cant_play.insert(*id);
                }
                if l.player.as_ref().is_some_and(plays) {
                    kept.ran_well();
                    if let Some(id) = l.item {
                        st.cant_play.remove(&id);
                    }
                }
                *status = l.status(items);
                // Those left for now are back where nothing else plays after all.
                let left = |path: &String| st.left.iter().any(|l| l.0 == *path);
                if !st.left.is_empty() && !items.iter().any(|i| may_play(i, cfg, &st.cant_play)) {
                    cfg.refused.retain(|r| !left(&r.path));
                    let refused = Command::Refused(cfg.refused.clone());
                    st.left.clear();
                    st.tell(&refused);
                }
            }
            (Report::CantSend { error }, _) => st.cant = Some(error),
            _ => {}
        }
        drop(held);
        if let Some(unencrypted) = sends {
            self.says_unencrypted(unencrypted);
        }
        self.changed.notify_all();
    }

    /// Its program ended (`why`) at `now`: counted against the file it had, unless it
    /// couldn't run or send at all, or another ended it (`by`).
    fn ended(self: &Arc<Self>, run: u64, why: &str, by: By, now: Instant) {
        // (Without the lock: it goes to the switcher's inputs.)
        let is_ours = self.of_run(run).is_some();
        if let Some(f) = self.clips.ended.get().filter(|_| is_ours) {
            f(&self.address());
        }
        let Some(mut st) = self.of_run(run) else {
            return;
        };
        let st = &mut *st;
        let ran = std::mem::take(&mut st.told);
        let here = std::mem::take(&mut st.here);
        let opens_device = std::mem::take(&mut st.opens_device);
        let cant = st.cant.take();
        (st.node_away, st.file_away) = (false, false);
        if std::mem::take(&mut st.renewed) {
            // (Someone asked for it: at once, with nothing held against the file.)
            self.start(st);
            self.changed.notify_all();
            return;
        }
        let at_rest = st.what.at_rest();
        let blamed = st.what.blamed();
        let Some(path) = blamed.clone().filter(|_| here && cant.is_none()) else {
            let path = blamed.or_else(|| st.what.current());
            if ran && opens_device && cant.is_none() && by == By::Itself {
                // It was opening the graphics device: the next one doesn't. What it said last
                // stands, as it may be there in a moment.
                let why = format!("its player can't run with the graphics device: {why}");
                idn_open_protocol::log::log(&format!(
                    "switcher: {}: {why}; trying without it",
                    self.name
                ));
                st.note(path.unwrap_or_default(), why, None, now);
                st.gpu_failed = true;
                self.start(st);
                self.changed.notify_all();
                return;
            }
            // (Its keeper starts it again after its wait. Nor is the device to blame.)
            (st.waits, st.gpu_failed) = (true, false);
            let why = format!("its player can't run: {}", cant.as_deref().unwrap_or(why));
            st.what.failed(&why);
            st.note(path.unwrap_or_default(), why, None, now);
            self.changed.notify_all();
            return;
        };
        let rule = self.clips.rule;
        let stamp = st.stamp;
        let software = st.no_gpu || st.software.contains(&path);
        let lately = |t: &Instant| now.saturating_duration_since(*t) <= rule.within;
        st.outside.retain(lately);
        if by != By::Itself {
            st.outside.push_back(now);
        }
        let outside = st.outside.len() as u32;
        let count = match by {
            By::Stopped | By::Killed => (0, false),
            By::Itself => {
                let died = Died {
                    of: self.number,
                    at: now,
                    software,
                };
                self.clips.change(|b| b.died(&path, stamp, died, rule))
            }
        };
        // (An address the program spoke of stays without its secrets.)
        let shown = crate::address::hide_password(&path);
        let why = why.replace(&path, &shown);
        // (One stopped once or twice is nothing to tell.)
        let few = outside <= TRIES_AT_ONCE.0;
        let kills = match (by, st.killed.take()) {
            (By::Killed, Some((p, n))) if p == path => n + 1,
            (By::Killed, _) => 1,
            _ => 0,
        };
        // (Nothing is known against the file, but a list may have others to show.)
        let left = kills >= TRIES_AT_ONCE.0 && st.what.has_another(&path, &st.cant_play);
        if kills > 0 && !left {
            st.killed = Some((path.clone(), kills));
        }
        let mut error = match by {
            By::Itself => format!("its player {why}"),
            By::Killed => {
                format!("its player was killed by the system, out of memory perhaps: {why}")
            }
            By::Stopped => format!(
                "its player was stopped from outside, {outside} times within {} s: {why}",
                rule.within.as_secs()
            ),
        };
        if left {
            error += &format!(
                "; {kills} times, so the list goes on without it for {} minutes",
                LEFT_FOR.as_secs() / 60
            );
        }
        idn_open_protocol::log::log(&format!(
            "switcher: {}: {shown}: {error} ({} within {} s{}{})",
            self.name,
            count.0,
            rule.within.as_secs(),
            if software { ", in software" } else { "" },
            if count.1 { ": marked bad" } else { "" },
        ));
        match by {
            By::Itself => st.note(path.clone(), error.clone(), Some(count), now),
            By::Stopped if few => {}
            By::Stopped | By::Killed => st.note(path.clone(), error.clone(), None, now),
        }
        if at_rest {
            // It had played to its end, and shows its last picture still. A file is opened
            // there again, for whoever comes to watch it; the rest has nothing to start
            // until it is told to play.
            let again = match &mut st.what {
                What::File { status, rests, .. } if status.duration.is_some() => {
                    *rests = true;
                    !count.1
                }
                _ => false,
            };
            match again {
                true => st.waits = true,
                false => st.keeper = None,
            }
            self.look_for_changes(st);
            return;
        }
        let (_, bad) = count;
        let tries = rule.deaths.clamp(TRIES_AT_ONCE.0, TRIES_AT_ONCE.1);
        // It ran: the next begins at once, but for one that ends again and again without
        // being marked, which waits as its keeper has it. (Not before it was tried in
        // software. One that is ended from outside again and again waits likewise.)
        let at_once = match by {
            By::Itself => count.0 < tries || !software,
            By::Stopped | By::Killed => few,
        };
        match &mut st.what {
            What::File { .. } if bad => {
                st.keeper = None;
                st.what.failed(&self.clips.refusal());
            }
            What::List { cfg, .. } if bad => {
                // On with the others at once.
                cfg.refused.push(Refused {
                    path,
                    why: self.clips.refusal(),
                });
                self.start(st);
            }
            What::List { cfg, .. } if left => {
                cfg.refused.push(Refused {
                    path: path.clone(),
                    why: error,
                });
                st.left.push((path, now));
                // (The next file's are its own.)
                st.outside.clear();
                self.start(st);
            }
            // (What it said last stands: its place is there again in a moment.)
            _ if at_once => self.start(st),
            _ => {
                st.waits = true;
                let why = match st.what {
                    What::File { .. } => error,
                    What::List { .. } => format!("{path}: {error}"),
                };
                st.what.failed(&why);
            }
        }
        self.look_for_changes(st);
        self.changed.notify_all();
    }

    /// Starts its player if it is at rest: not one whose file is marked bad.
    fn wake(self: &Arc<Self>, st: &mut St) {
        let bad = matches!(st.what, What::File { .. }) && st.failures.iter().any(|f| f.bad);
        if st.keeper.is_none() && !bad {
            self.start(st);
        }
    }

    /// Its files may be tried again: its player started if it waits or is at rest because
    /// one was marked bad, else told.
    fn try_again(self: &Arc<Self>, st: &mut St) {
        let failed = matches!(
            &st.what,
            What::File { status, .. } if matches!(status.state, PlayerState::Failed(_))
        );
        let rests = matches!(&st.what, What::File { rests: true, .. });
        if st.waits || ((failed || rests) && st.keeper.is_none()) {
            self.start(st);
        } else if let What::List { cfg, .. } = &st.what {
            st.tell(&Command::Refused(cfg.refused.clone()));
        } else if failed && !st.node_away {
            // (One that waits for the Node was told what to play.)
            let words = st.what.first_words(&st.software);
            st.tell(&words);
        }
    }

    /// Looks for a change of its files marked bad, while there are any, on a thread of its
    /// own.
    fn look_for_changes(self: &Arc<Self>, st: &mut St) {
        if st.looks || !st.has_left_out() {
            return;
        }
        let me = Arc::downgrade(self);
        let started = std::thread::Builder::new()
            .name("idn-clip-look".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(LOOK_EVERY);
                    if !me.upgrade().is_some_and(|s| s.look_again()) {
                        return;
                    }
                }
            });
        st.looks = started.is_ok();
    }

    /// One look at its files marked bad: those that changed, or were asked for on another
    /// input, are tried again, and so are those left for now once [`LEFT_FOR`] is over. Whether
    /// any are still left out.
    fn look_again(self: &Arc<Self>) -> bool {
        let bad: Vec<String> = {
            let st = self.st.lock_ok();
            let mut bad = Vec::new();
            if !st.closed {
                bad.extend(st.failures.iter().filter(|f| f.bad).map(|f| f.path.clone()));
            }
            bad
        };
        // (Without the lock, as every look at a disk.)
        let mut free: Vec<String> = bad.into_iter().filter(|p| !self.clips.is_bad(p)).collect();
        let mut st = self.st.lock_ok();
        let st = &mut *st;
        st.left.retain(|(path, since)| {
            let over = since.elapsed() >= LEFT_FOR;
            if over {
                free.push(path.clone());
            }
            !over
        });
        if !free.is_empty() && !st.closed {
            st.failures.retain(|f| !(f.bad && free.contains(&f.path)));
            if let What::List { cfg, .. } = &mut st.what {
                cfg.refused.retain(|r| !free.contains(&r.path));
            }
            self.try_again(st);
        }
        st.looks = !st.closed && st.has_left_out();
        st.looks
    }
}

/// A file input's player: in the switcher's own process, or in one of its own.
pub enum FilePlays {
    Here(FilePlayer),
    Own(ClipPlayer),
}

impl FilePlays {
    pub fn pause(&self) {
        match self {
            FilePlays::Here(p) => p.pause(),
            FilePlays::Own(p) => p.pause(),
        }
    }

    pub fn resume(&self) {
        match self {
            FilePlays::Here(p) => p.resume(),
            FilePlays::Own(p) => p.resume(),
        }
    }

    pub fn seek(&self, to: Duration) {
        match self {
            FilePlays::Here(p) => p.seek(to),
            FilePlays::Own(p) => p.seek(to),
        }
    }

    /// Someone asks for it by hand ([`ClipPlayer::asked`]).
    pub fn asked(&self) {
        if let FilePlays::Own(p) = self {
            p.asked(None);
        }
    }

    pub fn status(&self) -> PlayerStatus {
        match self {
            FilePlays::Here(p) => p.status(),
            FilePlays::Own(p) => p.file_status().expect("a file's player"),
        }
    }

    pub fn failures(&self, now: Instant) -> Vec<Failure> {
        match self {
            FilePlays::Here(_) => Vec::new(),
            FilePlays::Own(p) => p.failures(now),
        }
    }
}

/// A list input's player: in the switcher's own process, or in one of its own.
pub enum ListPlays {
    Here(ListPlayer),
    Own(ClipPlayer),
}

impl ListPlays {
    pub fn next(&self) {
        match self {
            ListPlays::Here(p) => p.next(),
            ListPlays::Own(p) => p.next(),
        }
    }

    pub fn previous(&self) {
        match self {
            ListPlays::Here(p) => p.previous(),
            ListPlays::Own(p) => p.previous(),
        }
    }

    /// By hand: one marked bad is tried anew.
    pub fn goto(&self, place: usize) {
        match self {
            ListPlays::Here(p) => p.goto(place),
            ListPlays::Own(p) => {
                p.asked(Some(place));
                p.goto(place);
            }
        }
    }

    pub fn pause(&self) {
        match self {
            ListPlays::Here(p) => p.pause(),
            ListPlays::Own(p) => p.pause(),
        }
    }

    pub fn resume(&self) {
        match self {
            ListPlays::Here(p) => p.resume(),
            ListPlays::Own(p) => p.resume(),
        }
    }

    pub fn restart(&self) {
        match self {
            ListPlays::Here(p) => p.restart(),
            ListPlays::Own(p) => p.restart(),
        }
    }

    pub fn set_items(&self, items: Vec<ListItem>) -> Result<(), String> {
        match self {
            ListPlays::Here(p) => p.set_items(items),
            ListPlays::Own(p) => p.set_items(items),
        }
    }

    pub fn items(&self) -> Vec<ListItem> {
        match self {
            ListPlays::Here(p) => p.items(),
            ListPlays::Own(p) => p.items(),
        }
    }

    pub fn status(&self) -> ListStatus {
        match self {
            ListPlays::Here(p) => p.status(),
            ListPlays::Own(p) => p.list_status().expect("a list's player"),
        }
    }

    pub fn failures(&self, now: Instant) -> Vec<Failure> {
        match self {
            ListPlays::Here(_) => Vec::new(),
            ListPlays::Own(p) => p.failures(now),
        }
    }
}

#[cfg(test)]
mod rule_tests {
    use super::*;

    fn stamp(bytes: u64) -> Option<FileStamp> {
        Some(FileStamp {
            modified: None,
            bytes,
        })
    }

    /// The player numbered `of` ended at `at`, decoding in software.
    fn by(of: u64, at: Instant) -> Died {
        Died {
            of,
            at,
            software: true,
        }
    }

    /// Three players ended within a minute mark a file bad; three over a longer time don't,
    /// nor do another file's.
    #[test]
    fn three_within_a_minute_make_a_file_bad() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let rule = BadClip::default();
        let mut b = BadFiles::default();
        let died = |s: u64| by(1, at(s));
        assert_eq!(b.died("/a", stamp(1), died(0), rule), (1, false));
        assert_eq!(b.died("/b", stamp(1), died(1), rule), (1, false));
        assert_eq!(b.died("/a", stamp(1), died(30), rule), (2, false));
        // The first is over a minute ago.
        assert_eq!(b.died("/a", stamp(1), died(61), rule), (2, false));
        assert!(!b.is_bad("/a", stamp(1)));
        assert_eq!(b.died("/a", stamp(1), died(62), rule), (3, true));
        assert!(b.is_bad("/a", stamp(1)));
        assert!(!b.is_bad("/b", stamp(1)));
        // However long ago: until it changes.
        assert_eq!(b.died("/a", stamp(1), died(900), rule), (1, true));
    }

    /// Players of several inputs that ended together count once; the same input's again, and
    /// one that ended later, count anew.
    #[test]
    fn players_that_ended_together_count_once() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let rule = BadClip::default();
        let mut b = BadFiles::default();
        for of in 1..=5 {
            assert_eq!(b.died("/a", None, by(of, at(of * 100)), rule), (1, false));
        }
        assert_eq!(b.died("/a", None, by(2, at(700)), rule), (2, false));
        assert_eq!(b.died("/a", None, by(3, at(800)), rule), (2, false));
        assert_eq!(b.died("/a", None, by(1, at(4000)), rule), (3, true));
    }

    /// The last try before the mark is in software, and only one that ended there marks the
    /// file.
    #[test]
    fn the_gpu_alone_marks_no_file() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let rule = BadClip::default();
        let mut b = BadFiles::default();
        let gpu = |s: u64| Died {
            software: false,
            ..by(1, at(s))
        };
        assert!(!b.in_software("/a", at(0), rule));
        b.died("/a", None, gpu(0), rule);
        assert!(!b.in_software("/a", at(0), rule));
        b.died("/a", None, gpu(1), rule);
        assert!(b.in_software("/a", at(1), rule));
        // (Another input's, begun on the GPU before.)
        assert_eq!(b.died("/a", None, gpu(2), rule), (3, false));
        assert_eq!(b.died("/a", None, by(1, at(3)), rule), (4, true));
        // However long ago, and asked for by hand; not once it is another file, or the graphics
        // driver another.
        assert!(b.in_software("/a", at(900), rule));
        b.forget("/a", None);
        assert!(!b.is_bad("/a", None) && b.in_software("/a", at(900), rule));
        b.driver_is("other".into());
        assert!(!b.in_software("/a", at(900), rule));
        b.died("/a", stamp(1), gpu(901), rule);
        b.died("/a", stamp(1), gpu(902), rule);
        b.driver_is("other".into());
        assert!(b.in_software("/a", at(1000), rule));
        // (Asked for by hand: as it is now.)
        b.forget("/a", stamp(1));
        assert!(b.in_software("/a", at(1000), rule));
        b.forget("/a", stamp(2));
        assert!(!b.in_software("/a", at(1000), rule));
        // With one try only there is none before it.
        let once = BadClip { deaths: 1, ..rule };
        assert_eq!(b.died("/b", None, gpu(0), once), (1, true));
    }

    /// Who ended a player is told from how it ended.
    #[test]
    fn who_ended_it() {
        for (exit, why, by) in [
            ("signal 11", "ended", By::Itself),
            ("status 1", "ended", By::Itself),
            ("signal 15", "ended", By::Stopped),
            ("status 0xc000013a", "ended", By::Stopped),
            ("signal 9", "ended", By::Killed),
            (
                "signal 9",
                "hung (silent for 5 s) and was ended",
                By::Itself,
            ),
        ] {
            assert_eq!(By::of(Some(exit), why), by, "{exit}, {why}");
        }
        assert_eq!(By::of(None, "can't start"), By::Itself);
    }

    /// A file marked bad is tried again once it is another file, or someone asks; not
    /// because it can't be looked at for a while.
    #[test]
    fn a_changed_file_is_tried_again() {
        let t = Instant::now();
        let rule = BadClip {
            deaths: 2,
            ..Default::default()
        };
        let mut b = BadFiles::default();
        let t = by(1, t);
        let bad = |b: &mut BadFiles| {
            b.died("/a", stamp(1), t, rule);
            assert_eq!(b.died("/a", stamp(1), t, rule), (2, true));
        };
        bad(&mut b);
        assert!(b.is_bad("/a", None), "its disk is away");
        assert!(b.is_bad("/a", stamp(1)));
        assert!(!b.is_bad("/a", stamp(2)), "changed");
        assert!(!b.is_bad("/a", stamp(1)), "and counted anew");
        bad(&mut b);
        // One that ends a player as it is now: the first of the new file.
        assert_eq!(b.died("/a", stamp(3), t, rule), (1, false));
        bad(&mut b);
        b.forget("/a", stamp(1));
        assert!(!b.is_bad("/a", stamp(1)), "asked for");
    }

    /// With no number of deaths a file is never given up; what is remembered is bounded.
    #[test]
    fn never_given_up_and_bounded() {
        let t0 = Instant::now();
        let rule = BadClip {
            deaths: 0,
            ..Default::default()
        };
        let mut b = BadFiles::default();
        for _ in 0..3 * DEATHS_MAX {
            assert!(!b.died("/a", None, by(1, t0), rule).1);
        }
        assert!(b.files["/a"].deaths.len() <= DEATHS_MAX);
        for i in 0..FILES_MAX + 10 {
            let at = t0 + Duration::from_millis(1 + i as u64);
            b.died(&format!("/{i}"), None, by(1, at), rule);
        }
        assert_eq!(b.files.len(), FILES_MAX);
        assert!(!b.files.contains_key("/a"), "the oldest goes");
    }
}

#[cfg(all(test, not(unix)))]
mod tests {
    pub(super) fn disk_answers(_path: &str) {}
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use idn_common::supervisor::RESTART_FIRST;
    use idn_common::testing::{TempDir, wait_for};
    use idn_ffmpeg::player::ListReport;

    /// The files whose disk doesn't answer now, and how many wait for each.
    static DISKS_AWAY: Mutex<BTreeMap<String, u32>> = Mutex::new(BTreeMap::new());

    /// Waits while the disk of `path` is away.
    pub(super) fn disk_answers(path: &str) {
        if let Some(waiting) = DISKS_AWAY.lock_ok().get_mut(path) {
            *waiting += 1;
        }
        while DISKS_AWAY.lock_ok().contains_key(path) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// The disk of `path` doesn't answer, until what comes back is dropped.
    pub(crate) struct DiskAway(String);

    impl DiskAway {
        pub(crate) fn of(path: &str) -> DiskAway {
            DISKS_AWAY.lock_ok().insert(path.to_owned(), 0);
            DiskAway(path.to_owned())
        }

        /// How many wait for it.
        pub(crate) fn waiting(&self) -> u32 {
            DISKS_AWAY.lock_ok()[&self.0]
        }
    }

    impl Drop for DiskAway {
        fn drop(&mut self) {
            DISKS_AWAY.lock_ok().remove(&self.0);
        }
    }

    /// `path` ended two players that decoded it on the GPU: it needs software.
    pub(crate) fn needs_software(clips: &Clips, path: &str) {
        // (With the driver known, which forgets it when it changes.)
        clips.in_software([path.to_owned()]);
        let gpu = Died {
            of: next_number(),
            at: Instant::now(),
            software: false,
        };
        for _ in 0..2 {
            clips.change(|b| b.died(path, stamp_of(path), gpu, clips.rule));
        }
        assert_eq!(clips.in_software([path.to_owned()]), [path]);
    }

    const WITHIN: Duration = Duration::from_secs(20);

    /// A stand-in for idn-codec, `script` in a shell: `$1` is `clip-player`, commands come
    /// on its input.
    pub(crate) fn clips(dir: &TempDir, script: &str, deaths: u32) -> Arc<Clips> {
        use std::os::unix::fs::PermissionsExt as _;
        let exe = dir.join("fake-codec");
        std::fs::write(&exe, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        Arc::new(Clips {
            no_node: true,
            rule: BadClip {
                deaths,
                // (These say nothing of being alive.)
                silent: Duration::ZERO,
                ..Default::default()
            },
            exe: Some(exe),
            ..Default::default()
        })
    }

    fn open(clips: &Arc<Clips>, path: &str, asked: bool) -> Result<ClipPlayer, String> {
        ClipPlayer::open(clips.clone(), "Clip".into(), false, path, asked, &|| false)
    }

    /// Says it is there and takes the file; one whose first word is `bad` ends it, any other
    /// is open; then `$rest`.
    pub(crate) fn opens(file: &Path, rest: &str) -> String {
        format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {f}.told\n\
             read -r w < {f}\n[ \"$w\" = bad ] && kill -SEGV $$\n\
             echo 'clip {{\"is\":\"open\"}}'\n{rest}",
            f = file.display()
        )
    }

    /// A file that ends its player each time it is opened is tried until it is marked bad,
    /// and the switcher's side goes on; it isn't tried again until it changes.
    #[test]
    fn a_file_that_ends_its_player_is_given_up() {
        let dir = TempDir::new("idn-sw-clip-bad");
        let file = dir.join("clip");
        std::fs::write(&file, "bad\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let clips = clips(&dir, &opens(&file, "while read -r l; do :; done"), 3);
        let tries = || {
            let told = std::fs::read_to_string(dir.join("clip.told"));
            told.unwrap_or_default().lines().count()
        };
        let e = open(&clips, &path, false).err().expect("not opened");
        assert!(e.contains("3 times within 60 s"), "{e}");
        assert_eq!(tries(), 3);
        // Still bad: no player is started for it.
        assert!(open(&clips, &path, false).is_err());
        assert_eq!(tries(), 3);
        // Asked for by hand: tried anew.
        assert!(open(&clips, &path, true).is_err());
        assert_eq!(tries(), 6);
        // Another file by now.
        std::fs::write(&file, "good now\n").unwrap();
        let p = open(&clips, &path, false).expect("opened");
        assert_eq!(tries(), 7);
        assert!(p.failures(Instant::now()).is_empty());
    }

    /// A file that is never given up isn't tried for ever while someone waits for it.
    #[test]
    fn a_file_never_given_up_is_still_answered() {
        let dir = TempDir::new("idn-sw-clip-never");
        let file = dir.join("clip");
        std::fs::write(&file, "bad\n").unwrap();
        let clips = clips(&dir, &opens(&file, ""), 0);
        let e = open(&clips, &file.to_string_lossy(), true).err();
        let e = e.expect("not opened");
        assert!(e.starts_with("its player ended ("), "{e}");
        let told = std::fs::read_to_string(dir.join("clip.told")).unwrap();
        assert_eq!(told.lines().count(), 3);
    }

    /// A player that dies while it plays is a failure that names its file, and the next one
    /// is told to go on where it was, as it was.
    #[test]
    fn a_player_that_died_goes_on_where_it_was() {
        let dir = TempDir::new("idn-sw-clip-on");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let status = Report::File(PlayerStatus {
            position: Duration::from_secs(12),
            duration: Some(Duration::from_secs(60)),
            ..blank()
        });
        // Plays once told to, and dies when it is paused.
        let rest = format!(
            "while read -r l; do echo '{}'\ncase \"$l\" in *pause\\\"}}) kill -SEGV $$;; esac\ndone",
            status.line()
        );
        let clips = clips(&dir, &opens(&file, &rest), 3);
        let p = open(&clips, &path, true).expect("opened");
        p.play(FilePlay {
            looped: true,
            ..Default::default()
        });
        let at = || p.file_status().expect("a file").position;
        wait_for("its place", WITHIN, || at() == Duration::from_secs(12));
        p.pause();
        wait_for("its end", WITHIN, || !p.failures(Instant::now()).is_empty());
        let f = p.failures(Instant::now()).remove(0);
        assert_eq!((f.path.as_str(), f.deaths, f.bad), (&path[..], 1, false));
        assert!(f.error.starts_with("its player ended ("), "{}", f.error);
        let died = Instant::now();
        let told = || std::fs::read_to_string(dir.join("clip.told")).unwrap_or_default();
        wait_for("a second player", WITHIN, || told().lines().count() == 2);
        assert!(died.elapsed() < RESTART_FIRST, "at once, with no wait");
        assert!(
            !matches!(
                p.file_status().expect("a file").state,
                PlayerState::Failed(_)
            ),
            "it is there again in a moment"
        );
        let last = Command::from_line(told().lines().last().unwrap());
        let Some(Command::File {
            play: Some(play), ..
        }) = last
        else {
            panic!("{last:?}");
        };
        assert_eq!(play.at, Duration::from_secs(12));
        assert!(play.looped && play.paused);
    }

    /// A clip that had ended shows its last picture again after its player died, paused just
    /// before its end, and is still at its end; told where to go, it plays on from there.
    #[test]
    fn a_clip_that_had_ended_shows_its_last_picture_again() {
        let dir = TempDir::new("idn-sw-clip-rest");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let length = Duration::from_secs(60);
        let status = Report::File(PlayerStatus {
            state: PlayerState::Ended,
            position: length,
            duration: Some(length),
            ..blank()
        });
        let told = dir.join("clip.told");
        // The first is at its end once told to play, and dies at the next word; the second
        // notes what it is told.
        let rest = format!(
            "if [ \"$(wc -l < {t})\" -eq 1 ]; then read -r l; echo '{}'; read -r l; \
             kill -SEGV $$; fi\nwhile read -r l; do echo \"$l\" >> {t}; done",
            status.line(),
            t = told.display()
        );
        let clips = clips(&dir, &opens(&file, &rest), 3);
        let p = open(&clips, &file.to_string_lossy(), true).expect("opened");
        p.play(FilePlay::default());
        let now = || p.file_status().expect("a file");
        wait_for("its end", WITHIN, || now().state == PlayerState::Ended);
        p.next();
        wait_for("its death", WITHIN, || {
            !p.failures(Instant::now()).is_empty()
        });
        // (At once, not after its wait.)
        p.asked(None);
        let lines = || {
            let told = std::fs::read_to_string(&told).unwrap_or_default();
            told.lines().map(Command::from_line).collect::<Vec<_>>()
        };
        wait_for("a second player", WITHIN, || lines().len() == 2);
        let Some(Command::File {
            play: Some(play), ..
        }) = lines().remove(1)
        else {
            panic!("{:?}", lines());
        };
        assert!(play.paused);
        assert_eq!(play.at, length - LAST_PICTURE);
        assert_eq!((now().state, now().position), (PlayerState::Ended, length));
        let to = Duration::from_secs(5);
        p.seek(to);
        wait_for("its words", WITHIN, || lines().len() == 4);
        assert_eq!(
            lines()[2..],
            [Some(Command::Seek(to)), Some(Command::Resume)]
        );
    }

    fn blank() -> PlayerStatus {
        PlayerStatus {
            state: PlayerState::Playing,
            position: Duration::ZERO,
            duration: None,
            video: None,
            pass_through: Err("off".into()),
            decoder: None,
            decode_ms: 0.0,
            shifted: Duration::ZERO,
            late_pictures: 0,
            caught_up: 0,
            video_errors: 0,
            paced_by: "own",
        }
    }

    /// A list whose item ends its player goes on without that item, at once, and tells which
    /// it was.
    #[test]
    fn a_list_goes_on_without_a_bad_item() {
        let dir = TempDir::new("idn-sw-clip-list");
        let told = dir.join("told");
        // Opens item 2 and dies, unless that one is refused.
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {}\n\
             case \"$l\" in *why*) while read -r l; do :; done;; esac\n\
             echo 'clip {{\"is\":\"opening\",\"id\":2}}'\nkill -SEGV $$",
            told.display()
        );
        let clips = clips(&dir, &script, 1);
        let item = |name: &str| ListItem {
            path: dir.join(name).to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        };
        let items = vec![item("a"), item("b"), item("c")];
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips, "List".into(), false, items, cfg).unwrap();
        let read = || std::fs::read_to_string(&told).unwrap_or_default();
        wait_for("a second player", WITHIN, || read().lines().count() == 2);
        let b = p.items()[1].path.clone();
        let Some(Command::List { first, refused, .. }) =
            Command::from_line(read().lines().last().unwrap())
        else {
            panic!("a list");
        };
        assert_eq!(first, Some(1));
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].path, b);
        let f = p.failures(Instant::now());
        assert_eq!(f.len(), 1);
        assert!(f[0].bad && f[0].path == b, "{f:?}");
    }

    /// `$soft`: `--software` if the program was started so.
    const SOFTWARE: &str = "soft=\nfor a; do [ \"$a\" = --software ] && soft=$a; done";

    /// Opening the graphics device crashes, or never returns: the clip plays in software, on a
    /// first opening and when its player starts again during a show, and nothing is held
    /// against the file.
    #[test]
    fn a_graphics_device_that_fails_is_left_alone() {
        for fails in ["kill -SEGV $$", "while :; do sleep 0.05; done"] {
            let dir = TempDir::new("idn-sw-clip-device");
            let file = dir.join("clip");
            std::fs::write(&file, "good\n").unwrap();
            let (runs, works) = (dir.join("runs"), dir.join("works"));
            let status = Report::File(PlayerStatus {
                position: Duration::from_secs(12),
                duration: Some(Duration::from_secs(60)),
                ..blank()
            });
            // (It says that it is alive before it opens the device, as a player does; once
            // there it goes on saying so, and is stopped where the test says.)
            let alive = Report::Alive.line();
            let script = format!(
                "{SOFTWARE}\necho \"$soft\" >> {runs}\necho '{alive}'\n\
                 [ -z \"$soft\" ] && echo '{device}'\n\
                 [ -z \"$soft\" ] && [ ! -e {works} ] && {{ {fails}; }}\n{opens}",
                runs = runs.display(),
                device = Report::OpensDevice.line(),
                works = works.display(),
                opens = opens(
                    &file,
                    &format!(
                        "echo '{}'\nwhile :; do echo '{alive}'; \
                         [ -e {stop} ] && rm {stop} && kill -TERM $$; sleep 0.1; done",
                        status.line(),
                        stop = dir.join("stop").display()
                    )
                ),
            );
            let path = file.to_string_lossy().into_owned();
            let started = |script: &str| {
                let mut clips = clips(&dir, script, 3);
                Arc::get_mut(&mut clips).unwrap().rule.silent = Duration::from_secs(2);
                clips
            };
            let fine = |clips: &Arc<Clips>, p: &ClipPlayer| {
                let f = p.failures(Instant::now());
                assert!(f.iter().all(|f| f.deaths == 0 && !f.bad), "{f:?}");
                assert!(clips.bad.lock_ok().files.is_empty());
            };
            // A first opening.
            let clips = started(&script);
            let p = open(&clips, &path, false).expect("opened");
            p.play(FilePlay::default());
            assert_eq!(lines_of(&runs), ["", "--software"]);
            fine(&clips, &p);
            // The next clip doesn't try it.
            drop(p);
            let p = open(&clips, &path, false).expect("opened");
            assert_eq!(lines_of(&runs), ["", "--software", "--software"]);
            drop(p);
            // During a show: it worked, and doesn't when the player starts again.
            std::fs::remove_file(&runs).unwrap();
            std::fs::write(&works, "").unwrap();
            let clips = started(&script);
            let p = open(&clips, &path, false).expect("opened");
            p.play(FilePlay::default());
            let at = || p.file_status().expect("a file").position;
            wait_for("its place", WITHIN, || at() == Duration::from_secs(12));
            assert_eq!(lines_of(&runs), [""]);
            std::fs::remove_file(&works).unwrap();
            std::fs::write(dir.join("stop"), "").unwrap();
            wait_for("one in software", WITHIN, || lines_of(&runs).len() == 3);
            assert_eq!(lines_of(&runs), ["", "", "--software"]);
            wait_for("it is there", WITHIN, || p.shared.st.lock_ok().here);
            let state = p.file_status().expect("a file").state;
            assert_eq!(state, PlayerState::Playing);
            fine(&clips, &p);
        }
    }

    /// A graphics device that takes 8 s to open is used, and a Node that takes 11 s to answer
    /// is nothing of the device's: neither ends the player, and no clip decodes in software.
    #[test]
    fn a_slow_start_is_no_failure_of_the_device() {
        let alive = Report::Alive.line();
        let waits = |s: u32| format!("for i in $(seq {s}); do echo '{alive}'; sleep 1; done");
        let device = Report::OpensDevice.line();
        let of_node = format!("echo '{}'\n{}\n", Report::AsksNode.line(), waits(11));
        for (name, before) in [
            ("device", format!("echo '{device}'\n{}", waits(8))),
            ("node", format!("{of_node}echo '{device}'")),
        ] {
            let dir = TempDir::new(&format!("idn-sw-clip-slow-{name}"));
            let file = dir.join("clip");
            std::fs::write(&file, "good\n").unwrap();
            let runs = dir.join("runs");
            let script = format!(
                "{SOFTWARE}\necho \"$soft\" >> {}\n{before}\n{}",
                runs.display(),
                opens(
                    &file,
                    &format!("while :; do echo '{alive}'; sleep 0.1; done")
                )
            );
            let mut clips = clips(&dir, &script, 3);
            Arc::get_mut(&mut clips).unwrap().rule.silent = Duration::from_secs(5);
            let p = open(&clips, &file.to_string_lossy(), false).expect("opened");
            assert_eq!(lines_of(&runs), [""], "{name}: one player, with the device");
            assert!(p.failures(Instant::now()).is_empty());
            assert!(!clips.without_gpu(Instant::now()));
        }
    }

    /// "Restart" by hand on a file that should play and stays where it is replaces its player,
    /// with nothing held against the file; one that moves is only told.
    #[test]
    fn a_file_that_stands_gets_another_player_by_hand() {
        let dir = TempDir::new("idn-sw-clip-stands");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let told = dir.join("clip.told");
        let status = Report::File(PlayerStatus {
            position: Duration::from_secs(12),
            duration: Some(Duration::from_secs(60)),
            ..blank()
        });
        let rest = format!("echo '{}'\nwhile read -r l; do :; done", status.line());
        let clips = clips(&dir, &opens(&file, &rest), 3);
        let p = open(&clips, &file.to_string_lossy(), false).expect("opened");
        p.play(FilePlay::default());
        let at = || p.file_status().expect("a file").position;
        wait_for("its place", WITHIN, || at() == Duration::from_secs(12));
        // One that waits for its file is left alone, and so is one whose pictures show long.
        std::thread::sleep(stands_after(Duration::ZERO, Duration::ZERO));
        p.shared.st.lock_ok().file_away = true;
        p.asked(None);
        p.shared.st.lock_ok().file_away = false;
        p.shared.st.lock_ok().picture = Duration::from_secs(60);
        p.asked(None);
        assert!(!p.shared.st.lock_ok().renewed);
        p.shared.st.lock_ok().picture = Duration::from_millis(40);
        p.asked(None);
        p.seek(Duration::ZERO);
        p.resume();
        wait_for("another", WITHIN, || lines_of(&told).len() == 2);
        let last = Command::from_line(&lines_of(&told)[1]);
        let Some(Command::File {
            play: Some(play), ..
        }) = last
        else {
            panic!("{last:?}");
        };
        assert!(play.at.is_zero() && !play.paused);
        assert!(p.failures(Instant::now()).is_empty());
        assert!(clips.bad.lock_ok().files.is_empty());
    }

    /// A player that waits for its file says so, with nothing against the file; it is over
    /// once the player gets on.
    #[test]
    fn waiting_for_the_file_is_said() {
        let dir = TempDir::new("idn-sw-clip-slow");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let go = dir.join("go");
        let rest = format!(
            "while [ ! -e {} ]; do echo '{}'; sleep 0.1; done\n\
             while :; do echo '{}'; sleep 0.1; done",
            go.display(),
            Report::Waits.line(),
            Report::Alive.line()
        );
        let mut clips = clips(&dir, &opens(&file, &rest), 3);
        Arc::get_mut(&mut clips).unwrap().rule.silent = Duration::from_secs(1);
        let p = open(&clips, &file.to_string_lossy(), false).expect("opened");
        let said = || p.failures(Instant::now());
        wait_for("it is said", WITHIN, || !said().is_empty());
        std::thread::sleep(Duration::from_secs(2));
        let f = said();
        assert_eq!((f.len(), f[0].deaths, f[0].bad), (1, 0, false));
        assert_eq!(f[0].error, FILE_AWAY);
        std::fs::write(&go, "").unwrap();
        wait_for("it is over", WITHIN, || said().is_empty());
        assert_eq!(lines_of(&dir.join("clip.told")).len(), 1, "the same player");
    }

    /// A player ended from outside again and again waits after a few times, and it is said; one
    /// that the system kills is said at once, and neither marks the file.
    #[test]
    fn one_ended_from_outside_again_and_again_waits() {
        for (signal, said) in [
            ("TERM", "4 times within 60 s"),
            ("KILL", "killed by the system"),
        ] {
            let dir = TempDir::new("idn-sw-clip-outside");
            let file = dir.join("clip");
            std::fs::write(&file, "good\n").unwrap();
            let clips = clips(&dir, &opens(&file, &format!("kill -{signal} $$")), 3);
            let path = file.to_string_lossy().into_owned();
            let p = open(&clips, &path, false).expect("opened");
            wait_for("its wait", WITHIN, || p.shared.st.lock_ok().waits);
            assert_eq!(lines_of(&dir.join("clip.told")).len(), 4);
            let f = p.failures(Instant::now());
            assert_eq!((f.len(), f[0].deaths, f[0].bad), (1, 0, false));
            assert!(f[0].error.contains(said), "{}", f[0].error);
            assert!(clips.bad.lock_ok().files.is_empty());
        }
    }

    /// The lines in `file`.
    fn lines_of(file: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(file).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    /// An item that ends its player each time is tried again with no wait between, the last
    /// time in software, and the list is on without it; whoever takes the player's pictures is
    /// told of each end.
    #[test]
    fn an_item_that_always_crashes_is_left_soon() {
        let dir = TempDir::new("idn-sw-clip-crash");
        let told = dir.join("told");
        // Opens item 1 and dies, unless that one is refused.
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {}\n\
             case \"$l\" in *why*) while read -r l; do :; done;; esac\n\
             echo 'clip {{\"is\":\"opening\",\"id\":1}}'\nkill -SEGV $$",
            told.display()
        );
        let clips = clips(&dir, &script, 3);
        let ends: Arc<Mutex<Vec<String>>> = Arc::default();
        let to = ends.clone();
        clips.when_ended(move |address| to.lock_ok().push(address.to_owned()));
        let item = |name: &str| ListItem {
            path: dir.join(name).to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        };
        let begun = Instant::now();
        let items = vec![item("a"), item("b")];
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips, "List".into(), false, items, cfg).unwrap();
        wait_for("the list without it", WITHIN, || lines_of(&told).len() == 4);
        assert!(begun.elapsed() < RESTART_FIRST, "no wait between the tries");
        let a = p.items()[0].path.clone();
        let soft = |line: &String| match Command::from_line(line) {
            Some(Command::List { software, .. }) => software,
            c => panic!("{c:?}"),
        };
        let all: Vec<_> = lines_of(&told).iter().map(soft).collect();
        assert_eq!(all[..3], [vec![], vec![], vec![a]]);
        assert_eq!(*ends.lock_ok(), [p.address(), p.address(), p.address()]);
    }

    /// An item whose player the system kills each time is left after the third, with no mark,
    /// and the list is on without it until it is asked for by hand.
    #[test]
    fn an_item_that_takes_all_memory_is_left_for_now() {
        let dir = TempDir::new("idn-sw-clip-memory");
        let told = dir.join("told");
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {t}\n\
             case \"$l\" in *why*) while read -r l; do echo \"$l\" >> {t}; done;; esac\n\
             echo 'clip {{\"is\":\"opening\",\"id\":1}}'\nkill -KILL $$",
            t = told.display()
        );
        let clips = clips(&dir, &script, 3);
        let item = |name: &str| ListItem {
            path: dir.join(name).to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        };
        let items = vec![item("a"), item("b")];
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips.clone(), "List".into(), false, items, cfg).unwrap();
        wait_for("the list without it", WITHIN, || lines_of(&told).len() == 4);
        let a = p.items()[0].path.clone();
        let refused = |line: &String| match Command::from_line(line) {
            Some(Command::List { refused, .. } | Command::Refused(refused)) => {
                refused.into_iter().map(|r| r.path).collect::<Vec<_>>()
            }
            c => panic!("{c:?}"),
        };
        let all: Vec<_> = lines_of(&told).iter().map(refused).collect();
        assert_eq!(all, [vec![], vec![], vec![], vec![a.clone()]]);
        let f = p.failures(Instant::now());
        assert_eq!((f.len(), f[0].deaths, f[0].bad), (1, 0, false));
        assert!(f[0].error.contains("goes on without it"), "{}", f[0].error);
        assert!(!clips.is_bad(&a));
        p.asked(Some(0));
        wait_for("it is told", WITHIN, || lines_of(&told).len() == 5);
        assert!(refused(&lines_of(&told)[4]).is_empty());
    }

    /// The only item of a list isn't left when the system kills its player again and again: it is
    /// tried again after a wait, as a file alone is.
    #[test]
    fn the_only_item_is_never_left() {
        let dir = TempDir::new("idn-sw-clip-only");
        let told = dir.join("told");
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {}\n\
             echo 'clip {{\"is\":\"opening\",\"id\":1}}'\n\
             [ \"$(wc -l < {})\" -lt 5 ] && kill -KILL $$\nwhile read -r l; do :; done",
            told.display(),
            told.display()
        );
        let clips = clips(&dir, &script, 3);
        let items = vec![ListItem {
            path: dir.join("a").to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        }];
        let cfg = ListConfig {
            looped: true,
            ..Default::default()
        };
        let p = ClipPlayer::list(clips.clone(), "List".into(), false, items, cfg).unwrap();
        wait_for("its wait", WITHIN, || p.shared.st.lock_ok().waits);
        assert_eq!(lines_of(&told).len(), 4);
        wait_for("another", WITHIN, || lines_of(&told).len() == 5);
        for l in lines_of(&told) {
            let Some(Command::List { refused, .. }) = Command::from_line(&l) else {
                panic!("{l}");
            };
            assert!(refused.is_empty());
        }
        assert!(p.shared.st.lock_ok().left.is_empty() && !clips.any_bad());
    }

    /// A list's item is left for now because of what the system does only while another one can
    /// play: with the other's file missing it is back, and tried again after a wait.
    #[test]
    fn an_item_isnt_left_for_a_missing_file() {
        let dir = TempDir::new("idn-sw-clip-missing");
        let told = dir.join("told");
        let skipped = Report::List(ListReport {
            index: 1,
            count: 2,
            item: Some(2),
            error: Some("no such file".into()),
            skipped: Some((2, "no such file".into())),
            skips: 1,
            ..Default::default()
        });
        // Item 1 is killed each time it is opened; without it, item 2 is tried and skipped.
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {t}\n\
             case \"$l\" in *why*) echo 'clip {{\"is\":\"opening\",\"id\":2}}'; echo '{s}'; \
             read -r l; echo \"$l\" >> {t};; esac\n\
             echo 'clip {{\"is\":\"opening\",\"id\":1}}'\nkill -KILL $$",
            t = told.display(),
            s = skipped.line(),
        );
        let clips = clips(&dir, &script, 3);
        let item = |name: &str| ListItem {
            path: dir.join(name).to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        };
        let items = vec![item("a"), item("b")];
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips.clone(), "List".into(), false, items, cfg).unwrap();
        wait_for("its wait", WITHIN, || p.shared.st.lock_ok().waits);
        let refused = |line: &String| match Command::from_line(line) {
            Some(Command::List { refused, .. } | Command::Refused(refused)) => refused.len(),
            c => panic!("{c:?}"),
        };
        let all: Vec<_> = lines_of(&told).iter().map(refused).collect();
        assert_eq!(all, [0, 0, 0, 1, 0, 0, 0, 0], "left once, and back");
        assert!(p.shared.st.lock_ok().left.is_empty() && !clips.any_bad());
    }

    /// An item skipped, played and skipped again is noted as one that can't play each time.
    #[test]
    fn an_item_skipped_again_is_noted_again() {
        let dir = TempDir::new("idn-sw-clip-skips");
        let list = |item, skips, player| {
            Report::List(ListReport {
                count: 2,
                item: Some(item),
                skipped: Some((2, "no such file".into())),
                skips,
                player,
                ..Default::default()
            })
            .line()
        };
        let plays = PlayerStatus {
            state: PlayerState::Playing,
            ..blank()
        };
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho '{}'\necho '{}'\necho '{}'\n\
             while read -r l; do :; done",
            list(1, 1, None),
            list(2, 1, Some(plays)),
            list(1, 2, None),
        );
        let clips = clips(&dir, &script, 3);
        let item = |name: &str| ListItem {
            path: dir.join(name).to_string_lossy().into_owned(),
            seconds: 1.0,
            id: None,
        };
        let items = vec![item("a"), item("b")];
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips.clone(), "List".into(), false, items, cfg).unwrap();
        wait_for("the second skip", WITHIN, || {
            p.shared.st.lock_ok().skips == 2
        });
        assert!(p.shared.st.lock_ok().cant_play.contains(&2));
    }

    /// Whoever takes a player's pictures is told that it sends unencrypted, the Node being
    /// away, and that the next one, which the Node answered, doesn't.
    #[test]
    fn a_player_without_the_node_is_told_of() {
        let dir = TempDir::new("idn-sw-clip-unencrypted");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let first = dir.join("first");
        // The first one has no Node, and ends once it is to play.
        let script = format!(
            "if [ -e {f} ]; then echo 'clip {{\"is\":\"asks_node\"}}'\n\
             else echo 'clip {{\"is\":\"unencrypted\"}}'; fi\n{}",
            opens(
                &file,
                &format!(
                    "[ -e {f} ] || {{ : > {f}; read -r l; kill -SEGV $$; }}\n\
                     while read -r l; do :; done",
                    f = first.display()
                )
            ),
            f = first.display(),
        );
        let mut clips = clips(&dir, &script, 3);
        Arc::get_mut(&mut clips)
            .expect("nobody else has it")
            .no_node = false;
        let told = Arc::new(Mutex::new(Vec::new()));
        let tells = told.clone();
        clips.when_unencrypted(move |address, on| {
            assert!(address.starts_with("127.0.0.1:"), "{address}");
            tells.lock_ok().push(on);
        });
        let path = file.to_string_lossy().into_owned();
        let p = ClipPlayer::open(clips, "Clip".into(), true, &path, false, &|| false);
        let p = p.expect("opened");
        assert_eq!(*told.lock_ok(), [true]);
        p.play(FilePlay::default());
        wait_for("the next player", WITHIN, || told.lock_ok().len() == 2);
        assert_eq!(*told.lock_ok(), [true, false]);
    }

    /// The Node is back while a player sends unencrypted: whoever takes its pictures is told, and
    /// the player goes on.
    #[test]
    fn a_player_the_node_answers_later_is_told_of() {
        let dir = TempDir::new("idn-sw-clip-encrypted");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let script = format!(
            "echo 'clip {{\"is\":\"unencrypted\"}}'\n{}",
            opens(
                &file,
                "read -r l\necho 'clip {\"is\":\"encrypted\"}'\nwhile read -r l; do :; done"
            )
        );
        let mut clips = clips(&dir, &script, 3);
        Arc::get_mut(&mut clips)
            .expect("nobody else has it")
            .no_node = false;
        let told = Arc::new(Mutex::new(Vec::new()));
        let tells = told.clone();
        clips.when_unencrypted(move |_, on| tells.lock_ok().push(on));
        let path = file.to_string_lossy().into_owned();
        let p = ClipPlayer::open(clips, "Clip".into(), true, &path, false, &|| false);
        let p = p.expect("opened");
        assert_eq!(*told.lock_ok(), [true]);
        p.play(FilePlay::default());
        wait_for("the Node", WITHIN, || told.lock_ok().len() == 2);
        assert_eq!(*told.lock_ok(), [true, false]);
        assert!(p.failures(Instant::now()).is_empty());
        drop(p);
        assert_eq!(told.lock_ok().len(), 2, "said once");
    }

    /// Set to wait for the Node, a player is started so, stays down until the Node is there, and
    /// never sends unencrypted; by itself, or without a Node to use, it isn't.
    #[test]
    fn a_player_may_wait_for_the_node() {
        let dir = TempDir::new("idn-sw-clip-needs-node");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let (args, node) = (dir.join("args"), dir.join("node"));
        // (As the player does: without the Node it goes on only where it may.)
        let script = format!(
            "echo \"$*\" >> {a}\ncase \"$*\" in\n\
             *--needs-node*) echo 'clip {{\"is\":\"asks_node\"}}'; echo 'clip {{\"is\":\"node_away\"}}'\n\
             while [ ! -e {n} ]; do sleep 0.05; done;;\n\
             *--site*) echo 'clip {{\"is\":\"unencrypted\"}}';;\nesac\n{o}",
            a = args.display(),
            n = node.display(),
            o = opens(&file, "while read -r l; do :; done"),
        );
        let made = |what, no_node| {
            let mut clips = clips(&dir, &script, 3);
            let c = Arc::get_mut(&mut clips).expect("nobody else has it");
            (c.no_node, c.node_away) = (no_node, what);
            let told = Arc::new(Mutex::new(Vec::new()));
            let tells = told.clone();
            clips.when_unencrypted(move |_, on| tells.lock_ok().push(on));
            (clips, told)
        };
        let open = |clips: Arc<Clips>| {
            ClipPlayer::open(clips, "Clip".into(), true, &path, false, &|| false).expect("opened")
        };
        let (clips, told) = made(ClipNodeAway::Wait, false);
        let item = ListItem {
            path: path.clone(),
            seconds: 1.0,
            id: None,
        };
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips, "List".into(), true, vec![item], cfg).unwrap();
        wait_for("it waits", WITHIN, || p.shared.st.lock_ok().node_away);
        std::thread::sleep(Duration::from_millis(300));
        assert!(!p.shared.st.lock_ok().here && told.lock_ok().is_empty());
        std::fs::write(&node, "").unwrap();
        wait_for("its player", WITHIN, || p.shared.st.lock_ok().here);
        wait_for("its word", WITHIN, || !told.lock_ok().is_empty());
        assert_eq!(*told.lock_ok(), [false]);
        drop(p);
        let (clips, told) = made(ClipNodeAway::Unencrypted, false);
        let _p = open(clips);
        assert_eq!(*told.lock_ok(), [true]);
        let (clips, _) = made(ClipNodeAway::Wait, true);
        let _p = open(clips);
        let needs: Vec<bool> = (lines_of(&args).iter())
            .map(|l| l.contains("--needs-node"))
            .collect();
        assert_eq!(needs, [true, false, false]);
    }

    /// A file that needed software and is another by now is decoded as any other once it is
    /// started by hand: by another player, where one is there that decodes it in software.
    #[test]
    fn another_file_of_the_name_needs_no_software() {
        let dir = TempDir::new("idn-sw-clip-replaced");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let runs = dir.join("runs");
        let script = format!(
            "{SOFTWARE}\necho \"$soft\" >> {}\n{}",
            runs.display(),
            opens(&file, "while read -r l; do :; done")
        );
        let clips = clips(&dir, &script, 3);
        needs_software(&clips, &path);
        let p = open(&clips, &path, true).expect("opened");
        p.play(FilePlay::default());
        assert_eq!(
            lines_of(&runs),
            ["--software"],
            "asked for, and the same file"
        );
        std::fs::write(&file, "good, and another\n").unwrap();
        p.asked(None);
        wait_for("another player", WITHIN, || lines_of(&runs).len() == 2);
        assert_eq!(lines_of(&runs)[1], "");
        assert!(p.failures(Instant::now()).is_empty());
        drop(p);
        let _p = open(&clips, &path, true).expect("opened");
        assert_eq!(lines_of(&runs)[2], "");
    }

    /// One clip on three inputs, all three players ended at one moment: one death, not three,
    /// and each plays again.
    #[test]
    fn players_ended_by_one_event_dont_mark_their_clip() {
        let dir = TempDir::new("idn-sw-clip-three");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let path = file.to_string_lossy().into_owned();
        let pids = dir.join("pids");
        let rest = format!("echo $$ >> {}\nwhile read -r l; do :; done", pids.display());
        let clips = clips(&dir, &opens(&file, &rest), 3);
        let all: Vec<ClipPlayer> = (0..3)
            .map(|_| open(&clips, &path, false).expect("opened"))
            .collect();
        for p in &all {
            p.play(FilePlay::default());
        }
        wait_for("three players", WITHIN, || lines_of(&pids).len() == 3);
        let kill = std::process::Command::new("/bin/sh")
            .args(["-c", "kill -SEGV \"$@\"", "sh"])
            .args(lines_of(&pids))
            .status();
        assert!(kill.unwrap().success());
        wait_for("three more", WITHIN, || lines_of(&pids).len() == 6);
        assert!(!clips.is_bad(&path));
        for p in &all {
            let f = p.failures(Instant::now());
            assert_eq!((f.len(), f[0].deaths, f[0].bad), (1, 1, false));
        }
    }

    /// A clip that ends its player wherever the GPU may decode it plays in software, and isn't
    /// marked.
    #[test]
    fn a_clip_the_gpu_dies_of_plays_in_software() {
        let dir = TempDir::new("idn-sw-clip-gpu");
        let file = dir.join("clip");
        std::fs::write(&file, "").unwrap();
        let told = dir.join("told");
        let status = Report::File(PlayerStatus {
            position: Duration::from_secs(12),
            duration: Some(Duration::from_secs(60)),
            ..blank()
        });
        let script = format!(
            "echo 'clip {{\"is\":\"here\"}}'\nread -r l\necho \"$l\" >> {}\n\
             echo 'clip {{\"is\":\"open\"}}'\n\
             case \"$l\" in *'\"play\":null'*) read -r l;; esac\n\
             case \"$l\" in *'\"software\":true'*) ;; *) kill -SEGV $$;; esac\n\
             echo '{}'\nwhile read -r l; do :; done",
            told.display(),
            status.line()
        );
        let clips = clips(&dir, &script, 3);
        let path = file.to_string_lossy().into_owned();
        let p = open(&clips, &path, false).expect("opened");
        p.play(FilePlay::default());
        let at = || p.file_status().expect("a file").position;
        wait_for("its pictures", WITHIN, || at() == Duration::from_secs(12));
        assert_eq!(lines_of(&told).len(), 3, "twice as ever, then in software");
        assert!(!clips.is_bad(&path));
    }

    /// A player that somebody stopped is started again at once, and nothing is held against
    /// its file.
    #[test]
    fn a_player_that_was_stopped_is_no_death() {
        let dir = TempDir::new("idn-sw-clip-term");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let told = dir.join("clip.told");
        let rest = format!(
            "[ \"$(wc -l < {})\" -lt 4 ] && kill -TERM $$\nwhile read -r l; do :; done",
            told.display()
        );
        let clips = clips(&dir, &opens(&file, &rest), 3);
        let path = file.to_string_lossy().into_owned();
        let p = open(&clips, &path, false).expect("opened");
        wait_for("a fourth player", WITHIN, || lines_of(&told).len() == 4);
        assert!(p.failures(Instant::now()).is_empty());
        assert!(!clips.is_bad(&path));
    }

    /// A player that stands still without ending, playing or paused, is ended, counted, and
    /// started again.
    #[test]
    fn a_player_that_hangs_is_ended() {
        for state in [PlayerState::Playing, PlayerState::Paused] {
            let dir = TempDir::new("idn-sw-clip-hang");
            let file = dir.join("clip");
            std::fs::write(&file, "good\n").unwrap();
            let told = dir.join("clip.told");
            let paused = state == PlayerState::Paused;
            let status = Report::File(PlayerStatus { state, ..blank() });
            // The first stops where it is; the next goes on saying that it is alive.
            let rest = format!(
                "echo '{}'\n[ \"$(wc -l < {})\" -eq 1 ] && kill -STOP $$\n\
                 while :; do echo '{}'; sleep 0.1; done",
                status.line(),
                told.display(),
                Report::Alive.line()
            );
            let mut clips = clips(&dir, &opens(&file, &rest), 3);
            Arc::get_mut(&mut clips).unwrap().rule.silent = Duration::from_secs(2);
            let p = open(&clips, &file.to_string_lossy(), false).expect("opened");
            p.play(FilePlay {
                paused,
                ..Default::default()
            });
            wait_for("a second player", WITHIN, || lines_of(&told).len() == 2);
            let f = p.failures(Instant::now());
            assert_eq!((f.len(), f[0].deaths), (1, 1));
            assert!(
                f[0].error.starts_with("its player hung (silent for 2 s)"),
                "{}",
                f[0].error
            );
        }
    }

    /// A player that waits for the machine's Node says so, with nothing against the file; it
    /// is over once the Node answers.
    #[test]
    fn waiting_for_the_node_is_said() {
        let dir = TempDir::new("idn-sw-clip-node");
        let go = dir.join("go");
        let script = format!(
            "echo '{}'\nwhile [ ! -e {} ]; do sleep 0.05; done\necho '{}'\n\
             while read -r l; do :; done",
            Report::NodeAway.line(),
            go.display(),
            Report::Hello.line()
        );
        let clips = clips(&dir, &script, 3);
        let items = vec![ListItem {
            path: "/a.mp4".into(),
            seconds: 1.0,
            id: None,
        }];
        let cfg = ListConfig::default();
        let p = ClipPlayer::list(clips.clone(), "List".into(), false, items, cfg).unwrap();
        let error = || p.list_status().expect("a list").error;
        wait_for("it is said", WITHIN, || {
            error().as_deref() == Some(NODE_AWAY)
        });
        let f = p.failures(Instant::now());
        assert_eq!((f.len(), f[0].deaths, f[0].bad), (1, 0, false));
        assert_eq!(
            (f[0].path.as_str(), f[0].error.as_str()),
            ("/a.mp4", NODE_AWAY)
        );
        std::fs::write(&go, "").unwrap();
        wait_for("it is over", WITHIN, || error().is_none());
        assert!(p.failures(Instant::now()).is_empty());
        assert!(!clips.any_bad());
    }

    /// "Play" by hand while a file's player waits for the Node tells it nothing twice.
    #[test]
    fn asked_for_while_the_node_is_away() {
        let dir = TempDir::new("idn-sw-clip-node-asked");
        let file = dir.join("clip");
        std::fs::write(&file, "good\n").unwrap();
        let (told, away) = (dir.join("told"), dir.join("away"));
        // The first is open and dies once told to play; the next waits for the Node.
        let script = format!(
            "[ -e {away} ] && {{ echo '{}'; while read -r l; do echo \"$l\" >> {told}; done; }}\n\
             {}",
            Report::NodeAway.line(),
            opens(
                &file,
                &format!("read -r l\n: > {}\nkill -TERM $$", away.display())
            ),
            away = away.display(),
            told = told.display(),
        );
        let clips = clips(&dir, &script, 3);
        let p = open(&clips, &file.to_string_lossy(), false).expect("opened");
        p.play(FilePlay::default());
        wait_for("it waits", WITHIN, || p.shared.st.lock_ok().node_away);
        p.asked(None);
        p.seek(Duration::ZERO);
        wait_for("its words", WITHIN, || lines_of(&told).len() >= 2);
        let files = lines_of(&told)
            .into_iter()
            .filter(|l| matches!(Command::from_line(l), Some(Command::File { .. })));
        assert_eq!(files.count(), 1);
    }

    /// A player that can't run, its program not there or ending before it says that it is,
    /// is started again after a wait only; the graphics device is blamed only by one that began
    /// to open it.
    #[test]
    fn one_that_cant_run_waits() {
        let dir = TempDir::new("idn-sw-clip-waits");
        let runs = dir.join("runs");
        let ends = |before: &str| {
            format!(
                "{SOFTWARE}\necho \"$soft\" >> {}\n{before}\nexit 1",
                runs.display()
            )
        };
        let device = format!("[ -z \"$soft\" ] && echo '{}'", Report::OpensDevice.line());
        let gone = Arc::new(Clips {
            exe: Some(dir.join("not-there")),
            ..Default::default()
        });
        let other = TempDir::new("idn-sw-clip-waits-device");
        for clips in [
            gone,
            clips(&dir, &ends(""), 3),
            clips(&other, &ends(&device), 3),
        ] {
            let items = vec![ListItem {
                path: "/a.mp4".into(),
                seconds: 1.0,
                id: None,
            }];
            let cfg = ListConfig::default();
            let p = ClipPlayer::list(clips.clone(), "List".into(), false, items, cfg).unwrap();
            wait_for("its end", WITHIN, || p.shared.st.lock_ok().waits);
            std::thread::sleep(Duration::from_millis(500));
            assert!(p.shared.st.lock_ok().waits, "no other was started");
            assert!(!clips.any_bad());
        }
        assert_eq!(
            lines_of(&runs),
            ["", "", "--software"],
            "once more without the graphics device it was opening"
        );
    }

    /// A program that isn't there is no fault of the file's: it is said, and nothing is
    /// marked bad.
    #[test]
    fn without_its_program_the_file_isnt_blamed() {
        let dir = TempDir::new("idn-sw-clip-none");
        let clips = Arc::new(Clips {
            exe: Some(dir.join("not-there")),
            ..Default::default()
        });
        let e = open(&clips, "/a.mp4", true).err().expect("not opened");
        assert!(e.starts_with("its player can't run: can't start"), "{e}");
        assert!(clips.bad.lock_ok().files.is_empty());
    }
}
