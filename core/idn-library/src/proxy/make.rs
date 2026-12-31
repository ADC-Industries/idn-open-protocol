//! Preview copies made ([`super`]): which videos need one, each made one at a time, gently,
//! and its state written with the item's facts. One maker for both places a library is
//! kept: IDN Data beside the IDN Node (the state in [`crate::META_FILE`]) and a library a
//! program serves itself ([`crate::server::LibraryServer::make_previews`]: the state with
//! the facts its prober found). [`Copies`] holds the videos to look at; a [`CopyStore`]
//! keeps their facts. Here too, for both places: what a file is ([`probe`], and the growing
//! waits of one whose probe runs out of time, [`ProbeWaits`]) and an item's thumbnail
//! ([`thumbnail`]). The files are read and made by the media worker, a program of its own
//! that this one names ([`idn_common::media_worker::set_program`]): this crate links no
//! FFmpeg, and a file that crashes a decoder is a failed file, not the end of this program.

use super::{Previews, SOUND_KBPS};
use crate::index::Index;
use idn_common::backoff::Backoff;
use idn_common::media_worker;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_common::text::without_paths;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// What reads a library's media files (for its transcripts too) and makes its thumbnails
/// and preview copies: the media worker's calls ([`idn_common::media_worker`]), unless the program gave others
/// ([`set_tools`]). The time limit and the stop flag end one at once (`TimedOut`,
/// `Interrupted`); any other error is the file's, but for a missing worker's.
#[derive(Debug, Clone, Copy)]
pub struct MediaTools {
    /// What a file is (`facts`): `{"duration", "width", "height", "codec", "picture",
    /// "alpha", "audio_tracks", "sound_tracks"}`, as a [`crate::server::Prober`] gives them.
    pub facts: fn(&Path, Duration, &AtomicBool) -> io::Result<Value>,
    /// The picture at a time in a video, or a picture, or a sound file's cover
    /// (`thumbnail`): a JPEG 320 pixels wide.
    pub thumbnail: fn(&Path, Duration, Duration, &AtomicBool) -> io::Result<Vec<u8>>,
    /// Whether copies can be made (`can_copy`); why not.
    pub can_copy: fn() -> Result<(), String>,
    /// A preview copy (`copy`): from, to, its most lines, its picture's and its sound's
    /// kbit/s, the time limit, the stop flag.
    pub copy: fn(&Path, &Path, u32, u32, u32, Duration, &AtomicBool) -> io::Result<()>,
    /// A file's sound for a transcript (`listen`): one of its sound streams (counted from 0,
    /// the others left out) from the file's start, mono at the rate given, read as it is
    /// decoded.
    pub listen: fn(&Path, usize, u32) -> io::Result<media_worker::Samples>,
}

/// The media worker's.
const WORKER: MediaTools = MediaTools {
    facts: media_worker::facts,
    thumbnail: media_worker::thumbnail,
    can_copy: media_worker::can_copy,
    copy: media_worker::copy,
    listen: media_worker::listen,
};

static TOOLS: OnceLock<MediaTools> = OnceLock::new();

/// Gives every library of this program other tools than the media worker, before
/// [`make_previews`](crate::server::LibraryServer::make_previews) and
/// [`make_thumbnails`](crate::server::LibraryServer::make_thumbnails) are turned on. The
/// first given stay. `idn_ffmpeg::media::library`'s functions do the work in this process:
/// **a crash inside a decoder then ends this program**, which the worker is there to
/// prevent.
///
/// ```ignore
/// use idn_ffmpeg::media::library;
/// use idn_library::proxy::make::{MediaTools, set_tools};
///
/// set_tools(MediaTools {
///     facts: library::facts,
///     thumbnail: library::thumbnail,
///     can_copy: library::can_copy,
///     copy: library::copy,
///     listen: library::listen,
/// });
/// ```
pub fn set_tools(tools: MediaTools) {
    let _ = TOOLS.set(tools);
}

pub(crate) fn tools() -> &'static MediaTools {
    TOOLS.get().unwrap_or(&WORKER)
}

/// What is said of an item without a thumbnail.
pub(crate) const NO_THUMB: &str = "no thumbnail";

