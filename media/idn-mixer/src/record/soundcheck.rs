//! The virtual soundcheck ([`Soundcheck`]): transport, sections, and what it plays.

use super::*;

/// Transport commands for a soundcheck.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Transport {
    Play,
    Pause,
    /// To a time, seconds (a section looped is let go when the time is out of it).
    Locate(f64),
    Loop(bool),
    /// A section looped at a speed, its pitch kept: from where it plays when that is in
    /// the section, else from its start. The same section again changes the speed alone.
    Section(Section),
    /// The section loop let go: on from where it is, at 1×.
    Release,
}

/// A section of a recording looped: `from..to`, recording frames, at `speed` (0.5–1.5,
/// pitch kept).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Section {
    pub from: u64,
    pub to: u64,
    pub speed: f64,
}

pub(super) struct PlayState {
    pub(super) playing: bool,
    pub(super) looped: bool,
    /// Blocks read ahead, each with its frame position.
    pub(super) queue: VecDeque<(u64, Block)>,
    /// The frame position the reader is at, and where a locate asks it to go.
    pub(super) read_at: u64,
    pub(super) locate: Option<u64>,
    /// The frame position of the block last played.
    pub(super) played: u64,
    /// The stretch played on without a jump, and those before it, each with where it ended
    /// (the last [`STRETCHES`]).
    pub(super) stretch: u64,
    pub(super) stretches: VecDeque<(u64, u64)>,
    pub(super) underruns: u64,
    /// Nothing read yet since it was loaded, or since the last place asked for emptied
    /// what was read ahead: the first block is on its way, and waiting for it is not a
    /// block read late.
    pub(super) fresh: bool,
    pub(super) ended: bool,
    pub(super) error: Option<String>,
    /// The section looped (none: the recording as it is), and its changes counted: the
    /// reader acts on each.
    pub(super) section: Option<Section>,
    pub(super) plan: u64,
    /// The recording's length now, frames: it grows while the recording is followed.
    pub(super) frames: u64,
    /// The length it will have, when that is known and more than is there (a copy still
    /// being fetched of a finished recording): a place up to it can be asked for.
    pub(super) whole: Option<u64>,
    /// Following a recording another desk is still making (§M.36); the reader at the end
    /// of what is there of it, waiting for more.
    pub(super) following: bool,
    pub(super) at_end: bool,
    /// The files of the tracks its manifest names that aren't there (silent until they
    /// come, while it is followed).
    pub(super) missing: Vec<String>,
    /// The edit list it plays through (§M.37), its changes counted (the reader takes
    /// each).
    pub(super) edit: Option<Arc<edit::play::Plan>>,
    pub(super) edits: u64,
}

/// The stretches played that are remembered.
const STRETCHES: usize = 4096;

/// A stretch's number: no two the same, of two soundchecks either.
pub(super) fn new_stretch() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

impl PlayState {
    /// Another stretch begins at frame `at`: what plays there doesn't follow what played.
    fn jumps_to(&mut self, at: u64) {
        if self.stretches.len() >= STRETCHES {
            self.stretches.pop_front();
        }
        self.stretches.push_back((self.stretch, self.played));
        self.stretch = new_stretch();
        self.played = at;
    }

    /// The next block, while playing (`None`: paused, ended, or not read in time, an
    /// underrun, counted). `jump`: [`Soundcheck`]'s.
    fn next(&mut self, jump: u64) -> Option<Block> {
        if !self.playing {
            return None;
        }
        if let Some((at, b)) = self.queue.pop_front() {
            // (A loop's turn, a section begun, a gap opened where it plays.)
            if at.abs_diff(self.played) > jump {
                self.jumps_to(at);
            } else {
                self.played = at;
            }
            return Some(b);
        }
        // Waiting for the first block after the load or a locate: nothing; at the end,
        // stopped; at the end of what is there of a recording being made, silence until more
        // comes; else late (an underrun).
        if self.locate.is_none() {
            if self.ended {
                self.playing = false;
            } else if !self.at_end && !self.fresh {
                self.underruns += 1;
            }
        }
        None
    }

    /// Whether a block is due after the first of what is read ahead (which the clock has a
    /// copy of): silence in its place is a block late. One is while there is another, and
    /// while the reader is to bring more (at its end, with the last seconds still to play,
    /// it brings none).
    fn due(&self) -> bool {
        let more = !self.ended && !self.at_end && !self.fresh;
        self.playing && self.locate.is_none() && (self.queue.len() > 1 || more)
    }
}

