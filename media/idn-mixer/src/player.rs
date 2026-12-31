//! The track player (spec/extensions/idn-mixer.md §M.32): prepared multitrack material
//! (stems, a click, a guide) played onto chosen desk channels in place of their inputs,
//! driven by commands: a set list of tracks, play, pause, stop with a fade, the next track
//! with no gap, a jump to a section at the end of the bar (or at once), a section looped
//! until released, and a count-in clicked by the desk.
//!
//! Each stem has a role (click, guide, drums…); the desk's player patch puts each role on
//! a channel. The set's roles make its lanes ([`Roles`]): one a mono role, two a stereo
//! one. A reader thread renders the lanes about 2 s ahead, a block at a time (its loops,
//! jumps, crossfades and count-in clicks done there), from the files on disk and, at each
//! section's and track's start, from memory ([`track::Prepared`]): a jump never waits for
//! the disk. The desk's clock takes a block each tick ([`PlayerFeed::tick`]), as it takes a
//! soundcheck's, nothing allocated or freed there; the fades of a pause or a stop are
//! made there too, so they act at once. A command that changes what is already rendered
//! cuts the queue where its change falls and renders on from there.

use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

mod render;
#[cfg(test)]
mod tests;
pub mod track;

pub use track::{CountIn, TrackInfo, tracks};

/// Rendered ahead, at most, seconds.
const AHEAD_SECS: f64 = 2.0;
/// A crossfade (a jump, a loop's turn, the next track), seconds.
pub const XFADE_SECS: f64 = 0.005;
/// A stop's fade when none is given, seconds; at most this long.
pub const STOP_FADE_SECS: f64 = 0.05;
pub const STOP_FADE_MAX: f64 = 30.0;
/// What a change made while playing leaves as it was, at least, seconds (the clock's
/// next blocks): a change "at once" acts this far ahead.
const MARGIN_SECS: f64 = 0.01;
/// A count-in's bars, at most.
pub const COUNT_IN_BARS_MAX: u32 = 8;
/// How long a command waits for the reader to take it.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// The set's lanes: each role's one (mono) or two (stereo, when any of its stems is)
/// lanes, in order of first use.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Roles {
    names: Vec<String>,
    first: Vec<usize>,
    count: Vec<usize>,
    total: usize,
}

impl Roles {
    /// The roles of `tracks`' stems and each track's click role.
    pub fn of(tracks: &[Arc<TrackInfo>]) -> Roles {
        let mut names: Vec<String> = Vec::new();
        let mut stereo: Vec<bool> = Vec::new();
        for t in tracks {
            for s in &t.stems {
                match names.iter().position(|n| *n == s.role) {
                    Some(i) => stereo[i] |= s.channels.len() == 2,
                    None => {
                        names.push(s.role.clone());
                        stereo.push(s.channels.len() == 2);
                    }
                }
            }
            if !names.contains(&t.click_role) {
                names.push(t.click_role.clone());
                stereo.push(false);
            }
        }
        let mut r = Roles::default();
        for (n, st) in names.into_iter().zip(stereo) {
            r.first.push(r.total);
            r.count.push(if st { 2 } else { 1 });
            r.total += if st { 2 } else { 1 };
            r.names.push(n);
        }
        r
    }

    /// Lanes in all.
    pub fn lanes(&self) -> usize {
        self.total
    }

    /// Role `role`'s first lane and how many it has.
    pub fn lanes_of(&self, role: &str) -> Option<(usize, usize)> {
        let i = self.names.iter().position(|n| n == role)?;
        Some((self.first[i], self.count[i]))
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }
}

/// Where a role plays: the desk channel (from 0) the patch gives it, and the role's lanes
/// (none: a role the set doesn't have, whose channel is silent while the set is loaded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub channel: usize,
    pub lanes: Option<(usize, usize)>,
}

/// An event of the player's, for the push channel: `player_track`, `player_section`,
/// `player_ended`, `player_failed`.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerEvent {
    pub name: &'static str,
    pub level: &'static str,
    pub text: String,
    pub fields: Value,
}

/// Where the player's sound comes from and how it runs.
#[derive(Debug, Clone)]
pub struct PlayerConfig {
    /// The tracks folder, and the set list: folders in it, in order.
    pub root: PathBuf,
    pub tracks: Vec<String>,
    /// The desk's rate and block.
    pub rate: u32,
    pub block: usize,
    /// Where tracks at another rate are kept once converted, and how much of them.
    pub cache: track::Cache,
}

