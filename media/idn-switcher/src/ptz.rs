//! PTZ cameras (spec/extensions/idn-switcher.md §S.21, Wave 2): moving a camera, its
//! presets recalled and stored — over its own NDI-Compatible or IDN connection (the
//! input's, with the control channel's `ntk_ptz_*` messages, §1.7) or VISCA, the command
//! set Sony publishes for its cameras and most PTZ cameras take: over IP (Sony's framing,
//! UDP 52381) or raw over TCP (5678) or UDP (1259).

use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Presets a camera can have here (1–N).
pub const PRESETS: u8 = 16;

/// How a VISCA camera is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visca {
    /// Sony's VISCA over IP: an 8-byte header with a sequence number, UDP.
    Ip,
    /// Plain VISCA bytes over TCP.
    Tcp,
    /// Plain VISCA bytes over UDP.
    Udp,
}

impl Visca {
    pub fn name(self) -> &'static str {
        match self {
            Visca::Ip => "visca-ip",
            Visca::Tcp => "visca-tcp",
            Visca::Udp => "visca-udp",
        }
    }

    fn default_port(self) -> u16 {
        match self {
            Visca::Ip => 52381,
            Visca::Tcp => 5678,
            Visca::Udp => 1259,
        }
    }
}

/// How long a VISCA camera has to reply to a command before it counts as not answering
/// (ms), unless its control says otherwise.
pub const REPLY_TIMEOUT_MS: u32 = 1000;

/// How a camera is controlled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Control {
    /// Over the input's own connection (an NDI or IDN PTZ camera).
    Network,
    /// VISCA at `address` (`host` or `host:port`); a command with no reply within
    /// `reply_timeout_ms` shows the camera as not answering.
    Visca {
        how: Visca,
        address: String,
        reply_timeout_ms: u32,
    },
}

impl Control {
    /// From the API's JSON: `"network"`, or `{"visca": "ip" | "tcp" | "udp", "address",
    /// "reply_timeout_ms"}` (50–60000, default [`REPLY_TIMEOUT_MS`]).
    pub fn from_json(v: &Value) -> Result<Control, String> {
        if v == "network" {
            return Ok(Control::Network);
        }
        let how = match v["visca"].as_str().unwrap_or("") {
            "ip" | "visca-ip" => Visca::Ip,
            "tcp" | "visca-tcp" => Visca::Tcp,
            "udp" | "visca-udp" => Visca::Udp,
            _ => return Err("control: \"network\" or {\"visca\": ip|tcp|udp, \"address\"}".into()),
        };
        let address = v["address"]
            .as_str()
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .ok_or("address: the camera's host")?;
        let reply_timeout_ms = match &v["reply_timeout_ms"] {
            Value::Null => REPLY_TIMEOUT_MS,
            t => t
                .as_u64()
                .filter(|t| (50..=60_000).contains(t))
                .ok_or("reply_timeout_ms: 50 to 60000")? as u32,
        };
        Ok(Control::Visca {
            how,
            address: address.to_owned(),
            reply_timeout_ms,
        })
    }

    pub fn to_json(&self) -> Value {
        match self {
            Control::Network => json!("network"),
            Control::Visca {
                how,
                address,
                reply_timeout_ms,
            } => json!({
                "visca": how.name().trim_start_matches("visca-"),
                "address": address,
                "reply_timeout_ms": reply_timeout_ms,
            }),
        }
    }
}

/// A camera move.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Move {
    /// Pan and tilt at a speed (−1–1; right and up are positive; 0 stops that axis).
    Drive { pan: f32, tilt: f32 },
    /// Zoom at a speed (−1 out … +1 in; 0 stops).
    Zoom(f32),
    /// Stops pan, tilt and zoom.
    Stop,
    /// The camera's home position.
    Home,
    /// Goes to a preset (1–[`PRESETS`]) at a speed (0–1).
    Recall { preset: u8, speed: f32 },
    /// Stores where it is as a preset.
    Store { preset: u8 },
    /// Focus by itself.
    AutoFocus,
    /// Focus by hand at a speed (−1 near … +1 far; 0 stops), the camera put in manual
    /// focus first.
    Focus(f32),
}

