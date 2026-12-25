//! Direct links between two machines of the site (idn-link.md §L.4.6): a source on another
//! machine reached over a hole punched between the two, not through the site's door.
//! Shared by the IDN Node and machines without one (the Android display).
//!
//! The media itself is unchanged: `link/1` (QUIC, the site's certificates, end to end)
//! from the receiver to the sender. The machine's link program (a Node, a device's own)
//! only carries its UDP datagrams:
//!
//! - **Here** (the machine that wants the source): [`Direct::open`] gives a UDP port on this
//!   machine for one far `IP:port`. Each receiver that sends to it gets a path of its own:
//!   a socket whose public address STUN learned, the far machine's asked for through the
//!   Site Manager ([`DIRECT_ASK`]), a few punching packets, then its datagrams both ways.
//! - **There** (the machine with the source): the Site Manager's [`DIRECT_OFFER`](crate::punch::DIRECT_OFFER) makes a
//!   socket the same way, answers with its public address, punches back, and passes the
//!   datagrams to the source's port on loopback.
//!
//! A path that hears nothing from the far side within [`FIRST_ANSWER`] failed (a symmetric
//! NAT, a firewall): [`Direct::open`]'s port reports it ([`Direct::state`]), and the program falls back to
//! the site link's compressed copy. Paths that hear nothing for [`IDLE`] end.

use crate::machine::client::LinkClient;
use crate::punch::{DIRECT_ASK, DIRECT_STUN};
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk;
use idn_nat::punch::PUNCH_PACKET;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

/// A path that heard nothing from the far side in this long failed.
pub const FIRST_ANSWER: Duration = Duration::from_secs(5);
/// A path that hears nothing from the far side for this long ends (whatever this side
/// still sends into it).
pub const IDLE: Duration = Duration::from_secs(30);
/// The most paths at once, each way.
pub const MAX_PATHS: usize = 64;
/// A port with no datagram for this long is closed (its source gone or no longer wanted).
pub const PORT_IDLE: Duration = Duration::from_secs(300);
/// Datagrams from a receiver kept while its path is being made (QUIC sends them again).
const QUEUE: usize = 64;
/// The Site Manager's answer to an ask is waited for this long.
const ASK_WAIT: Duration = Duration::from_secs(10);
/// The largest datagram carried.
const MAX_DATAGRAM: usize = 65_535;
/// Punching packets sent before the first datagram, this far apart.
const OPENING: u32 = 5;
const OPENING_GAP: Duration = Duration::from_millis(20);

/// How the direct paths reach the Site Manager: this machine's link (in tests, another
/// [`Direct`] straight).
pub trait Asker: Send + Sync {
    /// The [`DIRECT_ASK`] with `body`, answered `(status, payload)`.
    fn ask(&self, body: Vec<u8>) -> AskFuture;
    /// The STUN servers to learn a public address from (none: this machine's own): the
    /// Site Manager's, asked for ([`DIRECT_STUN`]) whichever transport the link has.
    fn stun(&self) -> StunFuture;
}

/// An [`Asker::ask`] on its way.
pub type AskFuture = Pin<Box<dyn Future<Output = io::Result<(u8, Vec<u8>)>> + Send>>;
/// An [`Asker::stun`] on its way.
pub type StunFuture = Pin<Box<dyn Future<Output = Vec<String>> + Send>>;

/// The machine link's client as the [`Asker`]: `client` gives it at each ask (an error
/// while there is none). A Node passes its link's handle's; a device its own client.
pub fn asker(
    client: impl Fn() -> io::Result<LinkClient> + Send + Sync + 'static,
) -> Box<dyn Asker> {
    Box::new(ClientAsker(Box::new(client)))
}

type ClientFn = dyn Fn() -> io::Result<LinkClient> + Send + Sync;

struct ClientAsker(Box<ClientFn>);

impl Asker for ClientAsker {
    fn ask(&self, body: Vec<u8>) -> AskFuture {
        let client = (self.0)();
        Box::pin(async move { client?.link_ask(DIRECT_ASK, body, ASK_WAIT).await })
    }

