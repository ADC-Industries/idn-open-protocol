//! Mix moves (§M.35): every change of the desk's settings while it records, written into
//! the recording's `moves.jsonl` by a thread of its own; on an offline desk, played back
//! as the soundcheck plays (a thread following its place, never the clock's) and in
//! exports, with channels or controls left to the hand, and changes made by hand written
//! into the recording ("touch"), or into a mix version of it (§M.36: a file of its own
//! over the recorded moves, the only place a desk following a recording still being made
//! writes). A version is kept locally (in the desk's state folder, on this machine only;
//! where a new one starts) or with the recording (its folder: the library's copy for a
//! recording of the media library), as the operator chooses (`mix_store`). Failures are
//! events on the push channel: `moves_failed {recording, error}`; a version moved is
//! `mix_stored {recording, name, store}`.

use super::*;
use crate::record::edit::{EditList, Lengths};
use crate::record::moves::{
    self as mv, Coalescer, Keys, Log, Move, MoveChange, MovesSpan, Player, Select, Store, Stretch,
    Version, VersionLine,
};
use idn_library::recording::{NamedFiles, Places, file_name_ok};
use std::cell::Cell;
use std::path::Path;
use std::sync::Weak;
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, SendError, SyncSender, TrySendError, sync_channel,
};
use std::thread::JoinHandle;

#[cfg(test)]
mod tests;

mod console;
mod playback;
mod versions;
use playback::*;
pub(super) use playback::{ExportMoves, own_settings, placed_again, start};
use versions::*;
pub(super) use versions::{
    places, rippling, stored, touch_moved, touch_turn, touches_switched, touches_written,
    unwritten, versions_on_list,
};

/// Changes waiting for the writer, at most (more dropped and counted).
const QUEUE: usize = 256;
/// The writer's held-back leaves written after this long without a change.
const IDLE: Duration = Duration::from_millis(20);
/// The moves' file synced this often.
const SYNC_EVERY: Duration = Duration::from_secs(1);
/// The longest a recording's stop waits for its moves' writer.
const WRITER_WAIT: Duration = Duration::from_secs(10);
/// The playback looks at the soundcheck's place this often.
const FOLLOW_EVERY: Duration = Duration::from_millis(10);
/// A jump forward longer than this (seconds) is a locate: the moves' settings set whole.
const JUMP_S: u64 = 2;
/// A control changed by hand while moves are recorded is left out of the playback this
/// long after each change (ms).
const TOUCH_HOLD_MS: u64 = 1000;
/// A recording's desk settings read, at most (bytes; plugins' states included).
const BASE_MAX: u64 = 256 << 20;
/// A touch into a mix version is written this often while it goes on.
const VERSION_SAVE_EVERY: Duration = Duration::from_secs(5);
/// Touches ended and waiting to be written, at most.
const UNWRITTEN_MAX: usize = 64;
/// A touch that couldn't be written is tried again this often.
const TOUCH_AGAIN: Duration = Duration::from_secs(5);
/// A recording still being made: its recorded moves looked at again this often.
const GROWN_EVERY: Duration = Duration::from_secs(1);

thread_local! {
    /// Set while this thread plays moves back: those changes are not new moves.
    static REPLAYING: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread plays moves back now.
pub(super) fn replaying() -> bool {
    REPLAYING.with(Cell::get)
}

/// The moves commands.
pub(super) fn is_moves_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "moves"
            | "moves_set"
            | "moves_play"
            | "moves_record"
            | "moves_ignore"
            | "mix_open"
            | "mix_delete"
            | "mix_store"
    )
}

/// The moves commands that work while the desk is locked (reading).
pub(super) fn works_locked(cmd: &str) -> bool {
    cmd == "moves"
}

/// A change of the settings, for the writer: its sample, the settings before and after.
struct Change {
    at: u64,
    /// The timeline that sample is on ([`Moves::timeline`]).
    on: u64,
    /// The stretch played it is in ([`Stretch::id`]).
    stretch: u64,
    before: Arc<Settings>,
    after: Arc<Settings>,
}

/// Where a ripple of an edit list (§M.37) puts a control's sample: its keys and the
/// sample, at the desk's rate.
pub(super) type Place = Arc<dyn Fn(&[String], u64) -> u64 + Send + Sync>;

/// A ripple of an edit list, for the writer of a touch under way: samples on the timeline `on`
/// (or one before) are put on the next by `place`.
struct Rippled {
    on: u64,
    place: Place,
}

