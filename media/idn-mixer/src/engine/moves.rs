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
    self as mv, Coalescer, Keys, Log, Move, MoveChange, MovesSpan, Player, Select, Store, Version,
    VersionLine,
};
use std::cell::Cell;
use std::path::Path;
use std::sync::Weak;
use std::sync::mpsc::{
    Receiver, RecvTimeoutError, SendError, SyncSender, TrySendError, sync_channel,
};
use std::thread::JoinHandle;

#[cfg(test)]
mod tests;

/// Changes waiting for the writer, at most (more dropped and counted).
const QUEUE: usize = 256;
/// The writer's held-back leaves written after this long without a change.
const IDLE: Duration = Duration::from_millis(20);
/// The moves' file synced this often.
const SYNC_EVERY: Duration = Duration::from_secs(1);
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
/// A recording still being made: its recorded moves looked at again this often.
const GROWN_EVERY: Duration = Duration::from_secs(1);

thread_local! {
    /// Set while this thread plays moves back: those changes are not new moves.
    static REPLAYING: Cell<bool> = const { Cell::new(false) };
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
    before: Arc<Settings>,
    after: Arc<Settings>,
}

/// Where a ripple of an edit list (§M.37) puts a control's sample: its keys and the
/// sample, at the desk's rate.
pub(super) type Place = Box<dyn Fn(&[String], u64) -> u64 + Send>;

/// What the writer's thread is sent.
enum Msg {
    Change(Change),
    /// An edit list's ripple: `first` (the mix versions on its timeline moved), then the
    /// moves of the touch under way moved by `place`, on the thread (no save of the touch
    /// between the two); then told on `done`.
    Moved {
        first: Box<dyn FnOnce() + Send>,
        place: Place,
        done: SyncSender<()>,
    },
}

/// The moves being written: those of the recording being made, or those made by hand on
/// an offline desk (kept until they are merged into the recording's).
struct Writer {
    recording: String,
    dir: PathBuf,
    tx: SyncSender<Msg>,
    thread: JoinHandle<Vec<Move>>,
}

/// Writes the moves a writer keeps in memory somewhere as they grow.
type SaveKept = Box<dyn FnMut(&[Move]) -> Result<(), String> + Send>;

/// Leaves changed by hand while moves are recorded, each with its last change's sample.
type Touched = Vec<(Keys, u64)>;

/// A desk's moves.
#[derive(Default)]
pub(super) struct Moves {
    /// Changes go to the writer; from the recorder's place (`live`) or the soundcheck's.
    capturing: AtomicBool,
    live: AtomicBool,
    writer: Mutex<Option<Writer>>,
    /// Changes dropped (the writer behind), and moves written by the writer running.
    dropped: AtomicU64,
    written: Arc<AtomicU64>,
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
    touched: Arc<Mutex<Touched>>,
    /// The moves the playback has loaded.
    loaded: AtomicU64,
    /// The loaded recording's moves changed on disk: read again (and set whole).
    generation: AtomicU64,
    /// An export has the desk; the playback and an export's start take turns here.
    exporting: AtomicBool,
    turn: Mutex<()>,
    stop: AtomicBool,
    follower: Mutex<Option<JoinHandle<()>>>,
    /// A touch's end and an edit list's ripple (§M.37) take turns here: a touch is never
    /// written where its moves were before a ripple moved them.
    touch_turn: Mutex<()>,
}

/// Where the moves of changes made now go: the recording's sample now (`None`: none).
fn here(sh: &Shared) -> Option<u64> {
    if sh.moves.live.load(Ordering::Acquire) {
        return sh
            .recorder
            .lock_ok()
            .as_ref()
            .map(crate::record::Recorder::position);
    }
    let v = sh.soundcheck.lock_ok().as_ref()?.status();
    v["playing"]
        .as_bool()
        .filter(|p| *p)
        .and_then(|_| seconds_at(sh, &v))
}

/// The soundcheck's place, samples.
fn soundcheck_at(sh: &Shared) -> Option<u64> {
    let v = sh.soundcheck.lock_ok().as_ref()?.status();
    seconds_at(sh, &v)
}

fn seconds_at(sh: &Shared, status: &Value) -> Option<u64> {
    let s = status["position"].as_f64()?;
    Some((s.max(0.0) * f64::from(sh.rate)).round() as u64)
}