/// A place in a block where a run of the source starts.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Mark {
    /// Frames into the block.
    off: u32,
    /// The track (in the set list) and its frame there (for a count-in: the frame it
    /// counts in to).
    slot: u32,
    src: u64,
    /// A count-in's click, not the track.
    count: bool,
    /// The source jumps here (a jump, another track, a start).
    jump: bool,
    /// A loop turns here.
    turn: bool,
}

/// Runs marked in a block, at most (more are played but not marked).
const MARKS: usize = 8;

/// A rendered block: each lane's frames, where they come from.
struct PBlock {
    /// The output frame it starts at.
    out: u64,
    lanes: Vec<Vec<f32>>,
    marks: [Mark; MARKS],
    n: usize,
    /// Nothing is rendered after it (the track ended in it).
    last: bool,
    end: bool,
}

impl PBlock {
    fn new(lanes: usize, block: usize) -> PBlock {
        PBlock {
            out: 0,
            lanes: vec![vec![0.0; block]; lanes],
            marks: [Mark::default(); MARKS],
            n: 0,
            last: false,
            end: false,
        }
    }

    fn len(&self) -> usize {
        self.lanes.first().map_or(0, Vec::len)
    }

    /// Whether it is the block `other` is a copy of.
    fn same(&self, other: &PBlock) -> bool {
        self.out == other.out && self.n == other.n && self.marks[..self.n] == other.marks[..other.n]
    }

    /// Made a copy of `from` (as many lanes, each as long: nothing allocated).
    fn copy(&mut self, from: &PBlock) {
        for (to, from) in self.lanes.iter_mut().zip(&from.lanes) {
            to.clear();
            to.extend_from_slice(from);
        }
        (self.out, self.marks, self.n) = (from.out, from.marks, from.n);
        (self.last, self.end) = (from.last, from.end);
    }

    fn mark(&mut self, m: Mark) {
        if self.n < MARKS {
            self.marks[self.n] = m;
            self.n += 1;
        }
    }

    /// The source at frame `k` of the block (its mark's, run on).
    fn source_at(&self, k: usize) -> Option<Mark> {
        let m = *self.marks[..self.n]
            .iter()
            .rev()
            .find(|m| m.off as usize <= k)?;
        let ahead = (k - m.off as usize) as u64;
        Some(Mark {
            src: if m.count { m.src } else { m.src + ahead },
            ..m
        })
    }
}

/// What a fade on the clock ends in.
#[derive(Debug, Clone, Copy, PartialEq)]
enum After {
    Pause,
    Stop,
}

/// The last block played: its start and marks.
#[derive(Debug, Clone, Copy, Default)]
struct Played {
    out: u64,
    marks: [Mark; MARKS],
    n: usize,
}

/// What the clock and the reader share (the clock tries it once a block).
struct Live {
    playing: bool,
    /// Waiting for a first block (a start, a track being made ready): an empty queue is
    /// not an underrun.
    awaiting: bool,
    queue: VecDeque<PBlock>,
    routes: Vec<Route>,
    /// The clock's gain and its ramp a frame (a play after a pause starts at 0); what a
    /// ramp to silence ends in.
    gain: f32,
    step: f32,
    then: Option<After>,
    played: Option<Played>,
    underruns: u64,
    /// For the reader: a fade that ended, a track played to its end, something to do.
    after: Option<After>,
    ended: bool,
    wake: bool,
    stop: bool,
}

impl Live {
    /// The next block, its fade made (`None`: not rendered in time, an underrun, counted).
    fn next(&mut self) -> Option<PBlock> {
        let b = self.take(true);
        if b.is_none() && !self.awaiting {
            self.underruns += 1;
        }
        b
    }

    /// The queue's first block, played; `faded`: the clock's gain goes over it.
    fn take(&mut self, faded: bool) -> Option<PBlock> {
        let mut b = self.queue.pop_front()?;
        self.awaiting = false;
        if faded {
            ramp(self, &mut b);
        }
        self.played = Some(Played {
            out: b.out,
            marks: b.marks,
            n: b.n,
        });
        if b.last {
            self.playing = false;
            self.ended |= b.end;
        }
        Some(b)
    }
}

