//! The IEM flow on the network (§M.26, idn-iem.md §I.3–§I.6): the marked channels, as the
//! clock thread taps them, go out as an IDN audio output (wired listeners; multicast
//! through `mcast/1`) and, while phones listen, as one Opus stream a channel in the
//! flow's UDP packets (multicast on a group of the desk's own, and unicast to each phone
//! that asked). Phones' sessions arrive on the same UDP port, every packet both ways
//! tagged with a key the phone got over the desk's API ([`Hub::join`]).

use super::*;
use crate::iem::{FlowChannel, IemConfig};
use idn_iem::wire::{self, Packet, Status};
use idn_open_protocol::discovery::extra_source_name;
use idn_open_protocol::trust::token::{Claims, Scope};
use idn_web::{TokenCheck, Who};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc::{Receiver, SyncSender};

mod flow;
mod meters;
mod out;
mod serve;
mod sessions;
use flow::flow;
pub(super) use flow::frame_samples;
use meters::Meters;
use serve::serve;

/// One block of the flow's channels, as the clock thread tapped them: which channels
/// (from 0) and their samples at the desk's rate.
pub(super) struct Block {
    pub ids: Arc<Vec<usize>>,
    pub audio: Vec<Vec<f32>>,
    /// The site time the block was due, 100 ns (as the desk's output is stamped).
    pub stamp: i64,
}

/// The flow thread's ends of the clock thread's channels.
pub(super) struct FlowEnds {
    blocks: Receiver<Block>,
    spare: SyncSender<Vec<Vec<f32>>>,
    /// Blocks each of the two holds.
    depth: usize,
}

/// Sessions at most (phones listening by multicast count too).
const MAX_SESSIONS: usize = 256;
/// A live session's token is checked again this often (its user's tokens withdrawn, the
/// token revoked, its life over, the machine gone from its site), besides at each of the
/// phone's keepalives: a phone whose token no longer holds stops getting the flow within
/// this long (and the sweep's 100 ms), keepalives or not. Never per audio packet.
const TOKEN_RECHECK: Duration = Duration::from_secs(2);

/// A phone's session.
struct Session {
    addr: SocketAddr,
    /// What the AUDIO sent to it alone is tagged with (its [`Grant::key`]).
    key: wire::Key,
    flags: u8,
    /// Its holder, for the state and the audit.
    who: Who,
    /// The mix it plays, as far as the desk knows (§M.26): an `iem:` token's first until
    /// the phone says (`iem_playing`); none for other tokens until then.
    playing: Option<String>,
    claims: Option<Claims>,
    last: Instant,
    /// When its token was last checked again ([`TOKEN_RECHECK`]).
    checked: Instant,
}

/// What a phone was given over the desk's API for its session: a key good for that session
/// alone, not for the API nor for another phone's.
struct Grant {
    key: wire::Key,
    /// Who asked, with its token's claims (the newest it showed).
    who: Who,
    /// The newest count of the phone's packets taken, and of the REPLYs sent.
    heard: u64,
    told: u64,
    /// When it was asked for, or last had a session.
    used: Instant,
    /// Its SUBSCRIBEs this second.
    asked: (Instant, u32),
}

#[derive(Default)]
struct Sessions {
    map: HashMap<u64, Session>,
    /// The phones' keys, by client id.
    grants: HashMap<u64, Grant>,
    /// Requests this second, by address and in all.
    per_ip: HashMap<IpAddr, (Instant, u32)>,
    all: Option<(Instant, u32)>,
    /// Refused tokens written to the audit this second.
    refused_audits: Option<(Instant, u32)>,
    /// Sessions ended lately because their token no longer held, by client id: the
    /// phone's address, what it was told and when. Its KEEPALIVEs are answered the same
    /// way (not "subscribe again") for the session timeout; [`MAX_SESSIONS`] at most.
    refused: HashMap<u64, (SocketAddr, Status, String, Instant)>,
}