/// What is said of item `id` of the library in `dir`, which has no thumbnail: why, when it
/// was looked at without a media worker (the answer then has that refusal's code, known by
/// its text). For a library whose facts IDN Data keeps.
pub fn no_thumbnail(dir: &Path, id: &str) -> String {
    match crate::read_meta(dir)
        .get(id)
        .and_then(|f| f["unprobed"].as_str())
    {
        Some(why) => format!("{NO_THUMB}: {why}"),
        None => NO_THUMB.into(),
    }
}

/// Whether preview copies can be made: there is a media worker, with an H.264 encoder. Why
/// not.
pub fn can_make() -> Result<(), String> {
    (tools().can_copy)()
}

/// Whether files can be read and thumbnails made: there is a media worker. Why not. An item
/// looked at without one keeps that text with its facts (`unprobed`), and is looked at again
/// once there is.
pub fn can_thumb() -> Result<(), String> {
    match TOOLS.get() {
        Some(_) => Ok(()),
        None => media_worker::ready(),
    }
}

thread_local! {
    /// The last `probe` on this thread ran out of time.
    static PROBE_TIMED_OUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the last [`probe`] on this thread ran out of time (a slow share, a disk
/// spinning up), or found no media worker: to be asked again later, not kept as an item
/// without details.
pub fn probe_timed_out() -> bool {
    PROBE_TIMED_OUT.with(|t| t.get())
}

/// [`probe_timed_out`] false again: before a prober that may not be [`probe`] is asked.
pub(crate) fn forget_probe_timeout() {
    PROBE_TIMED_OUT.with(|t| t.set(false));
}

/// As if a [`probe`] on this thread had just run out of time (a stand-in prober in tests).
#[cfg(test)]
pub(crate) fn probe_ran_out() {
    PROBE_TIMED_OUT.with(|t| t.set(true));
}

/// How long reading a file's facts may take, and a thumbnail.
const PROBE_LIMIT: Duration = Duration::from_secs(30);

/// Never set: for what runs to its end or its time limit.
static NEVER: AtomicBool = AtomicBool::new(false);

/// What a file is: duration, width, height, codec (the video's, else the sound's: an MP3
/// had none), and whether it has a picture (a sound file's cover); as a
/// [`crate::server::Prober`] gives it. `None` when it can't be read (not media), or not now
/// (out of time, nothing to read it with: [`probe_timed_out`]).
pub fn probe(path: &Path) -> Option<Value> {
    probe_with(tools(), path)
}

fn probe_with(tools: &MediaTools, path: &Path) -> Option<Value> {
    forget_probe_timeout();
    let facts = (tools.facts)(path, PROBE_LIMIT, &NEVER);
    if facts
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut || media_worker::is_missing(e))
    {
        PROBE_TIMED_OUT.with(|t| t.set(true));
    }
    facts.ok()
}

/// The waits before an item whose probe ran out of time is probed again: the next look
/// (20 s), then longer each time, up to 10 minutes.
fn probe_backoff() -> Backoff {
    Backoff::new(Duration::from_secs(20), Duration::from_secs(600))
}

/// An item whose probe ran out of time: the file it was (size, time), when to try again,
/// and the waits.
struct ProbeWait {
    file: (u64, u64),
    next: Instant,
    waits: Backoff,
}

/// Items whose probe ran out of time ([`probe_timed_out`]): not probed again until
/// their wait is over (growing while it keeps running out), or their file changes; not
/// kept as items without details meanwhile.
#[derive(Default)]
pub struct ProbeWaits(HashMap<String, ProbeWait>);

impl ProbeWaits {
    /// Whether item `id`, its file now `file` (size, time), is still waiting.
    pub fn waiting(&self, id: &str, file: (u64, u64)) -> bool {
        self.0
            .get(id)
            .is_some_and(|w| w.file == file && Instant::now() < w.next)
    }

    /// Item `id`'s probe of `file` ran out of time: it waits, longer than the last time
    /// (from the first wait again for a file changed since).
    pub fn timed_out(&mut self, id: &str, file: (u64, u64)) {
        let w = self.0.entry(id.to_owned()).or_insert_with(|| ProbeWait {
            file,
            next: Instant::now(),
            waits: probe_backoff(),
        });
        if w.file != file {
            w.file = file;
            w.waits.reset();
        }
        w.next = Instant::now() + w.waits.next();
    }

    /// Item `id` probed (or gone): no wait.
    pub fn probed(&mut self, id: &str) {
        self.0.remove(id);
    }

    /// Whether no item waits.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Only the items `keep` says are still there kept.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.0.retain(|id, _| keep(id.as_str()));
    }
}

