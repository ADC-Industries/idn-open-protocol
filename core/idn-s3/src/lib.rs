//! A small client for S3-compatible object stores (AWS S3, Garage, MinIO, Backblaze B2,
//! Cloudflare R2): objects put, read whole or in ranges, deleted and listed, and large
//! files sent in parts and fetched in ranges, so nothing large is ever held in memory.
//!
//! Requests are signed with AWS Signature Version 4 and carry the payload's SHA-256;
//! none of the newer checksum headers are sent (some stores refuse them). Blocking: one
//! request, one connection; call it from a thread that may wait.
//!
//! ```no_run
//! # fn main() -> std::io::Result<()> {
//! let store = idn_s3::Client::new(idn_s3::Settings {
//!     endpoint: "https://s3.example.com".into(),
//!     region: "garage".into(),
//!     bucket: "recordings".into(),
//!     access_key: "…".into(),
//!     secret_key: "…".into(),
//!     ..Default::default()
//! })?;
//! store.put("site/2026-01-02/clip.opus", b"OggS", "audio/ogg")?;
//! let back = store.get("site/2026-01-02/clip.opus")?;
//! # let _ = back; Ok(())
//! # }
//! ```

mod sign;

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Where a store is and how it is signed in to.
#[derive(Clone)]
pub struct Settings {
    /// The store's address: `https://s3.eu-west-1.amazonaws.com`, `http://garage:3900`.
    pub endpoint: String,
    /// The region requests are signed for (`us-east-1`; Garage: `garage` unless set
    /// otherwise there).
    pub region: String,
    pub bucket: String,
    pub access_key: String,
    pub secret_key: String,
    /// The bucket in the path (`endpoint/bucket/key`), as Garage and MinIO take it; off:
    /// in the host name (`bucket.endpoint/key`), as AWS prefers.
    pub path_style: bool,
    /// A PEM file of an authority to trust for the endpoint beside the web's own.
    pub ca: Option<PathBuf>,
    /// How long one request may take.
    pub timeout: Duration,
    /// The size of a part when a file is sent in parts, in MiB (5 at least, a store's
    /// rule; at most 64).
    pub part_mb: u32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            endpoint: String::new(),
            region: "us-east-1".into(),
            bucket: String::new(),
            access_key: String::new(),
            secret_key: String::new(),
            path_style: true,
            ca: None,
            timeout: Duration::from_secs(60),
            part_mb: 8,
        }
    }
}

/// (The secret key is never shown.)
impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Settings")
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("access_key", &self.access_key)
            .field("secret_key", &"…")
            .field("path_style", &self.path_style)
            .field("ca", &self.ca)
            .field("timeout", &self.timeout)
            .field("part_mb", &self.part_mb)
            .finish()
    }
}

/// An object as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub key: String,
    pub size: u64,
}

/// A store's refusal: its HTTP status and, when it said one, its error code
/// (`NoSuchBucket`, `AccessDenied`, `SignatureDoesNotMatch`…). Carried inside the
/// `io::Error` of a failed call ([`refusal`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub code: Option<String>,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(c) => write!(f, "the object store answered {} ({c})", self.status),
            None => write!(f, "the object store answered {}", self.status),
        }
    }
}

impl std::error::Error for Refusal {}

/// The store's refusal inside a failed call's error, when that is what failed it (a
/// connection that failed is none).
pub fn refusal(e: &io::Error) -> Option<&Refusal> {
    e.get_ref()
        .and_then(|inner| inner.downcast_ref::<Refusal>())
}

fn bad(m: impl fmt::Display) -> io::Error {
    idn_common::err::invalid_input(format!("object store: {m}"))
}

/// The most one whole-object read gives ([`Client::get`]); larger objects are read in
/// ranges ([`Client::get_range`], [`Client::get_to_file`]).
pub const GET_MAX: usize = 64 << 20;

/// The size of a range when a file is fetched in ranges.
const RANGE: u64 = 8 << 20;

/// A client for one bucket.
#[derive(Clone)]
pub struct Client {
    set: Settings,
    /// `https://host[:port]` with the bucket in the host name when not path-style.
    base: String,
    /// The `Host` header's value, as it is sent and signed.
    host: String,
    /// The path before a key: `/bucket/` (path-style) or `/`.
    root: String,
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").field("set", &self.set).finish()
    }
}

