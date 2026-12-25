//! What goes back from a mirror to the library ([`Puts`]): the desk's files made or changed
//! there, each noted as sent only once the library said it has it.

use super::PUT_EVERY;
use idn_library::recording::{self, DeskFiles, desk_files};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

/// The desk's files stored with the recording on a mirror (its mix versions, edit lists
/// and their histories, made or moved here by its operator), sent back to the library's
/// copy when they change (§N.49): at most every [`PUT_EVERY`], and once more when the desk
/// stops.
pub struct Puts {
    /// Each file's bytes and time when it was last sent (or found here). Kept in
    /// [`SENT`] in the mirror's folder, so a later mirror of the recording knows them.
    sent: DeskFiles,
    /// The library's copy each of them was in step with then (its bytes and time there),
    /// where that is known: an edit list's file is sent as made from that copy, and
    /// refused when the library has another meanwhile.
    lib: BTreeMap<String, (u64, u64)>,
    /// The copies of each edit list's file this machine may have put in the library: the
    /// last one it took, and each one given to it since without an answer that it took it
    /// (it may have, the answer lost on the way). Their SHA-256, the newest last, at most
    /// [`OURS_MAX`]. Kept in [`OURS`] in the mirror's folder.
    ours: BTreeMap<String, Vec<String>>,
    last: Option<Instant>,
}

/// The file in a mirror's folder that keeps which of the desk's files there are as the
/// library has them (each one's bytes and time when it was last sent or taken).
pub const SENT: &str = ".versions-sent.json";

/// The file in a mirror's folder that keeps which copies of the edit lists' files this
/// machine gave the library, by their SHA-256 (the last one taken, and those not answered).
pub const OURS: &str = ".versions-ours.json";

/// How many copies of one file are known as this machine's at most (the oldest forgotten).
const OURS_MAX: usize = 16;

/// How often one file is given to the library at most in one [`Puts::send`]: again when
/// the copy the library has turns out to be this machine's own.
const PUT_TRIES: usize = 3;

/// The library's copy a file sent was made from: `None`: not said (sent whatever the
/// library has); `Some(None)`: the library had none; else that copy's bytes and time.
pub type From = Option<Option<(u64, u64)>>;

/// Sends one file to the library: its name, its bytes (`None`: the file was taken away
/// here, and is taken out of the library's copy) and the copy it was made from. The
/// library's copy from then, when it says so.
pub type PutFile<'a> =
    dyn FnMut(&str, Option<&[u8]>, From) -> Result<Option<(u64, u64)>, String> + 'a;

/// A file as the library has it now: its bytes and time there, and its contents (of one
/// longer than a recording takes, [`recording::PUT_MAX`], only its start).
pub type TheirCopy = ((u64, u64), Vec<u8>);

/// Asks the library for its copy of one file; `None`: it has none.
pub type LookFile<'a> = dyn FnMut(&str) -> Result<Option<TheirCopy>, String> + 'a;

/// What [`Puts::send`] did.
#[derive(Debug, Default, PartialEq)]
pub struct Sent {
    /// Files sent or taken out.
    pub files: usize,
    /// Edit lists changed here that the library has another copy of since: `(name,
    /// kept as)`, each kept here under the second name as a list of its own.
    pub aside: Vec<(String, String)>,
}

impl Puts {
    /// The desk's files in `dir` now count as sent: those taken from the library.
    pub fn new(dir: &Path) -> Puts {
        let p = Puts {
            sent: desk_files(dir),
            lib: BTreeMap::new(),
            ours: BTreeMap::new(),
            last: None,
        };
        p.keep(dir);
        p
    }

    /// As [`new`](Self::new) for a mirror begun again in a folder it was in before:
    /// what an earlier mirror kept is gone on from. `listed`: the desk's files the
    /// library has now, `taken`: those just taken from it. One that was in step with the
    /// library and that the library has no more was taken away there meanwhile, and is
    /// removed here ([`dropped`](Self::dropped)); one made, changed or taken away here
    /// since is sent at the next [`send`](Self::send).
    pub fn resume(dir: &Path, listed: &[String], taken: &[String]) -> Puts {
        let Some(mut p) = Puts::begun(dir) else {
            return Puts::new(dir);
        };
        let now = desk_files(dir);
        for f in taken {
            if let Some(st) = now.get(f) {
                p.sent.insert(f.clone(), *st);
            }
        }
        let unlisted: Vec<String> = p
            .sent
            .keys()
            .filter(|f| !listed.contains(f) && now.contains_key(*f))
            .cloned()
            .collect();
        p.dropped(dir, &unlisted);
        p.keep(dir);
        p
    }

