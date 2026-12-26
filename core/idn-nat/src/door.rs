//! The door: a site's one internet-facing UDP port (idn-nat.md §NAT.6). One socket
//! ([`SharedUdp`]: QUIC, STUN answers, punching), one QUIC endpoint, and services told
//! apart by ALPN, each with its own certificate and its own check of the client's.
//!
//! A service is added with [`Door::add`]: its ALPNs, a function giving its TLS pieces (a
//! certificate resolver, and a client-certificate verifier or none: asked for each
//! connection, or once and again after each change the service tells, [`TlsChanges`]), and
//! the QUIC limits it wants once the connection is known to be its own. Connections whose
//! handshake finished arrive on the receiver [`Door::add`] returns.
//!
//! What every connection goes through, whatever its service:
//! - an address proven first (a Retry), so a forged source costs one packet;
//! - at most [`DoorLimits::handshakes`] connections being set up at once, and
//!   [`DoorLimits::handshakes_per_address`] from one address (an IPv6 address counted by
//!   its /64: one host has a whole /64 to pick from; and twice that by its /48), each counted
//!   until its service drops the [`Arrival::counted`] (at once for mutual TLS, after sign-in
//!   for others). Once half are taken an address gets a quarter of its share, and the last
//!   quarter is kept for the addresses a client with a certificate connected from lately
//!   ([`idn_web::shares`]): eight addresses held every place, and nobody else got in;
//! - the handshake within [`DoorLimits::handshake_timeout`], or [`CROWDED_TIMEOUT`] while
//!   half of the places are taken;
//! - strict QUIC limits until its ALPN is known ([`DoorLimits::start`]), then the
//!   service's own ([`Service::limits`]).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use idn_common::sync::LockOk;
use idn_web::shares::{Peer, Shares};
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use tokio::sync::mpsc;

use crate::punch::{PunchOptions, SharedUdp};

/// A service's TLS for one connection.
pub struct ServiceTls {
    /// The ALPNs it answers, in its order of preference.
    pub alpns: Vec<Vec<u8>>,
    /// Its certificate (asked with the ClientHello, so it may choose by ALPN too).
    pub certs: Arc<dyn ResolvesServerCert>,
    /// Its check of the client's certificate; `None`: none asked (the client proves who
    /// it is inside the connection).
    pub clients: Option<Arc<dyn ClientCertVerifier>>,
}

/// QUIC limits of one connection, raised to these once its service is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Streams both ways the client may have open at once.
    pub bi_streams: u32,
    /// One-way streams the client may have open at once.
    pub uni_streams: u32,
    /// Bytes the client may send ahead of the service's reading, on the whole connection.
    pub receive_window: u64,
    /// Bytes sent and not yet acknowledged, at most.
    pub send_window: u64,
    /// A longer idle timeout than the door's, for a service whose clients may stay silent
    /// longer (Voice's roaming handsets); the door's connections take the longest asked
    /// (QUIC agrees one before it knows the service), each service keeps its own watch.
    pub idle_timeout: Option<Duration>,
}

/// A service behind the door.
pub struct Service {
    /// For logs ("machine link", "voice"...).
    pub name: &'static str,
    /// The site it answers for, on a door several sites share: the TLS server name its
    /// clients send (compared in lower case). `None`: any name, a door of one site's
    /// own. A client naming a site takes that site's service; one naming none of the
    /// door's sites takes a service without a site, if the door has one for its ALPN.
    pub site: Option<String>,
    /// Its TLS (a changed certificate counts from the next connection): asked for each
    /// connection, or, with [`tls_changes`](Self::tls_changes), once and kept until a change
    /// is told.
    pub tls: Box<dyn Fn() -> io::Result<ServiceTls> + Send + Sync>,
    /// How the service tells the door its TLS changed; `None`: `tls` asked for each
    /// connection. With one, every change to what `tls` gives must be told
    /// ([`TlsChanges::changed`]) once it is made; and what it gives is shared by the
    /// connections until the next (no piece may hold one connection's state).
    pub tls_changes: Option<TlsChanges>,
    /// Its limits, asked once the connection is its own.
    pub limits: Box<dyn Fn() -> Limits + Send + Sync>,
}

/// A service's TLS changes, told to the door (see [`Service::tls_changes`]); clones are the
/// same signal.
#[derive(Debug, Clone, Default)]
pub struct TlsChanges(Arc<AtomicU64>);

impl TlsChanges {
    /// A signal no change was told on yet.
    pub fn new() -> TlsChanges {
        TlsChanges::default()
    }

