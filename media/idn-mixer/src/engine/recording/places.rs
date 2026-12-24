//! The recordings' places and what is kept with each (§M.34). New recordings go in the
//! media library's `Recordings` when this machine has a library and the desk's
//! `recordings_place` is `"library"` (the default), else in the desk's recordings folder;
//! a recording is found in either, the library's first. The desk's settings saved with
//! each (`desk.json`, `desk-end.json`) are read back or saved as a snapshot; its tracks'
//! peaks are read, or made for a recording that came without them; a finished recording
//! moves between the two places. The background jobs' ends are events on the push
//! channel: `peaks_done`, `peaks_failed`, `recording_moved`, `recording_move_failed`.

use super::*;
use crate::record::{self, peaks};
use idn_open_protocol::node::folders::OwnFolder;
use std::collections::BTreeSet;
use std::path::Path;

/// A recording's saved desk settings read, at most (bytes; plugins' states included).
const DESK_MAX: u64 = 256 << 20;
/// The peaks' level when none is asked for (samples a pair).
const PEAKS_LEVEL: u32 = peaks::LEVELS[1];

/// The commands that run while the desk is locked: a recording's settings read, its
/// waveform data made (neither changes the desk).
pub(in crate::engine) fn works_locked(cmd: &str) -> bool {
    matches!(cmd, "recording_desk" | "peaks_make")
}

/// The desk's own recordings folder, as `c` says ([`Console::folder_recordings`]).
fn own_recordings(c: &ConsoleConfig) -> PathBuf {
    c.recordings.clone().unwrap_or_else(|| {
        c.state_dir
            .clone()
            .unwrap_or_else(|| idn_common::paths::program_dir("mixer"))
            .join("recordings")
    })
}

/// What the desk has of its own for the machine's cloud backup: its recordings folder
/// (without a desk's hold on an open edit list: empty, and held while open) and the daily
/// copies of its settings. (Recordings in the library are copied with it.)
fn own_folders(c: &ConsoleConfig) -> Vec<OwnFolder> {
    let recordings = OwnFolder::recordings("desk", own_recordings(c));
    let mut own = vec![recordings.without(&["edit.*.lock", "edit.*.held", "edit.*.ask"])];
    if let Some(d) = &c.state_dir {
        own.push(OwnFolder::settings("desk", d));
    }
    own
}

/// The library's root, and the background jobs (one at a time each).
pub(in crate::engine) struct Places {
    /// The media library's root folder on this machine.
    library: Mutex<Option<PathBuf>>,
    /// The recording whose peaks are being made.
    peaks_job: Arc<Mutex<Option<PathBuf>>>,
    /// The folders of recordings being moved (both ends), renamed or deleted.
    moving: Arc<Mutex<BTreeSet<PathBuf>>>,
}

impl Places {
    pub(in crate::engine) fn new(library: Option<PathBuf>) -> Places {
        Places {
            library: Mutex::new(library),
            peaks_job: Arc::default(),
            moving: Arc::default(),
        }
    }
}

/// Runs its closure when dropped: a job's slot let go however the job ends.
struct OnDrop<F: FnMut()>(F);

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)()
    }
}

/// Folders of recordings being moved, renamed or deleted, until dropped.
struct Leaving {
    moving: Arc<Mutex<BTreeSet<PathBuf>>>,
    dirs: Vec<PathBuf>,
}

impl Drop for Leaving {
    fn drop(&mut self) {
        let mut m = self.moving.lock_ok();
        for d in &self.dirs {
            m.remove(d);
        }
    }
}

/// A recording's folder name: one folder in a place (nor `:`: on Windows "C:" named a
/// drive's folder).
fn name_ok(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) || name.starts_with('.') {
        return Err("recording: a recording's folder name, as the recordings list it".into());
    }
    Ok(())
}

impl Console {
    /// The media library's root folder on this machine set or replaced (§M.34; `None`:
    /// none): new recordings go in its `Recordings` while the desk's `recordings_place` is
    /// `"library"`.
    pub fn use_library(&self, root: Option<PathBuf>) {
        *self.shared.places.library.lock_ok() = root;
        self.clear_left();
        self.bump();
    }

