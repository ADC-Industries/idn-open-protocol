//! A track for the player: a folder of WAV stems (or one multichannel WAV) and its
//! `track.json` (name, tempo, time signature, count-in, each stem's file and role, the
//! sections); its files converted to the desk's rate when they are at another; the
//! first half second at each section's start read ahead into memory, so a jump, a loop
//! or the next track starts without waiting for the disk.

use super::Roles;
use crate::record::markers::{Marker, MarkerFields, MarkerList};
use crate::record::{Parts, WavIn};
use idn_common::fsutil::safe_name;
use idn_common::pcm::Pcm;
use idn_common::wav::WavWriter;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// A track's description in its folder.
pub const TRACK_FILE: &str = "track.json";
/// Its size at most (names, stems and sections: a few kilobytes).
const TRACK_MAX: u64 = 1 << 20;

/// The count-in a track wants: its own (a stem of its own counts in) or the desk's click.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CountIn {
    Own,
    Desk,
}

/// One of a track's WAV files.
#[derive(Debug, Clone)]
pub struct TrackFile {
    pub path: PathBuf,
    pub channels: u16,
    pub rate: u32,
    pub frames: u64,
}

/// A stem: one or two channels of a file, and its role.
#[derive(Debug, Clone)]
pub struct Stem {
    /// The file (an index into [`TrackInfo::files`]).
    pub file: usize,
    /// The file's channels it is (from 0): one (mono) or two (stereo).
    pub channels: Vec<u16>,
    /// What it is (click, guide, drums…), lower case: the player patch's key.
    pub role: String,
    pub name: String,
}

/// A track as read from its folder.
#[derive(Debug, Clone)]
pub struct TrackInfo {
    /// Its folder's name under the tracks folder.
    pub folder: String,
    pub dir: PathBuf,
    pub name: String,
    pub tempo_bpm: Option<f64>,
    /// Beats a bar, and the note a beat is (the tempo counts those).
    pub time_signature: [u32; 2],
    pub count_in: CountIn,
    pub click_role: String,
    pub guide_role: String,
    pub files: Vec<TrackFile>,
    pub stems: Vec<Stem>,
    /// The files' own rate.
    pub rate: u32,
    /// Its length at the desk's rate.
    pub frames: u64,
    /// The desk's rate it was read for.
    pub desk_rate: u32,
    /// Its sections, in order of their place (at the desk's rate; ids from 1 in that
    /// order).
    pub sections: Vec<Marker>,
}

#[derive(Deserialize)]
struct TrackJson {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    tempo_bpm: Option<f64>,
    #[serde(default)]
    time_signature: Option<[u32; 2]>,
    #[serde(default)]
    count_in: Option<CountIn>,
    #[serde(default)]
    stems: Vec<StemJson>,
    #[serde(default)]
    sections: Vec<SectionJson>,
    #[serde(default)]
    click_role: Option<String>,
    #[serde(default)]
    guide_role: Option<String>,
}

#[derive(Deserialize)]
struct StemJson {
    file: String,
    role: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    channels: Option<Vec<u16>>,
}

#[derive(Deserialize)]
struct SectionJson {
    name: String,
    at: f64,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    color: Option<String>,
}

/// A role as the patch keys it: trimmed, lower case.
pub fn role_key(r: &str) -> String {
    r.trim().to_lowercase()
}

