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
use idn_open_protocol::trust::token::{self, Claims, Scope, TokenError};
use idn_web::{TokenCheck, Who};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::mpsc::{Receiver, Sender, SyncSender, channel};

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
    /// Blocks each of the two holds ([`flow_blocks`]).
    depth: usize,
}

/// Sessions at most (phones listening by multicast count too).
const MAX_SESSIONS: usize = 256;
/// Packets without a session's key answered a second at most ("subscribe again"), to one
/// address and to all. Those with their key are not counted: none sent by others keep a
/// phone off.
const SUBSCRIBES_PER_IP: u32 = 5;
const SUBSCRIBES_ALL: u32 = 50;
/// SUBSCRIBEs a second taken from one phone.
const SUBSCRIBES_PER_PHONE: u32 = 5;
/// Keys kept at most, and at most for one user without a session (its oldest goes).
const MAX_GRANTS: usize = 4 * MAX_SESSIONS;
const GRANTS_PER_USER: usize = 32;
/// A key without a session is kept this long: a phone back sooner needs no other.
const GRANT_KEPT: Duration = Duration::from_secs(600);
/// Refused tokens written to the audit a second at most (the rest only refused).
const REFUSED_AUDITS_PER_S: u32 = 5;
/// A live session's token is checked again this often (its user's tokens withdrawn, the
/// token revoked, its life over, the machine gone from its site), besides at each of the
/// phone's keepalives: a phone whose token no longer holds stops getting the flow within
/// this long (and the sweep's 100 ms), keepalives or not. Never per audio packet.
const TOKEN_RECHECK: Duration = Duration::from_secs(2);

/// What a phone holding a `control` token is told once the desk no longer takes them on
/// the flow (its `iem_control` off).
const CONTROL_REFUSED: &str = "a control token isn't taken on the IEM flow (the desk's iem_control): use an iem:<mix> or read token";

/// Why a session ended without a BYE.
enum Ended {
    /// No keepalive within the timeout.
    Quiet,
    /// Its token no longer holds: withdrawn (its user's "not before", revoked by its id),
    /// expired, or the machine no longer in its site.
    Token(TokenError),
    /// A `control` token, the desk no longer taking them on the flow.
    Control,
}

impl Ended {
    /// The `iem_phone_dropped` event's `reason` (§M.27).
    fn reason(&self) -> &'static str {
        match self {
            Ended::Quiet => "timeout",
            Ended::Token(_) | Ended::Control => "token",
        }
    }

    /// What the phone is told at once, as its next request would be answered: none when
    /// it went quiet (it isn't there to hear it).
    fn refusal(&self) -> Option<(Status, String)> {
        match self {
            Ended::Quiet => None,
            Ended::Token(e) => Some((Status::TokenRefused, e.to_string())),
            Ended::Control => Some((Status::NotAllowed, CONTROL_REFUSED.to_owned())),
        }
    }
}

/// Why checked claims `c` no longer hold on `check` (`None`: they still do), as a refused
/// token is told: expired, the machine in no site, or withdrawn.
fn lapsed(check: &TokenCheck, c: &Claims) -> Option<TokenError> {
    if check.recheck(c) {
        return None;
    }
    Some(if c.exp + token::SKEW < idn_common::epoch::secs() {
        TokenError::Expired
    } else if !check.available() {
        TokenError::NoSite
    } else {
        TokenError::Revoked
    })
}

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

/// What a phone's packet is, by its tag and its count.
#[derive(Debug, PartialEq, Eq)]
enum Proof {
    /// The phone's own, not seen before.
    Held,
    /// Its own, but more SUBSCRIBEs this second than are taken.
    Busy,
    /// Sent before (another sending it again), or overtaken by a newer one: nothing done.
    Again,
    /// No key of the desk's made it (the desk started again, or it is anyone's).
    Unknown,
    /// As that, past what is answered.
    Flood,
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

impl Sessions {
    fn unicast(&self) -> usize {
        self.map
            .values()
            .filter(|s| s.flags & wire::WANT_UNICAST != 0)
            .count()
    }
    fn multicast(&self) -> usize {
        self.map
            .values()
            .filter(|s| s.flags & wire::WANT_MULTICAST != 0)
            .count()
    }

    /// Where the flow's frames go now, built from the sessions (see [`Ready`]).
    fn ready(&self) -> Ready {
        Ready {
            unicast: self
                .map
                .values()
                .filter(|s| s.flags & wire::WANT_UNICAST != 0)
                .map(|s| (s.addr, s.key.clone()))
                .collect(),
            multicast: self.multicast(),
        }
    }

    /// Whether packet `b` from `from`, naming session `client` and counted `count`, is that
    /// phone's own.
    fn proof(
        &mut self,
        b: &[u8],
        (client, count): (u64, u64),
        subscribe: bool,
        from: IpAddr,
        now: Instant,
    ) -> Proof {
        let Some(g) = self.grants.get_mut(&client).filter(|g| g.key.holds(b)) else {
            return if self.admit(from, now) {
                Proof::Unknown
            } else {
                Proof::Flood
            };
        };
        if count <= g.heard {
            return Proof::Again;
        }
        g.heard = count;
        if subscribe {
            if now.duration_since(g.asked.0) >= Duration::from_secs(1) {
                g.asked = (now, 0);
            }
            g.asked.1 += 1;
            if g.asked.1 > SUBSCRIBES_PER_PHONE {
                return Proof::Busy;
            }
        }
        Proof::Held
    }

    /// The key of session `client` for `who`: the one it has, else a new one. Refused when
    /// the session is another user's (the client ids are in the state), or with too many
    /// about.
    fn grant(&mut self, who: &Who, client: u64, now: Instant) -> Result<wire::Key, String> {
        if let Some(g) = self.grants.get_mut(&client) {
            if g.who.user != who.user {
                return Err("this client's session is another user's".into());
            }
            g.who = who.clone();
            g.used = now;
            return Ok(g.key.clone());
        }
        let idle: Vec<(Instant, u64)> = self
            .grants
            .iter()
            .filter(|(c, g)| g.who.user == who.user && !self.map.contains_key(c))
            .map(|(c, g)| (g.used, *c))
            .collect();
        if idle.len() >= GRANTS_PER_USER
            && let Some((_, oldest)) = idle.iter().min()
        {
            self.grants.remove(oldest);
        }
        if self.grants.len() >= MAX_GRANTS {
            return Err("too many phones ask for the IEM flow: try again later".into());
        }
        let key = wire::Key::new(idn_open_protocol::random::secure_random());
        self.grants.insert(
            client,
            Grant {
                key: key.clone(),
                who: who.clone(),
                heard: 0,
                told: 0,
                used: now,
                asked: (now, 0),
            },
        );
        Ok(key)
    }

    /// Keys no session uses go after [`GRANT_KEPT`].
    fn prune_grants(&mut self, now: Instant) {
        let map = &self.map;
        self.grants.retain(|client, g| {
            if map.contains_key(client) {
                g.used = now;
            }
            now.duration_since(g.used) < GRANT_KEPT
        });
    }

    /// Whether a refused token is written to the audit now: [`REFUSED_AUDITS_PER_S`] a
    /// second at most (every one was, up to 50 a second).
    fn audit_refused(&mut self, now: Instant) -> bool {
        let r = self.refused_audits.get_or_insert((now, 0));
        if now.duration_since(r.0) >= Duration::from_secs(1) {
            *r = (now, 0);
        }
        r.1 += 1;
        r.1 <= REFUSED_AUDITS_PER_S
    }