impl Rippled {
    /// Where sample `at` of timeline `on` is on the one after the ripple, for the control at
    /// `keys`.
    fn placed(&self, on: u64, keys: &[String], at: u64) -> u64 {
        if on <= self.on {
            (self.place)(keys, at)
        } else {
            at
        }
    }
}

/// What the writer's thread is sent.
enum Msg {
    Change(Change),
    /// An edit list's ripple: `first` (the mix versions on its timeline moved), then the
    /// moves of the touch under way moved by it, on the thread (no save of the touch
    /// between the two), and told on `done`; the changes that come after it but are still on
    /// the timeline before are moved as they come.
    Moved {
        first: Box<dyn FnOnce() + Send>,
        rippled: Rippled,
        done: SyncSender<()>,
    },
}

/// The moves being written: those of the recording being made, or those made by hand on
/// an offline desk (kept until they are merged into the recording's).
struct Writer {
    recording: String,
    dir: PathBuf,
    tx: SyncSender<Msg>,
    thread: JoinHandle<Vec<Stretch>>,
}

/// A recording's moves writer taken out, no more moves going to it: ended, what it had
/// written to the disk, by [`MovesEnd::wait`].
pub(super) struct MovesEnd(Writer);

/// Writes the moves a writer keeps in memory somewhere as they grow, how far each stretch was
/// played noted first; with the last ripple they were moved by.
type SaveKept = Box<dyn FnMut(&mut [Stretch], Option<&Rippled>) -> Result<(), String> + Send>;

/// Leaves changed by hand while moves are recorded, each with its last change's sample.
type Touched = Vec<(Keys, u64)>;

/// A desk's moves.
#[derive(Default)]
pub(super) struct Moves {
    /// Changes go to the writer; from the recorder's place (`live`) or the soundcheck's.
    capturing: AtomicBool,
    live: AtomicBool,
    writer: Mutex<Option<Writer>>,
    /// Changes dropped (the writer behind), and moves written by the writer running (each
    /// writer counts its own: one whose touch ended may still be at work).
    dropped: AtomicU64,
    written: Mutex<Arc<AtomicU64>>,
    /// An offline desk's: the moves played back; the recording the soundcheck has loaded
    /// (its name and folder); what is left to the hand; what was changed by hand.
    play: AtomicBool,
    source: Mutex<Option<(String, PathBuf)>>,
    /// The desk's settings as that recording was loaded: the moves' base when its
    /// `desk.json` is missing.
    fallback: Mutex<Option<(PathBuf, Value)>>,
    ignore: Mutex<Vec<Select>>,
    /// The mix version open (§M.36), and where it is kept (or, not written yet, where its
    /// first write goes): played over the recorded moves, and where a touch is written.
    /// `None`: the recorded moves themselves.
    version: Mutex<Option<(String, Store)>>,
    /// (Each touch's own, as `written`.)
    touched: Mutex<Arc<Mutex<Touched>>>,
    /// The moves the playback has loaded.
    loaded: AtomicU64,
    /// The loaded recording's moves changed on disk: read again (and set whole).
    generation: AtomicU64,
    /// An export has the desk; the playback and an export's start take turns here.
    exporting: AtomicBool,
    /// The desk's own settings while an export plays its moves on it: given back at its
    /// end, and what is saved meanwhile.
    own: Mutex<Option<Arc<Settings>>>,
    turn: Mutex<()>,
    stop: AtomicBool,
    follower: Mutex<Option<JoinHandle<()>>>,
    /// A touch's end and an edit list's ripple (§M.37) take turns here: a touch is never
    /// written where its moves were before a ripple moved them.
    touch_turn: Mutex<()>,
    /// Held from before an edit list's ripple looks for a touch under way until the
    /// soundcheck plays on the new timeline: a touch begun waits for it. (Begun while the
    /// ripple was written, its first moves stayed on the old timeline, and its merge took
    /// out what the version had from there to its end.) Locked after `touch_turn`, and after
    /// the desk's `starting`.
    rippling: Mutex<()>,
    /// The ripples the soundcheck's timeline has had: a place is read with it held, so which
    /// timeline it is on is known. Locked after `writer`, and before the soundcheck and the
    /// recorder.
    timeline: Mutex<u64>,
    /// Touches ended, not written yet: those that couldn't be are tried again. Taken out
    /// and changed only with `touch_turn` held; a touch that ends is added without it.
    unwritten: Mutex<Vec<Touch>>,
    /// The recordings of the touches taken out of `unwritten` to be written now. Locked
    /// with `unwritten` held.
    writing: Mutex<Vec<PathBuf>>,
    /// The thread that writes the touches ended.
    saver: Mutex<Option<JoinHandle<()>>>,
}