impl Move {
    /// From the API's JSON: `{"move": "drive", "pan", "tilt"}`, `{"move": "zoom" |
    /// "focus", "speed"}`, `"stop"`, `"home"`, `"autofocus"`, `{"move": "recall" |
    /// "store", "preset", "speed"}`.
    pub fn from_json(v: &Value) -> Result<Move, String> {
        let f = |k: &str, d: f64| v[k].as_f64().unwrap_or(d).clamp(-1.0, 1.0) as f32;
        let preset = || -> Result<u8, String> {
            v["preset"]
                .as_u64()
                .filter(|p| (1..=PRESETS as u64).contains(p))
                .map(|p| p as u8)
                .ok_or(format!("preset: 1 to {PRESETS}"))
        };
        let what = v["move"].as_str().or(v.as_str()).unwrap_or("");
        Ok(match what {
            "drive" => Move::Drive {
                pan: f("pan", 0.0),
                tilt: f("tilt", 0.0),
            },
            "zoom" => Move::Zoom(f("speed", 0.0)),
            "stop" => Move::Stop,
            "home" => Move::Home,
            "autofocus" => Move::AutoFocus,
            "focus" => Move::Focus(f("speed", 0.0)),
            "recall" => Move::Recall {
                preset: preset()?,
                speed: f("speed", 1.0).max(0.0),
            },
            "store" => Move::Store { preset: preset()? },
            _ => {
                return Err("move: drive, zoom, stop, home, autofocus, focus, recall or store".into());
            }
        })
    }

    /// As the control channel's messages (an NDI/IDN camera); presets from 0 there.
    pub fn ndi(self) -> Vec<String> {
        use idn_open_protocol::control::ptz;
        match self {
            // Pan's speed is positive to the left on the wire.
            Move::Drive { pan, tilt } => vec![ptz::pan_tilt_speed(-pan as f64, tilt as f64)],
            Move::Zoom(z) => vec![ptz::zoom_speed(z as f64)],
            Move::Stop => vec![ptz::pan_tilt_speed(0.0, 0.0), ptz::zoom_speed(0.0)],
            Move::Home => vec![ptz::pan_tilt(0.0, 0.0)],
            Move::Recall { preset, speed } => {
                vec![ptz::recall_preset(preset as u32 - 1, speed as f64)]
            }
            Move::Store { preset } => vec![ptz::store_preset(preset as u32 - 1)],
            Move::AutoFocus => vec![ptz::focus_auto()],
            // The message carries manual mode itself.
            Move::Focus(v) => vec![ptz::focus_speed(v as f64)],
        }
    }

    /// As VISCA commands (camera address 1); presets from 0 there.
    pub fn visca(self) -> Vec<Vec<u8>> {
        let speed = |v: f32, max: u8| ((v.abs() * max as f32).round() as u8).clamp(1, max);
        match self {
            Move::Drive { pan, tilt } => {
                let dir = |v: f32, neg: u8, pos: u8| {
                    if v > 0.0 {
                        pos
                    } else if v < 0.0 {
                        neg
                    } else {
                        3
                    }
                };
                vec![vec![
                    0x81,
                    0x01,
                    0x06,
                    0x01,
                    speed(pan, 0x18),
                    speed(tilt, 0x14),
                    dir(pan, 1, 2),
                    dir(tilt, 2, 1),
                    0xFF,
                ]]
            }
            Move::Zoom(0.0) => vec![vec![0x81, 0x01, 0x04, 0x07, 0x00, 0xFF]],
            Move::Zoom(z) => {
                let p = ((z.abs() * 7.0).round() as u8).min(7);
                vec![vec![
                    0x81,
                    0x01,
                    0x04,
                    0x07,
                    if z > 0.0 { 0x20 } else { 0x30 } | p,
                    0xFF,
                ]]
            }
            Move::Stop => vec![
                vec![0x81, 0x01, 0x06, 0x01, 0x01, 0x01, 0x03, 0x03, 0xFF],
                vec![0x81, 0x01, 0x04, 0x07, 0x00, 0xFF],
            ],
            Move::Home => vec![vec![0x81, 0x01, 0x06, 0x04, 0xFF]],
            Move::Recall { preset, .. } => {
                vec![vec![0x81, 0x01, 0x04, 0x3F, 0x02, preset - 1, 0xFF]]
            }
            Move::Store { preset } => vec![vec![0x81, 0x01, 0x04, 0x3F, 0x01, preset - 1, 0xFF]],
            Move::AutoFocus => vec![vec![0x81, 0x01, 0x04, 0x38, 0x02, 0xFF]],
            Move::Focus(0.0) => vec![vec![0x81, 0x01, 0x04, 0x08, 0x00, 0xFF]],
            // A camera in auto focus ignores the drive: manual focus first.
            Move::Focus(v) => {
                let p = ((v.abs() * 7.0).round() as u8).min(7);
                vec![
                    vec![0x81, 0x01, 0x04, 0x38, 0x03, 0xFF],
                    vec![
                        0x81,
                        0x01,
                        0x04,
                        0x08,
                        if v > 0.0 { 0x20 } else { 0x30 } | p,
                        0xFF,
                    ],
                ]
            }
        }
    }
}

