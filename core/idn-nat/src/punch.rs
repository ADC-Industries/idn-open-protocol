//! Hole punching: both sides send a few packets towards each other's public address (as
//! STUN saw it) at about the same time, so each NAT has a mapping the other's packets
//! match, then QUIC goes from the same sockets.
//!
//! A side that already runs QUIC on its socket (a server others connect to) shares it:
//! [`SharedUdp`] is the socket quinn runs on (quinn's `AsyncUdpSocket`), with STUN answers
//! to this side's own requests taken out before quinn sees them; requests and punching
//! packets go out of a clone of the same socket, so the address STUN reports is the one
//! QUIC is reached at. A side that connects needs no sharing: it learns its address and
//! punches from a plain socket ([`prepare`], [`open_towards`]), then hands that socket to
//! a new quinn endpoint and connects from it.
//!
//! When to punch, and how the two sides agree on it, is the caller's (the Site Manager's
//! link: idn-link.md §L.4.4).

use crate::stun::{self, StunOptions, TxId};
use idn_common::sync::LockOk as _;
use std::collections::HashMap;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

/// What both sides send to open their NATs: short, and not a valid QUIC packet (the fixed
/// bit clear, too short to draw a stateless reset), so either QUIC endpoint drops it.
pub const PUNCH_PACKET: [u8; 4] = [0, b'I', b'D', b'N'];

/// The most often punching packets go out, whatever [`PunchOptions::every`] says (zero
/// would flood the peer's NAT and spin).
pub const PUNCH_EVERY_LEAST: Duration = Duration::from_millis(20);

/// How punching packets go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PunchOptions {
    /// How long [`SharedUdp::punch`] keeps sending.
    pub window: Duration,
    /// How often a packet goes during the window.
    pub every: Duration,
    /// [`open_towards`]: this many packets, this far apart, before the socket is handed on.
    pub opening: u32,
    pub opening_gap: Duration,
}

impl Default for PunchOptions {
    /// A 3 s window, a packet every 200 ms; three opening packets 50 ms apart.
    fn default() -> PunchOptions {
        PunchOptions {
            window: Duration::from_millis(3000),
            every: Duration::from_millis(200),
            opening: 3,
            opening_gap: Duration::from_millis(50),
        }
    }
}

/// A `host:port` someone typed for a forwarded port: a host and a port (not 0) both
/// given, nothing that makes it a URL or a list.
pub fn valid_public(s: &str) -> bool {
    let s = s.trim();
    let (host, port) = idn_common::net::split_host(s);
    !host.is_empty()
        && !host.contains(['/', ' ', '@', ','])
        && port.is_some_and(|p| p != 0)
        && s.len() <= 255
}

/// The most public addresses a QUIC port is offered at ([`public_list`]).
pub const PUBLIC_MAX: usize = 8;

/// Public `host:port` addresses as given, in order: each trimmed and checked
/// ([`valid_public`]), blank ones left out, a repeat dropped (the first kept), at most
/// [`PUBLIC_MAX`]. The error names the entry refused.
pub fn public_list<S: AsRef<str>>(given: &[S]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for g in given {
        let a = g.as_ref().trim();
        if a.is_empty() {
            continue;
        }
        if !valid_public(a) {
            return Err(format!("{a:?} is not a host:port"));
        }
        if !out.iter().any(|o| o == a) {
            out.push(a.to_owned());
        }
    }
    if out.len() > PUBLIC_MAX {
        return Err(format!(
            "at most {PUBLIC_MAX} addresses ({} given)",
            out.len()
        ));
    }
    Ok(out)
}

/// An address a peer asked this side to punch towards (or a STUN server to ask from the
/// socket), if it may be: one other host (not loopback, link-local, multicast or
/// broadcast; private ranges are fine), a port, of the family the socket bound at `local`
/// sends (IPv4 to a v6 socket goes v4-mapped). Loopback only from a socket bound to
/// loopback, which can reach nothing else (both sides on one host, tests).
pub fn punch_target(asked: &str, local: SocketAddr) -> Option<SocketAddr> {
    let a: SocketAddr = asked.trim().parse().ok()?;
    let ok = if local.ip().to_canonical().is_loopback() {
        stun::usable(&a)
    } else {
        stun::outside(&a)
    };
    if !ok {
        return None;
    }
    match (local.is_ipv6(), a.ip()) {
        (false, IpAddr::V4(_)) | (true, IpAddr::V6(_)) => Some(a),
        (true, IpAddr::V4(v4)) => Some(SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), a.port())),
        (false, IpAddr::V6(v6)) => v6
            .to_ipv4_mapped()
            .map(|v4| SocketAddr::new(IpAddr::V4(v4), a.port())),
    }
}

