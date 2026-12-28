//! Multitrack recordings in the library (idn-extensions.md §E.12.11.5): a desk writes each
//! recording as a folder of its own under the library's [`FOLDER`], with a [`SESSION`]
//! manifest (its rate, start and tracks), a mono WAV a track (`NN Name.wav`, and
//! `NN Name part 2.wav`… past about six hours) and its markers ([`MARKERS`]).
//!
//! Such a folder is one item of kind [`KIND`]: its size the folder's total, its time its
//! newest file's, so a change to any file reads its facts again ([`facts`]). The files in
//! it are not items of their own and are never probed, thumbnailed or given preview
//! copies. It is in the cloud backup with the rest of the library, except while it is
//! being written ([`growing`]). Elsewhere in the library a `session.json` means nothing.
//!
//! While it records, the desk keeps [`LOCK`] in the folder ([`mark_growing`],
//! [`clear_growing`]): the item is `growing`, and it can't be deleted, moved or left out
//! of the backup's next pass. A lock left by a desk that stopped is let go of by itself:
//! older than [`STALE`] in a folder where no file changed for as long. Such a recording's
//! tracks' headers are then put right to what the files hold, and the lock removed
//! ([`finish_abandoned`]).
//!
//! A recording that is one file (a video switcher's) lies under [`FOLDER`] too, at any
//! depth, and is an ordinary item. While it is written its recorder keeps a hidden mark
//! beside it ([`mark_file_growing`]): it and its later parts can't be deleted, moved or
//! played and are left out of the backup, by the same rule for a mark left behind.

use idn_common::pcm::Pcm;
use idn_common::sync::LockOk as _;
use idn_common::wav::{WavChunks, WavFmt};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

mod away;
mod folder;
mod store;
pub use away::{DISKS_FILE, FolderSeen, library_there};
pub(crate) use folder::parts_where;
pub use folder::{
    DEPTH_MAX, Manifest, ManifestTrack, PARTS_MAX, RecordingFolder, part_name, part_path,
};
pub use store::{
    DeskFiles, NamedFiles, Places, Store, desk_files, desk_files_gone, desk_files_unsent,
    file_name_ok,
};

/// The library's top-level folder of recordings: each folder directly in it that holds a
/// [`SESSION`] is a recording.
pub const FOLDER: &str = "Recordings";
/// A recording's manifest: `{"rate", "started", "start_site_ns", "desk"?, "tracks":
/// [{"channel", "name", "input", "file"}]}`.
pub const SESSION: &str = "session.json";
/// A recording's markers, beside its manifest: `{"rate", "next_id", "markers": [...]}`.
pub const MARKERS: &str = "markers.json";
/// Kept in a recording's folder while the desk writes it.
pub const LOCK: &str = "recording.lock";
/// A recording's item kind.
pub const KIND: &str = "recording";
/// A [`LOCK`] this old, in a folder where no file changed for as long, was left by a desk
/// that stopped: the recording isn't growing.
pub const STALE: Duration = Duration::from_secs(60);
/// What a change to a recording still being written is refused with.
pub const GROWING: &str = "a recording still being made (stop the recording first)";

/// The most bytes a file put into a recording ([`put`]) may have: 16 MB (the request that
/// carries it, its head too, stays within the site channel's payload).
pub const PUT_MAX: u64 = 16_000_000;
/// A mix version's name, at most (characters); an edit list's too.
const MIX_NAME_MAX: usize = 40;
/// A clip edit list's file in a recording starts so (idn-mixer.md §M.37): `edit.NAME.json`
/// the list, `edit.NAME.undo.jsonl` its history, `edit.NAME.lock` its lock. The desk's
/// own names for them (idn-mixer's `record::edit`) are made of these.
pub const EDIT_PREFIX: &str = "edit.";
/// An edit list's file ends so.
pub const EDIT_SUFFIX: &str = ".json";
/// Its history's file ends so.
pub const EDIT_UNDO_SUFFIX: &str = ".undo.jsonl";
/// Its lock's file ends so.
pub const EDIT_LOCK_SUFFIX: &str = ".lock";
/// …and the mark that the list is open on another machine (`edit.NAME.held`): written
/// by the library's server for the desks on its machine, and by a mirror for the desk on
/// its own; never listed, read, put or taken out.
pub const EDIT_HELD_SUFFIX: &str = ".held";
/// …and a desk's question to the Node that keeps the recording's mirror, before it makes
/// a list or opens one it hasn't (`edit.NAME.ask`): who has that list open, and is it in
/// the library now ([`ask`]). On the desk's own machine only, as its lock.
pub const EDIT_ASK_SUFFIX: &str = ".ask";
/// How long a machine holds an edit list open after it last said so: a machine that
/// stopped without saying lets go by itself.
pub const HOLD_FOR: std::time::Duration = std::time::Duration::from_secs(45);
/// An edit list's longest name (a mix version's).
pub const EDIT_NAME_MAX: usize = MIX_NAME_MAX;

/// The manifest read, at most (bytes).
pub(crate) const SESSION_MAX: u64 = 1 << 20;
/// The markers read, at most (bytes): the desk's most markers, each with the most data.
pub(crate) const MARKERS_MAX: u64 = 16 << 20;
/// Tracks read from a manifest, at most.
pub(crate) const TRACKS_MAX: usize = 1024;
/// Recordings whose facts are kept in memory, at most.
const KNOWN_MAX: usize = 4096;

/// Whether library path `path` has a recording's place: a folder directly in [`FOLDER`].
pub fn item_path(path: &str) -> bool {
    path.strip_prefix(FOLDER)
        .and_then(|r| r.strip_prefix('/'))
        .is_some_and(|n| !n.is_empty() && !n.contains('/'))
}

