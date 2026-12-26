//! An OMT receiver (spec/extensions/idn-omt.md §O.4): two TCP connections to the source,
//! one for video and metadata, one for audio, each subscribing to what it carries; the
//! video decoded from VMX to UYVY. Connects again by itself (finding the source again by
//! name each time, on a helper thread: the address found last is tried meanwhile, so a
//! connection's thread never waits long on a lookup and stops when asked; the connect
//! itself watched in short steps, so it stops when asked too).

use crate::vmx::{Profile, Vmx};
use crate::wire::{self, Frame, msg};
use idn_common::sync::LockOk as _;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver as Rx, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A decoded picture: UYVY (8-bit 4:2:2, limited range), its alpha plane after it when
/// `alpha`. An interlaced picture is a whole frame, its two fields woven.
#[derive(Debug, Clone)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rate: (u32, u32),
    pub alpha: bool,
    /// The alpha is premultiplied (the sender said so); straight otherwise.
    pub premultiplied: bool,
    pub interlaced: bool,
    /// Its colour matrix as the sender gave it: 601 or 709 (a sender saying nothing: 709
    /// from 720 lines, 601 below, as VMX codes it).
    pub color_space: u16,
    /// A preview (an eighth of each side: [`Receiver::set_preview`]), not the whole
    /// picture.
    pub preview: bool,
    /// The sender's timestamp, 100 ns (its own clock).
    pub timestamp: i64,
    /// When it came in, before it was decoded: this machine's monotonic clock, ns
    /// (`idn_open_protocol::ptp::mono_ns`).
    pub arrived: i64,
    pub uyvy: Vec<u8>,
    /// The frame's own metadata, if it had some.
    pub metadata: Option<String>,
}

/// What arrives.
#[derive(Debug, Clone)]
pub enum Event {
    Connected,
    Disconnected(String),
    Video(Picture),
    Audio {
        sample_rate: u32,
        channels: Vec<Vec<f32>>,
        /// The sender's timestamp, 100 ns (its own clock).
        timestamp: i64,
        /// When it came in: as [`Picture::arrived`].
        arrived: i64,
    },
    /// The sender's metadata (who it is: `<OMTInfo …/>`, or the application's).
    Metadata(String),
}

