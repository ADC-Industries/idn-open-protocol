//! The RTMP server of an ingest: what a sender (OBS, a phone) pushes to. It checks the app
//! and the stream key of the listener's address before anything of the push is taken, then
//! hands the stream on to FFmpeg as FLV over a connection inside this machine. (FFmpeg's
//! own server takes whatever name is pushed, so a key in its address kept nobody out, and
//! one connection that said nothing held it.)
//!
//! Plain RTMP with the simple handshake and AMF0 commands, as every encoder speaks it. The
//! key goes over the network as it is: RTMP doesn't encrypt.

use super::IngestStatus;
use idn_common::sync::LockOk as _;
use idn_common::worker::Worker;
use idn_open_protocol::access::limits::{ConnSlots, Logins};
use idn_open_protocol::trust::proto::same_secret;
use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a connection has to name its stream; its place is free again after it.
const TO_PUBLISH: Duration = Duration::from_secs(5);
/// Connections that haven't named their stream yet: in all, and from one address.
const WAITING: (usize, usize) = (16, 4);
/// The bytes of unfinished messages held for one connection: before its key was right, and
/// after (a 4K key picture fits many times).
const HELD: (usize, usize) = (64 << 10, 32 << 20);
/// Chunk streams one connection may use at once (encoders use four or five).
const CHUNK_STREAMS: usize = 64;
/// How many bytes are taken before the sender is told so (an RTMP acknowledgement).
const ACK_EVERY: u32 = 1 << 20;

/// The server: listens for as long as it lives.
pub(super) struct Gate {
    shared: Arc<Shared>,
    /// The local port each push taken is handed on at.
    pushes: Receiver<u16>,
    worker: Worker,
}

struct Shared {
    /// `app/key` as a sender must name it.
    path: String,
    logins: Logins,
    waiting: ConnSlots,
    /// A push is wanted: nothing is being taken in now.
    wanted: AtomicBool,
    /// The sender being taken in.
    live: Mutex<Option<TcpStream>>,
    /// No data for this long: the sender is gone.
    quiet: Duration,
    status: Arc<Mutex<IngestStatus>>,
}

/// The `app/key` of a listener's address, or why it can't be listened at.
pub(super) fn path_of(listen: &str) -> Result<&str, &'static str> {
    let path = idn_common::text::url_parts(listen).map_or("", |p| tidy(p.tail));
    let named = path.split('?').next().unwrap_or("").rsplit_once('/');
    match named {
        Some((app, key)) if !app.is_empty() && !key.is_empty() => Ok(path),
        _ => Err(
            "an RTMP address to listen at needs an app and a stream key: rtmp://0.0.0.0:1935/live/KEY",
        ),
    }
}

fn tidy(path: &str) -> &str {
    path.trim_matches('/')
}

fn bad(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

impl Gate {
    /// Listens at `listen` (`rtmp://HOST[:1935]/app/key`).
    pub(super) fn open(
        listen: &str,
        quiet: Duration,
        status: Arc<Mutex<IngestStatus>>,
    ) -> io::Result<Gate> {
        let path = path_of(listen).map_err(io::Error::other)?.to_owned();
        let host = idn_common::text::url_parts(listen).map_or("", |p| p.host);
        let at = idn_common::net::resolve_with_default(host, 1935)?;
        let listener = TcpListener::bind(&at[..])?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            path,
            logins: Logins::default(),
            waiting: ConnSlots::new(WAITING.0, WAITING.1),
            wanted: AtomicBool::new(false),
            live: Mutex::new(None),
            quiet,
            status,
        });
        let (tx, pushes) = channel();
        let sh = shared.clone();
        let worker = Worker::spawn("idn-rtmp", move |stop| {
            while !stop.load(Ordering::Relaxed) {
                let Some((c, from)) = idn_common::net::accept_or_wait(&listener) else {
                    continue;
                };
                let ip = from.ip();
                if !sh.logins.allowed(ip) {
                    continue;
                }
                let Some(slot) = sh.waiting.take(ip) else {
                    continue;
                };
                let (sh, tx, stop) = (sh.clone(), tx.clone(), stop.clone());
                let _ = std::thread::Builder::new()
                    .name("idn-rtmp-push".into())
                    .spawn(move || {
                        let served = named(&c, ip, &sh);
                        drop(slot);
                        if let Ok(chunks) = served {
                            let _ = taken(&c, chunks, &sh, &tx, &stop);
                        }
                        let _ = c.shutdown(Shutdown::Both);
                    });
            }
        })?;
        Ok(Gate {
            shared,
            pushes,
            worker,
        })
    }

    /// Waits for a push with the right key, any before it given up: the local port its
    /// stream is read from, as FLV. `None` once `stop` is set.
    pub(super) fn next(&self, stop: &AtomicBool) -> Option<u16> {
        self.give_up();
        self.shared.wanted.store(true, Ordering::Relaxed);
        while !stop.load(Ordering::Relaxed) {
            match self.pushes.recv_timeout(Duration::from_millis(100)) {
                Ok(port) => return Some(port),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return None,
            }
        }
        None
    }

    fn give_up(&self) {
        if let Some(c) = self.shared.live.lock_ok().take() {
            let _ = c.shutdown(Shutdown::Both);
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.worker.stop();
        self.give_up();
    }
}