/// Whether the folder `dir` is a recording (it holds a [`SESSION`]).
pub fn is_recording(dir: &Path) -> bool {
    dir.join(SESSION).is_file()
}

/// The recording in `dir` is being written from now ([`LOCK`] made). The desk calls this
/// as it starts, before the first track is written.
pub fn mark_growing(dir: &Path) -> io::Result<()> {
    std::fs::write(
        dir.join(LOCK),
        json!({"since": idn_common::epoch::secs()}).to_string(),
    )
}

/// As [`mark_growing`], for a copy being fetched of a recording that is finished where
/// it comes from: the mark also says its whole length (`"whole_s"`, seconds), so what
/// plays the copy knows how long it will be ([`whole_seconds`]).
pub fn mark_fetching(dir: &Path, whole_s: f64) -> io::Result<()> {
    std::fs::write(
        dir.join(LOCK),
        json!({"since": idn_common::epoch::secs(), "whole_s": whole_s}).to_string(),
    )
}

/// The whole length (seconds) the mark of the recording in `dir` says it will have
/// ([`mark_fetching`]): `None` for one being made (nobody knows), and with no mark.
pub fn whole_seconds(dir: &Path) -> Option<f64> {
    let b = idn_common::fsutil::read_capped(&dir.join(LOCK), 4096).ok()?;
    serde_json::from_slice::<Value>(&b).ok()?["whole_s"]
        .as_f64()
        .filter(|s| s.is_finite() && *s >= 0.0)
}

/// The recording in `dir` is written whole ([`LOCK`] removed; none there is fine). The
/// desk calls this once its files are finished.
pub fn clear_growing(dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(dir.join(LOCK)) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether the recording in `dir` is still being written: its [`LOCK`] is there and
/// either newer than [`STALE`] or in a folder where a file changed within it.
pub fn growing(dir: &Path) -> bool {
    changed_within(dir, STALE)
}

/// As [`growing`], with nothing changed for `within` taken as left by a desk that
/// stopped: for a reader that must know sooner, its writer known to touch the folder
/// more often than that.
pub fn changed_within(dir: &Path, within: Duration) -> bool {
    let Ok(m) = std::fs::metadata(dir.join(LOCK)) else {
        return false;
    };
    fresh(&m, SystemTime::now(), within) || touched_within(dir, within, 0)
}

/// The folder of the library on this machine, as its Node `node` says: its media folder
/// when that is the site's library, else `None`.
pub fn node_library(node: &idn_open_protocol::node::Node) -> io::Result<Option<PathBuf>> {
    let r = node.request(idn_open_protocol::xml::Element::new("media"))?;
    let library = r.name == "media" && r.attr("library") == Some("true");
    let dir = r.attr("dir").filter(|d| library && !d.is_empty());
    Ok(dir.map(PathBuf::from))
}

/// Whether this program can write recordings into the library at `library` (its Node may
/// run as another user): its [`FOLDER`], made when missing, takes a file. Refused with
/// nothing made while the library's disk isn't there ([`library_there`]).
pub fn can_record_in(library: &Path) -> io::Result<()> {
    library_there(library)?;
    let dir = library.join(FOLDER);
    let made = match std::fs::create_dir(&dir) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        r => r,
    };
    let probe = dir.join(format!(".idn-recording-probe-{}", std::process::id()));
    let r = made.and_then(|()| std::fs::write(&probe, b""));
    let _ = std::fs::remove_file(&probe);
    r
}

/// The mark of file `name` still being written: a hidden file beside it, never an item.
fn file_lock(name: &str) -> String {
    format!(".{name}.{LOCK}")
}

/// The file whose later part `name` is by its name (`service-2.mp4`: `service.mp4`).
fn first_part(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    let (first, n) = stem.rsplit_once('-')?;
    let part = !first.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    part.then(|| format!("{first}.{ext}"))
}

/// The recording in the one file `file` is being written from now, or still is: said again
/// more often than every [`STALE`] while it lasts (a paused one's file doesn't change).
/// Its later parts (`NAME-2.EXT`, …) count with it.
pub fn mark_file_growing(file: &Path) -> io::Result<()> {
    std::fs::write(
        lock_beside(file)?,
        json!({"since": idn_common::epoch::secs()}).to_string(),
    )
}

