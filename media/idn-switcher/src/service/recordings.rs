//! Where recordings go: the media library on this machine (under its `Recordings`), or the
//! switcher's own folder. One in the library is marked as still being written for as long
//! as it is ([`idn_library::recording::mark_file_growing`]).

use super::state_schema::{RecordingSettings, TIME_OF_DAY, UTC};
use super::*;
use idn_library::recording as lib;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};

/// The values of the setting `recordings_place`.
const LIBRARY: &str = "library";
const FOLDER: &str = "folder";
/// How often a mark is said again (well within what makes one old:
/// [`idn_library::recording::STALE`]).
const MARK_EVERY: Duration = Duration::from_secs(15);
/// How long the library's disk is waited for before a recording goes in the switcher's own
/// folder: a share whose server is gone answers nothing, for good or for minutes.
const LIBRARY_WAIT: Duration = Duration::from_secs(3);
/// The most recordings listed, and how deep in the folders they are looked for.
const LISTED_MAX: usize = 5000;
const DEEP: usize = 8;

/// The library on this machine and whether recordings go in it.
#[derive(Default)]
pub(super) struct Places {
    /// The library's folder: given by the host, or as the Node last said, taking files.
    library: Option<PathBuf>,
    /// The host gave it: the Node isn't asked.
    given: bool,
    /// The one a host gave couldn't be written in when last tried: recordings go in the
    /// switcher's folder. (It stays `library`: what is in it is still listed.)
    unwritable: bool,
    /// It didn't answer within [`LIBRARY_WAIT`] when last asked: nothing of it is looked at
    /// for a new recording.
    silent: bool,
    /// `recordings_place` is `folder`.
    own_only: bool,
    /// Where the disk of the switcher's own folder was when last looked at.
    seen: Arc<lib::FolderSeen>,
}

impl Places {
    /// None known yet; where the disk of the switcher's own folder is, kept in `file` for one
    /// that is away as the switcher starts.
    pub(super) fn kept_in(file: PathBuf) -> Places {
        Places {
            seen: Arc::new(lib::FolderSeen::kept_in(file)),
            ..Places::default()
        }
    }
}

/// The mark of a recording being written in the library; taken away when this is dropped.
#[derive(Debug)]
pub(super) struct Mark {
    file: PathBuf,
    said: Instant,
}

impl Mark {
    fn new(file: PathBuf) -> std::io::Result<Mark> {
        lib::mark_file_growing(&file)?;
        let said = Instant::now();
        Ok(Mark { file, said })
    }

    /// Its file, when it is time to say it again.
    #[cfg(feature = "ffmpeg")]
    fn due(&mut self) -> Option<PathBuf> {
        (self.said.elapsed() >= MARK_EVERY).then(|| {
            self.said = Instant::now();
            self.file.clone()
        })
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        if let Err(e) = lib::clear_file_growing(&self.file) {
            idn_open_protocol::log::log(&format!(
                "switcher: the mark of recording {}: {e}",
                self.file.display()
            ));
        }
    }
}

/// The one look at the library under way: at a time only one, as each may hang.
#[derive(Default)]
pub(super) struct Look {
    now: Arc<UnderWay<()>>,
    /// The last one was given up; it may be under way still.
    late: AtomicBool,
}

impl Look {
    /// What `look` answers, on a thread of its own, within `most`; `None` when it didn't (or
    /// the one before still hasn't).
    fn within<T: Send + 'static>(
        &self,
        most: Duration,
        look: impl FnOnce() -> T + Send + 'static,
    ) -> Option<T> {
        let until = Instant::now() + most;
        let turn = match self.late.load(Ordering::Relaxed) {
            true => self.now.begin(()),
            false => self.now.wait((), 1, &|| Instant::now() >= until),
        }?;
        self.late.store(false, Ordering::Relaxed);
        let (tx, rx) = channel();
        let started = std::thread::Builder::new()
            .name("idn-switcher-library".into())
            .spawn(move || {
                let _turn = turn;
                let _ = tx.send(look());
            });
        let said = started.ok().and_then(|_| {
            let left = until.saturating_duration_since(Instant::now());
            rx.recv_timeout(left).ok()
        });
        self.late.store(said.is_none(), Ordering::Relaxed);
        said
    }
}