    /// The service's TLS changed: asked again for the next connection. Call once the change
    /// is made (what `tls` gives from now on is the new), never before.
    pub fn changed(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// The changes told so far.
    fn count(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// The door's own settings.
#[derive(Debug, Clone, Copy)]
pub struct DoorLimits {
    /// Connections being set up (or not yet signed in) at once, in all.
    pub handshakes: usize,
    /// ... and from one address (IPv6: one /64).
    pub handshakes_per_address: usize,
    /// ... and for one service of one site of a door several share (connections set up or
    /// not yet signed in, counted from the end of the handshake), so that one site's rush
    /// can't use up the door, nor its silent Voice connections keep its machines out. One
    /// more is closed with [`BUSY`]: the client tries again soon.
    pub handshakes_per_site: usize,
    /// A handshake not finished by then: dropped.
    pub handshake_timeout: Duration,
    /// Until the ALPN is known.
    pub start: Limits,
    /// What one stream may hold unread (the largest a service needs: fixed for the
    /// connection's life, the connection's window bounds the total).
    pub stream_window: u64,
    /// QUIC keep-alive.
    pub keep_alive: Duration,
    /// No packet for this long: the connection is gone.
    pub idle_timeout: Duration,
    /// QUIC datagrams buffered each way, at most (the services that take none ignore them).
    pub datagram_buffer: usize,
}

impl Default for DoorLimits {
    fn default() -> Self {
        DoorLimits {
            handshakes: 64,
            handshakes_per_address: 8,
            handshakes_per_site: 16,
            handshake_timeout: Duration::from_secs(10),
            start: Limits {
                bi_streams: 2,
                uni_streams: 0,
                receive_window: 64 << 10,
                send_window: 256 << 10,
                idle_timeout: None,
            },
            stream_window: 1 << 20,
            keep_alive: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(30),
            datagram_buffer: 64 << 10,
        }
    }
}

/// A connection whose handshake finished, for its service.
pub struct Arrival {
    pub conn: quinn::Connection,
    /// The ALPN agreed.
    pub alpn: Vec<u8>,
    /// Counted against the door's handshake limits until dropped: drop it once the client
    /// is known (at once when TLS proved it).
    pub counted: Counted,
}

/// One connection counted against the door's limits until dropped (see
/// [`Arrival::counted`]): its address's place ([`idn_web::shares`]) and, on a door several
/// sites share, its site's service's.
pub struct Counted {
    _address: idn_web::shares::Share,
    _site: Option<SiteSlot>,
}

/// The close code of a connection the door had no room for (its site's connections not
/// yet signed in at their most): nothing is wrong with the path, so the client tries
/// again soon and doesn't count it as QUIC failing ([`crate::upgrade::Busy`]).
pub const BUSY: u32 = crate::upgrade::BUSY;

/// What the door counts by site: the connections not yet signed in now (by service), and
/// those it turned away.
#[derive(Default)]
struct Sites {
    busy: HashMap<(String, &'static str), usize>,
    refused: HashMap<String, u64>,
    /// Handshakes that named a site the door has no service for.
    unknown: u64,
}

/// One connection counted for its site's service until dropped.
struct SiteSlot {
    sites: Arc<Mutex<Sites>>,
    of: (String, &'static str),
}

impl Drop for SiteSlot {
    fn drop(&mut self) {
        let mut s = self.sites.lock_ok();
        if let Some(n) = s.busy.get_mut(&self.of) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                s.busy.remove(&self.of);
            }
        }
    }
}

/// A slot for one more connection of `site`'s `service`, at most `most` at once; none left:
/// counted as turned away.
fn site_slot(
    sites: &Arc<Mutex<Sites>>,
    site: &str,
    service: &'static str,
    most: usize,
) -> Option<SiteSlot> {
    let of = (site.to_owned(), service);
    let mut s = sites.lock_ok();
    let n = s.busy.get(&of).copied().unwrap_or(0);
    if n >= most {
        *s.refused.entry(site.to_owned()).or_default() += 1;
        return None;
    }
    s.busy.insert(of.clone(), n + 1);
    Some(SiteSlot {
        sites: sites.clone(),
        of,
    })
}

/// What a door turned away, for its sites' health figures ([`Door::turned_away`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnedAway {
    /// Connections of the site closed with [`BUSY`] (its handshake limit).
    pub busy: u64,
    /// Handshakes on the whole door that named a site it has no service for.
    pub unknown_site: u64,
    /// Connections on the whole door refused before their handshake: no place for them (its
    /// limits in all or an address's).
    pub refused: u64,
}

/// How long a handshake may take while half of the door's places are taken.
pub const CROWDED_TIMEOUT: Duration = Duration::from_secs(3);

/// How long an address a client with a certificate connected from is known for.
const KNOWN_FOR: Duration = Duration::from_secs(24 * 3600);
/// The addresses known at most (past it, the ones longest not seen go).
const KNOWN_MOST: usize = 4096;

/// The addresses clients with a certificate connected from lately, and when last.
#[derive(Default)]
struct Known(HashMap<IpAddr, Instant>);

impl Known {
    fn saw(&mut self, ip: IpAddr, now: Instant) {
        self.0.insert(address_key(ip), now);
        if self.0.len() > KNOWN_MOST {
            self.0
                .retain(|_, at| now.saturating_duration_since(*at) < KNOWN_FOR);
        }
        // (A few at once, so the next ones needn't look again.)
        if self.0.len() > KNOWN_MOST {
            let mut times: Vec<Instant> = self.0.values().copied().collect();
            times.sort_unstable();
            let from = times[KNOWN_MOST / 16];
            self.0.retain(|_, at| *at > from);
        }
    }

    fn peer(&self, ip: IpAddr, now: Instant) -> Peer {
        let known = self
            .0
            .get(&address_key(ip))
            .is_some_and(|at| now.saturating_duration_since(*at) < KNOWN_FOR);
        match known {
            true if !ip.to_canonical().is_loopback() => Peer::Known(ip),
            _ => idn_web::shares::from_address(ip),
        }
    }
}

/// What one address is counted as (the shared rule).
pub use idn_web::limits::address_key;

struct Entry {
    service: Arc<Service>,
    tx: mpsc::Sender<Arrival>,
}

/// The door (see the module's documentation).
pub struct Door {
    endpoint: quinn::Endpoint,
    socket: Arc<SharedUdp>,
    services: Arc<Mutex<Vec<Entry>>>,
    limits: DoorLimits,
    places: Shares,
    sites: Arc<Mutex<Sites>>,
    /// The last QUIC config made (its retry-token key stays for the door's life), and the
    /// services' TLS kept.
    base: Base,
}

/// What the door keeps from one connection's config to the next.
#[derive(Default)]
struct Made {
    /// The QUIC config as last made (`None` before the first service).
    quic: Option<quinn::ServerConfig>,
    /// The TLS of the services that tell their changes, as last asked.
    tls: Vec<KeptTls>,
}

/// One service's TLS, kept while its count of changes stays at `count`.
struct KeptTls {
    /// The service (held: while kept, no other can be at its address).
    service: Arc<Service>,
    /// Its count of changes read before its TLS was asked.
    count: u64,
    tls: Arc<ServiceTls>,
}

type Base = Arc<Mutex<Made>>;

impl Door {
    /// Opens the door on UDP `addr` (`[::]:port` takes IPv4 too where the system allows).
    /// Call from within a tokio runtime.
    pub fn bind(addr: SocketAddr, limits: DoorLimits) -> io::Result<Door> {
        let sock = bind_udp(addr)?;
        let socket = Arc::new(SharedUdp::new(sock)?);
        let endpoint = quinn::Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            socket.clone(),
            Arc::new(quinn::TokioRuntime),
        )?;
        let services: Arc<Mutex<Vec<Entry>>> = Arc::default();
        let base: Base = Arc::default();
        let sites: Arc<Mutex<Sites>> = Arc::default();
        let places = Shares::new(limits.handshakes, limits.handshakes_per_address);
        tokio::spawn(accepting(
            endpoint.clone(),
            services.clone(),
            limits,
            places.clone(),
            base.clone(),
            sites.clone(),
        ));
        Ok(Door {
            endpoint,
            socket,
            services,
            limits,
            places,
            sites,
            base,
        })
    }

    /// Adds a service, in the place of one of its name and site; its connections arrive
    /// on the receiver (dropped: the service is gone from the door, its clients refused
    /// again; the door and its other services stay).
    pub fn add(&self, mut service: Service) -> mpsc::Receiver<Arrival> {
        service.site = service.site.map(|n| n.to_ascii_lowercase());
        let (tx, rx) = mpsc::channel(64);
        let entries: Vec<(Arc<Service>, mpsc::Sender<Arrival>)> = {
            let mut s = self.services.lock_ok();
            s.retain(|e| {
                !e.tx.is_closed()
                    && (e.service.name != service.name || e.service.site != service.site)
            });
            s.push(Entry {
                service: Arc::new(service),
                tx,
            });
            s.iter()
                .map(|e| (e.service.clone(), e.tx.clone()))
                .collect()
        };
        // The endpoint takes no connection at all without a config of its own (each one
        // then gets its own from `accepting`, with the services live at that moment).
        match server_config(&entries, &self.limits, &self.base, &self.sites) {
            Ok((c, _, _)) => self.endpoint.set_server_config(Some(c)),
            Err(e) => idn_common::log::log(&format!("door: {e}")),
        }
        rx
    }

    /// The address the door's socket is bound to.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local()
    }

