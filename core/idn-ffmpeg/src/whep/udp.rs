//! The viewers' one media socket: a session is found by its STUN requests, then by its
//! viewer's address.

use super::*;
use idn_common::backoff::retry_at_once;
use std::net::UdpSocket;

/// The longest the shared socket's reader waits for a datagram before it looks whether
/// the server has stopped.
const READER_LOOK: Duration = Duration::from_millis(250);
/// The viewer's addresses one session is found by on the shared socket, at most (a
/// browser's candidates: a few). A new one past it, from a request signed for the
/// session, takes the place of the one longest without a signed request.
const MAX_PEER_ADDRS: usize = 8;
/// The signed STUN requests one session remembers (their transaction ids), at most: a
/// browser's checks, one every 2.5 to 5 s, for about three to six hours.
const MAX_SEEN_REQUESTS: usize = 4096;

/// The viewers' and listeners' one UDP socket on a local address, the media port they all
/// share (each session had a port of its own, and 500 listeners took all 200 of the
/// machine's). What it receives goes to the session it is for
/// ([`Routes`]); each session sends from it.
pub(super) struct SharedUdp {
    pub(super) socket: UdpSocket,
    pub(super) routes: Mutex<Routes>,
    /// Its reader ended on an error: the next session makes a new socket.
    failed: AtomicBool,
}

/// Where the shared socket's datagrams go: a STUN request (a session's first datagram,
/// and its consent checks after) signed with a session's ICE password to the session whose
/// ICE ufrag its username starts with, noting the address it came from; anything else to
/// the session of its address.
#[derive(Default)]
pub(super) struct Routes {
    /// By the session's ICE ufrag (its answer's).
    sessions: HashMap<String, Route>,
    /// The viewers' addresses: the ufrag of each one's session.
    by_peer: HashMap<SocketAddr, String>,
}

/// A session on the shared socket: its queue, the key its viewer's STUN requests are
/// signed with, the viewer's addresses seen, and its signed requests seen (the first 8
/// bytes of their transaction ids, the newest [`MAX_SEEN_REQUESTS`]).
struct Route {
    tx: SyncSender<Wake>,
    key: ring::hmac::Key,
    peers: Vec<SocketAddr>,
    seen: std::collections::VecDeque<u64>,
}

impl Routes {
    /// A session with ICE ufrag `ufrag` and ICE password `pwd` (its answer's); `false` if
    /// one has the ufrag already.
    pub(super) fn add(&mut self, ufrag: &str, pwd: &str, tx: SyncSender<Wake>) -> bool {
        if self.sessions.contains_key(ufrag) {
            return false;
        }
        let r = Route {
            tx,
            key: ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, pwd.as_bytes()),
            peers: Vec::new(),
            seen: Default::default(),
        };
        self.sessions.insert(ufrag.to_owned(), r);
        true
    }

    /// The session `ufrag` ended: nothing goes to it any more.
    pub(super) fn remove(&mut self, ufrag: &str) {
        let Some(r) = self.sessions.remove(ufrag) else {
            return;
        };
        for p in r.peers {
            if self.by_peer.get(&p).is_some_and(|u| u == ufrag) {
                self.by_peer.remove(&p);
            }
        }
    }

    /// The queue of the session that `data`, from `source`, is for (`None`: none's).
    fn session_for(&mut self, source: SocketAddr, data: &[u8]) -> Option<SyncSender<Wake>> {
        let Some(ufrag) = stun_request_ufrag(data) else {
            let u = self.by_peer.get(&source)?;
            return self.sessions.get(u).map(|r| r.tx.clone());
        };
        let r = self.sessions.get_mut(ufrag)?;
        // The ufrag travels in clear: only a request signed with the session's password
        // adds or moves an address (anyone on the network filled a
        // session's addresses or took a viewer's). One that isn't goes nowhere (str0m
        // would refuse it too).
        if !stun_signed(data, &r.key) {
            return None;
        }
        // A request seen before, from an address not the session's: one captured and sent
        // again from elsewhere (it filled a session's addresses or took
        // another session's). Each check has a new transaction id and a retransmission
        // comes from where the first did, so a viewer's own new address is never refused.
        // (`stun_request_ufrag` saw the 20-byte header: the id is bytes 8 to 20.)
        let id = u64::from_be_bytes(data[8..16].try_into().unwrap_or_default());
        let known = r.peers.contains(&source);
        if r.seen.contains(&id) {
            if !known {
                return None;
            }
        } else {
            if r.seen.len() >= MAX_SEEN_REQUESTS {
                r.seen.pop_front();
            }
            r.seen.push_back(id);
        }
        let tx = r.tx.clone();
        if known {
            // Signed again from it: the newest, the last to be forgotten.
            if let Some(i) = r.peers.iter().position(|p| *p == source) {
                let p = r.peers.remove(i);
                r.peers.push(p);
            }
        } else {
            // A full list forgets its oldest address (the one longest without a signed
            // request), not the new one: a viewer whose address kept changing (a phone
            // between networks) was no longer routed at its ninth.
            if r.peers.len() >= MAX_PEER_ADDRS {
                let oldest = r.peers.remove(0);
                if self.by_peer.get(&oldest).is_some_and(|u| u == ufrag) {
                    self.by_peer.remove(&oldest);
                }
            }
            r.peers.push(source);
            // The address was another session's (a port used again): that one's no more.
            if let Some(old) = self.by_peer.insert(source, ufrag.to_owned())
                && old != ufrag
                && let Some(o) = self.sessions.get_mut(&old)
            {
                o.peers.retain(|p| *p != source);
            }
        }
        Some(tx)
    }
}

