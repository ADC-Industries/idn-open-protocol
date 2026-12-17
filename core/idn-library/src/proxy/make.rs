//! Preview copies made ([`super`]): which videos need one, each made with FFmpeg's
//! `ffmpeg` (IDN's programs folder, else the system's), one at a time, gently, and its
//! state written with the item's facts. One maker for both places a library is kept: IDN
//! Data beside the IDN Node (the state in [`crate::META_FILE`]) and a library a program
//! serves itself ([`crate::server::LibraryServer::make_previews`]: the state with the
//! facts its prober found). [`Copies`] holds the videos to look at; a [`CopyStore`] keeps
//! their facts. Here too, for both places: what `ffprobe` says of a file ([`probe`], and
//! the growing waits of one whose probe runs out of time, [`ProbeWaits`]) and an item's
//! thumbnail ([`thumbnail`]). Every program started here ends with the program that
//! started it, killed or crashed.

use super::{Previews, SOUND_KBPS};
use crate::index::Index;
use idn_common::backoff::Backoff;
use idn_common::sync::{CondvarOk as _, LockOk as _};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// A program in IDN's programs folder (the Windows installer puts FFmpeg's there), else
/// the system's.
fn program(name: &str) -> Option<PathBuf> {
    idn_common::paths::find_program(name, true)
}

/// What an item's facts keep (`unprobed`) when this machine lacked FFmpeg's programs as it
/// was looked at: looked at again once both are there.
pub const NO_FFMPEG: &str = "no ffmpeg and ffprobe on this machine";

/// Whether FFmpeg's `ffmpeg` and `ffprobe` programs are there.
pub fn have_ffmpeg() -> bool {
    program("ffprobe").is_some() && program("ffmpeg").is_some()
}

/// Said when FFmpeg's program `name` is in neither IDN's programs folder nor the `PATH`.
fn missing(name: &str) -> String {
    match idn_common::paths::programs_dir() {
        Some(d) => format!(
            "no {name} in IDN's programs folder ({}) or on the PATH",
            d.display()
        ),
        None => format!("no {name} in IDN's programs folder or on the PATH"),
    }
}

/// Whether copies can be made on this machine: `ffmpeg` with an H.264 encoder, and
/// `ffprobe` too when `ffprobe` (no other way to read a video's facts). Why not, naming
/// the program missing.
pub fn can_make(ffprobe: bool) -> Result<(), String> {
    let Some(ff) = program("ffmpeg") else {
        return Err(missing("ffmpeg"));
    };
    if ffprobe && program("ffprobe").is_none() {
        return Err(missing("ffprobe"));
    }
    match h264_encoder(&ff) {
        Some(_) => Ok(()),
        None => Err(NO_H264.into()),
    }
}

const NO_H264: &str = "this machine's ffmpeg has no H.264 encoder (libx264 or libopenh264)";

thread_local! {
    /// The last `probe` on this thread ran out of time.
    static PROBE_TIMED_OUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the last [`probe`] on this thread ran out of time (a slow share, a disk
/// spinning up): to be asked again later, not kept as an item without details.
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

/// How long `ffprobe` may take over a file, and a thumbnail.
const PROBE_LIMIT: Duration = Duration::from_secs(30);

/// Never set: for a program run to its end or its time limit.
static NEVER: AtomicBool = AtomicBool::new(false);

/// What `ffprobe` says of a file: duration, width, height, codec (the video's, else the
/// sound's: an MP3 had none), and whether it has a picture (a sound file's cover); as a
/// [`crate::server::Prober`] gives it. `None` when it can't (no `ffprobe`, not media, out
/// of time: [`probe_timed_out`]).
pub fn probe(path: &Path) -> Option<Value> {
    forget_probe_timeout();
    let mut c = Command::new(program("ffprobe")?);
    c.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(path);
    let out = run_until(&mut c, PROBE_LIMIT, &NEVER);
    if out
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut)
    {
        PROBE_TIMED_OUT.with(|t| t.set(true));
    }
    let out = out.ok()?;
    let v: Value = serde_json::from_slice(&out.out).ok()?;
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

/// Items whose `ffprobe` ran out of time ([`probe_timed_out`]): not probed again until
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

    /// Only the items `keep` says are still there kept.
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        self.0.retain(|id, _| keep(id.as_str()));
    }
}