/// The recording in the file `file`, and its parts, are written whole (no mark there is
/// fine).
pub fn clear_file_growing(file: &Path) -> io::Result<()> {
    match std::fs::remove_file(lock_beside(file)?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Where the mark of `file` lies.
fn lock_beside(file: &Path) -> io::Result<PathBuf> {
    let name = file.file_name().and_then(|n| n.to_str());
    let name = name.ok_or_else(|| idn_common::err::invalid_input("not a file's name"))?;
    Ok(file.with_file_name(file_lock(name)))
}

/// Whether the file `file` is a recording still being written, or a part of one: a mark is
/// there ([`mark_file_growing`]), and it or the file changed within [`STALE`].
pub fn file_growing(file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let now = SystemTime::now();
    let is_fresh =
        |p: &Path| std::fs::metadata(p).is_ok_and(|m| m.is_file() && fresh(&m, now, STALE));
    [Some(name.to_owned()), first_part(name)]
        .into_iter()
        .flatten()
        .map(|n| file.with_file_name(file_lock(&n)))
        .any(|lock| lock.is_file() && (is_fresh(&lock) || is_fresh(file)))
}

/// Whether the item at `path` of the library at `library` is a file still being written
/// ([`file_growing`]): only under [`FOLDER`].
pub fn path_growing(library: &Path, path: &str) -> bool {
    path.strip_prefix(FOLDER)
        .is_some_and(|r| r.starts_with('/'))
        && file_growing(&library.join(path))
}

/// The files with a mark under the folder of recordings `recordings`, by their path in it
/// (multitracks' folders not looked into).
fn marked_files(recordings: &Path) -> Vec<String> {
    fn inside(dir: &Path, at: &str, left: usize, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if is_dir && left > 0 && !name.starts_with('.') && !is_recording(&e.path()) {
                inside(&e.path(), &format!("{at}{name}/"), left - 1, out);
            } else if !is_dir
                && let Some(file) = name
                    .strip_prefix('.')
                    .and_then(|n| n.strip_suffix(LOCK)?.strip_suffix('.'))
                    .filter(|f| !f.is_empty())
            {
                out.push(format!("{at}{file}"));
            }
        }
    }
    let mut out = Vec::new();
    inside(recordings, "", DEPTH_MAX, &mut out);
    out.sort();
    out
}

/// Which of `paths` (of the library at `library`) are files still being written
/// ([`path_growing`]); no file is looked at while there is no mark.
pub(crate) fn growing_files<'a>(
    library: &Path,
    paths: impl Iterator<Item = &'a String>,
) -> BTreeSet<String> {
    if marked_files(&library.join(FOLDER)).is_empty() {
        return BTreeSet::new();
    }
    paths
        .filter(|p| path_growing(library, p))
        .cloned()
        .collect()
}

/// The filter rules that leave a switcher's recordings out of a library's cloud backup
/// (the library's setting `backup_switcher_recordings` off): the videos under [`FOLDER`],
/// known by their place and ending.
pub fn switcher_excludes() -> Vec<String> {
    ["[mM][pP]4", "[mM][kK][vV]"]
        .iter()
        .map(|ext| format!("/{FOLDER}/**.{ext}"))
        .collect()
}

/// Whether what `m` is of changed within `within` before `now` (a time ahead of this clock
/// counts as now).
fn fresh(m: &std::fs::Metadata, now: SystemTime, within: Duration) -> bool {
    m.modified()
        .is_ok_and(|t| now.duration_since(t).map_or(true, |age| age < within))
}

/// Whether anything of the folder `dir` changed within `within`. With `depth` 0 only the
/// files directly in it are looked at (not the folder's own time, which a file taken away
/// changes too); else the folder itself and all that is in it, `depth` folders deep.
pub fn touched_within(dir: &Path, within: Duration, depth: usize) -> bool {
    fn inside(dir: &Path, left: usize, is: &dyn Fn(&std::fs::Metadata) -> bool) -> bool {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| {
                e.metadata().is_ok_and(|m| {
                    is(&m) || (m.is_dir() && left > 0 && inside(&e.path(), left - 1, is))
                })
            })
    }
    let now = SystemTime::now();
    if depth == 0 {
        return inside(dir, 0, &|m| m.is_file() && fresh(m, now, within));
    }
    std::fs::metadata(dir).is_ok_and(|m| fresh(&m, now, within))
        || inside(dir, depth, &|m| fresh(m, now, within))
}

/// Puts right the recording in `dir` that its desk left unfinished (killed, or the machine
/// went down): its [`LOCK`] there but stale ([`growing`] false: nothing changed for
/// [`STALE`]). Its desk brought each track's WAV header up to date every two seconds, so
/// the headers may say up to that much less than the files hold, and a copy without the
/// mark (a backup, a mirror once whole, a file manager's) would be read short. Each track
/// file's sizes (RIFF, data, and a float file's sample count) are rewritten in place to
/// what the file holds, in whole frames, then the mark is removed. `Ok(true)` when it was
/// put right (the mark removed).
///
/// Only the WAVs a desk records are touched (`fmt ` then, for float, `fact`, then `data`:
/// 16/24/32-bit PCM or 32-bit float): any other file, one whose header agrees already, or
/// one with chunks after its sound (a finished track's markers) is left as it is. Nothing
/// is done for a recording being made, a copy being fetched (its mark says its whole
/// length), or a folder that is no recording.
pub fn finish_abandoned(dir: &Path) -> io::Result<bool> {
    let folder = RecordingFolder::new(dir);
    if folder.finished() || growing(dir) || whole_seconds(dir).is_some() || !is_recording(dir) {
        return Ok(false);
    }
    let manifest = folder.manifest().unwrap_or_default();
    let files = manifest.tracks().take(TRACKS_MAX);
    for file in files.filter_map(|t| t.file()) {
        for p in folder.parts(file) {
            match header_put_right(&dir.join(p)) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
    }
    // (Its files' times are now: the mark goes, or it would look as if written again.)
    clear_growing(dir)?;
    Ok(true)
}

/// [`finish_abandoned`] for every recording in the library at `library`'s [`FOLDER`]: a
/// line for each one put right (a single file's old mark is removed, its file left as it
/// is), and for each that failed (once a folder: not again at
/// every look while it fails the same way).
pub fn finish_abandoned_in(library: &Path) -> Vec<String> {
    static SAID: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
    let mut lines = Vec::new();
    for rel in marked_files(&library.join(FOLDER)) {
        let file = library.join(FOLDER).join(&rel);
        if !file_growing(&file) && clear_file_growing(&file).is_ok() {
            lines.push(format!(
                "recording {rel:?} left unfinished by its recorder: taken as it is"
            ));
        }
    }
    for e in std::fs::read_dir(library.join(FOLDER))
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = e.path();
        // (Only folders with a mark: the rest cost one look.)
        if !dir.join(LOCK).is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        match finish_abandoned(&dir) {
            Ok(true) => {
                SAID.lock_ok().remove(&dir);
                lines.push(format!(
                    "recording {name:?} left unfinished by its desk: its tracks' headers put right"
                ));
            }
            Ok(false) => {}
            Err(err) => {
                let err = err.to_string();
                let mut said = SAID.lock_ok();
                if said.get(&dir) != Some(&err) {
                    if said.len() >= KNOWN_MAX {
                        said.clear();
                    }
                    said.insert(dir, err.clone());
                    lines.push(format!(
                        "recording {name:?} left unfinished by its desk: its tracks' headers not put right: {err}"
                    ));
                }
            }
        }
    }
    lines
}

