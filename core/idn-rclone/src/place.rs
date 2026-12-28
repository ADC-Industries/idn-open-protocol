//! A place files go ([`Place`]): a folder ([`FolderPlace`]), a bucket of an S3-compatible
//! store or a prefix in one ([`S3Place`]), or a remote reached through a running rclone
//! ([`RclonePlace`]). The copy to the cloud, its restore and its check, and the media
//! library's archive all reach their files through it, so there is one writer of a folder
//! ([`write_whole`]), one walk of one ([`crate::walk`]) and one set of rules for paths
//! ([`crate::path`]).
//!
//! Every path is from the place's top, names joined by `/` ([`crate::path::is_path`]).
//! A call that fails says what kind of trouble it was ([`trouble`]).

mod folder;
mod rclone;
mod s3;

pub use folder::{FolderPlace, PARTIAL};
pub use rclone::{Calls, RclonePlace, clear_parts, wait_unless_stopped};
pub use s3::S3Place;

use crate::Remote;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// A file in a place or a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its path from the folder listed, parts separated by `/`.
    pub path: String,
    pub size: u64,
    /// When it was last changed, or put there in a place that keeps no file's own time
    /// ([`Place::keeps_times`]), Unix seconds; 0 when the place didn't say.
    pub modified: u64,
}

/// What a file is put with ([`Place::put`]): each kept by the places that keep it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PutAs<'a> {
    /// Its time (Unix seconds), kept by a folder; `None`: when it is put.
    pub modified: Option<u64>,
    /// Its type, kept by an S3 store; "": the store's own default.
    pub content_type: &'a str,
    /// Its SHA-256 noted with it in an S3 store, for [`Place::kept_sha256`] (a large file is
    /// read once more for it).
    pub sum: bool,
    /// The place is asked to check what comes by a hash and to keep that, where it can (an S3
    /// store), for [`Place::check_kept`]; and one stopped, or cut off, half way keeps what has
    /// come, where it can: the same file put at the same path again goes on after it. Whoever
    /// won't put it again says so ([`Place::forget_put`]).
    pub check: bool,
}

/// What was put at a path, for [`Place::check_kept`].
#[derive(Debug, Clone, Copy)]
pub struct Sent<'a> {
    /// The file it was put from, as it was then.
    pub from: &'a Path,
    pub size: u64,
    /// Its SHA-256 (hex).
    pub sha256: &'a str,
}

/// What a place holds where a file was put ([`Place::check_kept`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The same bytes, by the hash named (`sha256`, `md5`, `sha1`).
    Same(String),
    /// A file of the same size; the place gives nothing to tell its bytes by.
    SameSize,
    /// Another size, or other bytes.
    Differs,
    /// No file.
    NotThere,
}

/// The SHA-256 (or another hash) of files, in hex, by their paths.
pub type Sums = BTreeMap<String, String>;

/// The room in a place ([`Place::space`]), bytes; each `None` where the place doesn't say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Space {
    pub used: Option<u64>,
    pub free: Option<u64>,
    pub total: Option<u64>,
}

/// How long [`Place::reach`] takes at the most to say that a store, or a remote behind rclone,
/// isn't there: one time for the connection, the answer and every look at it together. (A
/// folder is the system's to wait for.)
pub const REACH_MOST: Duration = Duration::from_secs(60);

/// [`REACH_MOST`], or the seconds `IDN_CLOUD_REACH_S` gives.
pub(crate) fn reach_set() -> Duration {
    reach_of(idn_common::switches::value("IDN_CLOUD_REACH_S").as_deref())
}

/// The time the setting `v` gives: 5 to 600 s ([`REACH_MOST`] when it is none, or no number).
fn reach_of(v: Option<&str>) -> Duration {
    v.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(REACH_MOST, |s| Duration::from_secs(s.clamp(5, 600)))
}

/// A place files are kept in. Each call blocks.
pub trait Place: Send + Sync {
    /// Whether it can be reached and used now, `folder` ("" the top) looked at: a refused
    /// sign-in or a share that isn't mounted is the error ([`trouble`]). Asked before
    /// writing: a folder set to be made is made here. Over the network it is over within
    /// [`REACH_MOST`], or what `IDN_CLOUD_REACH_S` says, all it asks together.
    fn reach(&self, folder: &str) -> io::Result<()>;

    /// Every file under `dir`, at any depth, given to `each`, however many pages the place
    /// lists them in; none when `dir` isn't there. An error from `each` ends the listing
    /// and is returned. A file whose name no path can hold is passed over, and the log says
    /// so.
    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()>;

    /// The names of the folders directly in `dir`, sorted; none when `dir` isn't there.
    fn folders(&self, dir: &str) -> io::Result<Vec<String>>;

    /// The size of the file at `path`; `None` when there is none.
    fn size(&self, path: &str) -> io::Result<Option<u64>>;

    /// The file `from` of this machine put at `path`, whole or not at all, in the place of
    /// one already there. `moved` is told the bytes sent so far and the file's size, often;
    /// `false` from it stops the copy (an error of kind `Interrupted`).
    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()>;

    /// The file at `from` moved to `to` inside the place (one already at `to` is replaced).
    fn rename(&self, from: &str, to: &str) -> io::Result<()>;

    /// [`Place::rename`], given up when `stop` says so, where the place can (a store
    /// copies a large file part by part, for minutes): the file stays at `from`, and the
    /// error is [`stopped`]'s.
    fn rename_unless(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let _ = stop;
        self.rename(from, to)
    }

    /// The file `from` put at `path`, where another is, which is kept at `keep` (made or
    /// replaced). A call that is stopped or fails at any point leaves the old file or the
    /// new one at `path`: the new one is whole in the place before the old one is moved.
    /// Only a place that is gone between those two moves is left with none there: the new one
    /// then lies whole beside it ([`replaced_by`]). `moved` as
    /// [`Place::put`]'s.
    fn replace(
        &self,
        path: &str,
        keep: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        replace_by_moves(self, path, keep, from, with, moved)
    }

