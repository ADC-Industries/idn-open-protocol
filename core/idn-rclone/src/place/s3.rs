//! A bucket of an S3-compatible store, or a folder in one, as a place ([`S3Place`]), through
//! IDN's own S3 client.

use super::{Entry, Found, PassedOver, Place, PutAs, Sent, Trouble, told, top_kept};
use crate::Remote;
use crate::path::{is_path, join};
use idn_common::sync::LockOk as _;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a removal the store refused keeps files from being moved ([`S3Place::kept_here`]).
const NO_REMOVAL: Duration = Duration::from_secs(600);

/// Files sent, or moved, at once when not told ([`S3Place::at_once`]): most of a small file's
/// time is waiting for the store's answers.
pub const S3_AT_ONCE: usize = 4;
/// The most at once: each may hold a part of its file in memory.
pub const S3_AT_ONCE_MOST: usize = 16;

/// How many files are sent at once: `IDN_CLOUD_S3_UPLOADS`, 1 to [`S3_AT_ONCE_MOST`]
/// ([`S3_AT_ONCE`] when it isn't set, or isn't a number).
fn at_once_set() -> usize {
    idn_common::switches::value("IDN_CLOUD_S3_UPLOADS")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(S3_AT_ONCE, |n| n.clamp(1, S3_AT_ONCE_MOST))
}

/// A bucket, and the folder in it everything goes under.
#[derive(Debug, Clone)]
pub struct S3Place {
    client: idn_s3::Client,
    /// The folder in the bucket ("" its top), no `/` at either end.
    prefix: String,
    /// When the store last refused to remove a file that was to be moved.
    refused: Arc<Mutex<Option<Instant>>>,
    /// The uploads in parts to go on from ([`PutAs::check`]), by their keys.
    begun: Arc<Mutex<BTreeMap<String, idn_s3::Begun>>>,
    at_once: usize,
    /// How long [`Place::reach`] may take ([`S3Place::reach_within`]).
    reach_most: Duration,
}

/// The client's settings for the S3 destination `remote`, and the folder in its bucket.
/// - No address: Amazon's own for the region (`us-east-1` when none is named), the
///   bucket in the host name as Amazon asks.
/// - An address: used as given (`https://` when it names no scheme), the bucket in the
///   path, as the stores people run themselves take it.
/// - Either way the bucket goes where the destination's `path_style` says, when it does.
fn settings(remote: &Remote) -> io::Result<(idn_s3::Settings, String)> {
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
        return Err(idn_common::err::invalid_input("not an S3 destination"));
    };
    let region = match region.trim() {
        "" => "us-east-1",
        r => r,
    };
    let endpoint = endpoint.trim().trim_end_matches('/');
    let (endpoint, usual) = if endpoint.is_empty() {
        (format!("https://s3.{region}.amazonaws.com"), false)
    } else if endpoint.contains("://") {
        (endpoint.to_owned(), true)
    } else {
        (format!("https://{endpoint}"), true)
    };
    Ok((
        idn_s3::Settings {
            endpoint,
            region: region.to_owned(),
            bucket: bucket.trim().to_owned(),
            access_key: access_key.clone(),
            secret_key: secret_key.clone(),
            path_style: path_style.unwrap_or(usual),
            ca: ca.as_deref().map(PathBuf::from),
            ..Default::default()
        },
        path.trim_matches('/').to_owned(),
    ))
}

impl S3Place {
    /// The store `remote` names (a [`Remote::S3`]). Only its settings are checked: nothing
    /// is asked of it yet.
    pub fn new(remote: &Remote) -> io::Result<S3Place> {
        let (settings, prefix) = settings(remote)?;
        Ok(S3Place::over(idn_s3::Client::new(settings)?, &prefix))
    }