/// A place on the timeline after `moved` (each: everything from a place on, by so many
/// frames; a place in a part closed up waits at the cut).
pub(super) fn moved_to(moved: &[(u64, i64)], mut at: u64) -> u64 {
    for &(from, by) in moved {
        if at >= from {
            at = at.saturating_add_signed(by);
        } else if by < 0 && at >= from.saturating_sub(by.unsigned_abs()) {
            at = from.saturating_sub(by.unsigned_abs());
        }
    }
    at
}

/// A recording playing in place of the live inputs (virtual soundcheck): read ahead on a
/// thread of its own, a block handed to the desk each tick.
pub struct Soundcheck {
    pub name: String,
    pub(super) dir: PathBuf,
    pub(super) labels: Vec<String>,
    pub inputs: Vec<usize>,
    pub(super) rate: u32,
    /// The stretcher's hop at the rate.
    pub(super) hop: usize,
    /// A block further than this from the one before doesn't follow it (a section's speed
    /// takes it further than a block's length, 1.5 of it at most).
    jump: u64,
    pub(super) st: Arc<(Mutex<PlayState>, Condvar)>,
    pub(super) stop: Arc<AtomicBool>,
    /// Blocks played, back to the reader to be freed there ([`Soundcheck::done`]).
    pub(super) used: SyncSender<Block>,
    pub(super) thread: Option<std::thread::JoinHandle<()>>,
    /// The desk input each of a block's tracks plays to, and a block's frames
    /// ([`Soundcheck::feed`] makes its room by them).
    order: Vec<usize>,
    block: usize,
}

/// A soundcheck's end on the desk's clock ([`Soundcheck::feed`]): each block of it, never
/// waited for.
///
/// What is read ahead is behind a lock that the reader, the transport and the status take
/// too. The clock only tries it. So that a block it finds held is still heard, it keeps a
/// copy of the block after the one it plays: that one is played then, and taken from what
/// is read ahead at the next look. (Held twice in a row: silence, counted as an underrun.)
/// All its room is made with it; whoever asked for it frees it.
pub struct SoundcheckFeed {
    /// The desk inputs it plays in place of.
    pub inputs: Vec<usize>,
    jump: u64,
    st: Arc<(Mutex<PlayState>, Condvar)>,
    used: SyncSender<Block>,
    /// The block after the one last played, and its place (`None`: there was none).
    ahead: Block,
    ahead_at: Option<u64>,
    /// The place of the block played from the copy, still in what is read ahead.
    owed: Option<u64>,
    /// Whether a block was due after the copy at the last look ([`PlayState::due`]), and
    /// those that were due and silent since: told as underruns at the next.
    due: bool,
    silent: u64,
}

impl SoundcheckFeed {
    /// This tick's block, by desk input, to `f` (`None`: paused, ended, or not there in
    /// time).
    pub fn tick<R>(&mut self, f: impl FnOnce(Option<&[(usize, Vec<f32>)]>) -> R) -> R {
        let (lock, cv) = &*self.st;
        let Some(mut g) = lock.try_lock_ok() else {
            let at = self.ahead_at.take();
            if at.is_some() {
                self.owed = at;
            } else if self.due {
                self.silent += 1;
            }
            return f(at.is_some().then_some(self.ahead.as_slice()));
        };
        g.underruns += std::mem::take(&mut self.silent);
        // The one played from the copy, if it is still there (not after a locate: what was
        // read ahead is gone then). Taken also when paused since: it was heard.
        let first = g.queue.front().map(|b| b.0);
        let heard = if self.owed.take().is_some_and(|at| first == Some(at)) {
            let playing = std::mem::replace(&mut g.playing, true);
            let b = g.next(self.jump);
            g.playing = playing;
            b
        } else {
            None
        };
        let block = g.next(self.jump);
        self.due = g.due();
        self.ahead_at = None;
        if g.playing
            && let Some((at, b)) = g.queue.front()
        {
            // (Always the same tracks and frames: its room was made for them.)
            for ((_, to), (_, from)) in self.ahead.iter_mut().zip(b) {
                to.clear();
                to.extend_from_slice(from);
            }
            self.ahead_at = (b.len() == self.ahead.len()).then_some(*at);
        }
        drop(g);
        if block.is_some() || heard.is_some() {
            cv.notify_all();
        }
        let r = f(block.as_deref());
        // (Freed by the reader, not here.)
        for b in [heard, block].into_iter().flatten() {
            let _ = self.used.try_send(b);
        }
        r
    }
}