    /// The folder `from` moved to `to` inside the place, with all that is under it: in one
    /// step where the place has such a move and nothing is at `to`, else file by file
    /// ([`folder_by_files`]). A call that is stopped (`stop`, asked before it begins and
    /// between files) or fails leaves each file whole in one of the two.
    fn rename_folder(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        folder_by_files(self, from, to, stop)
    }

    /// Whether a folder can be moved there without its files being sent again.
    fn renames_folders(&self) -> bool {
        false
    }

    /// The folders under `dir` that hold no file removed, where moves and removals leave
    /// them behind; given up when `stop` says so.
    fn tidy(&self, dir: &str, stop: &mut dyn FnMut() -> bool) -> io::Result<()> {
        let _ = (dir, stop);
        Ok(())
    }

    /// How many files are best put or moved at once.
    fn at_once(&self) -> usize {
        1
    }

    /// Whether it takes two names that differ only in their letters' case for one file.
    fn ignores_case(&self) -> bool {
        false
    }

    /// The file at `path` removed; one already gone is no error.
    fn remove(&self, path: &str) -> io::Result<()>;

    /// Everything under `dir` removed, and `dir`; never the place's top.
    fn remove_all(&self, dir: &str) -> io::Result<()>;

    /// [`Place::remove_all`], given up when `stop` says so, where the place can (a store
    /// removes a folder object by object, for as long as there are any): what isn't removed
    /// yet stays, whole, and the error is [`stopped`]'s.
    fn remove_all_unless(&self, dir: &str, stop: &dyn Fn() -> bool) -> io::Result<()> {
        let _ = stop;
        self.remove_all(dir)
    }

    /// What programs that ended in the middle of a write left under `dir`, a file half
    /// written or an upload not ended, removed when nothing came to it since `before` (Unix
    /// seconds): how many. A younger one may still be on its way. One that was to take the
    /// place of a file ([`replaced_by`]) that isn't there stays: it may be the only copy.
    /// `stop`, asked between them, ends it (the error is [`stopped`]'s). A place that leaves
    /// nothing behind has none.
    fn clear_unfinished(
        &self,
        dir: &str,
        before: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<usize> {
        let _ = (dir, before, stop);
        Ok(0)
    }

    /// The file at `path` read whole into `sink`: its length, `None` when it isn't there.
    /// An error from `sink` ends the read and is returned.
    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>>;

    /// From the next call on, this place is waited for `most` where it says nothing. (Only
    /// where IDN's own code waits for an answer over the network, an S3 store: a folder is the
    /// system's to wait for, and rclone keeps times of its own.)
    fn set_patience(&self, most: Duration) {
        let _ = most;
    }

    /// Whether a file keeps the time it is put with ([`Entry::modified`] is then the
    /// file's own); else it is when the file was put there.
    fn keeps_times(&self) -> bool;

    /// An error when what the place can do ([`Place::ignores_case`], [`Place::keeps_times`])
    /// isn't known because it can't be reached now: what depends on it is then not begun.
    fn known(&self) -> io::Result<()> {
        Ok(())
    }

    /// The room the place has (a folder: its disk's); `None` where it can't tell (an S3
    /// store has no such question, and some remotes don't answer it).
    fn space(&self) -> io::Result<Option<Space>> {
        Ok(None)
    }

    /// Up to `len` bytes (at most [`idn_s3::GET_MAX`]) of the file at `path` from `start`,
    /// and its whole size; `None` when it isn't there. A `start` at or past the end gives
    /// no bytes. (Unless a place has a better way: the file read whole.)
    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        let end = start.saturating_add(len.min(idn_s3::GET_MAX as u64));
        let (mut at, mut out) = (0u64, Vec::new());
        let size = self.read(path, &mut |b| {
            let within = |n: u64| n.saturating_sub(at).min(b.len() as u64) as usize;
            out.extend_from_slice(&b[within(start)..within(end)]);
            at += b.len() as u64;
            Ok(())
        })?;
        Ok(size.map(|n| (out, n)))
    }

    /// The file at `path` written into the file `to` of this machine (made anew; its folder
    /// is there): its length, `None` when it isn't there. `got` is told the bytes that came
    /// since it was last told; an error from it ends the read and is returned. What an
    /// error leaves at `to` is the caller's to remove. (Something there already, a link too, is
    /// an error or replaced, never written through.)
    fn read_into(
        &self,
        path: &str,
        to: &Path,
        got: &mut dyn FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let mut out = File::create_new(to)?;
        self.read(path, &mut |b| {
            out.write_all(b)?;
            got(b.len())
        })
    }