/// The marks of the recordings under way, said and taken away on a thread of its own, one
/// after another in the order given: the disk they are on may hang, and what looks after
/// the streams doesn't wait for it. (It did: every stream's events stopped with it.) The
/// thread holds nothing of the service, and ends once this is dropped.
#[derive(Default)]
pub(super) struct Marks {
    to: Mutex<Option<Sender<MarkWork>>>,
    /// The files whose mark is still to be said: none is queued twice.
    queued: Arc<Mutex<BTreeSet<PathBuf>>>,
}

enum MarkWork {
    Say(PathBuf),
    Clear(Mark),
    /// Answers once all before it is done.
    Tell(Sender<()>),
}

fn mark_all(from: &Receiver<MarkWork>, queued: &Mutex<BTreeSet<PathBuf>>) {
    for work in from {
        match work {
            MarkWork::Say(file) => {
                // (A disk full for now: said again the next time.)
                let _ = lib::mark_file_growing(&file);
                queued.lock_ok().remove(&file);
            }
            MarkWork::Clear(mark) => drop(mark),
            MarkWork::Tell(done) => {
                let _ = done.send(());
            }
        }
    }
}

impl Marks {
    /// Gives its thread `work`, started when there is none.
    fn give(&self, work: MarkWork) {
        let mut to = self.to.lock_ok();
        if to.is_none() {
            let (tx, rx) = channel();
            let queued = self.queued.clone();
            let started = std::thread::Builder::new()
                .name("idn-switcher-marks".into())
                .spawn(move || mark_all(&rx, &queued));
            // (No thread to be had: tried again with the next; a mark dropped here goes.)
            *to = started.ok().map(|_| tx);
        }
        if let Some(tx) = &*to {
            let _ = tx.send(work);
        } else if let MarkWork::Say(file) = work {
            self.queued.lock_ok().remove(&file);
        }
    }

    fn say(&self, file: PathBuf) {
        if self.queued.lock_ok().insert(file.clone()) {
            self.give(MarkWork::Say(file));
        }
    }

    pub(super) fn clear(&self, mark: Mark) {
        self.give(MarkWork::Clear(mark));
    }

    /// Whether all given until now is done within `limit`.
    pub(super) fn finish(&self, limit: Duration) -> bool {
        if self.to.lock_ok().is_none() {
            return true;
        }
        let (tx, rx) = channel();
        self.give(MarkWork::Tell(tx));
        rx.recv_timeout(limit).is_ok()
    }
}

/// A recording started: its first file and which place that is in.
pub(super) struct Recorded {
    file: PathBuf,
    pub(super) place: Option<&'static str>,
    pub(super) mark: Option<Mark>,
    /// Nothing more is written to it.
    ended: bool,
}