/// Read ahead, at most, in seconds (in blocks: by the block's size).
pub(super) const AHEAD_SECS: usize = 2;

/// Blocks played that can wait to be freed by the reader (it frees them each time it
/// wakes, which a block taken does).
pub(super) const USED_DEPTH: usize = 64;

/// A crossfade at a section's turn, and where a change cuts what was read ahead, seconds.
pub(super) const FADE_SECS: f64 = 0.005;

/// What was read ahead kept when the section loop changes while playing (the rest made
/// again by the new plan), seconds; two blocks at least.
pub(super) const KEEP_SECS: f64 = 0.04;

/// A section looped is this many of the stretcher's hops long at least.
pub(super) const SECTION_HOPS: usize = 4;

/// A recording being made is looked at again this often (§M.36).
pub const LOOK_EVERY: Duration = Duration::from_millis(500);

/// Where playing goes on from at recording frame `at`: there, or the section's start
/// when `at` is out of the section looped.
pub(super) fn start_in(section: Option<Section>, at: u64) -> u64 {
    match section {
        Some(s) if !(s.from..s.to).contains(&at) => s.from,
        _ => at,
    }
}

impl Soundcheck {
    /// Opens recording `dir` to play `block`-frame blocks to a desk of `inputs` inputs;
    /// paused at its start. One another desk is still making is followed as it grows
    /// (§M.36): its length looked at again every [`LOOK_EVERY`], and playing waits at the
    /// end of what is there for more. A track its manifest names whose file isn't there
    /// plays silence on its input (its status's `missing`), and is taken in if its file
    /// comes while the recording is followed.
    pub fn open(dir: &Path, block: usize, inputs: usize, rate: u32) -> io::Result<Soundcheck> {
        let ahead = (AHEAD_SECS * rate as usize / block.max(1)).max(16);
        let session = Session::open_now(dir)?;
        if session.rate != rate {
            return Err(idn_common::err::invalid_data(format!(
                "recorded at {} Hz; the desk runs at {rate}",
                session.rate
            )));
        }
        // (One being made may have nothing on the disk yet: it comes.)
        if session.frames == 0 && !session.following() {
            return Err(idn_common::err::invalid_data(
                "the recording is empty: its files hold no audio",
            ));
        }
        let st = Arc::new((
            Mutex::new(PlayState {
                playing: false,
                looped: false,
                queue: VecDeque::new(),
                read_at: 0,
                locate: None,
                played: 0,
                stretch: new_stretch(),
                stretches: VecDeque::with_capacity(STRETCHES),
                underruns: 0,
                fresh: true,
                ended: false,
                error: None,
                section: None,
                plan: 0,
                frames: session.frames,
                whole: session.whole,
                following: session.following(),
                at_end: false,
                missing: session.missing(),
                edit: None,
                edits: 0,
            }),
            Condvar::new(),
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let (labels, ins) = (session.labels(), session.inputs());
        let order = session.order(inputs);
        let (s2, stop2, dir2) = (st.clone(), stop.clone(), dir.to_owned());
        let (used, used_rx) = sync_channel::<Block>(USED_DEPTH);
        let thread = std::thread::Builder::new()
            .name("idn-mixer-soundcheck".into())
            .spawn(move || {
                read_ahead(session, &dir2, &s2, &stop2, &used_rx, block, inputs, ahead)
            })?;
        Ok(Soundcheck {
            name: dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            dir: dir.to_owned(),
            labels,
            inputs: ins,
            rate,
            // (A stretcher of no tracks: its hop alone.)
            hop: Stretch::new(0, rate).hop(),
            jump: 2 * block as u64,
            st,
            stop,
            used,
            thread: Some(thread),
            order,
            block,
        })
    }

    /// Its end on the desk's clock, all its room made here. (One at a time: both would take
    /// its blocks.)
    pub fn feed(&self) -> SoundcheckFeed {
        let room = |&i: &usize| (i, Vec::with_capacity(self.block));
        SoundcheckFeed {
            inputs: self.inputs.clone(),
            jump: self.jump,
            st: self.st.clone(),
            used: self.used.clone(),
            ahead: self.order.iter().map(room).collect(),
            ahead_at: None,
            owed: None,
            due: false,
            silent: 0,
        }
    }

    /// The recording's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The recording's rate.
    pub fn rate(&self) -> u32 {
        self.rate
    }

    /// The recording's length, frames: what is there of it while it is followed.
    pub fn frames(&self) -> u64 {
        self.st.0.lock_ok().frames
    }

    /// Whether it follows a recording another desk is still making (§M.36): until a
    /// look finds it no longer being made ([`being_made`]).
    pub fn following(&self) -> bool {
        self.st.0.lock_ok().following
    }

    /// Played through an edit list from now on (`None`: as recorded): places and the
    /// length are then the list's timeline's. While playing, the change is heard within
    /// what is kept of the read-ahead (a few blocks), crossfaded; the place stays, but
    /// for `moved` (what the change moved along the timeline: from a place on, by so
    /// many frames), which the place goes with, at once: [`Soundcheck::place`] is on the
    /// new timeline when this returns. (It followed as the reader took the change, a moment
    /// later: a place asked for in between was still on the old one.)
    pub fn set_plan(&self, plan: Option<Arc<edit::play::Plan>>, moved: &[(u64, i64)]) {
        let (lock, cv) = &*self.st;
        let mut g = lock.lock_ok();
        g.edit = plan;
        g.edits += 1;
        g.plan += 1;
        if !moved.is_empty() {
            g.played = moved_to(moved, g.played);
            g.read_at = moved_to(moved, g.read_at);
            g.locate = g.locate.map(|to| moved_to(moved, to));
            for (_, end) in g.stretches.iter_mut() {
                *end = moved_to(moved, *end);
            }
            for (at, _) in g.queue.iter_mut() {
                *at = moved_to(moved, *at);
            }
        }
        // (The section looped is a span of the timeline as it was: let go.)
        g.section = None;
        drop(g);
        cv.notify_all();
    }

    /// The edit list it plays through.
    pub fn plan(&self) -> Option<Arc<edit::play::Plan>> {
        self.st.0.lock_ok().edit.clone()
    }

    /// The shortest section [`Transport::Section`] should loop, frames: four of the
    /// stretcher's hops.
    pub fn section_min(&self) -> u64 {
        (SECTION_HOPS * self.hop) as u64
    }

    /// A block [`Soundcheck::next`] gave, played: back to the reader, which frees it (the
    /// clock thread freed one a block, a list a track). With the reader that
    /// far behind, freed here.
    pub fn done(&self, b: Block) {
        let _ = self.used.try_send(b);
    }

    pub fn transport(&self, t: Transport) {
        let (lock, cv) = &*self.st;
        let mut g = lock.lock_ok();
        // Blocks read ahead and dropped by a locate: freed after the lock (up to 1000,
        // which the clock waited on).
        let mut gone = std::collections::VecDeque::new();
        match t {
            Transport::Play => {
                if g.ended && g.queue.is_empty() {
                    // (Stopped by an error: its files opened again, on from there.)
                    g.locate = Some(if g.error.is_some() { g.read_at } else { 0 });
                }
                g.playing = true;
            }
            Transport::Pause => g.playing = false,
            Transport::Locate(s) => {
                // What was read ahead is from before it: gone at once. (Past the end, at
                // the end: of what is there, for a recording being made; of a copy still
                // being fetched, up to the length it will have: playing waits there.)
                let f = ((s.max(0.0) * self.rate as f64) as u64)
                    .min(g.frames.max(g.whole.unwrap_or(0)));
                gone = std::mem::take(&mut g.queue);
                g.locate = Some(f);
                g.jumps_to(f);
                g.ended = false;
                // Out of the section looped: let go (the reader takes it with the locate).
                if g.section.is_some_and(|c| !(c.from..c.to).contains(&f)) {
                    g.section = None;
                }
            }
            Transport::Loop(on) => {
                g.looped = on;
                if on && g.ended {
                    if g.queue.is_empty() {
                        // Played out (or stopped by an error): from the start again.
                        g.locate = Some(0);
                    } else {
                        // The reader hit the end with blocks still to play: it goes round
                        // from there (its looped end), those blocks kept. A locate would
                        // drop them, the last seconds never played.
                        g.ended = false;
                    }
                }
            }
            Transport::Section(s) => {
                let s = Section {
                    to: s.to.min(g.frames),
                    speed: if s.speed.is_nan() {
                        1.0
                    } else {
                        s.speed.clamp(SPEED_MIN, SPEED_MAX)
                    },
                    ..s
                };
                if s.from < s.to && g.section != Some(s) {
                    g.section = Some(s);
                    g.plan += 1;
                }
            }
            Transport::Release => {
                if g.section.take().is_some() {
                    g.plan += 1;
                }
            }
        }
        drop(g);
        drop(gone);
        cv.notify_all();
    }

    /// This tick's block, by desk input, while playing (`None`: paused, ended, or not read
    /// in time — an underrun, counted).
    pub fn next(&self) -> Option<Block> {
        let (lock, cv) = &*self.st;
        let mut g = lock.lock_ok();
        let b = g.next(self.jump);
        // (With the lock let go: the reader woken by it had to wait for it.)
        drop(g);
        if b.is_some() {
            cv.notify_all();
        }
        b
    }

    /// Where it is, in samples at `rate`, and whether it plays: the two numbers alone
    /// (the whole status built to read them held this lock, which the desk's clock
    /// takes every block, for as long as the JSON took).
    pub fn place(&self, rate: u32) -> (u64, bool) {
        let (at, playing, _) = self.place_in(rate);
        (at, playing)
    }

    /// [`Soundcheck::place`], and the stretch that place is in: another one after each jump
    /// (a locate, a loop's turn).
    pub fn place_in(&self, rate: u32) -> (u64, bool, u64) {
        let (played, playing, stretch) = {
            let g = self.st.0.lock_ok();
            (g.played, g.playing, g.stretch)
        };
        (self.at_rate(played, rate), playing, stretch)
    }

    /// The stretches played, each with the place it was played to, in samples at `rate`: the
    /// one that plays last (of those before, the last few thousand).
    pub fn stretches(&self, rate: u32) -> Vec<(u64, u64)> {
        let mut all: Vec<(u64, u64)> = {
            let g = self.st.0.lock_ok();
            let now = (g.stretch, g.played);
            g.stretches.iter().copied().chain([now]).collect()
        };
        for (_, end) in &mut all {
            *end = self.at_rate(*end, rate);
        }
        all
    }

    /// Frame `at` in samples at `rate`.
    fn at_rate(&self, at: u64, rate: u32) -> u64 {
        (at as f64 / f64::from(self.rate) * f64::from(rate)).round() as u64
    }

    /// The blocks not read in time so far, played as silence (the number alone, as
    /// [`Soundcheck::place`]).
    pub fn underruns(&self) -> u64 {
        self.st.0.lock_ok().underruns
    }

    /// What it plays and where it is.
    pub fn status(&self) -> Value {
        self.status_later()()
    }

    /// The status, made by what this gives when called: what it is now is copied here, and
    /// the caller lets go of the soundcheck before the JSON is made (the desk's clock takes
    /// it every block).
    pub fn status_later(&self) -> impl FnOnce() -> Value + use<> {
        struct Now {
            frames: u64,
            whole: Option<u64>,
            played: u64,
            following: bool,
            playing: bool,
            at_end: bool,
            looped: bool,
            ended: bool,
            waits: bool,
            section: Option<Section>,
            underruns: u64,
            error: Option<String>,
            missing: Vec<String>,
        }
        let g = {
            let g = self.st.0.lock_ok();
            Now {
                frames: g.frames,
                whole: g.whole,
                played: g.played,
                following: g.following,
                playing: g.playing,
                at_end: g.at_end,
                looped: g.looped,
                ended: g.ended,
                waits: g.queue.is_empty(),
                section: g.section,
                underruns: g.underruns,
                error: g.error.clone(),
                missing: g.missing.clone(),
            }
        };
        let (name, rate) = (self.name.clone(), self.rate);
        let (labels, inputs) = (self.labels.clone(), self.inputs.clone());
        move || {
            let secs = |f: u64| f as f64 / f64::from(rate);
            json!({
                "name": name,
                "tracks": labels,
                "inputs": inputs.iter().map(|i| i + 1).collect::<Vec<_>>(),
                "seconds": secs(g.frames),
                "following": g.following,
                "seconds_whole": g.whole.map(secs),
                "waiting": g.playing && g.at_end && g.waits,
                "position": secs(g.played),
                "playing": g.playing,
                "loop": g.looped,
                "section": g.section.map(|s| json!({
                    "from": secs(s.from),
                    "to": secs(s.to),
                    "speed": s.speed,
                })),
                "ended": g.ended && g.waits,
                "underruns": g.underruns,
                "error": g.error,
                "missing": g.missing,
            })
        }
    }
}

impl Drop for Soundcheck {
    fn drop(&mut self) {
        {
            // Under the lock: the reader checks it under the lock before it sleeps.
            let _g = self.st.0.lock_ok();
            self.stop.store(true, Ordering::Relaxed);
        }
        self.st.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