/// Where the flow's frames go: the phones taking them by unicast, and how many take the
/// multicast copy. Built again only when a session comes, goes or changes its address or
/// what it wants, and swapped in whole; the flow thread takes it once a block (it built a
/// new list under the sessions' lock for every frame, and took that lock twice a block).
#[derive(Default)]
struct Ready {
    unicast: Vec<(SocketAddr, wire::Key)>,
    multicast: usize,
}

/// The IEM side's shared state.
pub(super) struct Hub {
    pub cfg: IemConfig,
    /// The desk's `iem_frame_ms`, the bits of the number; 0: none, `cfg`'s.
    desk_frame_ms: AtomicU64,
    /// The flow's id (random at the start, never 0).
    pub flow: u32,
    /// What the multicast copy is tagged with (random at the start; every phone is given
    /// it: it keeps out all but them).
    flow_key: wire::Key,
    /// The UDP socket phones reach (sessions; unicast audio leaves from it).
    pub(super) socket: Option<Arc<UdpSocket>>,
    /// The multicast group the Opus copy goes to (port [`idn_common::ports::MCAST_IEM`]).
    pub group: Option<SocketAddrV4>,
    /// The interface (its address) the multicast copy leaves by, when one was found
    /// (idn-iem.md §I.5); `None`: the system's choice.
    pub interface: Option<Ipv4Addr>,
    /// To the flow thread, and its buffers back (the clock thread's ends).
    pub to_flow: SyncSender<Block>,
    /// (Where the clock waits for it, its holder is lent the clock's priority.)
    pub spare: BoostMutex<Receiver<Vec<Vec<f32>>>>,
    /// Blocks the flow thread was too far behind to take.
    pub dropped: AtomicU64,
    /// The flow's channels as last described, how late the desk's processing makes them
    /// (samples), and the version of both (`layout`).
    layout: Mutex<(Vec<FlowChannel>, usize, u16)>,
    sessions: Mutex<Sessions>,
    /// Where the frames go, as the sessions last changed it (replaced with the sessions
    /// held; the flow thread takes only this lock, for a moment, once a block).
    ready: Mutex<Arc<Ready>>,
    pub(super) tokens: Option<Arc<TokenCheck>>,
    publisher: Mutex<Publisher>,
    /// The IDN output's full name, while there is one.
    source: Mutex<Option<String>>,
    /// Frames and packets sent, packets that couldn't be.
    frames: AtomicU64,
    packets: AtomicU64,
    send_errors: AtomicU64,
    /// Of the frames, those sent late: this machine was short of processor.
    late_frames: AtomicU64,
    /// The flow's channels' levels for the phones' meters (idn-iem.md §I.7.1).
    meters: Mutex<Meters>,
    /// The meters' message as last built, and the [`Meters::version`] it was built from:
    /// one build for every phone reading them.
    meters_json: Mutex<Option<(u64, Value)>>,
}

/// A random number (a flow id, a group address): not a secret.
fn random_u64() -> u64 {
    u64::from_le_bytes(idn_open_protocol::random::secure_random())
}

/// Sends `b` to `to` without waiting for room in the socket's send buffer (`WouldBlock`
/// then); the socket stays a blocking one, for its reader's timed waits.
fn send_now(sock: &UdpSocket, b: &[u8], to: SocketAddr) -> io::Result<usize> {
    let flags = idn_common::net::dont_wait(sock)?;
    socket2::SockRef::from(sock).send_to_with_flags(b, &to.into(), flags)
}

