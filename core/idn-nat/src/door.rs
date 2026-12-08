//! The door: a site's one internet-facing UDP port (idn-nat.md §NAT.6). One socket
//! ([`SharedUdp`]: QUIC, STUN answers, punching), one QUIC endpoint, and services told
//! apart by ALPN, each with its own certificate and its own check of the client's.
//!
//! A service is added with [`Door::add`]: its ALPNs, a function giving its TLS pieces for
//! each connection (a certificate resolver, and a client-certificate verifier or none), and
//! the QUIC limits it wants once the connection is known to be its own. Connections whose
//! handshake finished arrive on the receiver [`Door::add`] returns.
//!
//! What every connection goes through, whatever its service:
//! - an address proven first (a Retry), so a forged source costs one packet;
//! - at most [`DoorLimits::handshakes`] connections being set up at once, and
//!   [`DoorLimits::handshakes_per_address`] from one address (an IPv6 address counted by
//!   its /64: one host has a whole /64 to pick from), each counted until its service drops
//!   the [`Arrival::counted`] (at once for mutual TLS, after sign-in for others);
//! - the handshake within [`DoorLimits::handshake_timeout`];
//! - strict QUIC limits until its ALPN is known ([`DoorLimits::start`]), then the
//!   service's own ([`Service::limits`]).

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use idn_common::sync::LockOk;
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
    /// Its TLS, asked for each connection (a changed certificate counts from the next).
    pub tls: Box<dyn Fn() -> io::Result<ServiceTls> + Send + Sync>,
    /// Its limits, asked once the connection is its own.
    pub limits: Box<dyn Fn() -> Limits + Send + Sync>,
}

/// The door's own settings.
#[derive(Debug, Clone, Copy)]
pub struct DoorLimits {
    /// Connections being set up (or not yet signed in) at once, in all.
    pub handshakes: usize,
    /// ... and from one address (IPv6: one /64).
    pub handshakes_per_address: usize,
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

/// One connection counted against the door's limits (see [`Arrival::counted`]): the
/// shared per-address counter's slot (an IPv6 address counted by its /64).
pub type Counted = idn_open_protocol::web::limits::ConnSlot;

/// What one address is counted as (the shared rule).
pub use idn_open_protocol::web::limits::address_key;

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
    /// The last QUIC config made: its retry-token key stays for the door's life.
    base: Base,
}

