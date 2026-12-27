//! Moves played back: read for a recording, followed with the soundcheck, and in exports.

use super::*;

/// The desk's own settings now: while an export plays its moves on the desk, those it is
/// given back at the end.
pub(in crate::engine) fn own_settings(sh: &Shared) -> Arc<Settings> {
    let own = || sh.moves.own.lock_ok().clone();
    own().unwrap_or_else(|| {
        let now = sh.said.settings();
        // (An export may have begun its moves since.)
        own().unwrap_or(now)
    })
}

/// Moves applied to the desk as any change is (gains ramp as for a hand's), not taken
/// for new moves; the plugins brought in line when they touch an insert.
pub(super) fn replay(sh: &Shared, patches: &[Value]) -> Result<(), String> {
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
pub(super) fn set_whole(sh: &Shared, p: &Player, at: u64, ignore: &[Select]) -> Result<(), String> {
    let target = p.at(at);
    let now = sh.said.settings();
    let now = mv::value_of(&now)?;
    let keep = |k: &[String]| p.automated(k) && mv::replayable(k) && !mv::ignored(ignore, k);
    match mv::toward(&now, &target, keep) {
        Some(patch) => replay(sh, &[patch]),
        None => Ok(()),
    }
}

/// The moves after sample `after` up to `upto`, but those left to the hand (and those
/// `hold` says).
pub(super) fn due(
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

/// A recording's moves loaded for playback.
pub(super) struct Loaded {
    pub(super) player: Player,
    /// Where its file is read on from as it grows; `None`: loaded whole again.
    pub(super) tail: Option<Tail>,
}

/// How far a recording's moves' file is read.
#[derive(Clone)]
pub(super) struct Tail {
    /// The bytes read, to a line's end.
    read: u64,
    /// The rate its samples are at.
    rate: u32,
    /// The open mix version's file as it was read (`None`: none there), and what the
    /// version makes of the moves added.
    version: Option<VersionFile>,
    held: Option<mv::Held>,
}

/// A mix version's file: where, its size and when it was changed.
type VersionFile = (PathBuf, u64, Option<std::time::SystemTime>);

/// The file of the mix version `name` of the recording in `dir` as it is now, the desk's
/// local place first; `None`: in neither.
fn version_file(sh: &Shared, dir: &Path, name: Option<&str>) -> Option<VersionFile> {
    let file = NamedFiles::Mix.file(name?)?;
    let places = places(sh, dir);
    [Store::Local, Store::Library].into_iter().find_map(|s| {
        let path = places.dir(s).join(&file);
        let m = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
        Some((path, m.len(), m.modified().ok()))
    })
}

/// `moves`' samples brought from rate `from` to rate `to`.
fn at_rate(moves: &mut [Move], from: u32, to: u32) {
    if from == to || from == 0 {
        return;
    }
    let (from, to) = (u128::from(from), u128::from(to));
    for m in moves {
        m.at = u64::try_from(u128::from(m.at) * to / from).unwrap_or(u64::MAX);
    }
}

/// The recording in `dir`'s moves for playback: `None` when it has none. Its base: its
/// `desk.json`, else the desk's settings as it was loaded (else now). Read through the
/// edit list `list` (§M.37) on what is recorded, when given; else as recorded.
pub(super) fn load_player(
    sh: &Shared,
    dir: &Path,
    list: Option<(&EditList, &Lengths)>,
) -> Result<Option<Loaded>, String> {
    let (recorded, read) = Log::load_to(dir, sh.rate)
        .map_err(|e| format!("{}: {e}", mv::FILE))?
        .unzip();
    let open = sh.moves.version.lock_ok().clone();
    // (Looked at before it is read: a change meanwhile is seen at the next look.)
    let file_then = version_file(sh, dir, open.as_ref().map(|(n, _)| n.as_str()));
    let version = match open {
        Some((n, _)) => {
            // (Read where it may be, the desk's local place first: one there that can't be
            // read is an error, not a version the recording hasn't.)
            let places = places(sh, dir);
            let read = |s| {
                Version::load(places.dir(s), &n, sh.rate)
                    .map_err(|e| format!("mix version {n}: {e}"))
            };
            match read(Store::Local)? {
                Some(v) => Some(v),
                None => read(Store::Library)?,
            }
        }
        None => None,
    }
    .map(|v| v.at_rate(sh.rate));
    if recorded.is_none() && version.is_none() {
        return Ok(None);
    }
    let mut log = recorded.unwrap_or_else(|| Log::new(sh.rate));
    // (Its first line not whole yet: loaded whole again; so are moves placed by an edit
    // list.)
    let mut tail = read.filter(|n| *n > 0 && list.is_none()).map(|read| Tail {
        read,
        rate: log.rate,
        version: file_then,
        held: version.as_ref().map(Version::held),
    });
    if log.rate != sh.rate && log.rate > 0 {
        at_rate(&mut log.moves, log.rate, sh.rate);
        log.rate = sh.rate;
    }
    let file = log.base_file().to_owned();
    let base = match idn_common::fsutil::read_capped(&dir.join(&file), BASE_MAX) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("{file}: {e}"))?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // (It may come: looked for at each load.)
            tail = None;
            let kept = sh.moves.fallback.lock_ok().clone();
            match kept.filter(|(d, _)| d == dir) {
                Some((_, v)) => v,
                None => mv::value_of(&own_settings(sh))?,
            }
        }
        Err(e) => return Err(format!("{file}: {e}")),
    };
    // Through an edit list (§M.37) the moves are placed on its timeline: the recorded
    // ones through its lanes; a version made with that list open is on the timeline
    // already, any other is read through the lanes as the recorded moves are.
    let warp = crate::record::edit::warp::warp;
    let log = match (version, list) {
        (Some(v), Some((l, g))) if v.edit.as_deref() == Some(l.edit.as_str()) => {
            v.over(&base, &warp(&base, log, l, g))
        }
        (Some(v), Some((l, g))) => warp(&base, v.over(&base, &log), l, g),
        (Some(v), None) => v.over(&base, &log),
        (None, Some((l, g))) => warp(&base, log, l, g),
        (None, None) => log,
    };
    let player = Player::new(base, log);
    Ok(Some(Loaded { player, tail }))
}