/// Whether thumbnails can be made on this machine: `ffmpeg`, and `ffprobe` too when
/// `ffprobe` (no other way to read a file's facts). Why not, naming the program missing.
pub fn can_thumb(ffprobe: bool) -> Result<(), String> {
    if program("ffmpeg").is_none() {
        return Err(missing("ffmpeg"));
    }
    if ffprobe && program("ffprobe").is_none() {
        return Err(missing("ffprobe"));
    }
    Ok(())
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
/// s (one file that hangs ffmpeg held everything behind it); stopped at once when `stop`
/// is set. Whether it was made.
pub fn thumbnail(
    path: &Path,
    kind: &str,
    duration: Option<f64>,
    to: &Path,
    stop: &AtomicBool,
) -> bool {
    let Some(ff) = program("ffmpeg") else {
        return false;
    };
    if std::fs::create_dir_all(to.parent().unwrap_or(Path::new("."))).is_err() {
        return false;
    }
    let mut c = Command::new(ff);
    c.args(["-v", "error", "-y"]);
    if kind == "video" {
        let at = duration.map_or(1.0, |d| (d / 10.0).min(60.0));
        c.arg("-ss").arg(format!("{at:.2}"));
    }
    c.arg("-i")
        .arg(path)
        .args(["-frames:v", "1", "-vf", "scale=320:-2", "-q:v", "5"])
        .arg(to);
    run_until(&mut c, PROBE_LIMIT, stop).is_ok_and(|r| r.status.success()) && to.exists()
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
    let hours = 1u64 << tries.saturating_sub(1).min(5);
    Duration::from_secs((hours * 3600).min(86_400))
}

/// A preview copy of the video at `from` made at `to` (MP4, [`super`]): H.264 at most
/// `plan.height` lines (never scaled up; the aspect kept, even sizes; interlaced pictures
/// deinterlaced), about `plan.kbps`, a keyframe every second for scrubbing, the first
/// sound track as stereo AAC; its index at the front (`faststart`) so a player starts at
/// once. Gently: two decoding threads, one filter thread, one encoder (about three cores
/// at most), at the lowest priority, within `plan.limit`; stopped at once when `stop` is
/// set.
pub fn make_copy(
    from: &Path,
    to: &Path,
    plan: &CopyPlan,
    stop: &AtomicBool,
) -> Result<(), CopyFailed> {
    let Some(ff) = program("ffmpeg") else {
        return Err(CopyFailed {
            error: missing("ffmpeg"),
            again: true,
        });
    };
    let Some(encoder) = h264_encoder(&ff) else {
        return Err(CopyFailed {
            error: NO_H264.into(),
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
    .arg(format!("{SOUND_KBPS}k"))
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
    match run_until(&mut c, plan.limit, stop) {
        Ok(r) if r.status.success() && to.is_file() => Ok(()),
        Ok(r) => {
            // (Its last words: why.)
            let why = r.err.lines().rev().find(|l| !l.trim().is_empty());
            Err(CopyFailed {
                error: why
                    .map_or_else(
                        || format!("ffmpeg ended with {}", r.status),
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

/// What a program run by [`run_until`] gave: its exit, its output, its errors' text.
#[derive(Debug)]
struct Ran {
    status: ExitStatus,
    out: Vec<u8>,
    err: String,
}

/// Starts `c` so that it ends with this program, even killed or crashed: on Linux by the
/// parent-death signal ([`idn_common::supervisor::spawn_owned`]), on Windows in the job
/// that kills its processes as this program ends (its priority as [`idn_common::cmd::gently`]
/// set it). A copy under way outlived a host killed mid-copy and finished as an orphan.
fn start(c: &mut Command) -> io::Result<Child> {
    #[cfg(windows)]
    let child = {
        let child = c.spawn()?;
        idn_common::supervisor::in_job(&child);
        child
    };
    #[cfg(not(windows))]
    let child = idn_common::supervisor::spawn_owned(c)?;
    Ok(child)
}

/// Runs `c` (no input; its output and errors taken) until it ends: past `limit`, or once
/// `stop` is set, it and what it started are stopped (a `TimedOut` or `Interrupted`
/// error). It ends with this program too ([`start`]).
fn run_until(c: &mut Command, limit: Duration, stop: &AtomicBool) -> io::Result<Ran> {
    let name = c.get_program().to_string_lossy().into_owned();
    idn_common::cmd::own_group(c);
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = start(c)?;
    // (Its output and errors read on threads of their own: a full pipe would stop it.)
    let (tx, rx) = std::sync::mpsc::channel::<(bool, Vec<u8>)>();
    fn drain(
        pipe: Option<impl io::Read + Send + 'static>,
        is_out: bool,
        tx: &std::sync::mpsc::Sender<(bool, Vec<u8>)>,
    ) {
        if let Some(mut r) = pipe {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut b = Vec::new();
                let _ = r.read_to_end(&mut b);
                let _ = tx.send((is_out, b));
            });
        }
    }
    drain(child.stdout.take(), true, &tx);
    drain(child.stderr.take(), false, &tx);
    drop(tx);
    let end = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            // (A program it started may hold the pipes: what came within 2 s.)
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let drained = Instant::now() + Duration::from_secs(2);
            while let Ok((is_out, b)) =
                rx.recv_timeout(drained.saturating_duration_since(Instant::now()))
            {
                if is_out {
                    out = b;
                } else {
                    err = b;
                }
            }
            return Ok(Ran {
                status,
                out,
                err: String::from_utf8_lossy(&err).into_owned(),
            });
        }
        let stopped = stop.load(Ordering::Relaxed);
        if stopped || Instant::now() >= end {
            idn_common::cmd::kill_all(&mut child);
            let _ = child.wait();
            return Err(if stopped {
                io::Error::new(io::ErrorKind::Interrupted, format!("{name}: stopped"))
            } else {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{name} didn't finish within {} s: stopped",
                        limit.as_secs_f32()
                    ),
                )
            });
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The H.264 encoder ffmpeg at `ff` has, by its list of encoders (asked once a program):
/// libx264, else libopenh264 (FFmpeg's LGPL builds, as shipped with IDN, have only that).
fn h264_encoder(ff: &Path) -> Option<&'static str> {
    static KNOWN: Mutex<BTreeMap<PathBuf, Option<&'static str>>> = Mutex::new(BTreeMap::new());
    if let Some(e) = KNOWN.lock_ok().get(ff) {
        return *e;
    }
    let out = run_until(
        Command::new(ff).args(["-hide_banner", "-encoders"]),
        Duration::from_secs(15),
        &NEVER,
    )
    .ok()
    .filter(|o| o.status.success())?;
    let e = pick_h264(&String::from_utf8_lossy(&out.out));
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
    /// "height"?, "duration"?, "unprobed"?, "proxy"?}`; `Null` when none.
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
    /// A stand-in for [`make_copy`] (tests); `None`: ffmpeg.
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

    /// Copies made by `maker` instead of ffmpeg (a stand-in in tests).
    pub fn set_maker(&self, maker: CopyMaker) {
        *self.maker.lock_ok() = Some(maker);
    }

    /// Whether a stand-in makes the copies ([`set_maker`](Self::set_maker)): no FFmpeg
    /// needed.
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
                    && !e.away
                    && e.kind != crate::recording::KIND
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
        let free = idn_open_protocol::diag::free_space(&self.dir).map(|(f, _)| f);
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
mod tests {
    use super::*;
    use idn_common::cmd::RunWithin as _;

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

    /// Facts kept in memory, as a [`CopyStore`] keeps them.
    struct Kept(Mutex<BTreeMap<String, Value>>);

    impl CopyStore for Kept {
        fn facts(&self, id: &str) -> Value {
            self.0.lock_ok().get(id).cloned().unwrap_or(Value::Null)
        }

        fn set_proxy(
            &self,
            id: &str,
            file: (u64, u64),
            v: Value,
            place: Option<Place<'_>>,
        ) -> bool {
            let mut k = self.0.lock_ok();
            match k.get_mut(id) {
                Some(m)
                    if m["size"].as_u64() == Some(file.0)
                        && m["modified"].as_u64() == Some(file.1) =>
                {
                    m["proxy"] = placed(v, place);
                    true
                }
                _ => false,
            }
        }
    }

    /// A copy said ready whose file was removed, or cut short, is no longer told ready and
    /// is made again; one there, and copies in other states, are left as they are.
    #[test]
    fn a_ready_copy_not_there_is_made_again() {
        let dir = idn_common::testing::TempDir::new("lib-copy-gone");
        let ready = |size: Option<u64>| {
            json!({"size": 40_000_000, "modified": 1000, "height": 1080, "duration": 60.0,
                   "proxy": {"state": "ready", "size": size, "height": 540,
                             "made_for": [540, 1500]}})
        };
        let (here, gone, short, nosize) = ("a", "b", "c", "d");
        for (id, bytes) in [(here, 4), (short, 2), (nosize, 9)] {
            let at = super::super::proxy_file(&dir, id);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, vec![0u8; bytes]).unwrap();
        }
        let failed = json!({"state": "failed", "error": "x", "retry_at": null});
        assert!(!ready_but_gone(&dir, here, &ready(Some(4))["proxy"]));
        assert!(ready_but_gone(&dir, gone, &ready(Some(4))["proxy"]));
        assert!(ready_but_gone(&dir, short, &ready(Some(4))["proxy"]));
        assert!(!ready_but_gone(&dir, nosize, &ready(None)["proxy"]));
        assert!(!ready_but_gone(&dir, gone, &failed));
        assert!(!ready_but_gone(&dir, gone, &Value::Null));
        let mut known: BTreeMap<String, Value> = [
            (here, ready(Some(4))),
            (gone, ready(Some(4))),
            (short, ready(Some(4))),
            (nosize, ready(None)),
        ]
        .into_iter()
        .map(|(id, m)| (id.to_owned(), m))
        .collect();
        let store = Kept(Mutex::new(known.clone()));
        let c = Copies::new(&dir, Arc::new(AtomicBool::new(false)));
        assert_eq!(c.forget_gone(&store, &mut known), 2);
        for id in [gone, short] {
            assert!(known[id]["proxy"].is_null(), "{id}");
            assert!(store.facts(id)["proxy"].is_null(), "{id}");
        }
        for id in [here, nosize] {
            assert_eq!(known[id]["proxy"]["state"], "ready", "{id}");
            assert_eq!(store.facts(id)["proxy"]["state"], "ready", "{id}");
        }
        // Not told ready now: to be made again.
        let set = Previews::default();
        assert_eq!(
            copy_need(&known[gone], (40_000_000, 1000), &set, true, 5000),
            CopyNeed::Make
        );
        assert_eq!(c.forget_gone(&store, &mut known), 0);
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

    /// A program missing is named, with where it was looked for.
    #[test]
    fn a_missing_program_is_named() {
        let m = missing("ffmpeg");
        assert!(m.starts_with("no ffmpeg in IDN's programs folder"), "{m}");
        assert!(m.ends_with("or on the PATH"), "{m}");
    }

    /// A program that runs too long, or is told to stop, is stopped at once; its errors'
    /// text is kept when it ends by itself.
    #[cfg(unix)]
    #[test]
    fn a_copy_is_stopped_when_told() {
        let stop = AtomicBool::new(false);
        let mut c = Command::new("sh");
        c.args(["-c", "echo said; echo why >&2; exit 3"]);
        let r = run_until(&mut c, Duration::from_secs(10), &stop).unwrap();
        assert_eq!(
            (r.status.code(), r.out.as_slice(), r.err.trim()),
            (Some(3), &b"said\n"[..], "why")
        );
        let t0 = Instant::now();
        let e = run_until(
            Command::new("sleep").arg("30"),
            Duration::from_millis(200),
            &stop,
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        stop.store(true, Ordering::Relaxed);
        let e = run_until(
            Command::new("sleep").arg("30"),
            Duration::from_secs(60),
            &stop,
        )
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    /// With ffmpeg here (and its H.264 encoder): a real copy of a short test video, 360
    /// lines from 720, H.264 with its sound; a file that isn't a video refused with
    /// ffmpeg's reason, not to be tried again.
    #[test]
    fn a_real_copy_with_ffmpeg() {
        let Some(ff) = program("ffmpeg") else {
            return;
        };
        let dir = idn_common::testing::TempDir::new("lib-copy-real");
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
        let stop = AtomicBool::new(false);
        let to = dir.join("out.mp4");
        make_copy(&src, &to, &plan, &stop).unwrap();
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
        let e =
            make_copy(&dir.join("bad.mp4"), &dir.join("bad-out.mp4"), &plan, &stop).unwrap_err();
        assert!(!e.again && e.error.starts_with("ffmpeg"), "{e:?}");
        // Its thumbnail: a JPEG 320 wide, in a folder made for it; none of a file that
        // isn't media.
        let thumb = dir.join("thumbs/t.jpg");
        assert!(thumbnail(&src, "video", Some(3.0), &thumb, &stop));
        let jpeg = std::fs::read(&thumb).unwrap();
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert!(!thumbnail(
            &dir.join("bad.mp4"),
            "video",
            None,
            &dir.join("thumbs/bad.jpg"),
            &stop
        ));
    }

    /// A probe that keeps running out of time waits for the next look, then longer each
    /// time up to 10 minutes; its file changed, from the first wait again; probed, none.
    #[test]
    fn probe_waits_grow() {
        let mut b = probe_backoff();
        let secs: Vec<u64> = (0..7).map(|_| b.next().as_secs()).collect();
        assert_eq!(secs, [20, 40, 80, 160, 320, 600, 600]);
        let mut w = ProbeWaits::default();
        let file = (100, 5);
        assert!(!w.waiting("a", file));
        w.timed_out("a", file);
        assert!(w.waiting("a", file));
        assert!(!w.waiting("a", (101, 6)), "another file: not waiting");
        assert!(!w.waiting("b", file));
        let next = |w: &ProbeWaits| w.0["a"].next.duration_since(Instant::now()).as_secs();
        assert!((15..=20).contains(&next(&w)));
        w.timed_out("a", file);
        assert!((35..=40).contains(&next(&w)));
        w.timed_out("a", (101, 6));
        assert!((15..=20).contains(&next(&w)), "a changed file starts again");
        w.retain(|id| id != "a");
        assert!(!w.waiting("a", (101, 6)));
        w.timed_out("b", file);
        w.probed("b");
        assert!(!w.waiting("b", file));
    }

    /// Thumbnails for videos and pictures; a sound file's only from its cover; none for
    /// other kinds.
    #[test]
    fn what_gets_a_thumbnail() {
        let none = Value::Null;
        assert!(wants_thumb("video", &none));
        assert!(wants_thumb("picture", &json!({"width": 10})));
        assert!(!wants_thumb("sound", &none));
        assert!(!wants_thumb("sound", &json!({"picture": false})));
        assert!(wants_thumb("sound", &json!({"picture": true})));
        assert!(!wants_thumb("font", &none));
        assert!(!wants_thumb("recording", &none));
    }

    /// The program the next test runs as (`IDN_LIB_ORPHAN_CHILD` set, the PID file in it):
    /// a long `sleep` started as the library starts its programs, its PID written.
    #[cfg(target_os = "linux")]
    #[test]
    fn orphan_child_runner() {
        let Some(at) = std::env::var_os("IDN_LIB_ORPHAN_CHILD") else {
            return;
        };
        let at = PathBuf::from(at);
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(format!("echo $$ > '{}'; exec sleep 60", at.display()));
        let _ = run_until(&mut c, Duration::from_secs(60), &NEVER);
    }

    /// A program the library started ends with the library's program, killed: not left
    /// running as an orphan (a copy under way finished and left its part file).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_ends_when_its_program_is_killed() {
        let dir = idn_common::testing::TempDir::new("lib-orphan");
        let at = dir.join("pid");
        let mut runner = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "proxy::make::tests::orphan_child_runner",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("IDN_LIB_ORPHAN_CHILD", &at)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = |at: &Path| {
            std::fs::read_to_string(at)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok())
        };
        assert!(
            idn_common::testing::wait_until(Duration::from_secs(20), || pid(&at).is_some()),
            "the runner never started its program"
        );
        let child = pid(&at).unwrap();
        // (Gone, or a zombie not yet taken by whoever adopted it.)
        let alive = |p: u32| {
            std::fs::read_to_string(format!("/proc/{p}/stat")).is_ok_and(|s| {
                s.rsplit_once(')')
                    .is_some_and(|(_, r)| !r.trim_start().starts_with('Z'))
            })
        };
        assert!(alive(child));
        runner.kill().unwrap();
        let _ = runner.wait();
        assert!(
            idn_common::testing::wait_until(Duration::from_secs(5), || !alive(child)),
            "its program outlived it"
        );
    }
}
