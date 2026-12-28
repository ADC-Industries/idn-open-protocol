//! A small client for S3-compatible object stores (AWS S3, Garage, MinIO, Backblaze B2,
//! Cloudflare R2): objects put, read whole, in ranges or as they come, copied, deleted
//! and listed, and large files sent in parts and fetched as they come, so nothing large
//! is ever held in memory.
//!
//! Requests are signed with AWS Signature Version 4 and carry the payload's SHA-256;
//! the newer checksum headers are sent only by [`Client::put_file_checked`], which goes on
//! without them at a store that refuses them. Blocking: call it
//! from a thread that may wait. A few connections are kept for the next requests, for half a
//! minute at most and no longer than the client and its clones.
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

mod check;
mod copy;
mod fetch;
mod headers;
mod listing;
mod parts;
mod sign;
mod upload;
mod xml;

use headers::head_of;
use idn_web::httpc::{self, Answer, Ask, Kept, Opened};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use xml::tag;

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
    /// How long one request may take; for a large object sent or read as it comes, how
    /// long it may go with nothing moving.
    pub timeout: Duration,
    /// The size of a part when a file is sent in parts, in MiB (5 at least, a store's
    /// rule; at most 64).
    pub part_mb: u32,
    /// What one listing is held to.
    pub listing: ListMost,
}

/// The most one listing takes in ([`Settings::listing`]): a store is asked for page after
/// page for as long as it says there are more, and one that says so for ever held the caller,
/// or filled its memory. Past any of them the listing is an error, never a short list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListMost {
    /// Objects (or folders, uploads, parts).
    pub entries: u64,
    /// The bytes of their names.
    pub name_bytes: u64,
    /// Pages.
    pub pages: u32,
    /// Pages with nothing in them, one after the other (some stores give a few, for objects
    /// that were deleted).
    pub empty_pages: u32,
    /// How long it may take in all, what the caller does with each entry included.
    pub time: Duration,
}

impl Default for ListMost {
    fn default() -> ListMost {
        ListMost {
            entries: 2_000_000,
            name_bytes: 256 << 20,
            pages: 20_000,
            empty_pages: 50,
            time: Duration::from_secs(2 * 3600),
        }
    }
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
            listing: ListMost::default(),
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
            .field("listing", &self.listing)
            .finish()
    }
}

/// An object as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Object {
    pub key: String,
    pub size: u64,
    /// When it was last written, in seconds since 1970 (UTC); `None` when the store
    /// didn't say, or said it in a form not understood.
    pub modified: Option<u64>,
    /// Its entity tag as the store says it, without quotes (for an object put in one
    /// request, most stores give its MD5 in hex); empty when the store said none.
    pub etag: String,
}

/// An object's size, time and tag, as asked of the store ([`Client::head_object`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub size: u64,
    /// When it was last written, in seconds since 1970 (UTC); `None` when the store
    /// didn't say, or said it in a form not understood.
    pub modified: Option<u64>,
    /// Its entity tag, without quotes; empty when the store said none.
    pub etag: String,
    /// The SHA-256 (hex) of its content as whoever put it noted it with it
    /// ([`Client::put_file_with_sum`]); `None` when none was noted.
    pub sha256: Option<String>,
}

/// An upload in parts begun and neither ended nor withdrawn ([`Client::list_uploads`]): one
/// on its way, or one whose program ended under it. The store keeps its parts, and charges
/// for them, until it is ended or withdrawn ([`Client::abort_upload`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upload {
    pub key: String,
    pub id: String,
    /// When it began, in seconds since 1970 (UTC); `None` when the store didn't say, or
    /// said it in a form not understood.
    pub started: Option<u64>,
}

/// A store's refusal: its HTTP status and, when it said one, its error code
/// (`NoSuchBucket`, `AccessDenied`, `SignatureDoesNotMatch`…). Carried inside the
/// `io::Error` of a failed call ([`refusal`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    pub code: Option<String>,
    /// The store refuses the key itself, though its code doesn't say so: found by whoever
    /// asked, with a second call the same key must be allowed (a store that answers a key
    /// it doesn't know and a removal it won't allow with one code).
    pub key_refused: bool,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(c) => write!(f, "the object store answered {} ({c})", self.status)?,
            None => write!(f, "the object store answered {}", self.status)?,
        }
        if self.key_refused {
            write!(f, ", and refuses this key for reading too")?;
        }
        Ok(())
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

/// The HTTP client's error, said as the store's.
fn ctx(e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("object store: {e}"))
}

/// The metadata header an object's SHA-256 is noted in ([`Client::put_file_with_sum`]).
const SUM_HEADER: &str = "x-amz-meta-sha256";

/// The header an object's SHA-256 (base64) is given to the store in for it to check and keep,
/// and said in by the store.
const CHECKSUM: &str = "x-amz-checksum-sha256";