/// Whether an item of `kind` (by its file's ending, [`crate::kind_of`]) whose facts are
/// `facts` gets a thumbnail: a video or a picture, a sound file only with a picture (its
/// cover).
pub fn wants_thumb(kind: &str, facts: &Value) -> bool {
    match kind {
        "video" | "picture" => true,
        "sound" => facts["picture"] == true,
        _ => false,
    }
}

/// What makes item thumbnails: [`thumbnail`] (a stand-in in tests).
pub type ThumbMaker =
    Arc<dyn Fn(&Path, &str, Option<f64>, &Path, &AtomicBool) -> bool + Send + Sync>;

/// A thumbnail of the video or picture (or a sound file's cover) at `path` made at `to`
/// (its folder made): JPEG, 320 pixels wide. A video's from a tenth of the way in (not
/// the black first picture), at most a minute, by its `duration` (none: 1 s). Within 30
/// s (one file that hung its reader held everything behind it); stopped at once when
/// `stop` is set. Whether it was made.
pub fn thumbnail(
    path: &Path,
    kind: &str,
    duration: Option<f64>,
    to: &Path,
    stop: &AtomicBool,
) -> bool {
    try_thumbnail(path, kind, duration, to, stop) == Thumb::Made
}

/// What came of a thumbnail ([`try_thumbnail`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thumb {
    Made,
    /// None can be made of this file: not tried again until the file changes.
    Refused,
    /// Not the file's fault: out of time, the file away, the disk full.
    /// Tried again after a wait. (Kept as an item without one, it had none for good.)
    Later,
}

/// Room below which a failure to write is put down to the disk.
const NO_ROOM: u64 = 64 << 20;

/// Whether what failed on `from`, writing to `to`, may do better later: its source gone (a
/// share that dropped), or its disk full.
fn may_do_later(from: &Path, to: &Path) -> bool {
    let full = to
        .parent()
        .and_then(idn_open_protocol::diag::free_space)
        .is_some_and(|(free, _)| free < NO_ROOM);
    full || std::fs::File::open(from).is_err()
}

/// Whether `e` is no fault of the file's: its job was ended by its time limit or its stop
/// flag, or there was no media worker to do it.
fn not_the_files(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
    ) || media_worker::is_missing(e)
}

/// [`thumbnail`], and when none was made whether to try again.
pub fn try_thumbnail(
    path: &Path,
    kind: &str,
    duration: Option<f64>,
    to: &Path,
    stop: &AtomicBool,
) -> Thumb {
    thumbnail_with(tools(), path, kind, duration, to, stop)
}

fn thumbnail_with(
    tools: &MediaTools,
    path: &Path,
    kind: &str,
    duration: Option<f64>,
    to: &Path,
    stop: &AtomicBool,
) -> Thumb {
    let at = match kind {
        "video" => duration.map_or(1.0, |d| (d / 10.0).clamp(0.0, 60.0)),
        _ => 0.0,
    };
    match (tools.thumbnail)(path, Duration::from_secs_f64(at), PROBE_LIMIT, stop) {
        Ok(jpeg) if idn_common::fsutil::write_quick(to, &jpeg).is_ok() => Thumb::Made,
        Ok(_) => Thumb::Later,
        Err(e) if not_the_files(&e) || may_do_later(path, to) => Thumb::Later,
        Err(_) => Thumb::Refused,
    }
}

/// How a preview copy is made ([`make_copy`]): its most lines, its picture's bit rate
/// (kbit/s), and how long it may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyPlan {
    pub height: u32,
    pub kbps: u32,
    pub limit: Duration,
}

/// Why a preview copy wasn't made, and whether to try again after a wait (out of time, no
/// room) or not until the item's file changes (nothing can be made of it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyFailed {
    pub error: String,
    pub again: bool,
}

