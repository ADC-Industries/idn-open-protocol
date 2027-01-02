//! Any DNS-SD service on mDNS, for protocols beside IDN/NDI's own (`_ndi._tcp`, which
//! [`super::responder`] announces): instances "NAME" of `SERVICE` at a TCP port of this
//! machine, announced until dropped, and found by asking. Open Media Transport's sources
//! (`_omt._tcp`, `idn-omt`) use it. Both run on the shared responder engine
//! (`super::engine`).

use super::dns::{self, Name, RData, TYPE_PTR};
use super::engine::{
    Config, Engine, Entry, Interfaces, Located, Pick, Rules, Ttls, locate, query_datagram,
};
use super::{MDNS_GROUP, MDNS_PORT};
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

/// An instance found on the network.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Its instance name ("STUDIO (Program)").
    pub instance: String,
    /// Where it listens.
    pub addr: Ipv4Addr,
    /// Its port.
    pub port: u16,
    /// Its TXT strings (`key=value`).
    pub txt: Vec<String>,
}

/// One instance announced: its name ("STUDIO (Program)"), port and TXT strings (none:
/// one empty string, as DNS-SD has it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// Its name, one DNS label whatever it holds.
    pub name: String,
    /// The TCP port it listens on.
    pub port: u16,
    /// Its TXT strings.
    pub txt: Vec<Vec<u8>>,
}

/// The service's labels ("_omt._tcp.local" → `_omt`, `_tcp`, `local`).
fn labels(service: &str) -> Name {
    dns::name(service)
}

/// The instance `i` of the service `service` (its labels).
fn entry(service: &Name, i: Instance) -> Entry {
    Entry {
        service: service.clone(),
        instance: i.name,
        port: i.port,
        txt: i.txt,
        ttl: Ttls::STANDARD,
    }
}

/// Everything is announced again this often, besides the announcements of a change.
const REANNOUNCE_EVERY: Duration = Duration::from_secs(60);

/// Its responder thread's name (at most 15 characters: Linux cuts a longer one, and
/// `idn-service-mdns` was never found by name).
const THREAD: &str = "idn-svc-mdns";

/// Announces instances of a service until dropped (a goodbye then withdraws them).
pub struct ServiceAnnouncer {
    /// The service type's labels.
    service: Name,
    /// The host label the SRV records name (this machine's name, lower case).
    host: String,
    engine: Engine,
}

impl ServiceAnnouncer {
    /// Starts announcing nothing yet of `service` ("_omt._tcp.local") on every
    /// multicast-capable interface, answering queries for it. An instance is announced
    /// three times a second apart (RFC 6762 §8.3) when it comes or changes, and all of
    /// them again a minute after the last of those, then every minute; any change and a
    /// new interface announce all of them again, as it always did. Queries are answered
    /// as the NDI sources answer them (`Rules::SOURCES`). The host's address record is
    /// shared with the system's own responder, which owns the machine's name too.
    pub fn start(service: &str) -> io::Result<Self> {
        let host = super::hostname().to_lowercase();
        let engine = Engine::start(
            Config {
                interfaces: Interfaces::All { main: None },
                shared_host: true,
                repeats: 3,
                reannounce: Some(REANNOUNCE_EVERY),
                rules: Rules::SOURCES,
                // As it always heard: every group the host joined.
                own_groups_only: false,
                refresh_all: true,
                thread_name: THREAD.into(),
            },
            host.clone(),
            Vec::new(),
        )?;
        Ok(ServiceAnnouncer {
            service: labels(service),
            host,
            engine,
        })
    }

    /// The instances announced from now on: (name, port), no TXT. Ones taken away are
    /// withdrawn.
    pub fn set(&self, list: Vec<(String, u16)>) {
        self.set_instances(
            list.into_iter()
                .map(|(name, port)| Instance {
                    name,
                    port,
                    txt: Vec::new(),
                })
                .collect(),
        );
    }

    /// The instances announced from now on, with their TXT. Ones taken away are withdrawn
    /// (a goodbye); one whose port or TXT changed isn't withdrawn; all are announced again.
    pub fn set_instances(&self, list: Vec<Instance>) {
        let entries = list.into_iter().map(|i| entry(&self.service, i)).collect();
        self.engine.set(entries, self.host.clone());
    }
}

/// When [`find`] asks, from its start: more than once, as one lost multicast packet (common on
/// Wi-Fi) left nothing found.
const ASK_AT: [Duration; 3] = [
    Duration::ZERO,
    Duration::from_millis(250),
    Duration::from_secs(1),
];

/// Whether [`find`], which has asked `asked` times, asks again `since` its start.
fn ask_due(asked: usize, since: Duration) -> bool {
    ASK_AT.get(asked).is_some_and(|at| since >= *at)
}