    /// What an earlier mirror kept in `dir`, gone on from with no mirror there (the
    /// library away when the desk started, or no desk any more); `None`: no mirror got as
    /// far as a desk there.
    pub fn begun(dir: &Path) -> Option<Puts> {
        // (Each `[bytes, "time"]`, with `[bytes, time]` of the library's copy after
        // them when that is known.)
        let b = std::fs::read(dir.join(SENT)).ok()?;
        let kept: BTreeMap<String, Vec<Value>> = serde_json::from_slice(&b).ok()?;
        Some(Puts {
            sent: kept
                .iter()
                .filter_map(|(f, v)| {
                    let t = v.get(1)?.as_str()?.parse().ok()?;
                    Some((f.clone(), (v.first()?.as_u64()?, t)))
                })
                .collect(),
            lib: kept
                .iter()
                .filter_map(|(f, v)| Some((f.clone(), (v.get(2)?.as_u64()?, v.get(3)?.as_u64()?))))
                .collect(),
            ours: std::fs::read(dir.join(OURS))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default(),
            last: None,
        })
    }

    /// The desk's files in `dir` that are not in the library as they are here: made or
    /// changed here and not sent. None where no desk ever ran on the mirror; every one
    /// when what was sent can't be read.
    pub fn unsent(dir: &Path) -> Vec<String> {
        if !dir.join(SENT).exists() {
            return Vec::new();
        }
        let sent = Puts::begun(dir).map_or_else(BTreeMap::new, |p| p.sent);
        recording::desk_files_unsent(&desk_files(dir), &sent)
    }

    /// The desk's files an earlier mirror in `dir` had in step with the library that are
    /// here no more: taken away here (a list deleted, or kept on this machine only) and
    /// the library not told before that mirror ended. The next [`send`](Self::send)
    /// tells it; until then they are not the library's to give back
    /// ([`Mirror::had_here`](super::Mirror::had_here)). None when the recording's folder
    /// itself is gone.
    pub fn taken_away(dir: &Path) -> Vec<String> {
        if !dir.join(recording::SESSION).is_file() {
            return Vec::new();
        }
        let kept: BTreeMap<String, Vec<Value>> = std::fs::read(dir.join(SENT))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        recording::desk_files_gone(&desk_files(dir), kept.keys())
    }

    /// What was sent, written in the folder (when the folder is there).
    fn keep(&self, dir: &Path) {
        if !dir.is_dir() {
            return;
        }
        let v: BTreeMap<&String, Vec<Value>> = self
            .sent
            .iter()
            .map(|(f, (n, t))| {
                let mut v = vec![json!(n), json!(t.to_string())];
                if let Some((b, ms)) = self.lib.get(f) {
                    v.extend([json!(b), json!(ms)]);
                }
                (f, v)
            })
            .collect();
        if let Ok(b) = serde_json::to_vec(&v) {
            let _ = idn_common::fsutil::write_atomic(&dir.join(SENT), &b);
        }
        self.keep_ours(dir);
    }

    /// Which copies are this machine's, written in the folder (no file for none).
    fn keep_ours(&self, dir: &Path) {
        let path = dir.join(OURS);
        if self.ours.is_empty() {
            let _ = std::fs::remove_file(path);
        } else if let Ok(b) = serde_json::to_vec(&self.ours) {
            let _ = idn_common::fsutil::write_atomic(&path, &b);
        }
    }

    /// `file` no longer counts as sent, or as in step with a copy of the library's.
    fn forget(&mut self, file: &str) {
        self.sent.remove(file);
        self.lib.remove(file);
        self.ours.remove(file);
    }

    /// Whether [`PUT_EVERY`] passed since the last [`send`](Self::send).
    pub fn due(&self) -> bool {
        self.last.is_none_or(|t| t.elapsed() >= PUT_EVERY)
    }

    /// The next [`due`](Self::due) is now: a list was opened or let go here (one just
    /// made is in the library at once, for the machines that ask it).
    pub fn hurry(&mut self) {
        self.last = None;
    }

    /// Desk's files the library lists no more (taken away there): each one here as it was
    /// last sent or taken is removed here too, with its `.bak`, and nothing is sent for
    /// it. One changed here since is kept, and goes back to the library as this
    /// machine's at the next [`send`](Self::send).
    pub fn dropped(&mut self, dir: &Path, files: &[String]) {
        if files.is_empty() {
            return;
        }
        let now = desk_files(dir);
        for f in files {
            match (now.get(f), self.sent.get(f)) {
                (Some(here), Some(sent)) if here == sent => {
                    let _ = std::fs::remove_file(dir.join(f));
                    let _ = std::fs::remove_file(dir.join(format!("{f}.bak")));
                    self.forget(f);
                }
                (None, _) => self.forget(f),
                _ => {}
            }
        }
        self.keep(dir);
    }