/// Where the source is: "HOST (NAME)" (found on mDNS), or `omt://host:port` / `host:port`.
pub fn resolve(source: &str) -> io::Result<SocketAddr> {
    let s = source.trim();
    let hostport = s.strip_prefix("omt://").unwrap_or(s);
    if !hostport.contains('(')
        && let Ok(mut a) = hostport.to_socket_addrs()
        && let Some(a) = a.next()
    {
        return Ok(a);
    }
    let found = idn_open_protocol::discovery::service::find(wire::SERVICE, Duration::from_secs(2));
    found
        .into_iter()
        .find(|f| f.instance.eq_ignore_ascii_case(s))
        .map(|f| SocketAddr::from((f.addr, f.port)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no OMT source {s:?}")))
}

/// The OMT sources on the network (their full names, sorted).
pub fn sources(timeout: Duration) -> Vec<String> {
    let mut v: Vec<String> = idn_open_protocol::discovery::service::find(wire::SERVICE, timeout)
        .into_iter()
        .map(|f| f.instance)
        .collect();
    v.sort();
    v.dedup();
    v
}

struct Shared {
    source: String,
    events: SyncSender<Event>,
    /// The video connection, for sending tally and metadata.
    video_out: Mutex<Option<TcpStream>>,
    /// The audio connection, shut down when the receiver is dropped (its thread waits in a
    /// read for up to 10 s, the connection kept that long).
    audio_in: Mutex<Option<TcpStream>>,
    tally: Mutex<(bool, bool)>,
    /// Previews asked for ([`Receiver::set_preview`]).
    preview: AtomicBool,
    stop: AtomicBool,
    /// Decoded pictures waiting to be taken: at most [`PICTURES_WAITING`] (16 of 8K
    /// pictures was gigabytes).
    pictures: std::sync::atomic::AtomicUsize,
}

/// Decoded pictures that may wait at once (more are dropped: the program is behind).
const PICTURES_WAITING: usize = 2;
/// The largest picture taken, in pixels (as IDN's own SpeedHQ).
const MAX_PIXELS: usize = idn_open_protocol::shq::Limits::MAX_PIXELS as usize;
/// TCP keepalive on the receiver's connections: the first probe after this long without
/// traffic, then one every [`KEEPALIVE_INTERVAL`], `KEEPALIVE_PROBES` unanswered ending
/// the connection (a source gone without closing: noticed within about 25 s).
const KEEPALIVE_IDLE: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
const KEEPALIVE_PROBES: u32 = 3;

/// Turns on TCP keepalive ([`KEEPALIVE_IDLE`]): OMT has no keepalive message and a quiet
/// connection is no failure, so a source that vanished (power loss, cable pull) is noticed
/// only this way.
fn keepalive(s: &TcpStream) {
    idn_open_protocol::transport::keepalive_every(
        socket2::SockRef::from(s),
        KEEPALIVE_IDLE,
        KEEPALIVE_INTERVAL,
        KEEPALIVE_PROBES,
    );
}

/// How long a connection's thread waits for a fresh lookup when it has an address found
/// before (then tried while the lookup goes on behind).
const LOOKUP_WAIT: Duration = Duration::from_millis(200);
/// How long it waits at most with no address found before (then it tries again later;
/// the lookup's answer is taken then).
const LOOKUP_LONGEST: Duration = Duration::from_secs(10);
/// How often a thread waiting on a lookup looks whether it was asked to stop.
const LOOKUP_STEP: Duration = Duration::from_millis(50);
/// How old a lookup's answer, waiting to be taken, may be and still be used as found now:
/// about what a named source's lookup takes, so no older than one asked for now would
/// be. An older one (it waited through a connection, or a backoff of up to 16 s) only
/// stands in while a fresh lookup is made.
const LOOKUP_FRESH: Duration = Duration::from_secs(2);

/// How long a connect may take at most.
const CONNECT_LONGEST: Duration = Duration::from_secs(2);
/// How often a connect under way looks whether it was asked to stop.
const CONNECT_STEP: Duration = Duration::from_millis(50);

/// A TCP connection to `addr` within `longest`, given up within about [`CONNECT_STEP`]
/// once `stop` is set: started without blocking and then looked at in short steps (a
/// blocking connect heard a stop only when it ended, up to 2 s later). A connect given up
/// is closed at once (its socket dropped).
fn connect(addr: &SocketAddr, longest: Duration, stop: &AtomicBool) -> io::Result<TcpStream> {
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};
    let s = Socket::new(
        Domain::for_address(*addr),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    let to = SockAddr::from(*addr);
    let mut started = false;
    watch_connect(longest, stop, |step| {
        if !started {
            started = true;
            // Waits one step at most; past it the connect goes on, looked at below.
            return match s.connect_timeout(&to, step) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => Ok(false),
                Err(e) => Err(e),
            };
        }
        // A connect that failed says why here; one that is through has its peer.
        if let Some(e) = s.take_error()? {
            return Err(e);
        }
        Ok(s.peer_addr().is_ok())
    })?;
    // (Left in either mode by a connect that went on past its first step.)
    s.set_nonblocking(false)?;
    Ok(s.into())
}

/// Looks at a connect under way until `connected(step)` says it is through (`Ok(true)`;
/// it may wait up to `step`), and between looks whether `stop` was set: `Err` when it
/// fails, when `stop` is set (`Interrupted`) or past `longest` (`TimedOut`).
fn watch_connect(
    longest: Duration,
    stop: &AtomicBool,
    mut connected: impl FnMut(Duration) -> io::Result<bool>,
) -> io::Result<()> {
    let until = std::time::Instant::now() + longest;
    loop {
        if connected(CONNECT_STEP)? {
            return Ok(());
        }
        if stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "connection timed out",
            ));
        }
        std::thread::sleep(left.min(CONNECT_STEP));
    }
}