/// The ICE ufrag a STUN binding request is for: its USERNAME's first part (the receiver's
/// ufrag, a colon, the sender's; RFC 8445 §7.2.2). `None` for any other datagram.
fn stun_request_ufrag(d: &[u8]) -> Option<&str> {
    // The header: its type (a binding request: 1), length, magic cookie, transaction id.
    if d.len() < 20 || d[0..2] != [0, 1] || d[4..8] != [0x21, 0x12, 0xa4, 0x42] {
        return None;
    }
    let len = u16::from_be_bytes([d[2], d[3]]) as usize;
    let mut a = d.get(20..20 + len)?;
    // Attributes: type, length, the value padded to 4 bytes.
    while a.len() >= 4 {
        let t = u16::from_be_bytes([a[0], a[1]]);
        let n = u16::from_be_bytes([a[2], a[3]]) as usize;
        let v = a.get(4..4 + n)?;
        if t == STUN_USERNAME {
            let user = std::str::from_utf8(v).ok()?;
            return user.split_once(':').map(|(ours, _)| ours);
        }
        a = a.get((4 + n).next_multiple_of(4)..)?;
    }
    None
}

/// STUN's USERNAME attribute.
const STUN_USERNAME: u16 = 0x0006;
/// STUN's MESSAGE-INTEGRITY attribute (an HMAC-SHA1, 20 bytes).
const STUN_MESSAGE_INTEGRITY: u16 = 0x0008;

/// Whether STUN request `d` carries a MESSAGE-INTEGRITY made with `key` (the session's ICE
/// password: short-term credentials, RFC 8489 §9.1), with its USERNAME before it (signed).
/// The HMAC covers the message up to that attribute, the header's length set as if the
/// attribute ended the message (a FINGERPRINT may follow it; RFC 8489 §14.5); compared
/// in constant time.
fn stun_signed(d: &[u8], key: &ring::hmac::Key) -> bool {
    if d.len() < 20 {
        return false;
    }
    let len = u16::from_be_bytes([d[2], d[3]]) as usize;
    let Some(mut a) = d.get(20..20 + len) else {
        return false;
    };
    // Where attribute `a` starts in `d`; a USERNAME seen.
    let (mut at, mut user) = (20, false);
    while a.len() >= 4 {
        let t = u16::from_be_bytes([a[0], a[1]]);
        let n = u16::from_be_bytes([a[2], a[3]]) as usize;
        let Some(v) = a.get(4..4 + n) else {
            return false;
        };
        if t == STUN_USERNAME {
            user = true;
        } else if t == STUN_MESSAGE_INTEGRITY {
            if !user || n != 20 {
                return false;
            }
            let mut signed = d[..at].to_vec();
            signed[2..4].copy_from_slice(&((at - 20 + 24) as u16).to_be_bytes());
            return ring::hmac::verify(key, &signed, v).is_ok();
        }
        let step = (4 + n).next_multiple_of(4);
        let Some(rest) = a.get(step..) else {
            return false;
        };
        (a, at) = (rest, at + step);
    }
    false
}