/// What makes a preview copy of the file at the first path into the second, stopping
/// when the flag is set: [`make_copy`] (a stand-in in tests).
pub type CopyMaker =
    Arc<dyn Fn(&Path, &Path, &CopyPlan, &AtomicBool) -> Result<(), CopyFailed> + Send + Sync>;

/// How long making a copy of a video of `duration` seconds may take: 5 minutes, and 3 s
/// for each of its seconds (at a low priority, on a busy machine).
fn copy_limit(duration: f64) -> Duration {
    Duration::from_secs(300) + Duration::from_secs_f64(3.0 * duration.clamp(0.0, 86_400.0))
}

/// The wait before a copy that ran out of time or room is tried again, after `tries`
/// tries: an hour, doubling, at most a day.
fn copy_retry_wait(tries: u64) -> Duration {
    const HOUR: Duration = Duration::from_secs(3600);
    let tries = u32::try_from(tries).unwrap_or(u32::MAX);
    idn_common::backoff::after(HOUR, 24 * HOUR, tries)
}

/// A preview copy of the video at `from` made at `to` (MP4, [`super`]): H.264 at most
/// `plan.height` lines (never scaled up; the aspect kept, even sizes; interlaced pictures
/// deinterlaced), about `plan.kbps`, a keyframe every second for scrubbing, the first
/// sound track as stereo AAC; its index at the front (`faststart`) so a player starts at
/// once. Gently: at a low priority, two threads decoding and two encoding, within
/// `plan.limit`; stopped at once when `stop` is set. What is left at `to` when it fails is
/// the caller's to remove.
pub fn make_copy(
    from: &Path,
    to: &Path,
    plan: &CopyPlan,
    stop: &AtomicBool,
) -> Result<(), CopyFailed> {
    copy_with(tools(), from, to, plan, stop)
}

fn copy_with(
    tools: &MediaTools,
    from: &Path,
    to: &Path,
    plan: &CopyPlan,
    stop: &AtomicBool,
) -> Result<(), CopyFailed> {
    (tools.can_copy)().map_err(|e| CopyFailed {
        error: without_paths(&e),
        again: true,
    })?;
    let made = (tools.copy)(
        from,
        to,
        plan.height,
        plan.kbps,
        SOUND_KBPS,
        plan.limit,
        stop,
    );
    made.map_err(|e| {
        if not_the_files(&e) {
            CopyFailed {
                error: without_paths(&e.to_string()),
                again: true,
            }
        } else {
            CopyFailed {
                error: without_paths(&format!("ffmpeg: {e}"))
                    .chars()
                    .take(300)
                    .collect(),
                again: may_do_later(from, to),
            }
        }
    })
}

/// What to do about an item's preview copy ([`copy_need`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum CopyNeed {
    /// Nothing now.
    Nothing,
    /// None needed: the item is its own preview.
    None,
    /// Make it.
    Make,
    /// It can't be made: why (it fails, tried again when the file changes or the item is
    /// looked at again).
    Cannot(String),
}

/// What to do about the preview copy of a video whose facts are `m` (as a [`CopyStore`]
/// gives them) and whose file is `file` (size, time) now, with settings `set`; `have`:
/// its copy's file is there. Facts for another file (not probed yet): nothing. A copy made
/// or judged with other settings is judged again; a failed one waits for its `retry_at`
/// (none: until the file changes); one left `making` (a restart) is made again.
fn copy_need(m: &Value, file: (u64, u64), set: &Previews, have: bool, now: u64) -> CopyNeed {
    if !set.on || m["size"].as_u64() != Some(file.0) || m["modified"].as_u64() != Some(file.1) {
        return CopyNeed::Nothing;
    }
    let p = &m["proxy"];
    let same = p["made_for"] == json!([set.height, set.kbps]);
    match p["state"].as_str() {
        Some("ready") if same && have => return CopyNeed::Nothing,
        Some("none") if same => return CopyNeed::Nothing,
        Some("failed") if same => {
            return if p["retry_at"].as_u64().is_some_and(|t| now >= t) {
                CopyNeed::Make
            } else {
                CopyNeed::Nothing
            };
        }
        _ => {}
    }
    let (h, d) = (
        m["height"].as_u64(),
        m["duration"].as_f64().filter(|d| *d > 0.0),
    );
    let (Some(h), Some(d)) = (h, d) else {
        return match (h, d) {
            // Its length but no picture: sound alone, its own preview.
            (None, Some(_)) => CopyNeed::None,
            // Not looked at for want of a media worker, or the probe found nothing.
            _ => CopyNeed::Cannot(
                m["unprobed"]
                    .as_str()
                    .unwrap_or("ffmpeg can't read this file")
                    .into(),
            ),
        };
    };
    if set.small_enough(h.min(u32::MAX as u64) as u32, file.0, d) {
        CopyNeed::None
    } else {
        CopyNeed::Make
    }
}