/// The WAV at `path` as a desk records it, its header put right to what the file holds
/// ([`finish_abandoned`]): whether it was rewritten. Only the header's size fields are
/// written, in place, then synced.
fn header_put_right(path: &Path) -> io::Result<bool> {
    let mut f = std::fs::File::options().read(true).write(true).open(path)?;
    let size = f.metadata()?.len();
    let Ok(Some(mut w)) = WavChunks::open(&mut f) else {
        return Ok(false);
    };
    // The format: 16 bytes for PCM, 18 for float (then a `fact`), as the desk writes them.
    // (A file shorter than its header: none of a desk's, left as it is.)
    let c = match w.chunk() {
        Ok(Some(c)) if &c.id == b"fmt " && matches!(c.len, 16 | 18) => c,
        _ => return Ok(false),
    };
    let Some(fmt) = w.contents(&c, c.len).ok().and_then(|b| WavFmt::of(&b)) else {
        return Ok(false);
    };
    let float = match (fmt.pcm(), c.len) {
        (Some(Pcm::F32), 18) => true,
        (Some(Pcm::I16 | Pcm::I24 | Pcm::I32), 16) => false,
        _ => return Ok(false),
    };
    let frame = fmt.frame();
    if fmt.channels == 0 || u64::from(fmt.align) != frame {
        return Ok(false);
    }
    let mut fact_at = None;
    if float {
        match w.chunk() {
            Ok(Some(c)) if &c.id == b"fact" && c.len == 4 => fact_at = Some(c.at),
            _ => return Ok(false),
        }
    }
    let (data_at, said) = match w.chunk() {
        Ok(Some(c)) if &c.id == b"data" => (c.at, c.len),
        _ => return Ok(false),
    };
    let room = size.saturating_sub(data_at);
    let whole = room / frame * frame;
    // Behind what the file holds: never brought up to date (0, or the "unknown" size), or
    // up to date only to a moment before its desk stopped.
    let behind = said == 0 || said == u32::MAX || u64::from(said) < whole;
    if !behind {
        return Ok(false);
    }
    // A finished track with its markers after its sound: its header is true.
    if said != 0 && said != u32::MAX {
        let end = data_at + u64::from(said) + u64::from(said % 2);
        if chunks_follow(&mut f, end, size)? {
            return Ok(false);
        }
    }
    // (Sizes a WAV can say; the desk's parts stay well under them.)
    let (Ok(data), Ok(riff)) = (u32::try_from(whole), u32::try_from(data_at - 8 + whole)) else {
        return Ok(false);
    };
    if u64::from(data) > idn_common::wav::MAX_DATA {
        return Ok(false);
    }
    let mut put = |at: u64, v: u32| -> io::Result<()> {
        f.seek(SeekFrom::Start(at))?;
        f.write_all(&v.to_le_bytes())
    };
    put(4, riff)?;
    if let Some(at) = fact_at {
        put(at, (whole / frame) as u32)?;
    }
    put(data_at - 4, data)?;
    f.sync_data()?;
    Ok(true)
}

/// Whether chunks follow from `at` to the file's end `end` in `f`: a marker chunk (`cue `,
/// `LIST`) starts there (one being written when its desk stopped), or chunks, each a
/// four-character id and a size that fits, run exactly to the end.
fn chunks_follow(f: &mut std::fs::File, at: u64, end: u64) -> io::Result<bool> {
    if at + 4 > end {
        return Ok(false);
    }
    Ok(idn_common::wav::marker_chunk_at(f, at)?
        || idn_common::wav::chunks_to(f, at, end)?.is_some())
}

/// The recording in `dir` in full: `{"rate", "tracks": [{"channel", "name", "input",
/// "file", "files", "bytes"}], "seconds", "bytes", "format", "markers", "marker_count",
/// "start", "start_site_ns", "growing", "desk"}`. The catalog's item has all of it but
/// `markers` ([`listing`]).
///
/// `files` are a track's file and its later parts, `bytes` theirs; `seconds` the longest
/// track's, from the WAV headers (no sound read); `bytes` at the top the whole folder's;
/// `format` its tracks' (`float32`, `pcm24`, `pcm16` or `pcm32`; `null` when none could
/// be read); `markers` the list `markers.json` holds, as it is, `marker_count` how many;
/// `start` the desk's local
/// time it started, `start_site_ns` its first sample's site time (`null`: none); `desk`
/// the desk's name when the manifest gives one.
pub fn facts(dir: &Path) -> Value {
    let mut v = facts_kept(dir);
    v["growing"] = json!(growing(dir));
    v
}