impl TrackInfo {
    /// Track `folder` under `root`, for a desk at `desk_rate`: refused (with why) when its
    /// `track.json` or its files aren't right.
    pub fn open(root: &Path, folder: &str, desk_rate: u32) -> Result<TrackInfo, String> {
        if !safe_name(folder) {
            return Err(format!("{folder:?}: a track's folder name"));
        }
        let dir = root.join(folder);
        if !dir.is_dir() {
            return Err(format!("no track {folder:?} in {}", root.display()));
        }
        let bad = |e: String| format!("track {folder:?}: {e}");
        let json: Option<TrackJson> =
            match idn_common::fsutil::read_capped(&dir.join(TRACK_FILE), TRACK_MAX) {
                Ok(b) => Some(
                    serde_json::from_slice(&b).map_err(|e| bad(format!("{TRACK_FILE}: {e}")))?,
                ),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(bad(format!("{TRACK_FILE}: {e}"))),
            };
        let mut files: Vec<TrackFile> = Vec::new();
        let file_of =
            |files: &mut Vec<TrackFile>, name: &str| open_file(files, &dir, name).map_err(bad);
        let mut stems = Vec::new();
        let given = json.as_ref().is_some_and(|j| !j.stems.is_empty());
        if given {
            for s in json.iter().flat_map(|j| &j.stems) {
                let f = file_of(&mut files, &s.file)?;
                let have = files[f].channels;
                let channels: Vec<u16> = match &s.channels {
                    Some(c) => {
                        if c.is_empty() || c.len() > 2 || c.iter().any(|&k| k == 0 || k > have) {
                            return Err(bad(format!(
                                "{}: channels: one or two of its 1 to {have}",
                                s.file
                            )));
                        }
                        c.iter().map(|k| k - 1).collect()
                    }
                    None if have <= 2 => (0..have).collect(),
                    None => {
                        return Err(bad(format!(
                            "{}: {have} channels; say which this stem is (channels)",
                            s.file
                        )));
                    }
                };
                let role = role_key(&s.role);
                if role.is_empty() {
                    return Err(bad(format!("{}: a stem needs a role", s.file)));
                }
                stems.push(Stem {
                    file: f,
                    channels,
                    name: s.name.clone().unwrap_or_else(|| s.role.trim().to_owned()),
                    role,
                });
            }
        } else {
            // No stems listed: every WAV in the folder, by name; a file of more than two
            // channels a stem a channel ("1", "2"… when it is the only file).
            let mut wavs: Vec<String> = std::fs::read_dir(&dir)
                .map_err(|e| bad(e.to_string()))?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    !n.starts_with('.')
                        && Path::new(n)
                            .extension()
                            .is_some_and(|x| x.eq_ignore_ascii_case("wav"))
                })
                .collect();
            wavs.sort();
            let only = wavs.len() == 1;
            for n in &wavs {
                let f = file_of(&mut files, n)?;
                let stem = Path::new(n)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let have = files[f].channels;
                if have <= 2 {
                    stems.push(Stem {
                        file: f,
                        channels: (0..have).collect(),
                        role: role_key(&stem),
                        name: stem,
                    });
                } else {
                    for k in 0..have {
                        let name = if only {
                            format!("{}", k + 1)
                        } else {
                            format!("{stem} {}", k + 1)
                        };
                        stems.push(Stem {
                            file: f,
                            channels: vec![k],
                            role: role_key(&name),
                            name,
                        });
                    }
                }
            }
        }
        if stems.is_empty() {
            return Err(bad("no WAV stems".into()));
        }
        let rate = files[0].rate;
        if files.iter().any(|f| f.rate != rate) {
            return Err(bad("its files' rates differ".into()));
        }
        if !(8_000..=384_000).contains(&rate) {
            return Err(bad(format!("{rate} Hz: not a rate it can play")));
        }
        let src_frames = files.iter().map(|f| f.frames).max().unwrap_or(0);
        let frames = at_rate(src_frames, rate, desk_rate);
        if frames == 0 {
            return Err(bad("its files hold no audio".into()));
        }
        let j = json.as_ref();
        let tempo_bpm = j.and_then(|j| j.tempo_bpm);
        if let Some(t) = tempo_bpm
            && !(t.is_finite() && (20.0..=400.0).contains(&t))
        {
            return Err(bad("tempo_bpm: 20 to 400".into()));
        }
        let time_signature = j.and_then(|j| j.time_signature).unwrap_or([4, 4]);
        if !(1..=32).contains(&time_signature[0])
            || ![1, 2, 4, 8, 16, 32].contains(&time_signature[1])
        {
            return Err(bad(
                "time_signature: [beats a bar (1 to 32), the beat's note (1, 2, 4, 8, 16 or 32)]"
                    .into(),
            ));
        }
        let count_in = j.and_then(|j| j.count_in).unwrap_or(CountIn::Desk);
        if j.and_then(|j| j.count_in) == Some(CountIn::Desk) && tempo_bpm.is_none() {
            return Err(bad("count_in \"desk\" needs tempo_bpm".into()));
        }
        // The sections, as a recording's markers (their ids in order of place).
        let mut list = MarkerList::new(desk_rate);
        let mut given: Vec<&SectionJson> = j.iter().flat_map(|j| &j.sections).collect();
        given.sort_by(|a, b| a.at.total_cmp(&b.at));
        for s in given {
            let at = list
                .samples(s.at)
                .map_err(|e| bad(format!("section {:?}: {e}", s.name)))?;
            if at >= frames {
                return Err(bad(format!("section {:?}: past the track's end", s.name)));
            }
            list.add(
                at,
                MarkerFields {
                    name: Some(s.name.clone()),
                    color: s.color.clone(),
                    kind: s.kind.clone(),
                    data: None,
                },
                None,
            )
            .map_err(|e| bad(format!("section {:?}: {e}", s.name)))?;
        }
        let role_or = |r: Option<&String>, d: &str| {
            r.map(|r| role_key(r))
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| d.to_owned())
        };
        Ok(TrackInfo {
            folder: folder.to_owned(),
            name: j
                .and_then(|j| j.name.clone())
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| folder.to_owned()),
            dir,
            tempo_bpm,
            time_signature,
            count_in,
            click_role: role_or(j.and_then(|j| j.click_role.as_ref()), "click"),
            guide_role: role_or(j.and_then(|j| j.guide_role.as_ref()), "guide"),
            files,
            stems,
            rate,
            frames,
            desk_rate,
            sections: list.markers,
        })
    }

    /// Seconds at the desk's rate.
    pub fn secs(&self, frames: u64) -> f64 {
        frames as f64 / f64::from(self.desk_rate.max(1))
    }

    /// A bar's length, frames at the desk's rate (none without a tempo).
    pub fn bar_frames(&self) -> Option<f64> {
        self.beat_frames()
            .map(|b| b * f64::from(self.time_signature[0]))
    }

    /// A beat's length, frames at the desk's rate.
    pub fn beat_frames(&self) -> Option<f64> {
        self.tempo_bpm.map(|t| 60.0 / t * f64::from(self.desk_rate))
    }

    /// The first bar line at or after `at` (bars from the track's start).
    pub fn bar_at_or_after(&self, at: u64) -> Option<u64> {
        let bar = self.bar_frames()?;
        let mut k = (at as f64 / bar).floor();
        loop {
            let b = (k * bar).round() as u64;
            if b >= at {
                return Some(b);
            }
            k += 1.0;
        }
    }

    /// The section `at` is in (its index), if any.
    pub fn section_at(&self, at: u64) -> Option<usize> {
        self.sections.iter().rposition(|m| m.at_samples <= at)
    }

    /// Section `i`'s span: its start to the next one's (or the track's end).
    pub fn section_span(&self, i: usize) -> (u64, u64) {
        let start = self.sections[i].at_samples;
        let end = self
            .sections
            .get(i + 1)
            .map_or(self.frames, |m| m.at_samples);
        (start, end)
    }

    /// The section named `name` (case aside): of several, the first at or after `from`,
    /// else the first.
    pub fn section_named(&self, name: &str, from: u64) -> Option<usize> {
        let n = name.trim();
        let all: Vec<usize> = (0..self.sections.len())
            .filter(|&i| self.sections[i].name.eq_ignore_ascii_case(n))
            .collect();
        all.iter()
            .copied()
            .find(|&i| self.sections[i].at_samples >= from)
            .or(all.first().copied())
    }

    /// Its roles, each once, in order of its stems.
    pub fn roles(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for s in &self.stems {
            if !out.contains(&s.role) {
                out.push(s.role.clone());
            }
        }
        out
    }

    /// For the state: name, folder, length, tempo, sections, stems.
    pub fn listing(&self) -> Value {
        json!({
            "folder": self.folder,
            "name": self.name,
            "seconds": self.secs(self.frames),
            "samples": self.frames,
            "tempo_bpm": self.tempo_bpm,
            "time_signature": self.time_signature,
            "count_in": self.count_in,
            "click_role": self.click_role,
            "guide_role": self.guide_role,
            "rate": self.rate,
            "converted": self.rate != self.desk_rate,
            "stems": self.stems.iter().map(|s| json!({
                "name": s.name, "role": s.role, "channels": s.channels.len(),
                "file": self.files[s.file].path.file_name()
                    .map(|n| n.to_string_lossy().into_owned()),
            })).collect::<Vec<_>>(),
            "sections": self.sections,
        })
    }
}