/// A VISCA camera's reply to a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reply {
    /// Taken (`y0 4z FF`, z the socket it runs in).
    Ack,
    /// Done (`y0 5z FF`): a recalled preset reached, a move made.
    Done,
    /// Refused (`y0 6z ee FF`) with VISCA's error code `ee` (02 syntax, 03 command buffer
    /// full, 04 cancelled, 05 no socket, 41 not executable now).
    Error(u8),
}

impl Reply {
    /// One VISCA message (its address byte through `FF`) if it is an ACK, a completion
    /// or an error; an inquiry's answer or anything else is `None`.
    pub fn parse(m: &[u8]) -> Option<Reply> {
        // From a camera: 0x80 + its address × 16 (0x90 for camera 1).
        if m.len() < 3 || m[0] & 0x8F != 0x80 || m[m.len() - 1] != 0xFF {
            return None;
        }
        match (m[1] >> 4, m.len()) {
            (4, 3) => Some(Reply::Ack),
            (5, 3) => Some(Reply::Done),
            (6, 4) => Some(Reply::Error(m[2])),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Reply::Ack => "ack",
            Reply::Done => "done",
            Reply::Error(_) => "error",
        }
    }
}

/// VISCA over IP's reply payload: an 8-byte header (payload type 0x0111, the payload's
/// length, the sequence number) then the VISCA bytes; `None` for any other packet.
pub fn ip_reply(p: &[u8]) -> Option<&[u8]> {
    if p.len() < 8 || p[..2] != [0x01, 0x11] {
        return None;
    }
    let len = u16::from_be_bytes([p[2], p[3]]) as usize;
    p.get(8..8 + len)
}

/// What a VISCA camera's replies say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplyStatus {
    /// The last reply and when it came.
    pub last: Option<(Reply, Instant)>,
    /// False once a command went unanswered for the link's reply timeout; true again with
    /// the next reply (and before any command).
    pub answering: bool,
}

impl ReplyStatus {
    /// `{"state": "ack" | "done" | "error" | "none", "error": code (an error's), "ms": its
    /// age}`.
    pub fn reply_json(&self) -> Value {
        match self.last {
            None => json!({"state": "none"}),
            Some((r, at)) => {
                let mut v = json!({"state": r.name(), "ms": at.elapsed().as_millis() as u64});
                if let Reply::Error(e) = r {
                    v["error"] = json!(e);
                }
                v
            }
        }
    }
}

/// How often the reply reader wakes with nothing read, to see a command time out and its
/// connection closed.
const READ_TICK: Duration = Duration::from_millis(100);