/// A socket's public address from its STUN answers (each server's, distinct servers):
/// one address when they agree; when two servers saw different ones the router maps each
/// destination to a port of its own (a symmetric NAT) and hole punching can't work.
pub fn own_address(answers: &[SocketAddr]) -> Result<SocketAddr, String> {
    let Some(first) = answers.first() else {
        return Err("hole punching failed: no STUN server answered".into());
    };
    if answers.iter().any(|a| a != first) {
        return Err(format!(
            "hole punching failed: symmetric NAT (STUN servers saw {})",
            answers
                .iter()
                .map(|a| a.to_string())
                .collect::<Vec<_>>()
                .join(" and ")
        ));
    }
    Ok(*first)
}

// ---------------------------------------------------------------------------------------
// A socket shared by QUIC, STUN and punching

/// Someone waiting for a STUN answer: the server asked, and where the answer goes.
type Waiting = HashMap<TxId, (SocketAddr, oneshot::Sender<Vec<u8>>)>;

/// A request answered or given up on is remembered this long, so an answer arriving late
/// (a resent request answered twice, or after the timeout) is dropped rather than handed
/// to quinn; at most `DONE_MAX` of them.
const DONE_FOR: Duration = Duration::from_secs(5);
const DONE_MAX: usize = 256;

/// The STUN requests of this side's own: those waited for, and those lately done.
#[derive(Debug, Default)]
struct Asked {
    waiting: Waiting,
    done: std::collections::VecDeque<(TxId, Instant)>,
}

impl Asked {
    /// `tx` is no longer waited for: its answers from now on are dropped for a while.
    fn finish(&mut self, tx: &TxId, now: Instant) {
        self.waiting.remove(tx);
        self.forget_old(now);
        if self.is_done(tx) {
            return;
        }
        if self.done.len() >= DONE_MAX {
            self.done.pop_front();
        }
        self.done.push_back((*tx, now));
    }

    fn forget_old(&mut self, now: Instant) {
        while self
            .done
            .front()
            .is_some_and(|(_, at)| now.duration_since(*at) >= DONE_FOR)
        {
            self.done.pop_front();
        }
    }

    fn is_done(&self, tx: &TxId) -> bool {
        self.done.iter().any(|(t, _)| t == tx)
    }
}

/// Takes a STUN request off the waiting list however its wait ends, the future dropped
/// half-way included (a caller's timeout): otherwise its entry would stay for good.
struct Waiter<'a> {
    asked: &'a Mutex<Asked>,
    tx: TxId,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.asked.lock_ok().finish(&self.tx, Instant::now());
    }
}

/// The socket quinn runs QUIC on, shared with STUN and hole punching.
#[derive(Debug)]
pub struct SharedUdp {
    inner: Arc<dyn quinn::AsyncUdpSocket>,
    /// A clone of the same socket: STUN requests and punching packets go out of it (from
    /// the very address and port QUIC answers on). Never read from.
    raw: std::net::UdpSocket,
    asked: Mutex<Asked>,
}

impl SharedUdp {
    /// Wraps a bound socket (quinn's tokio runtime makes it non-blocking).
    pub fn new(sock: std::net::UdpSocket) -> io::Result<SharedUdp> {
        use quinn::Runtime as _;
        let raw = sock.try_clone()?;
        let inner = quinn::TokioRuntime.wrap_udp_socket(sock)?;
        Ok(SharedUdp {
            inner,
            raw,
            asked: Mutex::new(Asked::default()),
        })
    }

    pub fn local(&self) -> io::Result<SocketAddr> {
        self.raw.local_addr()
    }

    /// Sends one datagram from the QUIC socket (non-blocking: a full buffer drops it, as
    /// the network might).
    fn send_raw(&self, b: &[u8], to: SocketAddr) {
        let _ = self.raw.send_to(b, to);
    }