/// Whether item `id`'s preview copy in the library at `dir`, its state `p` (as a
/// [`CopyStore`] keeps it), is said ready but isn't there: its file gone, or not of the
/// size its state says (removed or cut short while the program was down). Such a copy is
/// made again ([`Copies::forget_gone`]). One look at the file, for a ready one only.
pub fn ready_but_gone(dir: &Path, id: &str, p: &Value) -> bool {
    if p["state"] != "ready" {
        return false;
    }
    match std::fs::metadata(super::proxy_file(dir, id)) {
        Ok(m) if m.is_file() => p["size"].as_u64().is_some_and(|s| s != m.len()),
        _ => true,
    }
}

/// An item to look at for a preview copy: its id, its file and the file's size and time
/// as the index had them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyJob {
    id: String,
    path: PathBuf,
    file: (u64, u64),
}

/// Whether the file at `path` is still `file` (size, time in Unix seconds).
fn same_file(path: &Path, file: (u64, u64)) -> bool {
    std::fs::metadata(path).is_ok_and(|m| {
        let t = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        m.is_file() && (m.len(), t) == file
    })
}

/// A copy made, to be put in place as its state is written ([`placed`]): where it was
/// made, its place ([`super::proxy_file`]), and the state written instead when it can't
/// be moved there.
pub type Place<'a> = (&'a Path, &'a Path, Value);

/// The state to write: `v`, with the copy of `place` moved into its place first (`place`'s
/// own state when it can't be). For a [`CopyStore`], under the hold that keeps the facts,
/// as an old copy is removed when its item's file changes.
pub fn placed(v: Value, place: Option<Place<'_>>) -> Value {
    match place {
        Some((part, to, instead)) => {
            if std::fs::rename(part, to).is_ok() {
                v
            } else {
                instead
            }
        }
        None => v,
    }
}

/// Where the items' facts, and so their copies' states, are kept.
pub trait CopyStore {
    /// Item `id`'s facts now: `{"size", "modified"` (the file they were found for)`,
    /// "height"?, "duration"?, "proxy"?}`; `Null` when none.
    fn facts(&self, id: &str) -> Value;
    /// Writes `v` as item `id`'s `proxy` ([`placed`] with `place`), only while its facts
    /// are for `file` (size, time; else it changed meanwhile: nothing written); whether it
    /// was.
    fn set_proxy(&self, id: &str, file: (u64, u64), v: Value, place: Option<Place<'_>>) -> bool;
}

/// The videos to look at for a preview copy, and what makes them: one at a time, on the
/// thread that calls [`next`](Self::next).
pub struct Copies {
    dir: PathBuf,
    /// The videos, newest file first, as the last [`plan`](Self::plan) found them, with
    /// the settings then.
    queue: Mutex<(VecDeque<CopyJob>, Previews)>,
    wake: Condvar,
    /// A stand-in for [`make_copy`] (tests); `None`: that.
    maker: Mutex<Option<CopyMaker>>,
    /// Set: a copy being made is stopped, and none is started.
    stop: Arc<AtomicBool>,
}

impl Copies {
    /// For the library at `dir`, stopping once `stop` is set.
    pub fn new(dir: &Path, stop: Arc<AtomicBool>) -> Copies {
        Copies {
            dir: dir.to_owned(),
            queue: Mutex::new((VecDeque::new(), Previews::default())),
            wake: Condvar::new(),
            maker: Mutex::new(None),
            stop,
        }
    }