/// Where the moves of changes made now go: the recording's sample now, and the stretch it is
/// in (`None`: none).
fn here(sh: &Shared) -> Option<(u64, u64)> {
    if sh.moves.live.load(Ordering::Acquire) {
        let r = sh.recorder.lock_ok();
        return Some((r.as_ref()?.position(), 0));
    }
    let (at, playing, stretch) = sh.soundcheck.lock_ok().as_ref()?.place_in(sh.rate);
    playing.then_some((at, stretch))
}

/// A place, read by `at`, and the timeline it is on ([`Moves::timeline`]).
fn on_timeline<T>(sh: &Shared, at: impl FnOnce(&Shared) -> Option<T>) -> Option<(T, u64)> {
    let on = sh.moves.timeline.lock_ok();
    Some((at(sh)?, *on))
}

/// The soundcheck set on another edit list by `f`, or on the open one as it is now; the
/// timeline is another one when it `rippled`.
pub(super) fn timeline_switch(sh: &Shared, rippled: bool, f: impl FnOnce()) {
    let mut on = sh.moves.timeline.lock_ok();
    f();
    *on += u64::from(rippled);
}

/// The soundcheck's place, samples.
fn soundcheck_at(sh: &Shared) -> Option<u64> {
    Some(sh.soundcheck.lock_ok().as_ref()?.place(sh.rate).0)
}

/// Each stretch the soundcheck played, with the sample it was played to.
fn stretches_at(sh: &Shared) -> Option<Vec<(u64, u64)>> {
    Some(sh.soundcheck.lock_ok().as_ref()?.stretches(sh.rate))
}

/// How far each of `kept` was played noted, as `ends` say (one they don't name: as it was).
fn note_ends(kept: &mut [Stretch], ends: &[(u64, u64)]) {
    for s in kept {
        if let Some((_, end)) = ends.iter().find(|(id, _)| *id == s.id) {
            s.until = *end;
        }
    }
}

/// `kept` moved along a timeline by `place`, and how far each was played.
fn stretches_moved(kept: &mut [Stretch], place: &(dyn Fn(&[String], u64) -> u64 + Send + Sync)) {
    for s in kept {
        s.moves = mv::moved(std::mem::take(&mut s.moves), place);
        s.until = place(&[], s.until);
    }
}