    /// The folder `prefix` ("" the top) of the bucket `client` reaches.
    pub fn over(client: idn_s3::Client, prefix: &str) -> S3Place {
        S3Place {
            client,
            prefix: prefix.trim_matches('/').to_owned(),
            refused: Arc::default(),
            begun: Arc::default(),
            at_once: at_once_set(),
            reach_most: super::reach_set(),
        }
    }

    /// It takes `files` at once (1 to [`S3_AT_ONCE_MOST`]).
    pub fn at_once(mut self, files: usize) -> S3Place {
        self.at_once = files.clamp(1, S3_AT_ONCE_MOST);
        self
    }

    /// [`Place::reach`] takes `most` at the most, in place of `IDN_CLOUD_REACH_S`.
    pub fn reach_within(mut self, most: Duration) -> S3Place {
        self.reach_most = most;
        self
    }

    /// Its listings end once `stop` is set, also between pages with nothing in them
    /// ([`idn_s3::Client::stopped_by`]).
    pub fn stopped_by(mut self, stop: Arc<AtomicBool>) -> S3Place {
        self.client = self.client.stopped_by(stop);
        self
    }

    /// An error while this key was refused a removal a short while ago: a move, which is a
    /// copy and then a removal, would leave one more copy behind. (Each file that was to go
    /// was copied anew at every try.)
    fn kept_here(&self) -> io::Result<()> {
        let refused = self
            .refused
            .lock_ok()
            .is_some_and(|t| t.elapsed() < NO_REMOVAL);
        if refused {
            return Err(told(
                Trouble::Refused,
                "the store doesn't let this key delete, so no file can be moved away there: the \
                 key needs the right to delete",
            ));
        }
        Ok(())
    }

    /// The object `key` removed after it was copied, a refusal kept ([`S3Place::kept_here`]).
    fn take_away(&self, key: &str) -> io::Result<()> {
        self.client.delete(key).inspect_err(|e| {
            if idn_s3::refusal(e).is_some_and(|r| r.status == 403) {
                *self.refused.lock_ok() = Some(Instant::now());
            }
        })
    }

    /// The key of the file at `path`.
    fn key(&self, path: &str) -> io::Result<String> {
        if !is_path(path) {
            return Err(told(
                Trouble::BadPath,
                format!("{path}: not a path in the destination"),
            ));
        }
        Ok(join(&self.prefix, path))
    }

    /// What the keys under the folder `dir` begin with ("" for the bucket's top).
    fn under(&self, dir: &str) -> String {
        match join(&self.prefix, dir) {
            d if d.is_empty() => d,
            d => format!("{d}/"),
        }
    }
}