impl Streams {
    /// The library's folder as it is now, when this program can write recordings in it: the
    /// one a host gave, else the one the Node says (one that doesn't answer: as it last
    /// said). A disk that doesn't answer is waited for [`LIBRARY_WAIT`], and is as one that
    /// can't be written in until it does.
    pub(super) fn learn_library(&self) -> Option<PathBuf> {
        let (known, given) = {
            let p = self.places.lock_ok();
            (p.library.clone(), p.given)
        };
        let (node, last) = (self.node.get().filter(|_| !given).cloned(), known.clone());
        if node.is_none() && last.is_none() {
            return None;
        }
        let found = self.look.within(LIBRARY_WAIT, move || {
            let now = match node {
                Some(n) => lib::node_library(&n).unwrap_or(last),
                None => last,
            };
            now.filter(|root| match lib::can_record_in(root) {
                Ok(()) => true,
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "switcher: the library's {}: {e}: recordings go in the switcher's folder",
                        root.join(lib::FOLDER).display()
                    ));
                    false
                }
            })
        });
        let silent = found.is_none();
        if silent {
            idn_open_protocol::log::log(&format!(
                "switcher: the library didn't answer within {} s: recordings go in the switcher's folder",
                LIBRARY_WAIT.as_secs()
            ));
        }
        let usable = found.flatten();
        // (One a host gave stays: its disk may be back for the next recording. So does one
        // that didn't answer.)
        let unwritable = given && usable.is_none();
        let moved = {
            let mut p = self.places.lock_ok();
            let was = (p.unwritable, p.silent);
            (p.unwritable, p.silent) = (unwritable, silent);
            was != (unwritable, silent)
        };
        if moved {
            *self.version.lock_ok() += 1;
        }
        if !given && !silent && usable != known {
            self.places.lock_ok().library.clone_from(&usable);
            *self.version.lock_ok() += 1;
        }
        usable
    }

    /// The switcher's own folder for recordings: without a home for one, its own files'.
    fn own_recordings(&self) -> PathBuf {
        self.recordings
            .clone()
            .unwrap_or_else(|| self.own_files.clone())
    }

    /// Refused while the disk of the switcher's own folder isn't there: nothing is mounted
    /// where it was at the last look, in this run or an earlier one, and the folder is empty.
    pub(super) fn own_there(&self) -> Result<(), String> {
        let seen = self.places.lock_ok().seen.clone();
        seen.check(&self.own_recordings())
            .map_err(|e| e.to_string())
    }

    /// Refused while the disk of the place that recording `f` goes in isn't there: before,
    /// it was made in the empty mount point, hidden once the disk was back.
    #[cfg(feature = "ffmpeg")]
    fn place_there(&self, f: &str, base: &Path) -> Result<(), String> {
        let file = Path::new(f.trim());
        let within = |dir: &Path| file.starts_with(dir) || !file.is_absolute() && base == dir;
        let library = self.places.lock_ok().library.clone();
        if let Some(root) = library.filter(|l| within(l) || within(&l.join(lib::FOLDER))) {
            return lib::library_there(&root).map_err(|e| e.to_string());
        }
        if within(&self.own_recordings()) {
            return self.own_there();
        }
        Ok(())
    }

    /// The setting `recordings_place`.
    pub(super) fn recordings_place(&self) -> &'static str {
        if self.places.lock_ok().own_only {
            FOLDER
        } else {
            LIBRARY
        }
    }

    /// The folder the next recording goes in, as known now (nobody is asked).
    pub(super) fn recordings_dir(&self) -> PathBuf {
        let p = self.places.lock_ok();
        let usable = !p.own_only && !p.unwritable && !p.silent;
        match p.library.as_ref().filter(|_| usable) {
            Some(root) => root.join(lib::FOLDER),
            None => self.own_recordings(),
        }
    }

    /// Each place recordings are looked for in, the library's first.
    fn recording_places(&self) -> Vec<(&'static str, PathBuf)> {
        let library = self.places.lock_ok().library.clone();
        library
            .map(|root| (LIBRARY, root.join(lib::FOLDER)))
            .into_iter()
            .chain([(FOLDER, self.own_recordings())])
            .collect()
    }

    /// The file `f` of a recording about to start ([`recording_path`]), in the place
    /// recordings go; marked as being written when that is the library's. Refused while its
    /// disk isn't there.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn new_recording(&self, f: &str) -> Result<NewFile, String> {
        let library = match self.recordings_place() {
            LIBRARY => self.learn_library(),
            _ => {
                // (A path in it may be given all the same: whether it answers by now.)
                if self.places.lock_ok().silent {
                    self.learn_library();
                }
                None
            }
        };
        let base = library.map_or_else(|| self.own_recordings(), |root| root.join(lib::FOLDER));
        // (Nothing is looked at on a disk that doesn't answer.)
        let away = {
            let p = self.places.lock_ok();
            p.library.clone().filter(|_| p.silent)
        };
        let on_it = |p: &Path| away.as_ref().is_some_and(|l| p.starts_with(l));
        if on_it(Path::new(f.trim())) {
            return Err(format!("{f}: the media library's disk doesn't answer"));
        }
        self.place_there(f, &base)?;
        let mut roots = self.roots();
        roots.retain(|r| !on_it(r));
        let mut made = recording_path(f, &base, &roots)?;
        let Some((LIBRARY, dir)) = self.place_of(made.path()) else {
            return Ok(made);
        };
        let mut above = made.path().ancestors().skip(1);
        if above.any(|a| a.starts_with(&dir) && a != dir && lib::is_recording(a)) {
            return Err(format!("{f}: in the folder of a sound desk's recording"));
        }
        let mark = Mark::new(made.path().to_path_buf()).map_err(|e| format!("{f}: {e}"))?;
        made.mark = Some(mark);
        Ok(made)
    }

    /// Which place `file` is in, and that place's folder, links followed.
    fn place_of(&self, file: &Path) -> Option<(&'static str, PathBuf)> {
        let silent = self.places.lock_ok().silent;
        self.recording_places()
            .into_iter()
            .filter(|(place, _)| !silent || *place != LIBRARY)
            .filter_map(|(place, dir)| Some((place, dir.canonicalize().ok()?)))
            .find(|(_, dir)| file.starts_with(dir))
    }

    /// Recording `id` runs, into `made`: its file is kept, and where it is goes into the
    /// answer `reply` (`file`, `place`).
    #[cfg(feature = "ffmpeg")]
    pub(super) fn keep_recording(&self, id: u64, mut made: NewFile, reply: &mut Value) {
        let mark = made.mark.take();
        let file = made.keep();
        let place = self.place_of(&file).map(|(place, _)| place);
        reply["file"] = json!(file.to_string_lossy());
        reply["place"] = json!(place);
        let r = Recorded {
            file,
            place,
            mark,
            ended: false,
        };
        self.recorded.lock_ok().insert(id, r);
        // (Looked at with a recording in it: told by when its disk goes.)
        let _ = self.own_there();
    }

    /// The marks of the recordings under way said again; those whose files are finished, or
    /// that stopped for good, taken away.
    #[cfg(feature = "ffmpeg")]
    pub(super) fn keep_marks(
        &self,
        ds: &[(
            idn_ffmpeg::gateway::DestinationStatus,
            Option<u32>,
            Option<u32>,
        )],
    ) {
        use idn_ffmpeg::gateway::State;
        // (Which of the stopped ones is still being finished isn't said: all wait for it.)
        let finishing = self.gateways().iter().any(|g| g.finishing() > 0);
        let (mut done, mut due) = (Vec::new(), Vec::new());
        {
            let mut recorded = self.recorded.lock_ok();
            for (id, r) in recorded.iter_mut() {
                let state = ds.iter().find(|d| d.0.id == *id).map(|d| &d.0.state);
                r.ended = match state {
                    Some(State::Failed(_) | State::Done) => true,
                    Some(_) => false,
                    None => !finishing,
                };
                if r.ended {
                    done.extend(r.mark.take());
                } else {
                    due.extend(r.mark.as_mut().and_then(Mark::due));
                }
            }
            recorded.retain(|id, r| !r.ended || ds.iter().any(|d| d.0.id == *id));
        }
        for file in due {
            self.marks.say(file);
        }
        for mark in done {
            self.marks.clear(mark);
        }
    }
}

