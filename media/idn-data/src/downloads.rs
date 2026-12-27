//! Video downloads (idn-data.md §D.6, roadmap R.22): a link's formats read first and
//! offered in plain words, then the chosen one fetched by yt-dlp ([`crate::ytdlp`]) into
//! the media folder as an MP4 (video and sound joined by FFmpeg), with its progress.

use crate::gate::{self, Gate};
use crate::ytdlp::{self, YtDlp};
use idn_common::cmd::{RunWithin as _, kill_all};
use idn_common::code::with_code;
use idn_common::ffmpeg::{Missing, Program};
use idn_common::sync::LockOk as _;
use idn_common::text::{UrlMask, url_masked};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The ready-made choices: id, what the panel calls it.
pub const PRESETS: [(&str, &str); 4] = [
    (
        "1080p",
        "1080p (H.264 where there is one: plays on every machine)",
    ),
    ("4k", "Best up to 4K"),
    ("best", "Best available"),
    ("audio", "Sound only (M4A)"),
];

/// What a copy-protected video's lookup or download says.
const DRM: &str = "this video is copy-protected (DRM): it can't be downloaded";

/// The file's name: the video's title and id, then the picture size, frame rate, HDR and
/// codec of what was chosen ("Easter [aqz-KE-bpKQ] 2160p60 VP9.mp4"; sound alone, or a
/// file's own address, just "TITLE [ID]"), so two choices never share a file and the same
/// choice again finds the one it made. The codec and HDR are named plainly by
/// [`NAMES`] first.
const FILE_NAME: &str = "%(title).150B [%(id)s]%(height& {}p|)s%(fps&{:.0f}|)s%(dynamic_range& {}|)s%(vcodec& {}|)s.%(ext)s";

/// yt-dlp's `--replace-in-metadata` for [`FILE_NAME`], after the format is chosen
/// ("video"): codec ids as plain names, nothing for SDR or no picture.
const NAMES: [(&str, &str, &str); 7] = [
    ("video:vcodec", "^(avc|h264).*", "H.264"),
    ("video:vcodec", "^(hev|hvc|h265).*", "HEVC"),
    ("video:vcodec", "^vp0?9.*", "VP9"),
    ("video:vcodec", "^av0?1.*", "AV1"),
    ("video:vcodec", "^none$", ""),
    ("video:dynamic_range", "^SDR$", ""),
    ("video:dynamic_range", "^HDR.*", "HDR"),
];

/// The most yt-dlp may answer about one link.
const INFO_MOST: usize = 32 * 1024 * 1024;
/// How much of what yt-dlp says of its errors is kept, the last of it.
const ERRORS_KEPT: usize = 64 * 1024;
/// The longest line read whole.
const LINE_MOST: u64 = 64 * 1024;
/// How often the room on the disk is looked at while a download runs.
const ROOM_EVERY: Duration = Duration::from_secs(1);

/// How big a download may be, and what it leaves free on the media disk.
#[derive(Clone)]
struct Limits {
    /// Bytes; 0: no limit.
    most: u64,
    keep_free: u64,
    /// The free bytes on a folder's disk (`None`: not known).
    free: fn(&Path) -> Option<u64>,
}

impl Limits {
    /// As the switches say: `IDN_DATA_DOWNLOAD_MAX_GB`, `IDN_DATA_DOWNLOAD_KEEP_FREE_GB`.
    fn from_env() -> Limits {
        let gb = |name: &str, or: u64| {
            idn_common::switches::value(name)
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(or)
                .saturating_mul(1 << 30)
        };
        Limits {
            most: gb("IDN_DATA_DOWNLOAD_MAX_GB", 64),
            keep_free: gb("IDN_DATA_DOWNLOAD_KEEP_FREE_GB", 2),
            free: idn_open_protocol::diag::free_room,
        }
    }

    /// Why nothing more is to be written into `folder`, if so.
    fn no_room(&self, folder: &Path) -> Option<String> {
        let free = (self.free)(folder).filter(|f| *f < self.keep_free)?;
        Some(format!(
            "no room: {} MB free on the media disk (and {} GB kept free)",
            free / 1_000_000,
            self.keep_free >> 30
        ))
    }

    /// Why a download of `bytes` is too big, if so.
    fn too_big(&self, bytes: u64) -> Option<String> {
        (self.most > 0 && bytes > self.most).then(|| {
            format!(
                "too big: a download has at most {} GB (IDN_DATA_DOWNLOAD_MAX_GB)",
                self.most >> 30
            )
        })
    }
}

/// `url` as it is shown: no login, no query, no fragment (a sign-in or a signed key may be
/// in any of them).
fn shown(url: &str) -> String {
    let mask = UrlMask {
        mark: "•••",
        keep_user: false,
        query_keys: None,
    };
    url_masked(url.split('#').next().unwrap_or(url), &mask)
}

/// What yt-dlp said of `url`, the link in it as it is [`shown`], and no login or query of it
/// elsewhere in the text.
fn hidden(text: &str, url: &str) -> String {
    let mut s = text.replace(url, &shown(url));
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (before, query) = rest.split_once('?').unwrap_or((rest, ""));
    let login = before.rsplit_once('@').map_or("", |(l, _)| l);
    let password = login.split_once(':').map_or("", |(_, p)| p);
    for secret in [login, password, query] {
        // (A short one would take ordinary words out of the text.)
        if secret.len() >= 4 {
            s = s.replace(secret, "•••");
        }
    }
    s
}

/// `url` as a line of yt-dlp's list of links ([`given`]): what isn't ASCII after its host is
/// written `%XX` (the program reads its input in the system's code page).
fn as_line(url: &str) -> Vec<u8> {
    let host = url.find("://").map_or(0, |i| i + 3);
    let host = url[host..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |i| host + i);
    let mut line = url.as_bytes()[..host].to_vec();
    for b in url[host..].bytes() {
        if b.is_ascii() {
            line.push(b);
        } else {
            line.extend_from_slice(format!("%{b:02X}").as_bytes());
        }
    }
    line.push(b'\n');
    line
}

/// yt-dlp reads its links from its input: an argument is shown to every user of the machine,
/// with a sign-in in it.
const LINKS_FROM_INPUT: [&str; 2] = ["--batch-file", "-"];

/// The way out for `cmd` (yt-dlp, not started yet): a [`Gate`] that lets nothing through to
/// this machine, open while the answer is held. None with `--local-feeds`, nor on a machine
/// whose environment names a proxy for everything: then every request is that proxy's to
/// make, on this machine's own behalf none.
fn way_out(cmd: &mut Command) -> Result<Option<Gate>, String> {
    if crate::LOCAL_FEEDS.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let set = |k: &str| {
        [k.to_owned(), k.to_uppercase()]
            .iter()
            .any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
    };
    if set("all_proxy") || (set("http_proxy") && set("https_proxy")) {
        gate::without_exceptions(cmd);
        return Ok(None);
    }
    let gate = Gate::open(Arc::new(|a| idn_common::net::elsewhere(a.ip())))
        .map_err(|e| format!("the download's way out: {e}"))?;
    gate.lead(cmd);
    Ok(Some(gate))
}

