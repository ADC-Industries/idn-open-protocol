//! Mix versions: where they are kept, edits of their files, and the desk's version calls.

use super::super::recording::To;
use super::*;

/// The desk's state folder (without one, the desk program's folder), whose `versions`
/// keeps its local mix versions.
pub(super) fn state_of(sh: &Shared) -> PathBuf {
    sh.cfg
        .state_dir
        .clone()
        .unwrap_or_else(|| idn_common::paths::program_dir("mixer"))
}

/// Where this machine's local mix versions are kept, a folder a recording: the one the
/// desk was given (one for every desk of the machine, so a live desk and an offline
/// desk see the same), else `versions` in its state folder.
pub(super) fn versions_root(sh: &Shared) -> PathBuf {
    sh.cfg
        .versions
        .clone()
        .unwrap_or_else(|| state_of(sh).join(mv::LOCAL_FOLDER))
}

/// The two places this machine keeps the mix versions and edit lists of the recording in
/// `dir` in: the recording's own folder, and the desk's local one for it
/// ([`mv::local_dir`]).
pub(in crate::engine) fn places(sh: &Shared, dir: &Path) -> Places {
    Places::new(dir, mv::local_dir(&versions_root(sh), dir))
}

/// Where the mix version `name` of the recording in `dir` is kept: the desk's local place
/// first, then the recording's folder; `None`: in neither.
pub(super) fn version_found(sh: &Shared, dir: &Path, name: &str) -> Option<Store> {
    places(sh, dir).find(NamedFiles::Mix, name)
}

/// Where a write of the mix version `name` of the recording in `dir` goes: where it is;
/// not written yet, where it was opened to be when it is the one open on that recording,
/// else the desk's local place. Taken under [`EDITS`] (a version moved meanwhile is
/// written in its new place).
pub(super) fn version_target(sh: &Shared, dir: &Path, name: &str) -> Store {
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
pub(in crate::engine) fn stored(store: Store) -> &'static str {
    match store {
        Store::Local => "locally (on this machine only)",
        Store::Library => "with the recording (library)",
    }
}

/// Every change of a recording's moves and mix versions takes its turn on this.
pub(super) static EDITS: crate::record::Turns = crate::record::Turns::new();