/// The videos in `dir`, by their path in it, into `out`: not those hidden, nor in a sound
/// desk's recording; links not followed.
fn videos(dir: &Path, at: &str, left: usize, out: &mut Vec<(String, std::fs::Metadata)>) {
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (Ok(name), Ok(m)) = (e.file_name().into_string(), e.metadata()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if m.is_dir() && left > 0 && !lib::is_recording(&e.path()) {
            videos(&e.path(), &format!("{at}{name}/"), left - 1, out);
        } else if m.is_file()
            && Path::new(&name)
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("mp4") || x.eq_ignore_ascii_case("mkv"))
        {
            out.push((format!("{at}{name}"), m));
        }
    }
}

impl Service {
    /// The media library's folder on this machine, for a program that hosts the library
    /// itself: recordings go under its `Recordings` (unless `recordings_place` is
    /// `folder`). `None`: the machine's Node is asked, as without this call.
    pub fn use_library(&self, library: Option<PathBuf>) {
        {
            let mut p = self.streams.places.lock_ok();
            p.given = library.is_some();
            p.library = library.map(|l| std::path::absolute(&l).unwrap_or(l));
        }
        self.streams.learn_library();
        *self.streams.version.lock_ok() += 1;
    }

    /// The recordings (.mp4, .mkv) in the library's `Recordings` and in the switcher's own
    /// folder, the library's first, each place's newest first: `[{"name", "place", "file",
    /// "bytes", "modified", "growing"}]`; `name` is its path in its place, `growing` whether
    /// it is still being written.
    pub fn recordings(&self) -> Vec<Value> {
        let under_way: Vec<PathBuf> = {
            let r = self.streams.recorded.lock_ok();
            r.values()
                .filter(|r| !r.ended)
                .map(|r| r.file.clone())
                .collect()
        };
        let mut all = Vec::new();
        let _ = self.streams.own_there();
        for (place, dir) in self.streams.recording_places() {
            let dir = dir.canonicalize().unwrap_or(dir);
            let mut found = Vec::new();
            videos(&dir, "", DEEP, &mut found);
            let at = |m: &std::fs::Metadata| {
                m.modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs())
            };
            found.sort_by(|a, b| at(&b.1).cmp(&at(&a.1)).then_with(|| a.0.cmp(&b.0)));
            all.extend(found.into_iter().map(|(name, m)| {
                let file = dir.join(&name);
                let growing = under_way.contains(&file) || lib::file_growing(&file);
                json!({"name": name, "place": place, "file": file.to_string_lossy(),
                    "bytes": m.len(), "modified": at(&m), "growing": growing})
            }));
        }
        all.truncate(LISTED_MAX);
        all
    }

    /// The file of the recording `name` (its path in its place), looked for in the
    /// library's `Recordings` first, then in the switcher's own folder.
    pub fn recording_file(&self, name: &str) -> Option<PathBuf> {
        self.streams
            .recording_places()
            .into_iter()
            .find_map(|(_, dir)| {
                idn_common::fsutil::file_inside(
                    std::slice::from_ref(&dir),
                    Path::new(name),
                    Some(&dir),
                )
            })
    }

    /// Where recordings go from the next one on, and how they are made:
    /// {"recordings_place": "library"|"folder", "timecode": "time_of_day"|"utc",
    /// "iso_gives_way", "iso_gives_way_after_s", "iso_back_after_s", "own_encoder", "start_again",
    /// "back_on_air"}, each if given. One under way stays where it is.
    pub(super) fn cmd_recordings(&self, v: &Value) -> Result<Value, String> {
        let own_only = match &v["recordings_place"] {
            Value::Null => None,
            p if p == LIBRARY => Some(false),
            p if p == FOLDER => Some(true),
            _ => return Err("recordings_place: \"library\" or \"folder\"".into()),
        };
        // (All checked before any is set.)
        let was = self.streams.settings.lock_ok().clone();
        let new = settings_in(was.clone(), v)?;
        if own_only.is_none() && !SETTINGS.iter().any(|k| !v[*k].is_null()) {
            return Err(format!(
                "recordings: give recordings_place, {}",
                SETTINGS.join(" or ")
            ));
        }
        if let Some(own_only) = own_only {
            self.streams.places.lock_ok().own_only = own_only;
        }
        if new != was {
            self.streams.set_recording_settings(new);
        }
        self.save_recordings();
        *self.streams.version.lock_ok() += 1;
        Ok(json!({"recordings_place": self.streams.recordings_place(),
            "recordings_dir": self.streams.recordings_dir().to_string_lossy(),
            "recordings": *self.streams.settings.lock_ok()}))
    }

    /// Keeps where recordings go and how they are made in the state directory
    /// (`recordings.json`).
    pub(super) fn save_recordings(&self) {
        let saving = self.store.saving();
        let mut v = json!(*self.streams.settings.lock_ok());
        v["recordings_place"] = json!(self.streams.recordings_place());
        saving.keep(RECORDINGS_FILE, &v);
    }

    /// Brings those settings back.
    pub(super) fn restore_recordings(&self) {
        if let Some(v) = self.store.value(RECORDINGS_FILE) {
            self.give_recordings(&v);
        }
    }

    /// Takes the recordings' settings `v`, as saved.
    pub(super) fn give_recordings(&self, v: &Value) {
        self.streams.places.lock_ok().own_only = v["recordings_place"] == FOLDER;
        // (One that can't be: the defaults.)
        let set = settings_in(RecordingSettings::default(), v).unwrap_or_default();
        self.streams.set_recording_settings(set);
    }
}