    /// What moves and deletions of recordings cut short by a stop left in the places
    /// taken away, in the background.
    pub(in crate::engine) fn clear_left(&self) {
        let places = self.recording_places();
        // (No thread: cleared at the next start.)
        let _ = std::thread::Builder::new()
            .name("idn-mixer-left".into())
            .spawn(move || {
                for (_, dir) in places {
                    let n = record::moving::clear_left(&dir);
                    if n > 0 {
                        idn_open_protocol::log::log(&format!(
                            "mixer: {n} recording folder(s) a move or a deletion cut short left \
                             in {} taken away",
                            dir.display()
                        ));
                    }
                }
            });
    }

    /// The media library's root folder on this machine, when it has a library.
    pub fn library_root(&self) -> Option<PathBuf> {
        self.shared.places.library.lock_ok().clone()
    }

    /// The media library's recordings folder, when this machine has a library.
    pub fn library_recordings(&self) -> Option<PathBuf> {
        self.shared
            .places
            .library
            .lock_ok()
            .as_ref()
            .map(|r| r.join(idn_library::recording::FOLDER))
    }

    /// The desk's own recordings folder (§M.13): the configured one, else `recordings` in
    /// its state folder, else in the desk program's own folder (never the working
    /// directory: a desk embedded without folders recorded wherever its host was started).
    pub fn folder_recordings(&self) -> PathBuf {
        own_recordings(&self.shared.cfg)
    }

    /// Tells the machine's Node, with one, the folders the desk has for the cloud backup.
    pub(in crate::engine) fn tell_folders(&self) {
        let c = &self.shared.cfg;
        if let Some(node) = &c.node {
            node.keep_telling_folders(own_folders(c));
        }
    }

    /// Where new recordings go (§M.34): the library's recordings, with a library and
    /// `recordings_place` `"library"`; else the desk's folder.
    pub fn recordings_dir(&self) -> PathBuf {
        let library = self.shared.desk.lock_ok().settings().recordings_place == "library";
        match self.library_recordings() {
            Some(l) if library => l,
            _ => self.folder_recordings(),
        }
    }

    /// The recordings' places, the library's first: each its name and folder.
    fn recording_places(&self) -> Vec<(&'static str, PathBuf)> {
        let folder = self.folder_recordings();
        let mut v = Vec::new();
        if let Some(l) = self.library_recordings().filter(|l| *l != folder) {
            v.push(("library", l));
        }
        v.push(("folder", folder));
        v
    }

    /// The recordings in both places, newest first (§M.13), each with its `place`
    /// (`"library"` or `"folder"`), whether it has its waveform data (`peaks`), and its
    /// mix versions (`mixes`: `{"name", "store"}`, those with it and this desk's local
    /// ones, §M.36) and its edit lists (`edits`, the same, §M.37).
    pub fn recordings(&self) -> Vec<Value> {
        let mut all = Vec::new();
        for (place, dir) in self.recording_places() {
            for (t, mut v) in record::recordings_by_time(&dir) {
                v["place"] = json!(place);
                if let Some(name) = v["name"].as_str().map(str::to_owned) {
                    let local = self.local_versions(dir.join(&name));
                    let mixes = record::moves::listing(&dir.join(&name), Some(local.as_path()));
                    v["mixes"] = json!(mixes);
                    let edits = record::edit::listing(&dir.join(&name), Some(local.as_path()));
                    v["edits"] = json!(edits);
                }
                all.push((t, v));
            }
        }
        all.sort_by_key(|x| std::cmp::Reverse(x.0));
        all.into_iter().map(|(_, v)| v).collect()
    }

    /// Recording `name`'s folder (its folder name, as the recordings list it), wherever it
    /// is, the library's first.
    pub(in crate::engine) fn recording_dir(&self, name: &str) -> Result<PathBuf, String> {
        name_ok(name)?;
        self.recording_places()
            .into_iter()
            .map(|(_, d)| d.join(name))
            .find(|d| d.is_dir())
            .ok_or_else(|| format!("no recording {name:?}"))
    }

