//! A renamed file's copy made by the store itself ([`Copies`]): what a file here that isn't in
//! the copy holds may be there already, under the path it had before, and an S3 store copies
//! an object without its bytes going there again. Which one it is goes by the SHA-256 noted
//! with each object, never by size and time alone.
//!
//! For stores IDN's own S3 client reaches; a folder has no such copy, nor is one asked of
//! rclone. A store that refuses, or doesn't know it, is sent the file as any other, and isn't
//! asked again in that round.

use crate::Remote;
use crate::restore::sha256_here;
use idn_common::sync::LockOk as _;
use idn_rclone::path::join;
use idn_rclone::place::{Entry, Place, stopped};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// What copies a file inside a place: `from` to `to`, both from the place's top, replacing
/// what is at `to`; given up when `stop` says so.
pub(crate) trait Copier: Send + Sync {
    fn copy(&self, from: &str, to: &str, stop: &mut dyn FnMut() -> bool) -> io::Result<()>;
}

/// An S3 store's own copy (CopyObject, in parts for a large object).
struct S3 {
    client: idn_s3::Client,
    /// The folder in the bucket ("" its top).
    prefix: String,
}

impl Copier for S3 {
    fn copy(&self, from: &str, to: &str, stop: &mut dyn FnMut() -> bool) -> io::Result<()> {
        let (from, to) = (join(&self.prefix, from), join(&self.prefix, to));
        self.client.copy_unless(&from, &to, stop)
    }
}

/// The copies a store makes itself, for one round.
pub(crate) struct Copies {
    by: Box<dyn Copier>,
    /// It refused one, or made one that isn't the file: no more are asked of it.
    refused: AtomicBool,
}

/// How a file got into the copy ([`Copies::bring`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Brought {
    /// The store made it.
    Whole,
    /// It is still to be sent; the file it replaces is in `removed` already.
    OldKept,
    /// It is still to be sent, and nothing was changed.
    No,
}

impl Copies {
    /// Those of the store `remote` is, its top the place's; `None` for any other kind.
    pub(crate) fn of(remote: &Remote) -> Option<Copies> {
        let Remote::S3 {
            endpoint,
            region,
            access_key,
            secret_key,
            bucket,
            path,
            path_style,
            ca,
            ..
        } = remote
        else {
            return None;
        };
        // (The same store as the place's: read as [`idn_rclone::S3Place`] reads it.)
        let region = match region.trim() {
            "" => "us-east-1",
            r => r,
        };
        let endpoint = endpoint.trim().trim_end_matches('/');
        let (at, in_path) = if endpoint.is_empty() {
            (format!("https://s3.{region}.amazonaws.com"), false)
        } else if endpoint.contains("://") {
            (endpoint.to_owned(), true)
        } else {
            (format!("https://{endpoint}"), true)
        };
        let client = idn_s3::Client::new(idn_s3::Settings {
            endpoint: at,
            region: region.to_owned(),
            bucket: bucket.trim().to_owned(),
            access_key: access_key.clone(),
            secret_key: secret_key.clone(),
            path_style: path_style.unwrap_or(in_path),
            ca: ca.as_deref().map(PathBuf::from),
            ..Default::default()
        });
        // (Settings it can't use: the place says so itself.)
        Some(Copies::by(Box::new(S3 {
            client: client.ok()?,
            prefix: path.trim_matches('/').to_owned(),
        })))
    }

    pub(super) fn by(by: Box<dyn Copier>) -> Copies {
        Copies {
            by,
            refused: AtomicBool::new(false),
        }
    }

    /// The file `f`, at `here`, put at `to` of `place` by a copy of the one of `gone` that
    /// holds the same; `keep`: where the file at `to` goes first, when there is one.
    /// Stopped: an error, and the next run goes on.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn bring(
        &self,
        place: &dyn Place,
        gone: &Gone<'_>,
        f: &Entry,
        here: &Path,
        to: &str,
        keep: Option<&str>,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Brought> {
        if self.refused.load(Ordering::Relaxed) || !gone.by_size.contains_key(&f.size) {
            return Ok(Brought::No);
        }
        let sum = match sha256_here(here, stop) {
            Ok(sum) => sum,
            Err(_) if stop() => return Err(stopped()),
            // (Sending it says what is wrong.)
            Err(_) => return Ok(Brought::No),
        };
        let Some(from) = gone.holding(place, f, &sum, stop)? else {
            return Ok(Brought::No);
        };
        if let Some(keep) = keep {
            // (One with no sum noted can't be checked: replaced as ever.)
            let (Ok(Some(size)), Ok(Some(old))) = (place.size(to), place.kept_sha256(to)) else {
                return Ok(Brought::No);
            };
            if !self.make(place, to, keep, size, &old, stop)? {
                return Ok(Brought::No);
            }
        }
        Ok(match self.make(place, &from, to, f.size, &sum, stop)? {
            true => Brought::Whole,
            false if keep.is_some() => Brought::OldKept,
            false => Brought::No,
        })
    }