    /// The services taking connections now, by name.
    pub fn services(&self) -> Vec<&'static str> {
        self.services
            .lock_ok()
            .iter()
            .filter(|e| !e.tx.is_closed())
            .map(|e| e.service.name)
            .collect()
    }

    /// The services taking connections now that `site`'s clients reach: the site's own,
    /// and those for any site.
    pub fn services_of(&self, site: &str) -> Vec<&'static str> {
        let site = site.to_ascii_lowercase();
        self.services
            .lock_ok()
            .iter()
            .filter(|e| !e.tx.is_closed())
            .filter(|e| e.service.site.as_deref().is_none_or(|s| s == site))
            .map(|e| e.service.name)
            .collect()
    }

    /// What the door turned away: `site`'s connections closed for its handshake limit, and
    /// on the whole door the handshakes that named a site it doesn't serve and the
    /// connections there was no place for.
    pub fn turned_away(&self, site: &str) -> TurnedAway {
        let s = self.sites.lock_ok();
        TurnedAway {
            busy: s
                .refused
                .get(&site.to_ascii_lowercase())
                .copied()
                .unwrap_or(0),
            unknown_site: s.unknown,
            refused: self.places.refused(),
        }
    }

    /// The door's address as `server` (a STUN server) sees it.
    pub async fn public_addr(
        &self,
        server: SocketAddr,
        timeout: Duration,
    ) -> io::Result<SocketAddr> {
        self.socket.stun(server, timeout).await
    }

    /// Hole-punching packets to `to` from the door's socket for `window`.
    pub fn punch(&self, to: SocketAddr, window: Duration) {
        let o = PunchOptions {
            window,
            ..Default::default()
        };
        self.socket.punch(to, &o);
    }

    /// Closes the door: every connection on it, and no more taken.
    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"closed");
    }

    /// [`close`](Self::close), then waits up to `within` for the closes to have gone out
    /// and every connection to have ended: its port is free once the door and what holds
    /// it are dropped after this.
    pub async fn closed(&self, within: Duration) {
        self.close();
        let _ = tokio::time::timeout(within, self.endpoint.wait_idle()).await;
    }

    /// [`bind`](Self::bind) that tries again for up to [`BIND_AGAIN_FOR`] while the port is
    /// still held: a door closed a moment ago in this process lets go of its socket only
    /// when its last task has ended. Call from within a tokio runtime with more than one
    /// thread, or after the earlier door's tasks had their turn.
    pub fn bind_soon(addr: SocketAddr, limits: DoorLimits) -> io::Result<Door> {
        let until = std::time::Instant::now() + BIND_AGAIN_FOR;
        loop {
            match Door::bind(addr, limits) {
                Err(e)
                    if e.kind() == io::ErrorKind::AddrInUse
                        && addr.port() != 0
                        && std::time::Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(20));
                }
                done => return done,
            }
        }
    }
}