    /// Asks a STUN server what the socket's address looks like from outside; waits at most
    /// `timeout`.
    pub async fn stun(&self, server: SocketAddr, timeout: Duration) -> io::Result<SocketAddr> {
        let Some(server) = punch_target(&server.to_string(), self.local()?) else {
            return Err(io::Error::other(format!(
                "STUN {server}: not reachable from this socket"
            )));
        };
        let tx = stun::new_txid();
        let req = stun::request(&tx);
        let (got, mut answer) = oneshot::channel();
        self.asked.lock_ok().waiting.insert(tx, (server, got));
        let _waiter = Waiter {
            asked: &self.asked,
            tx,
        };
        let start = tokio::time::Instant::now();
        let deadline = start + timeout;
        // Collected, not a lazy iterator: one held across the awaits below made the
        // future not `Send` for every lifetime (a closure over `&u64`).
        let mut resend: std::collections::VecDeque<tokio::time::Instant> = stun::RESEND_MS
            .iter()
            .map(|ms| start + Duration::from_millis(*ms))
            .collect();
        let r = loop {
            if resend
                .front()
                .is_some_and(|at| *at <= tokio::time::Instant::now())
            {
                resend.pop_front();
                self.send_raw(&req, server);
                continue;
            }
            let until = resend.front().copied().unwrap_or(deadline).min(deadline);
            tokio::select! {
                a = &mut answer => break a.map_err(|_| io::Error::other("STUN: dropped")),
                _ = tokio::time::sleep_until(until) => {
                    if tokio::time::Instant::now() >= deadline {
                        break Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("STUN {server}: no answer"),
                        ));
                    }
                }
            }
        };
        stun::parse_response(&r?, &tx).map_err(|e| io::Error::other(format!("STUN {server}: {e}")))
    }

    /// Sends punching packets to `to` from the socket, every `o.every` (no more often than
    /// [`PUNCH_EVERY_LEAST`]) for `o.window`.
    pub fn punch(self: &Arc<Self>, to: SocketAddr, o: &PunchOptions) {
        let me = self.clone();
        let (window, every) = (o.window, o.every.max(PUNCH_EVERY_LEAST));
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + window;
            while tokio::time::Instant::now() < until {
                me.send_raw(&PUNCH_PACKET, to);
                tokio::time::sleep(every).await;
            }
        });
    }

    /// Takes the STUN answers someone waits for out of the `n` datagrams received (each
    /// whole entry: segments coalesced in one come from one sender), and drops late
    /// answers to requests lately done; moves the rest together. Returns how many are left
    /// for quinn.
    fn take_stun(
        &self,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [quinn::udp::RecvMeta],
        n: usize,
    ) -> usize {
        let mut asked = self.asked.lock_ok();
        if asked.waiting.is_empty() && asked.done.is_empty() {
            return n;
        }
        let now = Instant::now();
        asked.forget_old(now);
        let mut kept = 0;
        for i in 0..n {
            let m = meta[i];
            let len = m.len.min(bufs[i].len());
            let seg = if m.stride > 0 && m.stride < len {
                m.stride
            } else {
                len
            };
            let first = &bufs[i][..seg];
            if let Some(tx) = stun::txid_of(first) {
                let waited = asked
                    .waiting
                    .get(&tx)
                    .is_some_and(|(from, _)| same_host(*from, m.addr));
                if waited {
                    if let Some((_, to)) = asked.waiting.remove(&tx) {
                        let _ = to.send(first.to_vec());
                    }
                    asked.finish(&tx, now);
                    continue;
                }
                if asked.is_done(&tx) {
                    continue;
                }
            }
            if kept != i {
                let (a, b) = bufs.split_at_mut(i);
                let room = a[kept].len().min(len);
                a[kept][..room].copy_from_slice(&b[0][..room]);
                meta[kept] = m;
                meta[kept].len = room;
            }
            kept += 1;
        }
        kept
    }
}

/// The same address and port, an IPv4 address and its v4-mapped IPv6 form alike.
fn same_host(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && a.ip().to_canonical() == b.ip().to_canonical()
}