/// Finding the source for one connection's thread ([`resolve`], on a helper thread): the
/// thread waits on it in short steps, looking at the stop flag, and with an address found
/// before it waits only [`LOOKUP_WAIT`] and then uses that one while the lookup goes on
/// (a named source's lookup takes 2 s, and a host name's may take longer: after a drop
/// the thread sat in it, deaf to a stop, about 4 s with the connection's own wait).
struct Lookup {
    source: String,
    /// How the source is found (`resolve`; the tests' a stand-in).
    find: fn(&str) -> io::Result<SocketAddr>,
    /// The address found last.
    last: Option<SocketAddr>,
    /// A lookup running on its helper thread: its answer comes here, with when it came.
    pending: Option<Rx<(std::time::Instant, io::Result<SocketAddr>)>>,
}

impl Lookup {
    fn new(source: &str, find: fn(&str) -> io::Result<SocketAddr>) -> Lookup {
        Lookup {
            source: source.to_owned(),
            find,
            last: None,
            pending: None,
        }
    }

    /// The address to connect to now: a lookup's answer if one is in (a fresh lookup
    /// started and waited for briefly, or until it ends with no address found before),
    /// else the address found last. `Err` when the lookup says so, when `stop` was set
    /// meanwhile, or when it takes longer than [`LOOKUP_LONGEST`] with no address to use.
    fn address(&mut self, stop: &AtomicBool) -> io::Result<SocketAddr> {
        let mut answer = self.answer_in();
        if answer.is_none() {
            if self.pending.is_none() && !self.start() {
                // (No helper thread: looked up here, as before.)
                answer = Some((self.find)(&self.source));
            } else {
                let wait = if self.last.is_some() {
                    LOOKUP_WAIT
                } else {
                    LOOKUP_LONGEST
                };
                answer = self.wait(stop, wait);
            }
        }
        match answer {
            Some(Ok(a)) => {
                self.last = Some(a);
                Ok(a)
            }
            Some(Err(e)) => Err(e),
            None if stop.load(Ordering::Relaxed) => {
                Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"))
            }
            None => self.last.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("looking for OMT source {:?} took too long", self.source),
                )
            }),
        }
    }

    /// A lookup's answer, if one finished (its helper then done with). One older than
    /// [`LOOKUP_FRESH`] is not taken as the answer (it could sit through a
    /// connection or a backoff and then be used as found now): an address in it becomes
    /// the one found last, and a fresh lookup is made.
    fn answer_in(&mut self) -> Option<io::Result<SocketAddr>> {
        let rx = self.pending.as_ref()?;
        match rx.try_recv() {
            Ok((came, a)) => {
                self.pending = None;
                if came.elapsed() <= LOOKUP_FRESH {
                    return Some(a);
                }
                if let Ok(addr) = a {
                    self.last = Some(addr);
                }
                None
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }

    /// A lookup started on a helper thread; `false` if no thread could be made.
    fn start(&mut self) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        let (source, find) = (self.source.clone(), self.find);
        let made = std::thread::Builder::new()
            .name("idn-omt-lookup".into())
            .spawn(move || {
                let a = find(&source);
                let _ = tx.send((std::time::Instant::now(), a));
            });
        if made.is_ok() {
            self.pending = Some(rx);
        }
        made.is_ok()
    }

    /// The running lookup's answer, waited for up to `longest` in short steps; `None` if
    /// it isn't in by then or `stop` is set.
    fn wait(&mut self, stop: &AtomicBool, longest: Duration) -> Option<io::Result<SocketAddr>> {
        let until = std::time::Instant::now() + longest;
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            let rx = self.pending.as_ref()?;
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            match rx.recv_timeout(left.min(LOOKUP_STEP)) {
                // (Come while waited for: fresh.)
                Ok((_, a)) => {
                    self.pending = None;
                    return Some(a);
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    self.pending = None;
                    return None;
                }
            }
        }
    }
}

/// A receiver of one OMT source; stops when dropped.
pub struct Receiver {
    sh: Arc<Shared>,
    events: Rx<Event>,
}