    /// Copies made by `maker` instead of [`make_copy`] (a stand-in in tests).
    pub fn set_maker(&self, maker: CopyMaker) {
        *self.maker.lock_ok() = Some(maker);
    }

    /// Whether a stand-in makes the copies ([`set_maker`](Self::set_maker)): no
    /// [`MediaTools`] needed.
    pub fn stand_in(&self) -> bool {
        self.maker.lock_ok().is_some()
    }

    /// Copies being made when the program stopped (`HASH.PID.part`), removed: before the
    /// first [`next`](Self::next).
    pub fn sweep_parts(&self) {
        let d = self.dir.join(crate::META_DIR).join(super::DIR);
        for e in std::fs::read_dir(d)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            if e.file_name().to_string_lossy().ends_with(".part") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// The copies `known` (by id, as [`CopyStore::facts`] gives them) says ready that aren't
    /// there ([`ready_but_gone`]): their state cleared in `store` (and in `known`), so the
    /// catalog no longer tells them ready and the next [`plan`](Self::plan) makes them
    /// again. Before each plan, the first at the start; how many there were.
    pub fn forget_gone(&self, store: &dyn CopyStore, known: &mut BTreeMap<String, Value>) -> usize {
        let mut n = 0;
        for (id, m) in known.iter_mut() {
            if !ready_but_gone(&self.dir, id, &m["proxy"]) {
                continue;
            }
            // (As the store has it now: one made again meanwhile is left as it is.)
            let now = store.facts(id);
            let file = (now["size"].as_u64(), now["modified"].as_u64());
            if let (Some(size), Some(mtime)) = file
                && ready_but_gone(&self.dir, id, &now["proxy"])
            {
                store.set_proxy(id, (size, mtime), Value::Null, None);
            }
            m["proxy"] = Value::Null;
            n += 1;
        }
        n
    }

    /// The videos whose preview copy is to be made (or judged not needed), by the facts
    /// `known` (by id, as [`CopyStore::facts`] gives them), newest file first, with the
    /// library's settings now. (A copy said ready is taken as there: those that aren't
    /// were forgotten first, [`forget_gone`](Self::forget_gone), and its file is looked
    /// for again when its turn comes.)
    pub fn plan(&self, ix: &Index, known: &BTreeMap<String, Value>) {
        let set = ix.previews();
        let now = idn_common::epoch::secs();
        let mut jobs: Vec<CopyJob> = ix
            .items()
            .filter(|e| {
                set.on
                    && e.kind != crate::recording::KIND
                    && e.archived.is_none()
                    && crate::kind_of(e.path.rsplit('/').next().unwrap_or(&e.path)) == Some("video")
            })
            .filter_map(|e| {
                let m = known.get(&e.id)?;
                if copy_need(m, (e.size, e.mtime), &set, true, now) == CopyNeed::Nothing {
                    return None;
                }
                Some(CopyJob {
                    id: e.id.clone(),
                    path: ix.full(&e.path)?,
                    file: (e.size, e.mtime),
                })
            })
            .collect();
        jobs.sort_by_key(|j| std::cmp::Reverse(j.file.1));
        *self.queue.lock_ok() = (jobs.into(), set);
        self.wake.notify_all();
    }

    /// Nothing more to look at until the next [`plan`](Self::plan).
    pub fn clear(&self) {
        self.queue.lock_ok().0.clear();
    }

    /// Waits up to `most` while there is nothing to look at.
    pub fn idle(&self, most: Duration) {
        let q = self.queue.lock_ok();
        if q.0.is_empty() && !self.stop.load(Ordering::Relaxed) {
            drop(self.wake.wait_timeout_ok(q, most));
        }
    }

    /// Ends an [`idle`](Self::idle) wait now (stopping, or the settings changed).
    pub fn wake(&self) {
        self.wake.notify_all();
    }

    /// The next video planned looked at again (its facts read from `store` now) and its
    /// copy made, or judged not needed; whether there was one.
    pub fn next(&self, store: &dyn CopyStore) -> bool {
        if self.stop.load(Ordering::Relaxed) {
            return false;
        }
        let next = {
            let mut q = self.queue.lock_ok();
            let set = q.1;
            q.0.pop_front().map(|j| (j, set))
        };
        let Some((job, set)) = next else {
            return false;
        };
        let m = store.facts(&job.id);
        let to = super::proxy_file(&self.dir, &job.id);
        let made_for = json!([set.height, set.kbps]);
        let have = !ready_but_gone(&self.dir, &job.id, &m["proxy"]);
        match copy_need(&m, job.file, &set, have, idn_common::epoch::secs()) {
            CopyNeed::Nothing => {}
            CopyNeed::None => {
                let none = json!({"state": "none", "made_for": made_for});
                store.set_proxy(&job.id, job.file, none, None);
            }
            CopyNeed::Make => self.make_one(store, &job, &m, &set, &to),
            CopyNeed::Cannot(why) => {
                let failed = json!({"state": "failed", "error": why, "tries": 1,
                                    "retry_at": null, "made_for": made_for});
                store.set_proxy(&job.id, job.file, failed, None);
            }
        }
        true
    }

    /// Item `job`'s preview copy made at `to` (its state written as it goes: `making`,
    /// then `ready` or `failed`; left `making` when stopped, made again at the next start).
    fn make_one(&self, store: &dyn CopyStore, job: &CopyJob, m: &Value, set: &Previews, to: &Path) {
        // (Moved or changed since the plan: left for the next.)
        if !same_file(&job.path, job.file) {
            return;
        }
        let made_for = json!([set.height, set.kbps]);
        let duration = m["duration"].as_f64().unwrap_or(0.0);
        let p = &m["proxy"];
        let tries = 1 + if p["state"] == "failed" && p["made_for"] == made_for {
            p["tries"].as_u64().unwrap_or(0)
        } else {
            0
        };
        let failed = |error: &str, again: bool| {
            let at = again.then(|| idn_common::epoch::secs() + copy_retry_wait(tries).as_secs());
            json!({"state": "failed", "error": error, "tries": tries, "retry_at": at,
                   "made_for": made_for})
        };
        // Room for it, leaving the library's free floor.
        let free = idn_open_protocol::diag::free_room(&self.dir);
        if let Err(e) = crate::server::room_for(free, set.estimate(duration)) {
            store.set_proxy(&job.id, job.file, failed(&e, true), None);
            return;
        }
        let part = to.with_extension(format!("{}.part", std::process::id()));
        // (Its part file named: what of it is made so far is told as its size,
        // [`super::making_size`].)
        let making = json!({"state": "making", "made_for": made_for,
                            "part": part.file_name().map(|n| n.to_string_lossy())});
        if !store.set_proxy(&job.id, job.file, making, None) {
            return;
        }
        let plan = CopyPlan {
            height: set.height,
            kbps: set.kbps,
            limit: copy_limit(duration),
        };
        let maker = self.maker.lock_ok().clone();
        let made = match to.parent().map(std::fs::create_dir_all) {
            Some(Err(e)) => Err(CopyFailed {
                error: e.to_string(),
                again: true,
            }),
            _ => match maker {
                Some(f) => f(&job.path, &part, &plan, &self.stop),
                None => make_copy(&job.path, &part, &plan, &self.stop),
            },
        };
        match made {
            // (Stopped: nothing written, `making` is made again at the next start.)
            _ if self.stop.load(Ordering::Relaxed) => {}
            Ok(()) => {
                let size = std::fs::metadata(&part).map_or(0, |m| m.len());
                // Its height as made (a turned phone video's differs from its file's),
                // else as it should be.
                let height = probe(&part).and_then(|p| p["height"].as_u64()).or_else(|| {
                    m["height"]
                        .as_u64()
                        .map(|h| h.min(u64::from(set.height)) & !1)
                });
                let ready = json!({"state": "ready", "size": size, "height": height,
                                   "made_for": made_for});
                let instead = failed("couldn't be put in place", true);
                store.set_proxy(
                    &job.id,
                    job.file,
                    ready,
                    Some((part.as_path(), to, instead)),
                );
            }
            // (A file moved or changed meanwhile is no failure of its own.)
            Err(f) if same_file(&job.path, job.file) => {
                store.set_proxy(&job.id, job.file, failed(&f.error, f.again), None);
            }
            Err(_) => {}
        }
        let _ = std::fs::remove_file(&part);
    }
}

#[cfg(test)]
mod tests;