    /// `from` copied to `to` by the store, and what is there then looked at: whether it is
    /// the file of `size` bytes and the SHA-256 `sum`. One that isn't is removed.
    fn make(
        &self,
        place: &dyn Place,
        from: &str,
        to: &str,
        size: u64,
        sum: &str,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<bool> {
        let made = self.by.copy(from, to, &mut || stop());
        if made.is_err() && stop() {
            return Err(stopped());
        }
        let why = match made {
            Ok(()) => match (place.size(to), place.kept_sha256(to)) {
                (Ok(Some(n)), Ok(Some(s))) if n == size && s == sum => return Ok(true),
                (now, noted) => {
                    let _ = place.remove(to);
                    if now.is_err() || noted.is_err() {
                        return Ok(false);
                    }
                    "what it made isn't the same file".to_owned()
                }
            },
            Err(e) if refuses(&e) => e.to_string(),
            // (Busy, or the line broke: the next file may be copied.)
            Err(_) => return Ok(false),
        };
        if !self.refused.swap(true, Ordering::Relaxed) {
            idn_open_protocol::log::log(&format!(
                "backup: the store doesn't copy a renamed file itself ({why}): such files are \
                 sent again in this round"
            ));
        }
        Ok(false)
    }
}

/// Whether the store answered that it makes no such copy, rather than failing for now or
/// having lost the file meanwhile.
fn refuses(e: &io::Error) -> bool {
    match idn_s3::refusal(e) {
        Some(r) => !matches!(
            r.status,
            200..=299 | 404 | 408 | 429 | 500 | 502 | 503 | 504
        ),
        // (An answer that isn't one to a copy in parts.)
        None => e.kind() == io::ErrorKind::InvalidInput,
    }
}

/// The files of the copy that are here no more under their paths: what a renamed one may be
/// copied from. They stay where they are until every file was sent.
pub(super) struct Gone<'a> {
    /// The copy's `current`.
    current: &'a str,
    /// Their paths in it, by size, each with its time here when it was sent (`None` not known).
    by_size: HashMap<u64, Vec<(&'a str, Option<u64>)>>,
    /// The SHA-256 the store has noted of those asked for.
    sums: Mutex<HashMap<&'a str, Option<String>>>,
}

impl<'a> Gone<'a> {
    /// `files`: each one's path in `current`, its size, and its time here when it was sent.
    pub(super) fn of(
        current: &'a str,
        files: impl Iterator<Item = (&'a str, u64, Option<u64>)>,
    ) -> Gone<'a> {
        let mut by_size: HashMap<u64, Vec<(&str, Option<u64>)>> = HashMap::new();
        // (An empty one is sent as fast.)
        for (path, size, time) in files.filter(|(_, size, _)| *size > 0) {
            by_size.entry(size).or_default().push((path, time));
        }
        Gone {
            current,
            by_size,
            sums: Mutex::default(),
        }
    }

    /// The path in the place of the one that holds what `f` does, whose SHA-256 is `sum`.
    fn holding(
        &self,
        place: &dyn Place,
        f: &Entry,
        sum: &str,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<Option<String>> {
        let all = self.by_size.get(&f.size).map_or(&[][..], Vec::as_slice);
        // (Those of the same time first: a rename keeps it.)
        let alike = all.iter().filter(|(_, t)| *t == Some(f.modified));
        let others = all.iter().filter(|(_, t)| *t != Some(f.modified));
        for (path, _) in alike.chain(others) {
            if stop() {
                return Err(stopped());
            }
            let at = join(self.current, path);
            let known = self.sums.lock_ok().get(path).cloned();
            let noted = match known {
                Some(noted) => noted,
                None => {
                    // (Not answered now: the file is sent.)
                    let Ok(noted) = place.kept_sha256(&at) else {
                        return Ok(None);
                    };
                    self.sums.lock_ok().insert(*path, noted.clone());
                    noted
                }
            };
            if noted.as_deref() == Some(sum) {
                return Ok(Some(at));
            }
        }
        Ok(None)
    }
}