/// File `name` in `dir` among `files` (opened and added the first time): its index.
fn open_file(files: &mut Vec<TrackFile>, dir: &Path, name: &str) -> Result<usize, String> {
    if !safe_name(name) {
        return Err(format!("{name:?}: not a file in the track's folder"));
    }
    let path = dir.join(name);
    if let Some(i) = files.iter().position(|f| f.path == path) {
        return Ok(i);
    }
    let w = WavIn::open(&path).map_err(|e| e.to_string())?;
    files.push(TrackFile {
        path,
        channels: w.channels,
        rate: w.rate,
        frames: w.frames,
    });
    Ok(files.len() - 1)
}

/// `frames` at `from` Hz, as frames at `to` Hz.
pub fn at_rate(frames: u64, from: u32, to: u32) -> u64 {
    if from == to {
        frames
    } else {
        (frames as f64 * f64::from(to) / f64::from(from.max(1))).round() as u64
    }
}

/// The tracks under `root`, by folder name: each that opens, listed; one that doesn't,
/// with its error.
pub fn tracks(root: &Path, desk_rate: u32) -> Vec<Value> {
    let mut names: Vec<String> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| safe_name(n))
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|n| match TrackInfo::open(root, &n, desk_rate) {
            Ok(t) => t.listing(),
            Err(e) => json!({"folder": n, "error": e}),
        })
        .collect()
}