/// [`facts`] but `growing` (which changes with time alone).
fn facts_kept(dir: &Path) -> Value {
    let read = |name: &str, max: u64| -> Value {
        idn_common::fsutil::read_capped(&dir.join(name), max)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(Value::Null)
    };
    let folder = RecordingFolder::new(dir);
    let manifest = folder.manifest().unwrap_or_default();
    let session = manifest.value();
    let markers = match read(MARKERS, MARKERS_MAX)
        .get_mut("markers")
        .map(Value::take)
    {
        Some(Value::Array(m)) => Value::Array(m),
        _ => json!([]),
    };
    let mut rate = manifest.rate().unwrap_or(0);
    let mut format: Option<&'static str> = None;
    let mut longest = 0u64;
    let mut tracks = Vec::new();
    for t in manifest.tracks().take(TRACKS_MAX) {
        let file = t.file();
        let (mut files, mut bytes, mut frames) = (Vec::new(), 0u64, 0u64);
        for p in file.map(|f| folder.parts(f)).unwrap_or_default() {
            let path = dir.join(&p);
            bytes += std::fs::metadata(&path).map_or(0, |m| m.len());
            if let Some(h) = wav_head(&path) {
                format = format.or(Some(h.format));
                frames += h.data / h.frame.max(1);
                if rate == 0 {
                    rate = h.rate;
                }
            }
            files.push(p);
        }
        longest = longest.max(frames);
        let t = t.value();
        tracks.push(
            json!({"channel": t["channel"], "name": t["name"], "input": t["input"],
            "file": file, "files": files, "bytes": bytes}),
        );
    }
    let seconds = if rate == 0 {
        0.0
    } else {
        longest as f64 / f64::from(rate)
    };
    let marker_count = markers.as_array().map_or(0, Vec::len);
    json!({
        "rate": rate, "tracks": tracks, "seconds": seconds,
        "bytes": stat(dir).map_or(0, |(b, _)| b), "format": format, "markers": markers,
        "marker_count": marker_count,
        "start": session["started"], "start_site_ns": session["start_site_ns"],
        "desk": session["desk"].as_str(),
    })
}

/// Facts read, by recording folder, with the folder's size and time they were read for.
static KNOWN: Mutex<BTreeMap<PathBuf, (u64, u64, Value)>> = Mutex::new(BTreeMap::new());

/// The recording in `dir` as the catalog lists it (an item's `recording`): [`facts`]
/// without the `markers` list (a long one in every listing would weigh on each catalog
/// answer; `marker_count` says how many). Its folder's size and time now `size` and
/// `mtime`: read again only once those changed.
pub(crate) fn listing(dir: &Path, size: u64, mtime: u64) -> Value {
    let kept = KNOWN
        .lock_ok()
        .get(dir)
        .filter(|(s, m, _)| (*s, *m) == (size, mtime))
        .map(|(_, _, v)| v.clone());
    let mut v = kept.unwrap_or_else(|| {
        let mut v = facts_kept(dir);
        if let Some(o) = v.as_object_mut() {
            o.remove("markers");
        }
        let mut k = KNOWN.lock_ok();
        if k.len() >= KNOWN_MAX {
            k.clear();
        }
        k.insert(dir.to_owned(), (size, mtime, v.clone()));
        v
    });
    v["growing"] = json!(growing(dir));
    v
}

/// The files of the recording in `dir`, by their path in it (`/` between folders) with
/// their bytes, in order: every file but its [`LOCK`], its edit lists' locks
/// ([`edit_lock`]) and those the library never shows (hidden, temp files).
pub fn files(dir: &Path) -> Vec<(String, u64)> {
    fn list(at: &Path, prefix: &str, depth: usize, out: &mut Vec<(String, u64)>) {
        for e in std::fs::read_dir(at).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !crate::filekinds::shown_name(&name)
                || (prefix.is_empty()
                    && (name == LOCK || edit_lock(&name) || edit_held(&name) || edit_ask(&name)))
            {
                continue;
            }
            // (Links not followed: what is listed is what can be fetched.)
            let Ok(t) = e.file_type() else { continue };
            let rel = format!("{prefix}{name}");
            if t.is_dir() && depth < DEPTH_MAX {
                list(&e.path(), &format!("{rel}/"), depth + 1, out);
            } else if t.is_file()
                && let Ok(m) = e.metadata()
            {
                out.push((rel, m.len()));
            }
        }
    }
    let mut out = Vec::new();
    list(dir, "", 0, &mut out);
    out.sort();
    out
}