/// Reads a connection up to the name of its stream, and checks that: what follows can be
/// read from what is given back.
fn named(c: &TcpStream, ip: IpAddr, sh: &Shared) -> io::Result<Chunks<BufReader<Timed>>> {
    c.set_nonblocking(false)?;
    let _ = c.set_nodelay(true);
    c.set_write_timeout(Some(TO_PUBLISH))?;
    let mut w = c;
    let mut r = BufReader::new(Timed {
        c: c.try_clone()?,
        until: Some(Instant::now() + TO_PUBLISH),
        each: sh.quiet,
    });
    shake_hands(&mut r, &mut w)?;
    let mut chunks = Chunks::new(r, HELD.0);
    let mut app = String::new();
    let key = loop {
        let Some(cmd) = Command::of(&chunks.next()?) else {
            continue;
        };
        match cmd.name.as_str() {
            "connect" => {
                app = cmd.arg;
                w.write_all(&connected(cmd.txn))?;
            }
            "createStream" => w.write_all(&stream_made(cmd.txn))?,
            "FCPublish" => w.write_all(&message(3, 20, &string("onFCPublish")))?,
            "publish" => break cmd.arg,
            _ => {}
        }
    };
    // (Counted before it is compared: tries sent at once don't slip under the limit.)
    if !sh.logins.attempt(ip) {
        return Err(bad("too many wrong keys"));
    }
    let given = format!("{}/{}", tidy(&app), tidy(&key));
    if !same_secret(given.as_bytes(), sh.path.as_bytes()) {
        let _ = w.write_all(&publishing("error", "NetStream.Publish.Denied", "refused"));
        idn_common::log::log(&format!(
            "stream input: a push from {ip} refused: the wrong app or stream key"
        ));
        let mut st = sh.status.lock_ok();
        st.refused += 1;
        if sh.wanted.load(Ordering::Relaxed) {
            st.state = "waiting: a push with the wrong stream key was refused".into();
        }
        return Err(bad("wrong key"));
    }
    sh.logins.succeeded(ip);
    Ok(chunks)
}

/// Hands the stream of a connection that named it right on as FLV, until either end is gone.
fn taken(
    c: &TcpStream,
    mut chunks: Chunks<BufReader<Timed>>,
    sh: &Shared,
    pushes: &Sender<u16>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let mut w = c;
    let inner = TcpListener::bind("127.0.0.1:0")?;
    inner.set_nonblocking(true)?;
    let port = inner.local_addr()?.port();
    let kept = c.try_clone()?;
    if !sh.wanted.swap(false, Ordering::Relaxed) {
        // (Another sender's stream is being taken in.)
        return w.write_all(&publishing("error", "NetStream.Publish.BadName", "in use"));
    }
    *sh.live.lock_ok() = Some(kept);
    if stop.load(Ordering::Relaxed) || pushes.send(port).is_err() {
        return Ok(());
    }
    let until = Instant::now() + TO_PUBLISH;
    let mut flv = loop {
        if stop.load(Ordering::Relaxed) || Instant::now() > until {
            return Ok(());
        }
        if let Some((s, _)) = idn_common::net::accept_or_wait(&inner) {
            break s;
        }
    };
    drop(inner);
    flv.set_nonblocking(false)?;
    let _ = flv.set_nodelay(true);
    flv.set_write_timeout(Some(sh.quiet))?;
    w.write_all(&publishing("status", "NetStream.Publish.Start", "started"))?;
    chunks.r.get_mut().until = None;
    chunks.most = HELD.1;
    let (mut started, mut acked) = (false, chunks.count);
    loop {
        let m = chunks.next()?;
        if chunks.count.wrapping_sub(acked) >= ACK_EVERY {
            acked = chunks.count;
            w.write_all(&message(2, 3, &acked.to_be_bytes()))?;
        }
        if matches!(m.kind, 8 | 9 | 18) {
            let tag = flv_tag(&m);
            if !std::mem::replace(&mut started, true) {
                flv.write_all(&flv_header(&m))?;
            }
            flv.write_all(&tag)?;
        } else if Command::of(&m)
            .is_some_and(|c| matches!(&*c.name, "FCUnpublish" | "closeStream" | "deleteStream"))
        {
            return Ok(());
        }
    }
}