/// What the reader says of where the player is, for the state.
#[derive(Debug, Clone, Default)]
struct Status {
    /// The track heard (or cued), its section and frame.
    current: usize,
    section: Option<usize>,
    position: u64,
    counting_in: bool,
    /// The span looped (its section, if it is one).
    looping: Option<(Option<usize>, u64, u64)>,
    /// A jump waiting for its bar line: its section.
    queued: Option<usize>,
    /// Each track made ready, and why one couldn't be.
    ready: Vec<bool>,
    failed: Vec<Option<String>>,
    error: Option<String>,
}

struct Inner {
    live: Mutex<Live>,
    cv: Condvar,
    status: Mutex<Status>,
}

impl Inner {
    /// The reader woken (a command, a track made ready).
    fn wake(&self) {
        self.live.lock_ok().wake = true;
        self.cv.notify_all();
    }
}

/// A command for the reader.
#[derive(Debug, Clone)]
enum Cmd {
    Play {
        track: Option<usize>,
        section: Option<String>,
    },
    Pause,
    Stop {
        fade_s: f64,
    },
    Next,
    Jump {
        section: String,
        now: bool,
    },
    Loop {
        section: Option<String>,
        on: bool,
    },
    CountIn {
        bars: u32,
    },
}

type Answer = SyncSender<Result<(), String>>;

/// A set list loaded into the player; stopped (its threads ended) when dropped.
pub struct Player {
    tracks: Arc<Vec<Arc<TrackInfo>>>,
    roles: Arc<Roles>,
    root: PathBuf,
    rate: u32,
    inner: Arc<Inner>,
    cmds: Mutex<Sender<(Cmd, Answer)>>,
    /// Blocks played, back to the reader to be used again.
    used: SyncSender<PBlock>,
    stop: Arc<AtomicBool>,
    reader: Option<std::thread::JoinHandle<()>>,
    loader: Option<std::thread::JoinHandle<()>>,
    /// A block's frames ([`Player::feed`] makes its room by them).
    block: usize,
}

/// Routes a [`PlayerFeed`] has room for: a role each.
const ROUTES: usize = 256;

/// The player's end on the desk's clock ([`Player::feed`]): each block of it, never waited
/// for.
///
/// What is rendered ahead is behind a lock that the reader, the commands and the state take
/// too. The clock only tries it. So that a block it finds held is still heard, it keeps a
/// copy of the block after the one it plays, its fade made: that one is played then, and
/// taken from what is rendered at the next look. (Held twice in a row: silence, counted as
/// an underrun.) All its room is made with it; whoever asked for it frees it.
pub struct PlayerFeed {
    inner: Arc<Inner>,
    used: SyncSender<PBlock>,
    /// The routes as last seen.
    routes: Vec<Route>,
    /// The block after the one last played, as it is heard, and the gain's step before it
    /// (`None`: there was none).
    ahead: PBlock,
    ahead_step: Option<f32>,
    /// The step the block played from the copy was made with; it is still in the queue.
    owed: Option<f32>,
    /// Whether a block was due next at the last look, and those that were due and silent
    /// since: told as underruns at the next.
    due: bool,
    silent: u64,
}

impl PlayerFeed {
    /// [`Player::tick`], without waiting.
    pub fn tick<R>(&mut self, f: impl FnOnce(&[Route], Option<&[Vec<f32>]>) -> R) -> R {
        let Some(mut g) = self.inner.live.try_lock_ok() else {
            let step = self.ahead_step.take();
            if step.is_some() {
                self.owed = step;
            } else if self.due {
                self.silent += 1;
            }
            let lanes = step.is_some().then_some(self.ahead.lanes.as_slice());
            return f(&self.routes, lanes);
        };
        g.underruns += std::mem::take(&mut self.silent);
        // The one played from the copy, if it is still there (rendered anew meanwhile, it
        // has other marks) and nothing stopped the player since.
        if let Some(step) = self.owed.take()
            && g.playing
            && g.queue.front().is_some_and(|b| b.same(&self.ahead))
        {
            // (A fade asked for since begins with the next block, not in one heard.)
            let faded = g.step == step;
            if let Some(b) = g.take(faded) {
                let _ = self.used.try_send(b);
            }
        }
        if self.routes != g.routes {
            self.routes.clear();
            self.routes.extend_from_slice(&g.routes);
        }
        let block = if g.playing { g.next() } else { None };
        let r = f(&self.routes, block.as_ref().map(|b| b.lanes.as_slice()));
        if let Some(b) = block {
            // (The queue has room for every block: never freed here.)
            let _ = self.used.try_send(b);
        }
        self.due = g.playing && !g.awaiting;
        self.ahead_step = None;
        if g.playing
            && let Some(b) = g.queue.front()
        {
            self.ahead.copy(b);
            let (mut gain, mut step) = (g.gain, g.step);
            let down = ramp_lanes(&mut gain, &mut step, &mut self.ahead.lanes);
            // (Nothing is due after the track's last block, or one a fade ends in.)
            self.due &= !b.last && !down;
            self.ahead_step = Some(g.step);
        }
        drop(g);
        self.inner.cv.notify_all();
        r
    }
}