/// Whether any sound file is in the recording folder `dir`, at any depth, hidden ones and
/// ones still coming in (`.part`) too. Unlike [`files`], an error when a part of it can't
/// be read or is a link: not known then.
pub(crate) fn has_sound(dir: &Path) -> io::Result<bool> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        let t = e.file_type()?;
        if t.is_dir() {
            if has_sound(&e.path())? {
                return Ok(true);
            }
        } else if !t.is_file() {
            return Err(io::Error::other(format!("{name} is not a plain file")));
        } else if crate::filekinds::kind_by_name(name.strip_suffix(".part").unwrap_or(&name))
            == "sound"
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The file at path `rel` inside the recording in `dir` ([`files`]' names), as it is on
/// the disk: `None` for a path that isn't a plain one inside (`..`, absolute, hidden), for
/// one that leads out of the folder through a link, for its [`LOCK`] and its edit lists'
/// locks ([`edit_lock`]), and for no file.
pub fn file_in(dir: &Path, rel: &str) -> Option<PathBuf> {
    if !crate::safe_name(rel) || rel == LOCK || edit_lock(rel) || edit_held(rel) || edit_ask(rel) {
        return None;
    }
    let real = dir.join(rel).canonicalize().ok()?;
    let base = dir.canonicalize().ok()?;
    (real.starts_with(&base) && real.is_file()).then_some(real)
}

/// Whether `file` is `prefix`, a mix version's or an edit list's name (1–40 of `A–Z a–z
/// 0–9 - _`), then `suffix`.
fn named(file: &str, prefix: &str, suffix: &str) -> bool {
    file.strip_prefix(prefix)
        .and_then(|r| r.strip_suffix(suffix))
        .is_some_and(file_name_ok)
}

/// Whether `file` is a mix version's file (idn-mixer.md §M.36): `mix.NAME.jsonl` directly
/// in the recording, `NAME` 1–40 of `A–Z a–z 0–9 - _`.
pub fn mix_file(file: &str) -> bool {
    named(file, store::MIX_PREFIX, store::MIX_SUFFIX)
}

/// Whether `file` is a clip edit list's file or its history's (idn-mixer.md §M.37):
/// `edit.NAME.json` or `edit.NAME.undo.jsonl` directly in the recording, `NAME` as a mix
/// version's ([`EDIT_PREFIX`]).
pub fn edit_file(file: &str) -> bool {
    named(file, EDIT_PREFIX, EDIT_SUFFIX) || named(file, EDIT_PREFIX, EDIT_UNDO_SUFFIX)
}

/// Whether `file` is an edit list's lock (`edit.NAME.lock`): held by the desk that has the
/// list open, on its own machine only, so never listed, read, put or taken out.
pub fn edit_lock(file: &str) -> bool {
    named(file, EDIT_PREFIX, EDIT_LOCK_SUFFIX)
}

/// Whether `file` is the mark of an edit list open on another machine
/// (`edit.NAME.held`).
pub fn edit_held(file: &str) -> bool {
    named(file, EDIT_PREFIX, EDIT_HELD_SUFFIX)
}

/// Whether `file` is a desk's question about an edit list (`edit.NAME.ask`).
pub fn edit_ask(file: &str) -> bool {
    named(file, EDIT_PREFIX, EDIT_ASK_SUFFIX)
}

/// The question's file for edit list `name` in a recording's folder.
fn ask_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{EDIT_PREFIX}{name}{EDIT_ASK_SUFFIX}"))
}

/// A desk asks the Node keeping the mirror in `dir` about edit list `name`: the library
/// asked now who has it open (the name held for this machine when nobody has) and
/// whether it has that list. Answered once [`ask_waiting`] says no: the list's mark
/// ([`held_by`]) and its file in `dir` are then as the library had them.
pub fn ask(dir: &Path, name: &str) -> std::io::Result<()> {
    std::fs::write(ask_file(dir, name), b"")
}

/// Whether the question about edit list `name` is still to be answered.
pub fn ask_waiting(dir: &Path, name: &str) -> bool {
    ask_file(dir, name).is_file()
}

/// The question about edit list `name` answered (or given up by its desk).
pub fn ask_done(dir: &Path, name: &str) {
    let _ = std::fs::remove_file(ask_file(dir, name));
}

/// The edit lists of the recording in `dir` a desk here asks about now ([`ask`]).
pub fn asked(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let f = e.file_name().to_string_lossy().into_owned();
            edit_ask(&f).then(|| f[EDIT_PREFIX.len()..f.len() - EDIT_ASK_SUFFIX.len()].to_owned())
        })
        .collect();
    out.sort();
    out
}

/// The edit list an edit list's file or its history's is of ([`edit_file`]).
pub fn edit_name(file: &str) -> Option<&str> {
    if !edit_file(file) {
        return None;
    }
    let rest = file.strip_prefix(EDIT_PREFIX)?;
    rest.strip_suffix(EDIT_UNDO_SUFFIX)
        .or_else(|| rest.strip_suffix(EDIT_SUFFIX))
}

/// The mark's file for edit list `name` in a recording's folder.
fn held_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{EDIT_PREFIX}{name}{EDIT_HELD_SUFFIX}"))
}

/// Marks edit list `name` of the recording in `dir` as open on another machine (`by`,
/// its name) for [`HOLD_FOR`] from now, by this machine's clock: written again while it
/// stays so.
pub fn hold_mark(dir: &Path, name: &str, by: &str) {
    let until = idn_common::epoch::secs() + HOLD_FOR.as_secs();
    let v = serde_json::json!({"by": by, "until": until});
    let _ = idn_common::fsutil::write_atomic(&held_file(dir, name), v.to_string().as_bytes());
}

/// Takes the mark of edit list `name` away.
pub fn hold_clear(dir: &Path, name: &str) {
    let _ = std::fs::remove_file(held_file(dir, name));
}

/// The machine edit list `name` of the recording in `dir` is open on, when it is open on
/// another one than this ([`hold_mark`], not yet run out).
pub fn held_by(dir: &Path, name: &str) -> Option<String> {
    let v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(held_file(dir, name)).ok()?).ok()?;
    (v["until"].as_u64()? > idn_common::epoch::secs())
        .then(|| v["by"].as_str().unwrap_or("").to_owned())
}

/// The edit lists of the recording in `dir` a desk on this machine has open now: those
/// whose lock ([`edit_lock`]) there is held (one a stopped desk left behind is held by
/// nobody).
pub fn locked(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let f = e.file_name().to_string_lossy().into_owned();
            if !edit_lock(&f) {
                return None;
            }
            let held = std::fs::File::open(e.path())
                .is_ok_and(|l| matches!(l.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
            held.then(|| f[EDIT_PREFIX.len()..f.len() - EDIT_LOCK_SUFFIX.len()].to_owned())
        })
        .collect();
    out.sort();
    out
}

