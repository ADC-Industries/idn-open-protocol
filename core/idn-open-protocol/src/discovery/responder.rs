//! mDNS responder that publishes NDI sources (spec §5.1.2) and a host listing server
//! (§5.2), on the shared responder engine (`super::engine`).

use super::dns::name;
use super::engine::{Config, Engine, Entry, Interfaces, Rules, Ttls};
use super::{MDNS_GROUP, SERVICE};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A source to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// Full NDI name, `HOST (source name)`.
    pub name: String,
    pub port: u16,
    pub groups: Vec<String>,
    pub routing: bool,
    /// IDN extension list for the discovery hint (§E.2.2); `None` for plain NDI sources.
    pub idn_ext: Option<String>,
}

/// Host details for the A and SRV records.
#[derive(Debug, Clone)]
pub struct HostInfo {
    /// mDNS host name without `.local`.
    pub host: String,
    /// The address published (with [`all_interfaces`](HostInfo::all_interfaces): the
    /// main one, used where no interface applies).
    pub addr: Ipv4Addr,
    pub listing_port: u16,
    /// Publish on every multicast-capable interface, each with its own address (a server
    /// on a church LAN and a dedicated video network is found on both). Set by
    /// [`HostInfo::local`] when no interface is given; otherwise only `addr`'s.
    pub all_interfaces: bool,
}

impl HostInfo {
    /// This machine's host name and the address of the interface that routes to the
    /// mDNS group (or `interface`, if given).
    pub fn local(interface: Option<Ipv4Addr>) -> io::Result<Self> {
        // Kept in the case the system has it (mDNS host names are case-insensitive).
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| super::hostname().to_lowercase());
        // Prefer the interface that routes to the mDNS group; without such a route, the
        // first multicast-capable interface.
        let routed = || -> io::Result<Ipv4Addr> {
            idn_common::net::local_v4_towards(MDNS_GROUP)
                .ok_or_else(|| io::Error::other("no IPv4 route"))
        };
        let addr = match interface {
            Some(a) => a,
            None => match routed() {
                Ok(a) => a,
                Err(_) => super::ifaces::ipv4_multicast_interfaces()
                    .first()
                    .map(|i| i.addr)
                    .ok_or_else(|| {
                        io::Error::other("no multicast-capable IPv4 interface; use --iface")
                    })?,
            },
        };
        Ok(HostInfo {
            host,
            addr,
            listing_port: super::LISTING_PORT,
            all_interfaces: interface.is_none(),
        })
    }
}

/// The instance of a source: its TXT the groups, the listing port, routing and the IDN
/// hint (§5.1.2).
fn entry(host: &HostInfo, s: &Published) -> Entry {
    let mut txt = vec![
        format!("groups={}", s.groups.join(",")).into_bytes(),
        format!("discovery={}", host.listing_port).into_bytes(),
    ];
    if s.routing {
        txt.push(b"routing".to_vec());
    }
    if let Some(l) = &s.idn_ext {
        txt.push(crate::ext::hint(l).into_bytes());
    }
    Entry {
        service: name(SERVICE),
        instance: s.name.clone(),
        port: s.port,
        txt,
        ttl: Ttls::STANDARD,
    }
}

/// The instances of `sources`.
fn entries(host: &HostInfo, sources: &[Published]) -> Vec<Entry> {
    sources.iter().map(|s| entry(host, s)).collect()
}

/// The first wait before a listing port held by another program is tried again, and the
/// longest.
const BIND_AGAIN: Duration = Duration::from_secs(2);
const BIND_AGAIN_MOST: Duration = Duration::from_secs(30);

/// Listing-port connections kept open at once; the oldest is closed beyond that.
const MAX_LISTING_OPEN: usize = 64;

/// Publishes sources on mDNS and serves the listing port until dropped. The host's
/// address record is usually also owned by the system's mDNS responder, so it is
/// published as a shared record (no cache-flush bit, which would evict the host's other
/// addresses) and never withdrawn by a goodbye.
pub struct Responder {
    /// Goodbyes on SIGINT/SIGTERM (§5.1.2), when `shutdown::install` is in effect.
    _on_signal: crate::shutdown::Registration,
    _listing: Option<Listing>,
    /// Answers and announces; when dropped, goodbyes (TTL 0) for the NDI records only.
    engine: Engine,
    sources: Arc<Mutex<Vec<Published>>>,
    host: HostInfo,
}