/// The recording in `dir`'s moves for the playback: through the edit list open on it.
pub(super) fn load_playing(sh: &Shared, dir: &Path) -> Result<Option<Loaded>, String> {
    let list = super::edit::open_on_dir(sh, dir);
    load_player(sh, dir, list.as_ref().map(|(l, g)| (l, g)))
}

/// What a read of a recording's moves brought.
pub(super) enum Brought {
    /// All of them.
    Whole(Option<Box<Loaded>>),
    /// Those added to its file, and how far it is read now.
    More(Vec<Move>, u64),
}

/// The moves the recording in `dir` got since it was read to `tail`: only what its file
/// has more of, where that can be told; else all of them.
pub(super) fn read_on(sh: &Shared, dir: &Path, tail: Option<&Tail>) -> Result<Brought, String> {
    // (The version open may have been written since, by another desk too.)
    let open = sh.moves.version.lock_ok().clone();
    let file_now = version_file(sh, dir, open.as_ref().map(|(n, _)| n.as_str()));
    if let Some(t) = tail
        && t.version == file_now
        && let Some((mut more, read)) =
            Log::read_on(dir, t.read).map_err(|e| format!("{}: {e}", mv::FILE))?
    {
        at_rate(&mut more, t.rate, sh.rate);
        let added = match &t.held {
            Some(h) => h.added(more),
            None => Some(more),
        };
        if let Some(more) = added {
            return Ok(Brought::More(more, read));
        }
    }
    Ok(Brought::Whole(load_playing(sh, dir)?.map(Box::new)))
}

