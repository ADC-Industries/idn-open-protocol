//! Listings: objects, folders and the uploads not ended, page after page, each held to a
//! [`ListMost`], and the store's answers read.

use super::*;
use crate::headers::bare_etag;
use crate::xml::{block, unescape};
use idn_common::epoch::rfc3339;
use std::sync::atomic::Ordering;
use std::time::Instant;

/// How far a listing of many pages is, held to a [`ListMost`].
struct Listing<'a> {
    client: &'a Client,
    began: Instant,
    pages: u32,
    empty: u32,
    entries: u64,
    name_bytes: u64,
}

impl Listing<'_> {
    /// Asked before each page: an error when the listing is to stop, or took too long.
    fn go_on(&self) -> io::Result<()> {
        go_on(!self.client.stop.load(Ordering::Relaxed), "listing")?;
        if self.began.elapsed() > self.client.set.listing.time {
            return Err(endless("it took too long"));
        }
        Ok(())
    }

    /// A page came, with `entries` whose names have `name_bytes`; `again`: it says the next
    /// one begins where it began itself.
    fn page(&mut self, entries: usize, name_bytes: usize, again: bool) -> io::Result<()> {
        let most = &self.client.set.listing;
        self.pages = self.pages.saturating_add(1);
        self.empty = if entries == 0 { self.empty + 1 } else { 0 };
        self.entries = self.entries.saturating_add(entries as u64);
        self.name_bytes = self.name_bytes.saturating_add(name_bytes as u64);
        if again {
            return Err(endless("a page says the next one is itself"));
        }
        if self.empty > most.empty_pages {
            return Err(endless("too many empty pages one after the other"));
        }
        if self.pages > most.pages
            || self.entries > most.entries
            || self.name_bytes > most.name_bytes
        {
            return Err(endless("it is longer than one listing may be"));
        }
        Ok(())
    }
}

/// The error for a listing given up because of `why`.
fn endless(why: &str) -> io::Error {
    io::Error::other(format!("object store: the listing was given up: {why}"))
}