/// The door's QUIC config as last made (`None` before the first service).
type Base = Arc<Mutex<Option<quinn::ServerConfig>>>;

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
        tokio::spawn(accepting(
            endpoint.clone(),
            services.clone(),
            limits,
            base.clone(),
        ));
        Ok(Door {
            endpoint,
            socket,
            services,
            limits,
            base,
        })
    }

    /// Adds a service; its connections arrive on the receiver (dropped: refused again).
    pub fn add(&self, service: Service) -> mpsc::Receiver<Arrival> {
        let (tx, rx) = mpsc::channel(64);
        let entries: Vec<(Arc<Service>, mpsc::Sender<Arrival>)> = {
            let mut s = self.services.lock_ok();
            s.retain(|e| e.service.name != service.name);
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
        match server_config(&entries, &self.limits, &self.base) {
            Ok((c, _)) => self.endpoint.set_server_config(Some(c)),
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
}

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
    base: Base,
) {
    let busy =
        idn_open_protocol::web::limits::ConnSlots::new(l.handshakes, l.handshakes_per_address);
    while let Some(incoming) = ep.accept().await {
        if !incoming.remote_address_validated() && incoming.may_retry() {
            let _ = incoming.retry();
            continue;
        }
        let Some(counted) = busy.take(incoming.remote_address().ip()) else {
            incoming.refuse();
            continue;
        };
        let entries: Vec<(Arc<Service>, mpsc::Sender<Arrival>)> = services
            .lock_ok()
            .iter()
            .filter(|e| !e.tx.is_closed())
            .map(|e| (e.service.clone(), e.tx.clone()))
            .collect();
        let (cfg, offered) = match server_config(&entries, &l, &base) {
            Ok(c) => c,
            Err(e) => {
                idn_common::log::log(&format!("door: {e}"));
                incoming.refuse();
                continue;
            }
        };
        tokio::spawn(async move {
            let peer = incoming.remote_address();
            let r = async {
                let connecting = incoming
                    .accept_with(Arc::new(cfg))
                    .map_err(io::Error::other)?;
                tokio::time::timeout(l.handshake_timeout, connecting)
                    .await
                    .map_err(|_| io::Error::other("handshake took too long"))?
                    .map_err(io::Error::other)
            }
            .await;
            let conn = match r {
                Ok(c) => c,
                Err(e) => {
                    idn_common::log::log(&format!("door: from {peer}: {e}"));
                    return;
                }
            };
            let alpn = conn
                .handshake_data()
                .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                .and_then(|d| d.protocol)
                .unwrap_or_default();
            let Some((service, tx)) = offered
                .iter()
                .find(|(_, alpns)| alpns.contains(&alpn))
                .and_then(|(i, _)| entries.get(*i).cloned())
            else {
                conn.close(0x10u32.into(), b"no service named");
                return;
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

/// One connection's QUIC config: every live service's TLS behind one resolver and one
/// verifier that follow the ALPN the client chose; and which service offered which ALPNs.
fn server_config(
    entries: &[(Arc<Service>, mpsc::Sender<Arrival>)],
    l: &DoorLimits,
    base: &Base,
) -> io::Result<(quinn::ServerConfig, Offered)> {
    let mut tls_each = Vec::new();
    let mut offered = Vec::new();
    for (i, (s, _)) in entries.iter().enumerate() {
        match (s.tls)() {
            Ok(t) => {
                offered.push((i, t.alpns.clone()));
                tls_each.push(t);
            }
            Err(e) => idn_common::log::log(&format!("door: {}: {e}", s.name)),
        }
    }
    if tls_each.is_empty() {
        return Err(io::Error::other("no service open"));
    }
    // The longest idle timeout any open service asks for, the door's at least.
    let idle = entries
        .iter()
        .filter_map(|(s, _)| (s.limits)().idle_timeout)
        .fold(l.idle_timeout, Duration::max);
    let chosen: Arc<Mutex<Option<usize>>> = Arc::default();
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
        .with_cert_resolver(Arc::new(Certs { each, chosen }));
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
    let mut c = match kept.as_ref() {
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
    *kept = Some(c.clone());
    Ok((c, offered))
}

/// The services' certificates: the first service with an ALPN the client offers chooses
/// (the same service rustls takes the ALPN of: the list is in service order).
#[derive(Debug)]
struct Certs {
    each: Arc<Vec<ServiceTls>>,
    chosen: Arc<Mutex<Option<usize>>>,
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
        let i = self
            .each
            .iter()
            .position(|t| t.alpns.iter().any(|a| theirs.contains(a)));
        *self.chosen.lock_ok() = i;
        // No service in common: answer with the first one's certificate anyway, so that
        // rustls's ALPN check ends the handshake (no_application_protocol), not a
        // certificate error.
        self.each[i.unwrap_or(0)].certs.resolve(hello)
    }
}

/// The client check of the service chosen; none for a service that asks none.
#[derive(Debug)]
struct Clients {
    each: Arc<Vec<ServiceTls>>,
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
    use std::net::IpAddr;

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

    #[test]
    fn the_counts_hold_per_address_and_in_all() {
        let l = DoorLimits {
            handshakes: 3,
            handshakes_per_address: 2,
            ..Default::default()
        };
        let busy =
            idn_open_protocol::web::limits::ConnSlots::new(l.handshakes, l.handshakes_per_address);
        let x: IpAddr = "2001:db8::1".parse().unwrap();
        let y: IpAddr = "2001:db8::2".parse().unwrap();
        let a = busy.take(x).unwrap();
        let _b = busy.take(y).unwrap();
        assert!(busy.take(x).is_none(), "same /64");
        let z: IpAddr = "192.0.2.1".parse().unwrap();
        let _c = busy.take(z).unwrap();
        assert!(busy.take("192.0.2.2".parse().unwrap()).is_none(), "full");
        drop(a);
        assert!(busy.take("192.0.2.2".parse().unwrap()).is_some());
    }
}