/// A connection read with a time limit: until a moment, else for each read.
struct Timed {
    c: TcpStream,
    until: Option<Instant>,
    each: Duration,
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = match self.until {
            Some(at) => at.saturating_duration_since(Instant::now()),
            None => self.each,
        };
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.c.set_read_timeout(Some(left))?;
        self.c.read(buf)
    }
}

/// The simple handshake: the sender's own 1536 bytes sent back to it.
fn shake_hands(r: &mut impl Read, w: &mut impl Write) -> io::Result<()> {
    let mut c01 = [0u8; 1537];
    r.read_exact(&mut c01)?;
    if c01[0] != 3 {
        return Err(bad("not plain RTMP"));
    }
    let mut s = vec![0u8; 1537];
    s[0] = 3;
    s.extend_from_slice(&c01[1..]);
    w.write_all(&s)?;
    // What it sends back of ours says nothing.
    r.read_exact(&mut c01[1..])
}

/// A whole RTMP message.
struct Message {
    kind: u8,
    ts: u32,
    body: Vec<u8>,
}

/// What is known of one chunk stream.
#[derive(Default)]
struct ChunkStream {
    /// The last header's time field: a moment, or the step from the message before.
    field: u32,
    ts: u32,
    len: usize,
    kind: u8,
    part: Vec<u8>,
}

/// Messages out of RTMP's chunks.
struct Chunks<R> {
    r: R,
    /// The sender's chunk size.
    size: usize,
    streams: HashMap<u32, ChunkStream>,
    /// Bytes of unfinished messages held, and the most there may be.
    held: usize,
    most: usize,
    /// Bytes read, as acknowledgements count them.
    count: u32,
}

impl<R: Read> Chunks<R> {
    fn new(r: R, most: usize) -> Self {
        Chunks {
            r,
            size: 128,
            streams: HashMap::new(),
            held: 0,
            most,
            count: 0,
        }
    }

    /// `N` bytes as a big-endian number.
    fn number<const N: usize>(&mut self) -> io::Result<u32> {
        let mut b = [0u8; N];
        self.r.read_exact(&mut b)?;
        self.count = self.count.wrapping_add(N as u32);
        Ok(b.iter().fold(0, |n, b| n << 8 | u32::from(*b)))
    }

    fn next(&mut self) -> io::Result<Message> {
        loop {
            let first = self.number::<1>()?;
            let id = match first & 63 {
                0 => 64 + self.number::<1>()?,
                1 => 64 + self.number::<1>()? + 256 * self.number::<1>()?,
                n => n,
            };
            if !self.streams.contains_key(&id) && self.streams.len() >= CHUNK_STREAMS {
                return Err(bad("too many chunk streams"));
            }
            let mut s = self.streams.remove(&id).unwrap_or_default();
            let form = first >> 6;
            if form < 3 {
                self.held -= s.part.len();
                s.part.clear();
                s.field = self.number::<3>()?;
                if form < 2 {
                    s.len = self.number::<3>()? as usize;
                    s.kind = self.number::<1>()? as u8;
                }
                if form == 0 {
                    self.number::<4>()?;
                }
            }
            let time = if s.field == 0xff_ffff {
                self.number::<4>()?
            } else {
                s.field
            };
            // (The first chunk of a message has its time; those after it only repeat it.)
            if s.part.is_empty() {
                s.ts = if form == 0 {
                    time
                } else {
                    s.ts.wrapping_add(time)
                };
            }
            let n = (s.len - s.part.len()).min(self.size);
            if s.len > self.most || self.held + n > self.most {
                return Err(bad("a message too long"));
            }
            // (Room is made as the bytes come.)
            if (&mut self.r).take(n as u64).read_to_end(&mut s.part)? < n {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.count = self.count.wrapping_add(n as u32);
            self.held += n;
            let whole = s.part.len() == s.len;
            let body = if whole {
                self.held -= s.len;
                std::mem::take(&mut s.part)
            } else {
                Vec::new()
            };
            let (kind, ts) = (s.kind, s.ts);
            self.streams.insert(id, s);
            if !whole {
                continue;
            }
            if kind != 1 {
                return Ok(Message { kind, ts, body });
            }
            // The sender's new chunk size.
            let size = body
                .first_chunk::<4>()
                .map_or(0, |b| u32::from_be_bytes(*b));
            if size == 0 || size > i32::MAX as u32 {
                return Err(bad("a wrong chunk size"));
            }
            self.size = size as usize;
        }
    }
}

/// AMF0 values read from the front.
struct Amf<'a>(&'a [u8]);

