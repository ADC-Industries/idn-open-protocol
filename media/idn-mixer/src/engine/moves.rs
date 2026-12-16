//! Mix moves (§M.35): every change of the desk's settings while it records, written into
//! the recording's `moves.jsonl` by a thread of its own; on an offline desk, played back
//! as the soundcheck plays (a thread following its place, never the clock's) and in
//! exports, with channels or controls left to the hand, and changes made by hand written
//! into the recording ("touch"). Failures are events on the push channel:
//! `moves_failed {recording, error}`.

use super::*;
use crate::record::moves::{
    self as mv, Coalescer, Keys, Log, Move, MoveChange, MovesSpan, Player, Select,
};
use std::cell::Cell;
use std::path::Path;
use std::sync::Weak;
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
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

thread_local! {
    /// Set while this thread plays moves back: those changes are not new moves.
    static REPLAYING: Cell<bool> = const { Cell::new(false) };
}

/// The moves commands.
pub(super) fn is_moves_command(cmd: &str) -> bool {
    matches!(
        cmd,
        "moves" | "moves_set" | "moves_play" | "moves_record" | "moves_ignore"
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

/// The moves being written: those of the recording being made, or those made by hand on
/// an offline desk (kept until they are merged into the recording's).
struct Writer {
    recording: String,
    dir: PathBuf,
    tx: SyncSender<Change>,
    thread: JoinHandle<Vec<Move>>,
}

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
    if let Err(TrySendError::Full(_)) = w.tx.try_send(c) {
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
}

/// The writer's thread: each change made a move (a recording's from the last settings it
/// saw, so one dropped is in the next), coalesced, written; to the end of the queue.
/// What it kept in memory.
fn writing(
    rx: Receiver<Change>,
    rate: u32,
    live: bool,
    touched: &Mutex<Touched>,
    mut out: Out,
) -> Vec<Move> {
    let mut co = Coalescer::new(rate);
    let mut seen: Option<Arc<Settings>> = None;
    let mut synced = Instant::now();
    loop {
        match rx.recv_timeout(IDLE) {
            Ok(c) => {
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
/// `desk.json`, else the desk's settings as it was loaded (else now).
fn load_player(sh: &Shared, dir: &Path) -> Result<Option<Player>, String> {
    let Some(mut log) = Log::load(dir, sh.rate).map_err(|e| format!("{}: {e}", mv::FILE))? else {
        return Ok(None);
    };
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
    Ok(Some(Player::new(base, &log)))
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

/// The playback's place.
#[derive(Default)]
struct Follow {
    /// The recording loaded, its moves' generation and its moves.
    loaded: Option<(PathBuf, u64, Option<Player>)>,
    /// The sample the desk was last brought to (`None`: set it whole next).
    last: Option<u64>,
    /// A failure said since the load.
    said: bool,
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
        let player = load_player(sh, &dir).unwrap_or_else(|e| {
            failed(&sh.events, &name, &e);
            f.said = true;
            None
        });
        m.loaded.store(
            player.as_ref().map_or(0, |p| p.len() as u64),
            Ordering::Relaxed,
        );
        f.loaded = Some((dir, generation, player));
        f.last = None;
        sh.version.bump();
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
    /// For a pass over the recording in `dir` from sample `from`: `None` when the moves
    /// are not played (or it has none).
    pub(super) fn start(sh: &'a Shared, dir: &Path, from: u64) -> Option<ExportMoves<'a>> {
        let m = &sh.moves;
        if !sh.cfg.offline || !m.play.load(Ordering::Acquire) {
            return None;
        }
        let recording = name_of(dir);
        let player = match load_player(sh, dir) {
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

impl Console {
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
            || idn_library::recording::growing(dir)
    }

    /// The writer started for the recording in `dir`: into its file (`file`), or kept in
    /// memory.
    fn moves_writer_start(&self, dir: PathBuf, file: Option<mv::Appender>) {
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
        let Some((recording, dir, kept)) = self.moves_writer_end() else {
            return Ok(());
        };
        self.shared.moves.touched.lock_ok().clear();
        if kept.is_empty() {
            return Ok(());
        }
        self.moves_change(&dir, |log| {
            log.merge(&kept);
            Ok(())
        })
        .map(|_| ())
        .inspect_err(|e| failed(&self.shared.events, &recording, e))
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
    ) -> Result<Value, String> {
        let dir = self.recording_dir(recording)?;
        let rate = crate::record::Session::open(&dir)
            .map(|s| s.rate)
            .unwrap_or(self.shared.rate);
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
    ) -> Result<usize, String> {
        let dir = self.recording_dir(recording)?;
        self.not_moving(&dir)?;
        if self.moves_recorded_now(&dir) {
            return Err("the recording is being made: its moves are written as it records".into());
        }
        if changes.len() > mv::ANSWER_MAX {
            return Err(format!("changes: at most {} at once", mv::ANSWER_MAX));
        }
        // (Each a patch the desk's settings take.)
        let mut check = serde_json::to_value(Settings::new(64)).map_err(|e| e.to_string())?;
        for c in changes {
            let ok = c.set.as_object().is_some_and(|o| !o.is_empty())
                && !mv::NOT_MIX.iter().any(|k| c.set.get(*k).is_some());
            if !ok {
                return Err("set: a merge patch of the desk's mix settings".into());
            }
            mv::apply(&mut check, &c.set);
        }
        serde_json::from_value::<Settings>(check)
            .map_err(|e| format!("set: not the desk's settings ({e})"))?;
        self.moves_change(&dir, |log| {
            let mut add = Vec::with_capacity(changes.len());
            for c in changes {
                let at = match (c.at, c.at_s) {
                    (Some(at), _) => at,
                    (None, Some(s)) => log.samples(s).map_err(|e| format!("at_s: {e}"))?,
                    (None, None) => return Err("at or at_s: the move's place".into()),
                };
                add.push(Move {
                    at,
                    set: c.set.clone(),
                });
            }
            if let Some(r) = replace {
                let a = log.samples(r.from).map_err(|e| format!("from: {e}"))?;
                let b = log.samples(r.to).map_err(|e| format!("to: {e}"))?;
                let sel = Select {
                    channel: r.channel,
                    control: r.control.clone(),
                };
                log.remove(a, b, |k| sel.matches(k));
            }
            log.add(add);
            Ok(())
        })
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
        self.moves_writer_start(dir, None);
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
    /// recording being made on a live desk, the one loaded on an offline desk); null
    /// with neither.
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
        json!({
            "recording": name,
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
            } => self.moves(&recording, from, to, &Select { channel, control }),
            C::MovesSet {
                recording,
                changes,
                replace,
            } => self
                .moves_set(&recording, &changes, replace.as_ref())
                .map(|n| json!({ "count": n })),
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