/// A link's reply status, shared with its connection's reader.
struct Replies {
    timeout: Duration,
    /// The status, and when the oldest command still without a reply was sent.
    state: Mutex<(ReplyStatus, Option<Instant>)>,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Replies {
    fn changed(&self) {
        let f = self.on_change.lock_ok().clone();
        if let Some(f) = f {
            f();
        }
    }

    fn sent(&self) {
        let mut g = self.state.lock_ok();
        if g.1.is_none() {
            g.1 = Some(Instant::now());
        }
    }

    fn got(&self, r: Reply) {
        {
            let mut g = self.state.lock_ok();
            g.0.last = Some((r, Instant::now()));
            g.0.answering = true;
            g.1 = None;
        }
        self.changed();
    }

    /// Marks the camera not answering once a command has waited out the timeout.
    fn check(&self) {
        let timed_out = {
            let mut g = self.state.lock_ok();
            let late = g.0.answering && g.1.is_some_and(|t| t.elapsed() >= self.timeout);
            if late {
                g.0.answering = false;
            }
            late
        };
        if timed_out {
            self.changed();
        }
    }
}

/// A VISCA camera's link: its address, a socket made on first use (with a thread reading
/// the camera's replies), VISCA over IP's sequence number, what the replies say.
pub struct ViscaLink {
    how: Visca,
    address: String,
    conn: Mutex<(Option<Open>, u32)>,
    replies: Arc<Replies>,
}

enum Conn {
    Udp(UdpSocket, SocketAddr),
    Tcp(TcpStream),
}

/// A connection and its reader's flags: `stop` set when the connection is let go (its
/// reader then ends), `closed` by the reader when the camera closed a TCP connection.
struct Open {
    conn: Conn,
    stop: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
}

impl Drop for Open {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl ViscaLink {
    /// A link to the camera at `address`; a command with no reply within `reply_timeout`
    /// shows it as not answering.
    pub fn new(how: Visca, address: &str, reply_timeout: Duration) -> ViscaLink {
        ViscaLink {
            how,
            address: address.to_owned(),
            conn: Mutex::new((None, 0)),
            replies: Arc::new(Replies {
                timeout: reply_timeout,
                state: Mutex::new((
                    ReplyStatus {
                        last: None,
                        answering: true,
                    },
                    None,
                )),
                on_change: Mutex::new(None),
            }),
        }
    }

    /// Called (on the reader's thread) as the status changes: a reply came, or a command
    /// went unanswered.
    pub fn on_change(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.replies.on_change.lock_ok() = Some(Arc::new(f));
    }

    /// What the camera's replies say.
    pub fn status(&self) -> ReplyStatus {
        self.replies.state.lock_ok().0
    }

    fn resolve(&self) -> io::Result<SocketAddr> {
        // "host:port", "[v6]:port", a bare IP (v4 or v6) or a bare name.
        let port = self.how.default_port();
        if let Ok(sa) = self.address.parse::<SocketAddr>() {
            return Ok(sa);
        }
        let bare = self.address.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
            return Ok(SocketAddr::new(ip, port));
        }
        let a = if self.address.contains(':') {
            self.address.clone()
        } else {
            format!("{}:{port}", self.address)
        };
        a.to_socket_addrs()?
            .next()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{a}: no address")))
    }

    /// Connects (a UDP socket bound), its reply reader started.
    fn open(&self) -> io::Result<Open> {
        let to = self.resolve()?;
        let (conn, reader) = match self.how {
            Visca::Tcp => {
                let s = TcpStream::connect_timeout(&to, Duration::from_secs(2))?;
                s.set_nodelay(true)?;
                s.set_write_timeout(Some(Duration::from_secs(2)))?;
                let r = s.try_clone()?;
                r.set_read_timeout(Some(READ_TICK))?;
                (Conn::Tcp(s), Conn::Tcp(r))
            }
            _ => {
                let bind = if to.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
                let s = UdpSocket::bind(bind)?;
                let r = s.try_clone()?;
                r.set_read_timeout(Some(READ_TICK))?;
                (Conn::Udp(s, to), Conn::Udp(r, to))
            }
        };
        let open = Open {
            conn,
            stop: Arc::new(AtomicBool::new(false)),
            closed: Arc::new(AtomicBool::new(false)),
        };
        let (how, replies) = (self.how, self.replies.clone());
        let (stop, closed) = (open.stop.clone(), open.closed.clone());
        let _ = std::thread::Builder::new()
            .name("idn-visca-replies".into())
            .spawn(move || read_replies(reader, how, &replies, &stop, &closed))?;
        Ok(open)
    }