/// The most one whole-object read gives ([`Client::get`]); larger objects are read in
/// ranges ([`Client::get_range`], [`Client::get_to_file`]).
pub const GET_MAX: usize = 64 << 20;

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
    /// The TLS settings for an `https` endpoint; `None`: `http`.
    tls: Option<Arc<rustls::ClientConfig>>,
    /// Its connections between requests.
    kept: Kept,
    /// Set by whoever stops its listings ([`Client::stopped_by`]).
    stop: Arc<AtomicBool>,
    /// Its requests end with `stop` too, while their answers are waited for: a listing's do
    /// ([`Client::ended_by_stop`]).
    cut: bool,
    /// How long a silent store is waited for, in ms, when less than the settings' `timeout`
    /// ([`Client::set_patience`]); 0: that.
    patience: Arc<AtomicU64>,
    /// When every request of this one must be over ([`Client::until`]).
    until: Option<Instant>,
    /// The store doesn't take an object's SHA-256 for it to check ([`CHECKSUM`]).
    no_sums: Arc<AtomicBool>,
}

/// An upload in parts, as its parts are sent.
#[derive(Clone, Copy)]
struct InParts<'a> {
    key: &'a str,
    id: &'a str,
    size: u64,
    part: u64,
    /// Each part's SHA-256 given with it.
    sums: bool,
}

/// A part the store has: its tag, and the SHA-256 (base64) it was sent with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Part {
    etag: String,
    sum: Option<String>,
}

/// An upload in parts that stopped on its way, to go on from
/// ([`Client::put_file_checked`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Begun {
    key: String,
    id: String,
    /// The file as it was then.
    size: u64,
    modified: Option<SystemTime>,
    part: u64,
    sums: bool,
    parts: Vec<Part>,
}

