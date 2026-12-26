//! A small client for S3-compatible object stores (AWS S3, Garage, MinIO, Backblaze B2,
//! Cloudflare R2): objects put, read whole, in ranges or as they come, copied, deleted
//! and listed, and large files sent in parts and fetched as they come, so nothing large
//! is ever held in memory.
//!
//! Requests are signed with AWS Signature Version 4 and carry the payload's SHA-256;
//! none of the newer checksum headers are sent (some stores refuse them). Blocking: call it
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

mod sign;

use idn_common::backoff::Backoff;
use idn_common::epoch::rfc3339;
use idn_web::httpc::{self, Answer, Ask, Kept, Opened, STEP};
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

/// How often one part of a large object is sent, or copied, before the whole is given up.
const PART_TRIES: u32 = 5;
/// The wait before a part is sent again; each after it is twice as long, up to
/// [`PART_WAIT_MOST`].
const PART_WAIT: Duration = Duration::from_secs(1);
const PART_WAIT_MOST: Duration = Duration::from_secs(16);

/// Whether what failed with `e` may work a moment later as it is: the store is busy or
/// failing, or the connection broke. Not what it refused, nor a stop.
fn passing(e: &io::Error) -> bool {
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
struct Tries {
    left: u32,
    waits: Backoff,
}

impl Tries {
    fn new() -> Tries {
        Tries {
            left: PART_TRIES,
            waits: Backoff::new(PART_WAIT, PART_WAIT_MOST),
        }
    }

    /// After the failure `e`: waited until the next try, `go_on` asked meanwhile (its error
    /// ends the wait and is returned), or `e` when there is to be none.
    fn again(&mut self, e: io::Error, go_on: &mut dyn FnMut() -> io::Result<()>) -> io::Result<()> {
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

/// The metadata header an object's SHA-256 is noted in ([`Client::put_file_with_sum`]).
const SUM_HEADER: &str = "x-amz-meta-sha256";

/// The most one whole-object read gives ([`Client::get`]); larger objects are read in
/// ranges ([`Client::get_range`], [`Client::get_to_file`]).
pub const GET_MAX: usize = 64 << 20;

/// The largest object copied in one request ([`Client::copy`]); a larger one is copied in
/// parts. (A store answers a copy once it is made: one of several GiB, which stores take in one
/// request, can need longer than a request may.)
const COPY_MAX: u64 = 512 << 20;

/// The size of a part of a copy inside the store, in MiB. (Nothing of it passes through here:
/// larger than one sent.)
const COPY_PART_MB: u32 = 128;

/// The largest object a store takes in parts.
const OBJECT_MAX: u64 = 5 << 40;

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
}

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
            set,
        })
    }

    /// Its listings of more than one page end once `stop` is set, asked before each page: an
    /// error of kind `Interrupted`. (A caller is asked for each entry only: a store that gave
    /// empty pages couldn't be stopped.)
    pub fn stopped_by(mut self, stop: Arc<AtomicBool>) -> Client {
        self.stop = stop;
        self
    }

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
        let ask = Ask {
            method,
            url: &url,
            headers: &headers,
            body,
            tls: self.tls.as_ref(),
            timeout: self.set.timeout,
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
    fn copy_with(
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
        let mut tags: Vec<String> = Vec::new();
        let mut start = 0u64;
        while start < head.size {
            go_on(!stop(), "copy")?;
            let end = (start + part).min(head.size) - 1;
            let range = format!("bytes={start}-{end}");
            let number = (tags.len() + 1).to_string();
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
            tags.push(etag);
            start = end + 1;
        }
        self.finish_upload(to_key, id, &tags)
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
        let a = Self::ok(self.send("GET", "", &q, &[], None, 8 << 20)?)?;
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
        let sent = self
            .send_parts(key, &id, &mut file, size, part, progress)
            .and_then(|tags| {
                let now = file.metadata()?;
                if with_sum && (now.len() != size || now.modified().ok() != first.modified().ok()) {
                    return Err(io::Error::other(
                        "object store: the file changed while it was sent",
                    ));
                }
                self.finish_upload(key, &id, &tags)
            });
        if sent.is_err() {
            let _ = self.abort_upload(key, &id);
        }
        sent
    }

    /// Starts an upload in parts at `key` (`extra`: its type and metadata): its id.
    fn start_upload(&self, key: &str, extra: &[(&str, &str)]) -> io::Result<String> {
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

    /// The `size` bytes of `file` sent as the parts of the upload `id`: their tags.
    fn send_parts(
        &self,
        key: &str,
        id: &str,
        file: &mut File,
        size: u64,
        part: u64,
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<Vec<String>> {
        let mut tags: Vec<String> = Vec::new();
        let mut buf = vec![0u8; part as usize];
        let mut done = 0u64;
        while done < size {
            let n = (size - done).min(part) as usize;
            file.read_exact(&mut buf[..n])?;
            let number = (tags.len() + 1).to_string();
            let q = [("partNumber", number.as_str()), ("uploadId", id)];
            let mut tries = Tries::new();
            // (The same number again takes the place of what came of the part before.)
            let a = loop {
                let mut moved = done;
                let sent = self
                    .open("PUT", key, &q, &[], Some(&buf[..n]), &mut |m| {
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
                .ok_or_else(|| bad("the store's answer names no tag for a part"))?;
            tags.push(etag.to_owned());
            done += n as u64;
        }
        Ok(tags)
    }

    /// Ends an upload in parts: the object is whole at `key`.
    fn finish_upload(&self, key: &str, id: &str, tags: &[String]) -> io::Result<()> {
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
        Self::no_error_in(&a)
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

/// `Ok` to go on, or the error that stops a transfer its caller stopped (`what`:
/// `upload`, `fetch`).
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

/// An object's size, time and tag from the store's answer to a `HEAD`.
fn head_of(a: &Answer) -> io::Result<Head> {
    let size = a
        .header("content-length")
        .and_then(|n| n.trim().parse().ok())
        .ok_or_else(|| bad("the store's answer names no size"))?;
    Ok(Head {
        size,
        modified: a.header("last-modified").and_then(http_date),
        etag: a.header("etag").map(bare_etag).unwrap_or_default(),
        sha256: a.header(SUM_HEADER).and_then(sum_of),
    })
}

/// A SHA-256 as noted with an object, in small letters; `None` for what isn't one.
fn sum_of(s: &str) -> Option<String> {
    let s = s.trim();
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

/// An entity tag without its quotes (and without the `W/` of a weak one).
fn bare_etag(s: &str) -> String {
    let s = s.trim();
    s.strip_prefix("W/")
        .unwrap_or(s)
        .trim_matches('"')
        .to_owned()
}

/// The value of `x-amz-copy-source` for `key` in `bucket`: `/bucket/key`, the key
/// encoded as in a request's path.
fn copy_source(bucket: &str, key: &str) -> String {
    format!("/{bucket}/{}", sign::encode(key, true))
}

/// The size of each part when an object of `size` bytes is sent or copied in parts: `part_mb`
/// MiB, or more (whole MiB) when that would need more than 10,000 parts.
fn part_size(part_mb: u32, size: u64) -> u64 {
    (u64::from(part_mb) << 20).max(size.div_ceil(10_000).next_multiple_of(1 << 20))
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

/// A page of `ListObjectsV2`'s answer.
fn parse_list(text: &str) -> Page {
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
fn folder_prefix(prefix: &str) -> String {
    if prefix.is_empty() || prefix.ends_with('/') {
        prefix.to_owned()
    } else {
        format!("{prefix}/")
    }
}

/// A folder's name from a common prefix (`a/b/` under `a/` is `b`); `None` for one not
/// under `under`, or an empty name.
fn folder_name(under: &str, common: &str) -> Option<String> {
    let name = common.strip_prefix(under)?;
    let name = name.strip_suffix('/').unwrap_or(name);
    (!name.is_empty()).then(|| name.to_owned())
}

/// Seconds since 1970 of a time, UTC; `None` for one before 1970 or out of range.
fn unix_of(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    if !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&mi)
        || !(0..=60).contains(&s)
        || !(1..=9999).contains(&y)
    {
        return None;
    }
    let days = idn_common::epoch::days_from_civil(y, mo, d);
    Some(days * 86_400 + h * 3600 + mi * 60 + s)
}

/// `HH:MM:SS`, with any fraction of a second after it dropped.
fn clock(s: &str) -> Option<(i64, i64, i64)> {
    let s = s.split('.').next()?;
    let mut c = s.split(':');
    let h = c.next()?.parse().ok()?;
    let m = c.next()?.parse().ok()?;
    let sec = c.next()?.parse().ok()?;
    c.next().is_none().then_some((h, m, sec))
}

/// An HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`, as `Last-Modified` gives it) in
/// seconds since 1970; `None` when not understood.
fn http_date(s: &str) -> Option<u64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut w = s.split_whitespace();
    let _weekday = w.next()?;
    let d = w.next()?.parse().ok()?;
    let mon = w.next()?;
    let mo = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(mon))? as i64 + 1;
    let y = w.next()?.parse().ok()?;
    let (h, mi, sec) = clock(w.next()?)?;
    if !w.next()?.eq_ignore_ascii_case("GMT") || w.next().is_some() {
        return None;
    }
    u64::try_from(unix_of(y, mo, d, h, mi, sec)?).ok()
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

/// XML text with its entities as the characters they stand for: the five named ones and
/// numeric ones (`&#39;`, `&#x27;`), each read once (`&amp;#39;` is the text `&#39;`).
/// What isn't one is left as it is.
fn unescape(s: &str) -> String {
    /// The longest entity looked for, between its `&` and `;`.
    const LONGEST: usize = 10;
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let end = rest.bytes().take(LONGEST + 1).position(|b| b == b';');
        match end.and_then(|n| Some((entity(&rest[..n])?, n))) {
            Some((c, n)) => {
                out.push(c);
                rest = &rest[n + 1..];
            }
            None => out.push('&'),
        }
    }
    out.push_str(rest);
    out
}

/// The character the entity `name` (what is between `&` and `;`) stands for.
fn entity(name: &str) -> Option<char> {
    match name {
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "amp" => Some('&'),
        _ => {
            let n = name.strip_prefix('#')?;
            let (digits, radix) = match n.strip_prefix(['x', 'X']) {
                Some(hex) => (hex, 16),
                None => (n, 10),
            };
            // (Digits alone: `from_str_radix` takes a sign too.)
            if !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            char::from_u32(u32::from_str_radix(digits, radix).ok()?)
        }
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests;