/// How far the start of each section is read into memory, seconds.
pub const HEAD_SECS: f64 = 0.5;

/// A track made ready to play: its files at the desk's rate and its sections' starts in
/// memory, each in the set's lanes ([`Roles`]).
pub struct Prepared {
    pub info: std::sync::Arc<TrackInfo>,
    /// Its files at the desk's rate (the track's own, or converted).
    pub paths: Vec<PathBuf>,
    /// Each start (the track's and its sections') and the frames from it, by lane.
    pub heads: Vec<(u64, Vec<Vec<f32>>)>,
}

impl Prepared {
    /// The head holding frames `at..at + n`, and where in it they start.
    pub fn head(&self, at: u64, n: usize) -> Option<(&[Vec<f32>], usize)> {
        self.heads.iter().find_map(|(start, lanes)| {
            let len = lanes.first().map_or(0, Vec::len) as u64;
            (at >= *start && at + n as u64 <= start + len)
                .then(|| (lanes.as_slice(), (at - start) as usize))
        })
    }
}

/// Reads a track's files (at the desk's rate) into the set's lanes.
pub struct Reader {
    files: Vec<Parts>,
    /// Each file's frame its next read starts at.
    pos: Vec<u64>,
    /// Scratch per file channel.
    scratch: Vec<Vec<f32>>,
}

impl Reader {
    pub fn open(paths: &[PathBuf]) -> io::Result<Reader> {
        let files = paths
            .iter()
            .map(|p| Parts::open(p))
            .collect::<io::Result<Vec<_>>>()?;
        Ok(Reader {
            pos: vec![0; files.len()],
            files,
            scratch: Vec::new(),
        })
    }

    /// Frames `at..at + n` of `info`'s stems added into `lanes` (each appended `n`
    /// frames; silence past a file's end).
    pub fn read(
        &mut self,
        info: &TrackInfo,
        roles: &Roles,
        at: u64,
        n: usize,
        lanes: &mut [Vec<f32>],
    ) -> io::Result<()> {
        let base: Vec<usize> = lanes.iter().map(Vec::len).collect();
        for l in lanes.iter_mut() {
            l.resize(l.len() + n, 0.0);
        }
        for (f, file) in self.files.iter_mut().enumerate() {
            if self.pos[f] != at {
                file.seek(at)?;
            }
            let ch = file.channels as usize;
            self.scratch.resize_with(ch, Vec::new);
            for s in &mut self.scratch {
                s.clear();
            }
            let got = file.read(n, &mut self.scratch[..ch])?;
            self.pos[f] = at + got as u64;
            for st in info.stems.iter().filter(|s| s.file == f) {
                let Some((first, count)) = roles.lanes_of(&st.role) else {
                    continue;
                };
                for side in 0..count {
                    let c = st.channels[side.min(st.channels.len() - 1)] as usize;
                    let (lane, from) = (first + side, base[first + side]);
                    for (o, v) in lanes[lane][from..from + got]
                        .iter_mut()
                        .zip(&self.scratch[c])
                    {
                        *o += *v;
                    }
                }
            }
        }
        Ok(())
    }
}