/// What a store holds against the file that was put there ([`Client::check_file`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stored {
    /// The same bytes, by the hash named (`sha256`, `md5`).
    Same(&'static str),
    /// An object of the same size; the store says nothing to tell its bytes by.
    SameSize,
    /// Another size, or other bytes.
    Other,
    /// No object.
    NotThere,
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
            _ if scheme != "https" => None,
            Some(file) => {
                let pem = std::fs::read(file).map_err(|e| {
                    io::Error::new(
                        e.kind(),
                        format!("object store: ca {}: {e}", file.display()),
                    )
                })?;
                Some(Arc::new(httpc::client_config_with_ca(&pem)?))
            }
            None => Some(Arc::new(httpc::client_config(false)?)),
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
            kept: Kept::default(),
            stop: Arc::default(),
            cut: false,
            patience: Arc::default(),
            until: None,
            no_sums: Arc::default(),
            set,
        })
    }

    /// Its listings end once `stop` is set: an error of kind `Interrupted`. It is asked before
    /// each page of one that may have more, and while a page is waited for, whose request ends
    /// within a tenth of a second and its connection with it (a store that said nothing held a
    /// stop up for its whole timeout). What writes, or reads an object, goes on: its caller is
    /// asked.
    pub fn stopped_by(mut self, stop: Arc<AtomicBool>) -> Client {
        self.stop = stop;
        self
    }

    /// From its next request on, this client and its clones wait `most` for a store that says
    /// nothing (at least 0.1 s; never longer than [`Settings::timeout`]): that long for a
    /// connection, over all the store's addresses together, and that long for each answer or
    /// the next piece of one.
    pub fn set_patience(&self, most: Duration) {
        let ms = u64::try_from(most.as_millis()).unwrap_or(u64::MAX);
        self.patience.store(ms.max(100), Ordering::Relaxed);
    }

    /// A clone of this client whose requests are all over by `end`, connecting and every wait
    /// counted: one not answered whole by then is an error of kind `TimedOut`. (A wait each is
    /// bounded by [`Settings::timeout`]: a store that takes the connection and then says
    /// nothing took that twice.)
    pub fn until(&self, end: Instant) -> Client {
        Client {
            until: Some(end),
            ..self.clone()
        }
    }

    /// A clone of this client whose requests end once its stop is set: for those that only ask
    /// (one that writes, cut short, may have been done or not).
    fn ended_by_stop(&self) -> Client {
        Client {
            cut: true,
            ..self.clone()
        }
    }

    /// The settings it was made with.
    pub fn settings(&self) -> &Settings {
        &self.set
    }

    /// Asks the store whether the bucket is there and the keys may list it: an error
    /// that says what is wrong (no such bucket, keys refused, the address unreachable, or not
    /// a store that lists as this client asks).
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

    /// A request signed: its path and query as sent (`/bucket/key?a=b`), and the headers
    /// to send with it (`Host` left out: the connection's own to send, as the address
    /// says it).
    fn signed(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        payload_hash: &str,
    ) -> io::Result<(String, Vec<(String, String)>)> {
        if key.chars().any(char::is_control) {
            return Err(bad("a key can't hold control characters"));
        }
        let path = format!("{}{}", self.root, sign::encode(key, true));
        let query = sign::query(query);
        let unix = Self::now();
        let (_, time) = sign::stamps(unix);
        let mut signed: Vec<(&str, &str)> = vec![
            ("host", self.host.as_str()),
            ("x-amz-content-sha256", payload_hash),
            ("x-amz-date", time.as_str()),
        ];
        signed.extend_from_slice(extra);
        let authorization = sign::Signer {
            access_key: self.set.access_key.trim(),
            secret_key: &self.set.secret_key,
            region: self.set.region.trim(),
        }
        .authorization(method, &path, &query, &signed, payload_hash, unix);
        let mut headers: Vec<(String, String)> = signed
            .iter()
            .filter(|(k, _)| *k != "host")
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        headers.push(("Authorization".into(), authorization));
        let target = if query.is_empty() {
            path
        } else {
            format!("{path}?{query}")
        };
        Ok((target, headers))
    }

    /// One signed request: the answer with its whole body (up to `limit` bytes), whatever
    /// its status.
    fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: usize,
    ) -> io::Result<Answer> {
        self.open(method, key, query, extra, body, &mut |_| Ok(()))?
            .whole(limit)
            .map_err(ctx)
    }

    /// One signed request whose body is sent a slice at a time (`sent` told each slice's
    /// bytes as it goes, its error ending the request and returned as it is) and whose
    /// answer's body is left to be read as it comes.
    fn open(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
        sent: &mut dyn FnMut(usize) -> io::Result<()>,
    ) -> io::Result<Opened<'static>> {
        let payload_hash = sign::sha256_hex(body.unwrap_or_default());
        let (target, headers) = self.signed(method, key, query, extra, &payload_hash)?;
        let url = format!("{}{target}", self.base);
        let patience = match self.patience.load(Ordering::Relaxed) {
            0 => None,
            ms => Some(Duration::from_millis(ms).min(self.set.timeout)),
        };
        let ask = Ask {
            method,
            url: &url,
            headers: &headers,
            body,
            tls: self.tls.as_ref(),
            timeout: patience.unwrap_or(self.set.timeout),
            connect_all: patience,
            until: self.until,
            stop: self.cut.then_some(&self.stop),
            kept: Some(&self.kept),
        };
        let mut ended = None;
        let opened = httpc::open(&ask, &mut |n| {
            sent(n).map_err(|e| {
                let kind = e.kind();
                ended = Some(e);
                kind.into()
            })
        });
        opened.map_err(|e| ended.unwrap_or_else(|| ctx(e)))
    }

    /// The error for an answer that isn't a success.
    fn refused(a: &Answer) -> io::Error {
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
                key_refused: false,
            },
        )
    }

    fn ok(a: Answer) -> io::Result<Answer> {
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

    /// The size of the object at `key`; `None` when there is none.
    pub fn head(&self, key: &str) -> io::Result<Option<u64>> {
        Ok(self.head_object(key)?.map(|h| h.size))
    }

    /// The size, time and tag of the object at `key`; `None` when there is none.
    pub fn head_object(&self, key: &str) -> io::Result<Option<Head>> {
        match self.head_answer(key)? {
            Some(a) => head_of(&a).map(Some),
            None => Ok(None),
        }
    }

    /// The store's answer to a `HEAD` of `key`, when there is such an object.
    fn head_answer(&self, key: &str) -> io::Result<Option<Answer>> {
        let a = self.send("HEAD", key, &[], &[], None, 1 << 16)?;
        if a.status == 404 {
            return Ok(None);
        }
        Self::ok(a).map(Some)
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

    /// A failure a store said in the body of a success (`200`, then `<Error>`), as a
    /// completed upload's or a copy's answer can.
    fn no_error_in(a: &Answer) -> io::Result<()> {
        let text = String::from_utf8_lossy(&a.body);
        if text.contains("<Error>") {
            return Err(io::Error::other(Refusal {
                status: a.status,
                code: tag(&text, "Code").map(|c| c.chars().take(64).collect()),
                key_refused: false,
            }));
        }
        Ok(())
    }
}

/// `Ok` to go on, or the error that stops a transfer its caller stopped (`what`:
/// `upload`, `fetch`, `check`).
fn go_on(more: bool, what: &str) -> io::Result<()> {
    if more {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("object store: the {what} was stopped"),
        ))
    }
}

/// A page of a listing as the store said it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Page {
    objects: Vec<Object>,
    /// The common prefixes (with a delimiter): `a/b/`, whole and unescaped.
    folders: Vec<String>,
    /// The token for the next page, when there is more.
    next: Option<String>,
}

#[cfg(test)]
mod tests;