impl Receiver {
    /// Receives `source` ([`resolve`]): its video (decoded) and metadata, and its audio
    /// when `audio`.
    pub fn start(source: &str, audio: bool) -> io::Result<Receiver> {
        let (tx, rx) = sync_channel(16);
        let sh = Arc::new(Shared {
            source: source.to_owned(),
            events: tx,
            video_out: Mutex::new(None),
            audio_in: Mutex::new(None),
            tally: Mutex::new((false, false)),
            preview: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            pictures: std::sync::atomic::AtomicUsize::new(0),
        });
        let s = sh.clone();
        std::thread::Builder::new()
            .name("idn-omt-recv-video".into())
            .spawn(move || run(&s, true))?;
        if audio {
            let s = sh.clone();
            // (The video thread already running is stopped if this one can't start: it
            // reconnected for ever with no receiver to stop it.)
            if let Err(e) = std::thread::Builder::new()
                .name("idn-omt-recv-audio".into())
                .spawn(move || run(&s, false))
            {
                sh.stop.store(true, Ordering::Relaxed);
                return Err(e);
            }
        }
        Ok(Receiver { sh, events: rx })
    }

    /// The next event, waiting up to `timeout`.
    pub fn recv(&self, timeout: Duration) -> Option<Event> {
        let e = self.events.recv_timeout(timeout).ok()?;
        if matches!(e, Event::Video(_)) {
            self.sh.pictures.fetch_sub(1, Ordering::Relaxed);
        }
        Some(e)
    }

    /// Tells the source whether it is on program and/or preview (its tally light).
    pub fn set_tally(&self, program: bool, preview: bool) {
        // (The connection held while the value changes: one being made reads the values
        // under the same lock, so a change in between isn't lost.)
        let mut out = self.sh.video_out.lock_ok();
        let mut t = self.sh.tally.lock_ok();
        if *t != (program, preview) {
            *t = (program, preview);
            drop(t);
            if let Some(s) = out.as_mut() {
                let _ = Frame::metadata(msg::tally(program, preview), 0).write(s, None);
            }
        }
    }

    /// Asks the source for previews only (an eighth of each side, from the start of each
    /// coded frame: thumbnails at a fraction of the bandwidth and decoding), or the whole
    /// pictures again. Kept across reconnects. A source that doesn't send previews goes on
    /// sending whole pictures; [`Picture::preview`] says which came.
    pub fn set_preview(&self, on: bool) {
        let mut out = self.sh.video_out.lock_ok();
        if self.sh.preview.swap(on, Ordering::Relaxed) != on
            && let Some(s) = out.as_mut()
        {
            let m = if on {
                msg::PREVIEW_ON
            } else {
                msg::PREVIEW_OFF
            };
            let _ = Frame::metadata(m, 0).write(s, None);
        }
    }