    fn stun(&self) -> StunFuture {
        let client = (self.0)();
        Box::pin(async move {
            let Ok(c) = client else {
                return Vec::new();
            };
            match c.link_ask(DIRECT_STUN, Vec::new(), ASK_WAIT).await {
                Ok((crate::wire::ST_OK, b)) => stun_list(&b),
                // (A Site Manager that doesn't answer it: its offer's, on the WebSocket.)
                _ => c.stun_servers(),
            }
        })
    }
}

/// `{"stun": [...]}`'s servers.
fn stun_list(b: &[u8]) -> Vec<String> {
    serde_json::from_slice::<serde_json::Value>(b)
        .ok()
        .and_then(|v| {
            v["stun"].as_array().map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// This machine's direct paths.
pub struct Direct {
    /// How it asks the Site Manager; `None`: a machine without a link (on the site's LAN),
    /// which only takes offers (a source here).
    asker: Option<Box<dyn Asker>>,
    /// The ports [`Direct::open`] gave, by the far `IP:port`.
    ports: Mutex<HashMap<SocketAddr, Arc<Port>>>,
    /// Paths running now, both ways.
    running: std::sync::atomic::AtomicUsize,
    /// Set once by [`Direct::stop`]: the paths running end.
    ended: tokio::sync::watch::Sender<bool>,
}

/// A port given for one far source.
pub struct Port {
    /// Where the receiver on this machine sends (loopback).
    pub addr: SocketAddr,
    /// The last path's failure, cleared when one works.
    error: Mutex<Option<String>>,
    /// A path worked (the far side answered).
    worked: std::sync::atomic::AtomicBool,
    task: tokio::task::AbortHandle,
}

impl Direct {
    /// Direct paths that ask through `asker` ([`asker`] for a machine link).
    pub fn with(asker: Option<Box<dyn Asker>>) -> Arc<Direct> {
        Arc::new(Direct {
            asker,
            ports: Mutex::default(),
            running: Default::default(),
            ended: tokio::sync::watch::Sender::new(false),
        })
    }

    /// Ends them all: the ports [`Direct::open`] gave closed, the paths both ways ended (the
    /// program that keeps them stopped). A path asked for after it ends at once.
    pub fn stop(&self) {
        self.ended.send_replace(true);
        // (Let go of outside the lock.)
        let ports = std::mem::take(&mut *self.ports.lock_ok());
        drop(ports);
    }

    /// `path` until it ends or [`Direct::stop`] ends it.
    async fn until_stopped(&self, path: impl Future<Output = io::Result<()>>) -> io::Result<()> {
        let mut ended = self.ended.subscribe();
        let stopped = async {
            let _ = ended.wait_for(|e| *e).await;
        };
        tokio::select! {
            r = path => r,
            () = stopped => Ok(()),
        }
    }

    /// How the port for `to` is doing.
    pub fn state(&self, to: SocketAddr) -> Option<(bool, Option<String>)> {
        let p = self.ports.lock_ok().get(&to).cloned()?;
        Some((
            p.worked.load(std::sync::atomic::Ordering::Relaxed),
            p.error.lock_ok().clone(),
        ))
    }

    /// A port on this machine for the source at `to`.
    pub fn open(self: &Arc<Self>, to: SocketAddr) -> io::Result<SocketAddr> {
        if self.asker.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                Code::NoLink.why("this machine has no site link"),
            ));
        }
        // Looked up and added under one lock: two asking at once get one port.
        let mut ports = self.ports.lock_ok();
        if let Some(p) = ports.get(&to) {
            return Ok(p.addr);
        }
        if ports.len() >= MAX_PATHS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("at most {MAX_PATHS} direct sources at once"),
            ));
        }
        // On loopback, in the source's family: the site link's remote end on this machine
        // is the one receiver (it feeds the source here to every other); nothing on the
        // LAN starts paths.
        let sock = std::net::UdpSocket::bind(if to.is_ipv6() {
            SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0))
        } else {
            SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0))
        })?;
        sock.set_nonblocking(true)?;
        let addr = sock.local_addr()?;
        let rt = crate::machine::client::runtime();
        let sock = {
            let _g = rt.enter();
            Arc::new(UdpSocket::from_std(sock)?)
        };
        let me = self.clone();
        let task = rt
            .spawn(async move { me.serve_port(sock, to).await })
            .abort_handle();
        let p = Arc::new(Port {
            addr,
            error: Mutex::default(),
            worked: Default::default(),
            task,
        });
        ports.insert(to, p);
        Ok(addr)
    }

    /// The port's datagrams, each receiver's to a path of its own.
    async fn serve_port(self: Arc<Self>, sock: Arc<UdpSocket>, to: SocketAddr) {
        let mut flows: HashMap<SocketAddr, (mpsc::Sender<Vec<u8>>, Instant)> = HashMap::new();
        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            let got = tokio::time::timeout(PORT_IDLE, sock.recv_from(&mut buf)).await;
            flows.retain(|_, (tx, _)| !tx.is_closed());
            let (n, from) = match got {
                Ok(Ok(x)) => x,
                Ok(Err(_)) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                // Nothing for a while and no path running: the port closes (the next
                // `open` for this source makes a new one).
                Err(_) if flows.is_empty() => {
                    self.ports.lock_ok().remove(&to);
                    return;
                }
                Err(_) => continue,
            };
            if let Some((tx, seen)) = flows.get_mut(&from) {
                *seen = Instant::now();
                let _ = tx.try_send(buf[..n].to_vec());
                continue;
            }
            if self.running.load(std::sync::atomic::Ordering::Relaxed) >= MAX_PATHS {
                continue;
            }
            let (tx, rx) = mpsc::channel(QUEUE);
            let _ = tx.try_send(buf[..n].to_vec());
            flows.insert(from, (tx, Instant::now()));
            let (me, sock) = (self.clone(), sock.clone());
            // Counted before it starts: a burst can't pass the limit.
            self.running
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tokio::spawn(async move {
                let r = me.until_stopped(me.path_here(&sock, from, to, rx)).await;
                me.running
                    .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
                if let Some(p) = me.ports.lock_ok().get(&to) {
                    match r {
                        Ok(()) => {}
                        Err(e) => {
                            idn_open_protocol::log::log(&format!("direct link to {to}: {e}"));
                            *p.error.lock_ok() = Some(e.to_string());
                        }
                    }
                }
            });
        }
    }

    /// One receiver's path to `to`: asked for, punched, then carried until idle.
    async fn path_here(
        &self,
        port: &UdpSocket,
        receiver: SocketAddr,
        to: SocketAddr,
        mut rx: mpsc::Receiver<Vec<u8>>,
    ) -> io::Result<()> {
        let asker = self
            .asker
            .as_ref()
            .ok_or_else(|| Code::NoLink.io("no site link"))?;
        let (sock, public) = bind_public(&asker.stun().await, to.ip()).await?;
        let body = serde_json::json!({ "to": to.to_string(), "addr": public.to_string() });
        let (st, answer) = asker
            .ask(serde_json::to_vec(&body).unwrap_or_default())
            .await?;
        if st != crate::wire::ST_OK {
            // (The other machine's own answer comes through the Site Manager as it is.)
            let no = Refusal::read(&answer, Code::MachineRefused);
            return Err(no.code.io_as(
                io::ErrorKind::Other,
                format_args!("the Site Manager said: {no}"),
            ));
        }
        let far = far_addr(&answer)?;
        punch(&sock, far).await;
        let worked = |ok: bool| {
            if let Some(p) = self.ports.lock_ok().get(&to) {
                p.worked.store(ok, std::sync::atomic::Ordering::Relaxed);
                if ok {
                    *p.error.lock_ok() = None;
                }
            }
        };
        let mut buf = vec![0u8; MAX_DATAGRAM];
        let mut heard = None;
        let start = Instant::now();
        loop {
            let wait = wait_left(start, heard, IDLE);
            tokio::select! {
                d = rx.recv() => match d {
                    Some(d) => { let _ = sock.send_to(&d, far).await; }
                    None => return Ok(()),
                },
                r = sock.recv_from(&mut buf) => {
                    let (n, from) = match r {
                        Ok(x) => x,
                        Err(e) if one_datagrams(&e) => continue,
                        Err(e) => return Err(e),
                    };
                    if from != far || buf[..n] == PUNCH_PACKET {
                        continue;
                    }
                    if heard.replace(Instant::now()).is_none() {
                        worked(true);
                    }
                    let _ = port.send_to(&buf[..n], receiver).await;
                }
                _ = tokio::time::sleep(wait) => {
                    return if heard.is_some() {
                        Ok(())
                    } else {
                        worked(false);
                        Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("nothing back through the punched path from {far} (a symmetric NAT or a firewall)"),
                        ))
                    };
                }
            }
        }
    }

    /// The Site Manager's offer: a socket towards the asking machine, its public address
    /// answered, the datagrams passed to the source's port on loopback.
    pub async fn take_offer(self: &Arc<Self>, payload: &[u8]) -> io::Result<SocketAddr> {
        let v: serde_json::Value =
            serde_json::from_slice(payload).map_err(idn_common::err::invalid_data)?;
        let from: SocketAddr = v["addr"]
            .as_str()
            .and_then(|a| a.parse().ok())
            .ok_or_else(|| idn_common::err::invalid_input("addr: the asking machine's"))?;
        let port = v["port"]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p >= 1024)
            .ok_or_else(|| idn_common::err::invalid_input("port: a source's"))?;
        // The Site Manager's STUN servers, as it gave them with the offer.
        let stun: Vec<String> = v["stun"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        // Counted before anything is opened: a burst of offers can't pass the limit.
        let running = self
            .running
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uncount = || {
            self.running
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        };
        if running >= MAX_PATHS {
            uncount();
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("at most {MAX_PATHS} direct paths at once"),
            ));
        }
        let opened = async {
            let (sock, public) = bind_public(&stun, from.ip()).await?;
            // Only to this machine's own port: the path carries a source here, nothing else.
            let local = UdpSocket::bind(("127.0.0.1", 0)).await?;
            local.connect(("127.0.0.1", port)).await?;
            io::Result::Ok((sock, public, local))
        }
        .await;
        let (sock, public, local) = match opened {
            Ok(x) => x,
            Err(e) => {
                uncount();
                return Err(e);
            }
        };
        let me = self.clone();
        tokio::spawn(async move {
            let path = async {
                punch(&sock, from).await;
                path_there(&sock, from, &local, IDLE).await
            };
            if let Err(e) = me.until_stopped(path).await {
                idn_open_protocol::log::log(&format!("direct link from {from}: {e}"));
            }
            me.running
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        });
        Ok(public)
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// How long a path that began at `start` still waits for a datagram from the far side,
/// `heard` the last one's time. (Counted anew at each turn, what this side sent alone
/// kept a dead path open.)
fn wait_left(start: Instant, heard: Option<Instant>, idle: Duration) -> Duration {
    match heard {
        Some(at) => idle.saturating_sub(at.elapsed()),
        None => FIRST_ANSWER.saturating_sub(start.elapsed()),
    }
}