/// How long [`Door::bind_soon`] waits for a port still held.
pub const BIND_AGAIN_FOR: Duration = Duration::from_secs(1);

impl Drop for Door {
    fn drop(&mut self) {
        self.close();
    }
}

/// UDP `addr`. An IPv6 wildcard takes IPv4 too (dual stack, asked for: Windows and the
/// BSDs default to IPv6 only); on a system without IPv6 it falls back to the IPv4
/// wildcard on the same port.
fn bind_udp(addr: SocketAddr) -> io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let dual = |a: SocketAddr| -> io::Result<std::net::UdpSocket> {
        let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        s.set_only_v6(false)?;
        s.bind(&a.into())?;
        Ok(s.into())
    };
    match addr {
        SocketAddr::V6(v6) if v6.ip().is_unspecified() => dual(addr).or_else(|e| {
            std::net::UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, addr.port())).map_err(|_| e)
        }),
        _ => std::net::UdpSocket::bind(addr),
    }
}

/// Takes connections; each one's handshake on its own task.
async fn accepting(
    ep: quinn::Endpoint,
    services: Arc<Mutex<Vec<Entry>>>,
    l: DoorLimits,
    places: Shares,
    base: Base,
    sites: Arc<Mutex<Sites>>,
) {
    let known: Arc<Mutex<Known>> = Arc::default();
    while let Some(incoming) = ep.accept().await {
        if !incoming.remote_address_validated() && incoming.may_retry() {
            let _ = incoming.retry();
            continue;
        }
        let from = known
            .lock_ok()
            .peer(incoming.remote_address().ip(), Instant::now());
        let Some(counted) = places.take(from) else {
            incoming.refuse();
            continue;
        };
        let within = match counted.crowded {
            true => l.handshake_timeout.min(CROWDED_TIMEOUT),
            false => l.handshake_timeout,
        };
        let entries: Vec<(Arc<Service>, mpsc::Sender<Arrival>)> = services
            .lock_ok()
            .iter()
            .filter(|e| !e.tx.is_closed())
            .map(|e| (e.service.clone(), e.tx.clone()))
            .collect();
        let (cfg, offered, chosen) = match server_config(&entries, &l, &base, &sites) {
            Ok(c) => c,
            Err(e) => {
                idn_common::log::log(&format!("door: {e}"));
                incoming.refuse();
                continue;
            }
        };
        let (sites, known) = (sites.clone(), known.clone());
        tokio::spawn(async move {
            let peer = incoming.remote_address();
            let r = async {
                let connecting = incoming
                    .accept_with(Arc::new(cfg))
                    .map_err(io::Error::other)?;
                tokio::time::timeout(within, connecting)
                    .await
                    .map_err(|_| io::Error::other("handshake took too long"))?
                    .map_err(io::Error::other)
            }
            .await;
            let conn = match r {
                Ok(c) => c,
                Err(e) => {
                    // (The site the hello named, if it came that far.)
                    let site = (*chosen.lock_ok())
                        .and_then(|k| offered.get(k))
                        .and_then(|(i, _)| entries.get(*i))
                        .and_then(|(s, _)| s.site.as_deref())
                        .unwrap_or("");
                    let (from, why) = (peer.to_string(), e.to_string());
                    match idn_common::removed::removed_asks(site, &from, &why) {
                        Some(Some(line)) => idn_common::log::log(&format!("door: {line}")),
                        Some(None) => {}
                        None => idn_common::log::log(&format!("door: from {peer}: {e}")),
                    }
                    return;
                }
            };
            let alpn = conn
                .handshake_data()
                .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                .and_then(|d| d.protocol)
                .unwrap_or_default();
            // The service its hello chose (by the site named and the ALPNs offered); the
            // ALPN agreed must be one of its own.
            let picked = (*chosen.lock_ok())
                .and_then(|k| offered.get(k))
                .filter(|(_, alpns)| alpns.contains(&alpn))
                .and_then(|(i, _)| entries.get(*i).cloned());
            let Some((service, tx)) = picked else {
                conn.close(0x10u32.into(), b"no service named");
                return;
            };
            // (Its certificate was checked in the handshake.)
            if conn.peer_identity().is_some() {
                known.lock_ok().saw(peer.ip(), Instant::now());
            }
            let site = match &service.site {
                Some(name) => match site_slot(&sites, name, service.name, l.handshakes_per_site) {
                    Some(slot) => Some(slot),
                    None => {
                        conn.close(BUSY.into(), b"busy: try again");
                        return;
                    }
                },
                None => None,
            };
            let counted = Counted {
                _address: counted,
                _site: site,
            };
            let lim = (service.limits)();
            conn.set_max_concurrent_bi_streams(lim.bi_streams.into());
            conn.set_max_concurrent_uni_streams(lim.uni_streams.into());
            if let Ok(w) = quinn::VarInt::from_u64(lim.receive_window) {
                conn.set_receive_window(w);
            }
            conn.set_send_window(lim.send_window);
            let _ = tx
                .send(Arrival {
                    conn,
                    alpn,
                    counted,
                })
                .await;
        });
    }
}

