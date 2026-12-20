//! Mix versions: where they are kept, edits of their files, and the desk's version calls.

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

/// The folder that keeps `store`'s mix versions of the recording in `dir`: the
/// recording's own, or the desk's local one for it ([`mv::local_dir`]).
pub(super) fn store_dir(sh: &Shared, dir: &Path, store: Store) -> PathBuf {
    match store {
        Store::Library => dir.to_owned(),
        Store::Local => mv::local_dir(&versions_root(sh), &name_of(dir)),
    }
}

/// Where the mix version `name` of the recording in `dir` is kept: the desk's local place
/// first, then the recording's folder; `None`: in neither.
pub(super) fn version_found(sh: &Shared, dir: &Path, name: &str) -> Option<Store> {
    let file = mv::version_file(name)?;
    [Store::Local, Store::Library]
        .into_iter()
        .find(|s| store_dir(sh, dir, *s).join(&file).is_file())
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

/// Every change of any recording's moves file takes its turn on this.
pub(super) static EDITS: Mutex<()> = Mutex::new(());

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
pub(in crate::engine) fn touch_turn(sh: &Shared) -> std::sync::MutexGuard<'_, ()> {
    sh.moves.touch_turn.lock_ok()
}

/// `first` (the mix versions on an edit list's timeline moved by its ripple, §M.37), and
/// a touch under way on the recording in `dir` moved with them by `place`: run by the
/// touch's writer between two changes (no save of the touch comes between the two), and
/// waited for. With none under way, `first` alone. The caller holds [`touch_turn`].
pub(in crate::engine) fn touch_moved(
    sh: &Shared,
    dir: &Path,
    first: Box<dyn FnOnce() + Send>,
    place: Place,
) {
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
}