impl Client {
    fn listing(&self) -> Listing<'_> {
        Listing {
            client: self,
            began: Instant::now(),
            pages: 0,
            empty: 0,
            entries: 0,
            name_bytes: 0,
        }
    }

    /// One page of the objects whose keys start with `prefix`, in key order: up to `max`
    /// (1000 at most), and the token for the next page when there is more.
    pub fn list_page(
        &self,
        prefix: &str,
        token: Option<&str>,
        max: u32,
    ) -> io::Result<(Vec<Object>, Option<String>)> {
        let page = self.list_request(prefix, token, max, false)?;
        Ok((page.objects, page.next))
    }

    /// One page of a listing, as the store said it; `folders`: with `/` as the delimiter.
    fn list_request(
        &self,
        prefix: &str,
        token: Option<&str>,
        max: u32,
        folders: bool,
    ) -> io::Result<Page> {
        let max = max.clamp(1, 1000).to_string();
        let mut q = vec![("list-type", "2"), ("max-keys", max.as_str())];
        if !prefix.is_empty() {
            q.push(("prefix", prefix));
        }
        if let Some(t) = token {
            q.push(("continuation-token", t));
        }
        if folders {
            q.push(("delimiter", "/"));
        }
        let asked = self.ended_by_stop().send("GET", "", &q, &[], None, 8 << 20);
        let a = Self::ok(asked.map_err(|e| {
            // (Ended by the stop: told as that, not as a store that is away.)
            let stopped = self.stop.load(Ordering::Relaxed);
            go_on(!stopped, "listing").err().unwrap_or(e)
        })?)?;
        let text = String::from_utf8_lossy(&a.body);
        answers(
            &text,
            "ListBucketResult",
            "a bucket's objects (ListObjectsV2)",
        )?;
        let page = parse_list(&text);
        if page.next.is_none() && truncated(&text) {
            return Err(cut_short("a bucket's objects (ListObjectsV2)"));
        }
        Ok(page)
    }

    /// Every object whose key starts with `prefix`, in key order (`limit` at most).
    pub fn list(&self, prefix: &str, limit: usize) -> io::Result<Vec<Object>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        let mut far = self.listing();
        loop {
            far.go_on()?;
            let (page, next) = self.list_page(prefix, token.as_deref(), 1000)?;
            far.page(
                page.len(),
                key_bytes(&page),
                next.is_some() && next == token,
            )?;
            out.extend(page);
            if out.len() >= limit {
                out.truncate(limit);
                return Ok(out);
            }
            match next {
                Some(t) => token = Some(t),
                None => return Ok(out),
            }
        }
    }

    /// Every object whose key starts with `prefix`, in key order, each handed to `each`
    /// as the pages come (none held beyond its page). An error from `each` stops the
    /// listing there and is returned.
    pub fn list_all(
        &self,
        prefix: &str,
        each: &mut dyn FnMut(Object) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut token: Option<String> = None;
        let mut far = self.listing();
        loop {
            far.go_on()?;
            let (page, next) = self.list_page(prefix, token.as_deref(), 1000)?;
            far.page(
                page.len(),
                key_bytes(&page),
                next.is_some() && next == token,
            )?;
            for o in page {
                each(o)?;
            }
            match next {
                Some(t) => token = Some(t),
                None => return Ok(()),
            }
        }
    }

    /// The names of the folders directly under `prefix`, in key order: the next part of
    /// every key under it that has a `/` after it (`a/b/c.opus` under `a` gives `b`).
    /// `prefix` is a folder with or without its trailing `/` (`a/b` and `a/b/` alike);
    /// empty: the bucket's top. Names come without the prefix and without a trailing `/`.
    pub fn list_folders(&self, prefix: &str) -> io::Result<Vec<String>> {
        let under = folder_prefix(prefix);
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        let mut far = self.listing();
        loop {
            far.go_on()?;
            let page = self.list_request(&under, token.as_deref(), 1000, true)?;
            far.page(
                page.folders.len() + page.objects.len(),
                page.folders.iter().map(String::len).sum(),
                page.next.is_some() && page.next == token,
            )?;
            out.extend(page.folders.iter().filter_map(|f| folder_name(&under, f)));
            match page.next {
                Some(t) => token = Some(t),
                None => return Ok(out),
            }
        }
    }

    /// Every upload in parts begun under the keys that start with `prefix` and not ended
    /// ([`Upload`]), each handed to `each` as the pages come. An error from `each` stops the
    /// listing there and is returned. (Some stores list one only when `prefix` is its whole
    /// key; those remove old ones by themselves.)
    pub fn list_uploads(
        &self,
        prefix: &str,
        each: &mut dyn FnMut(Upload) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut after: Option<(String, String)> = None;
        let mut far = self.listing();
        loop {
            far.go_on()?;
            let mut q = vec![("uploads", ""), ("max-uploads", "1000")];
            if !prefix.is_empty() {
                q.push(("prefix", prefix));
            }
            if let Some((key, id)) = &after {
                q.push(("key-marker", key.as_str()));
                if !id.is_empty() {
                    q.push(("upload-id-marker", id.as_str()));
                }
            }
            let a = Self::ok(self.send("GET", "", &q, &[], None, 8 << 20)?)?;
            let text = String::from_utf8_lossy(&a.body);
            answers(&text, "ListMultipartUploadsResult", "the uploads not ended")?;
            let (uploads, next) = parse_uploads(&text);
            if next.is_none() && truncated(&text) {
                return Err(cut_short("the uploads not ended"));
            }
            let names: usize = uploads.iter().map(|u| u.key.len() + u.id.len()).sum();
            far.page(uploads.len(), names, false)?;
            for u in uploads {
                each(u)?;
            }
            // (A page after itself: a store that doesn't take the markers.)
            if next.is_none() || next == after {
                return Ok(());
            }
            after = next;
        }
    }

    /// When the last part of the upload `id` at `key` came, in seconds since 1970 (UTC);
    /// `None` when it has no part yet, or there is no such upload any more. A list of parts
    /// that ends early is an error: the upload would look older than it is.
    pub fn last_part(&self, key: &str, id: &str) -> io::Result<Option<u64>> {
        let mut last = None;
        let mut after: Option<String> = None;
        let mut far = self.listing();
        loop {
            far.go_on()?;
            let mut q = vec![("uploadId", id), ("max-parts", "1000")];
            if let Some(n) = &after {
                q.push(("part-number-marker", n.as_str()));
            }
            let a = self.send("GET", key, &q, &[], None, 8 << 20)?;
            if a.status == 404 {
                return Ok(None);
            }
            let a = Self::ok(a)?;
            let text = String::from_utf8_lossy(&a.body);
            answers(&text, "ListPartsResult", "an upload's parts")?;
            let mut rest: &str = &text;
            let mut parts = 0;
            while let Some((item, more)) = block(rest, "Part") {
                last = last.max(tag(item, "LastModified").and_then(rfc3339));
                rest = more;
                parts += 1;
            }
            far.page(parts, 0, false)?;
            if !truncated(&text) {
                return Ok(last);
            }
            let next = tag(&text, "NextPartNumberMarker").map(|n| n.trim().to_owned());
            // (A page after itself: a store that doesn't take the marker.)
            if next.is_none() || next == after {
                return Err(cut_short("an upload's parts"));
            }
            after = next;
        }
    }
}