/// The instances of `service` that answer within `timeout`.
pub fn find(service: &str, timeout: Duration) -> Vec<Found> {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return Vec::new();
    };
    let _ = sock.set_read_timeout(Some(Duration::from_millis(100)));
    let svc = labels(service);
    let q = query_datagram(&[(svc.clone(), TYPE_PTR)], &[], false);
    let interfaces = super::ifaces::ipv4_multicast_interfaces();
    let start = Instant::now();
    let end = start + timeout;
    let mut asked = 0;
    let mut found: Vec<Found> = Vec::new();
    let mut buf = [0u8; 9000];
    while Instant::now() < end {
        if ask_due(asked, start.elapsed()) {
            asked += 1;
            for i in &interfaces {
                let _ = socket2::SockRef::from(&sock).set_multicast_if_v4(&i.addr);
                let _ = sock.send_to(&q, SocketAddrV4::new(MDNS_GROUP, MDNS_PORT));
            }
        }
        let Ok((n, _)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let Some(m) = dns::parse(&buf[..n]) else {
            continue;
        };
        if !m.is_response() {
            continue;
        }
        let instances: Vec<Name> = m
            .records
            .iter()
            .filter(|r| dns::name_eq(&r.name, &svc) && r.ttl > 0)
            .filter_map(|r| match &r.data {
                RData::Ptr(p) => Some(p.clone()),
                _ => None,
            })
            .collect();
        for inst in instances {
            // Its SRV, its target's address and its TXT, read by the lookup engine as
            // `Pick::SERVICES` says (an address record needed: the sender isn't used).
            let Some(Located {
                ip: addr,
                port,
                txt,
            }) = locate(&m, &inst, Ipv4Addr::UNSPECIFIED, &Pick::SERVICES)
            else {
                continue;
            };
            let instance = inst.first().cloned().unwrap_or_default();
            // (At most 64: forged answers grew the list, and its look-ups, without end
            // while the browse ran.)
            // One per name and TXT: two Site Managers on hosts of one name (another
            // site's CA) both found.
            if found.len() < 64 && !found.iter().any(|f| f.instance == instance && f.txt == txt) {
                found.push(Found {
                    instance,
                    addr,
                    port,
                    txt,
                });
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::super::engine::Host;
    use super::*;

    /// A search asks at once, again after 250 ms and after 1 s, and then no more.
    #[test]
    fn a_search_asks_three_times() {
        let mut asked = Vec::new();
        for ms in (0..3000).step_by(50) {
            if ask_due(asked.len(), Duration::from_millis(ms)) {
                asked.push(ms);
            }
        }
        assert_eq!(asked, [0, 250, 1000]);
    }

    /// CPU ticks (user + system) of this process's threads named `name`, from /proc.
    #[cfg(target_os = "linux")]
    fn thread_ticks(name: &str) -> Option<u64> {
        let mut total = None;
        for t in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
            let comm = std::fs::read_to_string(t.path().join("comm")).unwrap_or_default();
            if comm.trim_end() != name {
                continue;
            }
            let stat = std::fs::read_to_string(t.path().join("stat")).ok()?;
            // After the ")" that ends the name: fields 3 on; utime and stime are 14 and 15.
            let rest = stat.rsplit_once(") ")?.1;
            let f: Vec<&str> = rest.split_whitespace().collect();
            let (u, s): (u64, u64) = (f.get(11)?.parse().ok()?, f.get(12)?.parse().ok()?);
            *total.get_or_insert(0) += u + s;
        }
        total
    }

    /// An announcer with nothing to answer waits in its socket rather than spinning a core
    /// (Beta18 lab: an idle Node used 100 % of one).
    #[cfg(target_os = "linux")]
    #[test]
    fn an_idle_announcer_sleeps() {
        let Ok(a) = ServiceAnnouncer::start("_idn-idle-test._tcp.local") else {
            idn_common::testing::skip("network", "no mDNS socket here");
            return;
        };
        a.set(vec![("Idle test".into(), 9)]);
        std::thread::sleep(Duration::from_millis(300));
        // Found by its name, or the test checks nothing (a name over 15 characters is cut).
        assert!(THREAD.len() <= 15);
        let before = thread_ticks(THREAD).expect("the responder's thread, by its name");
        std::thread::sleep(Duration::from_secs(2));
        let after = thread_ticks(THREAD).expect("the responder's thread, by its name");
        // Spinning was about 200 ticks (two seconds of a core at 100 Hz); waiting, ~0.
        let used = after.saturating_sub(before);
        assert!(used < 40, "{used} ticks in 2 s");
    }

    #[test]
    fn records_hold_each_instance_as_one_label() {
        let host = Host {
            label: "studio".into(),
            shared: true,
        };
        let e = entry(
            &labels("_omt._tcp.local"),
            Instance {
                name: "STUDIO (Program 1.5)".into(),
                port: 6400,
                txt: Vec::new(),
            },
        );
        let mut r = e.records(&host.name(), false);
        r.extend(host.record(Ipv4Addr::new(10, 0, 0, 5), false));
        let msg = dns::encode_response(0, &r, &[]);
        let m = dns::parse(&msg).unwrap();
        let ptr = m
            .records
            .iter()
            .find_map(|r| match &r.data {
                RData::Ptr(p) => Some(p.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(ptr[0], "STUDIO (Program 1.5)");
        assert!(
            m.records
                .iter()
                .any(|r| matches!(r.data, RData::Srv { port: 6400, .. }))
        );
        assert!(
            m.records
                .iter()
                .any(|r| r.data == RData::A(Ipv4Addr::new(10, 0, 0, 5)))
        );
    }
}