/// What a read brought put in `loaded`. Whether that changed it.
pub(super) fn bring(loaded: &mut Option<Loaded>, brought: Brought) -> bool {
    match brought {
        Brought::Whole(l) => {
            *loaded = l.map(|l| *l);
            true
        }
        Brought::More(more, read) => {
            let Some(l) = loaded.as_mut() else {
                return false;
            };
            if let Some(t) = l.tail.as_mut() {
                t.read = read;
            }
            let any = !more.is_empty();
            l.player.append(more);
            any
        }
    }
}

/// The moves played back are read again (an edit list changed where they fall).
pub(in crate::engine) fn placed_again(sh: &Shared) {
    sh.moves.generation.fetch_add(1, Ordering::AcqRel);
}

/// The size of the recorded moves' file in `dir` (0: none).
pub(super) fn recorded_size(dir: &Path) -> u64 {
    std::fs::metadata(dir.join(mv::FILE)).map_or(0, |m| m.len())
}

/// How many moves are loaded.
fn moves_in(loaded: &Option<Loaded>) -> u64 {
    loaded.as_ref().map_or(0, |l| l.player.len() as u64)
}

/// `moves_failed` for `recording`.
pub(super) fn failed(events: &idn_web::problems::Events, recording: &str, e: &str) {
    events.emit(
        "moves_failed",
        "warning",
        &format!("Mix moves of {recording}: {e}"),
        json!({"recording": recording, "error": e}),
    );
}