impl Client {
    /// A client for `set`'s bucket. Checks the settings only: nothing is asked of the
    /// store ([`Client::check`] does).
    pub fn new(set: Settings) -> io::Result<Client> {
        let (scheme, rest) = if let Some(r) = set.endpoint.strip_prefix("https://") {
            ("https", r)
        } else if let Some(r) = set.endpoint.strip_prefix("http://") {
            ("http", r)
        } else {
            return Err(bad(
                "endpoint: an address starting with https:// or http://",
            ));
        };
        let authority = rest.trim_end_matches('/');
        if authority.is_empty()
            || authority.contains(['/', '?', '#', ' ', '@'])
            || authority.chars().any(char::is_control)
        {
            return Err(bad(
                "endpoint: only the store's address, with no path (the bucket is its own setting)",
            ));
        }
        let name_ok = |s: &str| {
            !s.is_empty()
                && s.len() <= 63
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-.".contains(&b))
        };
        if !name_ok(&set.bucket) {
            return Err(bad(
                "bucket: 1 to 63 lower-case letters, digits, hyphens or dots",
            ));
        }
        if set.access_key.trim().is_empty() || set.secret_key.is_empty() {
            return Err(bad("access_key and secret_key: both are needed"));
        }
        if set.region.trim().is_empty() || set.region.chars().any(|c| c.is_whitespace()) {
            return Err(bad("region: a name such as us-east-1"));
        }
        if !(5..=64).contains(&set.part_mb) {
            return Err(bad("part_mb: 5 to 64"));
        }
        if set.timeout < Duration::from_secs(1) {
            return Err(bad("timeout: a second at least"));
        }
        let tls = match &set.ca {
            Some(file) if scheme == "https" => {
                let pem = std::fs::read(file).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("object store: ca {}: {e}", file.display()),
                    )
                })?;
                Some(Arc::new(idn_web::httpc::client_config_with_ca(&pem)?))
            }
            _ => None,
        };
        let (host, root) = if set.path_style {
            (authority.to_owned(), format!("/{}/", set.bucket))
        } else {
            (format!("{}.{authority}", set.bucket), "/".to_owned())
        };
        Ok(Client {
            base: format!("{scheme}://{host}"),
            host,
            root,
            tls,
            set,
        })
    }

    /// The settings it was made with.
    pub fn settings(&self) -> &Settings {
        &self.set
    }

    /// Asks the store whether the bucket is there and the keys may list it: an error
    /// that says what is wrong (no such bucket, keys refused, the address unreachable).
    pub fn check(&self) -> io::Result<()> {
        self.list_page("", None, 1).map(|_| ())
    }

    /// Makes the bucket when it isn't there yet (one that is, is no error).
    pub fn create_bucket(&self) -> io::Result<()> {
        let a = self.send("PUT", "", &[], &[], Some(&[]), 1 << 20)?;
        if a.status == 409 {
            return Ok(());
        }
        Self::ok(a).map(|_| ())
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    /// One signed request: the answer, whatever its status.
    fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<idn_web::httpc::Answer> {
        if key.chars().any(char::is_control) {
            return Err(bad("a key can't hold control characters"));
        }
        let path = format!("{}{}", self.root, sign::encode(key, true));
        let query = sign::query(query);
        let payload_hash = sign::sha256_hex(body.unwrap_or_default());
        let unix = Self::now();
        let (_, time) = sign::stamps(unix);
        let mut signed: Vec<(&str, &str)> = vec![
            ("host", &self.host),
            ("x-amz-content-sha256", &payload_hash),
            ("x-amz-date", &time),
        ];
        signed.extend_from_slice(extra);
        let authorization = sign::Signer {
            access_key: self.set.access_key.trim(),
            secret_key: &self.set.secret_key,
            region: self.set.region.trim(),
        }
        .authorization(method, &path, &query, &signed, &payload_hash, unix);
        // (`Host` is the client's own to send: it is the address's.)
        let mut headers: Vec<(String, String)> = signed
            .iter()
            .filter(|(k, _)| *k != "host")
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        headers.push(("Authorization".into(), authorization));
        let url = if query.is_empty() {
            format!("{}{path}", self.base)
        } else {
            format!("{}{path}?{query}", self.base)
        };
        idn_web::httpc::request_full(
            method,
            &url,
            &headers,
            body,
            self.tls.as_ref(),
            self.set.timeout,
            limit,
        )
        .map_err(|e| io::Error::new(e.kind(), format!("object store: {e}")))
    }

    /// The error for an answer that isn't a success.
    fn refused(a: &idn_web::httpc::Answer) -> io::Error {
        let text = String::from_utf8_lossy(&a.body);
        let code = tag(&text, "Code").map(|c| c.chars().take(64).collect::<String>());
        let kind = match a.status {
            401 | 403 => io::ErrorKind::PermissionDenied,
            404 => io::ErrorKind::NotFound,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(
            kind,
            Refusal {
                status: a.status,
                code,
            },
        )
    }

    fn ok(a: idn_web::httpc::Answer) -> io::Result<idn_web::httpc::Answer> {
        if (200..300).contains(&a.status) {
            Ok(a)
        } else {
            Err(Self::refused(&a))
        }
    }

    /// Puts `body` at `key` (replacing what was there), in one request: for what fits in
    /// memory. A file goes with [`Client::put_file`].
    pub fn put(&self, key: &str, body: &[u8], content_type: &str) -> io::Result<()> {
        let extra: &[(&str, &str)] = if content_type.is_empty() {
            &[]
        } else {
            &[("content-type", content_type)]
        };
        Self::ok(self.send("PUT", key, &[], extra, Some(body), 1 << 20)?).map(|_| ())
    }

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

    /// The size of the object at `key`; `None` when there is none.
    pub fn head(&self, key: &str) -> io::Result<Option<u64>> {
        let a = self.send("HEAD", key, &[], &[], None, 1 << 16)?;
        if a.status == 404 {
            return Ok(None);
        }
        let a = Self::ok(a)?;
        a.header("content-length")
            .and_then(|n| n.parse().ok())
            .map(Some)
            .ok_or_else(|| bad("the store's answer names no size"))
    }

    /// Deletes the object at `key`; one that isn't there is no error. In a bucket that
    /// keeps versions this only hides the object, and a locked one is refused: both are
    /// the bucket owner's choice.
    pub fn delete(&self, key: &str) -> io::Result<()> {
        let a = self.send("DELETE", key, &[], &[], None, 1 << 20)?;
        if a.status == 404 {
            return Ok(());
        }
        Self::ok(a).map(|_| ())
    }

    /// One page of the objects whose keys start with `prefix`, in key order: up to `max`
    /// (1000 at most), and the token for the next page when there is more.
    pub fn list_page(
        &self,
        prefix: &str,
        token: Option<&str>,
        max: u32,
    ) -> io::Result<(Vec<Object>, Option<String>)> {
        let max = max.clamp(1, 1000).to_string();
        let mut q = vec![("list-type", "2"), ("max-keys", max.as_str())];
        if !prefix.is_empty() {
            q.push(("prefix", prefix));
        }
        if let Some(t) = token {
            q.push(("continuation-token", t));
        }
        let a = Self::ok(self.send("GET", "", &q, &[], None, 8 << 20)?)?;
        let text = String::from_utf8_lossy(&a.body);
        let mut out = Vec::new();
        let mut rest: &str = &text;
        while let Some((item, after)) = block(rest, "Contents") {
            if let (Some(key), Some(size)) = (tag(item, "Key"), tag(item, "Size")) {
                out.push(Object {
                    key: unescape(key),
                    size: size.trim().parse().unwrap_or(0),
                });
            }
            rest = after;
        }
        let more = tag(&text, "IsTruncated").is_some_and(|t| t.trim() == "true");
        let next = more
            .then(|| tag(&text, "NextContinuationToken").map(unescape))
            .flatten();
        Ok((out, next))
    }

    /// Every object whose key starts with `prefix`, in key order (`limit` at most).
    pub fn list(&self, prefix: &str, limit: usize) -> io::Result<Vec<Object>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let (page, next) = self.list_page(prefix, token.as_deref(), 1000)?;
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

    /// Puts the file at `path` at `key`: in one request when it is no larger than a part
    /// ([`Settings::part_mb`]), else in parts, each read and sent in turn (an upload that
    /// fails is withdrawn, so no parts are left to pay for). `progress` is told the bytes
    /// sent so far and the file's size; returning `false` stops the upload (an error of
    /// kind `Interrupted`).
    pub fn put_file(
        &self,
        key: &str,
        path: &Path,
        content_type: &str,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let part = u64::from(self.set.part_mb) << 20;
        if size <= part {
            let mut body = Vec::with_capacity(size as usize);
            file.read_to_end(&mut body)?;
            self.put(key, &body, content_type)?;
            progress(size, size);
            return Ok(());
        }
        if size.div_ceil(part) > 10_000 {
            return Err(bad("the file needs more than 10,000 parts: raise part_mb"));
        }
        let extra: &[(&str, &str)] = if content_type.is_empty() {
            &[]
        } else {
            &[("content-type", content_type)]
        };
        let a = Self::ok(self.send("POST", key, &[("uploads", "")], extra, Some(&[]), 1 << 20)?)?;
        let id = tag(&String::from_utf8_lossy(&a.body), "UploadId")
            .map(unescape)
            .ok_or_else(|| bad("the store's answer names no upload"))?;
        let sent = self.send_parts(key, &id, &mut file, size, part, progress);
        if sent.is_err() {
            // (Its parts would be kept, and charged for, until withdrawn.)
            let _ = self.send("DELETE", key, &[("uploadId", &id)], &[], None, 1 << 20);
        }
        sent
    }

    fn send_parts(
        &self,
        key: &str,
        id: &str,
        file: &mut File,
        size: u64,
        part: u64,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let mut tags: Vec<String> = Vec::new();
        let mut buf = vec![0u8; part as usize];
        let mut done = 0u64;
        while done < size {
            let n = (size - done).min(part) as usize;
            file.read_exact(&mut buf[..n])?;
            let number = (tags.len() + 1).to_string();
            let q = [("partNumber", number.as_str()), ("uploadId", id)];
            let a = Self::ok(self.send("PUT", key, &q, &[], Some(&buf[..n]), 1 << 20)?)?;
            let etag = a
                .header("etag")
                .ok_or_else(|| bad("the store's answer names no tag for a part"))?;
            tags.push(etag.to_owned());
            done += n as u64;
            if !progress(done, size) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "object store: the upload was stopped",
                ));
            }
        }
        let mut xml = String::from("<CompleteMultipartUpload>");
        for (i, t) in tags.iter().enumerate() {
            xml.push_str(&format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>",
                i + 1,
                escape(t)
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
        // (A store may answer 200 and say the failure in the body.)
        let text = String::from_utf8_lossy(&a.body);
        if text.contains("<Error>") {
            return Err(io::Error::other(Refusal {
                status: a.status,
                code: tag(&text, "Code").map(str::to_owned),
            }));
        }
        Ok(())
    }

    /// Fetches the object at `key` into the file at `path`, in ranges: `false` when there
    /// is no such object (nothing is written). It is written beside `path` as
    /// `NAME.part` and moved into place when whole, so a reader never sees half of it; a
    /// `.part` left by an earlier try is carried on from where it stopped. `progress` as
    /// for [`Client::put_file`].
    pub fn get_to_file(
        &self,
        key: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let Some(size) = self.head(key)? else {
            return Ok(false);
        };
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
        while done < size {
            let Some((bytes, now_size)) = self.get_range(key, done, RANGE)? else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "object store: the object went while it was fetched",
                ));
            };
            if now_size != size || bytes.is_empty() {
                // (Replaced meanwhile: what was fetched is of another object.)
                drop(out);
                let _ = std::fs::remove_file(&part);
                return Err(io::Error::other(
                    "object store: the object changed while it was fetched",
                ));
            }
            out.write_all(&bytes)?;
            done += bytes.len() as u64;
            if !progress(done, size) {
                out.sync_data()?;
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "object store: the fetch was stopped",
                ));
            }
        }
        out.sync_all()?;
        drop(out);
        std::fs::rename(&part, path)?;
        Ok(true)
    }
}

/// The text of the first `<name>…</name>` in `xml`.
fn tag<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    block(xml, name).map(|(inner, _)| inner)
}

/// The text of the first `<name>…</name>` in `xml`, and what follows it.
fn block<'a>(xml: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = xml.find(&open)? + open.len();
    let end = start + xml[start..].find(&close)?;
    Some((&xml[start..end], &xml[end + close.len()..]))
}

fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests;