/// Whether a receive error is about one datagram sent before (nobody at its port just
/// then: the other end not there yet, or starting again), so the path goes on. (It ended
/// the path.)
fn one_datagrams(e: &io::Error) -> bool {
    idn_common::backoff::retry_at_once(e) || e.kind() == io::ErrorKind::ConnectionRefused
}

/// The path at the source's machine: datagrams from `far` to the source, its answers back.
/// Ends once nothing came from `far` for `idle`.
async fn path_there(
    sock: &UdpSocket,
    far: SocketAddr,
    local: &UdpSocket,
    idle: Duration,
) -> io::Result<()> {
    let (mut a, mut b) = (vec![0u8; MAX_DATAGRAM], vec![0u8; MAX_DATAGRAM]);
    let mut heard = None;
    let start = Instant::now();
    loop {
        let wait = wait_left(start, heard, idle);
        tokio::select! {
            r = sock.recv_from(&mut a) => {
                let (n, from) = match r {
                    Ok(x) => x,
                    Err(e) if one_datagrams(&e) => continue,
                    Err(e) => return Err(e),
                };
                if from != far || a[..n] == PUNCH_PACKET {
                    continue;
                }
                heard = Some(Instant::now());
                let _ = local.send(&a[..n]).await;
            }
            r = local.recv(&mut b) => {
                let n = match r {
                    Ok(n) => n,
                    Err(e) if one_datagrams(&e) => continue,
                    Err(e) => return Err(e),
                };
                let _ = sock.send_to(&b[..n], far).await;
            }
            _ = tokio::time::sleep(wait) => {
                return if heard.is_some() {
                    Ok(())
                } else {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "nothing came through the punched path"))
                };
            }
        }
    }
}