    /// A desk's file just taken from the library into `dir` (`copy`: the library's copy
    /// it is): in step with it from now, and not sent back.
    pub fn fetched(&mut self, dir: &Path, file: &str, copy: Option<(u64, u64)>) {
        let Some(st) = desk_files(dir).remove(file) else {
            return;
        };
        self.sent.insert(file.to_owned(), st);
        match copy {
            Some(c) => self.lib.insert(file.to_owned(), c),
            None => self.lib.remove(file),
        };
        self.ours.remove(file);
        self.keep(dir);
    }

    /// The edit lists' files in `dir` that are not the library's to change now
    /// ([`Mirror::keep_only`](super::Mirror::keep_only)): those of the lists `open` on this
    /// machine, and those changed (or taken away) here and not yet sent.
    pub fn busy(&self, dir: &Path, open: &[String]) -> BTreeSet<String> {
        let now = desk_files(dir);
        let mut out: BTreeSet<String> = open.iter().flat_map(|n| edit_files(n)).collect();
        out.extend(
            recording::desk_files_unsent(&now, &self.sent)
                .into_iter()
                .chain(recording::desk_files_gone(&now, self.sent.keys()))
                .filter(|f| recording::edit_file(f)),
        );
        out
    }

    /// The desk's files in `dir` changed since they were last sent, each sent by `put` (its
    /// file's name and bytes, and for an edit list's the library's copy it was made
    /// from). Nothing is sent of the edit lists in `theirs` (open on another machine: its
    /// alone meanwhile). An edit list changed here that the library has another copy of
    /// since is not sent over that one: once it is closed here (not in `open`) it is
    /// kept under a new name, as a list of its own, and the library's is taken again
    /// under the old. A copy there that this machine sent itself, its answer lost, is no
    /// change (`look` asks for it): this machine's is sent as made from it. What went; the
    /// last error when any didn't (those are tried again next time).
    pub fn send(
        &mut self,
        dir: &Path,
        open: &[String],
        theirs: &BTreeSet<String>,
        put: &mut PutFile<'_>,
        look: &mut LookFile<'_>,
    ) -> Result<Sent, String> {
        self.last = Some(Instant::now());
        let (mut out, mut failed) = (Sent::default(), None);
        let mut apart: BTreeSet<String> = BTreeSet::new();
        let now = desk_files(dir);
        let waits = |f: &str| recording::edit_name(f).is_some_and(|n| theirs.contains(n));
        let since = |e: &str| e.contains(recording::CHANGED_SINCE);
        // One that was here and is gone (kept on this machine only from now, or
        // deleted): out of the library's copy too. Only while the recording's folder
        // itself is here (a mirror being removed takes nothing out of the library).
        if dir.join(recording::SESSION).is_file() {
            for file in recording::desk_files_gone(&now, self.sent.keys()) {
                if waits(&file) {
                    continue;
                }
                match put(&file, None, self.from(&file)) {
                    Ok(_) => {
                        self.forget(&file);
                        out.files += 1;
                    }
                    // (Changed there since: the library's stays, and is taken again.)
                    Err(e) if since(&e) => self.forget(&file),
                    Err(e) => failed = Some(e),
                }
            }
        }
        for file in recording::desk_files_unsent(&now, &self.sent) {
            let Some(stamp) = now.get(&file).copied().filter(|_| !waits(&file)) else {
                continue;
            };
            let r = std::fs::read(dir.join(&file))
                .map_err(|e| format!("{file}: {e}"))
                .map(|b| fitting(&file, b))
                .and_then(|b| recording::put_ok(&file, b.len() as u64).map(|()| b))
                .and_then(|b| self.put_file(dir, &file, &b, put, look));
            match r {
                Ok(copy) => {
                    match copy {
                        Some(c) => self.lib.insert(file.clone(), c),
                        None => self.lib.remove(&file),
                    };
                    // (The library has this one now, whatever became of those before.)
                    if let Some(o) = self.ours.get_mut(&file) {
                        o.drain(..o.len().saturating_sub(1));
                    }
                    self.sent.insert(file, stamp);
                    out.files += 1;
                }
                Err(e) if since(&e) => {
                    match recording::edit_name(&file) {
                        Some(n) if !open.iter().any(|o| o == n) => {
                            apart.insert(n.to_owned());
                        }
                        _ => {}
                    }
                    failed = Some(e);
                }
                Err(e) => failed = Some(e),
            }
        }
        for name in apart {
            if let Some(as_) = self.aside(dir, &name) {
                out.aside.push((name, as_));
            }
        }
        if out.files > 0 || !out.aside.is_empty() {
            self.keep(dir);
        }
        match failed {
            Some(e) if out.aside.is_empty() => Err(e),
            _ => Ok(out),
        }
    }