    /// A recording of the desk's own recordings folder that a desk left unfinished
    /// (killed: its growing mark stale): its tracks' headers put right to what the files
    /// hold and the mark removed ([`idn_library::recording::finish_abandoned`]), so a copy
    /// made of it later is read whole. Not on an offline desk (its folder may be a copy
    /// the Node keeps, whose mark is the Node's), and not in the library (its own look
    /// does it).
    pub(in crate::engine) fn finish_left(&self, dir: &Path) {
        if self.shared.cfg.offline
            || !dir.starts_with(self.folder_recordings())
            || !dir.join(idn_library::recording::LOCK).is_file()
            || record::made_here(dir)
        {
            return;
        }
        let name = dir.file_name().unwrap_or_default().to_string_lossy();
        match idn_library::recording::finish_abandoned(dir) {
            Ok(true) => idn_open_protocol::log::log(&format!(
                "mixer: recording {name:?} left unfinished by its desk: its tracks' headers put right"
            )),
            Ok(false) => {}
            Err(e) => idn_open_protocol::log::log(&format!(
                "mixer: recording {name:?} left unfinished by its desk: its tracks' headers not put right: {e}"
            )),
        }
    }

    /// The recordings' places a new recording isn't made in, `root` being the one it is.
    pub(super) fn other_places(&self, root: &Path) -> Vec<PathBuf> {
        self.recording_places()
            .into_iter()
            .map(|(_, d)| d)
            .filter(|d| d != root)
            .collect()
    }

    /// Takes the recording in `from` for a move (to `to`), a renaming or a deletion: held
    /// until dropped. Refused while another has it, and while an export of it runs or
    /// waits.
    fn take_away(&self, from: &Path, to: Option<&Path>) -> Result<Leaving, String> {
        let dirs: Vec<PathBuf> = std::iter::once(from).chain(to).map(Into::into).collect();
        let moving = self.shared.places.moving.clone();
        {
            let mut m = moving.lock_ok();
            if dirs.iter().any(|d| m.contains(d)) {
                return Err("busy: the recording is being moved".into());
            }
            m.extend(dirs.iter().cloned());
        }
        let held = Leaving { moving, dirs };
        // (Held first, then looked: an export asked for at this moment looks the other
        // way round, so one of the two is refused.)
        self.shared.render.not_wanted(from)?;
        Ok(held)
    }

    /// Refused while the recording in `dir` is being moved, renamed or deleted.
    pub(in crate::engine) fn not_moving(&self, dir: &Path) -> Result<(), String> {
        if self.shared.places.moving.lock_ok().contains(dir) {
            return Err("the recording is being moved".into());
        }
        Ok(())
    }

    /// Whether the recording in `dir` is being made: by this desk, or (its growing mark)
    /// by another.
    fn being_recorded(&self, dir: &Path) -> bool {
        self.shared
            .recorder
            .lock_ok()
            .as_ref()
            .is_some_and(|r| r.dir.as_path() == dir)
            || idn_library::recording::growing(dir)
    }