/// Each service's index among the entries, and the ALPNs it offered.
type Offered = Vec<(usize, Vec<Vec<u8>>)>;

/// Each live service's TLS for one connection, in the entries' order, with its index among
/// them; a service whose TLS fails is left out (logged) and asked again at the next.
///
/// A service that tells its changes ([`Service::tls_changes`]) is asked once and its TLS
/// kept until its count of changes moves; one that tells none is asked every time. The
/// count is read before the asking: a change told after that read moves the count past the
/// one kept with what was asked, so the next connection asks again.
fn services_tls(
    entries: &[(Arc<Service>, mpsc::Sender<Arrival>)],
    base: &Base,
) -> Vec<(usize, Arc<ServiceTls>)> {
    /// One service's TLS: kept, or to be asked (with its count read, if it tells changes).
    enum Got {
        Kept(Arc<ServiceTls>),
        Ask(Option<u64>),
    }
    let got: Vec<Got> = {
        let mut made = base.lock_ok();
        // Services gone or replaced: let go.
        made.tls
            .retain(|k| entries.iter().any(|(s, _)| Arc::ptr_eq(s, &k.service)));
        entries
            .iter()
            .map(|(s, _)| {
                let Some(changes) = &s.tls_changes else {
                    return Got::Ask(None);
                };
                let now = changes.count();
                match made
                    .tls
                    .iter()
                    .find(|k| Arc::ptr_eq(&k.service, s) && k.count == now)
                {
                    Some(k) => Got::Kept(k.tls.clone()),
                    None => Got::Ask(Some(now)),
                }
            })
            .collect()
    };
    // (Asked with the lock let go: a service's function may take its own locks.)
    let mut out = Vec::new();
    let mut asked = Vec::new();
    for (i, ((s, _), g)) in entries.iter().zip(got).enumerate() {
        let t = match g {
            Got::Kept(t) => t,
            Got::Ask(count) => match (s.tls)() {
                Ok(t) => {
                    let t = Arc::new(t);
                    if let Some(count) = count {
                        asked.push((s.clone(), count, t.clone()));
                    }
                    t
                }
                Err(e) => {
                    idn_common::log::log(&format!("door: {}: {e}", s.name));
                    continue;
                }
            },
        };
        out.push((i, t));
    }
    if !asked.is_empty() {
        let mut made = base.lock_ok();
        for (service, count, tls) in asked {
            match made
                .tls
                .iter_mut()
                .find(|k| Arc::ptr_eq(&k.service, &service))
            {
                // (Kept meanwhile at a later count, by a connection asking at the same time.)
                Some(k) if k.count > count => {}
                Some(k) => {
                    k.count = count;
                    k.tls = tls;
                }
                None => made.tls.push(KeptTls {
                    service,
                    count,
                    tls,
                }),
            }
        }
    }
    out
}

/// One connection's QUIC config: every live service's TLS behind one resolver and one
/// verifier that follow the ALPN the client chose (their choice in a cell of this
/// connection's own: the rustls config is made for each connection, from the TLS kept);
/// and which service offered which ALPNs.
fn server_config(
    entries: &[(Arc<Service>, mpsc::Sender<Arrival>)],
    l: &DoorLimits,
    base: &Base,
    sites: &Arc<Mutex<Sites>>,
) -> io::Result<(quinn::ServerConfig, Offered, Chosen)> {
    let mut tls_each = Vec::new();
    let mut offered = Vec::new();
    let mut names = Vec::new();
    for (i, t) in services_tls(entries, base) {
        offered.push((i, t.alpns.clone()));
        names.push(entries[i].0.site.clone());
        tls_each.push(t);
    }
    if tls_each.is_empty() {
        return Err(io::Error::other("no service open"));
    }
    // The longest idle timeout any open service asks for, the door's at least.
    let idle = entries
        .iter()
        .filter_map(|(s, _)| (s.limits)().idle_timeout)
        .fold(l.idle_timeout, Duration::max);
    let chosen: Chosen = Arc::default();
    let alpns: Vec<Vec<u8>> = tls_each.iter().flat_map(|t| t.alpns.clone()).collect();
    let each = Arc::new(tls_each);
    let provider = idn_open_protocol::secure::crypto_provider();
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_client_cert_verifier(Arc::new(Clients {
            each: each.clone(),
            chosen: chosen.clone(),
        }))
        .with_cert_resolver(Arc::new(Certs {
            each,
            names,
            sites: sites.clone(),
            chosen: chosen.clone(),
        }));
    tls.alpn_protocols = alpns;
    // (No 0-RTT: a replayed first message could repeat a command.)
    tls.max_early_data_size = 0;
    tls.send_tls13_tickets = 0;
    let crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    let crypto: Arc<dyn quinn::crypto::ServerConfig> = Arc::new(crypto);
    // One retry-token key for the door's life: a token handed out under one config
    // must still check under the next.
    let mut kept = base.lock_ok();
    let mut c = match kept.quic.as_ref() {
        Some(b) => {
            let mut c = b.clone();
            c.crypto = crypto;
            c
        }
        None => quinn::ServerConfig::with_crypto(crypto),
    };
    let mut t = quinn::TransportConfig::default();
    t.keep_alive_interval(Some(l.keep_alive));
    t.max_idle_timeout(Some(idle.try_into().map_err(io::Error::other)?));
    t.max_concurrent_bidi_streams(l.start.bi_streams.into());
    t.max_concurrent_uni_streams(l.start.uni_streams.into());
    t.stream_receive_window(quinn::VarInt::from_u64(l.stream_window).map_err(io::Error::other)?);
    t.receive_window(quinn::VarInt::from_u64(l.start.receive_window).map_err(io::Error::other)?);
    t.send_window(l.start.send_window);
    t.datagram_receive_buffer_size(Some(l.datagram_buffer));
    t.datagram_send_buffer_size(l.datagram_buffer);
    c.transport_config(Arc::new(t));
    c.migration(true);
    kept.quic = Some(c.clone());
    Ok((c, offered, chosen))
}

