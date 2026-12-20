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
