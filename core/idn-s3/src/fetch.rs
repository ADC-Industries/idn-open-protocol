//! Objects read: whole, in ranges, as they come, and into a file.

use super::*;
use idn_web::httpc::STEP;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

impl Client {
    /// The object at `key`, whole (up to [`GET_MAX`]); `None` when there is none.
    pub fn get(&self, key: &str) -> io::Result<Option<Vec<u8>>> {
        let a = self.send("GET", key, &[], &[], None, GET_MAX)?;
        if a.status == 404 {
            return Ok(None);
        }
        Self::ok(a).map(|a| Some(a.body))
    }

    /// Up to `len` bytes of the object at `key` from `start`, and the object's whole
    /// size; `None` when there is no such object. A `start` at or past the end gives no
    /// bytes.
    pub fn get_range(&self, key: &str, start: u64, len: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        if len == 0 {
            return Ok(self.head(key)?.map(|size| (Vec::new(), size)));
        }
        let len = len.min(GET_MAX as u64);
        let range = format!("bytes={start}-{}", start + len - 1);
        let a = self.send("GET", key, &[], &[("range", &range)], None, GET_MAX)?;
        match a.status {
            404 => Ok(None),
            // (Past the end: the store says the size in `Content-Range: bytes */N`.)
            416 => {
                let size = a
                    .header("content-range")
                    .and_then(|r| r.rsplit('/').next())
                    .and_then(|n| n.trim().parse().ok());
                match size {
                    Some(size) => Ok(Some((Vec::new(), size))),
                    None => Ok(self.head(key)?.map(|size| (Vec::new(), size))),
                }
            }
            206 => {
                let size = a
                    .header("content-range")
                    .and_then(|r| r.rsplit('/').next())
                    .and_then(|n| n.trim().parse().ok())
                    .ok_or_else(|| bad("the store's answer names no size for a range"))?;
                Ok(Some((a.body, size)))
            }
            // (A store that ignores ranges sends the whole object.)
            200 => {
                let size = a.body.len() as u64;
                let from = start.min(size) as usize;
                let to = (start + len).min(size) as usize;
                Ok(Some((a.body[from..to].to_vec(), size)))
            }
            _ => Err(Self::refused(&a)),
        }
    }

    /// Reads the object at `key` as it comes, each piece handed to `sink` in turn (up to
    /// 64 KiB at a time; the object is never held whole, whatever its size): the bytes
    /// read, or `None` when there is no such object (`sink` never called). An error from
    /// `sink` stops the read there and is returned as it is; a read cut short is an error
    /// (of kind `UnexpectedEof` when the connection ended early), after `sink` has had
    /// what came.
    pub fn get_stream(
        &self,
        key: &str,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<Option<u64>> {
        let a = self.open("GET", key, &[], &[], None, &mut |_| Ok(()))?;
        if a.status == 404 {
            return Ok(None);
        }
        if !(200..300).contains(&a.status) {
            return Err(Self::refused(&a.small(1 << 16).map_err(ctx)?));
        }
        let mut body = a.body;
        let mut buf = vec![0u8; STEP];
        let mut got = 0u64;
        loop {
            let n = match body.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(ctx(e)),
            };
            sink(&buf[..n])?;
            got += n as u64;
        }
        Ok(Some(got))
    }

    /// Fetches the object at `key` into the file at `path`, as it comes: `false` when
    /// there is no such object (nothing is written). It is written beside `path` as
    /// `NAME.part` and moved into place when whole, so a reader never sees half of it; a
    /// `.part` left by an earlier try is carried on from where it stopped. An object
    /// replaced while it is fetched is an error, and its `.part` is removed.
    ///
    /// `progress` is told the bytes in the file so far and the object's size, on this
    /// thread, as the bytes come: at least once for every 128 KiB (about every 64 KiB).
    /// A caller that waits inside it slows the fetch down by as much. Returning `false`
    /// stops the fetch: an error of kind `Interrupted`, the `.part` kept to carry on from.
    pub fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let Some(head) = self.head_object(key)? else {
            return Ok(false);
        };
        let size = head.size;
        let mut name = path
            .file_name()
            .ok_or_else(|| bad("the file to write has no name"))?
            .to_os_string();
        name.push(".part");
        let part = path.with_file_name(name);
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&part)?;
        let mut done = out.metadata()?.len();
        if done > size {
            out.set_len(0)?;
            done = 0;
        }
        out.seek(SeekFrom::Start(done))?;
        let changed = |out: File| {
            // (Replaced meanwhile: what was fetched is of another object.)
            drop(out);
            let _ = std::fs::remove_file(&part);
            io::Error::other("object store: the object changed while it was fetched")
        };
        if done < size {
            let range = format!("bytes={done}-");
            let quoted = format!("\"{}\"", head.etag);
            let mut extra = vec![("range", range.as_str())];
            if !head.etag.is_empty() {
                extra.push(("if-match", quoted.as_str()));
            }
            let mut a = self.open("GET", key, &[], &extra, None, &mut |_| Ok(()))?;
            match a.status {
                404 => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "object store: the object went while it was fetched",
                    ));
                }
                412 | 416 => return Err(changed(out)),
                206 => {
                    let total = a
                        .header("content-range")
                        .and_then(|r| r.rsplit('/').next())
                        .and_then(|n| n.trim().parse::<u64>().ok());
                    if total != Some(size) {
                        return Err(changed(out));
                    }
                }
                // (A store that ignores ranges sends the whole object: what is already
                // here is passed over.)
                200 => {
                    let length = a
                        .header("content-length")
                        .and_then(|n| n.trim().parse::<u64>().ok());
                    if length.is_some_and(|l| l != size) {
                        return Err(changed(out));
                    }
                    let skipped = io::copy(&mut Read::take(&mut a.body, done), &mut io::sink())
                        .map_err(ctx)?;
                    if skipped != done {
                        return Err(changed(out));
                    }
                }
                _ => return Err(Self::refused(&a.small(1 << 16).map_err(ctx)?)),
            }
            let mut body = a.body;
            let mut buf = vec![0u8; STEP];
            let mut unreported = 0usize;
            loop {
                let n = match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        // (What came is kept, to carry on from.)
                        let _ = out.sync_data();
                        return Err(ctx(e));
                    }
                };
                if done + n as u64 > size {
                    return Err(changed(out));
                }
                out.write_all(&buf[..n])?;
                done += n as u64;
                unreported += n;
                if unreported >= STEP || done == size {
                    unreported = 0;
                    if !progress(done, size) {
                        out.sync_data()?;
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "object store: the fetch was stopped",
                        ));
                    }
                }
            }
            if done != size {
                let _ = out.sync_data();
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "object store: the object's bytes ended early",
                ));
            }
        }
        out.sync_all()?;
        drop(out);
        std::fs::rename(&part, path)?;
        Ok(true)
    }
}