/// The service one connection's hello chose: its place among the services' TLS.
type Chosen = Arc<Mutex<Option<usize>>>;

/// The services' certificates. The service is chosen by the site the client names (its
/// TLS server name) and the ALPNs it offers: the first service of that site with one of
/// them, else the first without a site with one (a door of one site's own, where the
/// name says nothing).
struct Certs {
    each: Arc<Vec<Arc<ServiceTls>>>,
    /// Each service's site, in the order of `each`.
    names: Vec<Option<String>>,
    sites: Arc<Mutex<Sites>>,
    chosen: Chosen,
}

impl std::fmt::Debug for Certs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Certs")
            .field("services", &self.each.len())
            .finish()
    }
}

/// The place of the service a hello takes: of the site `named` with an ALPN among
/// `theirs`, else without a site with one.
fn choose(
    each: &[Arc<ServiceTls>],
    names: &[Option<String>],
    named: Option<&str>,
    theirs: &[Vec<u8>],
) -> Option<usize> {
    let offers = |t: &Arc<ServiceTls>| t.alpns.iter().any(|a| theirs.contains(a));
    let of = |site: Option<&str>| {
        each.iter()
            .zip(names)
            .position(|(t, n)| n.as_deref() == site && offers(t))
    };
    named.and_then(|n| of(Some(n))).or_else(|| of(None))
}

impl std::fmt::Debug for ServiceTls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceTls")
            .field("alpns", &self.alpns.len())
            .finish()
    }
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let theirs: Vec<Vec<u8>> = hello
            .alpn()
            .map(|a| a.map(<[u8]>::to_vec).collect())
            .unwrap_or_default();
        let named = hello.server_name().map(str::to_ascii_lowercase);
        let i = choose(&self.each, &self.names, named.as_deref(), &theirs);
        *self.chosen.lock_ok() = i;
        if let Some(i) = i {
            return self.each[i].certs.resolve(hello);
        }
        // No service for it. On a door where every service is some site's, the name is
        // of a site not served here: no certificate, the handshake ends (and is
        // counted). Else answer with a service's certificate anyway, so that rustls's
        // ALPN check ends the handshake (no_application_protocol), not a certificate
        // error.
        match self.names.iter().position(Option::is_none) {
            Some(any) => self.each[any].certs.resolve(hello),
            None => {
                self.sites.lock_ok().unknown += 1;
                None
            }
        }
    }
}

/// The client check of the service chosen; none for a service that asks none.
#[derive(Debug)]
struct Clients {
    each: Arc<Vec<Arc<ServiceTls>>>,
    chosen: Arc<Mutex<Option<usize>>>,
}

impl Clients {
    fn of_chosen(&self) -> Option<&Arc<dyn ClientCertVerifier>> {
        let i = (*self.chosen.lock_ok())?;
        self.each.get(i)?.clients.as_ref()
    }
}