/// The keys of the `recordings` command that say how recordings are made.
const SETTINGS: &[&str] = &[
    "timecode",
    "iso_gives_way",
    "iso_gives_way_after_s",
    "iso_back_after_s",
    "own_encoder",
    "start_again",
    "back_on_air",
];

/// The settings `set` with those `v` gives.
fn settings_in(mut set: RecordingSettings, v: &Value) -> Result<RecordingSettings, String> {
    match &v["timecode"] {
        Value::Null => {}
        t if t == TIME_OF_DAY => set.timecode = TIME_OF_DAY.into(),
        t if t == UTC => set.timecode = UTC.into(),
        _ => return Err("timecode: \"time_of_day\" or \"utc\"".into()),
    }
    if !v["iso_gives_way"].is_null() {
        let on = v["iso_gives_way"].as_bool();
        set.iso_gives_way = on.ok_or("iso_gives_way: true or false")?;
    }
    if !v["own_encoder"].is_null() {
        let own = v["own_encoder"].as_bool();
        set.own_encoder = Some(own.ok_or("own_encoder: true or false")?);
    }
    if !v["start_again"].is_null() {
        let on = v["start_again"].as_bool();
        set.start_again = on.ok_or("start_again: true or false")?;
    }
    if !v["back_on_air"].is_null() {
        let on = v["back_on_air"].as_bool();
        set.back_on_air = on.ok_or("back_on_air: true or false")?;
    }
    let seconds = |key: &str, least: f64, most: f64, was: f64| match &v[key] {
        Value::Null => Ok(was),
        x => x
            .as_f64()
            .filter(|s| (least..=most).contains(s))
            .ok_or_else(|| format!("{key}: {least} to {most} seconds")),
    };
    set.iso_gives_way_after_s = seconds(
        "iso_gives_way_after_s",
        0.0,
        60.0,
        set.iso_gives_way_after_s,
    )?;
    set.iso_back_after_s = seconds("iso_back_after_s", 1.0, 3600.0, set.iso_back_after_s)?;
    Ok(set)
}

