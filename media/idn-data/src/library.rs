//! The media folder as a library, on IDN Data's side (idn-data.md §D.8, roadmap R.23).
//! The folder is the Node's media folder; the Node keeps its index (media library v2,
//! `idn_library::index`: lasting ids, titles and tags, items held in use,
//! the trash) and serves it to the site when its library is on (idn-node.md §N.26).
//! Here: what is found of each item (length, size in pixels, codec through `ffprobe`; a
//! thumbnail through `ffmpeg`) in `.library/library.json` by its lasting id; a preview
//! copy of each video that isn't small already (`ffmpeg`, on a thread of its own,
//! [`idn_library::proxy`]); the downloads programs ask for (`.library/requests/`), done
//! into the library and their state written back; and the API's changes (titles, tags,
//! moves, deletes, uploads), made through the Node ([`Keeper`]) so ids last and an item
//! in use isn't moved or deleted by mistake. Folders are made and removed here (they
//! aren't items).

use crate::downloads::{Downloads, JobState, folder_in};
use idn_common::backoff::Backoff;
use idn_common::cmd::RunWithin as _;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use idn_library::index::Index;
use idn_library::server::UPLOADS_DIR;
use idn_library::{self as lib, META_DIR, META_FILE, Previews};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A program in IDN's programs folder (the Windows installer puts FFmpeg's there), else
/// the system's.
fn program(name: &str) -> Option<PathBuf> {
    idn_common::paths::find_program(name, true)
}

thread_local! {
    /// The last `probe` on this thread ran out of time.
    static PROBE_TIMED_OUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What `ffprobe` says of a file: duration, width, height, codec (the video's, else the
/// sound's: an MP3 had none), and whether it has a picture (a sound file's
/// cover).
pub fn probe(path: &Path) -> Option<Value> {
    PROBE_TIMED_OUT.with(|t| t.set(false));
    let out = Command::new(program("ffprobe")?)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output_within(std::time::Duration::from_secs(30));
    // Out of time (a slow share, a disk spinning up): asked again at the next refresh,
    // not kept as an item without details.
    if out
        .as_ref()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
    {
        PROBE_TIMED_OUT.with(|t| t.set(true));
    }
    let out = out.ok()?;
    let v: Value = serde_json::from_slice(&out.stdout).ok()?;
    let stream = |kind: &str| {
        v["streams"]
            .as_array()
            .and_then(|a| a.iter().find(|s| s["codec_type"] == kind).cloned())
    };
    let (video, audio) = (stream("video"), stream("audio"));
    // A sound file's cover is a picture, not video: its size is not the item's.
    let cover = video
        .as_ref()
        .is_some_and(|v| v["disposition"]["attached_pic"] == 1);
    let duration = v["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
        .filter(|d| *d > 0.0);
    let shown = video.as_ref().filter(|_| !cover);
    // An alpha channel (ProRes 4444, VP9 with alpha, PNG): a pixel format with one.
    let alpha = shown.map(|v| {
        let f = v["pix_fmt"].as_str().unwrap_or("");
        ["yuva", "rgba", "bgra", "argb", "abgr", "gbrap", "ya"]
            .iter()
            .any(|a| f.starts_with(a))
    });
    let audio_tracks = v["streams"].as_array().map_or(0, |a| {
        a.iter().filter(|s| s["codec_type"] == "audio").count()
    });
    Some(json!({
        "duration": duration,
        "width": shown.map(|v| v["width"].clone()), "height": shown.map(|v| v["height"].clone()),
        "codec": shown.or(audio.as_ref()).map(|s| s["codec_name"].clone()),
        "picture": video.is_some(), "alpha": alpha, "audio_tracks": audio_tracks,
    }))
}

/// A thumbnail of a video or picture (320 pixels wide, JPEG) at `to`.
pub fn thumbnail(path: &Path, kind: &str, duration: Option<f64>, to: &Path) -> bool {
    let Some(ff) = program("ffmpeg") else {
        return false;
    };
    if std::fs::create_dir_all(to.parent().unwrap_or(Path::new("."))).is_err() {
        return false;
    }
    let mut c = Command::new(ff);
    c.args(["-v", "error", "-y"]);
    if kind == "video" {
        // A tenth of the way in (not the black first picture), at most a minute.
        let at = duration.map_or(1.0, |d| (d / 10.0).min(60.0));
        c.arg("-ss").arg(format!("{at:.2}"));
    }
    c.arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-vf", "scale=320:-2", "-q:v", "5"])
        .arg(to)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // (30 s at most, as the probe: one file that hangs ffmpeg held every download
        // request behind it.)
        .status_within(std::time::Duration::from_secs(30))
        .is_ok_and(|s| s.success())
        && to.exists()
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
/// room) or not until the item's file changes (ffmpeg refused it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyFailed {
    pub error: String,
    pub again: bool,
}

/// What makes a preview copy of the file at the first path into the second: [`make_copy`]
/// (a stand-in in tests).
pub type CopyMaker = Arc<dyn Fn(&Path, &Path, &CopyPlan) -> Result<(), CopyFailed> + Send + Sync>;

/// How long making a copy of a video of `duration` seconds may take: 5 minutes, and 3 s
/// for each of its seconds (at a low priority, on a busy machine).
fn copy_limit(duration: f64) -> Duration {
    Duration::from_secs(300) + Duration::from_secs_f64(3.0 * duration.clamp(0.0, 86_400.0))
}

/// The wait before a copy that ran out of time or room is tried again, after `tries`
/// tries: an hour, doubling, at most a day.
fn copy_retry_wait(tries: u64) -> Duration {
    let hours = 1u64 << tries.saturating_sub(1).min(5);
    Duration::from_secs((hours * 3600).min(86_400))
}

/// A preview copy of the video at `from` made at `to` (MP4, [`lib::proxy`]): H.264 at
/// most `plan.height` lines (never scaled up; the aspect kept, even sizes;
/// interlaced pictures deinterlaced), about `plan.kbps`, a keyframe every second for
/// scrubbing, the first sound track as stereo AAC; its index at the front (`faststart`) so
/// a player starts at once. Gently: two decoding threads, one filter thread, one encoder
/// (about three cores at most), at the lowest priority, within `plan.limit`.
pub fn make_copy(from: &Path, to: &Path, plan: &CopyPlan) -> Result<(), CopyFailed> {
    let Some(ff) = program("ffmpeg") else {
        return Err(CopyFailed {
            error: "no ffmpeg on this machine".into(),
            again: true,
        });
    };
    let Some(encoder) = h264_encoder(&ff) else {
        return Err(CopyFailed {
            error: "this machine's ffmpeg has no H.264 encoder (libx264 or libopenh264)".into(),
            again: true,
        });
    };
    let k = plan.kbps;
    let mut c = Command::new(ff);
    c.args([
        "-nostdin",
        "-hide_banner",
        "-v",
        "error",
        "-y",
        "-filter_threads",
        "1",
        "-threads",
        "2",
        "-i",
    ])
    .arg(from)
    .args(["-map", "0:V:0", "-map", "0:a:0?", "-sn", "-dn", "-vf"])
    .arg(format!(
        "yadif=deint=interlaced,scale=-2:'min({},trunc(ih/2)*2)'",
        plan.height
    ))
    .args(["-c:v", encoder])
    .args(if encoder == "libx264" {
        &["-preset", "veryfast"][..]
    } else {
        &[]
    })
    .args(["-profile:v", "main"])
    .args(["-pix_fmt", "yuv420p", "-b:v"])
    .arg(format!("{k}k"))
    .arg("-maxrate")
    .arg(format!("{}k", k + k / 4))
    .arg("-bufsize")
    .arg(format!("{}k", 2 * k))
    .args(["-force_key_frames", "expr:gte(t,n_forced*1)"])
    .args(["-c:a", "aac", "-b:a"])
    .arg(format!("{}k", lib::proxy::SOUND_KBPS))
    .args([
        "-ac",
        "2",
        "-movflags",
        "+faststart",
        "-threads",
        "2",
        "-f",
        "mp4",
    ])
    .arg(to);
    idn_common::cmd::gently(&mut c);
    match c.output_within(plan.limit) {
        Ok(o) if o.status.success() && to.is_file() => Ok(()),
        Ok(o) => {
            // (Its last words: why.)
            let err = String::from_utf8_lossy(&o.stderr);
            let why = err.lines().rev().find(|l| !l.trim().is_empty());
            Err(CopyFailed {
                error: why
                    .map_or_else(
                        || format!("ffmpeg ended with {}", o.status),
                        |l| format!("ffmpeg: {}", l.trim()),
                    )
                    .chars()
                    .take(300)
                    .collect(),
                again: false,
            })
        }
        Err(e) => Err(CopyFailed {
            error: e.to_string(),
            again: true,
        }),
    }
}

/// The H.264 encoder ffmpeg at `ff` has, by its list of encoders (asked once a program):
/// libx264, else libopenh264 (FFmpeg's LGPL builds, as shipped with IDN, have only that).
fn h264_encoder(ff: &Path) -> Option<&'static str> {
    static KNOWN: Mutex<BTreeMap<PathBuf, Option<&'static str>>> = Mutex::new(BTreeMap::new());
    if let Some(e) = KNOWN.lock_ok().get(ff) {
        return *e;
    }
    let out = Command::new(ff)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .output_within(Duration::from_secs(15))
        .ok()
        .filter(|o| o.status.success())?;
    let e = pick_h264(&String::from_utf8_lossy(&out.stdout));
    KNOWN.lock_ok().insert(ff.to_path_buf(), e);
    e
}

/// The H.264 encoder to use from `ffmpeg -encoders`' list: libx264, else libopenh264.
fn pick_h264(list: &str) -> Option<&'static str> {
    let has = |name: &str| {
        list.lines()
            .any(|l| l.split_whitespace().nth(1) == Some(name))
    };
    ["libx264", "libopenh264"].into_iter().find(|e| has(e))
}

/// What to do about an item's preview copy ([`copy_need`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyNeed {
    /// Nothing now.
    Nothing,
    /// None needed: the item is its own preview.
    None,
    /// Make it.
    Make,
    /// It can't be made: why (it fails, tried again when the file changes or the item is
    /// looked at again).
    Cannot(&'static str),
}

/// What an item's facts keep (`unprobed`) when this machine lacked FFmpeg's programs as it
/// was looked at: looked at again once both are there.
const NO_FFMPEG: &str = "no ffmpeg and ffprobe on this machine";

/// Whether FFmpeg's `ffmpeg` and `ffprobe` programs are there.
fn have_ffmpeg() -> bool {
    program("ffprobe").is_some() && program("ffmpeg").is_some()
}

/// What to do about the preview copy of a video whose facts are `m` (its entry in
/// [`META_FILE`]) and whose file is `file` (size, time) now, with settings `set`; `have`:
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
            // Not looked at without FFmpeg's programs, or the probe found nothing.
            _ if m["unprobed"].is_string() => CopyNeed::Cannot(NO_FFMPEG),
            _ => CopyNeed::Cannot("ffprobe can't read this file"),
        };
    };
    if set.small_enough(h.min(u32::MAX as u64) as u32, file.0, d) {
        CopyNeed::None
    } else {
        CopyNeed::Make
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

/// Copies being made when the program stopped (`HASH.PID.part`), removed.
fn sweep_copy_parts(dir: &Path) {
    let d = dir.join(META_DIR).join(lib::proxy::DIR);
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

/// Whether a request's state is its last: done, failed or cancelled.
fn finished(state: &Value) -> bool {
    matches!(
        state["state"].as_str(),
        Some("done" | "failed" | "cancelled")
    )
}

/// A request file that can't be read is taken as still being written this long after its
/// last write; after that it fails.
const REQUEST_SETTLE: Duration = Duration::from_secs(10);

/// Whether `path` was written within [`REQUEST_SETTLE`] (or its time can't be read).
fn written_lately(path: &Path) -> bool {
    let age = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok());
    age.is_none_or(|a| a < REQUEST_SETTLE)
}

/// A partial upload not written to for this long is given up on: its pieces are removed
/// (looked for at start, then each [`UPLOAD_SWEEP_EVERY`] seconds).
const UPLOAD_ABANDONED: Duration = Duration::from_secs(24 * 3600);
const UPLOAD_SWEEP_EVERY: u32 = 3600;

/// The partial uploads in `uploads` (a folder each) not written to for `older`, removed.
fn sweep_uploads(uploads: &Path, older: Duration) {
    let Ok(rd) = std::fs::read_dir(uploads) else {
        return;
    };
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    for e in rd.filter_map(Result::ok) {
        let p = e.path();
        // Its last write: its newest piece's (each piece is appended), else the folder's
        // own time (none written yet).
        let last = std::fs::read_dir(&p)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|f| mtime(&f.path()))
            .max()
            .or_else(|| mtime(&p));
        if last.is_some_and(|t| t.elapsed().is_ok_and(|age| age >= older)) {
            let _ = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
        }
    }
}