    /// `file` with `bytes` given to the library as made from the copy it was last in step
    /// with. Where the library has another one now, that one is asked for: one of this
    /// machine's own ([`ours`](Self::ours)) is what `bytes` were made from after all, and
    /// they are sent again as made from it. An error with [`recording::CHANGED_SINCE`]
    /// only for a copy that is not this machine's.
    fn put_file(
        &mut self,
        dir: &Path,
        file: &str,
        bytes: &[u8],
        put: &mut PutFile<'_>,
        look: &mut LookFile<'_>,
    ) -> Result<Option<(u64, u64)>, String> {
        let mut from = self.from(file);
        if from.is_some() {
            // (Noted before it goes: its answer may never come.)
            self.note_ours(dir, file, bytes);
        }
        let mut tries = 1;
        loop {
            let refused = match put(file, Some(bytes), from) {
                Err(e) if e.contains(recording::CHANGED_SINCE) => e,
                r => return r,
            };
            if tries == PUT_TRIES {
                return Err(refused);
            }
            tries += 1;
            // (Not known what it has: neither sent nor set aside, tried again next time.)
            match look(file)? {
                Some((copy, has)) if self.is_ours(file, &has) => from = Some(Some(copy)),
                _ => return Err(refused),
            }
        }
    }

    /// `bytes` noted as the newest copy of `file` this machine gives the library.
    fn note_ours(&mut self, dir: &Path, file: &str, bytes: &[u8]) {
        let sum = idn_open_protocol::hash::sha256_hex(bytes);
        let o = self.ours.entry(file.to_owned()).or_default();
        if o.last() == Some(&sum) {
            return;
        }
        o.retain(|s| *s != sum);
        o.push(sum);
        o.drain(..o.len().saturating_sub(OURS_MAX));
        self.keep_ours(dir);
    }

    /// Whether `bytes` are a copy of `file` this machine gave the library.
    fn is_ours(&self, file: &str, bytes: &[u8]) -> bool {
        self.ours
            .get(file)
            .is_some_and(|o| o.contains(&idn_open_protocol::hash::sha256_hex(bytes)))
    }

    /// The library's copy `file` here was made from, as it is said when it is sent: for
    /// an edit list's file the copy it was last in step with (one never in step: none
    /// there); not said for one whose copy isn't known, and for a mix version.
    pub(super) fn from(&self, file: &str) -> From {
        if !recording::edit_file(file) {
            return None;
        }
        match (self.sent.contains_key(file), self.lib.get(file)) {
            (_, Some(c)) => Some(Some(*c)),
            (false, None) => Some(None),
            (true, None) => None,
        }
    }

    /// Edit list `name` in `dir` kept under a new name ([`aside_name`]) with its
    /// history, as one made here and not yet sent; nothing of the old name counts as
    /// sent, so the library's list of that name is taken again. The new name; `None`:
    /// no name was free, or the list couldn't be renamed (tried again next time).
    fn aside(&mut self, dir: &Path, name: &str) -> Option<String> {
        let old = edit_files(name);
        let (new, to) = (1..100).map(|i| aside_name(name, i)).find_map(|n| {
            let to = edit_files(&n);
            to.iter().all(|f| !dir.join(f).exists()).then_some((n, to))
        })?;
        for (a, b) in old.iter().zip(&to) {
            match std::fs::rename(dir.join(a), dir.join(b)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return None,
                _ => {}
            }
            let _ = std::fs::remove_file(dir.join(format!("{a}.bak")));
            self.forget(a);
        }
        Some(new)
    }
}

/// The files of edit list `name`: the list and its history.
fn edit_files(name: &str) -> [String; 2] {
    [recording::EDIT_SUFFIX, recording::EDIT_UNDO_SUFFIX]
        .map(|s| format!("{}{name}{s}", recording::EDIT_PREFIX))
}

/// The `i`th name (from 1) for a copy of edit list `name` set aside: `NAME-kept`,
/// `NAME-kept2`, … (the name cut short where that is over a list's longest name).
pub(super) fn aside_name(name: &str, i: u32) -> String {
    let tail = if i < 2 {
        "-kept".to_owned()
    } else {
        format!("-kept{i}")
    };
    let room = recording::EDIT_NAME_MAX.saturating_sub(tail.len());
    let head: String = name.chars().take(room).collect();
    format!("{head}{tail}")
}

/// A desk's file as it is sent: an edit list's history over what a recording takes
/// ([`recording::PUT_MAX`]) as its newest steps that fit (the whole of it stays here);
/// every other file as it is.
pub(super) fn fitting(file: &str, bytes: Vec<u8>) -> Vec<u8> {
    if bytes.len() as u64 <= recording::PUT_MAX || !file.ends_with(recording::EDIT_UNDO_SUFFIX) {
        return bytes;
    }
    let text = String::from_utf8_lossy(&bytes);
    recording::edit_history_newest(&text, recording::PUT_MAX as usize).into_bytes()
}