impl Place for S3Place {
    fn reach(&self, folder: &str) -> io::Result<()> {
        // (One end for all it asks: the connection and the answer took a minute each.)
        let client = self.client.until(Instant::now() + self.reach_most);
        match client.check() {
            Ok(()) => Ok(()),
            // (A key allowed only under a prefix may be refused at the top though it
            // may list and write the plan's folder: that one is asked then, and the
            // top's refusal said only when it is refused too.)
            Err(e) if idn_s3::refusal(&e).is_some() && !self.under(folder).is_empty() => {
                match client.list_page(&self.under(folder), None, 1) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn files(&self, dir: &str, each: &mut dyn FnMut(Entry) -> io::Result<()>) -> io::Result<()> {
        let under = self.under(dir);
        let mut odd = PassedOver::default();
        let listed = self.client.list_all(&under, &mut |o| {
            match o.key.strip_prefix(&under) {
                Some(path) if is_path(path) => each(Entry {
                    path: path.to_owned(),
                    size: o.size,
                    modified: o.modified.unwrap_or(0),
                }),
                // (A key ending in `/` is a folder's marker, not a file.)
                Some(path) if !path.is_empty() && !path.ends_with('/') => {
                    odd.note(path);
                    Ok(())
                }
                _ => Ok(()),
            }
        });
        odd.say(&under);
        listed
    }

    fn folders(&self, dir: &str) -> io::Result<Vec<String>> {
        let mut names = self.client.list_folders(&join(&self.prefix, dir))?;
        names.sort();
        Ok(names)
    }

    fn size(&self, path: &str) -> io::Result<Option<u64>> {
        self.client.head(&self.key(path)?)
    }

    fn put(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let key = self.key(path)?;
        if with.check {
            let mut begun = self.begun.lock_ok().remove(&key);
            let kind = with.content_type;
            let put = self
                .client
                .put_file_checked(&key, from, kind, &mut begun, moved);
            if let Some(b) = begun {
                self.begun.lock_ok().insert(key, b);
            }
            return put;
        }
        if with.sum {
            self.client
                .put_file_with_sum(&key, from, with.content_type, moved)
        } else {
            self.client.put_file(&key, from, with.content_type, moved)
        }
    }

    /// (The old file is copied by the store itself, then the new one put over it, which a
    /// store does whole or not at all: there is a file at `path` throughout. A put that
    /// failed may have been made all the same, its answer lost: the copy at `keep` goes only
    /// when the store says the old file is still at `path`.)
    fn replace(
        &self,
        path: &str,
        keep: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let (at, kept) = (self.key(path)?, self.key(keep)?);
        let size = std::fs::metadata(from)?.len();
        let was = self.client.head_object(&at)?;
        let mut cut = false;
        let copied = self.client.copy_unless(&at, &kept, &mut || {
            cut = !moved(0, size);
            cut
        });
        if cut {
            return Err(super::stopped());
        }
        copied?;
        self.put(path, from, with, moved).inspect_err(|_| {
            // (A store that says neither a tag nor a SHA-256 can't tell the two apart.)
            let known = |h: &idn_s3::Head| !h.etag.is_empty() || h.sha256.is_some();
            if was.as_ref().is_some_and(known)
                && self.client.head_object(&at).is_ok_and(|now| now == was)
            {
                let _ = self.client.delete(&kept);
            }
        })
    }

    fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        let (a, b) = (self.key(from)?, self.key(to)?);
        self.kept_here()?;
        self.client.copy(&a, &b)?;
        self.take_away(&a)
    }

    fn rename_unless(
        &self,
        from: &str,
        to: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let (a, b) = (self.key(from)?, self.key(to)?);
        self.kept_here()?;
        let mut cut = false;
        let copied = self.client.copy_unless(&a, &b, &mut || {
            cut = stop();
            cut
        });
        match copied {
            Err(_) if cut => Err(super::stopped()),
            Err(e) => Err(e),
            Ok(()) => self.take_away(&a),
        }
    }

    /// (One refused asks for the object itself, to tell a removal the store won't allow from a
    /// key it refuses: [`super::refused_why`].)
    fn remove(&self, path: &str) -> io::Result<()> {
        let key = self.key(path)?;
        // (Readable, or gone meanwhile: the removal is what the store won't allow.)
        self.client
            .delete(&key)
            .map_err(|e| super::refused_why(e, || self.client.head(&key).map(drop)))
    }

    fn remove_all(&self, dir: &str) -> io::Result<()> {
        self.remove_all_unless(dir, &|| false)
    }

    fn remove_all_unless(&self, dir: &str, stop: &dyn Fn() -> bool) -> io::Result<()> {
        if dir.trim_matches('/').is_empty() {
            return Err(top_kept());
        }
        let mut keys = Vec::new();
        self.client.list_all(&self.under(dir), &mut |o| {
            if stop() {
                return Err(super::stopped());
            }
            keys.push(o.key);
            Ok(())
        })?;
        for k in keys {
            if stop() {
                return Err(super::stopped());
            }
            self.client.delete(&k)?;
        }
        Ok(())
    }

    /// (Uploads in parts not ended: how old one is goes by its last part, as a large file
    /// at a low speed is on its way for days.)
    fn clear_unfinished(
        &self,
        dir: &str,
        before: u64,
        stop: &dyn Fn() -> bool,
    ) -> io::Result<usize> {
        let under = self.under(dir);
        let mut old = Vec::new();
        self.client.list_uploads(&under, &mut |u| {
            if stop() {
                return Err(super::stopped());
            }
            // (One whose beginning the store doesn't say is never taken for an old one.)
            if u.key.starts_with(&under) && u.started.is_some_and(|t| t < before) {
                old.push(u);
            }
            Ok(())
        })?;
        let mut cleared = 0;
        for u in old {
            if stop() {
                return Err(super::stopped());
            }
            if self
                .client
                .last_part(&u.key, &u.id)?
                .is_some_and(|t| t >= before)
            {
                continue;
            }
            self.client.abort_upload(&u.key, &u.id)?;
            cleared += 1;
        }
        Ok(cleared)
    }

    fn read(
        &self,
        path: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        self.client.get_stream(&self.key(path)?, sink)
    }

    fn set_patience(&self, most: Duration) {
        self.client.set_patience(most);
    }

    fn at_once(&self) -> usize {
        self.at_once
    }

    fn keeps_times(&self) -> bool {
        false
    }

    fn kept_sha256(&self, path: &str) -> io::Result<Option<String>> {
        let head = self.client.head_object(&self.key(path)?)?;
        Ok(head.and_then(|h| h.sha256))
    }

    fn notes_sums(&self) -> bool {
        true
    }

    fn check_kept(
        &self,
        path: &str,
        sent: &Sent<'_>,
        read: &mut dyn FnMut(u64) -> bool,
    ) -> io::Result<Found> {
        // (Only the file here is read for it.)
        let (key, mut go_on) = (self.key(path)?, || read(0));
        let stored = self
            .client
            .check_file(&key, sent.from, sent.size, sent.sha256, &mut go_on)?;
        Ok(match stored {
            idn_s3::Stored::Same(by) => Found::Same(by.to_owned()),
            idn_s3::Stored::SameSize => Found::SameSize,
            idn_s3::Stored::Other => Found::Differs,
            idn_s3::Stored::NotThere => Found::NotThere,
        })
    }

    fn forget_put(&self, path: &str) {
        if let Ok(key) = self.key(path) {
            let mut begun = self.begun.lock_ok().remove(&key);
            self.client.withdraw(&mut begun);
        }
    }

    fn read_range(&self, path: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        self.client.get_range(&self.key(path)?, start, len)
    }

    /// (A `.part` an earlier try left is carried on from where it stopped.)
    fn fetch(
        &self,
        path: &str,
        to: &Path,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        self.client.get_to_file(&self.key(path)?, to, moved)
    }
}

#[cfg(test)]
mod tests {
    use super::super::trouble;
    use super::*;
    use std::io::{BufRead as _, Read as _, Write as _};

    /// How a [`store`] takes the objects put into it (not its own copies).
    #[derive(Clone, Copy, PartialEq)]
    enum Puts {
        /// Refused: nothing is changed.
        Refused,
        /// Taken, but its answer never comes.
        Unanswered,
        /// As [`Puts::Refused`], and so is every removal.
        NoRemovals,
    }

    type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

    /// A store on this machine with one bucket, `copies`: its address and its objects.
    fn store(puts: Puts) -> (String, Objects) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", l.local_addr().unwrap());
        let objects = Objects::default();
        let held = objects.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut r = io::BufReader::new(s.unwrap());
                let mut lines = Vec::new();
                loop {
                    let mut line = String::new();
                    match r.read_line(&mut line) {
                        Ok(n) if n > 0 && line != "\r\n" => lines.push(line.trim().to_owned()),
                        _ => break,
                    }
                }
                let header = |name: &str| {
                    let mut all = lines.iter().filter_map(|l| l.split_once(": "));
                    all.find(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| v.to_owned())
                };
                let length = header("content-length").map_or(0, |n| n.parse().unwrap());
                let mut body = vec![0u8; length];
                r.read_exact(&mut body).unwrap();
                let mut first = lines[0].split(' ');
                let (method, target) = (first.next().unwrap(), first.next().unwrap());
                let key = target.strip_prefix("/copies/").unwrap().to_owned();
                let mut held = held.lock().unwrap();
                let answer = match (method, header("x-amz-copy-source")) {
                    ("HEAD", _) => match held.get(&key) {
                        Some(b) => format!(
                            "200 OK\r\nETag: \"{}\"\r\nContent-Length: {}",
                            idn_open_protocol::hash::sha256_hex(b),
                            b.len()
                        ),
                        None => "404 Not Found\r\nContent-Length: 0".to_owned(),
                    },
                    ("PUT", Some(source)) => {
                        let b = held[source.strip_prefix("/copies/").unwrap()].clone();
                        held.insert(key, b);
                        "200 OK\r\nContent-Length: 0".to_owned()
                    }
                    ("DELETE", _) if puts == Puts::NoRemovals => {
                        "403 Forbidden\r\nContent-Length: 0".to_owned()
                    }
                    ("PUT", None) if puts != Puts::Unanswered => {
                        "503 Slow Down\r\nContent-Length: 0".to_owned()
                    }
                    ("PUT", None) => {
                        held.insert(key, body);
                        continue;
                    }
                    ("GET", _) => {
                        let prefix = key
                            .split(['?', '&'])
                            .find_map(|p| p.strip_prefix("prefix="));
                        let prefix = prefix.unwrap_or_default().replace("%2F", "/");
                        let mut list = String::from("<ListBucketResult>");
                        for (k, b) in held.iter().filter(|(k, _)| k.starts_with(&prefix)) {
                            let size = b.len();
                            list.push_str(&format!(
                                "<Contents><Key>{k}</Key><Size>{size}</Size></Contents>"
                            ));
                        }
                        list.push_str("</ListBucketResult>");
                        let _ = write!(
                            r.get_mut(),
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{list}",
                            list.len()
                        );
                        continue;
                    }
                    ("DELETE", _) => {
                        held.remove(&key);
                        "204 No Content\r\nContent-Length: 0".to_owned()
                    }
                    other => panic!("{other:?}"),
                };
                drop(held);
                let _ = write!(r.get_mut(), "HTTP/1.1 {answer}\r\n\r\n");
            }
        });
        (address, objects)
    }

    #[test]
    fn the_old_version_goes_only_when_it_is_still_in_its_place() {
        let d = idn_common::testing::TempDir::new("place-s3-replace");
        let from = d.join("song");
        std::fs::write(&from, b"new").unwrap();
        let old = |keys: &[&str]| -> BTreeMap<String, Vec<u8>> {
            let each = keys.iter().map(|k| ((*k).to_owned(), b"old".to_vec()));
            each.collect()
        };
        let replace = |puts: Puts| {
            let (address, objects) = store(puts);
            *objects.lock().unwrap() = old(&["current/song"]);
            let p = S3Place::new(&remote(&address, "garage", "")).unwrap();
            let with = PutAs::default();
            p.replace("current/song", "removed/song", &from, with, &mut |_, _| {
                true
            })
            .unwrap_err();
            objects.lock().unwrap().clone()
        };
        // Refused: as it was, no second copy left.
        assert_eq!(replace(Puts::Refused), old(&["current/song"]));
        // Put, though the answer was lost: the old one is only in `removed` now.
        let mut both = old(&["removed/song"]);
        both.insert("current/song".into(), b"new".to_vec());
        assert_eq!(replace(Puts::Unanswered), both);
    }

    /// Several files at once unless told otherwise, never none nor without end.
    #[test]
    fn a_store_takes_several_files_at_once() {
        let p = S3Place::new(&remote("http://store:3900", "garage", "")).unwrap();
        assert_eq!(Place::at_once(&p), S3_AT_ONCE);
        assert_eq!(Place::at_once(&p.clone().at_once(0)), 1);
        assert_eq!(Place::at_once(&p.at_once(500)), S3_AT_ONCE_MOST);
    }

    /// A key that may not delete leaves one copy too many, not one for each file and try.
    #[test]
    fn nothing_more_is_copied_once_a_removal_was_refused() {
        let (address, objects) = store(Puts::NoRemovals);
        let keys = ["current/1", "current/2", "current/3"];
        *objects.lock().unwrap() = keys.map(|k| (k.to_owned(), b"x".to_vec())).into();
        let p = S3Place::new(&remote(&address, "garage", "")).unwrap();
        assert!(p.rename("current/1", "removed/1").is_err());
        let e = p.rename("current/2", "removed/2").unwrap_err();
        assert!(e.to_string().contains("right to delete"), "{e}");
        assert_eq!(trouble(&e), Trouble::Refused);
        assert!(
            p.rename_unless("current/3", "removed/3", &mut || false)
                .is_err()
        );
        let held: Vec<String> = objects.lock().unwrap().keys().cloned().collect();
        assert_eq!(held, ["current/1", "current/2", "current/3", "removed/1"]);
    }

    #[test]
    fn a_folders_removal_stops_between_objects_when_told() {
        let (address, objects) = store(Puts::Refused);
        let keys = ["old/1", "old/2", "old/3", "kept/1"];
        *objects.lock().unwrap() = keys.map(|k| (k.to_owned(), b"x".to_vec())).into();
        let left = || -> Vec<String> { objects.lock().unwrap().keys().cloned().collect() };
        let p = S3Place::new(&remote(&address, "garage", "")).unwrap();
        // Told to stop once the first is gone.
        let e = p
            .remove_all_unless("old", &|| left().len() < 4)
            .unwrap_err();
        assert_eq!(trouble(&e), Trouble::Stopped, "{e}");
        assert_eq!(left(), ["kept/1", "old/2", "old/3"]);
        // The next goes on with what is left.
        p.remove_all("old").unwrap();
        assert_eq!(left(), ["kept/1"]);
    }

    /// A store that refuses every removal with `AccessDenied`, and every other call too
    /// when `key_known` is false, as one does that gives a key it doesn't know that code.
    fn refusing(key_known: bool) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut r = io::BufReader::new(s.unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    match r.read_line(&mut line) {
                        Ok(n) if n > 0 && line != "\r\n" => {}
                        _ => break,
                    }
                }
                let body = "<Error><Code>AccessDenied</Code></Error>";
                let answer = match first.split(' ').next().unwrap() {
                    "HEAD" if key_known => "200 OK\r\nContent-Length: 0".to_owned(),
                    "HEAD" => "403 Forbidden\r\nContent-Length: 0".to_owned(),
                    _ => format!(
                        "403 Forbidden\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    ),
                };
                let end = if answer.ends_with(body) {
                    ""
                } else {
                    "\r\n\r\n"
                };
                let _ = write!(r.get_mut(), "HTTP/1.1 {answer}{end}");
            }
        });
        address
    }

    #[test]
    fn a_removal_refused_with_the_key_is_told_from_one_the_store_wont_allow() {
        let removal = |key_known: bool| {
            let p = S3Place::new(&remote(&refusing(key_known), "garage", "")).unwrap();
            let e = p.remove("voice/1.opus").unwrap_err();
            (
                trouble(&e),
                super::super::sign_in_refused(&e),
                e.to_string(),
            )
        };
        // The object can be read with this key: the removal is what isn't allowed.
        let (t, sign_in, said) = removal(true);
        assert_eq!(
            (t, sign_in),
            (super::super::Trouble::Refused, false),
            "{said}"
        );
        // The key is refused for reading too: it is the sign-in.
        let (t, sign_in, said) = removal(false);
        assert_eq!(
            (t, sign_in),
            (super::super::Trouble::Refused, true),
            "{said}"
        );
        assert!(
            said.contains("AccessDenied") && said.contains("this key"),
            "{said}"
        );
    }

    fn remote(endpoint: &str, region: &str, path: &str) -> Remote {
        Remote::S3 {
            provider: String::new(),
            endpoint: endpoint.into(),
            region: region.into(),
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "a-secret-key".into(),
            bucket: "copies".into(),
            path: path.into(),
            path_style: None,
            ca: None,
        }
    }

    #[test]
    fn no_address_is_amazons_for_the_region() {
        let (s, prefix) = settings(&remote("", "", "")).unwrap();
        assert_eq!(s.endpoint, "https://s3.us-east-1.amazonaws.com");
        assert_eq!(s.region, "us-east-1");
        assert!(!s.path_style);
        assert_eq!(prefix, "");
        let (s, _) = settings(&remote("", "eu-west-1", "")).unwrap();
        assert_eq!(s.endpoint, "https://s3.eu-west-1.amazonaws.com");
        // As the destination says, when it does.
        let mut r = remote("https://s3.lan", "", "");
        assert!(settings(&r).unwrap().0.path_style);
        if let Remote::S3 { path_style, ca, .. } = &mut r {
            *path_style = Some(false);
            *ca = Some("/etc/idn/store-ca.pem".into());
        }
        let (s, _) = settings(&r).unwrap();
        assert!(!s.path_style);
        assert_eq!(s.ca, Some(PathBuf::from("/etc/idn/store-ca.pem")));
    }

    #[test]
    fn an_address_is_used_as_given_with_the_bucket_in_the_path() {
        let (s, prefix) = settings(&remote("http://store:3900/", "garage", "/idn/site/")).unwrap();
        assert_eq!(s.endpoint, "http://store:3900");
        assert_eq!(s.region, "garage");
        assert!(s.path_style);
        assert_eq!(s.bucket, "copies");
        assert_eq!(prefix, "idn/site");
        let (s, _) = settings(&remote("s3.example.com", "x", "")).unwrap();
        assert_eq!(s.endpoint, "https://s3.example.com");
    }

    /// A store that takes the connection and then says nothing is told to be away within the
    /// time set, and no secret is in what is said.
    #[test]
    fn a_silent_store_is_not_reached_within_the_time_set() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = format!("http://{}", l.local_addr().unwrap());
        let p = S3Place::new(&remote(&at, "garage", "idn"))
            .unwrap()
            .reach_within(Duration::from_millis(300));
        let began = Instant::now();
        let e = p.reach("IDN").unwrap_err();
        assert_eq!(trouble(&e), Trouble::NotReached, "{e}");
        assert!(began.elapsed() < Duration::from_secs(20), "not a minute");
        assert!(!e.to_string().contains("a-secret-key"), "{e}");
    }

    #[test]
    fn keys_stand_under_the_destinations_folder() {
        let p = S3Place::new(&remote("http://store:3900", "garage", "idn")).unwrap();
        assert_eq!(p.key("a/b.txt").unwrap(), "idn/a/b.txt");
        assert_eq!(p.under("a"), "idn/a/");
        assert_eq!(p.under(""), "idn/");
        for bad in ["a/../b", "", "a//b", "/a", "a\\b"] {
            assert_eq!(trouble(&p.key(bad).unwrap_err()), Trouble::BadPath, "{bad}");
        }
        assert_eq!(trouble(&p.remove_all("/").unwrap_err()), Trouble::BadPath);
        let top = S3Place::new(&remote("http://store:3900", "garage", "")).unwrap();
        assert_eq!(top.key("a").unwrap(), "a");
        assert_eq!(top.under(""), "");
        // Its secret key is never shown.
        assert!(!format!("{p:?}").contains("a-secret-key"));
    }
}