    /// Sends a move's commands (one at a time; a TCP connection is made again once if it
    /// broke). Replies aren't waited for: they show in [`status`](Self::status) as they
    /// come.
    pub fn send(&self, m: Move) -> io::Result<()> {
        let mut g = self.conn.lock_ok();
        for cmd in m.visca() {
            for attempt in 0..2 {
                if g.0.is_none() {
                    g.0 = Some(self.open()?);
                }
                g.1 = g.1.wrapping_add(1);
                let seq = g.1;
                let packet = match self.how {
                    // Payload type 0x0100 (a command), its length, the sequence number.
                    Visca::Ip => {
                        let mut p = vec![0x01, 0x00];
                        p.extend_from_slice(&(cmd.len() as u16).to_be_bytes());
                        p.extend_from_slice(&seq.to_be_bytes());
                        p.extend_from_slice(&cmd);
                        p
                    }
                    _ => cmd.clone(),
                };
                let open = g.0.as_mut().unwrap();
                let r = match &mut open.conn {
                    Conn::Udp(s, to) => s.send_to(&packet, *to).map(|_| ()),
                    // The camera closed it (its end, or an error, as its reader saw):
                    // connected again before writing; written into a half-closed
                    // connection, the command was lost though said sent.
                    Conn::Tcp(_) if open.closed.load(Ordering::Relaxed) => Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "the camera closed the connection",
                    )),
                    Conn::Tcp(s) => s.write_all(&packet),
                };
                match r {
                    Ok(()) => {
                        self.replies.sent();
                        break;
                    }
                    Err(e) if attempt == 1 => return Err(e),
                    Err(_) => g.0 = None,
                }
            }
        }
        Ok(())
    }
}