/// Whether `more` bytes of an upload fit on the library's disk (`free` bytes free, `None`:
/// not known), leaving [`lib::server::KEEP_FREE`] as the library's own uploads do (
/// partial uploads could fill the disk).
fn upload_fits(free: Option<u64>, more: u64) -> Result<(), String> {
    let keep = lib::server::KEEP_FREE;
    match free {
        Some(free) if free < more.saturating_add(keep) => Err(format!(
            "no room: {} MB free on the library's disk (and {} GB kept free)",
            free / 1_000_000,
            keep / 1_000_000_000
        )),
        _ => Ok(()),
    }
}

/// Where the library's index is changed: `{"op", …}` in, the answer out
/// (`LibraryServer::local`). The machine's IDN Node, which keeps the index (its `library`
/// request); a library server in this program in the tests.
pub type Keeper = Arc<dyn Fn(&Value) -> Result<Value, String> + Send + Sync>;

/// Said when there is no Node to change the library through.
const NO_KEEPER: &str = "no IDN Node on this machine: the library's items are changed through it";

/// The library at `dir`, on IDN Data's side.
pub struct Library {
    dir: PathBuf,
    downloads: Arc<Downloads>,
    /// The index's keeper (none without a Node: the library is read only).
    keeper: Option<Keeper>,
    /// One writer of `library.json` at a time.
    writing: Mutex<()>,
    /// Requests being downloaded: request id → download job.
    jobs: Mutex<BTreeMap<String, u64>>,
    /// Requests seen finished (their `N.state` done, failed or cancelled): not read
    /// again each second.
    finished: Mutex<HashSet<String>>,
    /// Items whose `ffprobe` ran out of time: not probed again until their wait is over
    /// (growing while it keeps running out), or their file changes.
    probe_waits: Mutex<HashMap<String, ProbeWait>>,
    /// The videos to look at for a preview copy, newest file first, as the last refresh
    /// found them, with the settings then; the thread that makes them waits on `copy_wake`
    /// ([`Library::copy_once`]).
    copies: Mutex<(VecDeque<CopyJob>, Previews)>,
    copy_wake: Condvar,
    /// What makes a copy ([`make_copy`]).
    copy_maker: Mutex<CopyMaker>,
    stop: Arc<AtomicBool>,
}

/// An item whose probe ran out of time: the file it was (size, time), when to try again,
/// and the waits.
struct ProbeWait {
    file: (u64, u64),
    next: Instant,
    waits: Backoff,
}

/// The waits before an item whose probe ran out of time is probed again: the next
/// refresh (20 s), then longer each time, up to 10 minutes.
fn probe_backoff() -> Backoff {
    Backoff::new(Duration::from_secs(20), Duration::from_secs(600))
}