impl quinn::AsyncUdpSocket for SharedUdp {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn quinn::UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &quinn::udp::Transmit) -> io::Result<()> {
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [quinn::udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let n = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            let kept = self.take_stun(bufs, meta, n);
            // Only STUN answers came: read on (the inner socket registers the waker when
            // nothing more is there).
            if kept > 0 || n == 0 {
                return Poll::Ready(Ok(kept));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

// ---------------------------------------------------------------------------------------
// The connecting side

/// A socket for QUIC to connect from, with its public address as STUN servers saw it.
pub struct Prepared {
    pub sock: tokio::net::UdpSocket,
    pub public: SocketAddr,
}

/// Binds a socket of `towards`' family and learns its public address from up to
/// `o.most` of `o.servers` (two that answer differently: a symmetric NAT, said as the
/// error).
pub async fn prepare(o: &StunOptions, towards: SocketAddr) -> Result<Prepared, String> {
    let bind: SocketAddr = if towards.is_ipv6() {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    };
    let sock = tokio::net::UdpSocket::bind(bind)
        .await
        .map_err(|e| format!("hole punching failed: a UDP socket: {e}"))?;
    let at = stun::resolve(&o.servers, towards.is_ipv6(), o.most).await;
    if at.is_empty() {
        return Err("hole punching failed: no STUN server could be found".into());
    }
    let mut answers = Vec::new();
    let mut last = None;
    for s in at {
        match stun::query(&sock, s, o.timeout).await {
            Ok(a) => answers.push(a),
            Err(e) => last = Some(e),
        }
    }
    if answers.is_empty() {
        return Err(format!(
            "hole punching failed: {}",
            last.map_or("no STUN answer".into(), |e| e.to_string())
        ));
    }
    let public = own_address(&answers)?;
    Ok(Prepared { sock, public })
}

/// Sends a few punching packets to `to` (`o.opening`, `o.opening_gap` apart), then gives
/// the socket back for quinn.
pub async fn open_towards(
    p: Prepared,
    to: SocketAddr,
    o: &PunchOptions,
) -> io::Result<std::net::UdpSocket> {
    for _ in 0..o.opening {
        let _ = p.sock.send_to(&PUNCH_PACKET, to).await;
        tokio::time::sleep(o.opening_gap).await;
    }
    p.sock.into_std()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_addresses_need_a_host_and_a_port() {
        assert!(valid_public("plant.example.com:29206"));
        assert!(valid_public("203.0.113.5:29206"));
        assert!(valid_public("[2001:db8::5]:29206"));
        for bad in [
            "plant.example.com",
            "203.0.113.5:0",
            ":29206",
            "a b:1",
            "x/y:1",
            "a,b:1",
            "",
        ] {
            assert!(!valid_public(bad), "{bad}");
        }
    }

    #[test]
    fn public_lists_keep_order_drop_repeats_and_name_a_bad_entry() {
        assert_eq!(
            public_list(&[" 10.8.0.1:29206", "", "203.0.113.5:29206", "10.8.0.1:29206"]),
            Ok(vec![
                "10.8.0.1:29206".to_owned(),
                "203.0.113.5:29206".to_owned()
            ])
        );
        assert_eq!(public_list::<&str>(&[]), Ok(Vec::new()));
        let e = public_list(&["10.8.0.1:29206", "plant.example.com"]).unwrap_err();
        assert!(e.contains("\"plant.example.com\""), "{e}");
        let eight: Vec<String> = (1..=8).map(|i| format!("10.0.0.{i}:29206")).collect();
        assert_eq!(public_list(&eight).map(|l| l.len()), Ok(8));
        let mut nine = eight.clone();
        nine.push("10.0.0.9:29206".into());
        assert!(public_list(&nine).unwrap_err().contains("at most 8"));
        // A repeat doesn't count towards the limit.
        let mut again = eight;
        again.push("10.0.0.1:29206".into());
        assert_eq!(public_list(&again).map(|l| l.len()), Ok(8));
    }

    #[test]
    fn punch_targets_fit_the_socket() {
        let v4: SocketAddr = "0.0.0.0:29206".parse().unwrap();
        let v6: SocketAddr = "[::]:29206".parse().unwrap();
        assert_eq!(
            punch_target("198.51.100.7:4000", v4),
            Some("198.51.100.7:4000".parse().unwrap())
        );
        assert_eq!(
            punch_target("198.51.100.7:4000", v6),
            Some("[::ffff:198.51.100.7]:4000".parse().unwrap())
        );
        assert_eq!(punch_target("[2001:db8::1]:4000", v4), None);
        for bad in [
            "0.0.0.0:4000",
            "198.51.100.7:0",
            "224.0.0.1:4000",
            "nonsense",
            "",
        ] {
            assert_eq!(punch_target(bad, v4), None, "{bad}");
        }
        // Not loopback or link-local; private ranges are fine.
        for bad in ["127.0.0.1:4000", "169.254.1.2:4000", "255.255.255.255:4000"] {
            assert_eq!(punch_target(bad, v4), None, "{bad}");
            assert_eq!(punch_target(bad, v6), None, "{bad}");
        }
        for bad in [
            "[::1]:4000",
            "[fe80::1]:4000",
            "[::ffff:127.0.0.1]:4000",
            "[ff02::1]:4000",
        ] {
            assert_eq!(punch_target(bad, v6), None, "{bad}");
        }
        assert_eq!(
            punch_target("10.0.0.5:4000", v4),
            Some("10.0.0.5:4000".parse().unwrap())
        );
        // A socket bound to loopback reaches only loopback.
        let lo: SocketAddr = "127.0.0.1:29206".parse().unwrap();
        assert_eq!(
            punch_target("127.0.0.1:4000", lo),
            Some("127.0.0.1:4000".parse().unwrap())
        );
    }

    #[test]
    fn a_symmetric_nat_is_named() {
        let a: SocketAddr = "203.0.113.9:40000".parse().unwrap();
        let b: SocketAddr = "203.0.113.9:40001".parse().unwrap();
        assert_eq!(own_address(&[a, a]), Ok(a));
        assert_eq!(own_address(&[a]), Ok(a));
        let e = own_address(&[a, b]).unwrap_err();
        assert!(e.contains("symmetric NAT"), "{e}");
        assert!(own_address(&[]).unwrap_err().contains("no STUN"));
    }

    /// STUN through the shared QUIC socket: the answer is taken out before quinn, and a
    /// QUIC connection on the same socket still works.
    #[tokio::test]
    async fn stun_shares_the_quic_socket() {
        // A stand-in STUN server.
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buf = [0u8; 64];
            loop {
                let Ok((n, from)) = server.recv_from(&mut buf).await else {
                    return;
                };
                if let Some(tx) = stun::txid_of(&buf[..n]) {
                    let _ = server.send_to(&stun::success(&tx, from), from).await;
                }
            }
        });
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let me = sock.local_addr().unwrap();
        let shared = Arc::new(SharedUdp::new(sock).unwrap());
        let _ep = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            shared.clone(),
            Arc::new(quinn::TokioRuntime),
        )
        .unwrap();
        let got = shared.stun(at, Duration::from_secs(3)).await.unwrap();
        assert_eq!(got, me, "the QUIC socket's own address");
        assert!(shared.asked.lock_ok().waiting.is_empty());
        // A wait given up on (the future dropped) leaves nothing waiting.
        let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let gone = tokio::time::timeout(
            Duration::from_millis(100),
            shared.stun(silent.local_addr().unwrap(), Duration::from_secs(3)),
        )
        .await;
        assert!(gone.is_err());
        assert!(shared.asked.lock_ok().waiting.is_empty());
        assert_eq!(shared.asked.lock_ok().done.len(), 2);
    }