impl Hub {
    /// Binds the UDP port (`cfg.port`; taken, another free one), picks the flow's id and
    /// multicast group, and sends the multicast copy by `interface` (the LAN's; see
    /// [`crate::iem::multicast_interface`]). `depth`: how many blocks of
    /// the desk's wait for the flow thread at most, as many as its clock makes at once when it
    /// catches up. A block past them is lost to the ears, and one that comes late is not: a
    /// phone waits for up to 95 ms.
    pub fn new(
        cfg: IemConfig,
        interface: Option<Ipv4Addr>,
        tokens: Option<Arc<TokenCheck>>,
        publisher: Publisher,
        depth: usize,
    ) -> (Hub, FlowEnds) {
        let socket = cfg.port.and_then(|p| {
            let s = UdpSocket::bind(("0.0.0.0", p)).or_else(|e| {
                if p == 0 {
                    return Err(e);
                }
                idn_open_protocol::log::log(&format!(
                    "mixer: IEM: UDP port {p}: {e}; another one taken (GET /api/v1/iem says which)"
                ));
                UdpSocket::bind(("0.0.0.0", 0))
            });
            match s {
                Ok(s) => {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    let _ = s.set_multicast_ttl_v4(1);
                    // Out by the LAN's interface: on a machine with an overlay too (wt0)
                    // the system's own choice may be the overlay (follow-up 3).
                    if let Some(i) = interface
                        && let Err(e) = socket2::SockRef::from(&s).set_multicast_if_v4(&i)
                    {
                        idn_open_protocol::log::log(&format!(
                            "mixer: IEM: multicast by {i}: {e} (the system's choice used)"
                        ));
                    }
                    Some(Arc::new(s))
                }
                Err(e) => {
                    idn_open_protocol::log::log(&format!(
                        "mixer: IEM: no UDP port ({e}): phones can't take the flow"
                    ));
                    None
                }
            }
        });
        let r = random_u64();
        let flow = (r as u32).max(1);
        let group = (socket.is_some() && cfg.multicast).then(|| {
            let (a, b) = ((r >> 32) as u8, (r >> 40) as u8);
            // (Not 239.255.255.x, where well-known groups are: SSDP's .250, SLP's .253.)
            SocketAddrV4::new(
                Ipv4Addr::new(239, 255, a.clamp(1, 254), b.max(1)),
                idn_common::ports::MCAST_IEM,
            )
        });
        let (to_flow, blocks) = std::sync::mpsc::sync_channel(depth);
        let (spare_tx, spare) = std::sync::mpsc::sync_channel(depth);
        for _ in 0..4 {
            let _ = spare_tx.try_send(Vec::new());
        }
        let hub = Hub {
            cfg,
            desk_frame_ms: AtomicU64::new(0),
            flow,
            flow_key: wire::Key::new(idn_open_protocol::random::secure_random()),
            socket,
            group,
            interface,
            to_flow,
            spare: BoostMutex::new(spare),
            dropped: AtomicU64::new(0),
            layout: Mutex::new((Vec::new(), 0, 0)),
            sessions: Mutex::default(),
            ready: Mutex::default(),
            tokens,
            publisher: Mutex::new(publisher),
            source: Mutex::new(None),
            frames: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            late_frames: AtomicU64::new(0),
            meters: Mutex::default(),
            meters_json: Mutex::default(),
        };
        (
            hub,
            FlowEnds {
                blocks,
                spare: spare_tx,
                depth,
            },
        )
    }