    /// Recording `recording`'s desk settings as it started (`end`: as it stopped), as a
    /// snapshot holds them.
    pub fn recording_desk(&self, recording: &str, end: bool) -> Result<Value, String> {
        let dir = self.recording_dir(recording)?;
        let (file, when) = if end {
            (record::DESK_END, "as it stopped")
        } else {
            (record::DESK, "as it started")
        };
        let b = match idn_common::fsutil::read_capped(&dir.join(file), DESK_MAX) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(format!("{recording:?} has no desk settings saved {when}"));
            }
            Err(e) => return Err(format!("{file}: {e}")),
        };
        serde_json::from_slice(&b).map_err(|e| format!("{file}: {e}"))
    }

    /// Recording `recording`'s desk settings (`end`: as it stopped) saved as snapshot
    /// `name`, as `snapshot_save` saves (a name taken is saved over); its IEM mixes and
    /// marks with `include_iem`.
    pub fn snapshot_from_recording(
        &self,
        recording: &str,
        name: &str,
        end: bool,
        include_iem: bool,
    ) -> Result<(), String> {
        let v = self.recording_desk(recording, end)?;
        let s: Settings =
            serde_json::from_value(v).map_err(|e| format!("its desk settings: {e}"))?;
        let name = name.trim();
        snapshots::check_new(&*self.shared.snapshots.lock_ok(), name, "snapshot")?;
        let (n, outputs) = self.shared.desk.lock_ok().shape();
        let s = snapshots::as_snapshot(s.normalised(n, outputs), include_iem);
        self.shared.snapshots.lock_ok().insert(name.to_owned(), s);
        self.save_snapshots()?;
        self.changed();
        Ok(())
    }

    /// Track `track`'s peaks (its number as the recording's `session.json` gives it: its
    /// channel) in recording `recording`, from sample `from` to `to`, a pair every `level`
    /// samples (default 4096): `{"rate", "level", "from", "frames", "growing", "min",
    /// "max"}`. Read while it records too; `frames` what its pairs cover until its desk
    /// finishes it (all that was written, when that desk stopped before it finished),
    /// `growing` while the recording is being made ([`record::being_made`]). With `edit`
    /// (§M.37), on the timeline of the recording's edit list of that name: made from the
    /// recorded peaks by region, with their gain and fades (nothing written; `frames` the
    /// timeline's length; also `"edit"` and `"edit_rev"`); refused when the recording has
    /// no list of that name.
    pub fn peaks(
        &self,
        recording: &str,
        track: usize,
        level: Option<u32>,
        from: Option<u64>,
        to: Option<u64>,
        edit: Option<&str>,
    ) -> Result<Value, String> {
        let dir = self.recording_dir(recording)?;
        let files = record::track_files(&dir).map_err(|e| e.to_string())?;
        let (_, file) = files
            .into_iter()
            .find(|(n, _)| *n == track)
            .ok_or_else(|| format!("no track {track} in {recording:?}"))?;
        let path = peaks::path_for(&file);
        if !path.is_file() {
            return Err("no peaks: peaks_make makes them".into());
        }
        if let Some(name) = edit {
            return self.peaks_edited(&dir, recording, track, &path, (level, from, to), name);
        }
        let r = peaks::read(&path, level.unwrap_or(PEAKS_LEVEL), from.unwrap_or(0), to)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "rate": r.rate,
            "level": r.level,
            "from": r.from,
            "frames": r.frames,
            "growing": r.growing && record::being_made(&dir),
            "min": r.min,
            "max": r.max,
        }))
    }

    /// [`Console::peaks`] on the timeline of the edit list `name` of the recording in
    /// `dir`, of the track `track` whose recorded peaks are in `path`.
    fn peaks_edited(
        &self,
        dir: &Path,
        recording: &str,
        track: usize,
        path: &Path,
        (level, from, to): (Option<u32>, Option<u64>, Option<u64>),
        name: &str,
    ) -> Result<Value, String> {
        use crate::engine::edit::EditAsked;
        use crate::record::edit::{Lane, peaks::lane_peaks};
        let through = self
            .edit_through(dir, recording, EditAsked::Named(name))?
            .ok_or_else(|| format!("edit: {recording} has no edit list {name}"))?;
        let mut s = record::Session::open_now(dir).map_err(|e| format!("{recording}: {e}"))?;
        let number = u32::try_from(track).map_err(|_| format!("no track {track}"))?;
        let n = s
            .lanes()
            .into_iter()
            .find(|(k, _)| *k == number)
            .map_or(0, |(_, n)| n);
        s.set_plan(Some(through.plan.clone()));
        let frames = s.frames;
        // (As the recorded peaks are read: a multiple of theirs, from a multiple of it.)
        let base = u64::from(peaks::BASE);
        let level = u64::from(level.unwrap_or(PEAKS_LEVEL))
            .max(base)
            .div_ceil(base)
            * base;
        let from = from.unwrap_or(0) / level * level;
        let end = to.map_or(frames, |t| t.min(frames));
        let pairs = usize::try_from(end.div_ceil(level).saturating_sub(from / level))
            .unwrap_or(peaks::PAIRS_MAX)
            .min(peaks::PAIRS_MAX);
        let level32 = u32::try_from(level).map_err(|_| "level: too large".to_owned())?;
        let (min, max) = lane_peaks(
            &through.plan,
            Lane::Track(number),
            n,
            frames,
            level,
            from,
            pairs,
            &mut |a, b| peaks::read(path, level32, a, Some(b)),
        )
        .map_err(|e| e.to_string())?;
        Ok(json!({
            "rate": s.rate,
            "level": level,
            "from": from,
            "frames": frames,
            "growing": record::being_made(dir),
            "min": min,
            "max": max,
            "edit": through.list.edit,
            "edit_rev": through.list.rev,
        }))
    }

    /// Makes the peaks of recording `recording`'s tracks that have none (one that came
    /// without them), in the background: `peaks_done` or `peaks_failed` when it ends. One
    /// at a time; refused for a recording being made (its peaks are written as it records).
    pub fn peaks_make(&self, recording: &str) -> Result<(), String> {
        let dir = self.recording_dir(recording)?;
        if self.being_recorded(&dir) {
            return Err("the recording is being made: its peaks are written as it records".into());
        }
        self.not_moving(&dir)?;
        let tracks = record::track_files(&dir).map_err(|e| e.to_string())?;
        if tracks.is_empty() {
            return Err(format!("{recording:?} has no tracks"));
        }
        let job = self.shared.places.peaks_job.clone();
        {
            let mut j = job.lock_ok();
            if j.is_some() {
                return Err("busy: peaks are being made for another recording".into());
            }
            *j = Some(dir);
        }
        let (events, name) = (self.shared.events.clone(), recording.to_owned());
        let slot = job.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-mixer-peaks".into())
            .spawn(move || {
                let made = {
                    let _done = OnDrop(|| *slot.lock_ok() = None);
                    let cancel = std::sync::atomic::AtomicBool::new(false);
                    tracks
                        .iter()
                        .map(|(_, f)| (f, peaks::path_for(f)))
                        .filter(|(_, p)| !p.is_file())
                        .try_for_each(|(f, p)| {
                            peaks::make(f, &p, &cancel).map_err(|e| {
                                let file = f.file_name().unwrap_or_default().to_string_lossy();
                                format!("{file}: {e}")
                            })
                        })
                };
                events.put(match made {
                    Ok(()) => idn_web::problems::event(
                        "peaks_done",
                        "info",
                        &format!("Waveform data made for {name}"),
                        json!({"recording": name}),
                    ),
                    Err(e) => idn_web::problems::event(
                        "peaks_failed",
                        "warning",
                        &format!("Waveform data for {name} not made: {e}"),
                        json!({"recording": name, "error": e}),
                    ),
                });
            });
        if let Err(e) = spawned {
            *job.lock_ok() = None;
            return Err(e.to_string());
        }
        Ok(())
    }

    /// Moves finished recording `recording` to `to` (`"library"` or `"folder"`), in the
    /// background: `recording_moved` or `recording_move_failed` when it ends. It is in the
    /// new place whole or not at all ([`record::moving`]). Refused while it records, plays
    /// in the soundcheck, has its peaks made, or an export of it runs or waits, and when
    /// `to` has a recording of that name. (This desk's local mix versions of it stay
    /// with it: they are kept by its id, or its folder's name, which the move keeps.)
    pub fn recording_move(&self, recording: &str, to: &str) -> Result<(), String> {
        name_ok(recording)?;
        let library = || {
            self.library_recordings()
                .ok_or("this machine has no media library")
        };
        let (from_base, to_base) = match to {
            "library" => (self.folder_recordings(), library()?),
            "folder" => (library()?, self.folder_recordings()),
            _ => return Err("to: \"library\" or \"folder\"".into()),
        };
        let (from, target) = (from_base.join(recording), to_base.join(recording));
        if from == target || !from.is_dir() {
            return Err(format!("no recording {recording:?} to move to the {to}"));
        }
        if target.exists() {
            return Err(format!("the {to} has a recording {recording:?} already"));
        }
        if self.being_recorded(&from) {
            return Err("the recording is being made (stop the recording first)".into());
        }
        let playing = self
            .shared
            .soundcheck
            .lock_ok()
            .as_ref()
            .is_some_and(|sc| sc.name == recording);
        if playing {
            return Err(
                "the recording is loaded in the soundcheck (soundcheck with no name ends it)"
                    .into(),
            );
        }
        if self.shared.places.peaks_job.lock_ok().as_ref() == Some(&from) {
            return Err("busy: its peaks are being made".into());
        }
        let held = self.take_away(&from, Some(&target))?;
        let (events, name, to) = (
            self.shared.events.clone(),
            recording.to_owned(),
            to.to_owned(),
        );
        // (Not started, it lets go of the recording as the closure goes.)
        std::thread::Builder::new()
            .name("idn-mixer-move".into())
            .spawn(move || {
                let moved = record::moving::move_dir(&from, &target);
                drop(held);
                events.put(match moved {
                    Ok(()) => idn_web::problems::event(
                        "recording_moved",
                        "info",
                        &format!("{name} moved to the {to}"),
                        json!({"recording": name, "to": to}),
                    ),
                    Err(e) => idn_web::problems::event(
                        "recording_move_failed",
                        "warning",
                        &format!("{name} not moved to the {to}: {e}"),
                        json!({"recording": name, "to": to, "error": e.to_string()}),
                    ),
                });
            })
            .map(drop)
            .map_err(|e| e.to_string())
    }

    /// Finished recording `recording` of the desk's own folder, with nothing using it:
    /// its folder, taken for a renaming or a deletion until what comes with it is dropped.
    /// Refused for one in the library (an item of the library: renamed and deleted there),
    /// while it is being made, loaded in the soundcheck, moved, or has its peaks made, and
    /// while an export of it runs or waits.
    fn own_idle(&self, recording: &str) -> Result<(PathBuf, Leaving), String> {
        name_ok(recording)?;
        let dir = self.folder_recordings().join(recording);
        if !dir.is_dir() {
            let library = self
                .library_recordings()
                .is_some_and(|l| l.join(recording).is_dir());
            return Err(if library {
                format!(
                    "{recording:?} is in the library: an item of the library, renamed and \
                     deleted there"
                )
            } else {
                format!("no recording {recording:?}")
            });
        }
        if self.being_recorded(&dir) {
            return Err("the recording is being made (stop the recording first)".into());
        }
        let playing = self
            .shared
            .soundcheck
            .lock_ok()
            .as_ref()
            .is_some_and(|sc| sc.name == recording);
        if playing {
            return Err(
                "the recording is loaded in the soundcheck (soundcheck with no name ends it)"
                    .into(),
            );
        }
        if self.shared.places.peaks_job.lock_ok().as_ref() == Some(&dir) {
            return Err("busy: its peaks are being made".into());
        }
        let held = self.take_away(&dir, None)?;
        Ok((dir, held))
    }

    /// Renames finished recording `recording` of the desk's own folder to `name` (its
    /// folder's name: what the recordings list); this desk's local mix versions of it stay
    /// with it (§M.36: they are kept by its id; those of a recording without one, kept by
    /// its folder's name, are renamed too). Refused as [`Console::recording_delete`] is,
    /// when either place has a recording `name`, and when versions to be renamed find some
    /// under `name` already (of a recording gone).
    pub fn recording_rename(&self, recording: &str, name: &str) -> Result<(), String> {
        let (dir, _held) = self.own_idle(recording)?;
        if name_ok(name).is_err() || name.trim() != name || name.len() > 200 {
            return Err(
                "name: a folder name (no / \\ : or leading dot, no space at its ends, at \
                 most 200 bytes)"
                    .into(),
            );
        }
        if self
            .recording_places()
            .iter()
            .any(|(_, d)| d.join(name).exists())
        {
            return Err(format!("there is a recording {name:?} already"));
        }
        let to = dir.with_file_name(name);
        let (local, local_to) = (self.local_versions(&dir), self.local_versions(&to));
        let versions = record::id_of(&dir).is_none() && local.is_dir();
        if versions && local_to.exists() {
            return Err(format!(
                "this desk keeps mix versions of a recording {name:?} that is gone ({}): \
                 move them away first",
                local_to.display()
            ));
        }
        if versions {
            std::fs::rename(&local, &local_to)
                .map_err(|e| format!("its local mix versions: {e}"))?;
        }
        if let Err(e) = std::fs::rename(&dir, &to) {
            if versions {
                let _ = std::fs::rename(&local_to, &local);
            }
            return Err(e.to_string());
        }
        self.bump();
        Ok(())
    }

    /// Deletes finished recording `recording` of the desk's own folder, for good, and
    /// this desk's local mix versions of it (§M.36). Refused for one in the library
    /// (deleted there, into its trash), while it is being made, loaded in the soundcheck,
    /// moved, or has its peaks made, and while an export of it runs or waits.
    pub fn recording_delete(&self, recording: &str) -> Result<(), String> {
        let (dir, _held) = self.own_idle(recording)?;
        // (Looked up while its id can be read. A copy of the recording, made by hand, has
        // the same id and so the same versions: they stay for it.)
        let local = self.local_versions(&dir);
        let copied = self.same_versions(&dir, &local);
        let deleted = record::moving::delete_dir(&dir).map_err(|e| e.to_string());
        self.bump();
        if dir.exists() || copied {
            return deleted;
        }
        // (Out of the recordings, whether or not all of its folder could be removed.)
        match std::fs::remove_dir_all(local) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                deleted.and(Err(format!("its local mix versions: {e}")))
            }
            _ => deleted,
        }
    }

    /// Whether another recording than the one in `dir` has its local versions in `local`.
    fn same_versions(&self, dir: &Path, local: &Path) -> bool {
        local.is_dir()
            && self.recording_places().into_iter().any(|(_, place)| {
                std::fs::read_dir(place)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .any(|d| d != dir && d.is_dir() && self.local_versions(&d) == local)
            })
    }

    /// A recording command by name and JSON body (`POST /api/v1/<cmd>`): its answer
    /// (`{"desk"}` for `recording_desk`, else `{}`).
    pub(in crate::engine) fn recording_command(
        &self,
        cmd: &str,
        v: &Value,
    ) -> Result<Value, String> {
        let recording = v["recording"].as_str().unwrap_or("");
        let end = v["end"].as_bool().unwrap_or(false);
        match cmd {
            "recording_desk" => self
                .recording_desk(recording, end)
                .map(|d| json!({ "desk": d })),
            "snapshot_from_recording" => self
                .snapshot_from_recording(
                    recording,
                    v["name"].as_str().unwrap_or(""),
                    end,
                    v["include_iem"].as_bool().unwrap_or(false),
                )
                .map(|()| json!({})),
            "peaks_make" => self.peaks_make(recording).map(|()| json!({})),
            "recording_move" => self
                .recording_move(recording, v["to"].as_str().unwrap_or(""))
                .map(|()| json!({})),
            "recording_rename" => self
                .recording_rename(recording, v["name"].as_str().unwrap_or(""))
                .map(|()| json!({})),
            "recording_delete" => self.recording_delete(recording).map(|()| json!({})),
            other => Err(format!("{other}: not a recording command")),
        }
    }

    /// `recording_desk` run for `who`, answered with the settings and written in the
    /// audit; `None` for another command.
    pub(in crate::engine) fn recording_answer_as(
        &self,
        who: &idn_web::Who,
        cmd: &str,
        v: &Value,
    ) -> Option<Result<Value, String>> {
        if cmd != "recording_desk" {
            return None;
        }
        let done = self
            .permits(who, cmd, v)
            .and_then(|()| typed::parse(cmd, v).map(|_| ()))
            .and_then(|()| self.recording_command(cmd, v));
        self.audit
            .record(who, cmd, v, done.as_ref().err().map(String::as_str));
        Some(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The Node is told where this desk's recordings really are, not where a desk's
    /// usually are.
    #[test]
    fn the_desk_says_its_own_folders() {
        let c = ConsoleConfig {
            state_dir: Some("/srv/desk".into()),
            ..Default::default()
        };
        let of = |c: &ConsoleConfig| -> Vec<(String, PathBuf)> {
            let own = own_folders(c);
            assert!(own[0].leave_out.iter().any(|r| r == "edit.*.lock"));
            own.into_iter().map(|f| (f.name, f.path)).collect()
        };
        let settings = Path::new("/srv/desk").join(idn_common::fsutil::SETTINGS_BACKUPS);
        assert_eq!(
            of(&c),
            [
                (
                    "recordings-desk".to_owned(),
                    Path::new("/srv/desk").join("recordings")
                ),
                ("settings-desk".to_owned(), settings),
            ]
        );
        let c = ConsoleConfig {
            recordings: Some("/mnt/takes".into()),
            ..Default::default()
        };
        assert_eq!(
            of(&c),
            [("recordings-desk".to_owned(), PathBuf::from("/mnt/takes"))]
        );
    }
}