/// The folder's name, as the recordings list it.
pub(super) fn name_of(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The playback's place.
#[derive(Default)]
pub(super) struct Follow {
    /// The recording loaded, its moves' generation and its moves.
    loaded: Option<(PathBuf, u64, Option<Loaded>)>,
    /// The sample the desk was last brought to (`None`: set it whole next).
    last: Option<u64>,
    /// A failure said since the load.
    said: bool,
    /// The recorded moves' file: when it was last looked at, and its size then; `None`:
    /// it grows no more.
    grown: Option<(Instant, u64)>,
    /// The read under way.
    reading: Option<Reading>,
}

/// A read of a recording's moves, on a thread of its own: the moves loaded are played on
/// for as long as the disk takes.
struct Reading {
    dir: PathBuf,
    /// The moves' generation as it began.
    generation: u64,
    /// All of them read (else only those added, if any were).
    whole: bool,
    thread: JoinHandle<Found>,
}

/// What a [`Reading`] found.
struct Found {
    /// The recording may still get moves.
    grows: bool,
    /// The size of its moves' file, before it was read.
    size: u64,
    /// `None`: nothing new.
    moves: Result<Option<Brought>, String>,
}

impl Reading {
    /// Begun for the recording in `dir`: all of its moves, or (`since`: how far they are
    /// read, and the file's size then) those added.
    fn start(
        sh: &Arc<Shared>,
        dir: &Path,
        generation: u64,
        since: Option<(Option<Tail>, u64)>,
    ) -> io::Result<Reading> {
        let whole = since.is_none();
        let (sh, at) = (sh.clone(), dir.to_owned());
        let thread = std::thread::Builder::new()
            .name("idn-mixer-moves-read".into())
            .spawn(move || {
                // (Both looked at before it is read: what comes meanwhile is seen at the
                // next look.)
                let grows = crate::record::making(&at) != crate::record::Making::Ended;
                let size = recorded_size(&at);
                let moves = match since {
                    None => load_playing(&sh, &at).map(|l| Some(Brought::Whole(l.map(Box::new)))),
                    Some((_, was)) if was == size => Ok(None),
                    Some((tail, _)) => read_on(&sh, &at, tail.as_ref()).map(Some),
                };
                Found { grows, size, moves }
            })?;
        Ok(Reading {
            dir: dir.to_owned(),
            generation,
            whole,
            thread,
        })
    }
}

/// The playback's thread: follows the soundcheck's place until the desk goes.
pub(super) fn follow(weak: &Weak<Shared>) {
    let mut f = Follow::default();
    let mut tried = Instant::now();
    loop {
        {
            let Some(sh) = weak.upgrade() else {
                return;
            };
            if sh.moves.stop.load(Ordering::Acquire) || sh.stop.load(Ordering::Relaxed) {
                break;
            }
            follow_once(&sh, &mut f);
            if tried.elapsed() >= TOUCH_AGAIN {
                save_touches_aside(&sh);
                tried = Instant::now();
            }
        }
        std::thread::sleep(FOLLOW_EVERY);
    }
    // (A read under way ends before the desk does, unless its disk doesn't answer.)
    if let Some(r) = f.reading.take() {
        idn_common::worker::join_within(r.thread, WRITER_WAIT);
    }
}

/// [`save_touches`] on a thread of its own, when there are any (one thread at a time: a
/// disk that hangs holds one): the disk may be slow or hang, and who ended a touch, and the
/// playback, go on. Not started, or a touch that ends as it does: the playback's next look.
pub(super) fn save_touches_aside(sh: &Arc<Shared>) {
    let m = &sh.moves;
    let mut saver = m.saver.lock_ok();
    if m.unwritten.lock_ok().is_empty() || saver.as_ref().is_some_and(|t| !t.is_finished()) {
        return;
    }
    let sh = sh.clone();
    *saver = std::thread::Builder::new()
        .name("idn-mixer-moves-save".into())
        .spawn(move || {
            loop {
                save_touches(&sh);
                // (Those that ended meanwhile; one that couldn't be written has its reason.)
                if sh.moves.unwritten.lock_ok().iter().all(|t| t.why.is_some()) {
                    return;
                }
            }
        })
        .ok();
}

/// The moves of the recording `name` in `dir` kept as its files have them: read on a
/// thread of its own when they changed (or, of one still being made, when some were
/// added), those loaded played until the new ones are there. (They were read by the
/// playback's own thread: every control stood still for as long as the disk took, after
/// each touch.)
fn keep_loaded(sh: &Arc<Shared>, f: &mut Follow, name: &str, dir: &Path) {
    let m = &sh.moves;
    // Another recording: nothing of the one before is played, nor waited for.
    if f.loaded.as_ref().is_some_and(|(d, ..)| d != dir) {
        f.loaded = None;
        f.last = None;
        m.loaded.store(0, Ordering::Relaxed);
    }
    if f.reading.as_ref().is_some_and(|r| r.dir != dir) {
        f.reading = None;
    }
    if let Some(r) = f.reading.take_if(|r| r.thread.is_finished()) {
        let found = r.thread.join().unwrap_or_else(|_| Found {
            grows: false,
            size: 0,
            moves: Err("a fault in the program ended the read (the log says where)".into()),
        });
        f.grown = found.grows.then(|| (Instant::now(), found.size));
        if r.whole {
            let mut loaded = None;
            f.said = false;
            match found.moves {
                Ok(Some(b)) => {
                    bring(&mut loaded, b);
                }
                Ok(None) => {}
                Err(e) => {
                    failed(&sh.events, name, &e);
                    f.said = true;
                }
            }
            m.loaded.store(moves_in(&loaded), Ordering::Relaxed);
            f.loaded = Some((dir.to_owned(), r.generation, loaded));
            // (Set whole where the soundcheck is by now.)
            f.last = None;
            sh.version.bump();
        } else if let (Ok(Some(b)), Some((_, _, l))) = (found.moves, f.loaded.as_mut())
            && bring(l, b)
        {
            // (The place stays: the new moves are ahead of it, so nothing is set whole.)
            m.loaded.store(moves_in(l), Ordering::Relaxed);
            sh.version.bump();
        }
    }
    if f.reading.is_some() {
        return;
    }
    let generation = m.generation.load(Ordering::Acquire);
    let since = match (&f.loaded, f.grown) {
        (Some((_, g, l)), grown) if *g == generation => match grown {
            Some((t, size)) if t.elapsed() >= GROWN_EVERY => {
                Some((l.as_ref().and_then(|l| l.tail.clone()), size))
            }
            _ => return,
        },
        _ => None,
    };
    match Reading::start(sh, dir, generation, since) {
        Ok(r) => f.reading = Some(r),
        // (Tried again at the next look.)
        Err(e) if !f.said => {
            f.said = true;
            failed(&sh.events, name, &e.to_string());
        }
        Err(_) => {}
    }
}

/// One look at the soundcheck: the moves come due since the last applied; after a
/// locate, a loop's turn or a jump, the desk set whole as they have it there. The moves'
/// files are never read here.
pub(super) fn follow_once(sh: &Arc<Shared>, f: &mut Follow) {
    let m = &sh.moves;
    let Some((name, dir)) = m.source.lock_ok().clone() else {
        f.loaded = None;
        f.reading = None;
        m.loaded.store(0, Ordering::Relaxed);
        return;
    };
    keep_loaded(sh, f, &name, &dir);
    let _turn = m.turn.lock_ok();
    if !m.play.load(Ordering::Acquire) || m.exporting.load(Ordering::Acquire) {
        f.last = None;
        return;
    }
    let Some(p) = f
        .loaded
        .as_ref()
        .and_then(|l| l.2.as_ref())
        .map(|l| &l.player)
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
            let touched = touched.lock_ok().clone();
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
pub(in crate::engine) fn start(sh: &Arc<Shared>) {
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
pub(in crate::engine) struct ExportMoves<'a> {
    pub(super) sh: &'a Shared,
    pub(super) player: Player,
    pub(super) ignore: Vec<Select>,
    pub(super) last: u64,
    pub(super) saved: Arc<Settings>,
}

impl<'a> ExportMoves<'a> {
    /// For a pass over the recording in `dir` from sample `from`, through the edit list
    /// the export is made through (`list`, on what is recorded; `None`: as recorded),
    /// whichever is open: `None` when the moves are not played (or it has none). Its moves
    /// or its open mix version that can't be read are an error: the export was made without
    /// them and told as done.
    pub(in crate::engine) fn start(
        sh: &'a Shared,
        dir: &Path,
        from: u64,
        list: Option<(&EditList, &Lengths)>,
    ) -> Result<Option<ExportMoves<'a>>, String> {
        let m = &sh.moves;
        if !sh.cfg.offline || !m.play.load(Ordering::Acquire) {
            return Ok(None);
        }
        touches_written(sh, dir);
        let player = match load_player(sh, dir, list).map_err(of_mix)? {
            Some(l) if !l.player.is_empty() => l.player,
            _ => return Ok(None),
        };
        {
            let _turn = m.turn.lock_ok();
            m.exporting.store(true, Ordering::Release);
        }
        let saved = sh.said.settings();
        *m.own.lock_ok() = Some(saved.clone());
        let x = ExportMoves {
            sh,
            player,
            ignore: m.ignore.lock_ok().clone(),
            last: from,
            saved,
        };
        set_whole(sh, &x.player, from, &x.ignore).map_err(of_mix)?;
        Ok(Some(x))
    }

    /// The moves due by sample `pos` (a block's start) applied.
    pub(in crate::engine) fn before_block(&mut self, pos: u64) -> Result<(), String> {
        if pos <= self.last {
            return Ok(());
        }
        let patches = due(&self.player, self.last, pos, &self.ignore, |_, _| false);
        self.last = pos;
        replay(self.sh, &patches).map_err(of_mix)
    }
}

/// Why an export can't have the recording's mix.
fn of_mix(e: String) -> String {
    format!("the recording's mix: {e}")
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
        *self.sh.moves.own.lock_ok() = None;
        sync_plugins(self.sh, false);
        self.sh.version.bump();
        self.sh.moves.exporting.store(false, Ordering::Release);
    }
}