impl Player {
    /// Its end on the desk's clock, all its room made here. (One at a time: both would take
    /// its blocks.)
    pub fn feed(&self) -> PlayerFeed {
        PlayerFeed {
            inner: self.inner.clone(),
            used: self.used.clone(),
            routes: Vec::with_capacity(ROUTES),
            ahead: PBlock::new(self.roles.lanes(), self.block),
            ahead_step: None,
            owed: None,
            due: false,
            silent: 0,
        }
    }

    /// Loads set list `cfg.tracks` (each folder read and checked now; refused with why),
    /// stopped at the first track's start; `events` takes what it says.
    pub fn open(
        cfg: PlayerConfig,
        events: Box<dyn Fn(PlayerEvent) + Send>,
    ) -> Result<Player, String> {
        if cfg.tracks.is_empty() {
            return Err("tracks: at least one track's folder".into());
        }
        if !idn_open_protocol::node::rate::valid(cfg.rate) {
            return Err(format!("{} Hz: not a desk rate", cfg.rate));
        }
        let mut list = Vec::new();
        for f in &cfg.tracks {
            list.push(Arc::new(TrackInfo::open(&cfg.root, f, cfg.rate)?));
        }
        let tracks = Arc::new(list);
        let roles = Arc::new(Roles::of(&tracks));
        let block = cfg.block.max(1);
        let ahead = ((AHEAD_SECS * f64::from(cfg.rate)) as usize / block).max(16);
        let inner = Arc::new(Inner {
            live: Mutex::new(Live {
                playing: false,
                awaiting: true,
                queue: VecDeque::with_capacity(ahead + 4),
                routes: Vec::new(),
                gain: 1.0,
                step: 0.0,
                then: None,
                played: None,
                underruns: 0,
                after: None,
                ended: false,
                wake: false,
                stop: false,
            }),
            cv: Condvar::new(),
            status: Mutex::new(Status {
                ready: vec![false; tracks.len()],
                failed: vec![None; tracks.len()],
                ..Status::default()
            }),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = channel::<(Cmd, Answer)>();
        // (Room for every block there is: the clock never frees one.)
        let (used, used_rx) = sync_channel::<PBlock>(ahead + 64);
        let (ask_tx, ask_rx) = channel::<usize>();
        let (made_tx, made_rx) = channel::<(usize, Result<Arc<track::Prepared>, String>)>();
        let loader = {
            let (tracks, roles, cache, stop, inner) = (
                tracks.clone(),
                roles.clone(),
                cfg.cache.clone(),
                stop.clone(),
                inner.clone(),
            );
            std::thread::Builder::new()
                .name("idn-mixer-player-load".into())
                .spawn(move || load_loop(&tracks, &roles, &cache, &stop, &ask_rx, &made_tx, &inner))
                .map_err(|e| e.to_string())?
        };
        let reader = {
            let r = render::Reader::new(render::ReaderParts {
                inner: inner.clone(),
                tracks: tracks.clone(),
                roles: roles.clone(),
                rate: cfg.rate,
                block,
                ahead,
                cmds: cmd_rx,
                used: used_rx,
                ask: ask_tx,
                made: made_rx,
                events,
            });
            std::thread::Builder::new()
                .name("idn-mixer-player".into())
                .spawn(move || r.run())
                .map_err(|e| e.to_string())?
        };
        Ok(Player {
            tracks,
            roles,
            root: cfg.root,
            rate: cfg.rate,
            inner,
            cmds: Mutex::new(cmd_tx),
            used,
            stop,
            reader: Some(reader),
            loader: Some(loader),
            block,
        })
    }

    pub fn tracks(&self) -> &[Arc<TrackInfo>] {
        &self.tracks
    }

    pub fn roles(&self) -> &Roles {
        &self.roles
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The routes the clock plays by (the patch, as [`Route`]s).
    pub fn set_routes(&self, routes: Vec<Route>) {
        let old = std::mem::replace(&mut self.inner.live.lock_ok().routes, routes);
        drop(old);
    }

    /// The routes for `patch` (role → channel from 1).
    pub fn routes_for(&self, patch: &std::collections::BTreeMap<String, usize>) -> Vec<Route> {
        patch
            .iter()
            .filter_map(|(role, &ch)| {
                Some(Route {
                    channel: ch.checked_sub(1)?,
                    lanes: self.roles.lanes_of(role),
                })
            })
            .collect()
    }

    fn ask(&self, c: Cmd) -> Result<(), String> {
        let (tx, rx) = sync_channel(1);
        self.cmds
            .lock_ok()
            .send((c, tx))
            .map_err(|_| "the player has stopped".to_owned())?;
        self.inner.wake();
        rx.recv_timeout(ANSWER_WITHIN)
            .map_err(|_| "the player didn't answer".to_owned())?
    }

    fn slot_of(&self, track: &str) -> Result<usize, String> {
        let t = track.trim();
        self.tracks
            .iter()
            .position(|x| x.folder == t)
            .or_else(|| {
                self.tracks
                    .iter()
                    .position(|x| x.name.eq_ignore_ascii_case(t))
            })
            .ok_or_else(|| format!("track {t:?} isn't in the set list"))
    }

    /// Plays: from where it is, or from `track` (its folder or name; at its start) and/or
    /// `section` (by name; of several, the first at or after where it is). While playing,
    /// a track or section given takes over at once, crossfaded.
    pub fn play(&self, track: Option<&str>, section: Option<&str>) -> Result<(), String> {
        let track = track.map(|t| self.slot_of(t)).transpose()?;
        self.ask(Cmd::Play {
            track,
            section: section.map(str::to_owned),
        })
    }

    /// Pauses (a few ms' fade), where it is.
    pub fn pause(&self) -> Result<(), String> {
        self.ask(Cmd::Pause)
    }

    /// Stops, fading out over `fade_s` (absent: 0.05 s), back to the track's start.
    pub fn stop(&self, fade_s: Option<f64>) -> Result<(), String> {
        let f = fade_s.unwrap_or(STOP_FADE_SECS);
        if !f.is_finite() || !(0.0..=STOP_FADE_MAX).contains(&f) {
            return Err(format!("fade_s: 0 to {STOP_FADE_MAX} seconds"));
        }
        self.ask(Cmd::Stop { fade_s: f })
    }

    /// The next track of the set list: at once, crossfaded, while playing (it is ready in
    /// memory: no gap); cued at its start otherwise.
    pub fn next(&self) -> Result<(), String> {
        self.ask(Cmd::Next)
    }

    /// To `section`: at the end of the bar (by the track's tempo and time signature), or
    /// with `now` at once (crossfaded); stopped or paused, it is cued there.
    pub fn jump(&self, section: &str, now: bool) -> Result<(), String> {
        self.ask(Cmd::Jump {
            section: section.to_owned(),
            now,
        })
    }

    /// Loops the section playing (or `section`, reached as a jump is) until turned off;
    /// then plays on from its end.
    pub fn set_loop(&self, section: Option<&str>, on: bool) -> Result<(), String> {
        self.ask(Cmd::Loop {
            section: section.map(str::to_owned),
            on,
        })
    }

    /// Clicks `bars` bars on the click role's channel at the track's tempo, then plays.
    pub fn count_in(&self, bars: u32) -> Result<(), String> {
        if !(1..=COUNT_IN_BARS_MAX).contains(&bars) {
            return Err(format!("bars: 1 to {COUNT_IN_BARS_MAX}"));
        }
        self.ask(Cmd::CountIn { bars })
    }

    /// Once a block, for whoever has no [`PlayerFeed`] of it: the block to play (`None`:
    /// paused, stopped, or not rendered in time, an underrun, counted) with the routes, to
    /// `f`. Nothing is
    /// allocated or freed here, and the reader holds this lock only for moments.
    pub fn tick<R>(&self, f: impl FnOnce(&[Route], Option<&[Vec<f32>]>) -> R) -> R {
        let mut g = self.inner.live.lock_ok();
        let block = if g.playing { g.next() } else { None };
        let r = f(&g.routes, block.as_ref().map(|b| b.lanes.as_slice()));
        if let Some(b) = block {
            // (The queue has room for every block: never freed here.)
            let _ = self.used.try_send(b);
        }
        drop(g);
        self.inner.cv.notify_all();
        r
    }

    /// Where it is, for the push channel ~10 times a second: the track, section, position,
    /// whether it plays, loops, counts in, a jump queued.
    pub fn position(&self) -> Value {
        let st = self.inner.status.lock_ok().clone();
        let (playing, underruns) = {
            let g = self.inner.live.lock_ok();
            (g.playing, g.underruns)
        };
        let t = &self.tracks[st.current.min(self.tracks.len() - 1)];
        let section = |i: Option<usize>| {
            i.and_then(|i| t.sections.get(i))
                .map(|m| json!({"id": m.id, "name": m.name}))
        };
        json!({
            "current": st.current,
            "track": t.folder,
            "section": section(st.section),
            "position_s": t.secs(st.position),
            "position_samples": st.position,
            "playing": playing,
            "counting_in": st.counting_in,
            "looping": st.looping.map(|(s, a, b)| json!({
                "section": section(s), "from_s": t.secs(a), "to_s": t.secs(b),
            })),
            "queued": st.queued.map(|s| section(Some(s))),
            "underruns": underruns,
        })
    }

    /// The whole of its state: the set list and [`Player::position`], each track ready or
    /// not, the next one ready, its error.
    pub fn status(&self) -> Value {
        let st = self.inner.status.lock_ok().clone();
        let mut v = self.position();
        v["tracks"] = json!(
            self.tracks
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let mut l = t.listing();
                    l["ready"] = json!(st.ready.get(i).copied().unwrap_or(false));
                    l["error"] = json!(st.failed.get(i).cloned().flatten());
                    l
                })
                .collect::<Vec<_>>()
        );
        v["next_ready"] = json!(st.ready.get(st.current + 1).copied().unwrap_or(false));
        v["roles"] = json!(self.roles.names());
        v["tracks_dir"] = json!(self.root.to_string_lossy());
        v["error"] = json!(st.error);
        v
    }
}

/// The clock's gain over block `b`: a fade-in after a pause, a fade-out to a pause or a
/// stop (the rest of the block silent once it is down, and the player stopped).
fn ramp(g: &mut Live, b: &mut PBlock) {
    if ramp_lanes(&mut g.gain, &mut g.step, &mut b.lanes) {
        g.playing = false;
        g.after = g.then.take();
    }
}

/// `gain` going by `step` a frame over `lanes`: whether it came down to silence in them
/// (the rest of them silent then, and the gain back at 1).
fn ramp_lanes(gain: &mut f32, step: &mut f32, lanes: &mut [Vec<f32>]) -> bool {
    if *step == 0.0 && *gain == 1.0 {
        return false;
    }
    for k in 0..lanes.first().map_or(0, Vec::len) {
        *gain = (*gain + *step).clamp(0.0, 1.0);
        for l in lanes.iter_mut() {
            l[k] *= *gain;
        }
        if *step > 0.0 && *gain >= 1.0 {
            *step = 0.0;
        }
        if *step < 0.0 && *gain <= 0.0 {
            for l in lanes.iter_mut() {
                l[k..].fill(0.0);
            }
            (*gain, *step) = (1.0, 0.0);
            return true;
        }
    }
    false
}

impl Drop for Player {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            // Under the lock: the reader looks at it under the lock before it waits.
            self.inner.live.lock_ok().stop = true;
        }
        self.inner.cv.notify_all();
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
        if let Some(t) = self.loader.take() {
            let _ = t.join();
        }
    }
}

/// The loader: each track asked for made ready (converted, its starts read), in turn.
fn load_loop(
    tracks: &[Arc<TrackInfo>],
    roles: &Roles,
    cache: &track::Cache,
    stop: &AtomicBool,
    ask: &Receiver<usize>,
    made: &Sender<(usize, Result<Arc<track::Prepared>, String>)>,
    inner: &Inner,
) {
    while let Ok(slot) = ask.recv() {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let Some(info) = tracks.get(slot) else {
            continue;
        };
        let r = track::prepare(info.clone(), roles, cache, stop).map(Arc::new);
        if info.rate != info.desk_rate {
            cache.trim(tracks);
        }
        if made.send((slot, r)).is_err() {
            return;
        }
        inner.wake();
    }
}