/// The finished downloads and jobs kept in the list, at most.
const MAX_JOBS: usize = 100;

/// A codec's plain name and whether machines decode it in hardware (`hw`: "every",
/// "most" or "newer").
pub fn codec(vcodec: &str) -> (&'static str, &'static str) {
    let v = vcodec.to_ascii_lowercase();
    if v.starts_with("avc") || v.starts_with("h264") {
        ("H.264", "every")
    } else if v.starts_with("hev") || v.starts_with("hvc") || v.starts_with("h265") {
        ("HEVC", "most")
    } else if v.starts_with("vp09") || v.starts_with("vp9") {
        ("VP9", "most")
    } else if v.starts_with("av01") || v.starts_with("av1") {
        ("AV1", "newer")
    } else {
        ("other", "most")
    }
}

fn size_text(b: f64) -> String {
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else {
        format!("{:.0} MB", (b / 1e6).max(1.0))
    }
}

/// yt-dlp's `-J` description of a link, as the panel offers it: title, uploader, length,
/// thumbnail, the presets, and each picture size worth choosing (one a resolution, frame
/// rate and codec: the largest), highest first, with its size including the best sound.
pub fn formats_of(info: &Value) -> Value {
    let all = info["formats"].as_array().cloned().unwrap_or_default();
    // Copy-protected formats can't be downloaded: not offered. yt-dlp may say so only for
    // the whole video (`_has_drm`, every format's own `has_drm` false: a Vimeo player
    // link).
    let whole = info["_has_drm"] == true;
    let fmts: Vec<Value> = all
        .iter()
        .filter(|f| !whole && f["has_drm"] != true)
        .cloned()
        .collect();
    let duration = info["duration"].as_f64();
    // The site's size (known), else the bitrate (kbit/s) times the length: an estimate,
    // high for a stream's (HLS) whose bitrate is its peak (2.2 GB said, a
    // 1.36 GB file).
    let known = |f: &Value| {
        f["filesize"]
            .as_f64()
            .or_else(|| f["filesize_approx"].as_f64())
    };
    let size = |f: &Value| known(f).or_else(|| Some(f["tbr"].as_f64()? * 125.0 * duration?));
    let hls = |f: &Value| {
        f["protocol"]
            .as_str()
            .is_some_and(|p| p.starts_with("m3u8"))
    };
    let audio = fmts
        .iter()
        .filter(|f| f["vcodec"] == "none" && f["acodec"] != "none")
        .filter_map(size)
        .fold(0.0, f64::max);
    // The rank within a choice: frame rate, a size the site gives, not a stream, bitrate.
    type Rank = (i64, bool, bool, f64);
    let mut best: BTreeMap<(i64, i64, &'static str, bool), (Rank, Value)> = BTreeMap::new();
    for f in &fmts {
        let v = f["vcodec"].as_str().unwrap_or("none");
        let h = f["height"].as_i64().unwrap_or(0);
        if v == "none" || h == 0 {
            continue;
        }
        let fps = f["fps"].as_f64().unwrap_or(30.0).round() as i64;
        let (name, hw) = codec(v);
        let with_sound = f["acodec"].as_str().is_some_and(|a| a != "none");
        let bytes = size(f).map(|s| s + if with_sound { 0.0 } else { audio });
        let estimate = known(f).is_none();
        let tbr = f["tbr"].as_f64().unwrap_or(0.0);
        let hdr = f["dynamic_range"].as_str().is_some_and(|d| d != "SDR");
        let label = format!(
            "{h}p{} · {name}{}{}",
            if fps > 30 {
                fps.to_string()
            } else {
                String::new()
            },
            if hdr { " HDR" } else { "" },
            bytes
                .map(|b| format!(" · {}{}", if estimate { "~" } else { "" }, size_text(b)))
                .unwrap_or_default(),
        );
        let entry = json!({
            "id": f["format_id"], "label": label, "height": h, "fps": fps, "codec": name,
            "hw": hw, "hdr": hdr, "size": bytes, "sound": with_sound,
        });
        // Frame rates up to 30 are one choice (the label doesn't tell them apart): the
        // highest of them wins, as the higher bitrate does.
        let key = (-h, -fps.max(30), name, hdr);
        let rank = (fps, !estimate, !hls(f), tbr);
        if best
            .get(&key)
            .is_none_or(|(t, _)| rank.partial_cmp(t) == Some(std::cmp::Ordering::Greater))
        {
            best.insert(key, (rank, entry));
        }
    }
    json!({
        "title": info["title"], "uploader": info["uploader"], "duration": info["duration"],
        "thumbnail": info["thumbnail"], "url": info["webpage_url"],
        "presets": PRESETS.iter().map(|(id, l)| json!({"id": id, "label": l})).collect::<Vec<_>>(),
        "formats": best.into_values().map(|(_, v)| v).collect::<Vec<_>>(),
        "drm": all.len() > fmts.len(),
        "drm_only": !all.is_empty() && fmts.is_empty(),
    })
}

/// yt-dlp's format and sort for a choice: a preset's id, or a format id from
/// [`formats_of`] (with the best sound added when it has none).
pub fn selection(choice: &str) -> Result<Vec<String>, String> {
    let a = |x: &[&str]| x.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    Ok(match choice {
        "1080p" | "" => a(&[
            "-f",
            "bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b",
            "-S",
            "vcodec:h264,res,acodec:m4a",
        ]),
        "4k" => a(&[
            "-f",
            "bv*[height<=2160]+ba/b[height<=2160]/bv*+ba/b",
            "-S",
            "res,fps,vcodec:h264,acodec:m4a",
        ]),
        "best" => a(&["-f", "bv*+ba/b", "-S", "acodec:m4a"]),
        "audio" => a(&["-f", "ba[acodec^=mp4a]/ba/b", "-x", "--audio-format", "m4a"]),
        id if id.starts_with(|c: char| c.is_ascii_alphanumeric())
            && id.len() <= 40
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) =>
        {
            vec!["-f".into(), format!("{id}+ba[acodec^=mp4a]/{id}+ba/{id}")]
        }
        _ => return Err(format!("choice {choice:?}: a preset or a format id")),
    })
}

/// A download's state.
/// Downloads running at once at most.
const MAX_RUNNING: usize = 4;