/// Which copy of file `file` the recording in `dir` has: its bytes and the time it was
/// last written (milliseconds). `None`: no such file.
pub fn stamp(dir: &Path, file: &str) -> Option<(u64, u64)> {
    let m = std::fs::metadata(dir.join(file))
        .ok()
        .filter(|m| m.is_file())?;
    let ms = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    Some((m.len(), ms))
}

/// Said (within its words) when a file put into a recording was made from another copy
/// than the one the recording has now.
pub const CHANGED_SINCE: &str = "changed in the library since this machine took it";

/// Whether `file` is one a desk makes in a recording and puts into it from another
/// machine: a mix version's ([`mix_file`]), an edit list's or its history's
/// ([`edit_file`]).
pub fn desk_file(file: &str) -> bool {
    mix_file(file) || edit_file(file)
}

/// Whether `file`, by its path in a recording, is its manifest or something people made in it:
/// its markers, a mix version, an edit list or its history. (Anything else but its sound is
/// made again from these: waveforms, the thumbnail.)
pub(crate) fn kept_file(file: &str) -> bool {
    file == SESSION || file == MARKERS || desk_file(file)
}

/// The newest of an edit list's history file's `text` in at most `most` bytes, a history
/// of its own: the oldest steps left out until it fits (all of it when it fits as it
/// is). The file is lines of JSON, read in order: `{"step": …}` adds a step after the
/// place in the history (those after it dropped), `{"replace": …}` puts one in the last
/// step's stead, `{"position": N}` is the place (how many steps are done); a torn line
/// is skipped. For a copy sent where a file's size is limited ([`PUT_MAX`]).
pub fn edit_history_newest(text: &str, most: usize) -> String {
    if text.len() <= most {
        return text.to_owned();
    }
    let mut steps: Vec<String> = Vec::new();
    let mut position = 0usize;
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(p) = v["position"].as_u64() {
            position = usize::try_from(p).unwrap_or(usize::MAX).min(steps.len());
        } else if !v["step"].is_null() {
            steps.truncate(position);
            steps.push(json!({"step": v["step"]}).to_string());
            position = steps.len();
        } else if !v["replace"].is_null() {
            steps.truncate(position);
            steps.pop();
            steps.push(json!({"step": v["replace"]}).to_string());
            position = steps.len();
        }
    }
    let place = |p: usize| format!("{}\n", json!({"position": p}));
    let mut left = most.saturating_sub(place(position).len());
    let mut kept = 0;
    for s in steps.iter().rev() {
        if s.len() + 1 > left {
            break;
        }
        left -= s.len() + 1;
        kept += 1;
    }
    let gone = steps.len() - kept;
    let mut out = String::new();
    for s in &steps[gone..] {
        out.push_str(s);
        out.push('\n');
    }
    out.push_str(&place(position.saturating_sub(gone)));
    out
}

/// Whether a file `file` of `bytes` bytes may be put into a recording ([`put`]): why not
/// when it may not.
pub fn put_ok(file: &str, bytes: u64) -> Result<(), String> {
    if !desk_file(file) {
        return Err(format!(
            "file: only a mix version's or an edit list's file is taken into a recording (mix.NAME.jsonl, edit.NAME.json, edit.NAME.undo.jsonl; NAME 1–{MIX_NAME_MAX} of A–Z a–z 0–9 - _), not {file:?}"
        ));
    }
    if bytes > PUT_MAX {
        return Err(format!(
            "{file}: {bytes} bytes, more than a recording takes ({PUT_MAX})"
        ));
    }
    Ok(())
}

/// Puts file `file` with `bytes` into the recording in `dir`: only a mix version's or an
/// edit list's ([`put_ok`]), written whole (a temporary file beside it renamed over it),
/// so a desk reading it never reads half of one. One of that name is replaced.
pub fn put(dir: &Path, file: &str, bytes: &[u8]) -> Result<(), String> {
    put_ok(file, bytes.len() as u64)?;
    if !is_recording(dir) {
        return Err("not a recording".into());
    }
    idn_common::fsutil::write_atomic(&dir.join(file), bytes).map_err(|e| format!("{file}: {e}"))
}

/// Takes file `file` out of the recording in `dir`: only a mix version's or an edit
/// list's ([`put_ok`]'s names). Whether it was there.
pub fn take_out(dir: &Path, file: &str) -> Result<bool, String> {
    put_ok(file, 0)?;
    if !is_recording(dir) {
        return Err("not a recording".into());
    }
    match std::fs::remove_file(dir.join(file)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{file}: {e}")),
    }
}

/// The backup's rules (rclone's filter rules, from the library's folder `library`) for
/// the recordings being written now: each such folder in [`FOLDER`], and each single file
/// with its parts and its mark, left out of this copy, to be copied whole by a later one. Asked before each copy of the library.
pub fn growing_excludes(library: &Path) -> Vec<String> {
    growing_in(&library.join(FOLDER))
        .into_iter()
        .map(|r| format!("/{FOLDER}{r}"))
        .collect()
}

/// As [`growing_excludes`], for a folder `recordings` that holds the recordings itself (a
/// desk's own): the rules from that folder.
pub fn growing_in(recordings: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(recordings)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && growing(&e.path()))
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            format!("/{}/**", glob_escaped(&name))
        })
        .collect();
    for rel in marked_files(recordings) {
        if !file_growing(&recordings.join(&rel)) {
            continue;
        }
        let (at, name) = rel.rsplit_once('/').unwrap_or(("", &rel));
        let folder = match at {
            "" => "/".to_owned(),
            at => format!("/{}/", glob_escaped(at)),
        };
        out.push(format!("{folder}{}", glob_escaped(name)));
        out.push(format!("{folder}{}", glob_escaped(&file_lock(name))));
        if let Some((stem, ext)) = name.rsplit_once('.') {
            let (stem, ext) = (glob_escaped(stem), glob_escaped(ext));
            out.push(format!("{folder}{stem}-[0-9]*.{ext}"));
        }
    }
    out.sort();
    out
}