    /// The file at `path` brought into the file `to` of this machine, moved there when
    /// whole from `NAME.part` beside it; `false`: it isn't in the place. `moved` is told the
    /// bytes here so far and the file's size; `false` from it stops the fetch (an error of
    /// kind `Interrupted`). A place that can goes on from a `.part` an earlier try left.
    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let Some(size) = self.size(path)? else {
            return Ok(false);
        };
        let mut there = true;
        let done = write_whole(to, &beside(to, ".part")?, None, true, None, &mut |part| {
            let mut done = 0u64;
            let n = self.read_into(path, part, &mut |n| {
                done += n as u64;
                if moved(done, size.max(done)) {
                    Ok(())
                } else {
                    Err(stopped())
                }
            })?;
            there = n.is_some();
            if n == Some(0) {
                moved(0, 0);
            }
            n.map(drop).ok_or_else(|| {
                told(
                    Trouble::NotThere,
                    format!("{path}: gone while it was fetched"),
                )
            })
        });
        match done {
            Err(_) if !there => Ok(false),
            other => other.map(|()| true),
        }
    }

    /// The SHA-256 (hex) noted with the file at `path` when it was put ([`PutAs::sum`]),
    /// asked of the place without reading the file; `None`: none was, or there is no such
    /// file.
    fn kept_sha256(&self, path: &str) -> io::Result<Option<String>> {
        let _ = path;
        Ok(None)
    }

    /// Whether the place notes a file's SHA-256 with it when asked to ([`PutAs::sum`]), for
    /// [`Place::kept_sha256`] to give.
    fn notes_sums(&self) -> bool {
        false
    }

    /// Whether the file at `path` is what was put there (`sent`), by its size and then by its
    /// bytes: by a hash the place gives, or the file read back where that is all there is.
    /// `read` is told the bytes read back so far; `false` from it stops the check (an error
    /// of kind `Interrupted`). A place with neither says [`Found::SameSize`].
    fn check_kept(
        &self,
        path: &str,
        sent: &Sent<'_>,
        read: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<Found> {
        let _ = read;
        Ok(match self.size(path)? {
            None => Found::NotThere,
            Some(n) if n == sent.size => Found::SameSize,
            Some(_) => Found::Differs,
        })
    }

    /// What a [`Place::put`] with [`PutAs::check`] that was stopped or cut off left at `path` to
    /// go on from let go of. (Nothing where a place keeps nothing.)
    fn forget_put(&self, path: &str) {
        let _ = path;
    }

    /// The hashes the place itself keeps for the files under `dir`, where it has them
    /// without reading the files: their kind (`md5`) and each file's. `None`: it keeps
    /// none.
    fn kept_sums(&self, dir: &str) -> io::Result<Option<(String, Sums)>> {
        let _ = dir;
        Ok(None)
    }

    /// Every file under `dir` read back whole by the place's own program, which gives the
    /// hash of kind `kind` of each it could read. `None`: the place has no such call, and
    /// each file is read with [`Place::read`].
    fn read_sums(&self, dir: &str, kind: &str) -> io::Result<Option<Sums>> {
        let _ = (dir, kind);
        Ok(None)
    }
}

/// The file at `path` of `place` read back and compared with what was `sent`, by its size and
/// its SHA-256 ([`Place::check_kept`] of a place that gives no hash and is read easily).
fn check_back(
    place: &dyn Place,
    path: &str,
    sent: &Sent<'_>,
    read: &mut dyn FnMut(u64) -> bool,
) -> io::Result<Found> {
    use sha2::Digest as _;
    match place.size(path)? {
        None => return Ok(Found::NotThere),
        Some(n) if n != sent.size => return Ok(Found::Differs),
        Some(_) => {}
    }
    let mut hash = sha2::Sha256::new();
    let mut done = 0u64;
    let there = place.read(path, &mut |b| {
        hash.update(b);
        done += b.len() as u64;
        if read(done) { Ok(()) } else { Err(stopped()) }
    })?;
    Ok(if there.is_none() {
        Found::NotThere
    } else if idn_common::hex::hex(&hash.finalize()).eq_ignore_ascii_case(sent.sha256) {
        Found::Same(SHA256.to_owned())
    } else {
        Found::Differs
    })
}

/// The hash compared where a file is read back.
const SHA256: &str = "sha256";

/// The hash `kind` (`md5`, `sha1`) of the file `at` of this machine, in hex; `None`: not one
/// that is worked out here. `go_on` is asked as it is read; `false` from it stops it. (A file
/// that can't be read is an error of kind `InvalidData`: nothing of a place's.)
fn hash_here(kind: &str, at: &Path, go_on: &mut dyn FnMut() -> bool) -> io::Result<Option<String>> {
    match kind {
        "md5" => hash_with::<md5::Md5>(at, go_on).map(Some),
        "sha1" => hash_with::<sha1::Sha1>(at, go_on).map(Some),
        _ => Ok(None),
    }
}

fn hash_with<H: sha2::Digest>(at: &Path, go_on: &mut dyn FnMut() -> bool) -> io::Result<String> {
    use std::io::Read as _;
    let here = |e: io::Error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the file that was sent: {e}"),
        )
    };
    let mut file = File::open(at).map_err(here)?;
    let mut hash = H::new();
    let mut buf = vec![0u8; 256 << 10];
    loop {
        if !go_on() {
            return Err(stopped());
        }
        match file.read(&mut buf).map_err(here)? {
            0 => return Ok(idn_common::hex::hex(hash.finalize().as_slice())),
            n => hash.update(&buf[..n]),
        }
    }
}

/// The place `remote` is, when it is one of the kinds IDN reaches by its own code (a folder,
/// an S3 store); `None` for those that go through rclone ([`RclonePlace`]). Only its
/// settings are checked.
pub fn open(remote: &Remote) -> io::Result<Option<Box<dyn Place>>> {
    match remote {
        Remote::Folder { .. } => Ok(Some(Box::new(FolderPlace::new(remote)?))),
        Remote::S3 { .. } => Ok(Some(Box::new(S3Place::new(remote)?))),
        _ => Ok(None),
    }
}

// ---------------------------------------------------------------------------------------
// What went wrong.

/// What kind of trouble a place's error is ([`trouble`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// The share the folder is on isn't mounted now.
    NotMounted,
    /// The place didn't answer, or is failing itself (busy, no connection).
    NotReached,
    /// The sign-in or the access was refused ([`sign_in_refused`]: which).
    Refused,
    /// The place, or what was asked for in it, isn't there.
    NotThere,
    /// Not a path the place can hold a file at.
    BadPath,
    /// The caller stopped it.
    Stopped,
    /// Anything else (a disk that is full or failing).
    Other,
}

/// An error that says which [`Trouble`] it is.
#[derive(Debug)]
struct Told {
    trouble: Trouble,
    text: String,
}