    /// Whether a packet without a key from `ip` is answered now: [`SUBSCRIBES_PER_IP`] a second from
    /// one address, [`SUBSCRIBES_ALL`] in all. One address's refused requests don't use
    /// the budget of all (one machine sending 50 a second kept every phone
    /// out); a new address with the table full is refused before the table is touched
    /// (it is pruned by the sweep, not at each packet: a flood from many addresses walked
    /// it under this lock at each one).
    fn admit(&mut self, ip: IpAddr, now: Instant) -> bool {
        let second = Duration::from_secs(1);
        let all = self.all.get_or_insert((now, 0));
        if now.duration_since(all.0) >= second {
            *all = (now, 0);
        }
        if all.1 >= SUBSCRIBES_ALL || (self.per_ip.len() >= 1024 && !self.per_ip.contains_key(&ip))
        {
            return false;
        }
        let mine = self.per_ip.entry(ip).or_insert((now, 0));
        if now.duration_since(mine.0) >= second {
            *mine = (now, 0);
        }
        mine.1 += 1;
        if mine.1 > SUBSCRIBES_PER_IP {
            return false;
        }
        if let Some(all) = &mut self.all {
            all.1 += 1;
        }
        true
    }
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
    pub spare: Mutex<Receiver<Vec<Vec<f32>>>>,
    /// Blocks the flow thread was too far behind to take.
    pub dropped: AtomicU64,
    /// The flow's channels as last described, and their version (`layout`).
    layout: Mutex<(Vec<FlowChannel>, u16)>,
    sessions: Mutex<Sessions>,
    /// Where the frames go, as the sessions last changed it (replaced with the sessions
    /// held; the flow thread takes only this lock, for a moment, once a block).
    ready: Mutex<Arc<Ready>>,
    pub(super) tokens: Option<Arc<TokenCheck>>,
    publisher: Publisher,
    /// The IDN output's full name, while there is one.
    source: Mutex<Option<String>>,
    /// Frames and packets sent, packets that couldn't be.
    frames: AtomicU64,
    packets: AtomicU64,
    send_errors: AtomicU64,
    /// The flow's channels' levels for the phones' meters (idn-iem.md §I.7.1).
    meters: Mutex<Meters>,
    /// The meters' message as last built, and the [`Meters::version`] it was built from:
    /// one build for every phone reading them.
    meters_json: Mutex<Option<(u64, Value)>>,
}

/// The flow's channels' levels as the flow thread measures them, for the phones that ask
/// on their push channels (`iem_meters`): only while one does.
#[derive(Default)]
struct Meters {
    /// The channels measured (the desk channels' numbers, from 1), in the flow's order.
    ids: Vec<u16>,
    /// Each one's peak (held, falling) and mean square (averaged), linear.
    peak: Vec<f32>,
    ms: Vec<f32>,
    /// Blocks measured.
    seq: u64,
    /// When a phone's push channel last read them: none for [`METERS_IDLE`], not
    /// measured.
    read: Option<Instant>,
    /// Measured since measuring last started again: until then nothing is sent (the
    /// channels and levels from before the pause would be stale).
    fresh: bool,
    /// When the flow thread last measured them or said there is nothing to measure: none
    /// for [`METERS_STALE`] (the thread ended), nothing sent.
    at: Option<Instant>,
    /// Moves with every change to what a phone is sent.
    version: u64,
}

/// The phones' meters are measured while read within this long.
const METERS_IDLE: Duration = Duration::from_secs(2);

/// Meters the flow thread hasn't touched for this long are not sent (frozen levels
/// otherwise, the thread gone).
const METERS_STALE: Duration = Duration::from_secs(2);

impl Meters {
    fn wanted(&self) -> bool {
        self.read.is_some_and(|t| t.elapsed() < METERS_IDLE)
    }

    /// Nothing measured: the list empty, nothing sent until the next measurement.
    fn forget(&mut self) {
        self.ids.clear();
        self.peak.clear();
        self.ms.clear();
        self.fresh = false;
        self.at = None;
        self.version += 1;
    }

    /// The flow thread has nothing to measure (no block): an empty list, sent to a phone
    /// reading them.
    fn none_now(&mut self) {
        if !self.ids.is_empty() {
            self.ids.clear();
            self.peak.clear();
            self.ms.clear();
            self.version += 1;
        }
        if self.wanted() {
            self.version += u64::from(!self.fresh);
            self.fresh = true;
            self.at = Some(Instant::now());
        }
    }