/// A change of the settings swapped in (by `change_settings`, `before` the settings it
/// replaced): to the writer, while moves are written and it isn't a move played back.
/// Never waits: a full queue drops it (counted).
pub(super) fn changed(sh: &Shared, before: &Arc<Settings>) {
    let m = &sh.moves;
    if !m.capturing.load(Ordering::Acquire) || REPLAYING.with(Cell::get) {
        return;
    }
    let Some(at) = here(sh) else {
        return;
    };
    let after = sh.desk.lock_ok().settings_arc();
    if Arc::ptr_eq(before, &after) {
        return;
    }
    let w = m.writer.lock_ok();
    let Some(w) = w.as_ref() else {
        return;
    };
    let c = Change {
        at,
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
    kept: Vec<Move>,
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
    fn put(&mut self, moves: Vec<Move>) {
        for m in moves {
            let r = match self.file.as_mut() {
                Some(f) => f.put(&m),
                None => {
                    self.kept.push(m);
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
    fn save(&mut self) {
        if self.kept.len() == self.saved {
            return;
        }
        if let Some(Err(e)) = self.save.as_mut().map(|f| f(&self.kept)) {
            self.failed(e);
        }
        self.saved = self.kept.len();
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
) -> Vec<Move> {
    let mut co = Coalescer::new(rate);
    let mut seen: Option<Arc<Settings>> = None;
    let (mut synced, mut saved) = (Instant::now(), Instant::now());
    loop {
        match rx.recv_timeout(IDLE) {
            Ok(Msg::Moved { first, place, done }) => {
                first();
                out.kept = mv::moved(std::mem::take(&mut out.kept), &place);
                co.moved(&place);
                for (k, at) in touched.lock_ok().iter_mut() {
                    *at = place(k.as_slice(), *at);
                }
                let _ = done.send(());
            }
            Ok(Msg::Change(c)) => {
                let before = if live {
                    seen.take().unwrap_or(c.before)
                } else {
                    c.before
                };
                if let Some(p) = mv::change(&before, &c.after) {
                    if !live {
                        touch(&mut touched.lock_ok(), &p, c.at);
                    }
                    out.put(co.push(c.at, &p));
                }
                if live {
                    seen = Some(c.after);
                }
            }
            Err(RecvTimeoutError::Timeout) => out.put(co.flush()),
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if synced.elapsed() >= SYNC_EVERY {
            out.sync();
            synced = Instant::now();
        }
        if saved.elapsed() >= VERSION_SAVE_EVERY {
            out.save();
            saved = Instant::now();
        }
    }
    out.put(co.flush());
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

/// Moves applied to the desk as any change is (gains ramp as for a hand's), not taken
/// for new moves; the plugins brought in line when they touch an insert.
fn replay(sh: &Shared, patches: &[Value]) -> Result<(), String> {
    if patches.is_empty() {
        return Ok(());
    }
    let inserts = patches
        .iter()
        .flat_map(mv::leaves)
        .any(|(k, _)| k.iter().any(|x| x == "inserts"));
    REPLAYING.with(|r| r.set(true));
    let done = change_settings(sh, false, |s| mv::apply_to(s, patches));
    REPLAYING.with(|r| r.set(false));
    done?;
    if inserts {
        sync_plugins(sh, false);
    }
    sh.version.bump();
    Ok(())
}

/// The desk set as the moves have it at sample `at`, on the leaves they set (the others
/// stay as they are), but those left to the hand.
fn set_whole(sh: &Shared, p: &Player, at: u64, ignore: &[Select]) -> Result<(), String> {
    let target = p.at(at);
    let now = sh.desk.lock_ok().settings_arc();
    let now = mv::value_of(&now)?;
    let keep = |k: &[String]| p.automated(k) && mv::replayable(k) && !mv::ignored(ignore, k);
    match mv::toward(&now, &target, keep) {
        Some(patch) => replay(sh, &[patch]),
        None => Ok(()),
    }
}

/// The moves after sample `after` up to `upto`, but those left to the hand (and those
/// `hold` says).
fn due(
    p: &Player,
    after: u64,
    upto: u64,
    ignore: &[Select],
    hold: impl Fn(&[String], u64) -> bool,
) -> Vec<Value> {
    p.due(after, upto)
        .iter()
        .filter_map(|m| {
            mv::filter(&m.set, |k| {
                mv::replayable(k) && !mv::ignored(ignore, k) && !hold(k, m.at)
            })
        })
        .collect()
}

/// The recording in `dir`'s moves for playback: `None` when it has none. Its base: its
/// `desk.json`, else the desk's settings as it was loaded (else now). Read through the
/// edit list `list` (§M.37) on what is recorded, when given; else as recorded.
fn load_player(
    sh: &Shared,
    dir: &Path,
    list: Option<(&EditList, &Lengths)>,
) -> Result<Option<Player>, String> {
    let recorded = Log::load(dir, sh.rate).map_err(|e| format!("{}: {e}", mv::FILE))?;
    let open = sh.moves.version.lock_ok().clone();
    let version = match open {
        Some((n, _)) => match version_found(sh, dir, &n) {
            Some(s) => Version::load(&store_dir(sh, dir, s), &n, sh.rate)
                .map_err(|e| format!("mix version {n}: {e}"))?,
            None => None,
        },
        None => None,
    };
    if recorded.is_none() && version.is_none() {
        return Ok(None);
    }
    let mut log = recorded.unwrap_or_else(|| Log::new(sh.rate));
    if log.rate != sh.rate && log.rate > 0 {
        let (from, to) = (u128::from(log.rate), u128::from(sh.rate));
        for m in &mut log.moves {
            m.at = u64::try_from(u128::from(m.at) * to / from).unwrap_or(u64::MAX);
        }
        log.rate = sh.rate;
    }
    let file = log.base_file().to_owned();
    let base = match idn_common::fsutil::read_capped(&dir.join(&file), BASE_MAX) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{file}: {e}"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let kept = sh.moves.fallback.lock_ok().clone();
            match kept.filter(|(d, _)| d == dir) {
                Some((_, v)) => v,
                None => {
                    let now = sh.desk.lock_ok().settings_arc();
                    mv::value_of(&now)?
                }
            }
        }
        Err(e) => return Err(format!("{file}: {e}")),
    };
    // Through an edit list (§M.37) the moves are placed on its timeline: the recorded
    // ones through its lanes; a version made with that list open is on the timeline
    // already, any other is read through the lanes as the recorded moves are.
    let warp = crate::record::edit::warp::warp;
    let log = match (version.map(|v| v.at_rate(sh.rate)), list) {
        (Some(v), Some((l, g))) if v.edit.as_deref() == Some(l.edit.as_str()) => {
            v.over(&base, &warp(&base, &log, l, g))
        }
        (Some(v), Some((l, g))) => warp(&base, &v.over(&base, &log), l, g),
        (Some(v), None) => v.over(&base, &log),
        (None, Some((l, g))) => warp(&base, &log, l, g),
        (None, None) => log,
    };
    Ok(Some(Player::new(base, &log)))
}

/// The recording in `dir`'s moves for the playback: through the edit list open on it.
fn load_playing(sh: &Shared, dir: &Path) -> Result<Option<Player>, String> {
    let list = super::edit::open_on_dir(sh, dir);
    load_player(sh, dir, list.as_ref().map(|(l, g)| (l, g)))
}

/// The moves played back are read again (an edit list changed where they fall).
pub(super) fn placed_again(sh: &Shared) {
    sh.moves.generation.fetch_add(1, Ordering::AcqRel);
}

/// The size of the recorded moves' file in `dir` (0: none).
fn recorded_size(dir: &Path) -> u64 {
    std::fs::metadata(dir.join(mv::FILE)).map_or(0, |m| m.len())
}

/// `moves_failed` for `recording`.
fn failed(events: &idn_web::problems::Events, recording: &str, e: &str) {
    events.emit(
        "moves_failed",
        "warning",
        &format!("Mix moves of {recording}: {e}"),
        json!({"recording": recording, "error": e}),
    );
}

/// The folder's name, as the recordings list it.
fn name_of(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The desk's state folder (without one, the desk program's folder), whose `versions`
/// keeps its local mix versions.
fn state_of(sh: &Shared) -> PathBuf {
    sh.cfg
        .state_dir
        .clone()
        .unwrap_or_else(|| idn_common::paths::program_dir("mixer"))
}

/// Where this machine's local mix versions are kept, a folder a recording: the one the
/// desk was given (one for every desk of the machine, so a live desk and an offline
/// desk see the same), else `versions` in its state folder.
fn versions_root(sh: &Shared) -> PathBuf {
    sh.cfg
        .versions
        .clone()
        .unwrap_or_else(|| state_of(sh).join(mv::LOCAL_FOLDER))
}

/// The folder that keeps `store`'s mix versions of the recording in `dir`: the
/// recording's own, or the desk's local one for it ([`mv::local_dir`]).
fn store_dir(sh: &Shared, dir: &Path, store: Store) -> PathBuf {
    match store {
        Store::Library => dir.to_owned(),
        Store::Local => mv::local_dir(&versions_root(sh), &name_of(dir)),
    }
}

/// Where the mix version `name` of the recording in `dir` is kept: the desk's local place
/// first, then the recording's folder; `None`: in neither.
fn version_found(sh: &Shared, dir: &Path, name: &str) -> Option<Store> {
    let file = mv::version_file(name)?;
    [Store::Local, Store::Library]
        .into_iter()
        .find(|s| store_dir(sh, dir, *s).join(&file).is_file())
}

/// Where a write of the mix version `name` of the recording in `dir` goes: where it is;
/// not written yet, where it was opened to be when it is the one open on that recording,
/// else the desk's local place. Taken under [`EDITS`] (a version moved meanwhile is
/// written in its new place).
fn version_target(sh: &Shared, dir: &Path, name: &str) -> Store {
    if let Some(s) = version_found(sh, dir, name) {
        return s;
    }
    let open = sh.moves.version.lock_ok().clone();
    let loaded = sh
        .moves
        .source
        .lock_ok()
        .as_ref()
        .is_some_and(|(_, d)| d == dir);
    match open {
        Some((n, s)) if loaded && n == name => s,
        _ => Store::Local,
    }
}

/// How a store is said in an answer.
pub(super) fn stored(store: Store) -> &'static str {
    match store {
        Store::Local => "locally (on this machine only)",
        Store::Library => "with the recording (library)",
    }
}

/// The playback's place.
#[derive(Default)]
struct Follow {
    /// The recording loaded, its moves' generation and its moves.
    loaded: Option<(PathBuf, u64, Option<Player>)>,
    /// The sample the desk was last brought to (`None`: set it whole next).
    last: Option<u64>,
    /// A failure said since the load.
    said: bool,
    /// The recorded moves' file: when it was last looked at, and its size then.
    grown: Option<(Instant, u64)>,
}

/// The playback's thread: follows the soundcheck's place until the desk goes.
fn follow(weak: &Weak<Shared>) {
    let mut f = Follow::default();
    loop {
        {
            let Some(sh) = weak.upgrade() else {
                return;
            };
            if sh.moves.stop.load(Ordering::Acquire) || sh.stop.load(Ordering::Relaxed) {
                return;
            }
            follow_once(&sh, &mut f);
        }
        std::thread::sleep(FOLLOW_EVERY);
    }
}

/// One look at the soundcheck: the moves come due since the last applied; after a
/// locate, a loop's turn or a jump, the desk set whole as they have it there.
fn follow_once(sh: &Shared, f: &mut Follow) {
    let m = &sh.moves;
    let Some((name, dir)) = m.source.lock_ok().clone() else {
        f.loaded = None;
        m.loaded.store(0, Ordering::Relaxed);
        return;
    };
    let generation = m.generation.load(Ordering::Acquire);
    if f.loaded
        .as_ref()
        .is_none_or(|(d, g, _)| *d != dir || *g != generation)
    {
        f.said = false;
        let player = load_playing(sh, &dir).unwrap_or_else(|e| {
            failed(&sh.events, &name, &e);
            f.said = true;
            None
        });
        m.loaded.store(
            player.as_ref().map_or(0, |p| p.len() as u64),
            Ordering::Relaxed,
        );
        f.grown = Some((Instant::now(), recorded_size(&dir)));
        f.loaded = Some((dir, generation, player));
        f.last = None;
        sh.version.bump();
    } else if f.grown.is_none_or(|(t, _)| t.elapsed() >= GROWN_EVERY) {
        // A recording still being made: its recorded moves read again as they grow. The
        // place stays (the new moves are ahead of it), so nothing is set whole.
        let size = recorded_size(&dir);
        let was = f.grown.map_or(size, |(_, s)| s);
        f.grown = Some((Instant::now(), size));
        if size != was
            && crate::record::being_made(&dir)
            && let Ok(player) = load_playing(sh, &dir)
            && let Some(l) = f.loaded.as_mut()
        {
            m.loaded.store(
                player.as_ref().map_or(0, |p| p.len() as u64),
                Ordering::Relaxed,
            );
            l.2 = player;
            sh.version.bump();
        }
    }
    let _turn = m.turn.lock_ok();
    if !m.play.load(Ordering::Acquire) || m.exporting.load(Ordering::Acquire) {
        f.last = None;
        return;
    }
    let Some(p) = f
        .loaded
        .as_ref()
        .and_then(|l| l.2.as_ref())
        .filter(|p| !p.is_empty())
    else {
        return;
    };
    let Some(pos) = soundcheck_at(sh) else {
        return;
    };
    let ignore = m.ignore.lock_ok().clone();
    let jump = JUMP_S * u64::from(sh.rate);
    let done = match f.last {
        Some(l) if pos == l => return,
        Some(l) if pos > l && pos - l <= jump => {
            let touched = m.touched.lock_ok().clone();
            let patches = due(p, l, pos, &ignore, |k, at| held(&touched, k, at, sh.rate));
            replay(sh, &patches)
        }
        _ => set_whole(sh, p, pos, &ignore),
    };
    f.last = Some(pos);
    if let Err(e) = done
        && !f.said
    {
        f.said = true;
        failed(&sh.events, &name, &e);
    }
}

/// An offline desk's moves played back: its thread started.
pub(super) fn start(sh: &Arc<Shared>) {
    if !sh.cfg.offline {
        return;
    }
    let weak = Arc::downgrade(sh);
    match std::thread::Builder::new()
        .name("idn-mixer-moves".into())
        .spawn(move || follow(&weak))
    {
        Ok(t) => *sh.moves.follower.lock_ok() = Some(t),
        Err(e) => idn_open_protocol::log::log(&format!("mixer: mix moves: no playback ({e})")),
    }
}

/// An export's moves (§M.35): the desk set as they have it at the pass's start, then
/// their moves before each block; the desk's settings given back when it is dropped.
pub(super) struct ExportMoves<'a> {
    sh: &'a Shared,
    player: Player,
    ignore: Vec<Select>,
    last: u64,
    saved: Arc<Settings>,
    recording: String,
    said: bool,
}

impl<'a> ExportMoves<'a> {
    /// For a pass over the recording in `dir` from sample `from`, through the edit list
    /// the export is made through (`list`, on what is recorded; `None`: as recorded),
    /// whichever is open: `None` when the moves are not played (or it has none).
    pub(super) fn start(
        sh: &'a Shared,
        dir: &Path,
        from: u64,
        list: Option<(&EditList, &Lengths)>,
    ) -> Option<ExportMoves<'a>> {
        let m = &sh.moves;
        if !sh.cfg.offline || !m.play.load(Ordering::Acquire) {
            return None;
        }
        let recording = name_of(dir);
        let player = match load_player(sh, dir, list) {
            Ok(Some(p)) if !p.is_empty() => p,
            Ok(_) => return None,
            Err(e) => {
                failed(&sh.events, &recording, &e);
                return None;
            }
        };
        {
            let _turn = m.turn.lock_ok();
            m.exporting.store(true, Ordering::Release);
        }
        let mut x = ExportMoves {
            sh,
            player,
            ignore: m.ignore.lock_ok().clone(),
            last: from,
            saved: sh.desk.lock_ok().settings_arc(),
            recording,
            said: false,
        };
        let r = set_whole(sh, &x.player, from, &x.ignore);
        x.check(r);
        Some(x)
    }

    /// The moves due by sample `pos` (a block's start) applied.
    pub(super) fn before_block(&mut self, pos: u64) {
        if pos <= self.last {
            return;
        }
        let patches = due(&self.player, self.last, pos, &self.ignore, |_, _| false);
        self.last = pos;
        let r = replay(self.sh, &patches);
        self.check(r);
    }

    fn check(&mut self, r: Result<(), String>) {
        if let Err(e) = r
            && !self.said
        {
            self.said = true;
            failed(&self.sh.events, &self.recording, &e);
        }
    }
}

impl Drop for ExportMoves<'_> {
    fn drop(&mut self) {
        let saved = self.saved.clone();
        REPLAYING.with(|r| r.set(true));
        let _ = change_settings(self.sh, false, |s| {
            *s = (*saved).clone();
            Ok(())
        });
        REPLAYING.with(|r| r.set(false));
        sync_plugins(self.sh, false);
        self.sh.version.bump();
        self.sh.moves.exporting.store(false, Ordering::Release);
    }
}

/// Every change of any recording's moves file takes its turn on this.
static EDITS: Mutex<()> = Mutex::new(());

/// The mix version `name` kept in folder `dir` (at `rate` when its file doesn't say; a
/// new one when it has none) changed by `f` and written whole. Its lines now. The caller
/// holds [`EDITS`].
fn version_edit(
    dir: &Path,
    name: &str,
    rate: u32,
    edit: Option<String>,
    f: impl FnOnce(&mut Version) -> Result<(), String>,
) -> Result<usize, String> {
    let mut v = Version::load(dir, name, rate)
        .map_err(|e| format!("mix version {name}: {e}"))?
        .unwrap_or_else(|| Version::new(name, rate));
    // (A version with nothing in it yet is on the timeline of the list open now.)
    if v.lines.is_empty() {
        v.edit = edit;
    }
    f(&mut v)?;
    v.save(dir)
        .map_err(|e| format!("the mix version couldn't be saved: {e}"))?;
    Ok(v.lines.len())
}

/// The mix versions of the recording in `dir` on the timeline of its edit list `edit`
/// (made with that list open, §M.37), in both places they are kept, changed by `f`
/// (whether it changed one) and written whole, in turn with every other writer of them
/// ([`EDITS`]); `rate`: the recording's, for a version whose file doesn't say. The
/// playback reads them again when one changed. A failure is `moves_failed`. How many
/// were changed.
pub(super) fn versions_on_list(
    sh: &Shared,
    dir: &Path,
    edit: &str,
    rate: u32,
    mut f: impl FnMut(&mut Version) -> bool,
) -> usize {
    let _turn = EDITS.lock_ok();
    let mut any = 0;
    for store in [Store::Local, Store::Library] {
        let at = store_dir(sh, dir, store);
        for name in mv::versions(&at) {
            let done = match Version::load(&at, &name, rate) {
                Ok(Some(mut v)) if v.edit.as_deref() == Some(edit) => {
                    if f(&mut v) {
                        v.save(&at)
                            .map(|()| true)
                            .map_err(|e| format!("mix version {name} couldn't be saved: {e}"))
                    } else {
                        Ok(false)
                    }
                }
                Ok(_) => Ok(false),
                Err(e) => Err(format!("mix version {name}: {e}")),
            };
            match done {
                Ok(changed) => any += usize::from(changed),
                Err(e) => failed(&sh.events, &name_of(dir), &e),
            }
        }
    }
    if any > 0 {
        placed_again(sh);
    }
    any
}

/// The turn a touch's end takes ([`Moves::touch_turn`]), held while an edit list's
/// ripple moves what lies on its timeline.
pub(super) fn touch_turn(sh: &Shared) -> std::sync::MutexGuard<'_, ()> {
    sh.moves.touch_turn.lock_ok()
}

/// `first` (the mix versions on an edit list's timeline moved by its ripple, §M.37), and
/// a touch under way on the recording in `dir` moved with them by `place`: run by the
/// touch's writer between two changes (no save of the touch comes between the two), and
/// waited for. With none under way, `first` alone. The caller holds [`touch_turn`].
pub(super) fn touch_moved(sh: &Shared, dir: &Path, first: Box<dyn FnOnce() + Send>, place: Place) {
    let m = &sh.moves;
    let tx = m
        .writer
        .lock_ok()
        .as_ref()
        .filter(|w| w.dir.as_path() == dir && !m.live.load(Ordering::Acquire))
        .map(|w| w.tx.clone());
    let Some(tx) = tx else {
        return first();
    };
    let (done, told) = sync_channel(1);
    match tx.send(Msg::Moved { first, place, done }) {
        Ok(()) => {
            let _ = told.recv();
        }
        // (Its writer gone meanwhile: no touch to move.)
        Err(SendError(Msg::Moved { first, .. })) => first(),
        Err(_) => {}
    }
}

impl Console {
    /// The folder of this desk's local mix versions of the recording whose folder is
    /// named `recording` (§M.36).
    pub(super) fn local_versions(&self, recording: &str) -> PathBuf {
        mv::local_dir(&versions_root(&self.shared), recording)
    }

    /// Refused but on an offline desk.
    fn offline_only(&self) -> Result<(), String> {
        if self.shared.cfg.offline {
            Ok(())
        } else {
            Err("an offline desk's command (start one on the recording)".into())
        }
    }

    /// Whether the recording in `dir` is being made: by this desk, or (its growing mark)
    /// by another.
    fn moves_recorded_now(&self, dir: &Path) -> bool {
        self.shared
            .recorder
            .lock_ok()
            .as_ref()
            .is_some_and(|r| r.dir.as_path() == dir)
            || crate::record::being_made(dir)
    }

    /// The writer started for the recording in `dir`: into its file (`file`), or kept in
    /// memory.
    fn moves_writer_start(&self, dir: PathBuf, file: Option<mv::Appender>) {
        self.moves_writer_start_saving(dir, file, None);
    }

    /// As [`Self::moves_writer_start`], what is kept in memory also written by `save`
    /// every [`VERSION_SAVE_EVERY`].
    fn moves_writer_start_saving(
        &self,
        dir: PathBuf,
        file: Option<mv::Appender>,
        save: Option<SaveKept>,
    ) {
        let sh = &self.shared;
        let m = &sh.moves;
        let mut slot = m.writer.lock_ok();
        if slot.is_some() {
            return;
        }
        let recording = name_of(&dir);
        let live = file.is_some();
        let (tx, rx) = sync_channel(QUEUE);
        m.written.store(0, Ordering::Relaxed);
        m.dropped.store(0, Ordering::Relaxed);
        m.touched.lock_ok().clear();
        let (events, name) = (sh.events.clone(), recording.clone());
        let out = Out {
            file,
            kept: Vec::new(),
            count: m.written.clone(),
            say: Box::new(move |e| failed(&events, &name, &e)),
            said: false,
            save,
            saved: 0,
        };
        let (rate, touched) = (sh.rate, m.touched.clone());
        let spawned = std::thread::Builder::new()
            .name("idn-mixer-moves-writer".into())
            .spawn(move || writing(rx, rate, live, &touched, out));
        match spawned {
            Ok(thread) => {
                *slot = Some(Writer {
                    recording,
                    dir,
                    tx,
                    thread,
                });
                m.live.store(live, Ordering::Release);
                m.capturing.store(true, Ordering::Release);
            }
            Err(e) => failed(&sh.events, &recording, &e.to_string()),
        }
    }

    /// The writer ended, what it had written to the disk: its recording, folder, and the
    /// moves it kept in memory.
    fn moves_writer_end(&self) -> Option<(String, PathBuf, Vec<Move>)> {
        let m = &self.shared.moves;
        m.capturing.store(false, Ordering::Release);
        let w = m.writer.lock_ok().take()?;
        m.live.store(false, Ordering::Release);
        let Writer {
            recording,
            dir,
            tx,
            thread,
        } = w;
        drop(tx);
        let kept = thread.join().unwrap_or_default();
        Some((recording, dir, kept))
    }

    /// The recording being made started (`true`) or stopped: its moves written with it.
    pub(super) fn moves_recording(&self, on: bool) {
        let sh = &self.shared;
        if !on {
            if sh.moves.live.load(Ordering::Acquire) {
                self.moves_writer_end();
            }
            return;
        }
        let Some(dir) = sh.recorder.lock_ok().as_ref().map(|r| r.dir.clone()) else {
            return;
        };
        let file = mv::Appender::new(&dir, sh.rate);
        self.moves_writer_start(dir, Some(file));
    }

    /// The soundcheck loaded `name` (`None`: none): on an offline desk, the moves played
    /// back are its (on), and those made by hand on the one before are written into it.
    pub(super) fn moves_source(&self, name: Option<&str>) {
        let m = &self.shared.moves;
        if !self.shared.cfg.offline {
            return;
        }
        let _ = self.moves_record_end();
        let src = name.and_then(|n| self.recording_dir(n).ok().map(|d| (n.to_owned(), d)));
        let now = self.shared.desk.lock_ok().settings_arc();
        *m.fallback.lock_ok() = src
            .as_ref()
            .and_then(|(_, d)| Some((d.clone(), mv::value_of(&now).ok()?)));
        // The version open, where the recording loaded keeps it (one it doesn't have is
        // made locally, unless it is the same recording loaded again). A recording still
        // being made: never its recorded moves written, a version (`follow` when none is
        // open).
        if let Some((_, d)) = &src {
            let again = m.source.lock_ok().as_ref().is_some_and(|(_, b)| b == d);
            let open = m.version.lock_ok().clone();
            let name = open
                .as_ref()
                .map(|(n, _)| n.clone())
                .or_else(|| crate::record::being_made(d).then(|| mv::DEFAULT_VERSION.to_owned()));
            if let Some(n) = name {
                let kept = open.filter(|_| again).map_or(Store::Local, |(_, s)| s);
                let store = version_found(&self.shared, d, &n).unwrap_or(kept);
                *m.version.lock_ok() = Some((n, store));
            }
        }
        *m.source.lock_ok() = src;
        m.play.store(true, Ordering::Release);
        m.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
    }

    /// The desk stops: the playback ended, the moves being written finished.
    pub(super) fn moves_stop(&self) {
        let m = &self.shared.moves;
        m.stop.store(true, Ordering::Release);
        let t = m.follower.lock_ok().take();
        if let Some(t) = t {
            let _ = t.join();
        }
        if m.live.load(Ordering::Acquire) {
            self.moves_writer_end();
        } else {
            let _ = self.moves_record_end();
        }
    }

    /// The moves made by hand written into their recording's: for each control touched,
    /// its moves from the first change to the last replaced.
    fn moves_record_end(&self) -> Result<(), String> {
        if self.shared.moves.live.load(Ordering::Acquire) {
            return Ok(());
        }
        let _turn = touch_turn(&self.shared);
        // (Where the hand lets go: a control set and held keeps its value to here.)
        let until = soundcheck_at(&self.shared).unwrap_or(0);
        let Some((recording, dir, kept)) = self.moves_writer_end() else {
            return Ok(());
        };
        self.shared.moves.touched.lock_ok().clear();
        if kept.is_empty() {
            return Ok(());
        }
        let version = self.shared.moves.version.lock_ok().clone();
        match version {
            Some((n, _)) => self.version_change(&dir, &n, |v| {
                v.merge(&kept, until);
                Ok(())
            }),
            None if crate::record::being_made(&dir) => {
                Err("the recording is being made: open a mix version (mix_open)".into())
            }
            None => self.moves_change(&dir, |log| {
                log.merge(&kept);
                Ok(())
            }),
        }
        .map(|_| ())
        .inspect_err(|e| failed(&self.shared.events, &recording, e))
    }

    /// The recording in `dir`'s rate (the desk's when it doesn't say).
    fn moves_rate(&self, dir: &Path) -> u32 {
        crate::record::Session::open(dir)
            .map(|s| s.rate)
            .unwrap_or(self.shared.rate)
    }

    /// Changes the mix version `name` of the recording in `dir` by `f`, where it is kept
    /// (made when it isn't there: [`version_target`]): read, changed and written whole,
    /// the one before kept as `.bak`; the playback reads the moves again. The lines it
    /// has now.
    fn version_change(
        &self,
        dir: &Path,
        name: &str,
        f: impl FnOnce(&mut Version) -> Result<(), String>,
    ) -> Result<usize, String> {
        let rate = self.moves_rate(dir);
        let _turn = EDITS.lock_ok();
        let at = store_dir(&self.shared, dir, version_target(&self.shared, dir, name));
        let edit = super::edit::open_on_dir(&self.shared, dir).map(|(l, _)| l.edit);
        let n = version_edit(&at, name, rate, edit, f)?;
        self.shared.moves.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
        Ok(n)
    }

    /// Changes the moves of the recording in `dir` by `f`: the file read, changed and
    /// written whole (the one before kept as `moves.jsonl.bak`); the playback reads them
    /// again. The moves it has now.
    fn moves_change(
        &self,
        dir: &Path,
        f: impl FnOnce(&mut Log) -> Result<(), String>,
    ) -> Result<usize, String> {
        let _turn = EDITS.lock_ok();
        let rate = crate::record::Session::open(dir)
            .map(|s| s.rate)
            .unwrap_or(self.shared.rate);
        let mut log = Log::load(dir, rate)
            .map_err(|e| format!("{}: {e}", mv::FILE))?
            .unwrap_or_else(|| Log::new(rate));
        f(&mut log)?;
        log.save(dir)
            .map_err(|e| format!("the moves couldn't be saved: {e}"))?;
        self.shared.moves.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
        Ok(log.moves.len())
    }

    /// Recording `recording`'s mix moves (§M.35) from `from` to `to` seconds (both in;
    /// default the whole), of `sel` only: `{"rate", "base", "moves": [{"at", "at_s",
    /// "set"}], "truncated"}` (at most 5000).
    pub fn moves(
        &self,
        recording: &str,
        from: Option<f64>,
        to: Option<f64>,
        sel: &Select,
        version: Option<&str>,
    ) -> Result<Value, String> {
        let dir = self.recording_dir(recording)?;
        let rate = self.moves_rate(&dir);
        if let Some(n) = version {
            let found = version_found(&self.shared, &dir, n);
            let v = match found {
                Some(s) => Version::load(&store_dir(&self.shared, &dir, s), n, rate)
                    .map_err(|e| format!("version: {e}"))?,
                None => None,
            }
            .ok_or_else(|| format!("version: the recording has no mix version {n}"))?;
            let at = Log::new(v.rate);
            let span = |s: Option<f64>, or: u64| s.map_or(Ok(or), |s| at.samples(s));
            let (a, b) = (
                span(from, 0).map_err(|e| format!("from: {e}"))?,
                span(to, u64::MAX).map_err(|e| format!("to: {e}"))?,
            );
            let (mut lines, truncated) = v.select(a, b, sel, mv::ANSWER_MAX);
            for l in &mut lines {
                l["at_s"] = json!(at.secs(l["at"].as_u64().unwrap_or(0)));
            }
            return Ok(json!({"rate": v.rate, "base": mv::FILE, "version": v.name,
                "store": found.map(Store::name), "moves": lines, "truncated": truncated}));
        }
        let log = Log::load(&dir, rate)
            .map_err(|e| format!("{}: {e}", mv::FILE))?
            .unwrap_or_else(|| Log::new(rate));
        let span = |s: Option<f64>, or: u64| s.map_or(Ok(or), |s| log.samples(s));
        let (a, b) = (
            span(from, 0).map_err(|e| format!("from: {e}"))?,
            span(to, u64::MAX).map_err(|e| format!("to: {e}"))?,
        );
        let (moves, truncated) = log.select(a, b, sel, mv::ANSWER_MAX);
        let moves: Vec<Value> = moves
            .into_iter()
            .map(|m| json!({"at": m.at, "at_s": log.secs(m.at), "set": m.set}))
            .collect();
        Ok(json!({"rate": log.rate, "base": log.base, "moves": moves, "truncated": truncated}))
    }

    /// Adds `changes` to recording `recording`'s moves, after taking out those `replace`
    /// names; refused while it is being recorded. The moves it has now.
    pub fn moves_set(
        &self,
        recording: &str,
        changes: &[MoveChange],
        replace: Option<&MovesSpan>,
        version: Option<&str>,
    ) -> Result<usize, String> {
        let dir = self.recording_dir(recording)?;
        self.not_moving(&dir)?;
        if let Some(n) = version
            && !mv::version_name_ok(n)
        {
            return Err("version: 1 to 40 letters, digits, - or _".into());
        }
        if version.is_none() && self.moves_recorded_now(&dir) {
            return Err(
                "the recording is being made: its moves are written as it records (a mix \
                 version can be written: version)"
                    .into(),
            );
        }
        if changes.len() > mv::ANSWER_MAX {
            return Err(format!("changes: at most {} at once", mv::ANSWER_MAX));
        }
        // (Each a patch the desk's settings take; a version's may release instead.)
        let mut check = serde_json::to_value(Settings::new(64)).map_err(|e| e.to_string())?;
        for c in changes {
            if c.set.is_null() && !c.release.is_empty() && version.is_some() {
                continue;
            }
            if !c.release.is_empty() && version.is_none() {
                return Err("release: a mix version's (give version)".into());
            }
            let ok = c.set.as_object().is_some_and(|o| !o.is_empty())
                && !mv::NOT_MIX.iter().any(|k| c.set.get(*k).is_some());
            if !ok {
                return Err("set: a merge patch of the desk's mix settings".into());
            }
            mv::apply(&mut check, &c.set);
        }
        serde_json::from_value::<Settings>(check)
            .map_err(|e| format!("set: not the desk's settings ({e})"))?;
        let place = |c: &MoveChange, at: &Log| match (c.at, c.at_s) {
            (Some(at), _) => Ok(at),
            (None, Some(s)) => at.samples(s).map_err(|e| format!("at_s: {e}")),
            (None, None) => Err("at or at_s: the move's place".to_owned()),
        };
        let span = |r: &MovesSpan, at: &Log| -> Result<(u64, u64, Select), String> {
            Ok((
                at.samples(r.from).map_err(|e| format!("from: {e}"))?,
                at.samples(r.to).map_err(|e| format!("to: {e}"))?,
                Select {
                    channel: r.channel,
                    control: r.control.clone(),
                },
            ))
        };
        if let Some(n) = version {
            return self.version_change(&dir, n, |v| {
                let at = Log::new(v.rate);
                let mut add = Vec::with_capacity(changes.len());
                for c in changes {
                    let t = place(c, &at)?;
                    if !c.set.is_null() {
                        add.push(VersionLine::Set {
                            at: t,
                            set: c.set.clone(),
                        });
                    }
                    let paths: Vec<Keys> = c
                        .release
                        .iter()
                        .map(|p| {
                            p.split('.')
                                .filter(|k| !k.is_empty())
                                .map(str::to_owned)
                                .collect::<Keys>()
                        })
                        .filter(|k| !k.is_empty())
                        .collect();
                    if !paths.is_empty() {
                        add.push(VersionLine::Release { at: t, paths });
                    }
                }
                if let Some(r) = replace {
                    let (a, b, sel) = span(r, &at)?;
                    v.remove(a, b, |k| sel.matches(k));
                }
                v.add(add);
                Ok(())
            });
        }
        self.moves_change(&dir, |log| {
            let mut add = Vec::with_capacity(changes.len());
            for c in changes {
                add.push(Move {
                    at: place(c, log)?,
                    set: c.set.clone(),
                });
            }
            if let Some(r) = replace {
                let (a, b, sel) = span(r, log)?;
                log.remove(a, b, |k| sel.matches(k));
            }
            log.add(add);
            Ok(())
        })
    }

    /// The mix version an offline desk plays over the loaded recording's moves and
    /// writes its touch into (§M.36): `name`, or `None` for the recorded moves themselves
    /// (refused while the recording is being made). A version the loaded recording has is
    /// opened where it is kept (a `store` that isn't that is refused: [`Self::mix_store`]
    /// moves it); one it hasn't is made at the first write, in `store` (default
    /// [`Store::Local`]: on this machine only). A recording loaded later that hasn't the
    /// version makes it locally.
    pub fn mix_open(&self, name: Option<&str>, store: Option<Store>) -> Result<(), String> {
        self.offline_only()?;
        if let Some(n) = name
            && !mv::version_name_ok(n)
        {
            return Err("name: 1 to 40 letters, digits, - or _".into());
        }
        let m = &self.shared.moves;
        let loaded = m.source.lock_ok().clone();
        let open = match name {
            None if store.is_some() => return Err("store: a version's (give name)".into()),
            None if loaded
                .as_ref()
                .is_some_and(|(_, d)| crate::record::being_made(d)) =>
            {
                return Err("the recording is being made: a following desk mixes a version".into());
            }
            None => None,
            Some(n) => {
                let found = loaded
                    .as_ref()
                    .and_then(|(_, d)| version_found(&self.shared, d, n));
                match (found, store) {
                    (Some(f), Some(s)) if f != s => {
                        return Err(format!(
                            "the mix version {n} is stored {} (mix_store moves it)",
                            stored(f)
                        ));
                    }
                    (Some(f), _) => Some((n.to_owned(), f)),
                    (None, s) => Some((n.to_owned(), s.unwrap_or(Store::Local))),
                }
            }
        };
        // (A touch under way is written where it was started.)
        self.moves_record_end()?;
        *m.version.lock_ok() = open;
        m.generation.fetch_add(1, Ordering::AcqRel);
        self.bump();
        Ok(())
    }

    /// The mix version open (`None`: the recorded moves).
    pub fn mix_version(&self) -> Option<String> {
        self.shared.moves.version.lock_ok().clone().map(|(n, _)| n)
    }

    /// Where the mix version open is kept (or, not written yet, where its first write
    /// goes); `None` with none open.
    pub fn mix_version_store(&self) -> Option<Store> {
        self.shared
            .moves
            .version
            .lock_ok()
            .as_ref()
            .map(|(_, s)| *s)
    }

    /// Recording `recording`'s mix version `name` deleted, wherever it is kept (its
    /// `.bak` too). Refused for the one open on the recording loaded.
    pub fn mix_delete(&self, recording: &str, name: &str) -> Result<(), String> {
        let dir = self.recording_dir(recording)?;
        self.not_moving(&dir)?;
        let file = mv::version_file(name).ok_or("name: 1 to 40 letters, digits, - or _")?;
        if self.version_open_on(&dir, name) {
            return Err("the mix version is open: open another first (mix_open)".into());
        }
        let _turn = EDITS.lock_ok();
        let store = version_found(&self.shared, &dir, name)
            .ok_or_else(|| format!("name: the recording has no mix version {name}"))?;
        let at = store_dir(&self.shared, &dir, store);
        std::fs::remove_file(at.join(&file))
            .map_err(|e| format!("the mix version couldn't be deleted: {e}"))?;
        let _ = std::fs::remove_file(at.join(format!("{file}.bak")));
        if store == Store::Local {
            // (The recording's local folder too, when that was its last.)
            let _ = std::fs::remove_dir(&at);
        }
        self.bump();
        Ok(())
    }

    /// Whether the mix version `name` is the one open, on the recording in `dir` loaded.
    fn version_open_on(&self, dir: &Path, name: &str) -> bool {
        let m = &self.shared.moves;
        let open = m.version.lock_ok().as_ref().is_some_and(|(n, _)| n == name);
        open && m.source.lock_ok().as_ref().is_some_and(|(_, d)| d == dir)
    }

    /// Recording `recording`'s (`None`: the loaded one's) mix version `name` moved to
    /// `to` (§M.36): written whole there, then removed where it was (never lost on an
    /// error). Refused when `to` has a version of that name already (another machine's,
    /// stored in the library) unless `replace`; the one replaced is kept there as `.bak`.
    /// The version open goes on from its new place (a touch under way is written there
    /// from then on), also one not written yet. Event `mix_stored {recording, name,
    /// store}`. Already there: nothing to do.
    pub fn mix_store(
        &self,
        recording: Option<&str>,
        name: &str,
        to: Store,
        replace: bool,
    ) -> Result<(), String> {
        let sh = &self.shared;
        let dir = match recording {
            Some(r) => self.recording_dir(r)?,
            None => sh
                .moves
                .source
                .lock_ok()
                .as_ref()
                .map(|(_, d)| d.clone())
                .ok_or("recording: no recording is loaded")?,
        };
        self.not_moving(&dir)?;
        if !mv::version_name_ok(name) {
            return Err("name: 1 to 40 letters, digits, - or _".into());
        }
        // (Under the lock a touch's writes take: none half way through the move.)
        let turn = EDITS.lock_ok();
        let open = self.version_open_on(&dir, name);
        // (The one in the other place is the one moved, also when both places have the
        // name: then over the one there, which is refused without `replace`.)
        let from = match to {
            Store::Local => Store::Library,
            Store::Library => Store::Local,
        };
        let has = |s: Store| {
            mv::version_file(name).is_some_and(|f| store_dir(sh, &dir, s).join(f).is_file())
        };
        match (has(from), has(to)) {
            (false, true) => return Ok(()),
            (true, _) => {
                let (a, b) = (store_dir(sh, &dir, from), store_dir(sh, &dir, to));
                mv::move_version(name, &a, &b, replace).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        format!(
                            "there is a mix version {name} stored {} already: replace: true \
                             stores this one over it",
                            stored(to)
                        )
                    } else {
                        format!("the mix version couldn't be moved: {e}")
                    }
                })?;
                if from == Store::Local {
                    // (The recording's local folder too, when that was its last.)
                    let _ = std::fs::remove_dir(&a);
                }
            }
            // (Open and not written yet: its first write goes there.)
            (false, false) if open => {}
            (false, false) => {
                return Err(format!("name: the recording has no mix version {name}"));
            }
        }
        if open && let Some(v) = sh.moves.version.lock_ok().as_mut() {
            v.1 = to;
        }
        drop(turn);
        let recording = name_of(&dir);
        sh.events.emit(
            "mix_stored",
            "info",
            &format!("Mix version {name} of {recording} stored {}", stored(to)),
            json!({"recording": recording, "name": name, "store": to.name()}),
        );
        self.bump();
        Ok(())
    }

    /// An offline desk's playback of the loaded recording's moves on or off (on when a
    /// recording is loaded); on, the desk is set as they have it where the soundcheck is.
    pub fn moves_play(&self, on: bool) -> Result<(), String> {
        self.offline_only()?;
        self.shared.moves.play.store(on, Ordering::Release);
        self.bump();
        Ok(())
    }

    /// An offline desk's changes made by hand while the soundcheck plays written into the
    /// loaded recording's moves ("touch"; off: written now). While on, a control changed
    /// by hand is left out of the playback for a second after each change.
    pub fn moves_record(&self, on: bool) -> Result<(), String> {
        self.offline_only()?;
        if !on {
            self.moves_record_end()?;
            self.bump();
            return Ok(());
        }
        let (_, dir) = self
            .shared
            .moves
            .source
            .lock_ok()
            .clone()
            .ok_or("no recording is loaded")?;
        self.not_moving(&dir)?;
        if self.shared.moves.live.load(Ordering::Acquire) {
            return Err("the desk is recording: its moves are written with that recording".into());
        }
        // (Into a mix version: written as the touch goes on, so a crash loses little;
        // each time where the version is kept then, so one moved meanwhile goes on in its
        // new place.)
        let open = self.shared.moves.version.lock_ok().clone();
        let save = open.map(|(n, _)| {
            let (dir, rate) = (dir.clone(), self.moves_rate(&dir));
            let sh = Arc::downgrade(&self.shared);
            Box::new(move |kept: &[Move]| {
                let Some(sh) = sh.upgrade() else {
                    return Ok(());
                };
                let until = soundcheck_at(&sh).unwrap_or(0);
                let _turn = EDITS.lock_ok();
                let at = store_dir(&sh, &dir, version_target(&sh, &dir, &n));
                let edit = super::edit::open_on_dir(&sh, &dir).map(|(l, _)| l.edit);
                version_edit(&at, &n, rate, edit, |v| {
                    v.merge(kept, until);
                    Ok(())
                })
                .map(|_| ())
            }) as SaveKept
        });
        self.moves_writer_start_saving(dir, None, save);
        self.bump();
        Ok(())
    }

    /// An offline desk's playback leaves `sel` (a channel, a control on a channel or on
    /// all) to the hand (`on`), or plays it again; `on: false` with neither: all played
    /// again.
    pub fn moves_ignore(&self, sel: Select, on: bool) -> Result<(), String> {
        self.offline_only()?;
        if let Some(n) = sel.channel {
            let channels = self.shared.desk.lock_ok().shape().0;
            if n == 0 || n > channels {
                return Err(format!("channel: 1 to {channels}"));
            }
        }
        let mut l = self.shared.moves.ignore.lock_ok();
        if sel.all() {
            if on {
                return Err("channel or control: what to mix by hand".into());
            }
            l.clear();
        } else if on {
            if !l.contains(&sel) {
                l.push(sel);
            }
        } else {
            l.retain(|s| *s != sel);
        }
        drop(l);
        self.bump();
        Ok(())
    }

    /// The moves in the state: `{recording, count, play, record, ignore, dropped}` (the
    /// recording being made on a live desk, the one loaded on an offline desk; there with
    /// `version` and its `store`, `"local"` or `"library"`); null with neither.
    pub fn moves_state(&self) -> Value {
        let m = &self.shared.moves;
        let writing = m.writer.lock_ok().as_ref().map(|w| w.recording.clone());
        let dropped = m.dropped.load(Ordering::Relaxed);
        if !self.shared.cfg.offline || m.live.load(Ordering::Acquire) {
            return writing.map_or(Value::Null, |r| {
                json!({"recording": r, "count": m.written.load(Ordering::Relaxed),
                    "play": false, "record": true, "ignore": [], "dropped": dropped})
            });
        }
        let Some((name, _)) = m.source.lock_ok().clone() else {
            return Value::Null;
        };
        let open = m.version.lock_ok().clone();
        json!({
            "recording": name,
            "version": open.as_ref().map(|(n, _)| n),
            "store": open.as_ref().map(|(_, s)| s.name()),
            "count": m.loaded.load(Ordering::Relaxed),
            "play": m.play.load(Ordering::Relaxed),
            "record": writing.is_some(),
            "recorded": writing.map(|_| m.written.load(Ordering::Relaxed)),
            "ignore": *m.ignore.lock_ok(),
            "dropped": dropped,
        })
    }

    /// A moves command by name and JSON body (`POST /api/v1/<cmd>`): its answer (`moves`'
    /// moves, `{"count"}` for `moves_set`, else `{}`).
    pub(super) fn moves_command(&self, cmd: &str, v: &Value) -> Result<Value, String> {
        use typed::Command as C;
        match typed::parse(cmd, v)? {
            C::Moves {
                recording,
                from,
                to,
                channel,
                control,
                version,
            } => self.moves(
                &recording,
                from,
                to,
                &Select { channel, control },
                version.as_deref(),
            ),
            C::MovesSet {
                recording,
                changes,
                replace,
                version,
            } => self
                .moves_set(&recording, &changes, replace.as_ref(), version.as_deref())
                .map(|n| json!({ "count": n })),
            C::MixOpen { name, store } => {
                let store = match store.as_deref() {
                    Some(s) => Some(Store::parse(s).ok_or("store: \"local\" or \"library\"")?),
                    None => None,
                };
                self.mix_open(name.as_deref(), store).map(|()| json!({}))
            }
            C::MixDelete { recording, name } => {
                self.mix_delete(&recording, &name).map(|()| json!({}))
            }
            C::MixStore {
                recording,
                name,
                to,
                replace,
            } => {
                let to = Store::parse(&to).ok_or("to: \"library\" or \"local\"")?;
                self.mix_store(recording.as_deref(), &name, to, replace.unwrap_or(false))
                    .map(|()| json!({}))
            }
            C::MovesPlay { on } => self.moves_play(on).map(|()| json!({})),
            C::MovesRecord { on } => self.moves_record(on).map(|()| json!({})),
            C::MovesIgnore {
                channel,
                control,
                on,
            } => self
                .moves_ignore(Select { channel, control }, on)
                .map(|()| json!({})),
            _ => Err(format!("{cmd}: not a moves command")),
        }
    }

    /// A moves command run for `who`, answered and written in the audit; `None` for
    /// another command.
    pub(super) fn moves_answer_as(
        &self,
        who: &idn_web::Who,
        cmd: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        if !is_moves_command(cmd) {
            return None;
        }
        let done = self.permits(who, cmd, v).and_then(|()| {
            if self.locked() && !works_locked(cmd) {
                Err("the desk is locked".to_owned())
            } else {
                self.moves_command(cmd, v)
            }
        });
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        Some(done)
    }
}