impl std::fmt::Display for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for Told {}

/// An error of the kind of trouble `trouble`, saying `text`.
pub fn told(trouble: Trouble, text: impl Into<String>) -> io::Error {
    let kind = match trouble {
        Trouble::NotMounted | Trouble::NotReached => io::ErrorKind::NotConnected,
        Trouble::Refused => io::ErrorKind::PermissionDenied,
        Trouble::NotThere => io::ErrorKind::NotFound,
        Trouble::BadPath => io::ErrorKind::InvalidInput,
        Trouble::Stopped => io::ErrorKind::Interrupted,
        Trouble::Other => io::ErrorKind::Other,
    };
    let text = text.into();
    io::Error::new(kind, Told { trouble, text })
}

/// What kind of trouble the error `e` of a place's call is.
pub fn trouble(e: &io::Error) -> Trouble {
    if let Some(t) = e.get_ref().and_then(|i| i.downcast_ref::<Told>()) {
        return t.trouble;
    }
    if let Some(r) = idn_s3::refusal(e) {
        return match r.status {
            404 => Trouble::NotThere,
            // (Too slow, or too many requests: it asks to be tried again. S3 says the first
            // with a 400 and its code.)
            408 | 429 | 500.. => Trouble::NotReached,
            _ if r.code.as_deref() == Some("RequestTimeout") => Trouble::NotReached,
            _ => Trouble::Refused,
        };
    }
    match e.kind() {
        io::ErrorKind::NotConnected
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::TimedOut
        | io::ErrorKind::WouldBlock
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof => Trouble::NotReached,
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Trouble::NotThere,
        io::ErrorKind::InvalidInput => Trouble::BadPath,
        io::ErrorKind::Interrupted => Trouble::Stopped,
        // (An access refused is told where it is met: one with nothing said is a
        // connection this machine doesn't allow, or a file here.)
        _ => Trouble::Other,
    }
}

/// Whether `e` is the place refusing the sign-in itself (a key replaced or withdrawn, a clock
/// that is wrong, a Google sign-in that expired), not what was asked for: the same call works once that is put right,
/// so what is owed there isn't to be given up. [`trouble`] says [`Trouble::Refused`] of it
/// all the same. A store whose code for a key it doesn't know is the one it gives for a
/// removal it won't allow is asked a second time by the place ([`idn_s3::Refusal::key_refused`]).
/// An S3 store gives no code with its answer about one file ([`Place::size`]):
/// there only a 401 tells.
pub fn sign_in_refused(e: &io::Error) -> bool {
    const CODES: [&str; 5] = [
        "ExpiredToken",
        "InvalidAccessKeyId",
        "InvalidToken",
        "RequestTimeTooSkewed",
        "SignatureDoesNotMatch",
    ];
    if let Some(t) = e.get_ref().and_then(|i| i.downcast_ref::<Told>()) {
        // (A remote's refusal is told in rclone's words.)
        return t.trouble == Trouble::Refused && crate::rc::sign_in_refused(&t.text);
    }
    idn_s3::refusal(e).is_some_and(|r| {
        r.status == 401 || r.key_refused || r.code.as_deref().is_some_and(|c| CODES.contains(&c))
    })
}

/// `e`, or where a store refused a call without saying why, its refusal of the sign-in when
/// that is why: `ask` asks the store something the sign-in alone decides. A store's answer
/// about one file has no body to say it in; and one may answer a key it doesn't know, or one
/// whose secret is wrong, with the code it gives for a call the key isn't allowed. (What was
/// refused that way was given up, and stayed undone after the key was put right.)
pub fn refused_why(e: io::Error, ask: impl FnOnce() -> io::Result<()>) -> io::Error {
    let Some(refused) = idn_s3::refusal(&e).filter(|r| {
        r.status == 403 && !r.key_refused && r.code.as_deref().is_none_or(|c| c == "AccessDenied")
    }) else {
        return e;
    };
    let why = match ask() {
        // (Answered: the call is what the store won't allow.)
        Ok(()) => return e,
        Err(why) => why,
    };
    let as_well = idn_s3::refusal(&why).is_some_and(|r| matches!(r.status, 401 | 403));
    if as_well && !sign_in_refused(&why) {
        // (Refused there too, in the same words: the key is what the store refuses.)
        let mut r = refused.clone();
        r.key_refused = true;
        return io::Error::new(io::ErrorKind::PermissionDenied, r);
    }
    // (It says why; or it isn't reached now: that is said, and waited out.)
    why
}

/// The error `e` saying `text` instead, still of its kind and [`Trouble`]. A store's own
/// refusal ([`idn_s3::Refusal`]) is given back as it is: it says only a status and a code.
pub fn reworded(e: io::Error, text: String) -> io::Error {
    if idn_s3::refusal(&e).is_some() {
        return e;
    }
    match e.get_ref().and_then(|i| i.downcast_ref::<Told>()) {
        Some(t) => io::Error::new(
            e.kind(),
            Told {
                trouble: t.trouble,
                text,
            },
        ),
        None => io::Error::new(e.kind(), text),
    }
}

/// The error a call ends with when its caller stopped it.
pub fn stopped() -> io::Error {
    told(Trouble::Stopped, "stopped")
}

/// The refusal to remove a place's top.
fn top_kept() -> io::Error {
    told(Trouble::BadPath, "the destination's top is never removed")
}

/// What a listing passed over because no path can hold its name: said once in the log at
/// its end.
#[derive(Default)]
struct PassedOver {
    first: String,
    count: usize,
}

impl PassedOver {
    fn note(&mut self, path: &str) {
        if self.count == 0 {
            self.first = path.replace(char::is_control, "\u{fffd}");
        }
        self.count += 1;
    }