    /// Answers to requests done (answered, or given up on) are dropped for a while rather
    /// than handed to quinn; others pass.
    #[tokio::test]
    async fn late_stun_answers_are_dropped() {
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let shared = SharedUdp::new(sock).unwrap();
        let from: SocketAddr = "127.0.0.1:3478".parse().unwrap();
        let late = stun::new_txid();
        let now = Instant::now();
        shared.asked.lock_ok().finish(&late, now);
        let answers = [
            stun::success(&late, from),
            stun::success(&stun::new_txid(), from),
        ];
        let mut store = [[0u8; 64]; 2];
        let mut meta = [quinn::udp::RecvMeta::default(); 2];
        for (i, a) in answers.iter().enumerate() {
            store[i][..a.len()].copy_from_slice(a);
            meta[i].len = a.len();
            meta[i].stride = a.len();
            meta[i].addr = from;
        }
        let [b0, b1] = &mut store;
        let mut bufs = [IoSliceMut::new(b0), IoSliceMut::new(b1)];
        let kept = shared.take_stun(&mut bufs, &mut meta, 2);
        assert_eq!(kept, 1, "the late answer dropped, the stranger's kept");
        assert_eq!(&bufs[0][..answers[1].len()], &answers[1][..]);
        // Forgotten after a while.
        shared.asked.lock_ok().forget_old(now + DONE_FOR);
        assert!(shared.asked.lock_ok().done.is_empty());
    }
}
