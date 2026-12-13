//! The lookup side (the querier) the engine's users share: the queries they send and
//! reading where an instance is from one answer. The socket a lookup asks from is in `net`
//! ([`asking_socket`](super::asking_socket)), with the responder's.
//!
//! What differs between the users is in [`Ask`] (how they ask) and [`Pick`] (how they read
//! one answer), each user set to what it did before the lookups were shared: the NDI
//! sources' browser (`discovery::mdns`), the DNS-SD services' `find`
//! (`discovery::service`) and the network-audio device's lookups (`idn-aoip-device`'s
//! `mdns`). What is not shared, because the users do it differently in kind: the
//! sources' record cache across answers (`discovery::mdns::Cache`), each user's asking
//! loop and pace, and the device's group check.

use crate::discovery::dns::{self, Message, Name, RData, Record};
use std::net::Ipv4Addr;

/// How a lookup asks: the questions' QU bit, how many go in one datagram, and the
/// socket asked from ([`asking_socket`](super::asking_socket)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ask {
    /// The questions ask for a unicast reply (the QU bit, RFC 6762 §5.4).
    pub unicast: bool,
    /// Questions in one datagram, at most.
    pub per_packet: usize,
    /// The socket is bound to the interface's own address (else to any address).
    pub bind_iface: bool,
    /// The socket has a 1 MiB receive buffer, multicast TTL 255 (RFC 6762 §11) and never
    /// waits in a read; else the system's defaults (a multicast TTL of 1), reads waiting.
    pub tuned: bool,
}

impl Ask {
    /// The NDI sources' browser: no QU bit, 16 questions a datagram, from a tuned socket on
    /// any address.
    pub const SOURCES: Ask = Ask {
        unicast: false,
        per_packet: 16,
        bind_iface: false,
        tuned: true,
    };
    /// The device's lookups (an instance's SRV and TXT, a multicast group's holder): the
    /// QU bit, ten questions a datagram (five instances' SRV and TXT), from a plain socket
    /// bound to the interface's address. (Its browse asks without the QU bit, with known
    /// answers, from the responder's socket.)
    pub const DEVICE: Ask = Ask {
        unicast: true,
        per_packet: 10,
        bind_iface: true,
        tuned: false,
    };
}

/// One query: `questions` (class IN, with the QU bit if `unicast`), `known` in its answer
/// section (known answers, RFC 6762 §7.1), id and flags 0.
pub fn query_datagram(questions: &[(Name, u16)], known: &[Record], unicast: bool) -> Vec<u8> {
    if known.is_empty() {
        return dns::encode_query(0, questions, unicast);
    }
    let class = dns::CLASS_IN | if unicast { dns::CLASS_TOP_BIT } else { 0 };
    let q: Vec<(Name, u16, u16)> = questions
        .iter()
        .map(|(n, t)| (n.clone(), *t, class))
        .collect();
    let mut out = dns::encode_response_with_questions(0, &q, known, &[]);
    // A query: flags 0.
    out[2] = 0;
    out[3] = 0;
    out
}

/// `questions` asked as `ask` says: [`Ask::per_packet`] a datagram, in order, no known
/// answers.
pub fn query_datagrams(questions: &[(Name, u16)], ask: &Ask) -> Vec<Vec<u8>> {
    questions
        .chunks(ask.per_packet.max(1))
        .map(|c| query_datagram(c, &[], ask.unicast))
        .collect()
}

/// How an instance's records are read from one answer ([`locate`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pick {
    /// The instance's SRV and TXT records with TTL 0 (goodbyes) are passed over.
    pub skip_goodbyes: bool,
    /// Of several SRV (or TXT) records for the instance, the last is taken; else the first.
    pub last: bool,
    /// Without an address record for the SRV's target, the sender's address is taken;
    /// else the instance isn't located.
    pub sender_address: bool,
    /// Empty TXT strings are left out.
    pub drop_empty_txt: bool,
}