/// A few punching packets towards `far`, so this side's NAT lets its datagrams in.
async fn punch(sock: &UdpSocket, far: SocketAddr) {
    for _ in 0..OPENING {
        let _ = sock.send_to(&PUNCH_PACKET, far).await;
        tokio::time::sleep(OPENING_GAP).await;
    }
}

/// A socket of `towards`' family and its address as the far side reaches it: STUN's
/// answer, or with no STUN servers (one network, tests) its own address towards there.
async fn bind_public(stun: &[String], towards: IpAddr) -> io::Result<(UdpSocket, SocketAddr)> {
    if stun.is_empty() {
        let sock = UdpSocket::bind(if towards.is_ipv6() {
            "[::]:0"
        } else {
            "0.0.0.0:0"
        })
        .await?;
        let port = sock.local_addr()?.port();
        return Ok((sock, SocketAddr::new(lan_ip(towards), port)));
    }
    let o = idn_nat::StunOptions {
        servers: stun.to_vec(),
        timeout: Duration::from_secs(3),
        ..Default::default()
    };
    let p = idn_nat::punch::prepare(&o, SocketAddr::new(towards, 9))
        .await
        .map_err(io::Error::other)?;
    Ok((p.sock, p.public))
}

/// This machine's address towards `ip` (the interface its route uses); loopback towards
/// loopback.
fn lan_ip(ip: IpAddr) -> IpAddr {
    if ip.is_loopback() {
        return ip;
    }
    let bind = if ip.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    std::net::UdpSocket::bind(bind)
        .and_then(|s| {
            s.connect((ip, 9))?;
            s.local_addr()
        })
        .map(|a| a.ip())
        .unwrap_or(ip)
}