/// A connection's reply reader: each ACK, completion or error into the status; a command
/// unanswered for the timeout marks the camera not answering. Ends when the connection is
/// let go, or (TCP) when the camera closes it.
fn read_replies(
    mut conn: Conn,
    how: Visca,
    replies: &Replies,
    stop: &AtomicBool,
    closed: &AtomicBool,
) {
    let mut buf = [0u8; 1500];
    // TCP's bytes up to the end of a message (a reply may come in two reads).
    let mut pending: Vec<u8> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        let read = match &mut conn {
            Conn::Udp(s, _) => s.recv_from(&mut buf).map(|(n, _)| n),
            Conn::Tcp(s) => match io::Read::read(s, &mut buf) {
                Ok(0) => {
                    closed.store(true, Ordering::Relaxed);
                    return;
                }
                r => r,
            },
        };
        match read {
            Ok(n) => {
                let got = &buf[..n];
                match how {
                    Visca::Ip => {
                        if let Some(p) = ip_reply(got) {
                            for m in p.split_inclusive(|&b| b == 0xFF) {
                                if let Some(r) = Reply::parse(m) {
                                    replies.got(r);
                                }
                            }
                        }
                    }
                    Visca::Udp => {
                        for m in got.split_inclusive(|&b| b == 0xFF) {
                            if let Some(r) = Reply::parse(m) {
                                replies.got(r);
                            }
                        }
                    }
                    Visca::Tcp => {
                        pending.extend_from_slice(got);
                        while let Some(end) = pending.iter().position(|&b| b == 0xFF) {
                            let m: Vec<u8> = pending.drain(..=end).collect();
                            if let Some(r) = Reply::parse(&m) {
                                replies.got(r);
                            }
                        }
                        // No end in sight: not VISCA; dropped rather than kept growing.
                        if pending.len() > 64 {
                            pending.clear();
                        }
                    }
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => match conn {
                Conn::Tcp(_) => {
                    closed.store(true, Ordering::Relaxed);
                    return;
                }
                // (UDP: an ICMP port unreachable surfacing; the timeout says it.)
                Conn::Udp(..) => std::thread::sleep(READ_TICK),
            },
        }
        replies.check();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visca_bytes() {
        assert_eq!(
            Move::Recall {
                preset: 3,
                speed: 1.0
            }
            .visca(),
            [vec![0x81, 0x01, 0x04, 0x3F, 0x02, 0x02, 0xFF]]
        );
        assert_eq!(
            Move::Store { preset: 1 }.visca(),
            [vec![0x81, 0x01, 0x04, 0x3F, 0x01, 0x00, 0xFF]]
        );
        // Right and up at full speed; left and stopped tilt.
        assert_eq!(
            Move::Drive {
                pan: 1.0,
                tilt: 1.0
            }
            .visca()[0],
            [0x81, 0x01, 0x06, 0x01, 0x18, 0x14, 0x02, 0x01, 0xFF]
        );
        assert_eq!(
            Move::Drive {
                pan: -0.5,
                tilt: 0.0
            }
            .visca()[0][6..8],
            [0x01, 0x03]
        );
        assert_eq!(Move::Zoom(1.0).visca()[0][4], 0x27);
        assert_eq!(Move::Zoom(-1.0).visca()[0][4], 0x37);
        assert_eq!(Move::Zoom(0.0).visca()[0][4], 0x00);
        // Focus: manual mode, then far / near at a speed; stopping needs no mode.
        let manual = vec![0x81, 0x01, 0x04, 0x38, 0x03, 0xFF];
        assert_eq!(
            Move::Focus(1.0).visca(),
            [manual.clone(), vec![0x81, 0x01, 0x04, 0x08, 0x27, 0xFF]]
        );
        assert_eq!(
            Move::Focus(-0.5).visca(),
            [manual, vec![0x81, 0x01, 0x04, 0x08, 0x34, 0xFF]]
        );
        assert_eq!(
            Move::Focus(0.0).visca(),
            [vec![0x81, 0x01, 0x04, 0x08, 0x00, 0xFF]]
        );
    }

    #[test]
    fn ndi_messages_and_json() {
        assert_eq!(
            Move::Recall {
                preset: 1,
                speed: 1.0
            }
            .ndi(),
            [r#"<ntk_ptz_recall_preset index="0" speed="1.000000"/>"#]
        );
        // Right is negative pan speed on the wire.
        assert!(
            Move::Drive {
                pan: 1.0,
                tilt: 0.0
            }
            .ndi()[0]
                .contains(r#"pan_speed="-1.000000""#)
        );
        let m = Move::from_json(&json!({"move": "recall", "preset": 4, "speed": 0.5})).unwrap();
        assert_eq!(
            m,
            Move::Recall {
                preset: 4,
                speed: 0.5
            }
        );
        assert!(Move::from_json(&json!({"move": "store", "preset": 0})).is_err());
        assert_eq!(Move::from_json(&json!("home")).unwrap(), Move::Home);
        assert_eq!(
            Move::from_json(&json!({"move": "focus", "speed": -0.25})).unwrap(),
            Move::Focus(-0.25)
        );
        assert_eq!(
            Move::from_json(&json!({"move": "focus", "speed": 3})).unwrap(),
            Move::Focus(1.0)
        );
        assert_eq!(
            Move::Focus(0.5).ndi(),
            [r#"<ntk_ptz_focus_speed mode="manual" distance="0.500000"/>"#]
        );
        assert!(
            Move::from_json(&json!({"move": "spin"}))
                .unwrap_err()
                .contains("focus")
        );
        let c = Control::from_json(&json!({"visca": "ip", "address": "10.0.0.9"})).unwrap();
        assert_eq!(Control::from_json(&c.to_json()).unwrap(), c);
        assert_eq!(c.to_json()["reply_timeout_ms"], REPLY_TIMEOUT_MS);
        let c = json!({"visca": "udp", "address": "cam", "reply_timeout_ms": 250});
        assert!(matches!(
            Control::from_json(&c).unwrap(),
            Control::Visca {
                reply_timeout_ms: 250,
                ..
            }
        ));
        let c = json!({"visca": "udp", "address": "cam", "reply_timeout_ms": 0});
        assert!(Control::from_json(&c).is_err());
        assert_eq!(
            Control::from_json(&json!("network")).unwrap(),
            Control::Network
        );
    }

    #[test]
    fn visca_over_ip_frames_its_commands() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let link = ViscaLink::new(
            Visca::Ip,
            &rx.local_addr().unwrap().to_string(),
            Duration::from_secs(1),
        );
        link.send(Move::Home).unwrap();
        link.send(Move::Recall {
            preset: 2,
            speed: 1.0,
        })
        .unwrap();
        let mut buf = [0u8; 64];
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(
            &buf[..n],
            [
                0x01, 0x00, 0x00, 0x05, 0, 0, 0, 1, 0x81, 0x01, 0x06, 0x04, 0xFF
            ]
        );
        let n = rx.recv(&mut buf).unwrap();
        assert_eq!(&buf[4..8], [0, 0, 0, 2]);
        assert_eq!(&buf[8..n], [0x81, 0x01, 0x04, 0x3F, 0x02, 0x01, 0xFF]);
    }

    #[test]
    fn replies_parsed() {
        assert_eq!(Reply::parse(&[0x90, 0x41, 0xFF]), Some(Reply::Ack));
        assert_eq!(Reply::parse(&[0x90, 0x52, 0xFF]), Some(Reply::Done));
        assert_eq!(
            Reply::parse(&[0x90, 0x60, 0x02, 0xFF]),
            Some(Reply::Error(0x02))
        );
        // An inquiry's answer, a command, a broadcast: not replies.
        assert_eq!(Reply::parse(&[0x90, 0x50, 0x02, 0xFF]), None);
        assert_eq!(Reply::parse(&[0x81, 0x01, 0x06, 0x04, 0xFF]), None);
        assert_eq!(Reply::parse(&[0x88, 0x30, 0x02, 0xFF]), None);
        // VISCA over IP: payload type 0x0111, length 3, sequence 7, an ACK.
        let p = [0x01, 0x11, 0x00, 0x03, 0, 0, 0, 7, 0x90, 0x41, 0xFF];
        assert_eq!(ip_reply(&p), Some(&[0x90, 0x41, 0xFF][..]));
        assert_eq!(ip_reply(&p[..10]), None, "shorter than its length");
        let mut cmd = p;
        cmd[1] = 0x00;
        assert_eq!(ip_reply(&cmd), None, "a command, not a reply");
        let st = ReplyStatus {
            last: Some((Reply::Error(0x41), Instant::now())),
            answering: true,
        };
        let v = st.reply_json();
        assert_eq!((v["state"].as_str(), v["error"].as_u64()), (Some("error"), Some(0x41)));
        assert!(v["ms"].is_u64());
        let none = ReplyStatus {
            last: None,
            answering: true,
        };
        assert_eq!(none.reply_json(), json!({"state": "none"}));
    }

    /// Waits up to 2 s for the link's status to satisfy `f`.
    fn status_until(link: &ViscaLink, f: impl Fn(&ReplyStatus) -> bool) -> ReplyStatus {
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            let s = link.status();
            if f(&s) || Instant::now() > end {
                return s;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_camera_that_answers_shows_ack_then_done() {
        let cam = UdpSocket::bind("127.0.0.1:0").unwrap();
        cam.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let link = ViscaLink::new(
            Visca::Ip,
            &cam.local_addr().unwrap().to_string(),
            Duration::from_millis(300),
        );
        let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = changes.clone();
        link.on_change(move || {
            c.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(link.status().last, None);
        link.send(Move::Recall {
            preset: 2,
            speed: 1.0,
        })
        .unwrap();
        let mut buf = [0u8; 64];
        let (_, from) = cam.recv_from(&mut buf).unwrap();
        let reply = |r: &[u8]| {
            let mut p = vec![0x01, 0x11];
            p.extend_from_slice(&(r.len() as u16).to_be_bytes());
            p.extend_from_slice(&buf[4..8]);
            p.extend_from_slice(r);
            p
        };
        cam.send_to(&reply(&[0x90, 0x41, 0xFF]), from).unwrap();
        let s = status_until(&link, |s| s.last.is_some());
        assert_eq!(s.last.map(|l| l.0), Some(Reply::Ack));
        assert!(s.answering);
        cam.send_to(&reply(&[0x90, 0x51, 0xFF]), from).unwrap();
        let s = status_until(&link, |s| s.last.map(|l| l.0) == Some(Reply::Done));
        assert_eq!(s.last.map(|l| l.0), Some(Reply::Done));
        // Answered: still answering well past the timeout.
        std::thread::sleep(Duration::from_millis(500));
        assert!(link.status().answering);
        assert!(changes.load(Ordering::Relaxed) >= 2);
    }

    #[test]
    fn a_silent_camera_is_not_answering() {
        let cam = UdpSocket::bind("127.0.0.1:0").unwrap();
        let link = ViscaLink::new(
            Visca::Udp,
            &cam.local_addr().unwrap().to_string(),
            Duration::from_millis(200),
        );
        link.send(Move::Home).unwrap();
        assert!(link.status().answering, "not yet: within the timeout");
        let s = status_until(&link, |s| !s.answering);
        assert!(!s.answering);
        assert_eq!(s.last, None);
        // A reply, late: answering again.
        let mut buf = [0u8; 64];
        let (_, from) = cam.recv_from(&mut buf).unwrap();
        cam.send_to(&[0x90, 0x51, 0xFF], from).unwrap();
        let s = status_until(&link, |s| s.answering);
        assert!(s.answering);
        assert_eq!(s.last.map(|l| l.0), Some(Reply::Done));
    }
}