/// A page of `ListObjectsV2`'s answer.
pub(super) fn parse_list(text: &str) -> Page {
    let mut page = Page::default();
    let mut rest = text;
    while let Some((item, after)) = block(rest, "Contents") {
        if let (Some(key), Some(size)) = (tag(item, "Key"), tag(item, "Size")) {
            page.objects.push(Object {
                key: unescape(key),
                size: size.trim().parse().unwrap_or(0),
                modified: tag(item, "LastModified").and_then(rfc3339),
                etag: tag(item, "ETag")
                    .map(|e| bare_etag(&unescape(e)))
                    .unwrap_or_default(),
            });
        }
        rest = after;
    }
    let mut rest = text;
    while let Some((item, after)) = block(rest, "CommonPrefixes") {
        let mut inner = item;
        while let Some((p, next)) = block(inner, "Prefix") {
            page.folders.push(unescape(p));
            inner = next;
        }
        rest = after;
    }
    page.next = truncated(text)
        .then(|| tag(text, "NextContinuationToken").map(unescape))
        .flatten()
        .filter(|t| !t.is_empty());
    page
}

/// Whether the answer `text` is the list asked for, by its outermost element `root` (which may
/// carry attributes): the error names it as `what`. (Another server's page, answered with a
/// `200`, was read as a list of nothing.)
fn answers(text: &str, root: &str, what: &str) -> io::Result<()> {
    if text.contains(&format!("<{root}")) {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "object store: what answered doesn't support listing {what}: is this the address of \
         an S3-compatible store?"
    )))
}

/// The error for a list of `what` that says there is more after it and not where that begins.
fn cut_short(what: &str) -> io::Error {
    io::Error::other(format!(
        "object store: the store doesn't support listing {what}: its answer was cut short, and \
         it didn't say where the rest begins"
    ))
}

/// The bytes of the names of a page's objects.
fn key_bytes(page: &[Object]) -> usize {
    page.iter().map(|o| o.key.len()).sum()
}

/// Whether a listing's answer says there is more after it.
fn truncated(text: &str) -> bool {
    tag(text, "IsTruncated").is_some_and(|t| t.trim() == "true")
}

/// A page of `ListMultipartUploads`'s answer: the uploads, and the key and the id the next
/// page starts after, when there is more.
fn parse_uploads(text: &str) -> (Vec<Upload>, Option<(String, String)>) {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some((item, after)) = block(rest, "Upload") {
        if let (Some(key), Some(id)) = (tag(item, "Key"), tag(item, "UploadId")) {
            out.push(Upload {
                key: unescape(key),
                id: unescape(id),
                started: tag(item, "Initiated").and_then(rfc3339),
            });
        }
        rest = after;
    }
    let next = truncated(text)
        .then(|| {
            let id = tag(text, "NextUploadIdMarker").unwrap_or_default();
            Some((unescape(tag(text, "NextKeyMarker")?), unescape(id)))
        })
        .flatten();
    (out, next)
}

/// The prefix a folder's listing asks for: `prefix` with a trailing `/` (none for the
/// bucket's top).
pub(super) fn folder_prefix(prefix: &str) -> String {
    if prefix.is_empty() || prefix.ends_with('/') {
        prefix.to_owned()
    } else {
        format!("{prefix}/")
    }
}

/// A folder's name from a common prefix (`a/b/` under `a/` is `b`); `None` for one not
/// under `under`, or an empty name.
pub(super) fn folder_name(under: &str, common: &str) -> Option<String> {
    let name = common.strip_prefix(under)?;
    let name = name.strip_suffix('/').unwrap_or(name);
    (!name.is_empty()).then(|| name.to_owned())
}