impl Responder {
    /// Starts publishing: announced twice, one second apart (RFC 6762 §8.3), and queries
    /// answered. `serve_listing` also listens on `host.listing_port` (§5.2).
    pub fn start(host: HostInfo, sources: Vec<Published>, serve_listing: bool) -> io::Result<Self> {
        let interfaces = if host.all_interfaces {
            Interfaces::All {
                main: Some(host.addr),
            }
        } else {
            Interfaces::One(host.addr)
        };
        let engine = Engine::start(
            Config {
                interfaces,
                shared_host: true,
                repeats: 2,
                reannounce: None,
                rules: Rules::SOURCES,
                // As it always heard: every group the host joined (see the field).
                own_groups_only: false,
                refresh_all: false,
                thread_name: "idn-ndi-mdns".into(),
            },
            host.host.clone(),
            entries(&host, &sources),
        )?;
        let sources = Arc::new(Mutex::new(sources));
        let listing = serve_listing.then(|| Listing::start(host.listing_port, sources.clone()));
        let on_signal = crate::shutdown::register(engine.goodbye_hook());
        Ok(Responder {
            _on_signal: on_signal,
            _listing: listing,
            engine,
            sources,
            host,
        })
    }

    /// Publishes another source: announced now and again after one second (RFC 6762
    /// §8.3). A source with the same name is replaced (its records flush the old); the
    /// same source added again is announced again, as it always was.
    pub fn add(&self, p: Published) {
        let mut src = self.sources.lock_ok();
        src.retain(|x| x.name != p.name);
        let key = entry(&self.host, &p).key();
        src.push(p);
        // Given while the list is held: two changes at once reach the engine in order.
        self.engine
            .set(entries(&self.host, &src), self.host.host.clone());
        // (A new or changed one is announced by `set` already: the two are one.)
        self.engine.announce(vec![key]);
    }

    /// Withdraws the source `name` published on `port`, with goodbye records (TTL 0) for
    /// it only (a newer source of the same name on another port, as in make-before-break
    /// reconfiguration, stays).
    pub fn remove(&self, name: &str, port: u16) {
        let mut src = self.sources.lock_ok();
        let before = src.len();
        src.retain(|x| !(x.name == name && x.port == port));
        if src.len() != before {
            self.engine
                .set(entries(&self.host, &src), self.host.host.clone());
        }
    }

    pub fn host(&self) -> &HostInfo {
        &self.host
    }
}

/// Serves the host listing port (§5.2) until dropped: every connection gets the
/// document for `sources` (shared with whoever publishes them). Independent of mDNS,
/// because NDI tools configured with this host's address use this port instead of it.
pub struct Listing {
    sources: Arc<Mutex<Vec<Published>>>,
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
}

impl Listing {
    /// Where another NDI process on this host holds the port already (§5.2 says every
    /// process listens; only one can), that process lists its sources and this one goes
    /// without, which is logged, not an error; the port is tried again until it is free.
    /// (Tried once, a port let go later was served by nobody.)
    pub fn start(port: u16, sources: Arc<Mutex<Vec<Published>>>) -> Self {
        let bind = move || {
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
                .and_then(|l| l.set_nonblocking(true).map(|_| l))
        };
        let mut bound = match bind() {
            Ok(l) => Some(l),
            Err(e) => {
                crate::log::log(&format!(
                    "listing port {port} held by another program on this host ({e}): this \
                     program's sources are found by mDNS and Discovery Servers, not by that \
                     port until it is free"
                ));
                None
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let (stop, sources) = (stop.clone(), sources.clone());
            std::thread::spawn(move || {
                let mut pace = Backoff::new(BIND_AGAIN, BIND_AGAIN_MOST);
                let listener = loop {
                    if let Some(l) = bound.take() {
                        break l;
                    }
                    if super::ds::sleep_or_stop(&stop, pace.next()) {
                        return;
                    }
                    bound = bind().ok();
                    if bound.is_some() {
                        crate::log::log(&format!("listing port {port} is free now: served here"));
                    }
                };
                // Connections are kept open after sending the list, as NDI hosts do, until
                // the peer closes them (checked every second), at most MAX_LISTING_OPEN.
                let mut open: std::collections::VecDeque<std::net::TcpStream> = Default::default();
                let mut swept = std::time::Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    if let Some((mut c, _)) = idn_common::net::accept_or_wait(&listener) {
                        let doc = listing_document(&sources.lock_ok());
                        // A peer that doesn't read must not hold up the others.
                        let _ = c.set_write_timeout(Some(Duration::from_secs(1)));
                        let sent = c.write_all(doc.as_bytes()).and_then(|_| c.write_all(&[0]));
                        if sent.is_ok() && c.set_nonblocking(true).is_ok() {
                            if open.len() >= MAX_LISTING_OPEN {
                                open.pop_front();
                            }
                            open.push_back(c);
                        }
                    }
                    if swept.elapsed() >= Duration::from_secs(1) {
                        swept = std::time::Instant::now();
                        let mut b = [0u8; 512];
                        // Closed (or failed): forget it. Anything a peer sends is ignored.
                        open.retain_mut(|c| match std::io::Read::read(c, &mut b) {
                            Ok(0) => false,
                            Ok(_) => true,
                            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
                        });
                    }
                }
            })
        };
        Listing {
            sources,
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
        }
    }