/// A change of the settings swapped in (by `change_settings`, `before` the settings it
/// replaced): to the writer, while moves are written and it isn't a move played back.
/// Never waits: a full queue drops it (counted).
pub(super) fn changed(sh: &Shared, before: &Arc<Settings>) {
    let m = &sh.moves;
    if !m.capturing.load(Ordering::Acquire) || replaying() {
        return;
    }
    let after = sh.said.settings();
    if Arc::ptr_eq(before, &after) {
        return;
    }
    let w = m.writer.lock_ok();
    let Some(w) = w.as_ref() else {
        return;
    };
    // (Read with the writer held: a ripple finds the writer after this is sent, or its
    // place is read after the ripple was.)
    let Some(((at, stretch), on)) = on_timeline(sh, here) else {
        return;
    };
    let c = Change {
        at,
        on,
        stretch,
        before: before.clone(),
        after,
    };
    if let Err(TrySendError::Full(_)) = w.tx.try_send(Msg::Change(c)) {
        m.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

/// Where the writer's moves go: the recording's file, or kept in memory.
struct Out {
    file: Option<mv::Appender>,
    kept: Vec<Stretch>,
    count: Arc<AtomicU64>,
    /// Why the file couldn't be written, said once.
    say: Box<dyn Fn(String) + Send>,
    said: bool,
    /// What is kept in memory written somewhere as it grows (a touch into a mix
    /// version), with how many moves it had the last time.
    save: Option<SaveKept>,
    saved: usize,
}

impl Out {
    /// `moves`, made in the stretch `id`.
    fn put(&mut self, moves: Vec<Move>, id: u64) {
        for m in moves {
            let r = match self.file.as_mut() {
                Some(f) => f.put(&m),
                None => {
                    if self.kept.last().is_none_or(|s| s.id != id) {
                        self.kept.push(Stretch {
                            id,
                            ..Default::default()
                        });
                    }
                    if let Some(s) = self.kept.last_mut() {
                        s.moves.push(m);
                    }
                    Ok(())
                }
            };
            match r {
                Ok(()) => {
                    self.count.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => self.failed(e.to_string()),
            }
        }
    }

    fn sync(&mut self) {
        if let Some(Err(e)) = self.file.as_mut().map(mv::Appender::sync) {
            self.failed(e.to_string());
        }
    }

    fn failed(&mut self, e: String) {
        if !self.said {
            self.said = true;
            (self.say)(e);
        }
    }

    /// What is kept written by `save`, when there is more of it than the last time.
    fn save(&mut self, last: Option<&Rippled>) {
        let has: usize = self.kept.iter().map(|s| s.moves.len()).sum();
        if has == self.saved {
            return;
        }
        match self.save.as_mut().map(|f| f(&mut self.kept, last)) {
            // (Not taken for saved: tried again, also with the hand at rest.)
            Some(Err(e)) => self.failed(e),
            _ => self.saved = has,
        }
    }
}

/// The writer's thread: each change made a move (a recording's from the last settings it
/// saw, so one dropped is in the next), coalesced, written; to the end of the queue.
/// What it kept in memory.
fn writing(
    rx: Receiver<Msg>,
    rate: u32,
    live: bool,
    touched: &Mutex<Touched>,
    mut out: Out,
) -> Vec<Stretch> {
    let mut co = Coalescer::new(rate);
    let mut seen: Option<Arc<Settings>> = None;
    let mut last: Option<Rippled> = None;
    let mut stretch = 0;
    let (mut synced, mut saved) = (Instant::now(), Instant::now());
    loop {
        match rx.recv_timeout(IDLE) {
            Ok(Msg::Moved {
                first,
                rippled,
                done,
            }) => {
                first();
                let place = &*rippled.place;
                stretches_moved(&mut out.kept, place);
                co.moved(place);
                for (k, at) in touched.lock_ok().iter_mut() {
                    *at = place(k.as_slice(), *at);
                }
                last = Some(rippled);
                let _ = done.send(());
            }
            Ok(Msg::Change(c)) => {
                let before = if live {
                    seen.take().unwrap_or(c.before)
                } else {
                    c.before
                };
                // (What is held back belongs to the stretch it was made in.)
                if c.stretch != stretch {
                    out.put(co.flush(), stretch);
                    co = Coalescer::new(rate);
                    stretch = c.stretch;
                }
                if let Some(p) = mv::change(&before, &c.after) {
                    let mut moves = vec![Move { at: c.at, set: p }];
                    // (Made while the ripple was written, and on the timeline before it: they
                    // stayed at their places there.)
                    if let Some(r) = last.as_ref().filter(|r| c.on <= r.on) {
                        moves = mv::moved(moves, &*r.place);
                    }
                    for m in moves {
                        if !live {
                            touch(&mut touched.lock_ok(), &m.set, m.at);
                        }
                        out.put(co.push(m.at, &m.set), stretch);
                    }
                }
                if live {
                    seen = Some(c.after);
                }
            }
            Err(RecvTimeoutError::Timeout) => out.put(co.flush(), stretch),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if synced.elapsed() >= SYNC_EVERY {
            out.sync();
            synced = Instant::now();
        }
        if saved.elapsed() >= VERSION_SAVE_EVERY {
            out.save(last.as_ref());
            saved = Instant::now();
        }
    }
    out.put(co.flush(), stretch);
    out.sync();
    out.kept
}

/// The leaves of `patch`, changed by hand at sample `at`.
fn touch(t: &mut Touched, patch: &Value, at: u64) {
    for (k, _) in mv::leaves(patch) {
        match t.iter_mut().find(|(x, _)| *x == k) {
            Some(x) => x.1 = at,
            None => t.push((k, at)),
        }
    }
}

/// Whether the leaf at `keys` was changed by hand a moment before sample `at`.
fn held(t: &[(Keys, u64)], keys: &[String], at: u64, rate: u32) -> bool {
    let hold = TOUCH_HOLD_MS * u64::from(rate) / 1000;
    t.iter().any(|(k, u)| {
        (k.starts_with(keys) || keys.starts_with(k)) && (*u..=u.saturating_add(hold)).contains(&at)
    })
}