/// The mix version `name` kept in folder `dir` (at `rate` when its file doesn't say; a
/// new one when it has none) changed by `f` and written whole. Its lines now. The caller
/// holds [`EDITS`].
pub(super) fn version_edit(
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
pub(in crate::engine) fn versions_on_list(
    sh: &Shared,
    dir: &Path,
    edit: &str,
    rate: u32,
    mut f: impl FnMut(&mut Version) -> bool,
) -> usize {
    let turn = EDITS.of(dir);
    let _turn = turn.lock_ok();
    let mut any = 0;
    let places = places(sh, dir);
    for store in [Store::Local, Store::Library] {
        let at = places.dir(store);
        for name in NamedFiles::Mix.names(at) {
            let done = match Version::load(at, &name, rate) {
                Ok(Some(mut v)) if v.edit.as_deref() == Some(edit) => {
                    if f(&mut v) {
                        v.save(at)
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
pub(in crate::engine) fn touch_turn(sh: &Shared) -> std::sync::MutexGuard<'_, ()> {
    sh.moves.touch_turn.lock_ok()
}

/// Held while an edit list's ripple is under way ([`Moves::rippling`]): no touch begins. The
/// caller holds [`touch_turn`].
pub(in crate::engine) fn rippling(sh: &Shared) -> std::sync::MutexGuard<'_, ()> {
    sh.moves.rippling.lock_ok()
}

/// `first` (the mix versions on an edit list's timeline moved by its ripple, §M.37), and
/// a touch under way on the recording in `dir` moved with them by `place`: run by the
/// touch's writer between two changes (no save of the touch comes between the two), and
/// waited for. With none under way, `first` alone. The caller holds [`touch_turn`]
/// and [`rippling`], and has where the hands let go moved after the switch
/// ([`touches_switched`]).
pub(in crate::engine) fn touch_moved(
    sh: &Shared,
    dir: &Path,
    first: Box<dyn FnOnce() + Send>,
    place: Place,
) {
    let m = &sh.moves;
    let on = *m.timeline.lock_ok();
    let (tx, mut ended) = {
        let w = m.writer.lock_ok();
        let tx = w
            .as_ref()
            .filter(|w| w.dir.as_path() == dir && !m.live.load(Ordering::Acquire))
            .map(|w| w.tx.clone());
        (tx, take_unwritten(sh))
    };
    // (A touch ended and not written yet lies on the timeline too.)
    for t in ended.iter_mut().filter(|t| t.dir == dir) {
        t.settle();
        stretches_moved(&mut t.moves, &*place);
    }
    put_back(sh, ended);
    let Some(tx) = tx else {
        return first();
    };
    let (done, told) = sync_channel(1);
    let rippled = Rippled { on, place };
    match tx.send(Msg::Moved {
        first,
        rippled,
        done,
    }) {
        Ok(()) => {
            let _ = told.recv();
        }
        // (Its writer gone meanwhile: no touch to move.)
        Err(SendError(Msg::Moved { first, .. })) => first(),
        Err(_) => {}
    }
}

/// The soundcheck plays on the timeline after a ripple: where the hand let go of the touches on
/// the recording in `dir` that ended before that, and aren't written yet, put on it by `place`.
/// The caller holds [`touch_turn`] since before [`touch_moved`].
pub(in crate::engine) fn touches_switched(sh: &Shared, dir: &Path, place: &Place) {
    let now = *sh.moves.timeline.lock_ok();
    let mut all = sh.moves.unwritten.lock_ok();
    for t in all.iter_mut().filter(|t| t.dir == dir && t.on < now) {
        for (_, end) in &mut t.ends {
            *end = place(&[], *end);
        }
        t.on = now;
    }
}

/// The recording in `dir`'s rate (the desk's when it doesn't say).
pub(super) fn rate_of(sh: &Shared, dir: &Path) -> u32 {
    crate::record::Session::open(dir).map_or(sh.rate, |s| s.rate)
}

/// Changes the mix version `name` of the recording in `dir` by `f`, where it is kept
/// (made when it isn't there: [`version_target`]): read, changed and written whole,
/// the one before kept as `.bak`; the playback reads the moves again. The lines it
/// has now.
pub(super) fn change_version(
    sh: &Shared,
    dir: &Path,
    name: &str,
    f: impl FnOnce(&mut Version) -> Result<(), String>,
) -> Result<usize, String> {
    let rate = rate_of(sh, dir);
    let turn = EDITS.of(dir);
    let _turn = turn.lock_ok();
    let places = places(sh, dir);
    let at = places.dir(version_target(sh, dir, name));
    let edit = super::edit::open_on_dir(sh, dir).map(|(l, _)| l.edit);
    let n = version_edit(at, name, rate, edit, f)?;
    sh.moves.generation.fetch_add(1, Ordering::AcqRel);
    sh.version.bump();
    Ok(n)
}

/// Changes the moves of the recording in `dir` by `f`: the file read, changed and
/// written whole (the one before kept as `moves.jsonl.bak`); the playback reads them
/// again. The moves it has now.
pub(super) fn change_moves(
    sh: &Shared,
    dir: &Path,
    f: impl FnOnce(&mut Log) -> Result<(), String>,
) -> Result<usize, String> {
    let turn = EDITS.of(dir);
    let _turn = turn.lock_ok();
    let rate = rate_of(sh, dir);
    let mut log = Log::load(dir, rate)
        .map_err(|e| format!("{}: {e}", mv::FILE))?
        .unwrap_or_else(|| Log::new(rate));
    f(&mut log)?;
    log.save(dir)
        .map_err(|e| format!("the moves couldn't be saved: {e}"))?;
    sh.moves.generation.fetch_add(1, Ordering::AcqRel);
    sh.version.bump();
    Ok(log.moves.len())
}

/// Moves made by hand, their touch ended, on the way to the disk.
pub(super) struct Touch {
    pub(super) recording: String,
    pub(super) dir: PathBuf,
    /// The mix version they were made in (`None`: the recorded moves).
    pub(super) version: Option<String>,
    /// Its writer, until it has given what it kept ([`Touch::settle`]).
    pub(super) writer: Option<JoinHandle<Vec<Stretch>>>,
    pub(super) moves: Vec<Stretch>,
    /// How far each stretch was played (the last: where the hand let go), and the timeline
    /// those places are on ([`Moves::timeline`]).
    pub(super) ends: Vec<(u64, u64)>,
    pub(super) on: u64,
    /// Why they couldn't be written, once they were tried.
    pub(super) why: Option<String>,
}

impl Touch {
    /// Its moves taken from its writer, waited for: it may be saving what it has.
    fn settle(&mut self) {
        if let Some(t) = self.writer.take() {
            self.moves = t.join().unwrap_or_default();
        }
    }

    fn write(&mut self, sh: &Shared) -> Result<(), String> {
        note_ends(&mut self.moves, &self.ends);
        match &self.version {
            Some(n) => change_version(sh, &self.dir, n, |v| {
                v.merge(&self.moves);
                Ok(())
            }),
            None if crate::record::being_made(&self.dir) => {
                Err("the recording is being made: open a mix version (mix_open)".into())
            }
            None => change_moves(sh, &self.dir, |log| {
                log.merge(&self.moves);
                Ok(())
            }),
        }
        .map(|_| ())
    }
}

/// The touches ended taken out, their recordings noted ([`Moves::writing`]) until they are
/// [`put_back`]. The caller holds [`touch_turn`].
fn take_unwritten(sh: &Shared) -> Vec<Touch> {
    let mut all = sh.moves.unwritten.lock_ok();
    *sh.moves.writing.lock_ok() = all.iter().map(|t| t.dir.clone()).collect();
    std::mem::take(&mut *all)
}

/// `left` of those taken out put back, before those that ended meanwhile.
fn put_back(sh: &Shared, mut left: Vec<Touch>) {
    let mut all = sh.moves.unwritten.lock_ok();
    left.append(&mut all);
    *all = left;
    sh.moves.writing.lock_ok().clear();
}

/// The touches ended written, in the order they were made (a recording's later ones wait
/// for its earlier ones). One that can't be is kept, a problem while it is, and tried
/// again; the first one's reason answered. (They were thrown away with the error: with no
/// mix version open, all of the touch.) The caller holds [`touch_turn`].
pub(super) fn write_touches(sh: &Shared) -> Result<(), String> {
    // (Taken out: the disk is asked with their lock let go.)
    let touches = take_unwritten(sh);
    if touches.is_empty() {
        return Ok(());
    }
    let mut left: Vec<Touch> = Vec::new();
    let mut first = Ok(());
    for mut t in touches {
        t.settle();
        if t.moves.is_empty() {
            continue;
        }
        let waits = left.iter().find(|l| l.dir == t.dir);
        let done = match waits.and_then(|l| l.why.clone()) {
            Some(why) => Err(why),
            None => t.write(sh),
        };
        match done {
            Ok(()) if t.why.is_some() => {
                sh.events.emit(
                    "moves_failed",
                    "ok",
                    &format!("Mix moves of {}: written now", t.recording),
                    json!({"recording": t.recording, "over": true}),
                );
            }
            Ok(()) => {}
            Err(e) => {
                if t.why.is_none() {
                    failed(&sh.events, &t.recording, &format!("{e} (tried again)"));
                }
                if first.is_ok() {
                    first = Err(e.clone());
                }
                t.why = Some(e);
                left.push(t);
            }
        }
    }
    while left.len() > UNWRITTEN_MAX {
        let t = left.remove(0);
        let e = "too many touches wait to be written: the oldest is given up";
        failed(&sh.events, &t.recording, e);
    }
    put_back(sh, left);
    sh.version.bump();
    first
}

/// The touches ended written, those that couldn't be tried again.
pub(super) fn save_touches(sh: &Shared) {
    let _turn = touch_turn(sh);
    let _ = write_touches(sh);
}

/// The touches ended on the recording in `dir` written before this returns (one that
/// can't be is kept): asked by whatever reads or changes its moves, goes by them, or takes
/// it away, as a touch's end doesn't wait for the disk.
pub(in crate::engine) fn touches_written(sh: &Shared, dir: &Path) {
    let owed = {
        let all = sh.moves.unwritten.lock_ok();
        all.iter().any(|t| t.dir == dir) || sh.moves.writing.lock_ok().iter().any(|d| d == dir)
    };
    if owed {
        save_touches(sh);
    }
}

/// Whether a touch that ended isn't on the disk yet.
pub(super) fn saving(sh: &Shared) -> bool {
    let all = sh.moves.unwritten.lock_ok();
    !all.is_empty() || !sh.moves.writing.lock_ok().is_empty()
}

/// The recordings whose moves made by hand couldn't be written yet, and why.
pub(in crate::engine) fn unwritten(sh: &Shared) -> BTreeMap<String, String> {
    let all = sh.moves.unwritten.lock_ok();
    all.iter()
        .filter_map(|t| Some((t.recording.clone(), t.why.clone()?)))
        .collect()
}

impl Console {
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
            && !file_name_ok(n)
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
        // (A touch under way is written where it was started; one that can't be now is kept
        // for there, and said.)
        let _ = self.moves_record_end();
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
        self.not_in_use(&dir, To::Use)?;
        if !file_name_ok(name) {
            return Err("name: 1 to 40 letters, digits, - or _".into());
        }
        touches_written(&self.shared, &dir);
        if self.version_open_on(&dir, name) {
            return Err("the mix version is open: open another first (mix_open)".into());
        }
        let turn = EDITS.of(&dir);
        let _turn = turn.lock_ok();
        let places = places(&self.shared, &dir);
        let store = places
            .find(NamedFiles::Mix, name)
            .ok_or_else(|| format!("name: the recording has no mix version {name}"))?;
        NamedFiles::Mix
            .remove(places.dir(store), name)
            .map_err(|e| format!("the mix version couldn't be deleted: {e}"))?;
        places.tidy(store);
        self.bump();
        Ok(())
    }

    /// Whether the mix version `name` is the one open, on the recording in `dir` loaded.
    pub(super) fn version_open_on(&self, dir: &Path, name: &str) -> bool {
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
        self.not_in_use(&dir, To::Use)?;
        if !file_name_ok(name) {
            return Err("name: 1 to 40 letters, digits, - or _".into());
        }
        touches_written(sh, &dir);
        // (Under the lock a touch's writes take: none half way through the move.)
        let turns = EDITS.of(&dir);
        let turn = turns.lock_ok();
        let open = self.version_open_on(&dir, name);
        // (The one in the other place is the one moved, also when both places have the
        // name: then over the one there, which is refused without `replace`.)
        let from = to.other();
        let places = places(sh, &dir);
        let has = |s: Store| NamedFiles::Mix.there(places.dir(s), name);
        match (has(from), has(to)) {
            (false, true) => return Ok(()),
            (true, _) => {
                let moved = places.move_to(NamedFiles::Mix, name, to, replace);
                moved.map_err(|e| {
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
                places.tidy(from);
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
}