/// What a converted track was made from, in its folder of the [`Cache`]; its time is when
/// the track was last loaded.
const SOURCE_FILE: &str = "source.txt";

/// Where tracks at another rate than the desk's are kept once converted.
#[derive(Debug, Clone)]
pub struct Cache {
    pub dir: PathBuf,
    /// How much is kept at most, bytes: past it those not loaded for longest go (those
    /// of the set list loaded stay, whatever they take).
    pub max: u64,
}

impl Cache {
    /// Where `info` converted to its desk's rate is: `<folder>/<rate>/`.
    fn place(&self, info: &TrackInfo) -> PathBuf {
        self.dir
            .join(info.folder.replace(['/', '\\', ':'], "_"))
            .join(info.desk_rate.to_string())
    }

    /// The converted tracks past [`Cache::max`] taken away, those not loaded for longest
    /// first (a conversion cut short before any), those of the `loaded` ones never.
    pub fn trim(&self, loaded: &[std::sync::Arc<TrackInfo>]) {
        let folders = |at: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(at)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        };
        let mut kept: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        for dir in folders(&self.dir).iter().flat_map(|t| folders(t)) {
            // (A folder of the cache's own: named by its rate.)
            let rate = dir.file_name().and_then(|n| n.to_str());
            if rate.is_none_or(|n| n.parse::<u32>().is_err()) {
                continue;
            }
            let bytes = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .map(|m| m.len())
                .sum();
            let used = std::fs::metadata(dir.join(SOURCE_FILE))
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            kept.push((used, bytes, dir));
        }
        let mut total: u64 = kept.iter().map(|(_, b, _)| b).sum();
        let stay: Vec<PathBuf> = loaded.iter().map(|t| self.place(t)).collect();
        kept.retain(|(.., d)| !stay.contains(d));
        kept.sort();
        for (_, bytes, dir) in kept {
            if total <= self.max {
                break;
            }
            // (First what says it is whole: one only half removed is converted again.)
            let _ = std::fs::remove_file(dir.join(SOURCE_FILE));
            if std::fs::remove_dir_all(&dir).is_ok() {
                total -= bytes;
            }
            // (Its track's folder too, once it is empty.)
            if let Some(track) = dir.parent() {
                let _ = std::fs::remove_dir(track);
            }
        }
    }
}

/// Makes track `info` ready: converted into `cache` when at another rate than the
/// desk's, then each start read into memory. `stop` ends a conversion early (an error).
pub fn prepare(
    info: std::sync::Arc<TrackInfo>,
    roles: &Roles,
    cache: &Cache,
    stop: &AtomicBool,
) -> Result<Prepared, String> {
    let paths = if info.rate == info.desk_rate {
        info.files.iter().map(|f| f.path.clone()).collect()
    } else {
        convert(&info, cache, stop).map_err(|e| format!("converting {:?}: {e}", info.folder))?
    };
    let head = (HEAD_SECS * f64::from(info.desk_rate)) as u64;
    let mut starts: Vec<u64> = std::iter::once(0)
        .chain(info.sections.iter().map(|m| m.at_samples))
        .collect();
    starts.sort_unstable();
    starts.dedup();
    let mut r = Reader::open(&paths).map_err(|e| format!("{:?}: {e}", info.folder))?;
    let mut heads = Vec::new();
    for at in starts {
        let n = head.min(info.frames - at) as usize;
        let mut lanes: Vec<Vec<f32>> = (0..roles.lanes()).map(|_| Vec::with_capacity(n)).collect();
        r.read(&info, roles, at, n, &mut lanes)
            .map_err(|e| format!("{:?}: {e}", info.folder))?;
        heads.push((at, lanes));
    }
    Ok(Prepared { info, paths, heads })
}

/// What a conversion leaves free on its disk at least, bytes: a recording may be going to
/// the same one.
const ROOM_LEFT: u64 = 500_000_000;

/// Input frames the converter takes at a time.
const CONVERT_CHUNK: usize = 1024;