impl Library {
    pub fn new(dir: PathBuf, downloads: Arc<Downloads>, keeper: Option<Keeper>) -> Arc<Library> {
        Arc::new(Library {
            dir,
            downloads,
            keeper,
            writing: Mutex::new(()),
            jobs: Mutex::new(BTreeMap::new()),
            finished: Mutex::new(HashSet::new()),
            probe_waits: Mutex::new(HashMap::new()),
            copies: Mutex::new((VecDeque::new(), Previews::default())),
            copy_wake: Condvar::new(),
            copy_maker: Mutex::new(Arc::new(make_copy) as CopyMaker),
            stop: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Keeps it going: metadata for new and changed items every 20 s, programs'
    /// download requests every second, abandoned uploads removed at start and each hour,
    /// preview copies one at a time. The requests on a thread of their own: a long
    /// refresh (`ffprobe` and a thumbnail an item at a time) held them up for minutes; the
    /// copies on another (each takes minutes).
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        std::thread::spawn(move || {
            let mut k = 0u32;
            while !me.stop.load(Ordering::Relaxed) {
                if k.is_multiple_of(20) {
                    me.refresh();
                }
                if k.is_multiple_of(UPLOAD_SWEEP_EVERY) {
                    sweep_uploads(&me.dir.join(META_DIR).join(UPLOADS_DIR), UPLOAD_ABANDONED);
                }
                k += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let me = self.clone();
        std::thread::spawn(move || {
            while !me.stop.load(Ordering::Relaxed) {
                me.requests();
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let me = self.clone();
        std::thread::spawn(move || {
            sweep_copy_parts(&me.dir);
            while !me.stop.load(Ordering::Relaxed) {
                if !me.copy_once() {
                    let q = me.copies.lock_ok();
                    if q.0.is_empty() {
                        drop(me.copy_wake.wait_timeout_ok(q, Duration::from_secs(5)));
                    }
                }
            }
        });
    }

    /// Asks the index's keeper (`{"op", …}`).
    fn keep(&self, v: Value) -> Result<Value, String> {
        match &self.keeper {
            Some(k) => k(&v),
            None => Err(NO_KEEPER.into()),
        }
    }

    fn meta_path(&self) -> PathBuf {
        self.dir.join(META_DIR).join(META_FILE)
    }

    /// Changes the metadata with `f` (on the items' map), written atomically.
    fn edit(&self, f: impl FnOnce(&mut Map<String, Value>)) -> Result<(), String> {
        let _one = self.writing.lock_ok();
        // A file that can't be read is set aside (and said), not read as empty and saved
        // over with every title and tag gone; written to the disk before it takes the
        // old one's place (a power cut left it empty).
        let mut items: Map<String, Value> =
            match idn_common::fsutil::load_saved(&self.meta_path(), |b| {
                serde_json::from_slice::<Value>(b).ok()?["items"]
                    .as_object()
                    .cloned()
            }) {
                Ok(m) => m.unwrap_or_default(),
                Err(e) => {
                    idn_open_protocol::log::log(&format!("library: {e}"));
                    Map::new()
                }
            };
        f(&mut items);
        let d = self.dir.join(META_DIR);
        std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
        idn_common::fsutil::write_atomic(
            &self.meta_path(),
            json!({"items": items}).to_string().as_bytes(),
        )
        .map_err(|e| e.to_string())
    }

    /// What is found of each item made new where its file changed: `ffprobe`, a
    /// thumbnail (its preview copy goes, made again on the copies' thread). Items gone
    /// (and out of the trash) are forgotten, their thumbnails and copies too. The copies'
    /// thread is given the videos to look at.
    pub fn refresh(&self) {
        // (The keeper looks at the folder first: new files get their ids.)
        let _ = self.keep(json!({"op": "rescan"}));
        let Ok(ix) = Index::load(&self.dir) else {
            return;
        };
        let known = lib::read_meta(&self.dir);
        let null = Value::Null;
        let mut fresh: Vec<(String, Value)> = Vec::new();
        let ffmpeg = have_ffmpeg();
        for e in ix.items() {
            // (A recording is a folder of tracks: its facts are the library's own.)
            if e.kind == lib::recording::KIND {
                continue;
            }
            let k = known.get(&e.id).unwrap_or(&null);
            // (One looked at without FFmpeg's programs: again once they are there.)
            if k["size"].as_u64() == Some(e.size)
                && k["modified"].as_u64() == Some(e.mtime)
                && !(ffmpeg && k["unprobed"].is_string())
            {
                continue;
            }
            let name = e.path.rsplit('/').next().unwrap_or(&e.path);
            let (Some(kind), Some(path)) = (lib::kind_of(name), ix.full(&e.path)) else {
                continue;
            };
            let file = (e.size, e.mtime);
            // Its probe ran out of time lately, the file as it was: not yet again.
            if self
                .probe_waits
                .lock_ok()
                .get(&e.id)
                .is_some_and(|w| w.file == file && Instant::now() < w.next)
            {
                continue;
            }
            let p = probe(&path);
            if p.is_none() && PROBE_TIMED_OUT.with(|t| t.get()) {
                let mut waits = self.probe_waits.lock_ok();
                let w = waits.entry(e.id.clone()).or_insert_with(|| ProbeWait {
                    file,
                    next: Instant::now(),
                    waits: probe_backoff(),
                });
                if w.file != file {
                    w.file = file;
                    w.waits.reset();
                }
                w.next = Instant::now() + w.waits.next();
                continue;
            }
            self.probe_waits.lock_ok().remove(&e.id);
            let p = p.unwrap_or_default();
            // A sound file's thumbnail is its cover, when it has one.
            let thumb = (kind != "sound" || p["picture"] == true)
                && thumbnail(
                    &path,
                    kind,
                    p["duration"].as_f64(),
                    &lib::thumb_file(&self.dir, &e.id),
                );
            fresh.push((
                e.id.clone(),
                json!({
                    "size": e.size, "modified": e.mtime,
                    "duration": p["duration"], "width": p["width"], "height": p["height"],
                    "codec": p["codec"], "thumb": thumb, "alpha": p["alpha"],
                    "audio_tracks": p["audio_tracks"],
                    "unprobed": (!ffmpeg).then_some(NO_FFMPEG),
                }),
            ));
        }
        // (By the facts as found before this refresh: an item probed now is looked at the
        // next time.)
        self.plan_copies(&ix, &known);
        let ids = kept_ids(&ix);
        self.probe_waits.lock_ok().retain(|id, _| ids.contains(id));
        let gone = known.keys().any(|k| !ids.contains(k));
        if fresh.is_empty() && !gone {
            return;
        }
        // What is gone judged by the index now, not as read before the slow work.
        let now = Index::load(&self.dir).map_or(ids, |ix| kept_ids(&ix));
        let dir = self.dir.clone();
        let _ = self.edit(|items| {
            let gone: Vec<String> = items
                .keys()
                .filter(|k| !now.contains(*k))
                .cloned()
                .collect();
            for id in gone {
                items.remove(&id);
                let _ = std::fs::remove_file(lib::thumb_file(&dir, &id));
                let _ = std::fs::remove_file(lib::proxy_file(&dir, &id));
            }
            for (id, v) in fresh {
                if now.contains(&id) {
                    // A copy of the file as it was: gone (under the same hold as the
                    // copies' thread puts one in place).
                    if items.get(&id).is_some_and(|o| !o["proxy"].is_null()) {
                        let _ = std::fs::remove_file(lib::proxy_file(&dir, &id));
                    }
                    items.insert(id, v);
                }
            }
        });
    }

    /// The videos whose preview copy is to be made (or judged not needed), by the facts
    /// `known`, newest file first, handed to the copies' thread with the library's
    /// settings now. (A copy said ready is taken as there: its file is looked for when
    /// its turn comes.)
    fn plan_copies(&self, ix: &Index, known: &BTreeMap<String, Value>) {
        let set = ix.previews();
        let now = idn_common::epoch::secs();
        let mut jobs: Vec<CopyJob> = ix
            .items()
            .filter(|e| {
                set.on
                    && !e.away
                    && e.kind != lib::recording::KIND
                    && lib::kind_of(e.path.rsplit('/').next().unwrap_or(&e.path)) == Some("video")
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
        *self.copies.lock_ok() = (jobs.into(), set);
        self.copy_wake.notify_all();
    }

    /// The next video handed to the copies' thread looked at again (its facts read now)
    /// and its copy made, or judged not needed; whether there was one.
    fn copy_once(&self) -> bool {
        let next = {
            let mut q = self.copies.lock_ok();
            let set = q.1;
            q.0.pop_front().map(|j| (j, set))
        };
        let Some((job, set)) = next else {
            return false;
        };
        let m = lib::read_meta(&self.dir)
            .remove(&job.id)
            .unwrap_or_default();
        let to = lib::proxy_file(&self.dir, &job.id);
        let made_for = json!([set.height, set.kbps]);
        match copy_need(&m, job.file, &set, to.is_file(), idn_common::epoch::secs()) {
            CopyNeed::Nothing => {}
            CopyNeed::None => {
                self.set_copy(&job, json!({"state": "none", "made_for": made_for}), None);
            }
            CopyNeed::Make => self.make_one(&job, &m, &set, &to),
            CopyNeed::Cannot(why) => {
                let failed = json!({"state": "failed", "error": why, "tries": 1,
                                    "retry_at": null, "made_for": made_for});
                self.set_copy(&job, failed, None);
            }
        }
        true
    }

    /// Item `job`'s preview copy made at `to` (its state written as it goes: `making`,
    /// then `ready` or `failed`).
    fn make_one(&self, job: &CopyJob, m: &Value, set: &Previews, to: &Path) {
        // (Moved or changed since the refresh: left for the next.)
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
        let free = idn_open_protocol::diag::free_space(&self.dir).map(|(f, _)| f);
        if let Err(e) = upload_fits(free, set.estimate(duration)) {
            self.set_copy(job, failed(&e, true), None);
            return;
        }
        if !self.set_copy(job, json!({"state": "making", "made_for": made_for}), None) {
            return;
        }
        let part = to.with_extension(format!("{}.part", std::process::id()));
        let plan = CopyPlan {
            height: set.height,
            kbps: set.kbps,
            limit: copy_limit(duration),
        };
        let maker = self.copy_maker.lock_ok().clone();
        let made = match to.parent().map(std::fs::create_dir_all) {
            Some(Err(e)) => Err(CopyFailed {
                error: e.to_string(),
                again: true,
            }),
            _ => maker(&job.path, &part, &plan),
        };
        match made {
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
                self.set_copy(
                    job,
                    ready,
                    Some((&part, failed("couldn't be put in place", true))),
                );
            }
            // (A file moved or changed meanwhile is no failure of its own.)
            Err(f) if same_file(&job.path, job.file) => {
                self.set_copy(job, failed(&f.error, f.again), None);
            }
            Err(_) => {}
        }
        let _ = std::fs::remove_file(&part);
    }

    /// Writes `v` as item `job`'s copy's state, only while its facts are for the file the
    /// job was for (else it changed meanwhile: nothing written); whether it was. `place`:
    /// the copy made, moved into place under the same hold (as a refresh removes an old
    /// one), and the state written instead when it can't be.
    fn set_copy(&self, job: &CopyJob, v: Value, place: Option<(&Path, Value)>) -> bool {
        let to = lib::proxy_file(&self.dir, &job.id);
        let mut done = false;
        let _ = self.edit(|items| {
            let Some(e) = items.get_mut(&job.id) else {
                return;
            };
            if e["size"].as_u64() != Some(job.file.0) || e["modified"].as_u64() != Some(job.file.1)
            {
                return;
            }
            e["proxy"] = match place {
                Some((part, _)) if std::fs::rename(part, &to).is_ok() => v,
                Some((_, instead)) => instead,
                None => v,
            };
            done = true;
        });
        done
    }

    /// The downloads programs asked for (`requests/N.json` without `N.state`): started
    /// into the library; their state written to `N.state` as they go.
    fn requests(&self) {
        let rdir = self.dir.join(META_DIR).join("requests");
        let Ok(rd) = std::fs::read_dir(&rdir) else {
            return;
        };
        // The requests there now (a finished one whose files went is forgotten).
        let mut present = HashSet::new();
        for e in rd.filter_map(Result::ok) {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".json") else {
                continue;
            };
            present.insert(id.to_owned());
            if self.finished.lock_ok().contains(id) {
                continue;
            }
            let state = rdir.join(format!("{id}.state"));
            let job = self.jobs.lock_ok().get(id).copied();
            let v = match job {
                // Not a job of this run: finished (left as it is), or cut short by a
                // restart — said so, not "downloading 40%" for ever.
                None if state.exists() => {
                    let st: Value = std::fs::read(&state)
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok())
                        .unwrap_or_default();
                    if finished(&st) {
                        self.finished.lock_ok().insert(id.to_owned());
                        continue;
                    }
                    json!({"state": "failed", "error": "IDN Data restarted during the download: ask again"})
                }
                None => match std::fs::read(e.path())
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                {
                    // Being written still (the Node writes it in place): read again next
                    // time; one that stays unreadable fails (a
                    // half-written one failed for good).
                    None if written_lately(&e.path()) => continue,
                    None => json!({"state": "failed", "error": "the request can't be read"}),
                    Some(req) => {
                        let s = |k: &str| req[k].as_str().unwrap_or("").to_owned();
                        match self.downloads.start_in(
                            &s("url"),
                            &s("choice"),
                            &s("title"),
                            &s("folder"),
                        ) {
                            Ok(j) => {
                                self.jobs.lock_ok().insert(id.to_owned(), j);
                                json!({"state": "queued"})
                            }
                            // As many running as may: it waits its turn (asked again next
                            // time). (No state written: one is an earlier run's, cut short.)
                            Err(x) if x.contains("downloads are running") => continue,
                            Err(x) => json!({"state": "failed", "error": x}),
                        }
                    }
                },
                Some(j) => match self.downloads.job_state(j) {
                    Some(JobState::Starting) => json!({"state": "queued"}),
                    // Its job forgotten (the panel, the API) or pushed off the list before
                    // its end was seen here: ended, not queued for ever.
                    None => {
                        self.jobs.lock_ok().remove(id);
                        json!({"state": "failed", "error": "the download is no longer listed"})
                    }
                    Some(JobState::Downloading { done, total, .. }) => {
                        json!({"state": "downloading", "done": done, "total": total})
                    }
                    Some(JobState::Finishing) => json!({"state": "finishing"}),
                    Some(JobState::Done { file, size, .. }) => {
                        self.jobs.lock_ok().remove(id);
                        let item = file
                            .strip_prefix(&self.dir)
                            .ok()
                            .map(|p| p.to_string_lossy().replace('\\', "/"));
                        json!({"state": "done", "done": size, "total": size, "item": item})
                    }
                    Some(JobState::Failed(x)) => {
                        self.jobs.lock_ok().remove(id);
                        json!({"state": "failed", "error": x})
                    }
                    Some(JobState::Cancelled) => {
                        self.jobs.lock_ok().remove(id);
                        json!({"state": "cancelled"})
                    }
                },
            };
            // Every second while it downloads: whole, but not synced to the disk each time.
            if idn_common::fsutil::write_quick(&state, v.to_string()).is_ok() && finished(&v) {
                self.finished.lock_ok().insert(id.to_owned());
            }
        }
        self.finished.lock_ok().retain(|id| present.contains(id));
    }

    /// The catalog (the folder looked at first by the keeper): `library::Catalog` as
    /// JSON.
    pub fn catalog(&self) -> Result<Value, String> {
        let _ = self.keep(json!({"op": "rescan"}));
        lib::server::read_catalog(&self.dir, "")
            .map(|c| c.to_json())
            .map_err(|e| e.to_string())
    }

    /// Goes up when the catalog changes: the index or what IDN Data found written (their
    /// files' times, milliseconds).
    pub fn version(&self) -> u64 {
        let ms = |p: PathBuf| {
            std::fs::metadata(p)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64)
        };
        let meta = self.dir.join(META_DIR);
        ms(meta.join(lib::index::INDEX_FILE))
            .max(ms(meta.join(lib::index::JOURNAL_FILE)))
            .max(ms(meta.join(META_FILE)))
    }

    /// Item `id`'s thumbnail.
    pub fn thumb(&self, id: &str) -> Option<Vec<u8>> {
        std::fs::read(lib::thumb_file(&self.dir, id)).ok()
    }

    /// Item `id`'s preview copy (MP4), when it has one.
    pub fn proxy(&self, id: &str) -> Option<PathBuf> {
        Some(lib::proxy_file(&self.dir, id)).filter(|p| p.is_file())
    }

    /// The preview copies' settings changed through the keeper (`{"on"?, "height"?,
    /// "kbps"?}`; none given: as they are): the settings now.
    pub fn previews(&self, v: &Value) -> Result<Value, String> {
        let mut op = json!({"op": "previews"});
        for k in ["on", "height", "kbps"] {
            if !v[k].is_null() {
                op[k] = v[k].clone();
            }
        }
        self.keep(op)
    }

    /// The library's sync size limit changed through the keeper (`{"mb"?}`, MB; 0: none;
    /// none given: as it is): `{"sync_max_mb"}` now. A file over it isn't copied between
    /// campuses unless asked for.
    pub fn sync_max_mb(&self, v: &Value) -> Result<Value, String> {
        self.keep(json!({"op": "sync_max_mb", "mb": v["mb"]}))
    }

    /// Gives item `id` a title (empty: its file's name) and tags: the item now.
    pub fn set_item(&self, id: &str, title: &str, tags: &[String]) -> Result<Value, String> {
        self.keep(json!({"op": "set", "id": id, "title": title, "tags": tags}))
    }

    /// Deletes item `id` into the library's trash (`by`: who). Refused while a program
    /// holds it in use unless `confirm` types back its file's name or id (`reason` for the
    /// log). The holders overridden.
    pub fn delete(
        &self,
        id: &str,
        by: &str,
        confirm: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Value, String> {
        self.keep(json!({"op": "delete", "id": id, "by": by, "confirm": confirm, "reason": reason}))
    }

    /// Makes folder `path` ("Backgrounds/Easter").
    pub fn new_folder(&self, path: &str) -> Result<(), String> {
        if path.trim_matches('/').is_empty() {
            return Err("a folder's name".into());
        }
        std::fs::create_dir_all(folder_in(&self.dir, path)?).map_err(|e| e.to_string())
    }

    /// Removes folder `path` if it is empty.
    pub fn remove_folder(&self, path: &str) -> Result<(), String> {
        let p = folder_in(&self.dir, path)?;
        if p == self.dir {
            return Err("a folder's name".into());
        }
        std::fs::remove_dir(&p).map_err(|_| "only an empty folder can be removed".into())
    }

    /// Moves item `id` to `folder` (made if new; "NAME (2)" beside one of the same name),
    /// its id kept; refused while held in use unless `confirm` types back its file's name
    /// or id. `{"id", "path"}`.
    pub fn move_item(
        &self,
        id: &str,
        folder: &str,
        confirm: Option<&str>,
    ) -> Result<Value, String> {
        self.keep(json!({"op": "move", "id": id, "folder": folder, "confirm": confirm}))
    }

    /// A piece of an upload (`offset` into the file `name` for `folder`): appended to its
    /// `.part` in the uploads folder; the last piece (`last`) hands the file to the
    /// keeper, which moves it into the folder ("NAME (2)" beside one of the name; the item
    /// already there when the same file is). The item's id then.
    pub fn upload(
        &self,
        folder: &str,
        name: &str,
        offset: u64,
        data: &[u8],
        last: bool,
    ) -> Result<Option<String>, String> {
        if self.keeper.is_none() {
            return Err(NO_KEEPER.into());
        }
        let name = name.rsplit(['/', '\\']).next().unwrap_or("");
        if name.is_empty() || name.starts_with('.') || lib::kind_of(name).is_none() {
            return Err("a video, picture or sound file".into());
        }
        // (Not `C:evil.mp4` or `a.mp4:x` on Windows: outside the library, or a hidden
        // stream.)
        if !lib::safe_name(name) || name.contains(':') {
            return Err("a file name without : or other special characters".into());
        }
        // (The folder checked before any piece is kept: the keeper checks it again.)
        folder_in(&self.dir, folder)?;
        // One upload of a name into a folder at a time: its pieces in a folder of its own.
        let key = idn_common::hex::hex(
            &idn_open_protocol::hash::sha256(format!("{folder}\n{name}").as_bytes())[..8],
        );
        let up = self.dir.join(META_DIR).join(UPLOADS_DIR).join(key);
        std::fs::create_dir_all(&up).map_err(|e| e.to_string())?;
        let part = up.join(format!("{name}.part"));
        let have = std::fs::metadata(&part).map_or(0, |m| m.len());
        if offset == 0 && have > 0 {
            let _ = std::fs::remove_file(&part);
        } else if offset != have {
            return Err(format!(
                "upload: expected the piece at {have}, not {offset}"
            ));
        }
        let free = idn_open_protocol::diag::free_space(&self.dir).map(|(f, _)| f);
        upload_fits(free, data.len() as u64)?;
        use std::io::Write;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part)
            .and_then(|mut f| f.write_all(data))
            .map_err(|e| e.to_string())?;
        if !last {
            return Ok(None);
        }
        let whole = up.join(name);
        let r = std::fs::rename(&part, &whole)
            .map_err(|e| e.to_string())
            .and_then(|()| {
                self.keep(
                    json!({"op": "import", "path": whole.to_string_lossy(), "folder": folder}),
                )
            });
        // (Taken in, or refused: its pieces go either way.)
        let _ = std::fs::remove_dir_all(&up);
        let v = r?;
        Ok(Some(v["id"].as_str().unwrap_or("").to_owned()))
    }
}

/// The ids whose facts are kept: the items' and the trash's (put back with them).
fn kept_ids(ix: &Index) -> HashSet<String> {
    ix.items()
        .map(|e| e.id.clone())
        .chain(ix.trash().into_iter().map(|t| t.entry.id))
        .collect()
}

impl Drop for Library {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ytdlp::YtDlp;

    /// A file whose probe keeps running out of time is probed at the next refresh, then
    /// less and less often, up to every 10 minutes; a request's last states are known.
    #[test]
    fn probe_waits_grow_and_finished_requests() {
        let mut b = probe_backoff();
        let secs: Vec<u64> = (0..7).map(|_| b.next().as_secs()).collect();
        assert_eq!(secs, [20, 40, 80, 160, 320, 600, 600]);
        for st in ["done", "failed", "cancelled"] {
            assert!(finished(&json!({"state": st})));
        }
        for st in ["queued", "downloading", "finishing"] {
            assert!(!finished(&json!({"state": st})));
        }
        assert!(!finished(&Value::Null));
    }

    /// Through the index's keeper (a library server here, as the Node runs one): an
    /// upload in pieces becomes an item with a lasting id; a title and tags; a move keeps
    /// the id; a delete of an item in use refused unless its name is typed back, then into
    /// the trash. Without a keeper: refused.
    #[test]
    fn titles_tags_folders_moves_uploads_and_deletes() {
        let dir = idn_common::testing::TempDir::new("data-lib");
        let dl = Arc::new(Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), None)),
            dir.to_path_buf(),
        ));
        let s = lib::server::LibraryServer::open(&dir, "Library").unwrap();
        let keeper: Keeper = {
            let s = s.clone();
            Arc::new(move |v: &Value| s.local(v))
        };
        let l = Library::new(dir.to_path_buf(), dl.clone(), Some(keeper));
        // The sync's size limit: as it is, changed, refused out of bounds.
        assert_eq!(l.sync_max_mb(&json!({})).unwrap()["sync_max_mb"], 1024);
        assert_eq!(l.sync_max_mb(&json!({"mb": 0})).unwrap()["sync_max_mb"], 0);
        assert!(l.sync_max_mb(&json!({"mb": "big"})).is_err());
        // An upload in two pieces.
        assert_eq!(
            l.upload("Sunday", "Welcome.mp4", 0, b"abc", false).unwrap(),
            None
        );
        assert!(l.upload("Sunday", "Welcome.mp4", 7, b"x", false).is_err());
        let id = l
            .upload("Sunday", "Welcome.mp4", 3, b"def", true)
            .unwrap()
            .unwrap();
        assert_eq!(id.len(), 16);
        assert_eq!(
            std::fs::read(dir.join("Sunday/Welcome.mp4")).unwrap(),
            b"abcdef"
        );
        assert!(
            !dir.join(META_DIR)
                .join(UPLOADS_DIR)
                .read_dir()
                .unwrap()
                .any(|_| true)
        );
        assert!(l.upload("", "notes.txt", 0, b"x", true).is_err());
        assert!(l.upload("../x", "a.mp4", 0, b"x", true).is_err());
        // A title and tags, in the catalog.
        l.set_item(&id, "Welcome!", &["intro".into(), " ".into()])
            .unwrap();
        let item = |c: &Value| {
            c["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == id.as_str())
                .cloned()
                .unwrap_or_default()
        };
        let w = item(&l.catalog().unwrap());
        assert_eq!(
            (w["title"].as_str(), w["tags"].clone()),
            (Some("Welcome!"), json!(["intro"]))
        );
        // Moved: the id, title and tags stay.
        l.new_folder("Archive").unwrap();
        let v = l.move_item(&id, "Archive", None).unwrap();
        assert_eq!(
            (v["id"].as_str(), v["path"].as_str()),
            (Some(id.as_str()), Some("Archive/Welcome.mp4"))
        );
        assert_eq!(item(&l.catalog().unwrap())["title"], "Welcome!");
        assert!(l.remove_folder("Archive").is_err(), "not empty");
        // Held in use: not deleted (nor moved) without its name typed back.
        s.marks("show", "set", std::slice::from_ref(&id)).unwrap();
        assert!(
            l.delete(&id, "bob", None, None)
                .unwrap_err()
                .contains("show")
        );
        assert!(l.move_item(&id, "", None).is_err());
        let v = l
            .delete(&id, "bob", Some("Welcome.mp4"), Some("replaced"))
            .unwrap();
        assert_eq!(v["overridden"], json!(["show"]));
        assert!(!dir.join("Archive/Welcome.mp4").exists());
        assert_eq!(s.trash()["items"][0]["id"], id.as_str());
        l.remove_folder("Archive").unwrap();
        assert!(item(&l.catalog().unwrap()).is_null());
        // Without a Node: nothing changed.
        let none = Library::new(dir.to_path_buf(), dl, None);
        assert!(none.set_item(&id, "x", &[]).is_err());
        assert!(none.upload("", "a.mp4", 0, b"x", true).is_err());
    }

    /// A request read while the Node was still writing it (empty, or cut short) is read
    /// again next time, not failed for good; one that stays unreadable fails, said so.
    #[test]
    fn a_half_written_request_is_read_again() {
        let dir = idn_common::testing::TempDir::new("data-req-half");
        std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
        let dl = Arc::new(Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), None)),
            dir.to_path_buf(),
        ));
        let l = Library::new(dir.to_path_buf(), dl, None);
        let req = dir.join(".library/requests/7.json");
        let state = dir.join(".library/requests/7.state");
        for half in ["", "{\"url\": \"https://exa"] {
            std::fs::write(&req, half).unwrap();
            l.requests();
            assert!(!state.exists(), "{half:?}");
        }
        // Still unreadable long after its last write: failed.
        std::fs::File::options()
            .write(true)
            .open(&req)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        l.requests();
        let v: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        assert_eq!(v["state"], "failed");
        assert_eq!(v["error"], "the request can't be read");
    }

    /// A request whose download is no longer listed (forgotten before its end was seen)
    /// ends as failed, not queued for ever.
    #[test]
    fn a_request_whose_download_went_from_the_list_ends() {
        let dir = idn_common::testing::TempDir::new("data-req-gone");
        std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
        let dl = Arc::new(Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), None)),
            dir.to_path_buf(),
        ));
        let l = Library::new(dir.to_path_buf(), dl, None);
        std::fs::write(
            dir.join(".library/requests/7.json"),
            json!({"url": "https://example.com/v"}).to_string(),
        )
        .unwrap();
        l.jobs.lock_ok().insert("7".into(), 999);
        l.requests();
        let state = dir.join(".library/requests/7.state");
        let v: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        assert_eq!(v["state"], "failed", "{v}");
        assert!(l.jobs.lock_ok().is_empty());
    }

    /// The requests are answered while a refresh is slow (they waited
    /// behind it on the same thread).
    #[test]
    fn requests_dont_wait_behind_a_slow_refresh() {
        let dir = idn_common::testing::TempDir::new("data-req-slow");
        std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
        let dl = Arc::new(Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), None)),
            dir.to_path_buf(),
        ));
        // A refresh held up for 8 s (its first step, the keeper's rescan).
        let keeper: Keeper = Arc::new(|v: &Value| -> Result<Value, String> {
            if v["op"] == "rescan" {
                std::thread::sleep(Duration::from_secs(8));
            }
            Err("no index here".into())
        });
        let l = Library::new(dir.to_path_buf(), dl, Some(keeper));
        l.start();
        std::thread::sleep(Duration::from_millis(300));
        // An unreadable request long since written: failed at the next look.
        let req = dir.join(".library/requests/7.json");
        std::fs::write(&req, "").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&req)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
            .unwrap();
        let state = dir.join(".library/requests/7.state");
        let t0 = Instant::now();
        while !state.exists() {
            assert!(
                t0.elapsed() < Duration::from_secs(4),
                "waited behind the refresh"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Partial uploads not written to for a day are removed (others kept); an upload's
    /// piece that would leave the disk under the library's free floor is refused.
    #[test]
    fn abandoned_uploads_go_and_uploads_keep_room() {
        let dir = idn_common::testing::TempDir::new("data-up-sweep");
        let ups = dir.join(META_DIR).join(UPLOADS_DIR);
        let (old, new) = (ups.join("aaaa"), ups.join("bbbb"));
        for d in [&old, &new] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("a.mp4.part"), b"abc").unwrap();
        }
        let day_ago = std::time::SystemTime::now() - Duration::from_secs(25 * 3600);
        std::fs::File::options()
            .write(true)
            .open(old.join("a.mp4.part"))
            .unwrap()
            .set_modified(day_ago)
            .unwrap();
        sweep_uploads(&ups, UPLOAD_ABANDONED);
        assert!(!old.exists(), "abandoned: removed");
        assert!(new.join("a.mp4.part").exists(), "under way: kept");
        // The room left.
        let keep = lib::server::KEEP_FREE;
        assert!(upload_fits(Some(keep + 10), 10).is_ok());
        assert!(
            upload_fits(Some(keep + 9), 10)
                .unwrap_err()
                .contains("no room")
        );
        assert!(upload_fits(None, 10).is_ok());
    }

    /// A program's download request (§D.8), with a stand-in for yt-dlp: picked up,
    /// downloaded into the folder asked for, its state written back with the item.
    #[cfg(unix)]
    #[test]
    fn a_programs_download_request_is_done_into_the_library() {
        use std::os::unix::fs::PermissionsExt;
        let dir = idn_common::testing::TempDir::new("data-req");
        std::fs::create_dir_all(dir.join(".library/requests")).unwrap();
        let fake = dir.join(".fake-yt-dlp");
        std::fs::write(
            &fake,
            "#!/bin/sh\nout=''\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && out=\"$2\"; shift; done\n\
             [ \"$out\" = '' ] && echo 2026.1.1 && exit 0\n\
             d=$(dirname \"$out\"); mkdir -p \"$d\"; printf video > \"$d/Song [x].mp4\"\n\
             echo 'IDNPROG 5 5 NA NA NA'; echo \"IDNFILE $d/Song [x].mp4\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dl = Arc::new(Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), Some(fake))),
            dir.to_path_buf(),
        ));
        let l = Library::new(dir.to_path_buf(), dl, None);
        std::fs::write(
            dir.join(".library/requests/7.json"),
            json!({"url": "https://example.com/v", "choice": "1080p", "title": "Song", "folder": "Sunday"})
                .to_string(),
        )
        .unwrap();
        let state = dir.join(".library/requests/7.state");
        let mut v = Value::Null;
        idn_common::testing::wait_until(Duration::from_secs(5), || {
            l.requests();
            v = std::fs::read(&state)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
            v["state"] == "done" || v["state"] == "failed"
        });
        assert_eq!(v["state"], "done", "{v}");
        assert_eq!(v["item"], "Sunday/Song [x].mp4");
        assert_eq!(
            std::fs::read(dir.join("Sunday/Song [x].mp4")).unwrap(),
            b"video"
        );
        // Done once: not started again.
        l.requests();
        let media = std::fs::read_dir(dir.join("Sunday"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| lib::kind_of(&e.file_name().to_string_lossy()).is_some())
            .count();
        assert_eq!(media, 1);
    }

    /// What a video needs for its preview copy: one when higher than a copy; none when
    /// small already; nothing while its facts are for another file, its height or length
    /// is unknown, or copies are off; made again for other settings, a copy gone, or one
    /// left `making`; a failure kept until the file changes, or until its wait is over.
    #[test]
    fn what_a_video_needs_for_its_preview_copy() {
        let set = Previews::default();
        let file = (40_000_000, 1000);
        let facts = |proxy: Value| {
            json!({"size": 40_000_000, "modified": 1000, "height": 1080, "duration": 60.0,
                   "proxy": proxy})
        };
        let need = |m: &Value| copy_need(m, file, &set, true, 5000);
        assert_eq!(need(&facts(Value::Null)), CopyNeed::Make);
        assert_eq!(
            copy_need(&facts(Value::Null), (1, 1000), &set, true, 5000),
            CopyNeed::Nothing
        );
        let off = Previews { on: false, ..set };
        assert_eq!(
            copy_need(&facts(Value::Null), file, &off, true, 5000),
            CopyNeed::Nothing
        );
        // No picture: sound alone. Not looked at without FFmpeg's programs, or nothing
        // found by the probe: it can't be made.
        assert_eq!(
            need(&json!({"size": 40_000_000, "modified": 1000, "duration": 60.0})),
            CopyNeed::None
        );
        assert_eq!(
            need(&json!({"size": 40_000_000, "modified": 1000, "unprobed": NO_FFMPEG})),
            CopyNeed::Cannot(NO_FFMPEG)
        );
        assert!(matches!(
            need(&json!({"size": 40_000_000, "modified": 1000})),
            CopyNeed::Cannot(w) if w.contains("can't read")
        ));
        // 480 lines at 2 Mbit/s: its own preview.
        let small = json!({"size": 15_000_000, "modified": 1000, "height": 480, "duration": 60.0});
        assert_eq!(
            copy_need(&small, (15_000_000, 1000), &set, true, 5000),
            CopyNeed::None
        );
        let made = json!([540, 1500]);
        let ready = facts(json!({"state": "ready", "size": 1, "height": 540, "made_for": made}));
        assert_eq!(need(&ready), CopyNeed::Nothing);
        assert_eq!(copy_need(&ready, file, &set, false, 5000), CopyNeed::Make);
        let higher = Previews { height: 720, ..set };
        assert_eq!(copy_need(&ready, file, &higher, true, 5000), CopyNeed::Make);
        assert_eq!(
            need(&facts(json!({"state": "none", "made_for": made}))),
            CopyNeed::Nothing
        );
        assert_eq!(
            need(&facts(
                json!({"state": "failed", "error": "x", "retry_at": null, "made_for": made})
            )),
            CopyNeed::Nothing
        );
        assert_eq!(
            need(&facts(
                json!({"state": "failed", "retry_at": 6000, "made_for": made})
            )),
            CopyNeed::Nothing
        );
        assert_eq!(
            need(&facts(
                json!({"state": "failed", "retry_at": 4000, "made_for": made})
            )),
            CopyNeed::Make
        );
        assert_eq!(
            need(&facts(json!({"state": "making", "made_for": made}))),
            CopyNeed::Make
        );
        // The waits: an hour, doubling, at most a day; the time limit grows with the
        // video's length.
        let hours: Vec<u64> = (1..=7)
            .map(|t| copy_retry_wait(t).as_secs() / 3600)
            .collect();
        assert_eq!(hours, [1, 2, 4, 8, 16, 24, 24]);
        assert_eq!(copy_limit(0.0), Duration::from_secs(300));
        assert_eq!(copy_limit(600.0), Duration::from_secs(2100));
    }

    type Fails = Arc<Mutex<Option<CopyFailed>>>;

    /// A library with a keeper (a library server here, as the Node runs one) and a
    /// stand-in for ffmpeg that writes "copy", or fails as told, and counts its runs.
    fn copies_library(
        tag: &str,
    ) -> (
        idn_common::testing::TempDir,
        Arc<lib::server::LibraryServer>,
        Arc<Library>,
        Arc<std::sync::atomic::AtomicUsize>,
        Fails,
    ) {
        let dir = idn_common::testing::TempDir::new(tag);
        let dl = Arc::new(Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), None)),
            dir.to_path_buf(),
        ));
        let s = lib::server::LibraryServer::open(&dir, "Library").unwrap();
        let keeper: Keeper = {
            let s = s.clone();
            Arc::new(move |v: &Value| s.local(v))
        };
        let l = Library::new(dir.to_path_buf(), dl, Some(keeper));
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let fail: Fails = Arc::new(Mutex::new(None));
        let (r, f) = (runs.clone(), fail.clone());
        let maker: CopyMaker = Arc::new(move |_from: &Path, to: &Path, plan: &CopyPlan| {
            r.fetch_add(1, Ordering::SeqCst);
            assert!(plan.limit >= Duration::from_secs(300));
            if let Some(x) = f.lock_ok().take() {
                return Err(x);
            }
            std::fs::write(to, b"copy").map_err(|e| CopyFailed {
                error: e.to_string(),
                again: true,
            })
        });
        *l.copy_maker.lock_ok() = maker;
        (dir, s, l, runs, fail)
    }

    /// Item `path`'s id, its facts written as a probe finds them for its file now.
    fn probed(l: &Library, path: &str, height: u32, duration: f64) -> String {
        let ix = Index::load(l.dir()).unwrap();
        let e = ix.items().find(|e| e.path == path).unwrap().clone();
        l.edit(|items| {
            items.insert(
                e.id.clone(),
                json!({"size": e.size, "modified": e.mtime, "height": height,
                       "duration": duration, "thumb": false}),
            );
        })
        .unwrap();
        e.id
    }

    /// The copies' thread given its videos (as a refresh does), and each looked at.
    fn copies_now(l: &Library) {
        let ix = Index::load(l.dir()).unwrap();
        l.plan_copies(&ix, &lib::read_meta(l.dir()));
        while l.copy_once() {}
    }

    fn copy_state(l: &Library, id: &str) -> Value {
        lib::read_meta(l.dir())
            .get(id)
            .map_or(Value::Null, |m| m["proxy"].clone())
    }

    /// A video higher than a copy gets one, by its id beside its thumbnail, told in the
    /// catalog and served; a small one is its own preview; a picture gets none. Looked at
    /// again: nothing made again; made again for other settings, and when its file
    /// changes (the old copy gone at the refresh).
    #[test]
    fn preview_copies_are_made_judged_and_made_again() {
        let (dir, s, l, runs, _) = copies_library("data-copies");
        let runs = || runs.load(Ordering::SeqCst);
        std::fs::create_dir_all(dir.join("Sunday")).unwrap();
        std::fs::write(dir.join("Sunday/Talk.mp4"), b"a long talk").unwrap();
        std::fs::write(dir.join("Short.mp4"), b"small").unwrap();
        std::fs::write(dir.join("Slide.png"), b"a picture").unwrap();
        s.rescan();
        let talk = probed(&l, "Sunday/Talk.mp4", 1080, 60.0);
        let short = probed(&l, "Short.mp4", 480, 60.0);
        let slide = probed(&l, "Slide.png", 1080, 0.0);
        copies_now(&l);
        assert_eq!(runs(), 1);
        let at = lib::proxy_file(&dir, &talk);
        assert_eq!(std::fs::read(&at).unwrap(), b"copy");
        let p = copy_state(&l, &talk);
        assert_eq!(
            (
                p["state"].as_str(),
                p["size"].as_u64(),
                p["height"].as_u64()
            ),
            (Some("ready"), Some(4), Some(540))
        );
        assert_eq!(copy_state(&l, &short)["state"], "none");
        assert!(copy_state(&l, &slide).is_null());
        // In the catalog, as the thumbnail is; served.
        let c = l.catalog().unwrap();
        let item = |id: &str| {
            c["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|i| i["id"] == id)
                .cloned()
                .unwrap()
        };
        assert_eq!(
            item(&talk)["proxy"],
            json!({"state": "ready", "size": 4, "height": 540})
        );
        assert_eq!(item(&short)["proxy"], json!({"state": "none"}));
        assert!(item(&slide)["proxy"].is_null());
        assert_eq!(l.proxy(&talk), Some(at.clone()));
        assert_eq!(l.proxy(&short), None);
        // Looked at again: nothing made again.
        copies_now(&l);
        assert_eq!(runs(), 1);
        // Other settings: made again.
        assert_eq!(
            l.previews(&json!({"height": 720})).unwrap(),
            json!({"on": true, "height": 720, "kbps": 1500})
        );
        copies_now(&l);
        assert_eq!(runs(), 2);
        assert_eq!(copy_state(&l, &talk)["height"], 720);
        // Its file changed: the old copy gone at the refresh, made again once probed.
        std::fs::write(dir.join("Sunday/Talk.mp4"), b"a longer talk now").unwrap();
        l.refresh();
        assert!(!at.exists());
        assert!(copy_state(&l, &talk).is_null());
        probed(&l, "Sunday/Talk.mp4", 1080, 60.0);
        copies_now(&l);
        assert_eq!(runs(), 3);
        assert!(at.exists());
        // Copies off: none made.
        l.previews(&json!({"on": false})).unwrap();
        std::fs::write(dir.join("Sunday/Talk.mp4"), b"the longest talk yet").unwrap();
        l.refresh();
        probed(&l, "Sunday/Talk.mp4", 1080, 60.0);
        copies_now(&l);
        assert_eq!(runs(), 3);
    }

    /// A copy ffmpeg refused is kept failed with the reason and not tried again; one that
    /// ran out of time is tried again after its wait (an hour first). An item gone from
    /// the library loses its facts and its copy; a copy left half made by a stopped run
    /// is removed.
    #[test]
    fn a_failed_copy_waits_and_a_gone_item_loses_its_copy() {
        let (dir, s, l, runs, fail) = copies_library("data-copies-fail");
        let runs = || runs.load(Ordering::SeqCst);
        std::fs::write(dir.join("Broken.mp4"), b"not a video").unwrap();
        s.rescan();
        let broken = probed(&l, "Broken.mp4", 1080, 30.0);
        *fail.lock_ok() = Some(CopyFailed {
            error: "ffmpeg: Invalid data found when processing input".into(),
            again: false,
        });
        copies_now(&l);
        assert_eq!(runs(), 1);
        let p = copy_state(&l, &broken);
        assert_eq!(
            (p["state"].as_str(), p["error"].as_str()),
            (
                Some("failed"),
                Some("ffmpeg: Invalid data found when processing input")
            )
        );
        assert!(p["retry_at"].is_null());
        assert!(!lib::proxy_file(&dir, &broken).exists());
        let c = l.catalog().unwrap();
        let shown = c["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["id"] == broken.as_str())
            .unwrap()["proxy"]
            .clone();
        assert_eq!(
            shown,
            json!({"state": "failed", "error": "ffmpeg: Invalid data found when processing input"})
        );
        copies_now(&l);
        assert_eq!(runs(), 1, "not tried again");
        // Out of time: tried again after a wait.
        std::fs::write(dir.join("Long.mp4"), b"a long one").unwrap();
        s.rescan();
        let long = probed(&l, "Long.mp4", 720, 30.0);
        *fail.lock_ok() = Some(CopyFailed {
            error: "ffmpeg didn't finish within 390 s: stopped".into(),
            again: true,
        });
        copies_now(&l);
        assert_eq!(runs(), 2);
        let p = copy_state(&l, &long);
        let wait = p["retry_at"].as_u64().unwrap() - idn_common::epoch::secs();
        assert!((3590..=3600).contains(&wait), "{p}");
        assert_eq!(p["tries"], 1);
        copies_now(&l);
        assert_eq!(runs(), 2, "waiting");
        // Its wait over (as if an hour went by): made.
        l.edit(|items| items.get_mut(&long).unwrap()["proxy"]["retry_at"] = json!(1))
            .unwrap();
        copies_now(&l);
        assert_eq!(runs(), 3);
        assert_eq!(copy_state(&l, &long)["state"], "ready");
        // Gone from the library (and not in its trash): forgotten, its copy too.
        let at = lib::proxy_file(&dir, &long);
        assert!(at.exists());
        std::fs::remove_file(dir.join("Long.mp4")).unwrap();
        l.refresh();
        assert!(!at.exists());
        assert!(!lib::read_meta(&dir).contains_key(&long));
        // Half made when the program stopped: removed at start.
        let half = at.with_extension("77.part");
        std::fs::write(&half, b"half").unwrap();
        sweep_copy_parts(&dir);
        assert!(!half.exists());
    }

    /// The H.264 encoder picked from ffmpeg's list: libx264 first, else libopenh264.
    #[test]
    fn the_h264_encoder_picked() {
        let x264 = " V....D libx264              libx264 H.264\n V....D libx264rgb  x";
        let open = " V....D libopenh264          OpenH264 H.264\n V....D h264_vaapi  x";
        assert_eq!(pick_h264(x264), Some("libx264"));
        assert_eq!(pick_h264(open), Some("libopenh264"));
        assert_eq!(pick_h264(&format!("{open}\n{x264}")), Some("libx264"));
        assert_eq!(pick_h264(" V....D h264_nvenc  NVIDIA"), None);
    }

    /// With ffmpeg here (and its H.264 encoder): a real copy of a short test video, 360
    /// lines from 720, H.264 with its sound; a file that isn't a video refused with
    /// ffmpeg's reason, not to be tried again.
    #[test]
    fn a_real_copy_with_ffmpeg() {
        let Some(ff) = program("ffmpeg") else {
            return;
        };
        let dir = idn_common::testing::TempDir::new("data-copy-real");
        let src = dir.join("in.mp4");
        let made = Command::new(ff)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=1280x720:rate=25:duration=3")
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=3"])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&src)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status_within(Duration::from_secs(60))
            .is_ok_and(|s| s.success());
        if !made {
            // (No H.264 encoder in this ffmpeg: copies can't be made here either.)
            return;
        }
        let plan = CopyPlan {
            height: 360,
            kbps: 500,
            limit: Duration::from_secs(120),
        };
        let to = dir.join("out.mp4");
        make_copy(&src, &to, &plan).unwrap();
        match probe(&to) {
            Some(p) => assert_eq!(
                (
                    p["width"].as_u64(),
                    p["height"].as_u64(),
                    p["codec"].as_str(),
                    p["audio_tracks"].as_u64()
                ),
                (Some(640), Some(360), Some("h264"), Some(1)),
                "{p}"
            ),
            None => assert!(std::fs::metadata(&to).unwrap().len() > 1000),
        }
        std::fs::write(dir.join("bad.mp4"), b"not a video").unwrap();
        let e = make_copy(&dir.join("bad.mp4"), &dir.join("bad-out.mp4"), &plan).unwrap_err();
        assert!(!e.again && e.error.starts_with("ffmpeg"), "{e:?}");
    }
}
