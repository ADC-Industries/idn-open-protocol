//! Copies made inside the store: in one request, or in parts.

use super::*;
use crate::parts::{Tries, part_size};
use crate::xml::unescape;

/// The largest object copied in one request ([`Client::copy`]); a larger one is copied in
/// parts. (A store answers a copy once it is made: one of several GiB, which stores take in one
/// request, can need longer than a request may.)
const COPY_MAX: u64 = 512 << 20;

/// The size of a part of a copy inside the store, in MiB. (Nothing of it passes through here:
/// larger than one sent.)
const COPY_PART_MB: u32 = 128;

impl Client {
    /// Copies the object at `from_key` to `to_key` inside the bucket, by the store itself
    /// (nothing passes through here), replacing what was at `to_key`; its type and
    /// metadata go with it. Up to 512 MiB in one request; a larger object in parts of
    /// 128 MiB (larger when that would need more than 10,000), withdrawn when
    /// one fails (tried again a few times when the store is busy or the line broke), and each
    /// copied only while the source is still the object first asked for. No object at `from_key`: an error of kind `NotFound`.
    pub fn copy(&self, from_key: &str, to_key: &str) -> io::Result<()> {
        self.copy_with(from_key, to_key, COPY_MAX, COPY_PART_MB, &mut || false)
    }

    /// [`Client::copy`], given up when `stop` says so (asked before each part of a large
    /// object; the parts copied so far are withdrawn): an error of kind `Interrupted`. A
    /// copy of a large object takes the store minutes, and nothing else ends it.
    pub fn copy_unless(
        &self,
        from_key: &str,
        to_key: &str,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        self.copy_with(from_key, to_key, COPY_MAX, COPY_PART_MB, stop)
    }

    /// [`Client::copy`], in parts of `part_mb` MiB above `single_max` bytes.
    pub(super) fn copy_with(
        &self,
        from_key: &str,
        to_key: &str,
        single_max: u64,
        part_mb: u32,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let Some(a) = self.head_answer(from_key)? else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "object store: there is no object to copy",
            ));
        };
        let head = head_of(&a)?;
        if from_key == to_key {
            return Ok(());
        }
        let source = copy_source(&self.set.bucket, from_key);
        if head.size <= single_max {
            let a = Self::ok(self.send(
                "PUT",
                to_key,
                &[],
                &[("x-amz-copy-source", source.as_str())],
                Some(&[]),
                1 << 20,
            )?)?;
            return Self::no_error_in(&a);
        }
        // (A copy in parts takes none of the source's type and metadata by itself.)
        let carried: Vec<(&str, &str)> = a
            .headers
            .iter()
            .filter(|(k, _)| {
                k.starts_with("x-amz-meta-")
                    || [
                        "content-type",
                        "content-encoding",
                        "content-disposition",
                        "content-language",
                        "cache-control",
                    ]
                    .contains(&k.as_str())
            })
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let id = self.start_upload(to_key, &carried)?;
        let part = part_size(part_mb, head.size);
        let copied = self.copy_parts(&source, to_key, &id, &head, part, stop);
        if copied.is_err() {
            let _ = self.abort_upload(to_key, &id);
        }
        copied
    }

    fn copy_parts(
        &self,
        source: &str,
        to_key: &str,
        id: &str,
        head: &Head,
        part: u64,
        stop: &mut dyn FnMut() -> bool,
    ) -> io::Result<()> {
        let quoted = format!("\"{}\"", head.etag);
        let mut parts: Vec<Part> = Vec::new();
        let mut start = 0u64;
        while start < head.size {
            go_on(!stop(), "copy")?;
            let end = (start + part).min(head.size) - 1;
            let range = format!("bytes={start}-{end}");
            let number = (parts.len() + 1).to_string();
            let q = [("partNumber", number.as_str()), ("uploadId", id)];
            let mut extra = vec![
                ("x-amz-copy-source", source),
                ("x-amz-copy-source-range", range.as_str()),
            ];
            if !head.etag.is_empty() {
                extra.push(("x-amz-copy-source-if-match", quoted.as_str()));
            }
            let mut tries = Tries::new();
            let a = loop {
                let copied = self
                    .send("PUT", to_key, &q, &extra, Some(&[]), 1 << 20)
                    .and_then(Self::ok)
                    .and_then(|a| Self::no_error_in(&a).map(|()| a));
                match copied {
                    Ok(a) => break a,
                    Err(e) => tries.again(e, &mut || go_on(!stop(), "copy"))?,
                }
            };
            let etag = tag(&String::from_utf8_lossy(&a.body), "ETag")
                .map(unescape)
                .ok_or_else(|| bad("the store's answer names no tag for a copied part"))?;
            parts.push(Part { etag, sum: None });
            start = end + 1;
        }
        self.finish_upload(to_key, id, &parts)
    }
}

/// The value of `x-amz-copy-source` for `key` in `bucket`: `/bucket/key`, the key
/// encoded as in a request's path.
pub(super) fn copy_source(bucket: &str, key: &str) -> String {
    format!("/{bucket}/{}", sign::encode(key, true))
}