impl Pick {
    /// The device's lookups and browse: goodbyes passed over, the last record taken, the
    /// sender's address when no address record came, TXT strings as they are.
    pub const DEVICE: Pick = Pick {
        skip_goodbyes: true,
        last: true,
        sender_address: true,
        drop_empty_txt: false,
    };
    /// The DNS-SD services' `find`: any TTL, the first record taken, an address record
    /// needed, empty TXT strings left out.
    pub const SERVICES: Pick = Pick {
        skip_goodbyes: false,
        last: false,
        sender_address: false,
        drop_empty_txt: true,
    };
}

/// Where one answer says an instance is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    /// Its SRV target's address (or the sender's: [`Pick::sender_address`]).
    pub ip: Ipv4Addr,
    /// Its SRV's port.
    pub port: u16,
    /// Its TXT strings (none without a TXT record).
    pub txt: Vec<String>,
}

/// The records of `m` named `instance`, goodbyes left out if `skip_goodbyes`.
fn of_instance<'a>(
    m: &'a Message,
    instance: &'a [String],
    skip_goodbyes: bool,
) -> impl Iterator<Item = &'a Record> + 'a {
    m.records
        .iter()
        .filter(move |r| dns::name_eq(&r.name, instance) && !(skip_goodbyes && r.ttl == 0))
}

/// The first or (`last`) the last of `it`.
fn first_or_last<T>(mut it: impl Iterator<Item = T>, last: bool) -> Option<T> {
    if last { it.last() } else { it.next() }
}

/// Where the answer `m`, sent from `from`, says `instance` is: its SRV, its TXT and its
/// target's address record (of any TTL), read as `pick` says. `None` without an SRV (or,
/// unless [`Pick::sender_address`], without the address).
pub fn locate(m: &Message, instance: &[String], from: Ipv4Addr, pick: &Pick) -> Option<Located> {
    let (port, target) = first_or_last(
        of_instance(m, instance, pick.skip_goodbyes).filter_map(|r| match &r.data {
            RData::Srv { port, target, .. } => Some((*port, target)),
            _ => None,
        }),
        pick.last,
    )?;
    let txt = first_or_last(
        of_instance(m, instance, pick.skip_goodbyes).filter_map(|r| match &r.data {
            RData::Txt(t) => Some(t),
            _ => None,
        }),
        pick.last,
    );
    let ip = match m.records.iter().find_map(|r| match r.data {
        RData::A(a) if dns::name_eq(&r.name, target) => Some(a),
        _ => None,
    }) {
        Some(a) => a,
        None if pick.sender_address => from,
        None => return None,
    };
    let txt: Vec<String> = txt
        .map(|t| {
            t.iter()
                .filter(|s| !(pick.drop_empty_txt && s.is_empty()))
                .map(|s| String::from_utf8_lossy(s).into_owned())
                .collect()
        })
        .unwrap_or_default();
    Some(Located { ip, port, txt })
}