impl JobState {
    /// Done, failed or cancelled.
    pub fn finished(&self) -> bool {
        matches!(
            self,
            JobState::Done { .. } | JobState::Failed(_) | JobState::Cancelled
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobState {
    Starting,
    /// Fetching part `part` (1: the video, 2: the sound), `done` of `total` bytes.
    Downloading {
        part: u32,
        done: u64,
        total: Option<u64>,
        speed: Option<f64>,
        eta: Option<u64>,
    },
    /// Joining video and sound, making the MP4.
    Finishing,
    Done {
        file: PathBuf,
        size: u64,
        /// The same choice had made it before: nothing fetched.
        already: bool,
    },
    Failed(String),
    Cancelled,
}

struct Job {
    id: u64,
    url: String,
    choice: String,
    folder: PathBuf,
    title: String,
    state: JobState,
    started: Instant,
    child: Option<Arc<Mutex<Child>>>,
}

struct Inner {
    tool: Arc<YtDlp>,
    media: PathBuf,
    jobs: Mutex<Vec<Job>>,
    next: AtomicU64,
    version: Arc<idn_common::sync::Version>,
    limits: Limits,
}

/// The downloads, into `media`.
pub struct Downloads {
    inner: Arc<Inner>,
}

impl Downloads {
    pub fn new(tool: Arc<YtDlp>, media: PathBuf) -> Downloads {
        Self::with_version(tool, media, Arc::new(idn_common::sync::Version::at(1)))
    }

    /// [`new`](Self::new), changes counted on `version` (shared with the feeds).
    pub fn with_version(
        tool: Arc<YtDlp>,
        media: PathBuf,
        version: Arc<idn_common::sync::Version>,
    ) -> Downloads {
        Self::with_limits(tool, media, version, Limits::from_env())
    }

    fn with_limits(
        tool: Arc<YtDlp>,
        media: PathBuf,
        version: Arc<idn_common::sync::Version>,
        limits: Limits,
    ) -> Downloads {
        Downloads {
            inner: Arc::new(Inner {
                tool,
                media,
                jobs: Mutex::new(Vec::new()),
                next: AtomicU64::new(1),
                version,
                limits,
            }),
        }
    }

    /// The yt-dlp it uses.
    pub fn tool(&self) -> &Arc<YtDlp> {
        &self.inner.tool
    }

    /// The media folder.
    pub fn media(&self) -> &PathBuf {
        &self.inner.media
    }

    /// What a link offers ([`formats_of`]): asks yt-dlp (fetching it the first time).
    pub fn formats(&self, url: &str) -> Result<Value, String> {
        check_url(url)?;
        let prog = self.inner.tool.program()?;
        let mut cmd = ytdlp::command(&prog);
        let _gate = way_out(&mut cmd)?;
        let out = cmd
            .args([
                "-J",
                // What it writes to a pipe, as UTF-8 whatever the system's code page.
                "--encoding",
                "utf-8",
                "--no-playlist",
                "--no-warnings",
                "--no-colors",
            ])
            .args(LINKS_FROM_INPUT)
            // (A minute at most: a hanging site held the panel's thread for good.)
            .output_given(&as_line(url), std::time::Duration::from_secs(60), INFO_MOST)
            .map_err(|e| format!("yt-dlp: {e}"))?;
        if !out.status.success() {
            let said = last_error(&String::from_utf8_lossy(&out.stderr));
            return Err(hidden(&said, url));
        }
        let info: Value =
            serde_json::from_slice(&out.stdout).map_err(|e| format!("yt-dlp's answer: {e}"))?;
        let f = formats_of(&info);
        if f["drm_only"] == true {
            return Err(DRM.into());
        }
        Ok(f)
    }

    /// Starts downloading `url` as `choice` ([`selection`]); its job's id.
    pub fn start(&self, url: &str, choice: &str, title: &str) -> Result<u64, String> {
        self.start_in(url, choice, title, "")
    }

    /// As [`Downloads::start`], into `folder` of the media folder ("Sunday",
    /// "Backgrounds/Easter"; made if new): the library's folders (R.23).
    pub fn start_in(
        &self,
        url: &str,
        choice: &str,
        title: &str,
        folder: &str,
    ) -> Result<u64, String> {
        check_url(url)?;
        let sel = selection(choice)?;
        let out = folder_in(&self.inner.media, folder)?;
        if let Some(why) = self.inner.limits.no_room(&self.inner.media) {
            return Err(why);
        }
        let id = self.inner.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut jobs = self.inner.jobs.lock_ok();
            // Two of the same would write the same file (not yet started counts: it went
            // through before yt-dlp was running).
            if jobs.iter().any(|j| {
                !j.state.finished() && j.url == url && j.choice == choice && j.folder == out
            }) {
                return Err("that download is already running".into());
            }
            // A few at once (a program asking for hundreds started hundreds of
            // yt-dlp).
            if jobs.iter().filter(|j| !j.state.finished()).count() >= MAX_RUNNING {
                return Err(format!(
                    "{MAX_RUNNING} downloads are running: wait for one to end"
                ));
            }
            jobs.push(Job {
                id,
                url: url.to_owned(),
                choice: choice.to_owned(),
                folder: out.clone(),
                title: if title.trim().is_empty() {
                    shown(url)
                } else {
                    title.trim().to_owned()
                },
                state: JobState::Starting,
                started: Instant::now(),
                child: None,
            });
            // The oldest finished ones go (not one still starting: it ran on unseen).
            while jobs.len() > MAX_JOBS {
                match jobs.iter().position(|j| j.state.finished()) {
                    Some(k) => {
                        jobs.remove(k);
                    }
                    None => break,
                }
            }
        }
        changed(&self.inner);
        let inner = self.inner.clone();
        let url = url.to_owned();
        std::thread::spawn(move || run(&inner, id, &url, sel, &out));
        Ok(id)
    }

    /// Stops job `id` (its part-file is left for yt-dlp to go on with next time): yt-dlp
    /// and everything it started (the one-file yt-dlp is a starter and the program it
    /// unpacks; FFmpeg), so nothing goes on writing the part-file.
    pub fn cancel(&self, id: u64) -> Result<(), String> {
        let mut jobs = self.inner.jobs.lock_ok();
        let j = jobs
            .iter_mut()
            .find(|j| j.id == id)
            .ok_or("no such download")?;
        if let Some(c) = j.child.take() {
            kill_all(&mut c.lock_ok());
            j.state = JobState::Cancelled;
        } else if !j.state.finished() {
            // Not started yet (yt-dlp still being fetched): it won't be (it went ahead).
            j.state = JobState::Cancelled;
        }
        drop(jobs);
        changed(&self.inner);
        Ok(())
    }

    /// Job `id`'s state now.
    pub fn job_state(&self, id: u64) -> Option<JobState> {
        self.inner
            .jobs
            .lock_ok()
            .iter()
            .find(|j| j.id == id)
            .map(|j| j.state.clone())
    }

    /// Takes finished job `id` off the list (its file stays).
    pub fn forget(&self, id: u64) -> Result<(), String> {
        let mut jobs = self.inner.jobs.lock_ok();
        let k = jobs
            .iter()
            .position(|j| j.id == id && j.state.finished())
            .ok_or("no such finished download")?;
        jobs.remove(k);
        drop(jobs);
        changed(&self.inner);
        Ok(())
    }

    /// The jobs (newest first), yt-dlp's state and the media folder's files:
    /// `{"downloads": [...], "yt_dlp": {...}, "media": {"folder", "files": [...]}}`.
    pub fn state(&self) -> Value {
        let jobs = self.inner.jobs.lock_ok();
        let list: Vec<Value> = jobs
            .iter()
            .rev()
            .map(|j| {
                let mut v = json!({"id": j.id, "url": shown(&j.url), "choice": j.choice, "title": j.title,
                                   "for_s": j.started.elapsed().as_secs()});
                match &j.state {
                    JobState::Starting => v["state"] = json!("starting"),
                    JobState::Downloading {
                        part,
                        done,
                        total,
                        speed,
                        eta,
                    } => {
                        v["state"] = json!("downloading");
                        v["part"] = json!(part);
                        v["done"] = json!(done);
                        v["total"] = json!(total);
                        v["speed"] = json!(speed);
                        v["eta"] = json!(eta);
                    }
                    JobState::Finishing => v["state"] = json!("finishing"),
                    JobState::Done {
                        file,
                        size,
                        already,
                    } => {
                        v["state"] = json!("done");
                        v["already"] = json!(already);
                        v["file"] = json!(file.file_name().map(|f| f.to_string_lossy()));
                        v["size"] = json!(size);
                    }
                    JobState::Failed(e) => {
                        v["state"] = json!("failed");
                        v["error"] = json!(e);
                    }
                    JobState::Cancelled => v["state"] = json!("cancelled"),
                }
                with_code(v)
            })
            .collect();
        drop(jobs);
        let t = self.inner.tool.state();
        let mut files: Vec<(String, u64)> = std::fs::read_dir(&self.inner.media)
            .map(|d| {
                d.filter_map(Result::ok)
                    .filter_map(|e| {
                        let name = e.file_name().to_string_lossy().into_owned();
                        let m = e.metadata().ok()?;
                        (m.is_file() && !name.ends_with(".part") && !name.ends_with(".ytdl"))
                            .then_some((name, m.len()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        files.sort();
        json!({
            "downloads": list,
            "yt_dlp": {"path": t.path, "version": t.version, "checked": t.checked,
                       "error": t.error, "managed": t.managed},
            "ffmpeg": Program::Ffmpeg.find().ok(),
            "media": {"folder": self.inner.media, "files": files.iter()
                .map(|(n, s)| json!({"name": n, "size": s})).collect::<Vec<_>>()},
        })
    }

    /// The state's version (it goes up with every change).
    pub fn version(&self) -> u64 {
        self.inner.version.current()
    }

    /// Waits up to `timeout` for the version to pass `after`.
    pub fn wait_change(&self, after: u64, timeout: Duration) {
        self.inner.version.wait_past(after, timeout);
    }
}

/// `folder` inside `media`: each part a plain name ([`idn_common::fsutil::safe_name`]:
/// no `..`, nothing hidden, nothing Windows refuses or changes), of at most 100 bytes.
pub fn folder_in(media: &std::path::Path, folder: &str) -> Result<PathBuf, String> {
    let mut p = media.to_path_buf();
    // A folder already there (made in a file manager: "Aux", "Songs.") is still reached
    // when it is merely not Windows-safe; a new one must be.
    let there = |p: &std::path::Path, part: &str| {
        !part.starts_with('.')
            && !part.contains(['\\', ':'])
            && !part.chars().any(char::is_control)
            && p.join(part).is_dir()
    };
    for part in folder.split('/').filter(|x| !x.is_empty()) {
        if !(idn_common::fsutil::safe_name(part) || there(&p, part)) || part.len() > 100 {
            return Err(format!("folder {folder:?}: plain names, / between them"));
        }
        p.push(part);
    }
    Ok(p)
}

fn check_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if !(u.starts_with("http://") || u.starts_with("https://"))
        || u.len() > 2000
        || u.chars().any(char::is_whitespace)
    {
        return Err("a link: an http:// or https:// address".into());
    }
    if !crate::LOCAL_FEEDS.load(Ordering::Relaxed) {
        check_host(u, idn_common::net::elsewhere)?;
    }
    Ok(())
}

/// The link's host is looked up and every address it gives must pass `ok`, so that a link to
/// this machine is refused at once. Off with `--local-feeds` ([`crate::LOCAL_FEEDS`]), as for
/// feeds. What it leads to is checked as it is connected to ([`way_out`]).
fn check_host(u: &str, ok: fn(std::net::IpAddr) -> bool) -> Result<(), String> {
    let (rest, port) = match u.split_once("://") {
        Some(("https", r)) => (r, 443),
        Some((_, r)) => (r, 80),
        None => return Err("a link: an http:// or https:// address".into()),
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // (Any user part is dropped: `user:pass@host`.)
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let addrs = idn_common::net::resolve_with_default(host, port)
        .map_err(|e| format!("the link's host: {e}"))?;
    if addrs.iter().any(|a| !ok(a.ip())) {
        return Err(
            "the link's host is this machine or an address of this network only (loopback, link-local): not allowed (idn-data --local-feeds allows it)"
                .into(),
        );
    }
    Ok(())
}

/// yt-dlp's last `ERROR:` line (or its last line), with what it means where that's
/// known.
fn last_error(stderr: &str) -> String {
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    let e = lines
        .iter()
        .rev()
        .find(|l| l.starts_with("ERROR:"))
        .or(lines.last())
        .map(|l| l.trim_start_matches("ERROR:").trim().to_owned())
        .unwrap_or_else(|| "yt-dlp failed".into());
    if e.contains("DRM protected") {
        format!("{DRM} ({e})")
    } else if e.contains("logged-in") || e.contains("--cookies") || e.contains("Sign in") {
        format!("the site wants a signed-in account, which IDN Data doesn't do yet ({e})")
    } else {
        e
    }
}

/// FFmpeg's programs missing here, each of `ffmpeg` and `ffprobe` that is: yt-dlp joins and
/// converts with them. (Nothing else here starts them.)
pub fn ffmpeg_missing() -> Vec<Missing> {
    [Program::Ffmpeg, Program::Ffprobe]
        .into_iter()
        .filter_map(|p| p.find().err())
        .collect()
}

/// yt-dlp's `error`, with FFmpeg's program said to be missing first when it is (`missing`)
/// and the error is about it (video and sound to be joined, sound to be converted).
fn explained(error: String, missing: Option<&Missing>) -> String {
    match missing {
        Some(m) if ["ffmpeg", "ffprobe"].iter().any(|p| error.contains(p)) => {
            format!("{m} ({error})")
        }
        _ => error,
    }
}

/// How long a failed download's last error lines are waited for once yt-dlp has ended
/// (something it started may hold the pipe).
const ERRORS_WAIT: Duration = Duration::from_secs(1);

/// The lines of a program's output, to its end. One that isn't UTF-8 is read with marks
/// for what isn't (it ended the reading, and the lines after it were lost).
fn lossy_lines(from: impl std::io::Read) -> impl Iterator<Item = String> {
    let mut from = BufReader::new(from);
    let mut line = Vec::new();
    std::iter::from_fn(move || {
        line.clear();
        // (One without end comes in pieces.)
        match from.by_ref().take(LINE_MOST).read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(
                String::from_utf8_lossy(&line)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned(),
            ),
        }
    })
}

/// How often a yt-dlp whose output has ended is looked at until it has ended too.
const WAIT_LOOK: Duration = Duration::from_millis(20);

fn changed(inner: &Inner) {
    inner.version.bump();
}

fn set(inner: &Inner, id: u64, st: JobState) {
    if let Some(j) = inner.jobs.lock_ok().iter_mut().find(|j| j.id == id) {
        // A cancelled job stays so.
        if j.state != JobState::Cancelled {
            j.state = st;
        }
    }
    changed(inner);
}

/// Bytes done, the total, its estimate, the speed and the time left.
type Progress = (u64, Option<u64>, Option<f64>, Option<u64>);

/// One progress line (`--progress-template`): `IDNPROG done total estimate speed eta`
/// (`NA` where yt-dlp doesn't know).
fn progress(line: &str) -> Option<Progress> {
    let mut w = line.strip_prefix("IDNPROG ")?.split_whitespace();
    let num = |s: Option<&str>| s.and_then(|x| x.parse::<f64>().ok());
    let done = num(w.next())? as u64;
    let total = num(w.next()).or(num(w.next()));
    let speed = num(w.next());
    let eta = num(w.next()).map(|e| e as u64);
    Some((done, total.map(|t| t as u64), speed, eta))
}

/// yt-dlp's output template: [`FILE_NAME`] in folder `out`, a `%` in the folder's path
/// written `%%` (yt-dlp reads the whole as a template: "Easter 50%" failed, a folder
/// named `%(id)s` became a field). A path that isn't UTF-8 goes as it is.
fn out_template(out: &std::path::Path) -> std::ffi::OsString {
    let dir: std::ffi::OsString = match out.to_str() {
        Some(s) => s.replace('%', "%%").into(),
        None => out.as_os_str().to_owned(),
    };
    std::path::Path::new(&dir).join(FILE_NAME).into_os_string()
}

fn run(inner: &Arc<Inner>, id: u64, url: &str, sel: Vec<String>, out: &std::path::Path) {
    let prog = match inner.tool.program() {
        Ok(p) => p,
        Err(e) => return set(inner, id, JobState::Failed(e)),
    };
    if let Err(e) = std::fs::create_dir_all(out) {
        return set(
            inner,
            id,
            JobState::Failed(format!("{}: {e}", out.display())),
        );
    }
    let mut cmd = ytdlp::command(&prog);
    cmd.args([
        // The file's name comes back through a pipe: as UTF-8 whatever the system's code
        // page.
        "--encoding",
        "utf-8",
        "--no-playlist",
        "--newline",
        "--no-colors",
        "--progress",
        "--windows-filenames",
        "--merge-output-format",
        "mp4",
        "--progress-template",
        "download:IDNPROG %(progress.downloaded_bytes)s %(progress.total_bytes)s %(progress.total_bytes_estimate)s %(progress.speed)s %(progress.eta)s",
        "--print",
        "after_move:IDNFILE %(filepath)s",
        "-o",
    ])
    .arg(out_template(out))
    .args(&sel);
    for (field, from, to) in NAMES {
        cmd.args(["--replace-in-metadata", field, from, to]);
    }
    // Its own process group, all stopped together ([`kill_all`]).
    idn_common::cmd::own_group(&mut cmd);
    // (It joins video and sound with it. Without one a video that needs no joining is
    // still fetched: the failure of one that does says so, [`explained`].)
    let ffmpeg = Program::Ffmpeg.find();
    if let Ok(ff) = &ffmpeg {
        cmd.arg("--ffmpeg-location").arg(ff);
    }
    let _gate = match way_out(&mut cmd) {
        Ok(g) => g,
        Err(e) => return set(inner, id, JobState::Failed(e)),
    };
    cmd.args(LINKS_FROM_INPUT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match idn_common::supervisor::spawn_owned(&mut cmd) {
        Ok(c) => c,
        Err(e) => return set(inner, id, JobState::Failed(format!("yt-dlp: {e}"))),
    };
    if let Some(mut links) = child.stdin.take() {
        // (One line: a pipe holds it, read or not.)
        let _ = links.write_all(&as_line(url));
    }
    let folder = out;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let child = Arc::new(Mutex::new(child));
    {
        let mut jobs = inner.jobs.lock_ok();
        match jobs.iter_mut().find(|j| j.id == id) {
            // Cancelled (or forgotten) while yt-dlp was starting: stopped at once.
            Some(j) if j.state != JobState::Cancelled => j.child = Some(child.clone()),
            _ => {
                drop(jobs);
                let mut c = child.lock_ok();
                kill_all(&mut c);
                // Reaped, or it stays a zombie until the Node ends.
                let _ = c.wait();
                return;
            }
        }
    }
    // Stopped by this side, and why: the disk full, the download too big.
    let stopped: Arc<Mutex<Option<String>>> = Arc::default();
    let give_up = {
        let (stopped, child) = (stopped.clone(), child.clone());
        move |why: String| {
            let mut s = stopped.lock_ok();
            if s.is_none() {
                *s = Some(why);
                kill_all(&mut child.lock_ok());
            }
        }
    };
    // (Looked at beside what yt-dlp says: FFmpeg fetches some streams without a word.)
    let (running, ended) = std::sync::mpsc::channel::<()>();
    {
        let (give_up, limits) = (give_up.clone(), inner.limits.clone());
        let folder = folder.to_path_buf();
        std::thread::spawn(move || {
            while ended.recv_timeout(ROOM_EVERY) == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                if let Some(why) = limits.no_room(&folder) {
                    return give_up(why);
                }
            }
        });
    }
    let errors = Arc::new(Mutex::new(String::new()));
    // Closed once stderr has been read to its end.
    let (read_all, errors_read) = std::sync::mpsc::channel::<()>();
    if let Some(err) = err {
        let errors = errors.clone();
        std::thread::spawn(move || {
            for l in lossy_lines(err) {
                let mut e = errors.lock_ok();
                e.push_str(&l);
                e.push('\n');
                if e.len() > 2 * ERRORS_KEPT {
                    let mut from = e.len() - ERRORS_KEPT;
                    while !e.is_char_boundary(from) {
                        from += 1;
                    }
                    e.drain(..from);
                }
            }
            drop(read_all);
        });
    }
    let (mut part, mut last_done, mut file) = (0u32, u64::MAX, None::<PathBuf>);
    // The bytes of the parts before this one.
    let mut before = 0u64;
    let mut said = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    if let Some(out) = out {
        for l in lossy_lines(out) {
            if let Some((done, total, speed, eta)) = progress(&l) {
                // A new part starts again from nothing.
                if done < last_done || part == 0 {
                    before += if part == 0 { 0 } else { last_done };
                    part += 1;
                }
                last_done = done;
                let whole = before.saturating_add(total.unwrap_or(0).max(done));
                if let Some(why) = inner.limits.too_big(whole) {
                    give_up(why);
                }
                let finished = total.is_some_and(|t| done >= t);
                if finished || said.elapsed() >= Duration::from_millis(500) {
                    said = Instant::now();
                    set(
                        inner,
                        id,
                        if finished {
                            JobState::Finishing
                        } else {
                            JobState::Downloading {
                                part,
                                done,
                                total,
                                speed,
                                eta,
                            }
                        },
                    );
                }
            } else if let Some(f) = l.strip_prefix("IDNFILE ") {
                file = Some(PathBuf::from(f.trim()));
            }
        }
    }
    // Waited for a look at a time, its lock not held across the wait: a cancel takes it
    // under the jobs' lock, and a yt-dlp that outlived its output held both up.
    let status = loop {
        let r = child.lock_ok().try_wait();
        match r {
            Ok(Some(s)) => break Ok(s),
            Ok(None) => std::thread::sleep(WAIT_LOOK),
            Err(e) => break Err(e),
        }
    };
    drop(running);
    if let Some(j) = inner.jobs.lock_ok().iter_mut().find(|j| j.id == id) {
        j.child = None;
    }
    let given_up = stopped.lock_ok().take();
    let st = match (status, file) {
        (Ok(s), _) if !s.success() && given_up.is_some() => {
            JobState::Failed(given_up.unwrap_or_default())
        }
        (Ok(s), Some(f)) if s.success() => {
            let size = std::fs::metadata(&f).map_or(0, |m| m.len());
            JobState::Done {
                file: f,
                size,
                // No progress at all: the file was there (`--print` keeps yt-dlp from
                // saying so).
                already: part == 0,
            }
        }
        (Ok(s), _) if s.success() => JobState::Failed("yt-dlp named no file".into()),
        _ => {
            // The reason is read after yt-dlp has ended: its last lines may still be on
            // the way.
            let _ = errors_read.recv_timeout(ERRORS_WAIT);
            let said = hidden(&last_error(&errors.lock_ok()), url);
            JobState::Failed(explained(said, ffmpeg.err().as_ref()))
        }
    };
    set(inner, id, st);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A download that failed for want of ffmpeg says so, with its code; any other error
    /// stays as yt-dlp said it.
    #[test]
    fn a_download_without_ffmpeg_names_it() {
        let missing = Program::Ffmpeg.missing();
        let said = "Postprocessing: ffprobe and ffmpeg not found. Please install";
        let e = explained(said.into(), Some(&missing));
        assert_eq!(
            idn_common::ffmpeg::code_of(&e),
            Some(idn_common::ffmpeg::NOT_FOUND),
            "{e}"
        );
        assert!(e.contains(said), "{e}");
        assert_eq!(explained(said.into(), None), said);
        let other = "HTTP Error 404: Not Found";
        assert_eq!(explained(other.into(), Some(&missing)), other);
    }

    #[test]
    fn folders_are_plain_names_inside() {
        let m = std::path::Path::new("/media");
        assert_eq!(
            folder_in(m, "Backgrounds/Easter/").unwrap(),
            m.join("Backgrounds").join("Easter")
        );
        assert_eq!(folder_in(m, "").unwrap(), m);
        let long = "a".repeat(101);
        // (A trailing dot or space and device names too, as everywhere else: Windows
        // drops the first and opens the second.)
        for bad in [
            "a/../b",
            ".hidden",
            "x.",
            "x ",
            "con",
            "a:b",
            "a\\b",
            long.as_str(),
        ] {
            assert_eq!(
                folder_in(m, bad).unwrap_err(),
                format!("folder {bad:?}: plain names, / between them"),
                "{bad}"
            );
        }
    }

    #[test]
    fn formats_are_offered_plainly() {
        let info = json!({
            "title": "Worship", "uploader": "Church", "duration": 300.0,
            "webpage_url": "https://example.com/v",
            "formats": [
                {"format_id": "140", "vcodec": "none", "acodec": "mp4a.40.2", "filesize": 5_000_000},
                {"format_id": "137", "vcodec": "avc1.640028", "acodec": "none", "height": 1080, "fps": 30, "tbr": 4000.0, "filesize": 100_000_000},
                {"format_id": "248", "vcodec": "vp9", "acodec": "none", "height": 1080, "fps": 30, "tbr": 3000.0, "filesize_approx": 80_000_000},
                {"format_id": "401", "vcodec": "av01.0.12M.08", "acodec": "none", "height": 2160, "fps": 60, "tbr": 20000.0, "filesize": 900_000_000, "dynamic_range": "HDR10"},
                {"format_id": "18", "vcodec": "avc1.42001E", "acodec": "mp4a.40.2", "height": 360, "fps": 30, "tbr": 500.0, "filesize": 20_000_000},
                {"format_id": "136", "vcodec": "avc1.4d401f", "acodec": "none", "height": 720, "fps": 30, "tbr": 1500.0},
                {"format_id": "136b", "vcodec": "avc1.4d401f", "acodec": "none", "height": 720, "fps": 30, "tbr": 2500.0},
                {"format_id": "400", "vcodec": "av01.0.12M.08", "acodec": "none", "height": 2160, "fps": 60, "tbr": 15000.0, "filesize": 600_000_000},
                {"format_id": "602", "vcodec": "vp09.00.10.08", "acodec": "none", "height": 144, "fps": 15, "tbr": 90.0},
                {"format_id": "603", "vcodec": "vp09.00.11.08", "acodec": "none", "height": 144, "fps": 30, "tbr": 80.0},
                {"format_id": "hls-1080", "vcodec": "avc1.640028", "acodec": "mp4a.40.2", "height": 1080, "fps": 30, "tbr": 9000.0, "has_drm": true},
                {"format_id": "hls-1080b", "vcodec": "avc1.640028", "acodec": "mp4a.40.2", "height": 1080, "fps": 30, "tbr": 9000.0, "protocol": "m3u8_native"}
            ]
        });
        let f = formats_of(&info);
        assert_eq!(f["title"], "Worship");
        assert_eq!(f["presets"][0]["id"], "1080p");
        let list = f["formats"].as_array().unwrap();
        let labels: Vec<&str> = list.iter().map(|x| x["label"].as_str().unwrap()).collect();
        assert_eq!(
            labels,
            [
                "2160p60 · AV1 · 605 MB",
                "2160p60 · AV1 HDR · 905 MB",
                "1080p · H.264 · 105 MB",
                "1080p · VP9 · 85 MB",
                "720p · H.264 · ~99 MB",
                "360p · H.264 · 20 MB",
                "144p · VP9 · ~8 MB",
            ]
        );
        // A size the site gives wins over a stream's estimate from its peak bitrate.
        assert_eq!(list[2]["id"], "137");
        assert_eq!(list[0]["hw"], "newer");
        assert_eq!(list[2]["hw"], "every");
        // Of two alike, the higher bitrate; of two up to 30 frames a second, the higher
        // frame rate.
        assert_eq!(list[4]["id"], "136b");
        assert_eq!(list[5]["sound"], true);
        assert_eq!(list[6]["id"], "603");
        // The copy-protected one isn't offered.
        assert_eq!(f["drm"], true);
        assert_eq!(f["drm_only"], false);
        let drm = formats_of(&json!({"formats": [{"format_id": "a", "has_drm": true}]}));
        assert_eq!(drm["drm_only"], true);
        let drm = formats_of(&json!({"_has_drm": true, "formats": [
            {"format_id": "hls-794", "vcodec": "avc1.64001F", "acodec": "none", "height": 360, "has_drm": false}
        ]}));
        assert_eq!(drm["drm_only"], true);
        assert_eq!(drm["formats"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn choices_become_selections() {
        assert_eq!(
            selection("1080p").unwrap()[1],
            "bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b"
        );
        assert_eq!(
            selection("137").unwrap(),
            ["-f", "137+ba[acodec^=mp4a]/137+ba/137"]
        );
        assert!(selection("137; rm -rf").is_err());
        assert!(selection("--exec").is_err());
        assert_eq!(
            progress("IDNPROG 1024 NA 4096 512.5 3"),
            Some((1024, Some(4096), Some(512.5), Some(3)))
        );
        assert_eq!(
            progress("IDNPROG 10 20 NA NA NA"),
            Some((10, Some(20), None, None))
        );
        assert_eq!(progress("[download] 5%"), None);
        assert_eq!(
            last_error("WARNING: x\nERROR: [youtube] abc: Video unavailable\n"),
            "[youtube] abc: Video unavailable"
        );
        assert!(
            last_error("ERROR: [vimeo] 1: This format is DRM protected").contains("copy-protected")
        );
        assert!(check_url("file:///etc/passwd").is_err() && check_url("https://a b").is_err());
    }

    #[test]
    fn links_to_this_machine_refused() {
        let local = |ip: std::net::IpAddr| !ip.is_loopback();
        for u in [
            "http://127.0.0.1/x",
            "https://127.0.0.1:8443/",
            "http://[::1]/a?b",
            "http://user:pw@127.0.0.1/",
            "http://localhost/",
        ] {
            assert!(check_host(u, local).is_err(), "{u}");
        }
        assert!(check_host("http://192.0.2.7/v", local).is_ok());
        assert!(check_host("https://[2001:db8::1]:8443/v", local).is_ok());
        // Not a host at all.
        assert!(check_host("http:///x", local).is_err());
        // The real rule: this machine is never acceptable, nor is a link-local address (a
        // cloud machine's metadata service has one).
        assert!(check_url("http://127.0.0.1/x").is_err());
        for u in [
            "http://127.0.0.1/x",
            "http://169.254.169.254/latest/meta-data",
            "http://169.254.1.2:8080/v",
            "http://[::ffff:169.254.169.254]/v",
        ] {
            assert!(check_host(u, idn_common::net::elsewhere).is_err(), "{u}");
            assert!(check_url(u).is_err(), "{u}");
        }
        assert!(check_url("http://[::1]/x").is_err());
        assert!(check_url("http://192.0.2.7/v").is_ok());
        assert!(check_host("http://[fe80::1]/v", idn_common::net::elsewhere).is_err());
        assert!(check_host("http://192.0.2.7/v", idn_common::net::elsewhere).is_ok());
    }

    /// A yt-dlp that closed its output but runs on doesn't hold up a cancel (nor, the
    /// jobs' lock held meanwhile, every other call).
    #[cfg(unix)]
    #[test]
    fn a_cancel_isnt_held_up_by_the_wait() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = idn_common::testing::TempDir::new("downloads-cancel-wait");
        let fake = dir.join(".fake-yt-dlp");
        std::fs::write(
            &fake,
            "#!/bin/sh\ncase \"$*\" in *--version*) echo 2026.1.1; exit 0;; esac\n\
             exec >&-\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dl = Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), Some(fake))),
            dir.to_path_buf(),
        );
        let id = dl.start("http://192.0.2.7/v", "1080p", "").unwrap();
        // Its output ended at once: the job's thread is waiting for it.
        std::thread::sleep(Duration::from_secs(1));
        let t = Instant::now();
        dl.cancel(id).unwrap();
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        assert_eq!(dl.job_state(id), Some(JobState::Cancelled));
    }

    /// A cancel ends what yt-dlp started too (its FFmpeg), not yt-dlp alone.
    #[cfg(unix)]
    #[test]
    fn a_cancel_ends_what_the_download_started() {
        use idn_common::testing::wait_for;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = idn_common::testing::TempDir::new("downloads-cancel-children");
        let (fake, pid) = (dir.join(".fake-yt-dlp"), dir.join("pid"));
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--version*) echo 2026.1.1; exit 0;; esac\n\
                 sleep 60 &\necho $! > '{}'\nwait\n",
                pid.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dl = Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), Some(fake))),
            dir.to_path_buf(),
        );
        let id = dl.start("http://192.0.2.7/v", "1080p", "").unwrap();
        let read = || std::fs::read_to_string(&pid).unwrap_or_default();
        wait_for("the child's start", Duration::from_secs(20), || {
            read().ends_with('\n')
        });
        let child = read().trim().to_owned();
        // (Ended and not yet waited for, where nothing takes up orphans, is ended too.)
        let runs = || {
            let stat = std::fs::read_to_string(format!("/proc/{child}/stat"));
            let there = Command::new("kill")
                .args(["-0", &child])
                .stderr(Stdio::null())
                .status();
            there.is_ok_and(|s| s.success()) && !stat.is_ok_and(|s| s.contains(") Z "))
        };
        assert!(runs());
        dl.cancel(id).unwrap();
        wait_for("the child's end", Duration::from_secs(20), || !runs());
        assert_eq!(dl.job_state(id), Some(JobState::Cancelled));
    }

    /// One job run by a stand-in yt-dlp (a shell script running `body`), to its end.
    #[cfg(unix)]
    fn run_fake(name: &str, body: &str) -> JobState {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = idn_common::testing::TempDir::new(name);
        let fake = dir.join(".fake-yt-dlp");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--version*) echo 2026.1.1; exit 0;; esac\n{body}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dl = Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), Some(fake))),
            dir.to_path_buf(),
        );
        let id = dl.start("http://192.0.2.7/v", "1080p", "").unwrap();
        idn_common::testing::wait_for("the download's end", Duration::from_secs(20), || {
            dl.job_state(id).is_some_and(|s| s.finished())
        });
        dl.job_state(id).unwrap()
    }

    /// A line that isn't UTF-8 doesn't end the reading: the file's name and the reason of
    /// a failure that follow it are still read.
    #[cfg(unix)]
    #[test]
    fn a_line_that_isnt_utf8_loses_nothing_after_it() {
        let done = run_fake(
            "downloads-bytes-out",
            "printf 'Caf\\351\\n'\necho 'IDNFILE /nowhere/a.mp4'",
        );
        assert!(
            matches!(&done, JobState::Done { file, .. } if file.ends_with("a.mp4")),
            "{done:?}"
        );
        let failed = run_fake(
            "downloads-bytes-err",
            "printf 'Caf\\351\\n' >&2\necho 'ERROR: Video unavailable' >&2\nexit 1",
        );
        assert_eq!(failed, JobState::Failed("Video unavailable".into()));
    }

    /// The sign-in in a link is shown nowhere: not in the list, not in the title it gets, not
    /// in an error that names it, nor on yt-dlp's command line, which gets it another way.
    #[cfg(unix)]
    #[test]
    fn a_sign_in_in_a_link_is_not_shown() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = idn_common::testing::TempDir::new("downloads-sign-in");
        let (fake, args, input) = (dir.join(".fake"), dir.join("args"), dir.join("input"));
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$*\" in *--version*) echo 2026.1.1; exit 0;; esac\n\
                 echo \"$*\" > '{}'\ncat > '{}'\n\
                 echo \"ERROR: Unsupported URL: $(cat '{}') (s3cret, sig=abcd)\" >&2\nexit 1\n",
                args.display(),
                input.display(),
                input.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let dl = Downloads::new(
            Arc::new(YtDlp::new(dir.join(".tools"), Some(fake))),
            dir.to_path_buf(),
        );
        let url = "http://user:s3cret@192.0.2.7/v?sig=abcd";
        let id = dl.start(url, "1080p", "").unwrap();
        idn_common::testing::wait_for("the download's end", Duration::from_secs(20), || {
            dl.job_state(id).is_some_and(|s| s.finished())
        });
        let state = dl.state()["downloads"].to_string();
        assert!(state.contains("192.0.2.7/v"), "{state}");
        let args = std::fs::read_to_string(args).unwrap();
        for secret in ["s3cret", "abcd"] {
            assert!(!state.contains(secret), "{state}");
            assert!(!args.contains(secret), "{args}");
        }
        assert!(args.contains("--proxy http://127.0.0.1:"), "{args}");
        assert_eq!(std::fs::read_to_string(input).unwrap(), format!("{url}\n"));
        assert!(!dl.formats(url).unwrap_err().contains("s3cret"));
        assert_eq!(
            as_line("http://é.org/é?a"),
            "http://é.org/%C3%A9?a\n".as_bytes()
        );
    }

    /// A download is stopped when the disk runs out of room, or once it is over the size
    /// limit, whatever size the server said; none is begun with no room.
    #[cfg(unix)]
    #[test]
    fn a_download_without_end_is_stopped() {
        use std::os::unix::fs::PermissionsExt as _;
        static FREE: AtomicU64 = AtomicU64::new(100);
        let dir = idn_common::testing::TempDir::new("downloads-room");
        let fake = dir.join(".fake");
        std::fs::write(
            &fake,
            "#!/bin/sh\ncase \"$*\" in *--version*) echo 2026.1.1; exit 0;; esac\n\
             n=0\nwhile :; do n=$((n+10)); echo \"IDNPROG $n NA NA NA NA\"; sleep 0.05; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let with = |most: u64| {
            Downloads::with_limits(
                Arc::new(YtDlp::new(dir.join(".tools"), Some(fake.clone()))),
                dir.to_path_buf(),
                Arc::new(idn_common::sync::Version::at(1)),
                Limits {
                    most,
                    keep_free: 50,
                    free: |_| Some(FREE.load(Ordering::Relaxed)),
                },
            )
        };
        let why = |dl: &Downloads, id: u64| {
            idn_common::testing::wait_for("the download's end", Duration::from_secs(20), || {
                dl.job_state(id).is_some_and(|s| s.finished())
            });
            match dl.job_state(id) {
                Some(JobState::Failed(e)) => e,
                s => panic!("{s:?}"),
            }
        };
        let dl = with(200);
        let id = dl.start("http://192.0.2.7/v", "1080p", "").unwrap();
        assert!(why(&dl, id).contains("too big"));
        let dl = with(0);
        let id = dl.start("http://192.0.2.7/v", "1080p", "").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(dl.job_state(id).is_some_and(|s| !s.finished()));
        FREE.store(49, Ordering::Relaxed);
        assert!(why(&dl, id).contains("no room"));
        let e = dl.start("http://192.0.2.7/v", "1080p", "").unwrap_err();
        assert!(e.contains("no room"), "{e}");
    }

    /// A `%` in the folder is written `%%` in yt-dlp's template; the file name's own
    /// fields stay fields.
    #[test]
    fn a_percent_in_the_folder_is_escaped() {
        let m = std::path::Path::new("/media 100%");
        let out = folder_in(m, "Easter 50%/%(id)s").unwrap();
        let t = out_template(&out);
        let t = t.to_str().unwrap();
        let dir = std::path::Path::new("/media 100%%")
            .join("Easter 50%%")
            .join("%%(id)s");
        assert_eq!(t, dir.join(FILE_NAME).to_str().unwrap());
        assert!(t.ends_with(FILE_NAME), "{t}");
    }
}