    fn say(self, dir: &str) {
        if self.count > 0 {
            idn_open_protocol::log::log(&format!(
                "copies: {dir}: {} with a name no path can hold passed over ({} the first)",
                self.count, self.first
            ));
        }
    }
}

// ---------------------------------------------------------------------------------------
// Writing a file.

/// The longest a temporary name keeps of the file's own (bytes): a system takes 255 for a
/// whole name.
const TEMP_NAME_MOST: usize = 230;

/// A name beside `file` for what is on its way to it ([`temp_name`]).
fn temp_for(file: &Path, ending: &str) -> PathBuf {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    file.with_file_name(temp_name(&name, ending))
}

/// [`temp_for`] for a path in a place.
fn temp_path(path: &str, ending: &str) -> String {
    let (dir, name) = crate::path::split(path);
    crate::path::join(dir, &temp_name(name, ending))
}

/// The name of what is on its way to the file `name`: `NAME.RANDOM` and `ending`, a long
/// name cut short.
fn temp_name(name: &str, ending: &str) -> String {
    let mut most = TEMP_NAME_MOST.min(name.len());
    while !name.is_char_boundary(most) {
        most -= 1;
    }
    format!(
        "{}.{}{ending}",
        &name[..most],
        idn_open_protocol::random::token_hex(4)
    )
}

/// What the name of a file on its way to the place of another ends in ([`Place::replace`]);
/// it ends in [`PARTIAL`] too.
const REPLACING: &str = ".new.partial";

/// The path of the file that the one at `path` was to take the place of
/// ([`Place::replace`]); `None` when its name isn't one given for that. (A long name was cut
/// short: the path is then no file's.)
pub fn replaced_by(path: &str) -> Option<&str> {
    temp_of(path, REPLACING)
}

/// Whether `path` is one a place gives what is on its way to a file ([`PARTIAL`], with a
/// random part before it): no file of a copy. Someone's own file whose name only ends so
/// (`notes.partial`) is one like any other.
pub fn on_its_way(path: &str) -> bool {
    is_temp(path, PARTIAL) || replaced_by(path).is_some()
}

/// [`Place::replace`] by moves inside the place: the new file put under a name of its own
/// beside `path`, then the old one moved to `keep` and the new one to `path`.
fn replace_by_moves<P: Place + ?Sized>(
    place: &P,
    path: &str,
    keep: &str,
    from: &Path,
    with: PutAs<'_>,
    moved: &mut dyn FnMut(u64, u64) -> bool,
) -> io::Result<()> {
    let new = temp_path(path, REPLACING);
    place.put(&new, from, with, moved)?;
    swap(place, &new, path, keep)
}

/// The file at `path` moved to `keep` and the one at `new` to `path`, asking nobody whether
/// to go on in between. When either move fails the old file is moved back.
fn swap<P: Place + ?Sized>(place: &P, new: &str, path: &str, keep: &str) -> io::Result<()> {
    let done = place
        .rename(path, keep)
        .and_then(|()| place.rename(new, path));
    if done.is_err() {
        // (Asked for after a first move that failed too: its answer may have been lost,
        // not the move. Not there: it wasn't moved.)
        let back = place.rename(keep, path);
        if back.is_ok() || back.is_err_and(|e| trouble(&e) == Trouble::NotThere) {
            let _ = place.remove(new);
        }
    }
    done
}

/// The file at `from` given the name `to`, which differs from its own only in its letters'
/// case, in a place that takes the two for one ([`Place::ignores_case`]): by way of a third
/// name, as such a place may take a move between the two for none at all, or for one onto
/// itself. The file is whole under one of the three names throughout. When the second move
/// fails it is moved back; where the place is gone by then, the third name says whose it is
/// ([`replaced_by`]). `stop` is asked before the first move only.
pub fn rename_case(
    place: &dyn Place,
    from: &str,
    to: &str,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<()> {
    let between = temp_path(to, REPLACING);
    place.rename_unless(from, &between, stop)?;
    place.rename(&between, to).inspect_err(|_| {
        let _ = place.rename(&between, from);
    })
}

/// [`Place::rename_folder`] one file after the other. A file `to` has already is not
/// replaced: the one of that name stays under `from`. Folders left empty are removed.
pub fn folder_by_files<P: Place + ?Sized>(
    place: &P,
    from: &str,
    to: &str,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<()> {
    let ignores_case = place.ignores_case();
    let plain = |path: &str| {
        if ignores_case {
            path.to_lowercase()
        } else {
            path.to_owned()
        }
    };
    let mut files = Vec::new();
    place.files(from, &mut |e| {
        files.push(e.path);
        Ok(())
    })?;
    if files.is_empty() {
        return Ok(());
    }
    let mut taken = BTreeSet::new();
    place.files(to, &mut |e| {
        taken.insert(plain(&e.path));
        Ok(())
    })?;
    for path in files.iter().filter(|p| !taken.contains(&plain(p))) {
        if stop() {
            return Err(stopped());
        }
        let (old, new) = (crate::path::join(from, path), crate::path::join(to, path));
        place.rename_unless(&old, &new, stop)?;
    }
    // (One that can't be removed is no harm.)
    let _ = place.tidy(crate::path::split(from).0, stop);
    Ok(())
}

/// The folder at `from` given the name `to`, in the same folder, which differs from its own
/// only in its letters' case ([`rename_case`], for a folder): whether it has that name now.
/// Each file is whole under one of three names throughout. When the second move fails the
/// folder is moved back and keeps its old name; an error may leave it, or some of its files,
/// under the third, which says whose it is ([`folder_on_its_way`]). `stop` is asked during
/// the first move only.
pub fn rename_folder_case(
    place: &dyn Place,
    from: &str,
    to: &str,
    stop: &mut dyn FnMut() -> bool,
) -> io::Result<bool> {
    let (dir, name) = crate::path::split(to);
    // (The third name would be cut short, and not say whose it is.)
    if name.len() > TEMP_NAME_MOST {
        return Ok(false);
    }
    let between = temp_path(to, REPLACING);
    let done = place
        .rename_folder(from, &between, stop)
        .and_then(|()| place.rename_folder(&between, to, &mut || false));
    if let Err(e) = done {
        if trouble(&e) == Trouble::Stopped {
            return Err(e);
        }
        idn_open_protocol::log::log(&format!("copies: {from}: not named {name}: {e}"));
        place.rename_folder(&between, from, &mut || false)?;
    }
    // (Seen, not taken for granted: an answer may have been lost, or a folder left empty
    // under the old name have taken the files back.)
    Ok(place.folders(dir)?.iter().any(|n| n == name))
}

/// The topmost folder of `path` that is on its way to another name
/// ([`rename_folder_case`]); [`replaced_by`] says which.
pub fn folder_on_its_way(path: &str) -> Option<&str> {
    path.match_indices('/')
        .map(|(n, _)| &path[..n])
        .find(|dir| replaced_by(dir).is_some())
}

/// Whether `path` is one [`temp_for`] gives with `ending`: a file by any other name is
/// someone's own.
fn is_temp(path: &str, ending: &str) -> bool {
    temp_of(path, ending).is_some()
}

/// The path of the file that `path`, one [`temp_for`] gives with `ending`, is for; `None`
/// when it isn't one.
fn temp_of<'a>(path: &'a str, ending: &str) -> Option<&'a str> {
    let (file, random) = path.strip_suffix(ending)?.rsplit_once('.')?;
    let ours = random.len() == 8 && random.bytes().all(|b| b.is_ascii_hexdigit());
    (ours && !file.is_empty() && !file.ends_with('/')).then_some(file)
}

