//! The library over byte streams (§E.12.11.2): for a machine that reaches its site by the
//! machine link alone (off site, through a tunnel) and so has no channel to the library's
//! machine. Each operation is one stream, opened by the client:
//!
//! - every message is a frame: its length (u32, little-endian), then its bytes;
//! - the client's first frame is JSON, `{"op": …}`; the server's first frame is JSON,
//!   `{"st": "ok" | "error" | "unknown" | "refused", "error"}`;
//! - `{"op": "request", "kind"}`, then a frame with the payload: one of the library's
//!   requests ([`kinds`](crate::kinds)), answered with a frame of the reply's payload
//!   after an `ok`;
//! - `{"op": "fetch", "id", "have", "version", "token"?}` (what the client holds from an
//!   earlier try, if anything, and the site token of the user it fetches for): answered
//!   `{"st": "ok", "name", "size", "version", "from"}`, then the file's bytes from `from`
//!   on, as they are (no frames);
//! - `{"op": "push", "id", "name", "size", "version"}` (an upload the `upload` request
//!   offered): answered `{"st": "ok", "from"}`; the client sends the bytes from `from`
//!   on, as they are, and the server answers once more when the file is in and checked.
//!
//! The streams are the carrier's: who the client is comes from it (the machine link
//! knows its machine), never from the client's own words.

use crate::server::LibraryServer;
use idn_common::code::Code;
use idn_open_protocol::channel::{FileInfo, FileSink, Peer, Reply};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The service a library is served as over the machine link.
pub const SERVICE: &str = "site.library";

/// The longest JSON frame taken.
const HEAD_MOST: usize = 64 * 1024;
/// The longest payload frame taken (a catalog of a large library is a few MiB).
const PAYLOAD_MOST: usize = 64 * 1024 * 1024;
/// How long either side waits for the other's next bytes in a file.
const FILE_WAIT: Duration = Duration::from_secs(60);
/// How long the server waits for a client's first frames.
const HEAD_WAIT: Duration = Duration::from_secs(20);

/// One stream to or from a library: bytes both ways.
pub trait LibraryStream: Read + Write + Send {
    /// How long a read may wait from now on (`None`: the carrier's own limit).
    fn set_read_timeout(&mut self, timeout: Option<Duration>);
}

impl LibraryStream for std::net::TcpStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        let _ = std::net::TcpStream::set_read_timeout(self, timeout);
    }
}

#[cfg(unix)]
impl LibraryStream for std::os::unix::net::UnixStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        let _ = std::os::unix::net::UnixStream::set_read_timeout(self, timeout);
    }
}

/// Any stream as a [`LibraryStream`]: the stream, and how its read timeout is set (a
/// carrier's own stream type, from the crate that knows both).
pub struct WithTimeout<S>(pub S, pub fn(&mut S, Option<Duration>));

impl<S: Read> Read for WithTimeout<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl<S: Write> Write for WithTimeout<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<S: Read + Write + Send> LibraryStream for WithTimeout<S> {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        (self.1)(&mut self.0, timeout);
    }
}

/// What opens a client's streams to the library ([`Library::over`](crate::Library::over)).
pub trait Dial: Send + Sync + 'static {
    /// A new stream to the library's service; `bulk`: for a file's bytes (sent behind
    /// everything else on the link).
    fn dial(&self, bulk: bool) -> io::Result<Box<dyn LibraryStream>>;
}

impl<F> Dial for F
where
    F: Fn(bool) -> io::Result<Box<dyn LibraryStream>> + Send + Sync + 'static,
{
    fn dial(&self, bulk: bool) -> io::Result<Box<dyn LibraryStream>> {
        self(bulk)
    }
}

fn bad(m: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.to_owned())
}

fn write_frame(s: &mut dyn LibraryStream, bytes: &[u8]) -> io::Result<()> {
    let n = u32::try_from(bytes.len()).map_err(|_| bad("too long for a frame"))?;
    s.write_all(&n.to_le_bytes())?;
    s.write_all(bytes)?;
    s.flush()
}