impl<'a> Amf<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    /// A text with its length before it, as an object's names are.
    fn text(&mut self) -> Option<&'a str> {
        let n = u16::from_be_bytes(*self.take(2)?.first_chunk()?);
        std::str::from_utf8(self.take(n.into())?).ok()
    }

    fn string(&mut self) -> Option<&'a str> {
        (self.take(1)? == [2]).then(|| self.text())?
    }

    fn number(&mut self) -> Option<f64> {
        let v = self.take(9)?;
        (v[0] == 0).then(|| v[1..].first_chunk().map(|b| f64::from_be_bytes(*b)))?
    }

    /// Past one value, at most eight deep.
    fn skip(&mut self, depth: usize) -> Option<()> {
        if depth > 8 {
            return None;
        }
        match self.take(1)?[0] {
            0 => self.take(8).map(drop),
            1 => self.take(1).map(drop),
            2 => self.text().map(drop),
            5 | 6 => Some(()),
            kind @ (3 | 8) => {
                if kind == 8 {
                    self.take(4)?;
                }
                while !self.text()?.is_empty() {
                    self.skip(depth + 1)?;
                }
                self.take(1).map(drop)
            }
            10 => {
                let n = u32::from_be_bytes(*self.take(4)?.first_chunk()?);
                (0..n).try_for_each(|_| self.skip(depth + 1))
            }
            11 => self.take(10).map(drop),
            _ => None,
        }
    }

    /// The text named `name` of the object at the front.
    fn text_in_object(&mut self, name: &str) -> Option<&'a str> {
        if self.take(1)? != [3] {
            return None;
        }
        loop {
            match self.text()? {
                "" => return None,
                k if k == name => return self.string(),
                _ => self.skip(0)?,
            }
        }
    }
}

/// A command of the sender's. (No `Debug`: `arg` may be the key.)
struct Command {
    name: String,
    txn: f64,
    /// `connect`: the app; `publish`: the stream's name.
    arg: String,
}

impl Command {
    fn of(m: &Message) -> Option<Command> {
        let mut a = Amf(match m.kind {
            20 => &m.body,
            // (In AMF3's wrapping: the same after a byte.)
            17 => m.body.get(1..)?,
            _ => return None,
        });
        let name = a.string()?.to_owned();
        let txn = a.number().unwrap_or(0.0);
        let arg = match &*name {
            "connect" => a.text_in_object("app"),
            "publish" => a.skip(0).and_then(|()| a.string()),
            _ => None,
        };
        Some(Command {
            arg: arg.unwrap_or_default().to_owned(),
            name,
            txn,
        })
    }
}

fn text(s: &str) -> Vec<u8> {
    [&(s.len() as u16).to_be_bytes()[..], s.as_bytes()].concat()
}

fn string(s: &str) -> Vec<u8> {
    [&[2u8][..], &text(s)].concat()
}

fn number(n: f64) -> Vec<u8> {
    [&[0u8][..], &n.to_be_bytes()].concat()
}

/// An object of texts.
fn object(of: &[(&str, &str)]) -> Vec<u8> {
    let mut b = vec![3];
    for (k, v) in of {
        b.extend([text(k), string(v)].concat());
    }
    b.extend([0, 0, 9]);
    b
}

