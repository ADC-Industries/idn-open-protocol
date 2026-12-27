//! An upload in parts: begun, its parts sent (each tried again a few times), ended or
//! withdrawn.

use super::*;
use crate::xml::{escape, unescape};
use idn_common::backoff::Backoff;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::time::Instant;

/// How often one part of a large object is sent, or copied, before the whole is given up.
const PART_TRIES: u32 = 5;
/// The wait before a part is sent again; each after it is twice as long, up to
/// [`PART_WAIT_MOST`].
const PART_WAIT: Duration = Duration::from_secs(1);
const PART_WAIT_MOST: Duration = Duration::from_secs(16);

/// Whether what failed with `e` may work a moment later as it is: the store is busy or
/// failing, or the connection broke. Not what it refused, nor a stop.
pub(super) fn passing(e: &io::Error) -> bool {
    const CODES: &[&str] = &[
        "RequestTimeout",
        "InternalError",
        "SlowDown",
        "ServiceUnavailable",
    ];
    if let Some(r) = refusal(e) {
        return matches!(r.status, 408 | 429 | 500..)
            || r.code.as_deref().is_some_and(|c| CODES.contains(&c));
    }
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
    )
}

/// The tries of one part. (One part that failed threw away all sent before it: a file of
/// many hours never arrived over a line that broke now and then.)
pub(super) struct Tries {
    left: u32,
    waits: Backoff,
}

impl Tries {
    pub(super) fn new() -> Tries {
        Tries {
            left: PART_TRIES,
            waits: Backoff::new(PART_WAIT, PART_WAIT_MOST),
        }
    }

    /// After the failure `e`: waited until the next try, `go_on` asked meanwhile (its error
    /// ends the wait and is returned), or `e` when there is to be none.
    pub(super) fn again(
        &mut self,
        e: io::Error,
        go_on: &mut dyn FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        const STEP: Duration = Duration::from_millis(100);
        self.left = self.left.saturating_sub(1);
        if self.left == 0 || !passing(&e) {
            return Err(e);
        }
        let end = Instant::now() + self.waits.next();
        loop {
            go_on()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(STEP));
        }
    }
}

impl Client {
    /// Starts an upload in parts at `key` (`extra`: its type and metadata): its id.
    pub(super) fn start_upload(&self, key: &str, extra: &[(&str, &str)]) -> io::Result<String> {
        let a = Self::ok(self.send("POST", key, &[("uploads", "")], extra, Some(&[]), 1 << 20)?)?;
        tag(&String::from_utf8_lossy(&a.body), "UploadId")
            .map(unescape)
            .ok_or_else(|| bad("the store's answer names no upload"))
    }

    /// Withdraws the upload in parts `id` at `key` (its parts would be kept, and charged
    /// for, until then); one that is no more is no error. An object at `key` stays as it is.
    pub fn abort_upload(&self, key: &str, id: &str) -> io::Result<()> {
        let a = self.send("DELETE", key, &[("uploadId", id)], &[], None, 1 << 20)?;
        if a.status == 404 {
            return Ok(());
        }
        Self::ok(a).map(|_| ())
    }

    /// The parts of `to` that aren't `sent` yet, each read from `file` and sent, and put to
    /// those that are as the store takes it.
    pub(super) fn send_parts(
        &self,
        to: &InParts<'_>,
        file: &mut File,
        sent: &mut Vec<Part>,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let InParts {
            key,
            id,
            size,
            part,
            sums,
        } = *to;
        let mut buf = vec![0u8; part as usize];
        let mut done = (sent.len() as u64 * part).min(size);
        file.seek(SeekFrom::Start(done))?;
        while done < size {
            let n = (size - done).min(part) as usize;
            file.read_exact(&mut buf[..n])?;
            let number = (sent.len() + 1).to_string();
            let q = [("partNumber", number.as_str()), ("uploadId", id)];
            let sum = sums.then(|| sign::sha256_base64(&buf[..n]));
            let extra: Vec<(&str, &str)> = sum.iter().map(|s| (CHECKSUM, s.as_str())).collect();
            let mut tries = Tries::new();
            // (The same number again takes the place of what came of the part before.)
            let a = loop {
                let mut moved = done;
                let sent = self
                    .open("PUT", key, &q, &extra, Some(&buf[..n]), &mut |m| {
                        moved += m as u64;
                        go_on(progress(moved, size), "upload")
                    })
                    .and_then(|a| a.small(1 << 20).map_err(ctx))
                    .and_then(Self::ok);
                match sent {
                    Ok(a) => break a,
                    // (Told what is there: the bytes of the try that failed don't count.)
                    Err(e) => tries.again(e, &mut || go_on(progress(done, size), "upload"))?,
                }
            };
            let etag = a
                .header("etag")
                .ok_or_else(|| bad("the store's answer names no tag for a part"))?
                .to_owned();
            sent.push(Part { etag, sum });
            done += n as u64;
        }
        Ok(())
    }

    /// Ends an upload in parts: the object is whole at `key`.
    pub(super) fn finish_upload(&self, key: &str, id: &str, parts: &[Part]) -> io::Result<()> {
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (i, p) in parts.iter().enumerate() {
            let sum = p.sum.as_ref().map_or_else(String::new, |s| {
                format!("<ChecksumSHA256>{}</ChecksumSHA256>", escape(s))
            });
            xml.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag>{sum}</Part>",
                i + 1,
                escape(&p.etag)
            ));
        }
        xml.push_str("</CompleteMultipartUpload>");
        let a = Self::ok(self.send(
            "POST",
            key,
            &[("uploadId", id)],
            &[],
            Some(xml.as_bytes()),
            1 << 20,
        )?)?;
        Self::no_error_in(&a)
    }
}

/// The size of each part when an object of `size` bytes is sent or copied in parts: `part_mb`
/// MiB, or more (whole MiB) when that would need more than 10,000 parts.
pub(super) fn part_size(part_mb: u32, size: u64) -> u64 {
    (u64::from(part_mb) << 20).max(size.div_ceil(10_000).next_multiple_of(1 << 20))
}