impl Streams {
    /// How recordings are made, from the next one on.
    fn set_recording_settings(&self, set: RecordingSettings) {
        #[cfg(feature = "ffmpeg")]
        {
            use idn_ffmpeg::gateway::TimecodeBase;
            self.starts.set_base(match set.timecode.as_str() {
                UTC => TimecodeBase::Utc,
                _ => TimecodeBase::TimeOfDay,
            });
        }
        *self.settings.lock_ok() = set;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A look at the library that hangs is given up in time, and no other is begun until it
    /// has ended.
    #[test]
    fn a_look_that_hangs_is_given_up() {
        let look = Look::default();
        let long = Duration::from_secs(10);
        assert_eq!(look.within(long, || 1), Some(1));
        let (go, wait) = channel::<()>();
        let short = Duration::from_millis(100);
        let hung = look.within(short, move || {
            let _ = wait.recv();
        });
        assert_eq!(hung, None);
        let begun = Instant::now();
        assert_eq!(look.within(long, || 2), None);
        assert!(begun.elapsed() < long, "not waited for again");
        go.send(()).unwrap();
        idn_common::testing::wait_for("the look is over", long, || {
            look.within(long, || 3) == Some(3)
        });
    }

    /// A mark given twice waits once, and one taken away after it stays away.
    #[test]
    fn marks_are_said_in_order() {
        let dir = idn_common::testing::TempDir::new("switcher-marks");
        let file = dir.join("cam.mp4");
        let marks = Marks::default();
        assert!(marks.finish(Duration::ZERO), "nothing to do");
        let mark = Mark::new(file.clone()).unwrap();
        marks.say(file.clone());
        marks.say(file.clone());
        marks.clear(mark);
        assert!(marks.finish(Duration::from_secs(10)));
        assert!(!lib::file_growing(&file));
        assert!(marks.queued.lock_ok().is_empty());
    }
}