/// A name as a filter rule matches it alone: rclone's special characters escaped.
pub fn glob_escaped(name: &str) -> String {
    let mut s = String::with_capacity(name.len());
    for c in name.chars() {
        if "\\*?[]{}".contains(c) {
            s.push('\\');
        }
        s.push(c);
    }
    s
}

/// The folder `dir`'s bytes and newest file's time (Unix seconds), its folders' too;
/// links not followed. An error only when the folder itself can't be listed.
pub(crate) fn stat(dir: &Path) -> io::Result<(u64, u64)> {
    let (mut bytes, mut newest) = (0u64, 0u64);
    let mut todo = vec![(dir.to_owned(), 0usize)];
    let mut top = true;
    while let Some((at, depth)) = todo.pop() {
        let rd = match std::fs::read_dir(&at) {
            Ok(rd) => rd,
            Err(e) if top => return Err(e),
            Err(_) => continue,
        };
        top = false;
        // (A file gone between the listing and its look, a temp file renamed: passed over.)
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() && depth < DEPTH_MAX {
                todo.push((e.path(), depth + 1));
            } else if t.is_file()
                && let Ok(m) = e.metadata()
            {
                bytes += m.len();
                newest = newest.max(crate::index::mtime_of(&m));
            }
        }
    }
    Ok((bytes, newest))
}

/// Whether `f` is a plain file name: no folder, nothing that leads out.
pub(crate) fn plain(f: &str) -> bool {
    !f.is_empty() && f != "." && f != ".." && !f.contains(['/', '\\', '\0'])
}

/// What a WAV's header says.
struct WavHead {
    /// `float32`, `pcm24`, `pcm16` or `pcm32`.
    format: &'static str,
    rate: u32,
    /// Bytes a frame.
    frame: u64,
    /// Bytes of sound: as its header says, or to the file's end when the header doesn't
    /// say (still being written, or cut short).
    data: u64,
}

/// The header of the WAV at `path` (its chunks up to the sound, no sound read); `None`
/// when it isn't a WAV of one of those formats.
fn wav_head(path: &Path) -> Option<WavHead> {
    let mut f = std::fs::File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut w = WavChunks::open(&mut f).ok()??;
    let mut fmt = None;
    // (A WAV of ours has three chunks before its sound; another program's a few more.)
    for _ in 0..64 {
        let c = w.chunk().ok()??;
        match &c.id {
            b"fmt " => {
                if c.len > 1024 {
                    return None;
                }
                fmt = Some(WavFmt::of(&w.contents(&c, c.len).ok()?)?);
            }
            b"data" => {
                let fmt = fmt?;
                let left = size.saturating_sub(c.at);
                return Some(WavHead {
                    format: match fmt.pcm()? {
                        Pcm::F32 => "float32",
                        Pcm::I24 => "pcm24",
                        Pcm::I16 => "pcm16",
                        Pcm::I32 => "pcm32",
                    },
                    rate: fmt.rate,
                    frame: fmt.frame(),
                    data: idn_common::wav::said_data(c.len, left).unwrap_or(left),
                });
            }
            _ => {}
        }
    }
    None
}

/// A small recording for tests: `Recordings/NAME/` in the library at `lib`, two 48 kHz
/// float tracks (`01 Vox.wav` of `frames` frames, `02 Keys.wav` of half that, in two
/// parts) and two markers. Its folder.
#[cfg(test)]
pub(crate) fn fake(lib: &Path, name: &str, frames: u64) -> PathBuf {
    use idn_common::pcm::Pcm;
    let dir = lib.join(FOLDER).join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let wav = |file: &str, frames: u64| {
        let data = frames * 4;
        let mut b = idn_common::wav::header(Pcm::F32, 1, 48_000, data);
        b.resize(b.len() + data as usize, 0);
        std::fs::write(dir.join(file), b).unwrap();
    };
    wav("01 Vox.wav", frames);
    wav("02 Keys.wav", frames / 4);
    wav("02 Keys part 2.wav", frames / 4);
    let session = json!({
        "rate": 48_000, "started": "2026-12-13 10:30:00", "start_site_ns": 1_234_567_890,
        "desk": "Main desk",
        "tracks": [
            {"channel": 1, "name": "Vox", "input": 1, "file": "01 Vox.wav"},
            {"channel": 2, "name": "Keys", "input": 2, "file": "02 Keys.wav"},
        ],
    });
    std::fs::write(dir.join(SESSION), session.to_string()).unwrap();
    let markers = json!({"rate": 48_000, "next_id": 3, "markers": [
        {"id": 1, "at_samples": 0, "at_s": 0.0, "name": "Start"},
        {"id": 2, "at_samples": 4800, "at_s": 0.1, "name": "Song", "kind": "song"},
    ]});
    std::fs::write(dir.join(MARKERS), markers.to_string()).unwrap();
    dir
}

/// Every file in `dir` (its folders' too) made `ago` older.
#[cfg(test)]
pub(crate) fn age(dir: &Path, ago: Duration) {
    let t = SystemTime::now() - ago;
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.file_type().unwrap().is_dir() {
            age(&e.path(), ago);
        } else {
            let f = std::fs::File::options().write(true).open(e.path()).unwrap();
            f.set_modified(t).unwrap();
        }
    }
}

#[cfg(test)]
mod tests;