/// The file beside `file` named as it is with `ending` after it.
pub fn beside(file: &Path, ending: &str) -> io::Result<PathBuf> {
    let mut name = file
        .file_name()
        .ok_or_else(|| idn_common::err::invalid_input("the file to write has no name"))?
        .to_os_string();
    name.push(ending);
    Ok(file.with_file_name(name))
}

/// An error ([`Trouble::BadPath`]) when a link leads out of the folder `top` on the way to
/// `at` in it.
pub fn no_link_out(top: &Path, at: &Path) -> io::Result<()> {
    if idn_common::fsutil::stays_inside(top, at) {
        return Ok(());
    }
    Err(told(
        Trouble::BadPath,
        format!(
            "{}: a link leads out of {}: not followed",
            at.display(),
            top.display()
        ),
    ))
}

/// The file `file` of this machine written whole or not at all: `fill` makes the file `temp`
/// (in the same folder, made when missing), which is flushed to the disk, given the time
/// `modified` and moved to `file`. A reader never sees part of it. `over`: in the place of
/// one already there; else one there by then is kept, and the error is of kind
/// `AlreadyExists`. An error leaves nothing at `temp`.
///
/// `inside`: a folder `file` must be in as it really is too: a link on the way to it that
/// leads out is refused ([`Trouble::BadPath`]), with nothing made behind it. (Whoever may
/// write in the folder had files put where only this program may, by a link in it.) What is
/// at `temp` already, left by a program that ended or put there as a link, is removed first.
pub fn write_whole(
    file: &Path,
    temp: &Path,
    modified: Option<u64>,
    over: bool,
    inside: Option<&Path>,
    fill: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let folder = file
        .parent()
        .ok_or_else(|| idn_common::err::invalid_input("the file to write has no folder"))?;
    let mut tries = 0;
    let filled = loop {
        // (Before, so that no folder is made behind a link; and after, as one may have been put
        // there meanwhile.)
        let no_link = || inside.map_or(Ok(()), |top| no_link_out(top, folder));
        no_link()?;
        std::fs::create_dir_all(folder)?;
        no_link()?;
        match std::fs::remove_file(temp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        match fill(temp) {
            // (A removal may take away an emptied folder between the folder made and the
            // file made in it: made again.)
            Err(e) if e.kind() == io::ErrorKind::NotFound && tries < 3 && !folder.is_dir() => {
                tries += 1;
            }
            other => break other,
        }
    };
    let written = filled.and_then(|()| {
        let out = File::options().write(true).open(temp)?;
        out.sync_all()?;
        if !over && let Ok(there) = file.symlink_metadata() {
            // (A link, a Windows junction too, isn't seen as a file here before: it is in the
            // way of every run.)
            let why = if there.is_symlink() {
                "a link is at its place, and nothing is written through a link; remove the link \
                 and run the restore again"
            } else {
                "a file was made at its place meanwhile; run the restore again"
            };
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, why));
        }
        // (Last: the flush of a large file may take minutes, and one with an old time would
        // look left behind meanwhile.)
        if let Some(m) = modified {
            out.set_modified(UNIX_EPOCH + Duration::from_secs(m))?;
        }
        drop(out);
        std::fs::rename(temp, file)
    });
    match written {
        Ok(()) => {
            // (Not every share can sync a folder.)
            let _ = idn_common::fsutil::sync_dir(folder);
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(temp);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_says_what_kind_of_trouble_it_is() {
        for t in [
            Trouble::NotMounted,
            Trouble::NotReached,
            Trouble::Refused,
            Trouble::NotThere,
            Trouble::BadPath,
            Trouble::Stopped,
            Trouble::Other,
        ] {
            let e = told(t, "what happened");
            assert_eq!((trouble(&e), e.to_string().as_str()), (t, "what happened"));
            // Said in other words, still the same.
            let e = reworded(e, "in other words".into());
            assert_eq!((trouble(&e), e.to_string().as_str()), (t, "in other words"));
        }
        let store = |status: u16| {
            io::Error::other(idn_s3::Refusal {
                status,
                code: Some("Code".into()),
                key_refused: false,
            })
        };
        assert_eq!(trouble(&store(403)), Trouble::Refused);
        assert_eq!(trouble(&store(404)), Trouble::NotThere);
        assert_eq!(trouble(&store(503)), Trouble::NotReached);
        assert!(idn_s3::refusal(&reworded(store(403), "x".into())).is_some());
        let of = |k: io::ErrorKind| trouble(&io::Error::new(k, "x"));
        assert_eq!(of(io::ErrorKind::ConnectionRefused), Trouble::NotReached);
        assert_eq!(of(io::ErrorKind::NotFound), Trouble::NotThere);
        assert_eq!(of(io::ErrorKind::Interrupted), Trouble::Stopped);
        assert_eq!(of(io::ErrorKind::StorageFull), Trouble::Other);
    }

    #[test]
    fn a_store_that_is_busy_or_refuses_the_sign_in_is_told_from_a_refusal() {
        let of = |status: u16, code: Option<&str>| {
            let e = io::Error::other(idn_s3::Refusal {
                status,
                code: code.map(str::to_owned),
                key_refused: false,
            });
            (trouble(&e), sign_in_refused(&e))
        };
        for (status, code) in [
            (408, None),
            (429, None),
            (429, Some("TooManyRequests")),
            (400, Some("RequestTimeout")),
            (503, Some("SlowDown")),
        ] {
            assert_eq!(of(status, code), (Trouble::NotReached, false), "{status}");
        }
        for (status, code) in [
            (401, None),
            (403, Some("InvalidAccessKeyId")),
            (403, Some("SignatureDoesNotMatch")),
            (403, Some("RequestTimeTooSkewed")),
            (403, Some("ExpiredToken")),
            (400, Some("ExpiredToken")),
        ] {
            assert_eq!(of(status, code), (Trouble::Refused, true), "{code:?}");
        }
        for (status, code) in [
            (403, None),
            (403, Some("AccessDenied")),
            (400, Some("InvalidRequest")),
            (405, Some("MethodNotAllowed")),
        ] {
            assert_eq!(of(status, code), (Trouble::Refused, false), "{code:?}");
        }
        // A remote's, in rclone's words, said in others too.
        let of = |why: &str| {
            let e = reworded(told(Trouble::Refused, why), format!("gdrive: {why}"));
            (trouble(&e), sign_in_refused(&e))
        };
        let expired = "rclone operations/deletefile: oauth2: \"invalid_grant\"";
        assert_eq!(of(expired), (Trouble::Refused, true));
        let denied = "rclone operations/deletefile: googleapi: Error 403: insufficientPermissions";
        assert_eq!(of(denied), (Trouble::Refused, false));
        assert!(!sign_in_refused(&told(Trouble::NotReached, "HTTP 401")));
    }

    #[test]
    fn a_file_is_written_whole_or_not_at_all() {
        let d = idn_common::testing::TempDir::new("place-whole");
        let file = d.join("a/b/clip.bin");
        let temp = beside(&file, ".part").unwrap();
        write_whole(&file, &temp, Some(1_000), true, None, &mut |t| {
            assert_eq!(t, temp);
            std::fs::write(t, b"first")
        })
        .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"first");
        let m = std::fs::metadata(&file).unwrap();
        assert_eq!(crate::walk::modified_of(&m), 1_000);
        // One that fails half way: the file as it was, nothing beside it.
        let e = write_whole(&file, &temp, None, true, None, &mut |t| {
            std::fs::write(t, b"ha")?;
            Err(io::Error::other("disk"))
        })
        .unwrap_err();
        assert_eq!(e.to_string(), "disk");
        assert_eq!(std::fs::read(&file).unwrap(), b"first");
        assert!(!temp.exists());
        // Not over one that is there.
        let e = write_whole(&file, &temp, None, false, None, &mut |t| {
            std::fs::write(t, b"2")
        });
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&file).unwrap(), b"first");
        assert!(!temp.exists());
        write_whole(&file, &temp, None, true, None, &mut |t| {
            std::fs::write(t, b"2")
        })
        .unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"2");
    }

    /// A link in the folder that leads out of it is not written through: neither one on the
    /// way to the file, nor one at the temporary name.
    #[cfg(unix)]
    #[test]
    fn a_file_is_never_written_through_a_link() {
        use std::os::unix::fs::symlink;
        let d = idn_common::testing::TempDir::new("place-links");
        let (top, other) = (d.join("top"), d.join("other"));
        std::fs::create_dir_all(top.join("real")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        symlink(&other, top.join("sub")).unwrap();
        symlink(top.join("real"), top.join("within")).unwrap();
        let write = |rel: &str| {
            let file = top.join(rel);
            let temp = beside(&file, ".part").unwrap();
            write_whole(&file, &temp, None, false, Some(&top), &mut |t| {
                File::create_new(t)?.write_all(b"x")
            })
        };
        for rel in ["sub/a.txt", "sub/deep/a.txt"] {
            assert_eq!(trouble(&write(rel).unwrap_err()), Trouble::BadPath, "{rel}");
        }
        assert_eq!(std::fs::read_dir(&other).unwrap().count(), 0);
        // One that stays in the folder is a folder like any other.
        write("within/a.txt").unwrap();
        // At the temporary name: replaced, what it leads to as it was.
        std::fs::write(other.join("kept"), b"kept").unwrap();
        symlink(other.join("kept"), top.join("real/b.txt.part")).unwrap();
        write("real/b.txt").unwrap();
        assert_eq!(std::fs::read(other.join("kept")).unwrap(), b"kept");
        assert_eq!(std::fs::read(top.join("real/b.txt")).unwrap(), b"x");
        // At the file's own place: said to be a link, and left.
        symlink(other.join("kept"), top.join("real/c.txt")).unwrap();
        let e = write("real/c.txt").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(e.to_string().contains("remove the link"), "{e}");
        assert_eq!(std::fs::read(other.join("kept")).unwrap(), b"kept");
        assert!(top.join("real/c.txt").is_symlink());
    }

    #[test]
    fn a_long_names_temporary_name_still_fits() {
        let long = "é".repeat(127);
        let t = temp_for(Path::new("/x").join(&long).as_path(), PARTIAL);
        let name = t.file_name().unwrap().to_str().unwrap();
        assert!(name.len() <= 255 && name.ends_with(PARTIAL), "{name}");
        assert!(name.starts_with("éé"));
        assert_ne!(t, temp_for(Path::new("/x").join(&long).as_path(), PARTIAL));
        assert!(is_temp(name, PARTIAL) && is_temp("a/b.txt.0123abcd.partial", PARTIAL));
        for own in [
            "b.partial",
            "a.b/.0123abcd.partial",
            "b.txt.0123abcg.partial",
        ] {
            assert!(!is_temp(own, PARTIAL), "{own}");
        }
    }

    #[test]
    fn a_file_on_its_way_to_anothers_place_names_it() {
        let new = temp_path("songs/a.wav", REPLACING);
        assert!(new.starts_with("songs/a.wav.") && new.ends_with(PARTIAL));
        assert_eq!(replaced_by(&new), Some("songs/a.wav"));
        assert_eq!(replaced_by(&temp_path("a", REPLACING)), Some("a"));
        // One on its way to a place where no file is, or on its way to that name.
        assert_eq!(replaced_by(&temp_path("songs/a.wav", PARTIAL)), None);
        assert_eq!(replaced_by(&temp_path(&new, PARTIAL)), None);
        assert_eq!(replaced_by("a.wav.new.partial"), None);
        assert_eq!(replaced_by("songs/.0123abcd.new.partial"), None);
        // Both are on their way; someone's own files that end so are not.
        assert!(on_its_way(&new) && on_its_way(&temp_path("songs/a.wav", PARTIAL)));
        for own in ["a.partial", "songs/a.wav.partial", "a.wav.new.partial"] {
            assert!(!on_its_way(own), "{own}");
        }
    }

    #[test]
    fn a_folder_on_its_way_to_another_name_is_told_by_the_paths_in_it() {
        let dir = temp_path("media/songs", REPLACING);
        for file in ["a.wav", "live/a.wav"] {
            let path = format!("{dir}/{file}");
            assert_eq!(folder_on_its_way(&path), Some(dir.as_str()));
            assert!(!on_its_way(&path), "a file like any other");
        }
        assert_eq!(folder_on_its_way(&dir), None);
        assert_eq!(folder_on_its_way("media/songs.new.partial/a.wav"), None);
    }

    /// A place with only what every one must have: the rest works on those.
    struct Least(Vec<u8>);

    impl Place for Least {
        fn reach(&self, _: &str) -> io::Result<()> {
            Ok(())
        }
        fn files(&self, _: &str, _: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
            Ok(())
        }
        fn folders(&self, _: &str) -> io::Result<Vec<String>> {
            Ok(Vec::new())
        }
        fn size(&self, path: &str) -> io::Result<Option<u64>> {
            Ok((path == "a").then_some(self.0.len() as u64))
        }
        fn put(
            &self,
            _: &str,
            _: &Path,
            _: PutAs<'_>,
            _: &mut dyn FnMut(u64, u64) -> bool,
        ) -> io::Result<()> {
            Ok(())
        }
        fn rename(&self, _: &str, _: &str) -> io::Result<()> {
            Ok(())
        }
        fn remove(&self, _: &str) -> io::Result<()> {
            Ok(())
        }
        fn remove_all(&self, _: &str) -> io::Result<()> {
            Ok(())
        }
        fn read(
            &self,
            path: &str,
            sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
        ) -> io::Result<Option<u64>> {
            if path != "a" {
                return Ok(None);
            }
            self.0.chunks(4).try_for_each(sink)?;
            Ok(Some(self.0.len() as u64))
        }
        fn keeps_times(&self) -> bool {
            false
        }
    }

    #[test]
    fn the_time_to_reach_a_place_is_set_within_bounds() {
        let secs = |v| reach_of(v).as_secs();
        assert_eq!(reach_of(None), REACH_MOST);
        assert_eq!(secs(Some("soon")), 60);
        assert_eq!(secs(Some(" 20 ")), 20);
        assert_eq!(secs(Some("0")), 5);
        assert_eq!(secs(Some("99999")), 600);
    }

    #[test]
    fn ranges_and_fetches_by_reading_whole() {
        let p = Least(b"0123456789".to_vec());
        let range = |start, len| p.read_range("a", start, len).unwrap().unwrap();
        assert_eq!(range(2, 5), (b"23456".to_vec(), 10));
        assert_eq!(range(8, 50), (b"89".to_vec(), 10));
        assert_eq!(range(10, 5), (Vec::new(), 10));
        assert_eq!(range(3, 0), (Vec::new(), 10));
        assert_eq!(p.read_range("b", 0, 1).unwrap(), None);
        let d = idn_common::testing::TempDir::new("place-least");
        let to = d.join("a");
        let mut seen = Vec::new();
        assert!(
            p.fetch("a", &to, &mut |done, of| {
                seen.push((done, of));
                true
            })
            .unwrap()
        );
        assert_eq!(seen, [(4, 10), (8, 10), (10, 10)]);
        assert_eq!(std::fs::read(&to).unwrap(), b"0123456789");
        assert!(!p.fetch("b", &d.join("b"), &mut |_, _| true).unwrap());
        let e = p.fetch("a", &d.join("c"), &mut |_, _| false).unwrap_err();
        assert_eq!(trouble(&e), Trouble::Stopped);
        assert_eq!(std::fs::read_dir(&*d).unwrap().count(), 1);
    }
}