fn far_addr(answer: &[u8]) -> io::Result<SocketAddr> {
    serde_json::from_slice::<serde_json::Value>(answer)
        .ok()
        .and_then(|v| v["addr"].as_str().and_then(|a| a.parse().ok()))
        .ok_or_else(|| idn_common::err::invalid_data("the Site Manager's answer has no address"))
}

impl Direct {
    /// The Site Manager's offer of a path from another machine to a source here (its
    /// [`DIRECT_OFFER`](crate::punch::DIRECT_OFFER)): answered `(status, {"addr"})`.
    pub async fn offered(self: &Arc<Self>, payload: &[u8]) -> (u8, Vec<u8>) {
        use crate::wire;
        match self.take_offer(payload).await {
            Ok(addr) => (
                wire::ST_OK,
                serde_json::to_vec(&serde_json::json!({ "addr": addr.to_string() }))
                    .unwrap_or_default(),
            ),
            Err(e) => wire::refused(wire::ST_ERROR, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Asks the other side straight, as the Site Manager would pass it on.
    struct Straight(Option<Arc<Direct>>);

    impl Asker for Straight {
        fn ask(&self, body: Vec<u8>) -> AskFuture {
            let there = self.0.clone();
            Box::pin(async move {
                let v: serde_json::Value = serde_json::from_slice(&body)?;
                let to: SocketAddr = v["to"]
                    .as_str()
                    .unwrap_or("")
                    .parse()
                    .map_err(idn_common::err::invalid_data)?;
                let offer = serde_json::json!({"from": "a", "addr": v["addr"], "port": to.port()});
                let there = there.ok_or_else(|| io::Error::other("no other side"))?;
                let a = there.take_offer(&serde_json::to_vec(&offer)?).await?;
                Ok((
                    crate::wire::ST_OK,
                    serde_json::to_vec(&serde_json::json!({"addr": a.to_string()}))?,
                ))
            })
        }

        fn stun(&self) -> StunFuture {
            Box::pin(async { Vec::new() })
        }
    }

    #[test]
    fn datagrams_cross_a_direct_path_both_ways() {
        let rt = crate::machine::client::runtime();
        // The source: echoes what it gets, on loopback (a port of 1024 or more).
        let source = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = source.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            while let Ok((n, from)) = source.recv_from(&mut b) {
                let _ = source.send_to(&b[..n], from);
            }
        });
        // The machine with the source has no link (it is on the site's LAN).
        let there = Direct::with(None);
        let here = Direct::with(Some(Box::new(Straight(Some(there)))));
        let port = {
            let _g = rt.enter();
            here.open(to).unwrap()
        };
        assert_eq!(here.open(to).unwrap(), port, "the same port again");
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let mut got = None;
        let mut b = [0u8; 2048];
        for _ in 0..20 {
            receiver.send_to(b"hello", port).unwrap();
            if let Ok((n, _)) = receiver.recv_from(&mut b) {
                got = Some(b[..n].to_vec());
                break;
            }
        }
        assert_eq!(got.as_deref(), Some(&b"hello"[..]));
        assert_eq!(here.state(to).map(|s| s.0), Some(true), "worked");
        // Stopped: its port is let go of, and nothing comes through any more.
        here.stop();
        assert_eq!(here.state(to), None);
        let end = Instant::now() + Duration::from_secs(5);
        while std::net::UdpSocket::bind(port).is_err() {
            assert!(Instant::now() < end, "the port stays taken");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Two sockets on loopback, and a third connected to `to`.
    async fn sockets(to: SocketAddr) -> (UdpSocket, UdpSocket, UdpSocket) {
        let bind = || UdpSocket::bind("127.0.0.1:0");
        let (sock, far, local) = (
            bind().await.unwrap(),
            bind().await.unwrap(),
            bind().await.unwrap(),
        );
        local.connect(to).await.unwrap();
        (sock, far, local)
    }

    /// The far side gone while the source here goes on sending: the path ends all the same.
    #[test]
    fn a_path_that_only_sends_ends() {
        crate::machine::client::runtime().block_on(async {
            let source = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let (sock, far, local) = sockets(source.local_addr().unwrap()).await;
            let (at, from) = (sock.local_addr().unwrap(), far.local_addr().unwrap());
            let to = local.local_addr().unwrap();
            let sending = tokio::spawn(async move {
                loop {
                    let _ = source.send_to(b"media", to).await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            // Heard once, then nothing more.
            far.send_to(b"hello", at).await.unwrap();
            let idle = Duration::from_millis(300);
            let ended = tokio::time::timeout(
                Duration::from_millis(1800),
                path_there(&sock, from, &local, idle),
            )
            .await;
            sending.abort();
            ended.expect("the path ended").unwrap();
        });
    }

    /// Nobody at the source's port for a moment (it starts again): the path is still there
    /// when the source is back.
    #[test]
    fn a_path_outlives_a_source_that_starts_again() {
        crate::machine::client::runtime().block_on(async {
            let gone = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = gone.local_addr().unwrap();
            drop(gone);
            let (sock, far, local) = sockets(port).await;
            let (at, from) = (sock.local_addr().unwrap(), far.local_addr().unwrap());
            let path = tokio::spawn(async move { path_there(&sock, from, &local, IDLE).await });
            far.send_to(b"early", at).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!path.is_finished(), "the path goes on");
            let source = UdpSocket::bind(port).await.unwrap();
            let mut b = [0u8; 64];
            let mut got = None;
            for _ in 0..10 {
                far.send_to(b"hello", at).await.unwrap();
                let wait = Duration::from_millis(100);
                if let Ok(Ok((n, _))) = tokio::time::timeout(wait, source.recv_from(&mut b)).await {
                    got = Some(b[..n].to_vec());
                    break;
                }
            }
            path.abort();
            assert_eq!(got.as_deref(), Some(&b"hello"[..]));
        });
    }
}