    /// One block of the flow's channels `ids` (from 0); `fall`: what a level keeps of
    /// itself over a block.
    fn measure(&mut self, ids: &[usize], audio: &[Vec<f32>], fall: f32) {
        let same = self.ids.len() == ids.len()
            && self
                .ids
                .iter()
                .zip(ids)
                .all(|(&a, &b)| usize::from(a) == b + 1);
        if !same {
            self.ids = ids.iter().map(|&i| (i + 1) as u16).collect();
            self.peak = vec![0.0; ids.len()];
            self.ms = vec![0.0; ids.len()];
        }
        // (As the phone's own output meter: idn_iem::levels::measure.)
        for ((x, p), m) in audio.iter().zip(&mut self.peak).zip(&mut self.ms) {
            idn_iem::levels::measure(p, m, x.iter().copied(), fall);
        }
        self.seq += 1;
        self.fresh = true;
        self.at = Some(Instant::now());
        self.version += 1;
    }
}

/// A random number (a flow id, a group address): not a secret.
fn random_u64() -> u64 {
    u64::from_le_bytes(idn_open_protocol::random::secure_random())
}

impl Hub {
    /// Binds the UDP port (`cfg.port`; taken, another free one), picks the flow's id and
    /// multicast group, and sends the multicast copy by `interface` (the LAN's; see
    /// [`crate::iem::multicast_interface`]). `rate` and `block`: the desk's.
    pub fn new(
        cfg: IemConfig,
        interface: Option<Ipv4Addr>,
        tokens: Option<Arc<TokenCheck>>,
        publisher: Publisher,
        rate: u32,
        block: usize,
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
        let depth = flow_blocks(rate, block);
        let (to_flow, blocks) = std::sync::mpsc::sync_channel(depth);
        let (spare_tx, spare) = std::sync::mpsc::sync_channel(depth);
        for _ in 0..4 {
            let _ = spare_tx.try_send(Vec::new());
        }
        let hub = Hub {
            cfg,
            flow,
            flow_key: wire::Key::new(idn_open_protocol::random::secure_random()),
            socket,
            group,
            interface,
            to_flow,
            spare: Mutex::new(spare),
            dropped: AtomicU64::new(0),
            layout: Mutex::new((Vec::new(), 0)),
            sessions: Mutex::default(),
            ready: Mutex::default(),
            tokens,
            publisher,
            source: Mutex::new(None),
            frames: AtomicU64::new(0),
            packets: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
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

    /// The version of channel list `list`: the last one's, or the next when it differs
    /// (the flow's packets and `GET /api/v1/iem` carry it).
    pub fn layout_of(&self, list: &[FlowChannel]) -> u16 {
        let mut l = self.layout.lock_ok();
        if l.0 != list {
            l.0 = list.to_vec();
            l.1 = l.1.wrapping_add(1);
        }
        l.1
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

    /// The phones' meters now (idn-iem.md §I.7.1): `{"seq", "ch": {"<id>": [peak dB,
    /// RMS dB]}}`, one decimal; each flow channel after its processing and before its
    /// fader, as the flow carries it. Read, they are measured for a while
    /// ([`METERS_IDLE`]); after a pause they start again from silence, the channels
    /// looked at again, and nothing (null) comes until the first block is measured; nor
    /// while the flow thread hasn't measured for [`METERS_STALE`] (it ended).
    ///
    /// Built once for each measurement, whatever the number of phones; the levels copied
    /// with the meters held and written out after (the flow thread takes them every
    /// block).
    pub fn meters(&self) -> Value {
        let built_for = |version: u64| {
            self.meters_json
                .lock_ok()
                .as_ref()
                .filter(|(v, _)| *v == version)
                .map(|(_, j)| j.clone())
        };
        let (version, seq, ids, peak, ms) = {
            let mut m = self.meters.lock_ok();
            let stale = m.at.is_none_or(|t| t.elapsed() > METERS_STALE);
            if !m.wanted() || (m.fresh && stale) {
                m.forget();
            }
            m.read = Some(Instant::now());
            if !m.fresh {
                return Value::Null;
            }
            if let Some(j) = built_for(m.version) {
                return j;
            }
            (
                m.version,
                m.seq,
                m.ids.clone(),
                m.peak.clone(),
                m.ms.clone(),
            )
        };
        let db = idn_iem::levels::level_db;
        let ch: serde_json::Map<String, Value> = ids
            .iter()
            .zip(peak.iter().zip(&ms))
            .map(|(id, (&p, &ms))| (id.to_string(), json!([db(p), db(ms.max(0.0).sqrt())])))
            .collect();
        let j = json!({"seq": seq, "ch": ch});
        // (Kept unless a newer one was built meanwhile.)
        let mut built = self.meters_json.lock_ok();
        if built.as_ref().is_none_or(|(v, _)| *v < version) {
            *built = Some((version, j.clone()));
        }
        j
    }

    /// The IDN output's full name (`HOST (Mixer IEM)`), while it exists.
    pub fn source(&self) -> Option<String> {
        self.source.lock_ok().clone()
    }

    /// The full name desk `desk`'s IDN output for the flow has, made or not.
    pub(super) fn full_name(&self, desk: &str) -> String {
        self.publisher
            .full_name(&extra_source_name(desk, IEM_FLOW_NAME))
    }

    /// The sessions `s` (held) changed: where the frames go, built again and swapped in.
    fn sessions_changed(&self, s: &Sessions) {
        let ready = Arc::new(s.ready());
        let old = std::mem::replace(&mut *self.ready.lock_ok(), ready);
        // (Let go of with the lock free: freed here, or by the flow thread when it lets
        // go of its copy.)
        drop(old);
    }

    fn send(&self, sock: &UdpSocket, b: &[u8], to: SocketAddr) {
        match sock.send_to(b, to) {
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
        let layout = self.layout.lock_ok().1;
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

/// What the flow thread keeps.
struct Flow {
    ids: Arc<Vec<usize>>,
    chans: Vec<FlowChannel>,
    layout: u16,
    out: OutMaker,
    /// Each channel's encoder and its samples waiting for a whole frame (48 kHz).
    enc: Vec<idn_iem::codec::Encoder>,
    acc: Vec<Vec<f32>>,
    conv: Option<idn_open_protocol::audio::resample::Rate>,
    seq: u32,
    looked: Instant,
    last_block: Instant,
}

impl Flow {
    /// The channel list, the IDN output (asked for) and the encoders for the channels of
    /// `ids` (names from the settings now).
    fn relayout(&mut self, sh: &Shared, ids: &Arc<Vec<usize>>, rate: u32, block: usize) {
        let s = sh.desk.lock_ok().settings_arc();
        let chans = crate::iem::describe(&s, ids);
        let layout = sh.iem.layout_of(&chans);
        self.looked = Instant::now();
        let same_ids = *self.ids == **ids;
        self.ids = ids.clone();
        if layout == self.layout && self.chans == chans && same_ids {
            return;
        }
        self.layout = layout;
        self.chans = chans;
        if !same_ids {
            // Encoders and frames afresh for the new list (a frame's channels together).
            // (All or none: one missing, no frame was ever encoded and the waiting
            // samples grew a block every period for as long as anyone listened
            // 3.)
            let enc: Vec<_> = (0..ids.len())
                .filter_map(|_| {
                    idn_iem::codec::Encoder::new(idn_iem::FRAME_SAMPLES, idn_iem::BITRATE)
                        .map_err(|e| idn_open_protocol::log::log(&format!("mixer: IEM: {e}")))
                        .ok()
                })
                .collect();
            if enc.len() == ids.len() {
                self.enc = enc;
                self.acc = vec![Vec::with_capacity(idn_iem::FRAME_SAMPLES * 4); ids.len()];
            } else {
                self.enc = Vec::new();
                self.acc = Vec::new();
            }
            // (None made at another rate: the phones get nothing, not the desk's rate
            // played as 48 kHz, its pitch and speed wrong.)
            self.conv = None;
            if rate != idn_iem::RATE && !ids.is_empty() {
                match idn_open_protocol::audio::resample::Rate::new(
                    rate,
                    idn_iem::RATE,
                    ids.len(),
                    block,
                    0.0,
                ) {
                    Ok(c) => self.conv = Some(c),
                    Err(e) => idn_open_protocol::log::log(&format!(
                        "mixer: IEM: no converter from {rate} Hz to {} Hz ({e}): nothing is sent to the phones",
                        idn_iem::RATE
                    )),
                }
            }
        }
        let labels: Vec<String> = self.chans.iter().map(FlowChannel::label).collect();
        // Its sound: the desk's IEM channels (idn-routing.md §A.16).
        let origin = idn_open_protocol::node::routing::AudioOrigin {
            kind: "desk".into(),
            device: sh.cfg.name.clone(),
            channels: labels.clone(),
        };
        self.out.ask(Wanted {
            ids: ids.clone(),
            labels,
            origin,
        });
    }
}

/// The IDN output wanted: for the channels `ids` (none: no output), under `labels`.
struct Wanted {
    ids: Arc<Vec<usize>>,
    labels: Vec<String>,
    origin: idn_open_protocol::node::routing::AudioOrigin,
}

/// The flow's IDN output, made and closed on a thread of its own: closing one takes a tenth
/// of a second (its receivers told, its threads waited for), and the flow's thread, which
/// has the phones' sound too, lost blocks each time a channel was marked. Between an old
/// one's end and the new one the flow goes on without.
struct OutMaker {
    out: Arc<Mutex<Option<Arc<Output>>>>,
    ask: Option<Sender<Wanted>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OutMaker {
    fn start(sh: &Arc<Shared>) -> OutMaker {
        let out: Arc<Mutex<Option<Arc<Output>>>> = Arc::default();
        let (ask, asked) = channel::<Wanted>();
        let thread = {
            let (sh, out) = (sh.clone(), out.clone());
            std::thread::Builder::new()
                .name("idn-mixer-iem-out".into())
                .spawn(move || {
                    keep_output(&sh, &out, &asked);
                    // (With the flow, before the desk's publisher.)
                    let last = out.lock_ok().take();
                    drop(last);
                    *sh.iem.source.lock_ok() = None;
                })
        };
        let thread = thread
            .map_err(|e| {
                idn_open_protocol::log::log(&format!("mixer: IEM: no IDN output: {e}"));
            })
            .ok();
        OutMaker {
            out,
            ask: Some(ask),
            thread,
        }
    }

    fn ask(&self, w: Wanted) {
        if let Some(a) = &self.ask {
            let _ = a.send(w);
        }
    }
}

impl Drop for OutMaker {
    fn drop(&mut self) {
        self.ask = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Keeps `out` as last asked for, until nobody asks any more: one that can't be made is
/// tried again, half a second later and then less often.
fn keep_output(sh: &Shared, out: &Mutex<Option<Arc<Output>>>, asked: &Receiver<Wanted>) {
    let mut again =
        idn_common::backoff::Backoff::new(Duration::from_millis(500), Duration::from_secs(30));
    let mut now: Arc<Vec<usize>> = Arc::default();
    let mut missing: Option<Wanted> = None;
    loop {
        let next = match (&missing, again.current()) {
            (Some(_), Some(wait)) => match asked.recv_timeout(wait) {
                Ok(w) => Some(w),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => missing.take(),
                Err(_) => return,
            },
            _ => asked.recv().ok(),
        };
        let Some(mut w) = next else { return };
        // (Only the last of several.)
        while let Ok(later) = asked.try_recv() {
            w = later;
        }
        missing = None;
        // Kept with the same channels under other names, told those (made again for a
        // rename, its receivers lost its sound until they had reconnected).
        let same = out.lock_ok().clone().filter(|_| w.ids == now);
        if let Some(o) = same {
            o.set_audio_labels(w.labels);
            o.set_audio_origin(&w.origin);
            continue;
        }
        let old = out.lock_ok().take();
        drop(old);
        *sh.iem.source.lock_ok() = None;
        now = w.ids.clone();
        if w.ids.is_empty() {
            again.reset();
            continue;
        }
        let name = extra_source_name(&sh.cfg.name, IEM_FLOW_NAME);
        let cfg = OutputConfig {
            audio_labels: w.labels.clone(),
            roles: vec![IEM_ROLE.into()],
            // One stream for every wired listener (`mcast/1`), for those that ask.
            multicast: Some(Default::default()),
            ..OutputConfig::new(&name)
        };
        match Output::new(&sh.iem.publisher, cfg) {
            Ok(o) => {
                again.reset();
                o.set_audio_origin(&w.origin);
                *sh.iem.source.lock_ok() = Some(sh.iem.publisher.full_name(&name));
                *out.lock_ok() = Some(Arc::new(o));
            }
            Err(e) => {
                // (Said at the first try.)
                if again.current().is_none() {
                    idn_open_protocol::log::log(&format!(
                        "mixer: IEM: the IDN output {name:?}: {e}"
                    ));
                }
                again.next();
                missing = Some(w);
            }
        }
    }
}

/// What programs looking for a desk's IEM flow find it by (§E.2.2's roles).
pub const IEM_ROLE: &str = "iem/1";

/// The IEM flow's IDN output is `<desk> IEM`: no output endpoint may take that name.
pub(super) const IEM_FLOW_NAME: &str = "IEM";

/// Blocks the flow thread's queue holds, and its pool of spare buffers for the clock
/// thread: 20 ms or more of them at the desk's rate, whatever the block, as the output
/// thread's queue. (It was 8: under 3 ms of 32 samples at 96 kHz, and a block past them is
/// lost to the ears.)
fn flow_blocks(rate: u32, block: usize) -> usize {
    (rate as usize / 50).div_ceil(block.max(1)).max(8)
}

/// The pool of spare buffers made ready for a new list of `chans` channels of `block`
/// samples, here on the flow thread: those in it reshaped, then as many new ones as it
/// holds (`depth`). (The clock thread made a buffer's channels as it tapped them, and the pool
/// began with four empty ones: a stall of this thread, or a channel marked, allocated
/// there.)
fn ready_spares(
    pool: &Mutex<Receiver<Vec<Vec<f32>>>>,
    back: &SyncSender<Vec<Vec<f32>>>,
    chans: usize,
    block: usize,
    depth: usize,
) {
    let shape = |mut a: Vec<Vec<f32>>| {
        a.resize_with(chans, Vec::new);
        for c in &mut a {
            c.reserve(block.saturating_sub(c.len()));
        }
        a
    };
    // (One at a time: the clock thread takes from the pool every block.)
    for _ in 0..depth {
        let Ok(a) = pool.lock_ok().try_recv() else {
            break;
        };
        if back.try_send(shape(a)).is_err() {
            break;
        }
    }
    for _ in 0..depth {
        if back.try_send(shape(Vec::new())).is_err() {
            break;
        }
    }
}

/// A block read: to the IDN output when there is one, its buffers shared with it (not
/// copied: shared sound buffers) and a buffer of the pool's handed to
/// the clock thread in their place; else its own buffers back to the clock thread.
fn hand_on(
    sh: &Shared,
    out: &OutMaker,
    pool: &idn_open_protocol::api::SamplePool,
    spare: &SyncSender<Vec<Vec<f32>>>,
    audio: Vec<Vec<f32>>,
    stamp: i64,
    block: usize,
) {
    // (Never waited for: held only as another output takes its place.)
    let out = out.out.try_lock_ok();
    let Some(o) = out.as_deref().and_then(Option::as_ref) else {
        let _ = spare.try_send(audio);
        return;
    };
    let n = audio.len();
    let shared = audio.into_iter().map(|c| pool.share(c)).collect();
    let _ = o.send_audio(
        AudioBlock::shared(sh.rate, shared),
        AudioOptions {
            paced_by_site: sh.paced_by_site.load(Ordering::Relaxed),
            // When the block was due, as the desk's own output: this thread's lateness was
            // measured as the source's.
            timestamp: Some(stamp),
            ..AudioOptions::default()
        },
    );
    // (Empty, with room for a block: the tap fills them.)
    let next = (0..n)
        .map(|_| {
            let mut v = pool.take(0);
            v.reserve(block);
            v
        })
        .collect();
    let _ = spare.try_send(next);
}

/// The flow thread: each block to the IDN output, and coded for the phones while any
/// listens.
fn flow(sh: &Arc<Shared>, ends: FlowEnds) {
    // However the thread ends (stopped, its sender gone, a panic): the phones' meters are
    // no longer measured, so none are sent (not the last levels, frozen).
    struct MetersEnd<'a>(&'a Hub);
    impl Drop for MetersEnd<'_> {
        fn drop(&mut self) {
            self.0.meters.lock_ok().forget();
        }
    }
    let _meters_end = MetersEnd(&sh.iem);
    // The ears' sound: real-time as the clock that hands it the blocks (it waits for each).
    // (Channels coded for the phones can fill its time: a pause now and then all the same.)
    idn_common::rt::audio_this_thread();
    let mut pause = idn_common::pause::Pause::new();
    let rate = sh.rate;
    let block = sh.desk.lock_ok().block();
    let mut f = Flow {
        ids: Arc::default(),
        chans: Vec::new(),
        layout: 0,
        out: OutMaker::start(sh),
        enc: Vec::new(),
        acc: Vec::new(),
        conv: None,
        seq: 0,
        looked: Instant::now(),
        last_block: Instant::now(),
    };
    let mut frame = vec![0f32; idn_iem::FRAME_SAMPLES];
    // The buffers of blocks sent to the IDN output, back from it for the clock thread.
    let pool = idn_open_protocol::api::SamplePool::new(4 * ends.depth * 16);
    // What a meter keeps of itself over a block (idn-iem.md §I.7.1).
    let fall =
        idn_iem::levels::meter_fall(block as f32 / rate as f32, idn_iem::levels::METER_TIME_S);
    while !sh.stop.load(Ordering::Relaxed) {
        pause.turn();
        let b = match ends.blocks.recv_timeout(Duration::from_millis(100)) {
            Ok(b) => b,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // No channel marked now (the clock thread sends nothing): the output goes.
                if !f.ids.is_empty() && f.last_block.elapsed() > Duration::from_millis(500) {
                    f.relayout(sh, &Arc::default(), rate, block);
                }
                // (Nor meters: the phones' list empties; an empty list is what there is
                // now, sent to a phone reading them.)
                if f.last_block.elapsed() > Duration::from_millis(500) {
                    sh.iem.meters.lock_ok().none_now();
                }
                continue;
            }
            Err(_) => break,
        };
        f.last_block = Instant::now();
        if *b.ids != *f.ids || f.looked.elapsed() > Duration::from_millis(500) {
            let new = *b.ids != *f.ids;
            f.relayout(sh, &b.ids, rate, block);
            if new {
                ready_spares(&sh.iem.spare, &ends.spare, b.ids.len(), block, ends.depth);
            }
        }
        // The phones' meters, while one reads them (here, not on the clock thread).
        {
            let mut m = sh.iem.meters.lock_ok();
            if m.wanted() {
                m.measure(&b.ids, &b.audio, fall);
            }
        }
        // Where this block's frames go: one look (a count bumped, nothing built).
        let to = sh.iem.ready.lock_ok().clone();
        let (uni, multi) = (to.unicast.len(), to.multicast);
        let Some(sock) = sh.iem.socket.clone().filter(|_| uni + multi > 0) else {
            f.acc.iter_mut().for_each(Vec::clear);
            hand_on(sh, &f.out, &pool, &ends.spare, b.audio, b.stamp, block);
            continue;
        };
        // To 48 kHz, onto each channel's waiting samples.
        match &mut f.conv {
            Some(c) => {
                c.push(&b.audio);
                let acc = &mut f.acc;
                let _ = c.pull(|o, n| {
                    for (a, x) in acc.iter_mut().zip(o) {
                        a.extend_from_slice(&x[..n]);
                    }
                });
            }
            None if rate == idn_iem::RATE => {
                for (a, x) in f.acc.iter_mut().zip(&b.audio) {
                    a.extend_from_slice(x);
                }
            }
            // At another rate with no converter (said when it failed): nothing encoded.
            None => f.acc.iter_mut().for_each(Vec::clear),
        }
        hand_on(sh, &f.out, &pool, &ends.spare, b.audio, b.stamp, block);
        while f
            .acc
            .first()
            .is_some_and(|a| a.len() >= idn_iem::FRAME_SAMPLES)
            && f.enc.len() == f.acc.len()
        {
            let (time, flags) = match idn_open_protocol::node::clock::site_now() {
                Some(t) => (t.max(0) as u64, wire::TIME_SITE),
                None => (idn_open_protocol::ptp::mono_ns().max(0) as u64, 0),
            };
            // (The frame's first sample was taken the waiting samples' time ago.)
            let behind = f.acc[0].len() as u64 * 1_000_000_000 / u64::from(idn_iem::RATE);
            let mut entries = Vec::with_capacity(f.acc.len());
            for ((a, e), ch) in f.acc.iter_mut().zip(&mut f.enc).zip(&f.chans) {
                frame.copy_from_slice(&a[..idn_iem::FRAME_SAMPLES]);
                a.drain(..idn_iem::FRAME_SAMPLES);
                for v in &mut frame {
                    *v = if v.is_finite() {
                        v.clamp(-1.0, 1.0)
                    } else {
                        0.0
                    };
                }
                if let Ok(data) = e.encode(&frame) {
                    entries.push(wire::Entry {
                        id: ch.id,
                        data: data.to_vec(),
                    });
                }
            }
            let mut packets = wire::pack_frame(
                sh.iem.flow,
                f.layout,
                f.seq,
                time.saturating_sub(behind),
                flags,
                idn_iem::FRAME_SAMPLES as u16,
                entries,
            );
            f.seq = f.seq.wrapping_add(1);
            sh.iem.frames.fetch_add(1, Ordering::Relaxed);
            // (Tagged in place, for the group and for each phone.)
            for p in &mut packets {
                if let Some(g) = sh.iem.group.filter(|_| multi > 0) {
                    sh.iem.flow_key.seal(p);
                    sh.iem.send(&sock, p, SocketAddr::V4(g));
                }
                for (a, key) in &to.unicast {
                    key.seal(p);
                    sh.iem.send(&sock, p, *a);
                }
            }
        }
    }
}

/// The sessions' thread: requests and keepalives; sessions that went quiet, and
/// tokens no longer valid, end.
fn serve(sh: &Arc<Shared>, sock: &UdpSocket) {
    let mut buf = vec![0u8; wire::MAX_PACKET + 1];
    let mut swept = Instant::now();
    while !sh.stop.load(Ordering::Relaxed) {
        // (Windows says a phone's port closed as an error on the next receive: none here.)
        if let Some((n, from)) = idn_common::net::recv_or_wait(sock, &mut buf)
            && let Some(p) = wire::parse(&buf[..n])
        {
            handle(sh, sock, &buf[..n], p, from);
        }
        let now = Instant::now();
        let since = now.saturating_duration_since(swept);
        if since >= Duration::from_millis(100) {
            swept = now;
            // A sweep this late: the desk itself wasn't running (its process stopped and
            // continued, as a debugger or a paused machine does), so no phone could be
            // heard meanwhile; each gets a whole timeout again from now rather than being
            // dropped as quiet for time the desk was asleep.
            if since >= SWEEP_STALL {
                for x in sh.iem.sessions.lock_ok().map.values_mut() {
                    x.last = now;
                }
            }
            sweep(sh, sock);
        }
    }
}

/// A gap this long between the sessions' sweeps (due every 100 ms) means the desk itself
/// was not running: a phone keeps its session alive every second, and is let go after
/// five without one.
const SWEEP_STALL: Duration = Duration::from_secs(1);

/// Sessions not renewed within the timeout, or whose token no longer holds (checked again
/// every [`TOKEN_RECHECK`]; a `control` one: also once the desk's `iem_control` is off),
/// end.
fn sweep(sh: &Shared, sock: &UdpSocket) {
    let hub = &sh.iem;
    // (Read before the sessions are held: the desk's lock is never taken inside theirs.)
    let control_ok = sh.desk.lock_ok().settings().iem_control;
    let mut s = hub.sessions.lock_ok();
    // The subscribe rate table: addresses not heard from for a second go.
    let now = Instant::now();
    s.per_ip
        .retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(1));
    s.prune_grants(now);
    let timeout = hub.cfg.timeout;
    s.refused.retain(|_, r| now.duration_since(r.3) < timeout);
    // Sessions that went quiet or whose token no longer holds, and why.
    let gone: Vec<(u64, Ended)> = s
        .map
        .iter_mut()
        .filter_map(|(client, x)| {
            if now.duration_since(x.last) >= timeout {
                return Some((*client, Ended::Quiet));
            }
            if now.duration_since(x.checked) >= TOKEN_RECHECK {
                x.checked = now;
                if let (Some(c), Some(t)) = (&x.claims, &hub.tokens)
                    && let Some(e) = lapsed(t, c)
                {
                    return Some((*client, Ended::Token(e)));
                }
            }
            // A control token taken while the desk allowed it: ends once it no longer does.
            (!control_ok && x.claims.is_some() && matches!(x.who.scope, Scope::Control))
                .then_some((*client, Ended::Control))
        })
        .collect();
    let ended: Vec<(u64, Session, Ended)> = gone
        .into_iter()
        .filter_map(|(client, why)| s.map.remove(&client).map(|x| (client, x, why)))
        .collect();
    if ended.is_empty() {
        return;
    }
    hub.sessions_changed(&s);
    drop(s);
    dropped(sh, sock, ended);
}

/// Sessions ended without a BYE (each one's client id, its session and why), already out
/// of the sessions and of where the frames go: each in the audit and a typed event
/// (§M.27); a phone whose token was the cause told at once, and its KEEPALIVEs answered
/// the same way for a while (its SUBSCRIBEs are refused by the token's check); the
/// state's list of phones changed.
fn dropped(sh: &Shared, sock: &UdpSocket, ended: Vec<(u64, Session, Ended)>) {
    if ended.is_empty() {
        return;
    }
    for (client, x, why) in ended {
        sh.audit_iem(&x.who, "iem_session_end", client, None);
        // A typed event: a phone that stopped renewing its session (out of the Wi-Fi's
        // reach, its app stopped), or whose token no longer holds (withdrawn, expired).
        let peer = x.addr;
        let whose = if x.who.name.is_empty() {
            peer.to_string()
        } else {
            format!("{} ({peer})", x.who.name)
        };
        let phone = match &x.playing {
            Some(m) => format!("IEM phone {whose} of mix {m}"),
            None => format!("IEM phone {whose}"),
        };
        let text = match &why {
            Ended::Quiet => format!("{phone} dropped: no keepalive"),
            Ended::Token(e) => format!("{phone} dropped: {e}"),
            Ended::Control => {
                format!("{phone} dropped: control tokens are no longer taken on the IEM flow")
            }
        };
        sh.events.emit(
            "iem_phone_dropped",
            "warning",
            &text,
            json!({"mix": x.playing, "peer": peer.to_string(),
                   "client": format!("{client:016x}"), "user": x.who.user,
                   "reason": why.reason(), "error": why.refusal().map(|(_, m)| m)}),
        );
        // (Told after the event: by the time the phone hears, the desk has said it.)
        if let Some((status, msg)) = why.refusal() {
            sh.iem.reply(sock, peer, client, status, &msg);
            let mut s = sh.iem.sessions.lock_ok();
            if s.refused.len() < MAX_SESSIONS {
                s.refused
                    .insert(client, (peer, status, msg, Instant::now()));
            }
        }
    }
    // (A listener gone changes the state's list of phones.)
    sh.version.bump();
}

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

/// Packet `b` of a phone's, read as `p`: nothing done for one without its session's key, or
/// seen before.
fn handle(sh: &Arc<Shared>, sock: &UdpSocket, b: &[u8], p: Packet, from: SocketAddr) {
    let hub = &sh.iem;
    let (client, count, subscribing) = match &p {
        Packet::Subscribe(s) => (s.client, s.count, true),
        Packet::Keepalive { client, count, .. } | Packet::Bye { client, count, .. } => {
            (*client, *count, false)
        }
        Packet::Audio(_) | Packet::Reply(_) => return,
    };
    let now = Instant::now();
    let proof = hub
        .sessions
        .lock_ok()
        .proof(b, (client, count), subscribing, from.ip(), now);
    match proof {
        Proof::Held => {}
        Proof::Busy => {
            let why = "too many requests: try again in a second";
            return hub.reply(sock, from, client, Status::Busy, why);
        }
        Proof::Unknown => {
            // (In the audit too, as every refusal (idn-iem.md §I.5), a few a second.)
            if subscribing && hub.sessions.lock_ok().audit_refused(now) {
                let mut w = Who::host("?");
                w.peer = from.to_string();
                let why = "no key of this desk's for the session";
                sh.audit_iem(&w, "iem_subscribe", client, Some(why));
            }
            return hub.no_session(sock, from, client);
        }
        Proof::Again | Proof::Flood => return,
    }
    match p {
        Packet::Subscribe(req) => subscribe(sh, sock, req, from),
        Packet::Keepalive { client, .. } => {
            // The session renewed, and its token taken to be checked again (here, with
            // the sessions free).
            let (held, told) = {
                let mut s = hub.sessions.lock_ok();
                let held = s.map.get_mut(&client).filter(|x| x.addr == from).map(|x| {
                    let now = Instant::now();
                    x.last = now;
                    x.checked = now;
                    x.claims.clone()
                });
                // A session ended lately for its token: answered as it was told.
                let told = s
                    .refused
                    .get(&client)
                    .filter(|r| held.is_none() && r.0 == from)
                    .map(|r| (r.1, r.2.clone()));
                (held, told)
            };
            let Some(claims) = held else {
                match told {
                    Some((status, msg)) => hub.reply(sock, from, client, status, &msg),
                    None => hub.reply(sock, from, client, Status::Unknown, "subscribe again"),
                }
                return;
            };
            // Its token checked again at each keepalive: one no longer holding (withdrawn,
            // expired) ends the session now, the phone told why.
            let refused = claims
                .as_ref()
                .zip(hub.tokens.as_ref())
                .and_then(|(c, t)| lapsed(t, c));
            let Some(e) = refused else {
                hub.reply(sock, from, client, Status::Ok, "");
                return;
            };
            let gone = {
                let mut s = hub.sessions.lock_ok();
                // (The same session still: not one subscribed again meanwhile.)
                let same = s
                    .map
                    .get(&client)
                    .is_some_and(|x| x.addr == from && x.claims == claims);
                let gone = same.then(|| s.map.remove(&client)).flatten();
                if gone.is_some() {
                    hub.sessions_changed(&s);
                }
                gone
            };
            // (Not the same: the sweep ended it and told the phone, or the phone subscribed
            // again meanwhile and was answered.)
            if let Some(x) = gone {
                dropped(sh, sock, vec![(client, x, Ended::Token(e))]);
            }
        }
        Packet::Bye { client, .. } => {
            let gone = {
                let mut s = hub.sessions.lock_ok();
                let mine = s.map.get(&client).is_some_and(|x| x.addr == from);
                let gone = mine.then(|| s.map.remove(&client)).flatten();
                if gone.is_some() {
                    hub.sessions_changed(&s);
                }
                gone
            };
            if let Some(x) = gone {
                sh.audit_iem(&x.who, "iem_session_end", client, None);
                // (A listener gone changes the state's list of phones.)
                sh.version.bump();
            }
        }
        Packet::Audio(_) | Packet::Reply(_) => {}
    }
}

fn subscribe(sh: &Arc<Shared>, sock: &UdpSocket, req: wire::Subscribe, from: SocketAddr) {
    let hub = &sh.iem;
    let client = req.client;
    let refuse = |status: Status, msg: &str| {
        hub.reply(sock, from, client, status, msg);
    };
    // Who: as it asked the desk's API for its key.
    let holder = {
        let s = hub.sessions.lock_ok();
        s.grants
            .get(&client)
            .map(|g| (g.who.clone(), g.key.clone()))
    };
    let Some((mut who, key)) = holder else {
        return;
    };
    who.peer = from.to_string();
    let claims = who.token.clone();
    // Refused: in the audit, a few a second at most.
    let audited = |status: Status, msg: &str| {
        if hub.sessions.lock_ok().audit_refused(Instant::now()) {
            sh.audit_iem(&who, "iem_subscribe", client, Some(msg));
        }
        refuse(status, msg);
    };
    if req.flags & (wire::WANT_UNICAST | wire::WANT_MULTICAST) == 0 {
        return audited(Status::Bad, "what it wants: unicast or multicast");
    }
    // A token from the network (an IEM mix's, read or control), holding still; this
    // machine needs none.
    match (&claims, &hub.tokens) {
        (None, _) if from.ip().is_loopback() && hub.cfg.trust_loopback => {}
        (None, _) => {
            return audited(
                Status::TokenNeeded,
                "a site token (iem:<mix>, read or control) is needed",
            );
        }
        (Some(_), None) => {
            return audited(
                Status::TokenRefused,
                "this desk takes no site tokens (its machine is in no site)",
            );
        }
        (Some(c), Some(check)) => {
            if let Some(e) = lapsed(check, c) {
                return audited(Status::TokenRefused, &e.to_string());
            }
        }
    }
    // A `control` token over the flow only when the desk allows it (an
    // option, off by default). This machine's own requests carry none.
    if claims.is_some()
        && matches!(who.scope, Scope::Control)
        && !sh.desk.lock_ok().settings().iem_control
    {
        sh.audit_iem(
            &who,
            "iem_subscribe",
            client,
            Some("control token, not allowed here"),
        );
        return refuse(Status::NotAllowed, CONTROL_REFUSED);
    }
    let listen = matches!(who.scope, Scope::Read | Scope::Control | Scope::Iem(_));
    if !listen {
        sh.audit_iem(&who, "iem_subscribe", client, Some("a bus token"));
        return refuse(Status::NotAllowed, "a bus token can't take the IEM flow");
    }
    let mut s = hub.sessions.lock_ok();
    let fresh = !s.map.contains_key(&client);
    // A session moves to another address (a phone that roamed) with its key alone: a
    // SUBSCRIBE of its own sent again from elsewhere is dropped by its count.
    let moved = s.map.get(&client).map(|x| x.addr).filter(|a| *a != from);
    let was_unicast = s
        .map
        .get(&client)
        .is_some_and(|x| x.flags & wire::WANT_UNICAST != 0);
    if req.flags & wire::WANT_UNICAST != 0 && !was_unicast && s.unicast() >= hub.cfg.max_phones {
        drop(s);
        sh.audit_iem(&who, "iem_subscribe", client, Some("full"));
        return refuse(
            Status::Full,
            &format!("the desk sends to {} phones already", hub.cfg.max_phones),
        );
    }
    // (Not this machine's own.)
    let here = s
        .map
        .iter()
        .filter(|(c, x)| **c != client && x.addr.ip() == from.ip())
        .count();
    let most = hub.cfg.phones_per_address;
    if !from.ip().is_loopback() && here >= most {
        drop(s);
        sh.audit_iem(
            &who,
            "iem_subscribe",
            client,
            Some("too many of one address"),
        );
        return refuse(
            Status::Full,
            &format!("the desk sends to {most} phones of this address already"),
        );
    }
    if fresh && s.map.len() >= MAX_SESSIONS {
        drop(s);
        sh.audit_iem(&who, "iem_subscribe", client, Some("too many sessions"));
        return refuse(Status::Full, "too many sessions");
    }
    // A renewed session keeps the mix it said it plays while its token allows it.
    let before = s.map.get(&client).and_then(|x| x.playing.clone());
    let playing = match &who.scope {
        Scope::Iem(mine) => before
            .filter(|p| mine.contains(p))
            .or_else(|| mine.first().cloned()),
        _ => before,
    };
    s.refused.remove(&client);
    let old = s.map.insert(
        client,
        Session {
            addr: from,
            key,
            flags: req.flags,
            who: who.clone(),
            playing,
            claims,
            last: Instant::now(),
            checked: Instant::now(),
        },
    );
    // (Where the frames go changes with a new session, an address or what it wants.)
    if old.is_none_or(|x| x.addr != from || x.flags != req.flags) {
        hub.sessions_changed(&s);
    }
    drop(s);
    if fresh {
        sh.audit_iem(&who, "iem_subscribe", client, None);
    } else if let Some(old) = moved {
        sh.audit.record(
            &who,
            "iem_session_moved",
            &json!({"client": format!("{client:016x}"), "from": old.to_string()}),
            None,
        );
    }
    hub.reply(sock, from, client, Status::Ok, "");
    // (A new listener changes the state's list of phones.)
    sh.version.bump();
}

#[cfg(test)]
mod meter_tests {
    use super::Meters;

    /// A NaN or infinity in the flow, or a wild sample, leaves the levels finite; a
    /// measurement marks them fresh.
    #[test]
    fn meters_stay_finite() {
        let mut m = Meters::default();
        assert!(!m.fresh);
        let block = vec![
            vec![f32::NAN, 0.5, f32::INFINITY],
            vec![f32::NEG_INFINITY, f32::MAX, -f32::MAX],
        ];
        for _ in 0..1000 {
            m.measure(&[0, 1], &block, 0.9);
        }
        assert!(m.fresh);
        assert_eq!(m.ids, vec![1u16, 2]);
        assert!(
            m.peak.iter().chain(&m.ms).all(|v| v.is_finite()),
            "{:?} {:?}",
            m.peak,
            m.ms
        );
        assert!((m.peak[0] - 0.5).abs() < 1e-6);
    }

    /// Forgotten (the flow thread ended, or the meters went unread): nothing to send, and
    /// what a phone is sent moves on; an empty list is sent while read with no block.
    #[test]
    fn meters_forget_and_say_none() {
        let mut m = Meters::default();
        m.measure(&[0], &[vec![0.5; 8]], 0.9);
        let v = m.version;
        assert!(m.fresh && m.at.is_some());
        m.forget();
        assert!(!m.fresh && m.at.is_none() && m.ids.is_empty());
        assert!(m.version > v);
        // Not read: nothing said.
        m.none_now();
        assert!(!m.fresh);
        m.read = Some(std::time::Instant::now());
        let v = m.version;
        m.none_now();
        assert!(m.fresh && m.ids.is_empty() && m.at.is_some());
        assert!(m.version > v);
        // Again, nothing changed: the same message.
        let v = m.version;
        m.none_now();
        assert_eq!(m.version, v);
    }
}

#[cfg(test)]
mod admit_tests {
    use super::{Instant, IpAddr, SUBSCRIBES_ALL, SUBSCRIBES_PER_IP, Sessions};

    /// One address flooding subscribes is held to its own limit and leaves the budget of
    /// all for the others (it used it up, and no phone could join).
    #[test]
    fn one_address_does_not_use_up_the_budget_of_all() {
        let mut s = Sessions::default();
        let now = Instant::now();
        let flood: IpAddr = "192.0.2.1".parse().unwrap();
        let taken = (0..10 * SUBSCRIBES_ALL)
            .filter(|_| s.admit(flood, now))
            .count();
        assert_eq!(taken, SUBSCRIBES_PER_IP as usize);
        let phone: IpAddr = "192.0.2.2".parse().unwrap();
        assert!(s.admit(phone, now), "a phone still joins");
        // The budget of all still holds across many addresses.
        let taken = (0..2 * SUBSCRIBES_ALL)
            .filter(|i| s.admit(IpAddr::from([10, 0, (i / 256) as u8, (i % 256) as u8]), now))
            .count();
        assert_eq!(taken, (SUBSCRIBES_ALL - SUBSCRIBES_PER_IP - 1) as usize);
    }
}

#[cfg(test)]
mod grant_tests {
    use super::*;

    fn keepalive(key: &wire::Key, client: u64, count: u64) -> Vec<u8> {
        Packet::Keepalive {
            flow: 0,
            client,
            count,
        }
        .sealed(key)
    }

    /// A few addresses sending requests without a key use up what is answered to such, and
    /// a phone with its key is taken all the same, in the same second.
    #[test]
    fn a_flood_does_not_keep_a_phone_off() {
        let mut s = Sessions::default();
        let now = Instant::now();
        let who = Who::host("alice");
        let key = s.grant(&who, 7, now).unwrap();
        let forged = keepalive(&wire::Key::new([1; 32]), 7, 1);
        let mut answered = 0;
        for i in 0..200u32 {
            let ip = IpAddr::from([192, 0, 2, (i % 10) as u8]);
            match s.proof(&forged, (7, 1), true, ip, now) {
                Proof::Unknown => answered += 1,
                p => assert_eq!(p, Proof::Flood),
            }
        }
        assert_eq!(answered, SUBSCRIBES_ALL);
        // (One of the flooding addresses: its own.)
        let ip = IpAddr::from([192, 0, 2, 1]);
        let own = keepalive(&key, 7, 1);
        assert_eq!(s.proof(&own, (7, 1), true, ip, now), Proof::Held);
        assert_eq!(s.proof(&own, (7, 1), true, ip, now), Proof::Again);
        // Its own too many: told so.
        for n in 2..=u64::from(SUBSCRIBES_PER_PHONE) {
            let b = keepalive(&key, 7, n);
            assert_eq!(s.proof(&b, (7, n), true, ip, now), Proof::Held);
        }
        let b = keepalive(&key, 7, 99);
        assert_eq!(s.proof(&b, (7, 99), true, ip, now), Proof::Busy);
    }

    /// A session's key is its user's alone and good for that session alone; the keys a
    /// user may have without a session are bounded, and go with time.
    #[test]
    fn keys_are_one_sessions_and_bounded() {
        let mut s = Sessions::default();
        let now = Instant::now();
        let (alice, bob) = (Who::host("alice"), Who::host("bob"));
        let key = s.grant(&alice, 1, now).unwrap();
        assert_eq!(s.grant(&alice, 1, now), Ok(key.clone()), "asked again");
        assert!(s.grant(&bob, 1, now).is_err());
        let bobs = s.grant(&bob, 2, now).unwrap();
        assert_ne!(key, bobs);
        let ip = IpAddr::from([192, 0, 2, 1]);
        let b = keepalive(&bobs, 1, 5);
        assert_eq!(s.proof(&b, (1, 5), false, ip, now), Proof::Unknown);
        for c in 10..200 {
            s.grant(&bob, c, now).unwrap();
        }
        assert_eq!(s.grants.len(), GRANTS_PER_USER + 1);
        assert!(s.grants.contains_key(&1), "another user's stays");
        s.prune_grants(now + GRANT_KEPT);
        assert!(s.grants.is_empty());
    }
}

#[cfg(test)]
mod ready_tests {
    use super::{Instant, Session, Sessions, SocketAddr, Who, wire};

    fn session(addr: &str, flags: u8) -> Session {
        Session {
            addr: addr.parse().unwrap(),
            key: wire::Key::new([1; 32]),
            flags,
            who: Who::host("t"),
            playing: None,
            claims: None,
            last: Instant::now(),
            checked: Instant::now(),
        }
    }

    /// The ready list holds the unicast phones' addresses and counts the multicast ones,
    /// as the frames went out before (one list built per frame from the sessions).
    #[test]
    fn ready_list_is_what_the_frames_went_to() {
        let mut s = Sessions::default();
        let r = s.ready();
        assert!(r.unicast.is_empty() && r.multicast == 0);
        s.map
            .insert(1, session("192.0.2.1:5000", wire::WANT_UNICAST));
        s.map
            .insert(2, session("192.0.2.2:5000", wire::WANT_MULTICAST));
        let both = wire::WANT_UNICAST | wire::WANT_MULTICAST;
        s.map.insert(3, session("192.0.2.3:5000", both));
        let r = s.ready();
        let mut uni: Vec<SocketAddr> = r.unicast.iter().map(|(a, _)| *a).collect();
        uni.sort();
        let want: Vec<SocketAddr> = ["192.0.2.1:5000", "192.0.2.3:5000"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        assert_eq!(uni, want);
        assert_eq!(r.unicast.len(), s.unicast());
        assert_eq!(r.multicast, s.multicast());
        assert_eq!(r.multicast, 2);
    }
}

#[cfg(test)]
mod spare_tests {
    use super::{flow_blocks, ready_spares};
    use std::sync::Mutex;

    /// The flow's queue holds 20 ms or more whatever the block and the rate, and 8 blocks
    /// at least.
    #[test]
    fn the_flows_queue_is_sized_by_time() {
        for rate in [44_100, 48_000, 96_000] {
            for block in [16, 32, 64, 128, 256, 1024] {
                let n = flow_blocks(rate, block);
                assert!(
                    n >= 8 && n * block * 50 >= rate as usize,
                    "{rate} {block}: {n}"
                );
            }
        }
        assert_eq!(flow_blocks(48_000, 128), 8);
        assert_eq!(flow_blocks(96_000, 32), 60);
    }

    /// A new list of channels: the pool of spare buffers made ready for it on the flow
    /// thread, full, each with its channels and room for a block, the old list's among
    /// them reshaped (the clock thread made them as it tapped).
    #[test]
    fn spares_are_made_ready_for_a_new_list() {
        let (back, pool) = std::sync::mpsc::sync_channel(12);
        back.try_send(vec![vec![0.0f32; 32]; 2]).unwrap();
        let pool = Mutex::new(pool);
        ready_spares(&pool, &back, 5, 32, 12);
        let got: Vec<Vec<Vec<f32>>> =
            std::iter::from_fn(|| pool.lock().unwrap().try_recv().ok()).collect();
        assert_eq!(got.len(), 12);
        assert!(
            got.iter()
                .all(|a| a.len() == 5 && a.iter().all(|c| c.capacity() >= 32))
        );
    }
}