impl ClientCertVerifier for Clients {
    fn offer_client_auth(&self) -> bool {
        self.of_chosen().is_some_and(|v| v.offer_client_auth())
    }
    fn client_auth_mandatory(&self) -> bool {
        self.of_chosen().is_some_and(|v| v.client_auth_mandatory())
    }
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        match self.of_chosen() {
            Some(v) => v.root_hint_subjects(),
            None => &[],
        }
    }
    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        match self.of_chosen() {
            Some(v) => v.verify_client_cert(end_entity, intermediates, now),
            None => Err(rustls::Error::General("no client certificate asked".into())),
        }
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 only".into()))
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        match self.of_chosen() {
            Some(v) => v.verify_tls13_signature(message, cert, dss),
            None => Err(rustls::Error::General("no client certificate asked".into())),
        }
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        // (Asked before a service may be chosen: every service's.)
        let mut all: Vec<SignatureScheme> = Vec::new();
        for v in self.each.iter().filter_map(|t| t.clients.as_ref()) {
            for s in v.supported_verify_schemes() {
                if !all.contains(&s) {
                    all.push(s);
                }
            }
        }
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ipv6_host_counts_as_its_slash_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(address_key(a), address_key(b));
        assert_ne!(address_key(a), address_key(c));
        let m: IpAddr = "::ffff:192.0.2.7".parse().unwrap();
        assert_eq!(address_key(m), "192.0.2.7".parse::<IpAddr>().unwrap());
    }

    /// Strangers' stalled handshakes from eight addresses leave room for others; an address
    /// a client with a certificate connected from gets in even past the strangers' part, for
    /// a day.
    #[test]
    fn stalled_handshakes_dont_keep_a_known_address_out() {
        let l = DoorLimits::default();
        let places = Shares::new(l.handshakes, l.handshakes_per_address);
        let mut known = Known::default();
        let now = Instant::now();
        let good: IpAddr = "198.51.100.7".parse().unwrap();
        known.saw(good, now);
        let ip = |n: usize| -> IpAddr { format!("192.0.2.{n}").parse().unwrap() };
        let mut held = Vec::new();
        for n in 0..64 {
            held.extend(places.take(known.peer(ip(n / 8), now)));
        }
        let new = places
            .take(known.peer(ip(100), now))
            .expect("a new address");
        assert!(new.crowded);
        for n in 0..200 {
            held.extend(places.take(known.peer(ip(n), now)));
        }
        assert!(places.take(known.peer(ip(201), now)).is_none());
        assert!(places.take(known.peer(good, now)).is_some());
        let later = now + KNOWN_FOR;
        assert!(places.take(known.peer(good, later)).is_none());
        assert_eq!(known.peer("127.0.0.1".parse().unwrap(), now), Peer::Own);
    }

    /// The addresses known are bounded, the newest kept.
    #[test]
    fn known_addresses_are_bounded() {
        let mut known = Known::default();
        let t = Instant::now();
        let ip = |n: usize| IpAddr::from([10, (n >> 16) as u8, (n >> 8) as u8, n as u8]);
        let last = KNOWN_MOST * 2;
        for n in 0..=last {
            known.saw(ip(n), t + Duration::from_millis(n as u64));
        }
        let now = t + Duration::from_millis(last as u64);
        assert!(known.0.len() <= KNOWN_MOST);
        assert_eq!(known.peer(ip(last), now), Peer::Known(ip(last)));
        assert_eq!(known.peer(ip(0), now), Peer::Stranger(ip(0)));
    }

    #[derive(Debug)]
    struct NoCert;

    impl ResolvesServerCert for NoCert {
        fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            None
        }
    }

    /// A service whose TLS offers the one ALPN `name-N`, N the times it was asked (`asked`).
    fn service(
        name: &'static str,
        changes: Option<TlsChanges>,
        asked: &Arc<AtomicU64>,
    ) -> Arc<Service> {
        let asked = asked.clone();
        Arc::new(Service {
            site: None,
            name,
            tls: Box::new(move || {
                let n = asked.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(ServiceTls {
                    alpns: vec![format!("{name}-{n}").into_bytes()],
                    certs: Arc::new(NoCert),
                    clients: None,
                })
            }),
            tls_changes: changes,
            limits: Box::new(|| DoorLimits::default().start),
        })
    }

    fn entries(services: &[&Arc<Service>]) -> Vec<(Arc<Service>, mpsc::Sender<Arrival>)> {
        services
            .iter()
            .map(|s| ((*s).clone(), mpsc::channel(1).0))
            .collect()
    }

    /// One connection's config made: the ALPNs offered, in order.
    fn connect(entries: &[(Arc<Service>, mpsc::Sender<Arrival>)], base: &Base) -> Vec<String> {
        let (_, offered, _) =
            server_config(entries, &DoorLimits::default(), base, &Arc::default()).unwrap();
        offered
            .into_iter()
            .flat_map(|(_, a)| a)
            .map(|a| String::from_utf8(a).unwrap())
            .collect()
    }

    #[test]
    fn a_service_telling_its_changes_is_asked_once_for_many_connections() {
        let base = Base::default();
        let asked = Arc::default();
        let link = service("link", Some(TlsChanges::new()), &asked);
        let e = entries(&[&link]);
        for _ in 0..64 {
            assert_eq!(connect(&e, &base), ["link-1"]);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_change_told_counts_from_the_next_connection() {
        let base = Base::default();
        let asked = Arc::default();
        let changes = TlsChanges::new();
        let link = service("link", Some(changes.clone()), &asked);
        let e = entries(&[&link]);
        assert_eq!(connect(&e, &base), ["link-1"]);
        changes.changed();
        assert_eq!(connect(&e, &base), ["link-2"]);
        assert_eq!(connect(&e, &base), ["link-2"]);
        changes.changed();
        changes.changed();
        assert_eq!(connect(&e, &base), ["link-3"]);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_change_told_while_asked_is_asked_again() {
        let base = Base::default();
        let asked = Arc::new(AtomicU64::new(0));
        let changes = TlsChanges::new();
        // Its first asking tells a change: one made after the count was read.
        let link = {
            let (asked, told) = (asked.clone(), changes.clone());
            Arc::new(Service {
                site: None,
                name: "link",
                tls: Box::new(move || {
                    let n = asked.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        told.changed();
                    }
                    Ok(ServiceTls {
                        alpns: vec![format!("link-{n}").into_bytes()],
                        certs: Arc::new(NoCert),
                        clients: None,
                    })
                }),
                tls_changes: Some(changes.clone()),
                limits: Box::new(|| DoorLimits::default().start),
            })
        };
        let e = entries(&[&link]);
        assert_eq!(connect(&e, &base), ["link-1"]);
        assert_eq!(connect(&e, &base), ["link-2"]);
        assert_eq!(connect(&e, &base), ["link-2"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_service_telling_no_changes_is_asked_for_each_connection() {
        let base = Base::default();
        let (asked, kept_asked) = (Arc::default(), Arc::default());
        let voice = service("voice", None, &asked);
        let link = service("link", Some(TlsChanges::new()), &kept_asked);
        let e = entries(&[&voice, &link]);
        assert_eq!(connect(&e, &base), ["voice-1", "link-1"]);
        assert_eq!(connect(&e, &base), ["voice-2", "link-1"]);
        assert_eq!(connect(&e, &base), ["voice-3", "link-1"]);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert_eq!(kept_asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_asking_is_not_kept() {
        let base = Base::default();
        let asked = Arc::new(AtomicU64::new(0));
        let link = {
            let asked = asked.clone();
            Arc::new(Service {
                site: None,
                name: "link",
                tls: Box::new(move || {
                    let n = asked.fetch_add(1, Ordering::SeqCst) + 1;
                    if n == 1 {
                        return Err(io::Error::other("not yet"));
                    }
                    Ok(ServiceTls {
                        alpns: vec![format!("link-{n}").into_bytes()],
                        certs: Arc::new(NoCert),
                        clients: None,
                    })
                }),
                tls_changes: Some(TlsChanges::new()),
                limits: Box::new(|| DoorLimits::default().start),
            })
        };
        let e = entries(&[&link]);
        assert!(server_config(&e, &DoorLimits::default(), &base, &Arc::default()).is_err());
        assert_eq!(connect(&e, &base), ["link-2"]);
        assert_eq!(connect(&e, &base), ["link-2"]);
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn services_added_replaced_and_removed_count_at_once() {
        let base = Base::default();
        let (a_asked, b_asked, a2_asked) = (Arc::default(), Arc::default(), Arc::default());
        let a = service("a", Some(TlsChanges::new()), &a_asked);
        let b = service("b", Some(TlsChanges::new()), &b_asked);
        assert_eq!(connect(&entries(&[&a]), &base), ["a-1"]);
        // Added: asked, in the services' order; the one kept stays kept.
        assert_eq!(connect(&entries(&[&a, &b]), &base), ["a-1", "b-1"]);
        assert_eq!(connect(&entries(&[&a, &b]), &base), ["a-1", "b-1"]);
        // Replaced (the same name, a new service): the new one asked, the old let go.
        let a2 = service("a", Some(TlsChanges::new()), &a2_asked);
        assert_eq!(connect(&entries(&[&b, &a2]), &base), ["b-1", "a-1"]);
        assert_eq!(a2_asked.load(Ordering::SeqCst), 1);
        assert!(
            !base
                .lock_ok()
                .tls
                .iter()
                .any(|k| Arc::ptr_eq(&k.service, &a))
        );
        // Removed: let go, and asked again if it comes back.
        assert_eq!(connect(&entries(&[&a2]), &base), ["a-1"]);
        assert_eq!(base.lock_ok().tls.len(), 1);
        assert_eq!(connect(&entries(&[&a2, &b]), &base), ["a-1", "b-2"]);
        assert_eq!(a_asked.load(Ordering::SeqCst), 1);
        assert_eq!(b_asked.load(Ordering::SeqCst), 2);
        assert_eq!(a2_asked.load(Ordering::SeqCst), 1);
    }

    /// A hello takes the service of the site it names with an ALPN it offers; one
    /// naming no site of the door's takes a service without a site, and none where
    /// every service is some site's.
    #[test]
    fn a_hello_takes_its_sites_service() {
        let tls = |alpn: &str| {
            Arc::new(ServiceTls {
                alpns: vec![alpn.as_bytes().to_vec()],
                certs: Arc::new(rustls::server::ResolvesServerCertUsingSni::new()),
                clients: None,
            })
        };
        let each = vec![tls("link"), tls("voice"), tls("link"), tls("link")];
        let names = vec![
            Some("a.site".to_owned()),
            Some("a.site".to_owned()),
            Some("b.site".to_owned()),
            None,
        ];
        let offer = |a: &str| vec![a.as_bytes().to_vec()];
        assert_eq!(
            choose(&each, &names, Some("a.site"), &offer("link")),
            Some(0)
        );
        assert_eq!(
            choose(&each, &names, Some("a.site"), &offer("voice")),
            Some(1)
        );
        assert_eq!(
            choose(&each, &names, Some("b.site"), &offer("link")),
            Some(2)
        );
        // A site without that service, a name of no site, no name: the one without a site.
        assert_eq!(choose(&each, &names, Some("b.site"), &offer("voice")), None);
        assert_eq!(
            choose(&each, &names, Some("c.site"), &offer("link")),
            Some(3)
        );
        assert_eq!(choose(&each, &names, None, &offer("link")), Some(3));
        // Every service some site's: an unknown name takes none.
        assert_eq!(
            choose(&each[..3], &names[..3], Some("c.site"), &offer("link")),
            None
        );
        assert_eq!(choose(&each[..3], &names[..3], None, &offer("link")), None);
    }

    /// A site's connections not yet signed in are counted to its limit, one more is
    /// turned away and counted, and a slot let go makes room; another site is not held
    /// up by it, nor its own other services.
    #[test]
    fn a_sites_rush_doesnt_use_up_the_door() {
        let sites: Arc<Mutex<Sites>> = Arc::default();
        let slot = |site: &str, service| site_slot(&sites, site, service, 2);
        let a: Vec<_> = (0..2).map(|_| slot("a", "voice").unwrap()).collect();
        assert!(slot("a", "voice").is_none());
        assert!(slot("a", "voice").is_none());
        let _b = slot("b", "voice").unwrap();
        let _machines = slot("a", "machine link").expect("its machines aren't held up");
        assert_eq!(sites.lock_ok().refused.get("a"), Some(&2));
        assert_eq!(sites.lock_ok().refused.get("b"), None);
        drop(a);
        let of = ("a".to_owned(), "voice");
        assert!(!sites.lock_ok().busy.contains_key(&of));
        assert!(slot("a", "voice").is_some());
    }
}