/// The lookups held to what each user sent and read before they were shared: the old code
/// is kept below (`old_*`), and the shared code must build the same datagrams and read the
/// same answers for the same inputs.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::dns::{CLASS_IN, TYPE_A, TYPE_PTR, TYPE_SRV, TYPE_TXT};

    // --- The old code, as it was. ---

    /// The NDI browser's query (`discovery::mdns`, `MdnsQuerier::query`): 16 questions a
    /// datagram, no QU bit.
    fn old_sources(qs: &[(Name, u16)]) -> Vec<Vec<u8>> {
        qs.chunks(16)
            .map(|c| dns::encode_query(0, c, false))
            .collect()
    }

    /// The device's `resolve`: one instance's SRV and TXT, the QU bit.
    fn old_resolve(name: &Name) -> Vec<u8> {
        dns::encode_query(
            0,
            &[(name.clone(), TYPE_SRV), (name.clone(), TYPE_TXT)],
            true,
        )
    }

    /// The device's `resolve_many`: five instances a datagram, each its SRV and TXT.
    fn old_resolve_many(names: &[Name]) -> Vec<Vec<u8>> {
        let open: Vec<usize> = (0..names.len()).collect();
        let mut out = Vec::new();
        for chunk in open.chunks(5) {
            let qs: Vec<(Name, u16)> = chunk
                .iter()
                .flat_map(|&i| [(names[i].clone(), TYPE_SRV), (names[i].clone(), TYPE_TXT)])
                .collect();
            out.push(dns::encode_query(0, &qs, true));
        }
        out
    }

    /// The device's `group_taken`: the group's name, type A, the QU bit.
    fn old_group_taken(name: &Name) -> Vec<u8> {
        dns::encode_query(0, &[(name.clone(), TYPE_A)], true)
    }

    /// The device's `query_with_known`.
    fn old_query_with_known(questions: &[(Name, u16)], known: &[Record]) -> Vec<u8> {
        let q: Vec<(Name, u16, u16)> = questions
            .iter()
            .map(|(n, t)| (n.clone(), *t, CLASS_IN))
            .collect();
        let mut out = dns::encode_response_with_questions(0, &q, known, &[]);
        out[2] = 0;
        out[3] = 0;
        out
    }

    /// The service-type enumeration's and `service::find`'s one PTR question.
    fn old_ptr(name: &Name) -> Vec<u8> {
        dns::encode_query(0, &[(name.clone(), TYPE_PTR)], false)
    }

    /// The device's `resolved_from`: (address, port, TXT).
    fn old_device_read(
        m: &Message,
        instance: &Name,
        from: Ipv4Addr,
    ) -> Option<(Ipv4Addr, u16, Vec<String>)> {
        let mut srv = None;
        let mut txt = None;
        for r in &m.records {
            if !dns::name_eq(&r.name, instance) || r.ttl == 0 {
                continue;
            }
            match &r.data {
                RData::Srv { port, target, .. } => srv = Some((*port, target.clone())),
                RData::Txt(t) => {
                    txt = Some(
                        t.iter()
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .collect(),
                    )
                }
                _ => {}
            }
        }
        let (port, target) = srv?;
        let ip = m
            .records
            .iter()
            .find_map(|r| match r.data {
                RData::A(a) if dns::name_eq(&r.name, &target) => Some(a),
                _ => None,
            })
            .unwrap_or(from);
        Some((ip, port, txt.unwrap_or_default()))
    }

    /// `service::find`'s reading of one instance: (address, port, TXT).
    fn old_services_read(m: &Message, inst: &Name) -> Option<(Ipv4Addr, u16, Vec<String>)> {
        let (port, target) = m.records.iter().find_map(|r| match &r.data {
            RData::Srv { port, target, .. } if dns::name_eq(&r.name, inst) => {
                Some((*port, target.clone()))
            }
            _ => None,
        })?;
        let addr = m.records.iter().find_map(|r| match r.data {
            RData::A(a) if dns::name_eq(&r.name, &target) => Some(a),
            _ => None,
        })?;
        let txt: Vec<String> = m
            .records
            .iter()
            .filter(|r| dns::name_eq(&r.name, inst))
            .find_map(|r| match &r.data {
                RData::Txt(t) => Some(
                    t.iter()
                        .filter(|x| !x.is_empty())
                        .map(|x| String::from_utf8_lossy(x).into_owned())
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        Some((addr, port, txt))
    }

    // --- Inputs. ---

    fn names() -> Vec<Name> {
        vec![
            dns::name("_ndi._tcp.local"),
            dns::name("Main L@Booth-IDN._netaudio-chan._udp.local"),
            dns::name("booth-idn.local"),
            vec![
                "x".repeat(70),
                "ünïcödé label".into(),
                "_netaudio-arc".into(),
                "_udp".into(),
                "local".into(),
            ],
            dns::name("7.1.0.239.in-addr.local"),
        ]
    }

    fn questions(n: usize) -> Vec<(Name, u16)> {
        let ns = names();
        let types = [TYPE_PTR, TYPE_SRV, TYPE_TXT, TYPE_A];
        (0..n)
            .map(|i| (ns[i % ns.len()].clone(), types[i % types.len()]))
            .collect()
    }

    fn rec(name: &str, ttl: u32, data: RData) -> Record {
        let rtype = match &data {
            RData::A(_) => TYPE_A,
            RData::Ptr(_) => TYPE_PTR,
            RData::Srv { .. } => TYPE_SRV,
            RData::Txt(_) => TYPE_TXT,
            _ => 0,
        };
        Record {
            name: dns::name(name),
            rtype,
            class: CLASS_IN,
            ttl,
            data,
        }
    }

    const INST: &str = "Main L@Booth._netaudio-chan._udp.local";
    const HOST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 7);
    const FROM: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 99);

    fn srv(ttl: u32, port: u16, target: &str) -> Record {
        rec(
            INST,
            ttl,
            RData::Srv {
                priority: 0,
                weight: 0,
                port,
                target: dns::name(target),
            },
        )
    }

    fn txt(ttl: u32, strings: &[&str]) -> Record {
        rec(
            INST,
            ttl,
            RData::Txt(strings.iter().map(|s| s.as_bytes().to_vec()).collect()),
        )
    }

    fn a(name: &str, ttl: u32, ip: Ipv4Addr) -> Record {
        rec(name, ttl, RData::A(ip))
    }

    /// Answers with the cases the two readings differ on: goodbyes, several SRV and TXT
    /// records, no address, an address with TTL 0, empty TXT strings, names in other case.
    fn answers() -> Vec<Message> {
        let ptr = rec(
            "_netaudio-chan._udp.local",
            120,
            RData::Ptr(dns::name(INST)),
        );
        let host = "Booth.local";
        let other = Ipv4Addr::new(192, 168, 1, 7);
        let cases: Vec<Vec<Record>> = vec![
            vec![
                ptr.clone(),
                srv(120, 4455, host),
                txt(120, &["id=1", "", "default"]),
                a(host, 120, HOST_IP),
            ],
            vec![srv(120, 4455, host), txt(120, &["id=1"])],
            vec![
                srv(120, 4455, host),
                srv(120, 4456, "Other.local"),
                txt(120, &["id=1"]),
                txt(120, &["id=2", ""]),
                a(host, 120, HOST_IP),
                a("Other.local", 120, other),
            ],
            vec![
                srv(0, 4455, host),
                srv(120, 4457, host),
                txt(0, &["gone"]),
                txt(120, &["id=3"]),
                a(host, 120, HOST_IP),
            ],
            vec![srv(0, 4455, host), txt(0, &["gone"]), a(host, 120, HOST_IP)],
            vec![srv(120, 4455, host), a(host, 0, HOST_IP)],
            vec![
                rec(
                    "MAIN l@booth._NETAUDIO-chan._udp.LOCAL",
                    120,
                    RData::Srv {
                        priority: 0,
                        weight: 0,
                        port: 4458,
                        target: dns::name("BOOTH.local"),
                    },
                ),
                a(host, 120, HOST_IP),
            ],
            vec![ptr, a(host, 120, HOST_IP)],
            vec![
                srv(120, 4455, host),
                txt(120, &[]),
                a("Elsewhere.local", 120, other),
            ],
            vec![
                a(host, 120, other),
                srv(120, 4455, host),
                a(host, 120, HOST_IP),
                txt(120, &["", ""]),
            ],
        ];
        cases
            .into_iter()
            .map(|r| dns::parse(&dns::encode_response(0, &r, &[])).unwrap())
            .collect()
    }

    // --- The tests. ---

    #[test]
    fn the_sources_ask_as_before() {
        for n in 0..=40 {
            let qs = questions(n);
            assert_eq!(query_datagrams(&qs, &Ask::SOURCES), old_sources(&qs), "{n}");
        }
    }

    #[test]
    fn the_device_asks_as_before() {
        let ns = names();
        for n in &ns {
            let one = [(n.clone(), TYPE_SRV), (n.clone(), TYPE_TXT)];
            assert_eq!(
                query_datagram(&one, &[], Ask::DEVICE.unicast),
                old_resolve(n)
            );
            assert_eq!(query_datagrams(&one, &Ask::DEVICE), vec![old_resolve(n)]);
            let g = [(n.clone(), TYPE_A)];
            assert_eq!(
                query_datagram(&g, &[], Ask::DEVICE.unicast),
                old_group_taken(n)
            );
        }
        for count in 0..=13 {
            let wanted: Vec<Name> = (0..count).map(|i| ns[i % ns.len()].clone()).collect();
            let qs: Vec<(Name, u16)> = wanted
                .iter()
                .flat_map(|n| [(n.clone(), TYPE_SRV), (n.clone(), TYPE_TXT)])
                .collect();
            assert_eq!(
                query_datagrams(&qs, &Ask::DEVICE),
                old_resolve_many(&wanted),
                "{count}"
            );
        }
    }

    #[test]
    fn known_answers_and_single_questions_as_before() {
        let kind = dns::name("_netaudio-arc._udp.local");
        for k in [0usize, 1, 2, 17, 64] {
            let known: Vec<Record> = (0..k)
                .map(|i| Record {
                    name: kind.clone(),
                    rtype: TYPE_PTR,
                    class: CLASS_IN,
                    ttl: 4500,
                    data: RData::Ptr(dns::name(&format!("Dev-{i}._netaudio-arc._udp.local"))),
                })
                .collect();
            for n in 1..=3 {
                let qs = questions(n);
                assert_eq!(
                    query_datagram(&qs, &known, false),
                    old_query_with_known(&qs, &known),
                    "{k} known, {n} questions"
                );
            }
            let q = [(kind.clone(), TYPE_PTR)];
            assert_eq!(
                query_datagram(&q, &known, false),
                old_query_with_known(&q, &known)
            );
        }
        for n in names() {
            assert_eq!(
                query_datagram(&[(n.clone(), TYPE_PTR)], &[], false),
                old_ptr(&n)
            );
        }
    }

    #[test]
    fn answers_are_read_as_before() {
        let instances = [
            dns::name(INST),
            dns::name("main l@BOOTH._netaudio-chan._udp.local"),
            dns::name("Other@Booth._netaudio-chan._udp.local"),
        ];
        let mut located = 0;
        for (i, m) in answers().iter().enumerate() {
            for inst in &instances {
                let dev = locate(m, inst, FROM, &Pick::DEVICE).map(|l| (l.ip, l.port, l.txt));
                assert_eq!(dev, old_device_read(m, inst, FROM), "device, case {i}");
                let svc = locate(m, inst, FROM, &Pick::SERVICES).map(|l| (l.ip, l.port, l.txt));
                assert_eq!(svc, old_services_read(m, inst), "services, case {i}");
                located += usize::from(dev.is_some()) + usize::from(svc.is_some());
            }
        }
        // (The cases do locate things, both ways.)
        assert!(located > 10, "{located}");
    }

    #[test]
    fn the_asking_sockets_as_before() {
        use std::net::{IpAddr, SocketAddr};
        let ip = Ipv4Addr::LOCALHOST;
        // The device's: bound to the interface's address, the system's multicast TTL.
        if let Ok(s) = super::super::asking_socket(ip, &Ask::DEVICE) {
            assert_eq!(s.local_addr().unwrap().ip(), IpAddr::V4(ip));
            let plain = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )
            .unwrap();
            assert_eq!(
                socket2::SockRef::from(&s).multicast_ttl_v4().unwrap(),
                plain.multicast_ttl_v4().unwrap()
            );
        }
        // The browser's: any address, TTL 255, never waiting.
        if let Ok(s) = super::super::asking_socket(ip, &Ask::SOURCES) {
            let at = s.local_addr().unwrap();
            assert_eq!(at.ip(), IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            assert_ne!(at, SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)));
            assert_eq!(socket2::SockRef::from(&s).multicast_ttl_v4().unwrap(), 255);
            let mut buf = [0u8; 16];
            let e = s.recv_from(&mut buf).unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::WouldBlock);
        }
    }
}