    /// Lists `p` (replacing a source of the same name).
    pub fn add(&self, p: Published) {
        let mut src = self.sources.lock_ok();
        src.retain(|x| x.name != p.name);
        src.push(p);
    }

    pub fn remove(&self, name: &str, port: u16) {
        self.sources
            .lock_ok()
            .retain(|x| !(x.name == name && x.port == port));
    }
}

/// The §5.2 listing document (without its NUL).
pub fn listing_document(sources: &[Published]) -> String {
    use crate::control::escape_attr;
    let mut s = String::from("<ndi><services>");
    for p in sources {
        s += &format!(
            "<service name=\"{}\" port=\"{}\"><groups>",
            escape_attr(&p.name),
            p.port
        );
        for g in &p.groups {
            s += &format!("<group>{}</group>", escape_attr(g));
        }
        s += "</groups></service>";
    }
    s + "</services></ndi>"
}

#[cfg(test)]
mod tests {
    use super::super::dns::{self, RData, Record, TYPE_PTR, TYPE_SRV, TYPE_TXT, name_eq};
    use super::super::engine::{Host, HostPlace, PACKET_MOST, announcement};
    use super::*;

    /// A listing port another program holds at the start is served once it is let go, with
    /// the sources added meanwhile.
    #[test]
    fn a_held_listing_port_is_taken_once_free() {
        let held = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let listing = Listing::start(port, Default::default());
        listing.add(Published {
            name: "HOST (Late)".into(),
            port: 5961,
            groups: vec!["public".into()],
            routing: false,
            idn_ext: None,
        });
        drop(held);
        let mut doc = Vec::new();
        idn_common::testing::wait_for("the listing", Duration::from_secs(20), || {
            let Ok(mut c) = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else {
                return false;
            };
            c.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut b = [0u8; 4096];
            let n = std::io::Read::read(&mut c, &mut b).unwrap_or(0);
            doc = b[..n].to_vec();
            n > 0
        });
        let doc = String::from_utf8_lossy(&doc);
        assert!(doc.contains("HOST (Late)"), "{doc}");
    }

    #[test]
    fn many_sources_are_split_into_packets_that_fit_the_mtu() {
        let host = HostInfo {
            host: "church-server".into(),
            addr: Ipv4Addr::new(10, 0, 0, 5),
            listing_port: 5960,
            all_interfaces: false,
        };
        let sources: Vec<Published> = (0..40)
            .map(|i| Published {
                name: format!("CHURCH-SERVER (Stage display number {i} for the band)"),
                port: 5961 + i,
                groups: vec!["public".into()],
                routing: false,
                idn_ext: Some("resume/1 stats/1 audio-f32/1 color/1 channels/1".into()),
            })
            .collect();
        let h = Host {
            label: host.host.clone(),
            shared: true,
        };
        let groups: Vec<Vec<Record>> = entries(&host, &sources)
            .iter()
            .map(|e| e.records(&h.name(), false))
            .collect();
        let a = h.record(host.addr, false).unwrap();
        // Shared: no cache-flush bit, and no goodbye for it.
        assert_eq!(a.class, dns::CLASS_IN);
        assert!(h.record(host.addr, true).is_none());
        let pkts = announcement(&groups, Some(&a), Rules::SOURCES.host);
        assert_eq!(Rules::SOURCES.host, HostPlace::Every);
        assert!(pkts.len() > 5);
        let mut seen = 0;
        for p in &pkts {
            assert!(p.len() <= PACKET_MOST, "{}", p.len());
            let m = dns::parse(p).unwrap();
            assert!(
                m.records.iter().any(|r| r.data == RData::A(host.addr)),
                "A in every packet"
            );
            // Each source's PTR, SRV and TXT travel together.
            for r in m.records.iter().filter(|r| r.rtype == TYPE_PTR) {
                let RData::Ptr(inst) = &r.data else {
                    unreachable!()
                };
                assert!(
                    m.records
                        .iter()
                        .any(|x| x.rtype == TYPE_SRV && name_eq(&x.name, inst))
                );
                assert!(
                    m.records
                        .iter()
                        .any(|x| x.rtype == TYPE_TXT && name_eq(&x.name, inst))
                );
                seen += 1;
            }
        }
        assert_eq!(seen, 40);
    }
}