    /// Sends a metadata message to the source.
    pub fn send_metadata(&self, xml: &str) {
        send(&self.sh, xml);
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.sh.stop.store(true, Ordering::Relaxed);
        if let Some(s) = self.sh.video_out.lock_ok().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(s) = self.sh.audio_in.lock_ok().take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

fn send(sh: &Shared, xml: &str) {
    if let Some(s) = sh.video_out.lock_ok().as_mut() {
        let _ = Frame::metadata(xml, 0).write(s, None);
    }
}

fn emit(sh: &Shared, e: Event) {
    // Pictures are dropped when the program falls behind; everything else waits.
    match e {
        Event::Video(_) => {
            if sh.pictures.fetch_add(1, Ordering::Relaxed) >= PICTURES_WAITING
                || sh.events.try_send(e).is_err()
            {
                sh.pictures.fetch_sub(1, Ordering::Relaxed);
            }
        }
        e => {
            let _ = sh.events.send(e);
        }
    }
}

/// One connection (video and metadata, or audio), connected again after a failure.
fn run(sh: &Arc<Shared>, video: bool) {
    let mut codec: Option<Vmx> = None;
    // Connections that ended within a second running (a source at its limit refusing):
    // the wait grows, 1 s doubling to 16 s (refused receivers kept trying).
    let mut quick = 0u32;
    let mut lookup = Lookup::new(&sh.source, resolve);
    let mut too_large = idn_open_protocol::log::Throttle::new(Duration::from_secs(30));
    while !sh.stop.load(Ordering::Relaxed) {
        // From the connection, not before the lookup: a named source's lookup takes its
        // 2 s whatever happens (such receivers never backed off), and a
        // source that is down (no connection) is tried every second as before.
        let mut connected: Option<std::time::Instant> = None;
        let r = (|| -> io::Result<()> {
            let addr = lookup.address(&sh.stop)?;
            let s = connect(&addr, CONNECT_LONGEST, &sh.stop)?;
            connected = Some(std::time::Instant::now());
            s.set_nodelay(true)?;
            keepalive(&s);
            let mut w = s.try_clone()?;
            w.set_write_timeout(Some(Duration::from_secs(5)))?;
            if video {
                // The handshake and the connection put in place under one lock with what
                // set_preview / set_tally change.
                let mut out = sh.video_out.lock_ok();
                // (Previews asked for before the video, as OMT's own receiver does.)
                if sh.preview.load(Ordering::Relaxed) {
                    Frame::metadata(msg::PREVIEW_ON, 0).write(&mut w, None)?;
                }
                for m in [msg::SUBSCRIBE_METADATA, msg::SUBSCRIBE_VIDEO] {
                    Frame::metadata(m, 0).write(&mut w, None)?;
                }
                let t = *sh.tally.lock_ok();
                Frame::metadata(msg::tally(t.0, t.1), 0).write(&mut w, None)?;
                *out = Some(w.try_clone()?);
                drop(out);
                emit(sh, Event::Connected);
            } else {
                Frame::metadata(msg::SUBSCRIBE_AUDIO, 0).write(&mut w, None)?;
                // (Put in place before `stop` is looked at again: a drop in between finds
                // it, or this thread sees the stop.)
                *sh.audio_in.lock_ok() = Some(s.try_clone()?);
            }
            w.flush()?;
            let mut r = s;
            r.set_read_timeout(Some(Duration::from_secs(10)))?;
            while !sh.stop.load(Ordering::Relaxed) {
                // Quiet between frames is no failure: OMT has no keepalive message, so a
                // live source sending no pictures or metadata (video), or no sound (audio),
                // sends nothing at all; such connections were ended and made again every
                // 11 s. A source gone without closing is noticed by TCP
                // keepalive (set above); audio stays only while the video connection is up.
                // Waited for without reading: no frame is half read when a wait ends, and
                // a frame that stops midway still ends the connection (in Frame::read).
                if let Err(e) = r.peek(&mut [0u8; 1]) {
                    let quiet = idn_open_protocol::transport::is_poll_timeout(&e);
                    if quiet && (video || sh.video_out.lock_ok().is_some()) {
                        continue;
                    }
                    return Err(e);
                }
                let Some(f) = Frame::read(&mut r)? else {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "the source closed",
                    ));
                };
                // When it came, before decoding (the bridge stamps by it, §O.5).
                let arrived = idn_open_protocol::ptp::mono_ns();
                match f.kind {
                    wire::METADATA => {
                        if let Some(x) = f.text() {
                            // The source's combined tally is the protocol's, not news.
                            if msg::tally_of(&x).is_none() {
                                emit(sh, Event::Metadata(x));
                            }
                        }
                    }
                    wire::VIDEO => {
                        let Some(v) = f.video.filter(|v| v.codec == wire::VMX1) else {
                            continue;
                        };
                        // A preview: taken only when asked for (one in flight after turning
                        // them off is dropped).
                        let preview = v.flags & wire::FLAG_PREVIEW != 0;
                        if preview && !sh.preview.load(Ordering::Relaxed) {
                            continue;
                        }
                        let (w_, h_) = (v.width.max(0) as usize, v.height.max(0) as usize);
                        if w_.saturating_mul(h_) > MAX_PIXELS {
                            too_large.log(
                                &format!(
                                    "OMT {}: a picture of {w_}x{h_} is larger than this receiver takes",
                                    sh.source
                                ),
                                "pictures refused",
                            );
                            continue;
                        }
                        if codec.as_ref().is_none_or(|c| c.size() != (w_, h_)) {
                            let fps = (v.rate_n / v.rate_d.max(1)).max(1) as u32;
                            codec = Vmx::new(w_, h_, Profile::Standard, v.color_space, fps);
                        }
                        let alpha = v.flags & wire::FLAG_ALPHA != 0;
                        let interlaced = v.flags & wire::FLAG_INTERLACED != 0;
                        let Some(c) = codec.as_mut() else { continue };
                        let decoded = if preview {
                            c.decode_preview(f.payload(), alpha, interlaced)
                        } else {
                            c.decode(f.payload(), alpha).map(|u| (u, w_, h_))
                        };
                        if let Some((uyvy, pw, ph)) = decoded {
                            let metadata = (f.meta_len > 0).then(|| {
                                String::from_utf8_lossy(&f.data[f.data.len() - f.meta_len..])
                                    .trim_end_matches('\0')
                                    .to_owned()
                            });
                            emit(
                                sh,
                                Event::Video(Picture {
                                    width: pw,
                                    height: ph,
                                    rate: (v.rate_n.max(1) as u32, v.rate_d.max(1) as u32),
                                    alpha,
                                    premultiplied: alpha && v.flags & wire::FLAG_PREMULTIPLIED != 0,
                                    interlaced,
                                    color_space: match v.color_space {
                                        601 => 601,
                                        709 => 709,
                                        _ if h_ >= 720 => 709,
                                        _ => 601,
                                    },
                                    preview,
                                    timestamp: f.timestamp,
                                    arrived,
                                    uyvy,
                                    metadata,
                                }),
                            );
                        }
                    }
                    wire::AUDIO => {
                        let Some(a) = f.audio.filter(|a| a.codec == wire::FPA1) else {
                            continue;
                        };
                        if let Some(channels) = wire::fpa1_decode(
                            f.payload(),
                            a.channels.max(0) as usize,
                            a.samples.max(0) as usize,
                            a.active,
                        ) {
                            emit(
                                sh,
                                Event::Audio {
                                    sample_rate: a.sample_rate.max(0) as u32,
                                    channels,
                                    timestamp: f.timestamp,
                                    arrived,
                                },
                            );
                        }
                    }
                    _ => {}
                }
            }
            Ok(())
        })();
        if video {
            *sh.video_out.lock_ok() = None;
            if let Err(e) = &r
                && !sh.stop.load(Ordering::Relaxed)
            {
                emit(sh, Event::Disconnected(e.to_string()));
            }
        } else {
            // Its copy let go too, or the ended connection stayed open.
            *sh.audio_in.lock_ok() = None;
        }
        quick = if connected.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
            (quick + 1).min(5)
        } else {
            0
        };
        // In short steps, ending when the receiver is dropped (up to 16 s
        // with its threads and connection state kept).
        let until = std::time::Instant::now() + Duration::from_secs(1 << quick.saturating_sub(1));
        while !sh.stop.load(Ordering::Relaxed) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn here(_: &str) -> io::Result<SocketAddr> {
        Ok("127.0.0.1:6960".parse().unwrap())
    }