fn read_frame(s: &mut dyn LibraryStream, most: usize) -> io::Result<Vec<u8>> {
    let mut n = [0u8; 4];
    s.read_exact(&mut n)?;
    let n = u32::from_le_bytes(n) as usize;
    if n > most {
        return Err(bad("a frame too long"));
    }
    // (Grown as it comes: a length alone reserves nothing.)
    let mut out = Vec::new();
    s.take(n as u64).read_to_end(&mut out)?;
    if out.len() != n {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(out)
}

fn write_json(s: &mut dyn LibraryStream, v: &Value) -> io::Result<()> {
    write_frame(s, v.to_string().as_bytes())
}

fn read_json(s: &mut dyn LibraryStream) -> io::Result<Value> {
    serde_json::from_slice(&read_frame(s, HEAD_MOST)?).map_err(|_| bad("not JSON"))
}

/// A hex SHA-256, as a file's version is written.
fn is_version(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ---------------------------------------------------------------------------------------
// The server's side.

impl LibraryServer {
    /// Serves one stream a client opened (module docs), as `from`: the machine the
    /// carrier says it is. Blocks until the operation is done; call it on a thread that
    /// may wait (a file takes as long as it takes).
    pub fn serve_stream(&self, from: &Peer, stream: &mut dyn LibraryStream) -> io::Result<()> {
        stream.set_read_timeout(Some(HEAD_WAIT));
        let head = read_json(stream)?;
        let refuse = |stream: &mut dyn LibraryStream, st: &str, why: &str| {
            write_json(stream, &json!({"st": st, "error": why}))
        };
        match head["op"].as_str().unwrap_or("") {
            "request" => {
                let kind = head["kind"].as_str().unwrap_or("").to_owned();
                let payload = read_frame(stream, PAYLOAD_MOST)?;
                match self.answer(from, &kind, &payload) {
                    Reply::Ok(b) => {
                        write_json(stream, &json!({"st": "ok"}))?;
                        write_frame(stream, &b)
                    }
                    Reply::Error(e) => refuse(stream, "error", &e),
                    Reply::Unknown => refuse(stream, "unknown", ""),
                    Reply::Refused => refuse(stream, "refused", ""),
                }
            }
            "fetch" => self.stream_fetch(from, &head, stream),
            "push" => self.stream_push(from, &head, stream),
            _ => refuse(stream, "unknown", "no such operation"),
        }
    }

    fn stream_fetch(
        &self,
        from: &Peer,
        head: &Value,
        stream: &mut dyn LibraryStream,
    ) -> io::Result<()> {
        let id = head["id"].as_str().unwrap_or("");
        let path = match self.file_for(from, id, head["token"].as_str()) {
            Ok(Some(p)) => p,
            Ok(None) => {
                return write_json(stream, &json!({"st": "unknown", "error": "no such item"}));
            }
            // (Why not now: an archived item coming back, the bucket not answering.)
            Err(why) => return write_json(stream, &json!({"st": "error", "error": why})),
        };
        let size = std::fs::metadata(&path)?.len();
        // Its version as the index has it, else worked out now (a new big file not yet
        // hashed in the background).
        let version = match self.version_of(id) {
            Some(v) => v,
            None => match crate::index::sha256_of_until(&path, 0, &self.work.stop) {
                Ok(v) => v,
                Err(e) => {
                    if let Err(why) = self.go_on() {
                        write_json(stream, &json!({"st": "error", "error": why}))?;
                    }
                    return Err(self.or_closing(e));
                }
            },
        };
        // Resumed only after the same file's bytes.
        let have = head["have"].as_u64().unwrap_or(0);
        let from = if head["version"].as_str() == Some(version.as_str()) && have <= size {
            have
        } else {
            0
        };
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        write_json(
            stream,
            &json!({"st": "ok", "name": name, "size": size, "version": version, "from": from}),
        )?;
        let mut f = std::fs::File::open(&path)?;
        io::Seek::seek(&mut f, io::SeekFrom::Start(from))?;
        let mut left = size - from;
        let mut buf = vec![0u8; 256 * 1024];
        while left > 0 {
            // (The library closes: the client goes on from what it has, another time.)
            self.go_on().map_err(|e| Code::NotRunning.io(e))?;
            // (Read still: its file isn't archived meanwhile.)
            self.note_reading(id);
            let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = f.read(&mut buf[..want])?;
            if n == 0 {
                // Shorter than it was: the client's check fails; said by ending here.
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            stream.write_all(&buf[..n])?;
            left -= n as u64;
        }
        stream.flush()
    }

    fn stream_push(
        &self,
        from: &Peer,
        head: &Value,
        stream: &mut dyn LibraryStream,
    ) -> io::Result<()> {
        let text = |k: &str| head[k].as_str().unwrap_or("").to_owned();
        let offer = FileInfo {
            id: text("id"),
            name: text("name"),
            size: head["size"].as_u64().unwrap_or(0),
            version: text("version"),
        };
        if !is_version(&offer.version) {
            return write_json(
                stream,
                &json!({"st": "error", "error": "version: a SHA-256"}),
            );
        }
        let Some(mut sink) = self.on_push(from, &offer) else {
            return write_json(
                stream,
                &json!({"st": "refused", "error": "not an upload offered"}),
            );
        };
        let result = (|| {
            let start = match sink.held()? {
                Some((n, v)) if v == offer.version && n <= offer.size => n,
                Some(_) => {
                    sink.restart()?;
                    0
                }
                None => 0,
            };
            sink.begin(&offer)?;
            write_json(stream, &json!({"st": "ok", "from": start}))?;
            stream.set_read_timeout(Some(FILE_WAIT));
            copy_in(stream, sink.as_mut(), offer.size - start, &mut |_| {})?;
            sink.finish(&offer)
        })();
        let said = match &result {
            Ok(()) => json!({"st": "ok"}),
            Err(e) => json!({"st": "error", "error": e.to_string()}),
        };
        self.on_received(&offer, result);
        write_json(stream, &said)
    }
}

/// `left` bytes from `stream` into `sink`; `progress` gets each piece's length.
fn copy_in(
    stream: &mut dyn LibraryStream,
    sink: &mut dyn FileSink,
    mut left: u64,
    progress: &mut dyn FnMut(u64),
) -> io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = stream.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        sink.write(&buf[..n])?;
        left -= n as u64;
        progress(n as u64);
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The client's side.

/// A client's way to the library over streams.
pub(crate) struct Streams(pub(crate) Arc<dyn Dial>);

/// The server's first frame, as a result: its JSON when `ok`.
fn answer(v: Value) -> io::Result<Result<Value, Reply>> {
    Ok(match v["st"].as_str().unwrap_or("") {
        "ok" => Ok(v),
        "error" => Err(Reply::Error(v["error"].as_str().unwrap_or("").to_owned())),
        "refused" => Err(Reply::Refused),
        "unknown" => Err(Reply::Unknown),
        _ => return Err(bad("not a library's answer")),
    })
}

fn failed(r: Reply) -> io::Error {
    match r {
        Reply::Error(e) => crate::reach::refusal(e),
        Reply::Refused => io::Error::new(io::ErrorKind::PermissionDenied, "the library refused"),
        _ => io::Error::new(io::ErrorKind::NotFound, "the library has no such file"),
    }
}

/// The file at `path` as upload `id` offers it: its name, size and SHA-256.
pub(crate) fn describe(id: &str, path: &Path) -> io::Result<FileInfo> {
    Ok(FileInfo {
        id: id.to_owned(),
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        size: std::fs::metadata(path)?.len(),
        version: crate::index::sha256_of(path, 0)?,
    })
}

impl Streams {
    /// One of the library's requests, answered within `timeout`.
    pub(crate) fn request(
        &self,
        kind: &str,
        payload: &[u8],
        timeout: Duration,
    ) -> io::Result<Reply> {
        let mut s = self.0.dial(false)?;
        s.set_read_timeout(Some(timeout));
        write_json(s.as_mut(), &json!({"op": "request", "kind": kind}))?;
        write_frame(s.as_mut(), payload)?;
        match answer(read_json(s.as_mut())?)? {
            Ok(_) => Ok(Reply::Ok(read_frame(s.as_mut(), PAYLOAD_MOST)?)),
            Err(r) => Ok(r),
        }
    }

    /// The file `id` into `sink`, resumed after what it holds, for the user of site token
    /// `token`; `progress` gets (bytes, total).
    pub(crate) fn fetch(
        &self,
        id: &str,
        token: Option<&str>,
        sink: &mut dyn FileSink,
        progress: &mut dyn FnMut(u64, u64),
    ) -> io::Result<()> {
        let held = sink.held()?;
        let mut s = self.0.dial(true)?;
        s.set_read_timeout(Some(FILE_WAIT));
        let (have, version) = held.clone().unwrap_or_default();
        let mut ask = json!({"op": "fetch", "id": id, "have": have, "version": version});
        if let Some(t) = token {
            ask["token"] = json!(t);
        }
        write_json(s.as_mut(), &ask)?;
        let v = answer(read_json(s.as_mut())?)?.map_err(failed)?;
        let info = FileInfo {
            id: id.to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            size: v["size"].as_u64().ok_or_else(|| bad("no size"))?,
            version: v["version"].as_str().unwrap_or("").to_owned(),
        };
        let from = v["from"].as_u64().unwrap_or(0);
        if !is_version(&info.version) || from > info.size || (from != 0 && from != have) {
            return Err(bad("not a library's answer"));
        }
        // From the start: what was held is of another version (or the library says so).
        if from == 0 && held.is_some() {
            sink.restart()?;
        }
        sink.begin(&info)?;
        let mut done = from;
        progress(done, info.size);
        copy_in(s.as_mut(), sink, info.size - from, &mut |n| {
            done += n;
            progress(done, info.size);
        })?;
        sink.finish(&info)
    }

    /// The file at `path` to the library as `offer` ([`describe`], its id what the library's
    /// `upload` request gave), after the bytes the library holds of it (`from`).
    pub(crate) fn push(&self, offer: &FileInfo, path: &Path) -> io::Result<Reply> {
        let size = offer.size;
        let mut s = self.0.dial(true)?;
        s.set_read_timeout(Some(FILE_WAIT));
        write_json(
            s.as_mut(),
            &json!({"op": "push", "id": offer.id, "name": offer.name, "size": size,
                    "version": offer.version}),
        )?;
        let v = match answer(read_json(s.as_mut())?)? {
            Ok(v) => v,
            Err(r) => return Ok(r),
        };
        let from = v["from"].as_u64().unwrap_or(0);
        if from > size {
            return Err(bad("not a library's answer"));
        }
        let mut f = std::fs::File::open(path)?;
        io::Seek::seek(&mut f, io::SeekFrom::Start(from))?;
        let mut left = size - from;
        let mut buf = vec![0u8; 256 * 1024];
        while left > 0 {
            let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
            let n = f.read(&mut buf[..want])?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            s.write_all(&buf[..n])?;
            left -= n as u64;
        }
        s.flush()?;
        // The library checks the whole file before it answers: a big one takes a while.
        // How it went is the upload's state to say (`upload_state`: cut there, the bytes
        // are pushed again), whatever this answer is or if it never comes.
        s.set_read_timeout(Some(Duration::from_secs(600)));
        let _ = read_json(s.as_mut());
        Ok(Reply::Ok(Vec::new()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Library;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A library served over loopback streams, each one a connection, as `peer`.
    fn served(lib: &Arc<LibraryServer>) -> impl Dial {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let lib = Arc::downgrade(lib);
        std::thread::spawn(move || {
            for s in l.incoming() {
                let (Ok(mut s), Some(lib)) = (s, lib.upgrade()) else {
                    return;
                };
                std::thread::spawn(move || {
                    let from = Peer {
                        fingerprint: "ab".repeat(32),
                        name: "Remote".into(),
                        kind: "app".into(),
                    };
                    let _ = lib.serve_stream(&from, &mut s);
                });
            }
        });
        move |_bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
            Ok(Box::new(TcpStream::connect(addr)?))
        }
    }

    /// Everything a program does with the library works over streams as over the
    /// channel: the catalog, an upload, a fetch (and one resumed), a change, a request the
    /// library refuses.
    #[test]
    fn a_library_is_used_over_streams() {
        let base = idn_common::testing::TempDir::new("lib-streams");
        let dir = base.join("library");
        let server = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
        assert_eq!(lib.host_name(), "MyLibrary");
        assert!(lib.catalog().unwrap().items.is_empty());

        // An upload: bigger than one piece, so it goes in several.
        let bytes: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        let local = base.join("Walk in.mp4");
        std::fs::write(&local, &bytes).unwrap();
        let mut seen = 0;
        let (id, existing) = lib.upload(&local, "Sunday", &mut |n, _| seen = n).unwrap();
        assert!(!existing);
        assert_eq!(seen, bytes.len() as u64);
        assert_eq!(
            std::fs::read(dir.join("Sunday/Walk in.mp4")).unwrap(),
            bytes
        );
        // The same file again: the item already there.
        let again = lib.upload(&local, "", &mut |_, _| {}).unwrap();
        assert_eq!(again, (id.clone(), true));
        let cat = lib.catalog().unwrap();
        assert_eq!(cat.item(&id).unwrap().path, "Sunday/Walk in.mp4");
        assert_eq!(lib.item(&id).unwrap().size, bytes.len() as u64);

        // Fetched whole, checked.
        let to = base.join("cache/Walk in.mp4");
        let mut last = (0, 0);
        lib.fetch(&id, &to, &mut |n, t| last = (n, t)).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), bytes);
        assert_eq!(last, (bytes.len() as u64, bytes.len() as u64));

        // Its preview copy, by its own file id; none yet is "not found".
        let small = base.join("cache/Walk in.preview.mp4");
        let e = lib.proxy_fetch(&id, &small, &mut |_, _| {});
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
        let copy = crate::proxy_file(&dir, &id);
        std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
        std::fs::write(&copy, &bytes[..9_000]).unwrap();
        lib.proxy_fetch(&id, &small, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read(&small).unwrap(), &bytes[..9_000]);
        std::fs::remove_file(&copy).unwrap();

        // Resumed: what an earlier try left is kept, only the rest sent.
        let to = base.join("cache/Resumed.mp4");
        let version = crate::index::sha256_of(&local, 0).unwrap();
        std::fs::write(base.join("cache/Resumed.mp4.part"), &bytes[..300_000]).unwrap();
        std::fs::write(base.join("cache/Resumed.mp4.part.version"), &version).unwrap();
        let mut first = None;
        lib.fetch(&id, &to, &mut |n, _| {
            first.get_or_insert(n);
        })
        .unwrap();
        assert_eq!(first, Some(300_000), "resumed after what was held");
        assert_eq!(std::fs::read(&to).unwrap(), bytes);
        // What was held is of another file: from the start.
        let to = base.join("cache/Other.mp4");
        std::fs::write(base.join("cache/Other.mp4.part"), b"something else").unwrap();
        std::fs::write(base.join("cache/Other.mp4.part.version"), "0".repeat(64)).unwrap();
        lib.fetch(&id, &to, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), bytes);

        // A change, and what the library refuses, said as over the channel.
        let item = lib.set_info(&id, "Walk in", &["intro".to_owned()]).unwrap();
        assert_eq!((item.title.as_str(), item.tags.len()), ("Walk in", 1));
        assert!(lib.item("0000000000000000").is_err());
        let e = lib.fetch("0000000000000000", &base.join("cache/x"), &mut |_, _| {});
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
        // The folders are the administrators': refused without their token.
        assert!(lib.add_root("Elsewhere", "/tmp").is_err());
        lib.delete(&id, "test").unwrap();
        assert!(lib.catalog().unwrap().items.is_empty());
    }

    /// An empty file goes both ways like any other: uploaded, listed, fetched.
    #[test]
    fn an_empty_file_goes_over_streams() {
        let base = idn_common::testing::TempDir::new("lib-streams-empty");
        let dir = base.join("library");
        let server = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let lib = Library::over(served(&server), Duration::from_secs(5)).unwrap();
        let local = base.join("Nothing yet.mp4");
        std::fs::write(&local, b"").unwrap();
        let (id, existing) = lib.upload(&local, "", &mut |_, _| {}).unwrap();
        assert!(!existing);
        assert_eq!(std::fs::read(dir.join("Nothing yet.mp4")).unwrap(), b"");
        assert_eq!(lib.item(&id).unwrap().size, 0);
        let to = base.join("cache/Nothing yet.mp4");
        lib.fetch(&id, &to, &mut |_, _| {}).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"");
    }

    /// A stream that counts the bytes written to it and, when `left` is set, fails after
    /// that many (a connection cut).
    struct Cutting {
        inner: Box<dyn LibraryStream>,
        left: Option<usize>,
        sent: Arc<AtomicU64>,
    }

    impl Read for Cutting {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.inner.read(buf)
        }
    }

    impl Write for Cutting {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let want = match self.left {
                Some(0) => return Err(io::ErrorKind::ConnectionReset.into()),
                Some(n) => buf.len().min(n),
                None => buf.len(),
            };
            let n = self.inner.write(&buf[..want])?;
            if let Some(left) = &mut self.left {
                *left -= n;
            }
            self.sent.fetch_add(n as u64, Ordering::Relaxed);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl LibraryStream for Cutting {
        fn set_read_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_read_timeout(timeout);
        }
    }

    /// A stream whose reads fail after `left` bytes (a connection cut).
    struct Short {
        inner: Box<dyn LibraryStream>,
        left: usize,
    }

    impl Read for Short {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let want = buf.len().min(self.left);
            let n = self.inner.read(&mut buf[..want])?;
            self.left -= n;
            Ok(n)
        }
    }

    impl Write for Short {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.inner.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl LibraryStream for Short {
        fn set_read_timeout(&mut self, timeout: Option<Duration>) {
            self.inner.set_read_timeout(timeout);
        }
    }

    /// A fetch cut part way goes on once from the bytes it has; cut again it fails, and the
    /// next fetch goes on from there. One that was stopped isn't tried again.
    #[test]
    fn a_fetch_cut_part_way_goes_on_once() {
        let base = idn_common::testing::TempDir::new("lib-streams-fetch-cut");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        let bytes: Vec<u8> = (0..700_000u32).map(|i| (i % 249) as u8).collect();
        std::fs::write(dir.join("Long.mp4"), &bytes).unwrap();
        let server = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let inner = served(&server);
        // How many of the next file streams are cut, and how many were opened.
        let cuts = Arc::new(AtomicU64::new(1));
        let opened = Arc::new(AtomicU64::new(0));
        let (cuts2, opened2) = (cuts.clone(), opened.clone());
        let dial = move |bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
            let s = inner.dial(bulk)?;
            if !bulk {
                return Ok(s);
            }
            opened2.fetch_add(1, Ordering::Relaxed);
            let cut = cuts2.load(Ordering::Relaxed);
            if cut == 0 {
                return Ok(s);
            }
            cuts2.store(cut - 1, Ordering::Relaxed);
            Ok(Box::new(Short {
                inner: s,
                left: 200_000,
            }))
        };
        let lib = Library::over(dial, Duration::from_secs(5)).unwrap();
        let id = lib.catalog().unwrap().items[0].id.clone();
        let fetch = |to: &Path| {
            let mut told = Vec::new();
            let r = lib.fetch(&id, to, &mut |n, _| told.push(n));
            (r, told)
        };

        let to = base.join("once.mp4");
        let (r, told) = fetch(&to);
        r.unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), bytes);
        assert_eq!(opened.swap(0, Ordering::Relaxed), 2);
        assert!(told.is_sorted(), "from the start again: {told:?}");
        assert_eq!(told.last(), Some(&(bytes.len() as u64)));

        cuts.store(2, Ordering::Relaxed);
        let to = base.join("twice.mp4");
        assert!(fetch(&to).0.is_err());
        assert_eq!(opened.swap(0, Ordering::Relaxed), 2);
        assert!(!to.exists());
        let (r, told) = fetch(&to);
        r.unwrap();
        assert!(told[0] > 300_000, "{told:?}");
        assert_eq!(std::fs::read(&to).unwrap(), bytes);
        assert_eq!(opened.swap(0, Ordering::Relaxed), 1);

        // Stopped as the first bytes come (asked before the connection, then at them).
        let asked = AtomicU64::new(0);
        let stop = || asked.fetch_add(1, Ordering::Relaxed) >= 1;
        let r = lib.fetch_until(&id, &base.join("stopped.mp4"), &stop, &mut |_, _| {});
        assert!(r.is_err());
        assert_eq!(opened.load(Ordering::Relaxed), 1);
    }

    /// An upload whose push is cut part way goes on after what the library holds: the
    /// file arrives whole and checked, and the bytes before the cut aren't sent again.
    #[test]
    fn an_upload_cut_part_way_goes_on() {
        let base = idn_common::testing::TempDir::new("lib-streams-cut");
        let dir = base.join("library");
        let server = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let inner = served(&server);
        // File streams counted; the first one cut after 300 000 bytes.
        let sent = Arc::new(AtomicU64::new(0));
        let pushes = Arc::new(AtomicU64::new(0));
        let (sent2, pushes2) = (sent.clone(), pushes.clone());
        let dial = move |bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
            let s = inner.dial(bulk)?;
            if !bulk {
                return Ok(s);
            }
            let left = (pushes2.fetch_add(1, Ordering::Relaxed) == 0).then_some(300_000);
            Ok(Box::new(Cutting {
                inner: s,
                left,
                sent: sent2.clone(),
            }))
        };
        let lib = Library::over(dial, Duration::from_secs(5)).unwrap();

        let bytes: Vec<u8> = (0..700_000u32).map(|i| (i % 253) as u8).collect();
        let local = base.join("Cut short.mp4");
        std::fs::write(&local, &bytes).unwrap();
        let mut seen = 0;
        let (id, existing) = lib.upload(&local, "", &mut |n, _| seen = n).unwrap();
        assert!(!existing);
        assert_eq!(pushes.load(Ordering::Relaxed), 2, "cut once, pushed again");
        assert_eq!(std::fs::read(dir.join("Cut short.mp4")).unwrap(), bytes);
        assert_eq!(
            lib.item(&id).unwrap().sha256,
            Some(crate::index::sha256_of(&local, 0).unwrap())
        );
        // The library counted each byte once, and the second push sent only the rest
        // (a push from the start would have sent a million bytes and more).
        assert_eq!(seen, bytes.len() as u64);
        let sent = sent.load(Ordering::Relaxed);
        assert!(sent >= bytes.len() as u64, "{sent}");
        assert!(sent < bytes.len() as u64 + 10_000, "{sent}");
    }

    /// Whether a push goes again is the upload's state to say, not the kind of its error: a
    /// way that breaks with an error of no kind of its own is a cut too. A file that isn't
    /// there on this side ends the upload at once, as does the library's refusal.
    #[test]
    fn a_push_goes_again_however_the_way_broke() {
        let base = idn_common::testing::TempDir::new("lib-streams-broke");
        let dir = base.join("library");
        let server = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let inner = served(&server);
        let pushes = Arc::new(AtomicU64::new(0));
        let pushes2 = pushes.clone();
        let dial = move |bulk: bool| -> io::Result<Box<dyn LibraryStream>> {
            if bulk && pushes2.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(io::Error::other("the connection was lost"));
            }
            inner.dial(bulk)
        };
        let lib = Library::over(dial, Duration::from_secs(5)).unwrap();
        let local = base.join("Welcome.mp4");
        std::fs::write(&local, [5u8; 1000]).unwrap();
        lib.upload(&local, "", &mut |_, _| {}).unwrap();
        assert_eq!(pushes.load(Ordering::Relaxed), 2, "lost once, pushed again");
        assert_eq!(std::fs::read(dir.join("Welcome.mp4")).unwrap(), [5u8; 1000]);

        let nobodys = json!({"token": "nobody", "file_id": "upload:nobody"});
        let gone = base.join("gone.mp4");
        let e = lib.push_offered(&gone, 3, &nobodys, &mut |_, _| {});
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(pushes.load(Ordering::Relaxed), 2, "nothing pushed");
        let e = lib.push_offered(&local, 1000, &nobodys, &mut |_, _| {});
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(pushes.load(Ordering::Relaxed), 3, "refused: not again");
    }

    /// What isn't the protocol is answered or ended, never taken: an unknown operation,
    /// an upload nobody offered, a frame too long, a file outside the library.
    #[test]
    fn a_stream_that_is_not_the_protocol_is_refused() {
        let base = idn_common::testing::TempDir::new("lib-streams-bad");
        let server = LibraryServer::open(&base.join("library"), "MyLibrary").unwrap();
        std::fs::write(base.join("secret.txt"), b"not an item").unwrap();
        let dial = served(&server);
        let ask = |head: Value| {
            let mut s = dial.dial(false).unwrap();
            write_json(s.as_mut(), &head).unwrap();
            read_json(s.as_mut()).unwrap()
        };
        assert_eq!(ask(json!({"op": "format"}))["st"], "unknown");
        for id in ["lib:../secret.txt", "../secret.txt", "upload:x", ""] {
            assert_eq!(
                ask(json!({"op": "fetch", "id": id}))["st"],
                "unknown",
                "{id}"
            );
        }
        let push = json!({"op": "push", "id": "upload:nobody", "name": "x.mp4", "size": 3,
                          "version": "0".repeat(64)});
        assert_eq!(ask(push)["st"], "refused");
        let push = json!({"op": "push", "id": "upload:nobody", "name": "x.mp4", "size": 3,
                          "version": "../../x"});
        assert_eq!(ask(push)["st"], "error");
        // A length with nothing behind it: ended, nothing reserved for it.
        let mut s = dial.dial(false).unwrap();
        s.write_all(&u32::MAX.to_le_bytes()).unwrap();
        let mut rest = Vec::new();
        let _ = s.read_to_end(&mut rest);
        assert!(rest.is_empty());
    }

    /// A file fetched while its version is still being worked out: the library's close ends
    /// it at once, and the client is told why.
    #[test]
    fn a_fetch_ends_when_the_library_closes() {
        let base = idn_common::testing::TempDir::new("lib-close-fetch");
        let dir = base.join("library");
        std::fs::create_dir_all(&dir).unwrap();
        // (Its bytes take minutes to read, and no room on the disk.)
        let big = std::fs::File::create(dir.join("Big.mp4")).unwrap();
        big.set_len(1 << 38).unwrap();
        let server = LibraryServer::open(&dir, "MyLibrary").unwrap();
        let id = server.id_of("Big.mp4").unwrap();
        let mut s = served(&server).dial(false).unwrap();
        let head = json!({"op": "fetch", "id": format!("{}{id}", crate::FILE_PREFIX)});
        write_json(&mut *s, &head).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        server.close().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5)));
        let a = read_json(&mut *s).unwrap();
        assert_eq!(a["st"], "error");
        assert_eq!(a["error"], idn_common::code::LIBRARY_CLOSING);
    }
}