/// A message to the sender in one chunk (they are all shorter than the chunk size it is
/// told first).
fn message(chunk_stream: u8, kind: u8, body: &[u8]) -> Vec<u8> {
    let mut m = vec![chunk_stream, 0, 0, 0];
    m.extend(&(body.len() as u32).to_be_bytes()[1..]);
    m.extend([kind, 0, 0, 0, 0]);
    m.extend(body);
    m
}

/// The answer to `connect`, after the window, the sender's bandwidth and our chunk size.
fn connected(txn: f64) -> Vec<u8> {
    let window = 2_500_000u32.to_be_bytes();
    [
        message(2, 5, &window),
        message(2, 6, &[&window[..], &[2]].concat()),
        message(2, 1, &4096u32.to_be_bytes()),
        message(
            3,
            20,
            &[
                string("_result"),
                number(txn),
                object(&[("fmsVer", "FMS/3,0,1,123")]),
                object(&[
                    ("level", "status"),
                    ("code", "NetConnection.Connect.Success"),
                    ("description", "connected"),
                ]),
            ]
            .concat(),
        ),
    ]
    .concat()
}

/// The answer to `createStream`: stream 1.
fn stream_made(txn: f64) -> Vec<u8> {
    let body = [string("_result"), number(txn), vec![5], number(1.0)].concat();
    message(3, 20, &body)
}

/// What becomes of a `publish`.
fn publishing(level: &str, code: &str, why: &str) -> Vec<u8> {
    let info = object(&[("level", level), ("code", code), ("description", why)]);
    let body = [string("onStatus"), number(0.0), vec![5], info].concat();
    let mut m = message(5, 20, &body);
    // (On the stream made, 1; the number is little-endian.)
    m[8] = 1;
    m
}

/// FLV's header, saying which of sound and pictures come: as the first message, the
/// stream's description, has them; both where it doesn't say.
fn flv_header(first: &Message) -> [u8; 13] {
    let says = |what: &[u8]| first.kind == 18 && first.body.windows(what.len()).any(|w| w == what);
    let has = match (says(b"audiocodecid"), says(b"videocodecid")) {
        (true, false) => 4,
        (false, true) => 1,
        _ => 5,
    };
    [b'F', b'L', b'V', 1, has, 0, 0, 0, 9, 0, 0, 0, 0]
}