    fn slow(_: &str) -> io::Result<SocketAddr> {
        std::thread::sleep(Duration::from_secs(3));
        Ok("127.0.0.1:6961".parse().unwrap())
    }

    fn gone(_: &str) -> io::Result<SocketAddr> {
        Err(io::Error::new(io::ErrorKind::NotFound, "no such source"))
    }

    #[test]
    fn a_quick_lookup_is_waited_for() {
        let stop = AtomicBool::new(false);
        let mut l = Lookup::new("HOST (A)", here);
        assert_eq!(l.address(&stop).unwrap(), here("").unwrap());
        assert_eq!(l.address(&stop).unwrap(), here("").unwrap());
        let mut l = Lookup::new("HOST (A)", gone);
        assert_eq!(
            l.address(&stop).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    /// With an address found before, a slow lookup holds the thread for a moment only: the
    /// old address is used, the lookup's answer taken at a later try.
    #[test]
    fn a_slow_lookup_doesnt_hold_the_thread() {
        let stop = AtomicBool::new(false);
        let mut l = Lookup::new("HOST (A)", slow);
        let old: SocketAddr = "127.0.0.1:6959".parse().unwrap();
        l.last = Some(old);
        let t = Instant::now();
        assert_eq!(l.address(&stop).unwrap(), old);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
        assert!(l.pending.is_some(), "the lookup goes on behind");
        // Its answer is taken once in.
        std::thread::sleep(Duration::from_millis(3500));
        let fresh: SocketAddr = "127.0.0.1:6961".parse().unwrap();
        assert_eq!(l.address(&stop).unwrap(), fresh);
        assert_eq!(l.last, Some(fresh));
    }

    /// An answer that waited long to be taken (through a connection, or a backoff) only
    /// stands in: a fresh lookup is made, and its answer used.
    #[test]
    fn an_old_answer_is_not_used_as_found_now() {
        let stop = AtomicBool::new(false);
        let mut l = Lookup::new("HOST (A)", here);
        l.last = Some("127.0.0.1:6959".parse().unwrap());
        let old: SocketAddr = "127.0.0.1:6962".parse().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let came = Instant::now()
            .checked_sub(LOOKUP_FRESH * 5)
            .expect("a moment back");
        tx.send((came, Ok(old))).unwrap();
        l.pending = Some(rx);
        assert!(l.answer_in().is_none(), "not taken as found now");
        assert_eq!(l.last, Some(old), "but newer than the address before it");
        // A slow lookup: the old answer stands in while a fresh one is made.
        let mut l = Lookup::new("HOST (A)", slow);
        l.last = Some("127.0.0.1:6959".parse().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((came, Ok(old))).unwrap();
        l.pending = Some(rx);
        assert_eq!(l.address(&stop).unwrap(), old);
        assert!(l.pending.is_some(), "a fresh lookup goes on behind");
        // One just in is taken.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send((Instant::now(), Ok(old))).unwrap();
        l.pending = Some(rx);
        assert_eq!(l.answer_in().unwrap().unwrap(), old);
    }

    /// Waiting with no address found before ends soon after a stop.
    #[test]
    fn a_stop_ends_the_wait() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::Relaxed);
        });
        let mut l = Lookup::new("HOST (A)", slow);
        let t = Instant::now();
        let e = l.address(&stop).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    }

    /// A connect that never answers ends soon after a stop, well before its 2 s.
    #[test]
    fn a_stop_ends_a_connect_under_way() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::Relaxed);
        });
        let t = Instant::now();
        let e = watch_connect(CONNECT_LONGEST, &stop, |step| {
            std::thread::sleep(step);
            Ok(false)
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::Interrupted);
        assert!(
            t.elapsed() < Duration::from_millis(1000),
            "{:?}",
            t.elapsed()
        );
        // Without a stop it is given up at its longest.
        let stop = AtomicBool::new(false);
        let t = Instant::now();
        let e = watch_connect(Duration::from_millis(300), &stop, |_| Ok(false)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        assert!(
            t.elapsed() >= Duration::from_millis(300),
            "{:?}",
            t.elapsed()
        );
        assert!(
            t.elapsed() < Duration::from_millis(1500),
            "{:?}",
            t.elapsed()
        );
        // A failure ends it at once.
        let e = watch_connect(CONNECT_LONGEST, &stop, |_| {
            Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
        })
        .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
    }

    /// A connect to a listening source goes through, a blocking stream to read and write.
    #[test]
    fn a_connect_goes_through() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let stop = AtomicBool::new(false);
        let mut c = connect(&addr, CONNECT_LONGEST, &stop).unwrap();
        let (mut a, _) = l.accept().unwrap();
        c.write_all(b"omt").unwrap();
        let mut got = [0u8; 3];
        io::Read::read_exact(&mut a, &mut got).unwrap();
        assert_eq!(&got, b"omt");
        // Blocking again: a read with a timeout waits, not fails at once.
        c.set_read_timeout(Some(Duration::from_millis(100)))
            .unwrap();
        let t = Instant::now();
        assert!(io::Read::read(&mut c, &mut got).is_err());
        assert!(
            t.elapsed() >= Duration::from_millis(50),
            "{:?}",
            t.elapsed()
        );
        // A refused one fails (no listener there any more).
        drop((a, c, l));
        assert!(connect(&addr, CONNECT_LONGEST, &stop).is_err());
    }
}