/// An SDP's ICE ufrag (its first `a=ice-ufrag:`).
pub(super) fn sdp_ufrag(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|l| l.trim_end().strip_prefix("a=ice-ufrag:"))
        .filter(|u| !u.is_empty())
}

/// An SDP's ICE password (its first `a=ice-pwd:`).
pub(super) fn sdp_pwd(sdp: &str) -> Option<&str> {
    sdp.lines()
        .find_map(|l| l.trim_end().strip_prefix("a=ice-pwd:"))
        .filter(|p| !p.is_empty())
}

/// The shared socket on `ip` (made, with its reader, for the first session there): on the
/// same port as the one on another of the machine's addresses where that is free, else
/// the next free media port (idn-ports.md P.4).
pub(super) fn shared_udp(
    all: &Mutex<HashMap<IpAddr, Arc<SharedUdp>>>,
    stop: &Arc<AtomicBool>,
    ip: IpAddr,
) -> io::Result<Arc<SharedUdp>> {
    let mut all = all.lock_ok();
    if let Some(u) = all.get(&ip).filter(|u| !u.failed.load(Ordering::Relaxed)) {
        return Ok(u.clone());
    }
    let port = all
        .values()
        .find_map(|u| u.socket.local_addr().ok())
        .map(|a| a.port());
    let socket = match port.and_then(|p| UdpSocket::bind((ip, p)).ok()) {
        Some(s) => s,
        None => idn_common::ports::media_udp(ip)?,
    };
    socket.set_read_timeout(Some(READER_LOOK))?;
    let udp = Arc::new(SharedUdp {
        socket,
        routes: Mutex::default(),
        failed: AtomicBool::new(false),
    });
    let (u, stop) = (udp.clone(), stop.clone());
    std::thread::Builder::new()
        .name("idn-whep-read".into())
        .spawn(move || read_shared(&u, &stop))?;
    all.insert(ip, udp.clone());
    Ok(udp)
}

/// A shared socket's reader: each datagram into its session's queue, dropped when that
/// queue is full (waiting, one slow session held up every other's), until the server
/// stops (looked at every [`READER_LOOK`]). A socket error ends every session on it.
fn read_shared(udp: &SharedUdp, stop: &AtomicBool) {
    let mut buf = vec![0u8; 2000];
    while !stop.load(Ordering::Relaxed) {
        match udp.socket.recv_from(&mut buf) {
            Ok((n, source)) => {
                let tx = udp.routes.lock_ok().session_for(source, &buf[..n]);
                if let Some(tx) = tx {
                    let data = buf[..n].to_vec();
                    let _ = tx.try_send(Wake::Datagram { source, data });
                }
            }
            // A timeout (to look at `stop`), one viewer's port gone (Windows tells of an
            // earlier send's ICMP at the next read), or one datagram larger than the buffer
            // (an error on Windows: anyone's ended every session): nothing for the others.
            Err(x) if retry_at_once(&x) || x.kind() == io::ErrorKind::ConnectionRefused => {}
            Err(x) => {
                log(&format!("the WebRTC socket failed: {x}"));
                udp.failed.store(true, Ordering::Relaxed);
                for r in udp.routes.lock_ok().sessions.values() {
                    let _ =
                        r.tx.try_send(Wake::Failed(io::Error::new(x.kind(), x.to_string())));
                }
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests;
