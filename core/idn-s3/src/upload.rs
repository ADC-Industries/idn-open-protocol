//! Files put: in one request or in parts, with their SHA-256 noted or given for the store to
//! check, and gone on with after a stop.

use super::*;
use crate::parts::{part_size, passing};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::Ordering;

/// The largest object a store takes in parts.
const OBJECT_MAX: u64 = 5 << 40;

impl Begun {
    /// The bytes the store has of it.
    pub fn sent(&self) -> u64 {
        (self.parts.len() as u64 * self.part).min(self.size)
    }
}

impl Client {
    /// Puts the file at `path` at `key`: in one request when it is no larger than a part
    /// ([`Settings::part_mb`], larger when the file would need more than 10,000 of them),
    /// else in parts, each read and sent in turn, one that fails on the way or finds the store
    /// busy sent again a few times (an upload that fails is withdrawn, so no parts are left to
    /// pay for). One part is held in memory at a time.
    ///
    /// `progress` is told the bytes sent so far and the file's size, on this thread, as
    /// the bytes go: after every 64 KiB sent, and once more for an empty file. A caller
    /// that waits inside it slows the upload down by as much (the bytes since its last
    /// call, over the time it allows for them, set the pace). A part sent again: the number goes
    /// back to where the part begins, and is told again and again while it waits. Returning
    /// `false` stops the upload: an error of kind `Interrupted`, and nothing is left at `key` from it.
    pub fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.send_file(key, path, content_type, false, progress)
    }

    /// [`Client::put_file`], the content's SHA-256 noted with the object
    /// ([`Head::sha256`]; a copy inside the store keeps it). A file sent in parts is read
    /// once more, before it is sent: `progress` is told 0 bytes meanwhile, and may stop it
    /// there too. One changed since then (its size or its time is another once its last part
    /// went) is an error, and nothing is left at `key` from it: the sum would be of other
    /// content.
    pub fn put_file_with_sum(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        self.send_file(key, path, content_type, true, progress)
    }

    fn send_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        with_sum: bool,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut file = File::open(path)?;
        let first = file.metadata()?;
        let size = first.len();
        let part = part_size(self.set.part_mb, size);
        let sum: String;
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if !content_type.is_empty() {
            extra.push(("content-type", content_type));
        }
        if size <= part {
            let mut body = Vec::with_capacity(size as usize);
            file.read_to_end(&mut body)?;
            if with_sum {
                sum = sign::sha256_hex(&body);
                extra.push((SUM_HEADER, sum.as_str()));
            }
            let size = body.len() as u64;
            let mut done = 0u64;
            let a = self.open("PUT", key, &[], &extra, Some(&body), &mut |n| {
                done += n as u64;
                go_on(progress(done, size), "upload")
            })?;
            Self::ok(a.small(1 << 20).map_err(ctx)?)?;
            if size == 0 {
                progress(0, 0);
            }
            return Ok(());
        }
        if size > OBJECT_MAX {
            return Err(bad("the file is larger than 5 TiB, the most a store takes"));
        }
        if with_sum {
            sum = sign::sha256_of(&mut file, size, &mut || go_on(progress(0, size), "upload"))?;
            file.seek(SeekFrom::Start(0))?;
            extra.push((SUM_HEADER, sum.as_str()));
        }
        let id = self.start_upload(key, &extra)?;
        let to = InParts {
            key,
            id: &id,
            size,
            part,
            sums: false,
        };
        let mut parts = Vec::new();
        let sent = self
            .send_parts(&to, &mut file, &mut parts, progress)
            .and_then(|()| {
                let now = file.metadata()?;
                if with_sum && (now.len() != size || now.modified().ok() != first.modified().ok()) {
                    return Err(io::Error::other(
                        "object store: the file changed while it was sent",
                    ));
                }
                self.finish_upload(key, &id, &parts)
            });
        if sent.is_err() {
            let _ = self.abort_upload(key, &id);
        }
        sent
    }

    /// [`Client::put_file`], the SHA-256 of what is sent given with it for the store to work
    /// out and keep ([`Client::check_file`]); and in parts one that is stopped, or cut off by a
    /// store that doesn't answer, is left in `begun` with the parts the store has: put again,
    /// the same file goes on after them. Whoever doesn't put it again withdraws it
    /// ([`Client::withdraw`]). A store that doesn't take the SHA-256 is asked without, from
    /// then on.
    pub fn put_file_checked(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        begun: &mut Option<Begun>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let sums = !self.no_sums.load(Ordering::Relaxed);
        match self.send_checked(key, path, content_type, sums, begun, progress) {
            Err(e) if sums && sum_not_taken(&e) => {
                self.withdraw(begun);
                self.send_checked(key, path, content_type, false, begun, progress)?;
                self.no_sums.store(true, Ordering::Relaxed);
                Ok(())
            }
            r => r,
        }
    }

    /// The upload left in `begun` withdrawn, as far as the store answers.
    pub fn withdraw(&self, begun: &mut Option<Begun>) {
        if let Some(b) = begun.take() {
            let _ = self.abort_upload(&b.key, &b.id);
        }
    }

    fn send_checked(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        sums: bool,
        begun: &mut Option<Begun>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut file = File::open(path)?;
        let first = file.metadata()?;
        let (size, modified) = (first.len(), first.modified().ok());
        let part = part_size(self.set.part_mb, size);
        // (Of another file, or one changed since: what the store has of it is of no use.)
        let same = begun.as_ref().is_some_and(|b| {
            b.key == key && (b.size, b.modified, b.part, b.sums) == (size, modified, part, sums)
        });
        if !same {
            self.withdraw(begun);
        }
        let sum: String;
        let mut extra: Vec<(&str, &str)> = Vec::new();
        if !content_type.is_empty() {
            extra.push(("content-type", content_type));
        }
        if size <= part {
            let mut body = Vec::with_capacity(size as usize);
            file.read_to_end(&mut body)?;
            if sums {
                sum = sign::sha256_base64(&body);
                extra.push((CHECKSUM, sum.as_str()));
            }
            let size = body.len() as u64;
            let mut done = 0u64;
            let a = self.open("PUT", key, &[], &extra, Some(&body), &mut |n| {
                done += n as u64;
                go_on(progress(done, size), "upload")
            })?;
            Self::ok(a.small(1 << 20).map_err(ctx)?)?;
            if size == 0 {
                progress(0, 0);
            }
            return Ok(());
        }
        if size > OBJECT_MAX {
            return Err(bad("the file is larger than 5 TiB, the most a store takes"));
        }
        let mut b = match begun.take() {
            Some(b) => b,
            None => {
                if sums {
                    extra.push(("x-amz-checksum-algorithm", "SHA256"));
                }
                Begun {
                    key: key.to_owned(),
                    id: self.start_upload(key, &extra)?,
                    size,
                    modified,
                    part,
                    sums,
                    parts: Vec::new(),
                }
            }
        };
        let to = InParts {
            key,
            id: &b.id,
            size,
            part,
            sums,
        };
        let sent = self
            .send_parts(&to, &mut file, &mut b.parts, progress)
            .and_then(|()| {
                let now = file.metadata()?;
                if now.len() != size || now.modified().ok() != modified {
                    return Err(io::Error::other(
                        "object store: the file changed while it was sent",
                    ));
                }
                self.finish_upload(key, &b.id, &b.parts)
            });
        match sent {
            Ok(()) => Ok(()),
            // (Gone in the store meanwhile, or ended by a try whose answer was lost. The one
            // begun instead is the caller's too: stopped, it was left in the store with nobody
            // to go on with it or withdraw it.)
            Err(e) if same && refusal(&e).is_some_and(|r| r.status == 404) => {
                self.send_checked(key, path, content_type, sums, begun, progress)
            }
            Err(e) => {
                let mut left = Some(b);
                if e.kind() == io::ErrorKind::Interrupted || passing(&e) {
                    *begun = left;
                } else {
                    self.withdraw(&mut left);
                }
                Err(e)
            }
        }
    }
}

/// Whether the store refused a request for the SHA-256 given with it ([`CHECKSUM`]) as it
/// seems: one it doesn't know, and not that the bytes that came are others.
fn sum_not_taken(e: &io::Error) -> bool {
    const OTHERS: &[&str] = &[
        "BadDigest",
        "InvalidDigest",
        "XAmzContentSHA256Mismatch",
        "RequestTimeout",
        "EntityTooLarge",
        "EntityTooSmall",
        "InvalidBucketName",
    ];
    refusal(e).is_some_and(|r| {
        matches!(r.status, 400 | 501) && !r.code.as_deref().is_some_and(|c| OTHERS.contains(&c))
    })
}