/// A message as an FLV tag: the same bytes with another header.
fn flv_tag(m: &Message) -> Vec<u8> {
    let mut body = &m.body[..];
    if m.kind == 18 {
        body = body
            .strip_prefix(&string("@setDataFrame")[..])
            .unwrap_or(body);
    }
    let mut t = Vec::with_capacity(body.len() + 15);
    t.push(m.kind);
    t.extend(&(body.len() as u32).to_be_bytes()[1..]);
    let ts = m.ts.to_be_bytes();
    t.extend([ts[1], ts[2], ts[3], ts[0], 0, 0, 0]);
    t.extend(body);
    t.extend((body.len() as u32 + 11).to_be_bytes());
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The commands a sender opens with, as one run of bytes after its handshake.
    fn opening(app: &str, key: &str) -> Vec<u8> {
        let mut b = vec![3u8];
        b.extend([7u8; 1536 * 2]);
        let connect = [string("connect"), number(1.0), object(&[("app", app)])].concat();
        let make = [string("createStream"), number(2.0), vec![5]].concat();
        let publish = [
            string("publish"),
            number(3.0),
            vec![5],
            string(key),
            string("live"),
        ]
        .concat();
        for body in [connect, make, publish] {
            b.extend(chunked(3, 20, 0, &body, 128));
        }
        b
    }

    /// A message in chunks of `size`.
    fn chunked(id: u8, kind: u8, ts: u32, body: &[u8], size: usize) -> Vec<u8> {
        let mut b = vec![id];
        b.extend(&ts.to_be_bytes()[1..]);
        b.extend(&(body.len() as u32).to_be_bytes()[1..]);
        b.extend([kind, 1, 0, 0, 0]);
        for (i, c) in body.chunks(size).enumerate() {
            if i > 0 {
                b.push(0xc0 | id);
            }
            b.extend(c);
        }
        b
    }

    fn gate() -> (Gate, u16, Arc<Mutex<IngestStatus>>) {
        let port = idn_common::testing::test_port();
        let st = Arc::new(Mutex::new(IngestStatus::default()));
        let url = format!("rtmp://127.0.0.1:{port}/live/test");
        let g = Gate::open(&url, Duration::from_secs(5), st.clone()).expect("listening");
        (g, port, st)
    }

    fn push(port: u16, app: &str, key: &str) -> TcpStream {
        let mut c = TcpStream::connect(("127.0.0.1", port)).expect("connected");
        c.write_all(&opening(app, key)).expect("sent");
        c
    }

    /// A push with the wrong key, or to the wrong app, is refused and gives nothing; one
    /// with the right key is handed on, while a connection that says nothing waits.
    #[test]
    fn only_the_right_key_is_taken() {
        let (g, port, st) = gate();
        let stop = AtomicBool::new(false);
        let _silent = TcpStream::connect(("127.0.0.1", port)).expect("connected");
        let taken = std::thread::spawn(move || (g.next(&stop), g));
        let mut wrong = [push(port, "live", "wrong"), push(port, "other", "test")];
        for c in &mut wrong {
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            // (Closed by the server: it ends, or is reset.)
            let _ = c.read_to_end(&mut Vec::new());
        }
        assert!(!taken.is_finished(), "a wrong key was taken");
        assert_eq!(st.lock_ok().refused, 2);
        let mut c = push(port, "live", "test");
        let (inner, _g) = taken.join().unwrap();
        let inner = inner.expect("taken");
        let mut flv = TcpStream::connect(("127.0.0.1", inner)).expect("handed on");
        c.write_all(&chunked(4, 9, 40, &[0x17; 300], 128)).unwrap();
        let mut got = [0u8; 13 + 11 + 300 + 4];
        flv.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        flv.read_exact(&mut got).expect("its picture as FLV");
        assert_eq!(&got[..5], b"FLV\x01\x05");
        assert_eq!(&got[13..24], [9, 0, 1, 44, 0, 0, 40, 0, 0, 0, 0]);
        assert_eq!(got[24..324], [0x17; 300]);
    }

    /// An address that keeps trying keys isn't heard any more, with the right one either.
    #[test]
    fn wrong_keys_are_limited() {
        let (g, port, _) = gate();
        for _ in 0..5 {
            let mut c = push(port, "live", "guess");
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let _ = c.read_to_end(&mut Vec::new());
        }
        let _right = push(port, "live", "test");
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(700));
            s.store(true, Ordering::Relaxed);
        });
        assert_eq!(g.next(&stop), None);
    }

    /// Two messages with their chunks mixed, one with a long time, and a new chunk size.
    #[test]
    fn chunks_are_put_together() {
        let (a, b) = (vec![1u8; 200], vec![2u8; 150]);
        let (ca, cb) = (chunked(4, 9, 5, &a, 128), chunked(6, 8, 7, &b, 128));
        let mut wire = Vec::new();
        for (c, at) in [(&ca, 12 + 128), (&cb, 12 + 128)] {
            wire.extend(&c[..at]);
        }
        wire.extend(&ca[12 + 128..]);
        wire.extend(&cb[12 + 128..]);
        wire.extend(chunked(2, 1, 0, &1000u32.to_be_bytes(), 128));
        // 10 ms after the last of its stream, the same length and kind.
        wire.extend([0x84, 0, 0, 10]);
        wire.extend(&a);
        let mut c = Chunks::new(&wire[..], 1000);
        for (kind, ts, body) in [(9, 5, &a), (8, 7, &b), (9, 15, &a)] {
            let m = c.next().unwrap();
            assert_eq!((m.kind, m.ts, &m.body), (kind, ts, body));
        }
        assert_eq!(c.held, 0);
        // Longer than may be held: refused by its header.
        let long = chunked(4, 9, 0, &[0; 1001], 128);
        assert!(Chunks::new(&long[..12], 1000).next().is_err());
    }

    #[test]
    fn a_listeners_address_has_an_app_and_a_key() {
        assert_eq!(path_of("rtmp://0.0.0.0:1935/live/KEY"), Ok("live/KEY"));
        assert_eq!(path_of("rtmp://h/a/b/KEY?x=1"), Ok("a/b/KEY?x=1"));
        for no in [
            "rtmp://0.0.0.0",
            "rtmp://0.0.0.0/live",
            "rtmp://0.0.0.0/live/",
        ] {
            assert!(path_of(no).is_err(), "{no}");
        }
    }
}