    /// The UDP port phones reach, if any.
    pub fn port(&self) -> Option<u16> {
        self.socket
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.port())
    }

    /// The keys `who`'s phone session `client` works with, for the desk's API to answer
    /// (HTTPS from the network): its own, and the multicast copy's. Asked again (a new
    /// token), the same ones, `who` its holder from its next SUBSCRIBE.
    pub fn join(&self, who: &Who, client: u64) -> Result<(wire::Key, wire::Key), String> {
        if client == 0 {
            return Err("client: the phone's own random id, not 0".into());
        }
        if matches!(who.scope, Scope::Bus(_)) {
            return Err("a bus token can't take the IEM flow".into());
        }
        let key = self.sessions.lock_ok().grant(who, client, Instant::now())?;
        Ok((key, self.flow_key.clone()))
    }

    /// The version of channel list `list`, `late` samples late by the desk's processing: the
    /// last one's, or the next when either differs (the flow's packets and `GET /api/v1/iem`
    /// carry it). A phone that sees another asks for the description again, and has the
    /// desk's part of its latency as it is now.
    pub fn layout_of(&self, list: &[FlowChannel], late: usize) -> u16 {
        let mut l = self.layout.lock_ok();
        if l.0 != list || l.1 != late {
            l.0 = list.to_vec();
            l.1 = late;
            l.2 = l.2.wrapping_add(1);
        }
        l.2
    }

    /// The phones' sessions (unicast, multicast).
    pub fn status(&self) -> Value {
        let s = self.sessions.lock_ok();
        let phones: Vec<Value> = s
            .map
            .iter()
            .map(|(client, x)| {
                json!({
                    "client": format!("{client:016x}"),
                    "user": x.who.user,
                    "name": x.who.name,
                    "scope": x.who.scope.as_string(),
                    "mix": x.playing,
                    "address": x.addr.to_string(),
                    "unicast": x.flags & wire::WANT_UNICAST != 0,
                    "multicast": x.flags & wire::WANT_MULTICAST != 0,
                })
            })
            .collect();
        json!({
            "port": self.port(),
            "multicast": self.group.map(|g| json!({"group": g.ip().to_string(), "port": g.port(),
                "interface": self.interface.map(|i| i.to_string())})),
            "source": *self.source.lock_ok(),
            "phones": phones,
            "unicast": s.unicast(),
            "max_phones": self.cfg.max_phones,
            "frames": self.frames.load(Ordering::Relaxed),
            "packets": self.packets.load(Ordering::Relaxed),
            "send_errors": self.send_errors.load(Ordering::Relaxed),
            "late_frames": self.late_frames.load(Ordering::Relaxed),
            "dropped_blocks": self.dropped.load(Ordering::Relaxed),
        })
    }

    /// The phones on mix `id` now (§M.28, the mix's `who`): those playing it (an
    /// `iem:` token's first mix until the phone says another); each holder's name.
    pub fn phones_on(&self, id: &str) -> Vec<Value> {
        self.sessions
            .lock_ok()
            .map
            .values()
            .filter(|x| x.playing.as_deref() == Some(id))
            .map(|x| json!({"name": x.who.name, "user": x.who.user}))
            .collect()
    }

    /// `who`'s phone session `client` plays `mix` now (§M.26 `iem_playing`): one of its
    /// `iem:` token's mixes, or for a `read` or `control` token any. `Ok(true)` when that
    /// changed what the desk knew.
    pub fn set_playing(&self, who: &Who, client: u64, mix: &str) -> Result<bool, String> {
        if let Scope::Iem(mine) = &who.scope
            && !mine.iter().any(|m| m == mix)
        {
            return Err(super::scoped::outside_mix(
                &mine.join(","),
                &format!("mix {mix:?}"),
            ));
        }
        if matches!(who.scope, Scope::Bus(_)) {
            return Err("a bus token has no IEM session".into());
        }
        let mut s = self.sessions.lock_ok();
        let x = s
            .map
            .get_mut(&client)
            .ok_or_else(|| format!("no IEM session {client:016x}"))?;
        if x.who.user != who.user {
            return Err("this client's session is another user's".into());
        }
        if x.playing.as_deref() == Some(mix) {
            return Ok(false);
        }
        x.playing = Some(mix.to_owned());
        Ok(true)
    }

    /// The IDN output's full name (`HOST (Mixer IEM)`), while it exists.
    pub fn source(&self) -> Option<String> {
        self.source.lock_ok().clone()
    }

    /// The IDN output is made on `p` from now on (a waiting desk's Node answered).
    pub(super) fn set_publisher(&self, p: Publisher) {
        *self.publisher.lock_ok() = p;
    }

    /// The sessions `s` (held) changed: where the frames go, built again and swapped in.
    fn sessions_changed(&self, s: &Sessions) {
        let ready = Arc::new(s.ready());
        let old = std::mem::replace(&mut *self.ready.lock_ok(), ready);
        // (Let go of with the lock free: freed here, or by the flow thread when it lets
        // go of its copy.)
        drop(old);
    }

    /// One packet, never waited for (the flow's real-time thread sends the sound): with the
    /// socket's send buffer full it is lost, and counted as an error.
    fn send(&self, sock: &UdpSocket, b: &[u8], to: SocketAddr) {
        match send_now(sock, b, to) {
            Ok(_) => {
                self.packets.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                self.send_errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// A REPLY to session `client`, under its key (none any more: nothing sent).
    fn reply(&self, sock: &UdpSocket, to: SocketAddr, client: u64, status: Status, msg: &str) {
        let layout = self.layout.lock_ok().2;
        let (key, count) = {
            let mut s = self.sessions.lock_ok();
            let Some(g) = s.grants.get_mut(&client) else {
                return;
            };
            g.told += 1;
            (g.key.clone(), g.told)
        };
        let p = Packet::Reply(wire::Reply {
            flow: self.flow,
            client,
            count,
            status,
            layout,
            keepalive_ms: idn_iem::KEEPALIVE_MS,
            timeout_ms: self.cfg.timeout.as_millis().min(u128::from(u16::MAX)) as u16,
            seq: self.frames.load(Ordering::Relaxed) as u32,
            message: msg.to_owned(),
        });
        self.send(sock, &p.sealed(&key), to);
    }

    /// "No such session" to a sender without a key of this desk's (it started again): no
    /// tag, as there is no key they share, and nothing of the flow's in it. The phone asks
    /// the desk's API.
    fn no_session(&self, sock: &UdpSocket, to: SocketAddr, client: u64) {
        let p = Packet::Reply(wire::Reply {
            flow: 0,
            client,
            count: 0,
            status: Status::Unknown,
            layout: 0,
            keepalive_ms: 0,
            timeout_ms: 0,
            seq: 0,
            message: String::new(),
        });
        self.send(sock, &p.to_bytes(), to);
    }
}

/// Starts the flow thread and, with a UDP port, the sessions' thread.
pub(super) fn start(
    sh: &Arc<Shared>,
    ends: FlowEnds,
) -> io::Result<Vec<std::thread::JoinHandle<()>>> {
    let mut threads = Vec::new();
    {
        let sh = sh.clone();
        threads.push(
            std::thread::Builder::new()
                .name("idn-mixer-iem".into())
                .spawn(move || flow(&sh, ends))?,
        );
    }
    if let Some(sock) = sh.iem.socket.clone() {
        let sh = sh.clone();
        threads.push(
            std::thread::Builder::new()
                .name("idn-mixer-iem-net".into())
                .spawn(move || serve(&sh, &sock))?,
        );
    }
    Ok(threads)
}

/// What programs looking for a desk's IEM flow find it by (§E.2.2's roles).
pub const IEM_ROLE: &str = "iem/1";

/// The IEM flow's IDN output is `<desk> IEM`: no output endpoint may take that name.
pub(super) const IEM_FLOW_NAME: &str = "IEM";

impl Shared {
    pub(super) fn audit_iem(&self, who: &Who, action: &str, client: u64, error: Option<&str>) {
        self.audit.record(
            who,
            action,
            &json!({"client": format!("{client:016x}")}),
            error,
        );
    }
}

#[cfg(test)]
mod send_tests {
    use super::send_now;
    use std::net::UdpSocket;
    use std::time::Duration;

    /// A packet sent without waiting arrives, and the socket is a blocking one after it:
    /// its reader's timed waits are as they were.
    #[test]
    fn a_send_that_never_waits_leaves_the_socket_as_it_was() {
        let near = UdpSocket::bind("127.0.0.1:0").unwrap();
        let far = UdpSocket::bind("127.0.0.1:0").unwrap();
        far.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let sent = send_now(&near, b"a packet", far.local_addr().unwrap());
        assert_eq!(sent.unwrap(), 8);
        let mut b = [0u8; 32];
        let (n, _) = far.recv_from(&mut b).unwrap();
        assert_eq!(&b[..n], b"a packet");
        #[cfg(unix)]
        assert!(!socket2::SockRef::from(&near).nonblocking().unwrap());
    }
}