/// `info`'s files at the desk's rate, converted with the desk's resampler into
/// their place in the `cache` (kept, and used again while the files are unchanged).
fn convert(info: &TrackInfo, cache: &Cache, stop: &AtomicBool) -> io::Result<Vec<PathBuf>> {
    let dir = cache.place(info);
    // What they were made from: each file's path, size and time.
    let key: String = info
        .files
        .iter()
        .map(|f| {
            let m = std::fs::metadata(&f.path).ok();
            let time = m
                .as_ref()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!(
                "{}\t{}\t{time}\n",
                f.path.display(),
                m.map_or(0, |m| m.len())
            )
        })
        .collect();
    let out: Vec<PathBuf> = (0..info.files.len())
        .map(|i| dir.join(format!("{:02}.wav", i + 1)))
        .collect();
    let key_file = dir.join(SOURCE_FILE);
    if std::fs::read_to_string(&key_file).is_ok_and(|k| k == key) && out.iter().all(|p| p.exists())
    {
        // (Used now: the last to go. One that can't be marked so only goes sooner.)
        let _ = std::fs::File::options()
            .append(true)
            .open(&key_file)
            .and_then(|f| f.set_modified(std::time::SystemTime::now()));
        return Ok(out);
    }
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::remove_file(&key_file);
    let made = (|| {
        let needed: u64 = info
            .files
            .iter()
            .map(|f| at_rate(f.frames, f.rate, info.desk_rate) * u64::from(f.channels) * 4)
            .sum();
        crate::record::moving::room(&dir, needed.saturating_add(ROOM_LEFT))?;
        for (f, path) in info.files.iter().zip(&out) {
            convert_file(f, path, info.desk_rate, stop)?;
        }
        // (Written last: a conversion cut short is made again.)
        idn_common::fsutil::write_atomic(&key_file, key.as_bytes())
    })();
    if let Err(e) = made {
        // (Nothing in it is any use: what was made of it stayed, and filled the disk.)
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    Ok(out)
}

/// One file to `to` (32-bit float, its channels kept), its length `frames × to / rate`.
fn convert_file(f: &TrackFile, to: &Path, rate: u32, stop: &AtomicBool) -> io::Result<()> {
    let ch = f.channels as usize;
    let mut conv =
        idn_open_protocol::audio::resample::Rate::new(f.rate, rate, ch, CONVERT_CHUNK, 0.0)?;
    let want = at_rate(f.frames, f.rate, rate);
    // The filter's delay: that many frames dropped from the start.
    let mut skip = conv.output_delay();
    let mut src = Parts::open(&f.path)?;
    let tmp = to.with_extension("part");
    let mut w = WavWriter::create(&tmp, Pcm::F32, f.channels, rate)?;
    let mut written = 0u64;
    let mut buf: Vec<Vec<f32>> = vec![Vec::with_capacity(CONVERT_CHUNK); ch];
    let mut planar: Vec<Vec<f32>> = vec![Vec::new(); ch];
    let mut out_err = None;
    let mut ended = false;
    while written < want {
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::other("stopped"));
        }
        for b in &mut buf {
            b.clear();
        }
        let got = if ended {
            0
        } else {
            src.read(CONVERT_CHUNK, &mut buf)?
        };
        if got < CONVERT_CHUNK {
            ended = true;
            // Past the end: silence, until the filter has given all it holds.
            for b in &mut buf {
                b.resize(CONVERT_CHUNK, 0.0);
            }
        }
        conv.push(&buf);
        conv.pull(|out, n| {
            for p in &mut planar {
                p.clear();
            }
            let from = skip.min(n);
            skip -= from;
            let take = ((n - from) as u64).min(want - written) as usize;
            for (p, o) in planar.iter_mut().zip(out) {
                p.extend_from_slice(&o[from..from + take]);
            }
            if take > 0 {
                if let Err(e) = w.write_planar(&planar) {
                    out_err = Some(e);
                }
                written += take as u64;
            }
        })?;
        if let Some(e) = out_err.take() {
            return Err(e);
        }
    }
    w.sync()?;
    drop(w);
    std::fs::rename(&tmp, to)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A track's description larger than any real one is refused, not read whole.
    #[test]
    fn a_huge_track_file_is_refused() {
        let root = idn_common::testing::TempDir::new("track-huge");
        std::fs::create_dir_all(root.join("Song")).unwrap();
        let f = std::fs::File::create(root.join("Song").join(TRACK_FILE)).unwrap();
        f.set_len(TRACK_MAX + 1).unwrap();
        let e = TrackInfo::open(&root, "Song", 48_000).err().unwrap();
        assert!(e.contains("larger than"), "{e}");
    }
}
