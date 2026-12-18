//! Multitrack recordings in the library (idn-extensions.md §E.12.11.5): a desk writes each
//! recording as a folder of its own under the library's [`FOLDER`], with a [`SESSION`]
//! manifest (its rate, start and tracks), a mono WAV a track (`NN Name.wav`, and
//! `NN Name part 2.wav`… past about six hours) and its markers ([`MARKERS`]).
//!
//! Such a folder is one item of kind [`KIND`]: its size the folder's total, its time its
//! newest file's, so a change to any file reads its facts again ([`facts`]). The files in
//! it are not items of their own and are never probed, thumbnailed or given preview
//! copies. A recording is never synced between campuses; it is in the cloud backup with
//! the rest of the library, except while it is being written ([`growing`]). Elsewhere in
//! the library a `session.json` means nothing.
//!
//! While it records, the desk keeps [`LOCK`] in the folder ([`mark_growing`],
//! [`clear_growing`]): the item is `growing`, and it can't be deleted, moved or left out
//! of the backup's next pass. A lock left by a desk that stopped is let go of by itself:
//! older than [`STALE`] in a folder where no file changed for as long. Such a recording's
//! tracks' headers are then put right to what the files hold, and the lock removed
//! ([`finish_abandoned`]).

use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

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
const SESSION_MAX: u64 = 1 << 20;
/// The markers read, at most (bytes): the desk's most markers, each with the most data.
const MARKERS_MAX: u64 = 16 << 20;
/// Tracks read from a manifest, at most.
const TRACKS_MAX: usize = 1024;
/// Parts of one track looked for, at most.
const PARTS_MAX: u32 = 1000;
/// Folders inside a recording looked into, at most this deep.
const DEPTH_MAX: usize = 8;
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
    let now = SystemTime::now();
    // (A time ahead of this clock counts as now.)
    let fresh = |t: io::Result<SystemTime>| {
        t.is_ok_and(|t| now.duration_since(t).map_or(true, |age| age < within))
    };
    if fresh(m.modified()) {
        return true;
    }
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.metadata()
                .is_ok_and(|m| m.is_file() && fresh(m.modified()))
        })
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
    if !dir.join(LOCK).is_file()
        || growing(dir)
        || whole_seconds(dir).is_some()
        || !is_recording(dir)
    {
        return Ok(false);
    }
    let session: Value = idn_common::fsutil::read_capped(&dir.join(SESSION), SESSION_MAX)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or(Value::Null);
    for t in session["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .take(TRACKS_MAX)
    {
        let Some(file) = t["file"].as_str().filter(|f| plain(f)) else {
            continue;
        };
        for p in parts(dir, file) {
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
/// line for each one put right, and for each that failed (once a folder: not again at
/// every look while it fails the same way).
pub fn finish_abandoned_in(library: &Path) -> Vec<String> {
    static SAID: Mutex<BTreeMap<PathBuf, String>> = Mutex::new(BTreeMap::new());
    let mut lines = Vec::new();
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
    let mut head = [0u8; 20];
    if size < 20 || f.read_exact(&mut head).is_err() {
        return Ok(false);
    }
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    if &head[..4] != b"RIFF" || &head[8..16] != b"WAVEfmt " {
        return Ok(false);
    }
    // The format: 16 bytes for PCM, 18 for float (then a `fact`), as the desk writes them.
    let fmt_len = u32_at(&head[..], 16);
    if fmt_len != 16 && fmt_len != 18 {
        return Ok(false);
    }
    // (A file shorter than its header: none of a desk's, left as it is.)
    let mut fmt = [0u8; 18];
    if f.read_exact(&mut fmt[..fmt_len as usize]).is_err() {
        return Ok(false);
    }
    let u16_at = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
    let (tag, channels, align, bits) = (u16_at(0), u16_at(2), u16_at(12), u16_at(14));
    let float = match (tag, bits, fmt_len) {
        (1, 16 | 24 | 32, 16) => false,
        (3, 32, 18) => true,
        _ => return Ok(false),
    };
    let frame = u64::from(channels) * u64::from(bits) / 8;
    if channels == 0 || u64::from(align) != frame {
        return Ok(false);
    }
    let mut at = 20 + u64::from(fmt_len);
    let mut chunk = [0u8; 8];
    let mut fact_at = None;
    if float {
        if f.read_exact(&mut chunk).is_err() || &chunk[..4] != b"fact" || u32_at(&chunk[..], 4) != 4
        {
            return Ok(false);
        }
        fact_at = Some(at + 8);
        at += 12;
        f.seek(SeekFrom::Start(at))?;
    }
    if f.read_exact(&mut chunk).is_err() || &chunk[..4] != b"data" {
        return Ok(false);
    }
    let data_at = at + 8;
    let said = u32_at(&chunk[..], 4);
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
fn chunks_follow(f: &mut std::fs::File, mut at: u64, end: u64) -> io::Result<bool> {
    if at + 4 > end {
        return Ok(false);
    }
    let mut ch = [0u8; 8];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut ch[..4])?;
    if matches!(&ch[..4], b"cue " | b"LIST") {
        return Ok(true);
    }
    while at < end {
        if at + 8 > end {
            return Ok(false);
        }
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut ch)?;
        if !ch[..4].iter().all(|c| (0x20..0x7f).contains(c)) {
            return Ok(false);
        }
        let len = u64::from(u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]));
        if at + 8 + len > end {
            return Ok(false);
        }
        at = (at + 8 + len + len % 2).min(end);
    }
    Ok(true)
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
    let session = read(SESSION, SESSION_MAX);
    let markers = match read(MARKERS, MARKERS_MAX)
        .get_mut("markers")
        .map(Value::take)
    {
        Some(Value::Array(m)) => Value::Array(m),
        _ => json!([]),
    };
    let mut rate = session["rate"]
        .as_u64()
        .and_then(|r| u32::try_from(r).ok())
        .unwrap_or(0);
    let mut format: Option<&'static str> = None;
    let mut longest = 0u64;
    let mut tracks = Vec::new();
    for t in session["tracks"]
        .as_array()
        .into_iter()
        .flatten()
        .take(TRACKS_MAX)
    {
        let file = t["file"].as_str().filter(|f| plain(f));
        let (mut files, mut bytes, mut frames) = (Vec::new(), 0u64, 0u64);
        for p in file.map(|f| parts(dir, f)).unwrap_or_default() {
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
        .is_some_and(|n| {
            (1..=MIX_NAME_MAX).contains(&n.len())
                && n.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// Whether `file` is a mix version's file (idn-mixer.md §M.36): `mix.NAME.jsonl` directly
/// in the recording, `NAME` 1–40 of `A–Z a–z 0–9 - _`.
pub fn mix_file(file: &str) -> bool {
    named(file, "mix.", ".jsonl")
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
/// the recordings being written now: each such folder in [`FOLDER`] left out of this
/// copy, to be copied whole by a later one. Asked before each copy of the library.
pub fn growing_excludes(library: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(library.join(FOLDER))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()) && growing(&e.path()))
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            format!("/{FOLDER}/{}/**", glob_escaped(&name))
        })
        .collect();
    out.sort();
    out
}

/// A name as a filter rule matches it alone: rclone's special characters escaped.
fn glob_escaped(name: &str) -> String {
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
fn plain(f: &str) -> bool {
    !f.is_empty() && f != "." && f != ".." && !f.contains(['/', '\\', '\0'])
}

/// A track's file `file` and the later parts the desk wrote after it (`STEM part 2.wav`,
/// `part 3`…), those there.
fn parts(dir: &Path, file: &str) -> Vec<String> {
    let mut out = vec![file.to_owned()];
    let stem = file
        .len()
        .checked_sub(4)
        .filter(|&n| file.is_char_boundary(n) && file[n..].eq_ignore_ascii_case(".wav"))
        .map_or(file, |n| &file[..n]);
    for n in 2..=PARTS_MAX {
        let next = format!("{stem} part {n}.wav");
        if !dir.join(&next).is_file() {
            break;
        }
        out.push(next);
    }
    out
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
    let mut head = [0u8; 12];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let (mut fmt, mut at) = (None, 12u64);
    // (A WAV of ours has three chunks before its sound; another program's a few more.)
    for _ in 0..64 {
        let mut ch = [0u8; 8];
        f.read_exact(&mut ch).ok()?;
        let len = u64::from(u32::from_le_bytes([ch[4], ch[5], ch[6], ch[7]]));
        at += 8;
        match &ch[..4] {
            b"fmt " => {
                if !(16..=1024).contains(&len) {
                    return None;
                }
                let mut b = vec![0u8; len as usize];
                f.read_exact(&mut b).ok()?;
                let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
                let mut tag = u16_at(0);
                // WAVE_FORMAT_EXTENSIBLE: the sub-format's first two bytes.
                if tag == 0xFFFE && b.len() >= 26 {
                    tag = u16_at(24);
                }
                let rate = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
                fmt = Some((tag, u16_at(2), rate, u16_at(14)));
            }
            b"data" => {
                let (tag, channels, rate, bits) = fmt?;
                let format = match (tag, bits) {
                    (3, 32) => "float32",
                    (1, 24) => "pcm24",
                    (1, 16) => "pcm16",
                    (1, 32) => "pcm32",
                    _ => return None,
                };
                let left = size.saturating_sub(at);
                let data = if len == 0 || len == 0xFFFF_FFFF || len > left {
                    left
                } else {
                    len
                };
                return Some(WavHead {
                    format,
                    rate,
                    frame: u64::from(channels.max(1)) * u64::from(bits) / 8,
                    data,
                });
            }
            _ => {}
        }
        at += len + len % 2;
        f.seek(SeekFrom::Start(at)).ok()?;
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
mod tests {
    use super::*;

    #[test]
    fn a_recordings_facts_from_its_files() {
        let lib = idn_common::testing::TempDir::new("lib-rec-facts");
        let dir = fake(&lib, "Sunday", 9600);
        let v = facts(&dir);
        assert_eq!(v["rate"], 48_000);
        assert_eq!(v["format"], "float32");
        // The longest track's length; the parts of a track counted together.
        assert_eq!(v["seconds"], 0.2);
        assert_eq!(v["tracks"][0]["files"], json!(["01 Vox.wav"]));
        assert_eq!(
            v["tracks"][1]["files"],
            json!(["02 Keys.wav", "02 Keys part 2.wav"])
        );
        assert_eq!(v["tracks"][1]["name"], "Keys");
        let wavs: u64 = ["01 Vox.wav", "02 Keys.wav", "02 Keys part 2.wav"]
            .iter()
            .map(|f| std::fs::metadata(dir.join(f)).unwrap().len())
            .sum();
        assert_eq!(
            v["tracks"][0]["bytes"].as_u64().unwrap() + v["tracks"][1]["bytes"].as_u64().unwrap(),
            wavs
        );
        assert_eq!(v["bytes"], stat(&dir).unwrap().0);
        assert_eq!(v["markers"].as_array().unwrap().len(), 2);
        assert_eq!(v["markers"][1]["kind"], "song");
        assert_eq!(v["marker_count"], 2);
        // The catalog's copy: the count without the list.
        let (size, mtime) = stat(&dir).unwrap();
        let l = listing(&dir, size, mtime);
        assert_eq!(l["marker_count"], 2);
        assert!(l.get("markers").is_none());
        assert_eq!(l["seconds"], v["seconds"]);
        assert_eq!(
            (&v["start"], &v["start_site_ns"], &v["desk"]),
            (
                &json!("2026-12-13 10:30:00"),
                &json!(1_234_567_890),
                &json!("Main desk")
            )
        );
        assert_eq!(v["growing"], false);
        // A header that doesn't say its length yet (being written): to the file's end.
        let mut b = std::fs::read(dir.join("01 Vox.wav")).unwrap();
        let at = b.len() - 9600 * 4 - 4;
        b[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
        b.extend_from_slice(&[0u8; 4800 * 4]);
        std::fs::write(dir.join("01 Vox.wav"), b).unwrap();
        assert_eq!(facts(&dir)["seconds"], 0.3);
        // 24-bit tracks.
        let mut b = idn_common::wav::header(idn_common::pcm::Pcm::I24, 1, 48_000, 6);
        b.extend_from_slice(&[0u8; 6]);
        let d2 = fake(&lib, "Pcm", 10);
        for f in ["01 Vox.wav", "02 Keys.wav", "02 Keys part 2.wav"] {
            std::fs::write(d2.join(f), &b).unwrap();
        }
        assert_eq!(facts(&d2)["format"], "pcm24");
    }

    #[test]
    fn growing_while_locked_and_not_once_the_lock_is_stale() {
        let lib = idn_common::testing::TempDir::new("lib-rec-growing");
        let dir = fake(&lib, "Live", 480);
        assert!(!growing(&dir));
        mark_growing(&dir).unwrap();
        assert!(growing(&dir));
        assert_eq!(
            growing_excludes(&lib),
            vec!["/Recordings/Live/**".to_owned()]
        );
        // An old lock while the tracks are still written: growing.
        age(&dir, Duration::from_secs(120));
        std::fs::write(dir.join("01 Vox.wav"), b"more").unwrap();
        assert!(growing(&dir));
        // An old lock and nothing written for a minute: left by a desk that stopped.
        age(&dir, Duration::from_secs(120));
        assert!(!growing(&dir));
        assert!(growing_excludes(&lib).is_empty());
        mark_growing(&dir).unwrap();
        clear_growing(&dir).unwrap();
        clear_growing(&dir).unwrap();
        assert!(!growing(&dir));
        // A name with the filter's special characters matches only itself.
        let odd = fake(&lib, "Take [1] {a}", 48);
        mark_growing(&odd).unwrap();
        assert_eq!(
            growing_excludes(&lib),
            vec![r"/Recordings/Take \[1\] \{a\}/**".to_owned()]
        );
    }

    #[test]
    fn files_inside_only() {
        let lib = idn_common::testing::TempDir::new("lib-rec-files");
        let dir = fake(&lib, "Sunday", 48);
        mark_growing(&dir).unwrap();
        std::fs::create_dir_all(dir.join("peaks")).unwrap();
        std::fs::write(dir.join("peaks/01.dat"), b"pk").unwrap();
        std::fs::write(dir.join(".hidden"), b"x").unwrap();
        std::fs::write(lib.join("secret.txt"), b"secret").unwrap();
        let names: Vec<String> = files(&dir).into_iter().map(|(f, _)| f).collect();
        assert_eq!(
            names,
            [
                "01 Vox.wav",
                "02 Keys part 2.wav",
                "02 Keys.wav",
                "markers.json",
                "peaks/01.dat",
                "session.json"
            ]
        );
        assert!(file_in(&dir, "01 Vox.wav").is_some());
        assert!(file_in(&dir, "peaks/01.dat").is_some());
        for bad in [
            "../../secret.txt",
            "peaks/../../../secret.txt",
            "/etc/passwd",
            "",
            ".hidden",
            LOCK,
            "peaks",
            "nothing.wav",
        ] {
            assert!(file_in(&dir, bad).is_none(), "{bad}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(lib.join("secret.txt"), dir.join("out.wav")).unwrap();
            std::os::unix::fs::symlink(dir.join("01 Vox.wav"), dir.join("in.wav")).unwrap();
            assert!(file_in(&dir, "out.wav").is_none());
            assert!(file_in(&dir, "in.wav").is_some());
            assert!(!files(&dir).iter().any(|(f, _)| f == "out.wav"));
        }
    }

    /// A recording in the library: one item of its own kind, the files in it none; its
    /// facts read again when it changes; refused changes while it is being made; into the
    /// trash and back as a whole folder; its files read by path, never one outside it.
    #[test]
    fn one_item_a_recording() {
        let base = idn_common::testing::TempDir::new("lib-rec-item");
        let lib = base.join("library");
        let dir = fake(&lib, "Sunday 12.13", 9600);
        // A `session.json` elsewhere is a file; a folder in Recordings without one is a
        // folder.
        std::fs::create_dir_all(lib.join("Other")).unwrap();
        std::fs::write(lib.join("Other/session.json"), b"{}").unwrap();
        std::fs::create_dir_all(lib.join("Recordings/Loose")).unwrap();
        std::fs::write(lib.join("Recordings/Loose/01 Bass.wav"), b"RIFF").unwrap();
        std::fs::write(base.join("secret.txt"), b"secret").unwrap();
        let s = crate::server::LibraryServer::open(&lib, "SERVER").unwrap();
        let c = s.catalog();
        let mut paths: Vec<&str> = c.items.iter().map(|i| i.path.as_str()).collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "Other/session.json",
                "Recordings/Loose/01 Bass.wav",
                "Recordings/Sunday 12.13"
            ]
        );
        assert!(c.folders.contains(&"Recordings/Loose".to_owned()));
        assert!(!c.folders.iter().any(|f| f.starts_with("Recordings/Sunday")));
        let it = c.items.iter().find(|i| i.kind == KIND).unwrap().clone();
        assert_eq!(
            (it.path.as_str(), it.folder.as_str(), it.title.as_str()),
            ("Recordings/Sunday 12.13", "Recordings", "Sunday 12.13")
        );
        assert_eq!((it.size, it.duration), (stat(&dir).unwrap().0, Some(0.2)));
        assert!(it.sha256.is_none());
        let r = it.recording.clone().unwrap();
        assert_eq!(
            (r["rate"].as_u64(), r["bytes"].as_u64()),
            (Some(48_000), Some(it.size))
        );
        assert_eq!(r["tracks"].as_array().unwrap().len(), 2);
        assert_eq!(r["growing"], false);
        assert_eq!(crate::Catalog::from_json(&c.to_json()).unwrap(), c);
        let text: Value = serde_json::from_slice(&c.to_json_text()).unwrap();
        assert_eq!(text, c.to_json());
        let id = it.id.clone();
        // Never hashed (a folder), never probed.
        assert!(!s.index.lock_ok().unhashed().iter().any(|(i, _)| *i == id));

        // A file more in it: the same item, its facts read again.
        std::fs::write(dir.join("03 Click.wav"), b"click").unwrap();
        let c = s.catalog();
        let it = c.item(&id).unwrap();
        assert_eq!(it.size, stat(&dir).unwrap().0);
        assert_eq!(
            it.recording.as_ref().unwrap()["bytes"].as_u64(),
            Some(it.size)
        );

        // While it is being made: not deleted or moved.
        mark_growing(&dir).unwrap();
        s.rescan();
        assert_eq!(s.item(&id).unwrap().recording.unwrap()["growing"], true);
        assert_eq!(s.delete(&id, "test", None).unwrap_err(), GROWING);
        assert_eq!(s.delete(&id, "test", Some(&id)).unwrap_err(), GROWING);
        assert_eq!(s.move_item(&id, "Recordings", None).unwrap_err(), GROWING);
        clear_growing(&dir).unwrap();
        // It stays in Recordings; nothing goes into its folder.
        assert!(
            s.move_item(&id, "Archive", None)
                .unwrap_err()
                .contains("stays in Recordings/")
        );
        assert_eq!(
            s.move_item(&id, "Recordings", None).unwrap().path,
            "Recordings/Sunday 12.13"
        );
        let other = s.id_of("Other/session.json").unwrap();
        for into in ["Recordings/Sunday 12.13", "Recordings/Sunday 12.13/sub"] {
            assert!(
                s.move_item(&other, into, None)
                    .unwrap_err()
                    .contains("inside a recording"),
                "{into}"
            );
        }

        // Its files by their path in it; nothing outside it, nor its lock.
        let v = s.recording(&id).unwrap();
        assert_eq!(v["path"], "Recordings/Sunday 12.13");
        assert_eq!(v["recording"]["tracks"][0]["name"], "Vox");
        let names: Vec<&str> = v["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f["file"].as_str())
            .collect();
        assert!(names.contains(&"01 Vox.wav") && names.contains(&"03 Click.wav"));
        assert!(s.recording(&other).is_err());
        let vox = dir.join("01 Vox.wav").canonicalize().unwrap();
        assert_eq!(s.recording_file(&id, "01 Vox.wav").unwrap(), vox);
        assert_eq!(s.file(&format!("lib:{id}/01 Vox.wav")), Some(vox));
        mark_growing(&dir).unwrap();
        for bad in [
            "../../secret.txt",
            "../Loose/01 Bass.wav",
            "/etc/passwd",
            "..",
            LOCK,
        ] {
            assert!(s.recording_file(&id, bad).is_err(), "{bad}");
            assert!(s.file(&format!("lib:{id}/{bad}")).is_none(), "{bad}");
        }
        clear_growing(&dir).unwrap();
        // The recording itself is no one file.
        assert!(s.file(&format!("lib:{id}")).is_none());

        // Into the trash as a whole folder, and back with its id.
        s.delete(&id, "test", None).unwrap();
        assert!(!dir.exists() && s.item(&id).is_none());
        assert!(
            !s.catalog()
                .items
                .iter()
                .any(|i| i.path.starts_with("Recordings/Sunday"))
        );
        let back = s.restore(&id).unwrap();
        assert_eq!(
            (back.path.as_str(), back.kind.as_str()),
            ("Recordings/Sunday 12.13", KIND)
        );
        assert!(dir.join(SESSION).is_file() && dir.join("01 Vox.wav").is_file());
        let c = s.catalog();
        assert_eq!(c.items.iter().filter(|i| i.kind == KIND).count(), 1);
        assert_eq!(
            c.item(&id).unwrap().recording.as_ref().unwrap()["seconds"],
            0.2
        );
        drop(s);
    }

    /// Only a mix version's file (or an edit list's) is put into a recording, whole, and
    /// never one too big or outside it.
    #[test]
    fn only_mix_versions_and_edit_lists_are_put_into_a_recording() {
        let lib = idn_common::testing::TempDir::new("lib-rec-put");
        let dir = fake(&lib, "Sunday", 48);
        let longest = format!("mix.{}.jsonl", "a".repeat(MIX_NAME_MAX));
        for ok in [
            "mix.follow.jsonl",
            "mix.Evening_2-b.jsonl",
            "mix.x.jsonl",
            longest.as_str(),
        ] {
            assert!(mix_file(ok), "{ok}");
            put(&dir, ok, b"{\"at\": 0}\n").unwrap();
            assert_eq!(std::fs::read(dir.join(ok)).unwrap(), b"{\"at\": 0}\n");
        }
        let too_long = format!("mix.{}.jsonl", "a".repeat(MIX_NAME_MAX + 1));
        for bad in [
            "mix..jsonl",
            "mix.a.b.jsonl",
            "mix.a b.jsonl",
            "mix.a/b.jsonl",
            "mix.a\\b.jsonl",
            "sub/mix.a.jsonl",
            "../mix.a.jsonl",
            "mix.ä.jsonl",
            "mix.a.json",
            "mix.a.jsonl.bak",
            "Mix.a.jsonl",
            "moves.jsonl",
            "session.json",
            "01 Vox.wav",
            LOCK,
            "",
            too_long.as_str(),
        ] {
            assert!(!mix_file(bad), "{bad}");
            assert!(put(&dir, bad, b"x").is_err(), "{bad}");
        }
        // Nothing else was written, the recording's own files untouched.
        assert!(!dir.join("moves.jsonl").exists());
        assert!(std::fs::read(dir.join(SESSION)).unwrap().starts_with(b"{"));
        // Replaced whole; too big refused.
        put(&dir, "mix.follow.jsonl", b"second").unwrap();
        assert_eq!(
            std::fs::read(dir.join("mix.follow.jsonl")).unwrap(),
            b"second"
        );
        assert!(put_ok("mix.big.jsonl", PUT_MAX).is_ok());
        let e = put_ok("mix.big.jsonl", PUT_MAX + 1).unwrap_err();
        assert!(e.contains("more than"), "{e}");
        // Not into a folder that is no recording.
        let plain = lib.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert!(put(&plain, "mix.a.jsonl", b"x").is_err());
        // No temporary file left beside it, and the files list shows the version.
        let names: Vec<String> = files(&dir).into_iter().map(|(f, _)| f).collect();
        assert!(names.contains(&"mix.follow.jsonl".to_owned()));
        assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
    }

    /// An edit list's file and its history's are put into a recording and taken out of
    /// it as a mix version's are; its lock never is, and is never listed or read.
    #[test]
    fn edit_lists_are_put_and_taken_out_but_never_their_locks() {
        let lib = idn_common::testing::TempDir::new("lib-rec-edit");
        let dir = fake(&lib, "Sunday", 48);
        for ok in [
            "edit.cut.json",
            "edit.cut.undo.jsonl",
            "edit.Radio_2-b.json",
        ] {
            assert!(edit_file(ok) && desk_file(ok) && !edit_lock(ok), "{ok}");
            put(&dir, ok, b"{}").unwrap();
            assert_eq!(std::fs::read(dir.join(ok)).unwrap(), b"{}");
        }
        for bad in [
            "edit.cut.lock",
            "edit.cut.json.bak",
            "edit..json",
            "edit.a.b.json",
            "edit.cut.undo.json",
            "sub/edit.cut.json",
            "Edit.cut.json",
        ] {
            assert!(!edit_file(bad), "{bad}");
            assert!(put(&dir, bad, b"x").is_err(), "{bad}");
            assert!(take_out(&dir, bad).is_err(), "{bad}");
        }
        assert!(edit_lock("edit.cut.lock") && !desk_file("edit.cut.lock"));
        // A lock held there by a desk of the library's machine: not listed, not read, not
        // taken out.
        std::fs::write(dir.join("edit.cut.lock"), b"").unwrap();
        let names: Vec<String> = files(&dir).into_iter().map(|(f, _)| f).collect();
        assert!(names.contains(&"edit.cut.json".to_owned()));
        assert!(names.contains(&"edit.cut.undo.jsonl".to_owned()));
        assert!(!names.iter().any(|n| n.ends_with(".lock")), "{names:?}");
        assert!(file_in(&dir, "edit.cut.lock").is_none());
        assert!(file_in(&dir, "edit.cut.json").is_some());
        assert!(dir.join("edit.cut.lock").is_file());
        // Taken out: the list and its history, each once.
        assert_eq!(take_out(&dir, "edit.cut.json"), Ok(true));
        assert_eq!(take_out(&dir, "edit.cut.undo.jsonl"), Ok(true));
        assert_eq!(take_out(&dir, "edit.cut.json"), Ok(false));
        assert!(!dir.join("edit.cut.json").exists() && !dir.join("edit.cut.undo.jsonl").exists());
        assert!(dir.join("edit.Radio_2-b.json").is_file());
    }

    /// The sizes a WAV's header says: RIFF, the float `fact`'s sample count (none for
    /// PCM), data.
    fn said_sizes(path: &Path) -> (u32, Option<u32>, u32) {
        let b = std::fs::read(path).unwrap();
        let at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
        if &b[38..42] == b"fact" {
            (at(4), Some(at(46)), at(54))
        } else {
            (at(4), None, at(40))
        }
    }

    /// A recording whose desk was killed: its mark stale, its tracks' headers behind what
    /// the files hold (a part of a track too, and one never brought up to date). Each
    /// header is put right to the file's size in whole frames, as the library's own
    /// reader then reads it, and the mark removed. A fresh mark, a finished track with
    /// marker chunks after its sound, a file that is no WAV, a copy being fetched, and a
    /// recording with no mark are left as they are.
    #[test]
    fn a_killed_desks_recording_is_put_right() {
        let lib = idn_common::testing::TempDir::new("lib-rec-abandoned");
        let dir = fake(&lib, "Sunday", 9600);
        let append = |file: &str, bytes: usize| {
            let mut b = std::fs::read(dir.join(file)).unwrap();
            b.extend((0..bytes).map(|k| (k % 7) as u8));
            std::fs::write(dir.join(file), b).unwrap();
        };
        // 4800 frames written after the last header, and 2 bytes of a frame not whole.
        append("01 Vox.wav", 4800 * 4 + 2);
        append("02 Keys part 2.wav", 1200 * 4);
        // One never brought up to date: its data size still 0.
        let mut b = idn_common::wav::header(idn_common::pcm::Pcm::I24, 1, 48_000, 0);
        b.extend_from_slice(&[1u8; 300 * 3 + 1]);
        std::fs::write(dir.join("03 Click.wav"), &b).unwrap();
        let mut session: Value =
            serde_json::from_slice(&std::fs::read(dir.join(SESSION)).unwrap()).unwrap();
        session["tracks"]
            .as_array_mut()
            .unwrap()
            .push(json!({"channel": 3, "name": "Click", "input": 3, "file": "03 Click.wav"}));
        std::fs::write(dir.join(SESSION), session.to_string()).unwrap();
        let keys = std::fs::read(dir.join("02 Keys.wav")).unwrap();
        mark_growing(&dir).unwrap();
        // A fresh mark: being made, nothing touched.
        let before = std::fs::read(dir.join("01 Vox.wav")).unwrap();
        assert!(!finish_abandoned(&dir).unwrap());
        assert_eq!(std::fs::read(dir.join("01 Vox.wav")).unwrap(), before);
        assert!(dir.join(LOCK).is_file());
        // Nothing changed for a while: put right.
        age(&dir, Duration::from_secs(120));
        assert!(finish_abandoned(&dir).unwrap());
        assert!(!dir.join(LOCK).exists());
        let vox = dir.join("01 Vox.wav");
        assert_eq!(wav_head(&vox).unwrap().data, (9600 + 4800) * 4);
        assert_eq!(
            said_sizes(&vox),
            (50 + (9600 + 4800) * 4, Some(9600 + 4800), (9600 + 4800) * 4)
        );
        assert_eq!(std::fs::metadata(&vox).unwrap().len(), 58 + 14_400 * 4 + 2);
        assert_eq!(
            said_sizes(&dir.join("02 Keys part 2.wav")),
            (50 + 3600 * 4, Some(3600), 3600 * 4)
        );
        assert_eq!(said_sizes(&dir.join("03 Click.wav")), (36 + 900, None, 900));
        // The header agreed already: not rewritten.
        assert_eq!(std::fs::read(dir.join("02 Keys.wav")).unwrap(), keys);
        assert_eq!(facts(&dir)["seconds"], 0.3);
        // Done: nothing more to do.
        assert!(!finish_abandoned(&dir).unwrap());

        // A finished track with its markers after its sound, a file that is no WAV:
        // left as they are, the mark removed all the same.
        let done = fake(&lib, "Finished", 4800);
        let mut b = std::fs::read(done.join("01 Vox.wav")).unwrap();
        b.extend_from_slice(b"cue ");
        b.extend_from_slice(&4u32.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        std::fs::write(done.join("01 Vox.wav"), &b).unwrap();
        std::fs::write(done.join("02 Keys.wav"), b"not a sound file at all").unwrap();
        mark_growing(&done).unwrap();
        age(&done, Duration::from_secs(120));
        let found = finish_abandoned_in(&lib);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("Finished"), "{found:?}");
        assert_eq!(std::fs::read(done.join("01 Vox.wav")).unwrap(), b);
        assert_eq!(
            std::fs::read(done.join("02 Keys.wav")).unwrap(),
            b"not a sound file at all"
        );
        assert!(!done.join(LOCK).exists());

        // A copy being fetched (its mark says its whole length): never touched.
        let fetched = fake(&lib, "Fetched", 4800);
        append_to(&fetched.join("01 Vox.wav"), 400);
        let before = std::fs::read(fetched.join("01 Vox.wav")).unwrap();
        mark_fetching(&fetched, 1.0).unwrap();
        age(&fetched, Duration::from_secs(120));
        assert!(!finish_abandoned(&fetched).unwrap());
        assert!(finish_abandoned_in(&lib).is_empty());
        assert_eq!(std::fs::read(fetched.join("01 Vox.wav")).unwrap(), before);
        // No mark: nothing done.
        clear_growing(&fetched).unwrap();
        assert!(!finish_abandoned(&fetched).unwrap());
        assert_eq!(std::fs::read(fetched.join("01 Vox.wav")).unwrap(), before);
    }

    /// `bytes` bytes of sound added at the end of the file at `path`.
    fn append_to(path: &Path, bytes: usize) {
        let mut b = std::fs::read(path).unwrap();
        b.resize(b.len() + bytes, 0);
        std::fs::write(path, b).unwrap();
    }

    #[test]
    fn a_recordings_place() {
        assert!(item_path("Recordings/Sunday"));
        for not in [
            "Recordings",
            "Recordings/",
            "Recordings/Sunday/01 Vox.wav",
            "Sunday/Recordings/x",
            "RecordingsX/y",
        ] {
            assert!(!item_path(not), "{not}");
        }
    }
}
