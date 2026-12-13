//! Lookups: an instance resolved, many at once, a multicast group's holder (§2.6), and
//! the browser's query with known answers. The queries, the socket asked from and the
//! reading of an answer are the core's lookup engine's (`engine::Ask::DEVICE`,
//! `engine::Pick::DEVICE`); the asking loops (three tries, their waits) are the device's.

use super::*;

/// What a lookup found: the SRV target's address and port, and the TXT strings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub addr: SocketAddr,
    pub txt: Vec<String>,
}

/// The records of a response that answer `instance` (its SRV, TXT and the target's A):
/// the lookup engine's reading, as `Pick::DEVICE` says (goodbyes passed over, the last
/// record taken, the sender's address `from` when no address record came).
pub fn resolved_from(m: &dns::Message, instance: &Name, from: Ipv4Addr) -> Option<Resolved> {
    let l = engine::locate(m, instance, from, &engine::Pick::DEVICE)?;
    Some(Resolved {
        addr: SocketAddr::from((l.ip, l.port)),
        txt: l.txt,
    })
}

/// Looks up `<instance>.<kind>._udp.local` on the interface `ip` (§6.5): asked for its
/// SRV and TXT with the QU bit, three times within `timeout`.
pub fn resolve(ip: Ipv4Addr, instance: &str, kind: &str, timeout: Duration) -> Option<Resolved> {
    let mut name = vec![instance.to_owned()];
    name.extend(type_name(kind));
    // The query out on the interface (bound to its address, multicast through it).
    let s = engine::asking_socket(ip, &engine::Ask::DEVICE).ok()?;
    let q = engine::query_datagram(
        &[(name.clone(), dns::TYPE_SRV), (name.clone(), dns::TYPE_TXT)],
        &[],
        engine::Ask::DEVICE.unicast,
    );
    let until = std::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 9000];
    let mut asked = 0;
    while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
        if asked < 3 {
            asked += 1;
            send(&s, &q, None);
        }
        let _ = s.set_read_timeout(Some(left.min(timeout / 3).max(Duration::from_millis(10))));
        if let Ok((n, from)) = s.recv_from(&mut buf)
            && let Some(m) = dns::parse(&buf[..n]).filter(dns::Message::is_response)
            && let std::net::IpAddr::V4(f) = from.ip()
            && let Some(r) = resolved_from(&m, &name, f)
        {
            return Some(r);
        }
    }
    None
}

/// Looks up many instances at once (`(instance, kind)`), within `timeout`: their questions
/// sent together (five instances a packet), asked again up to three times for those not
/// yet answered, every answer heard taken. A receiver with 64 subscriptions looked them
/// up one after another, 0.6 s each, so a new one waited most of a minute (a lab check).
pub fn resolve_many(
    ip: Ipv4Addr,
    wanted: &[(String, String)],
    timeout: Duration,
) -> Vec<Option<Resolved>> {
    let mut out: Vec<Option<Resolved>> = vec![None; wanted.len()];
    if wanted.is_empty() {
        return out;
    }
    let names: Vec<Name> = wanted
        .iter()
        .map(|(i, k)| {
            let mut n = vec![i.clone()];
            n.extend(type_name(k));
            n
        })
        .collect();
    let Ok(s) = engine::asking_socket(ip, &engine::Ask::DEVICE) else {
        return out;
    };
    let until = std::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 9000];
    for round in 0..3u32 {
        let open: Vec<usize> = (0..names.len()).filter(|&i| out[i].is_none()).collect();
        if open.is_empty() {
            break;
        }
        // Five instances a datagram (`Ask::DEVICE`: ten questions).
        let qs: Vec<(Name, u16)> = open
            .iter()
            .flat_map(|&i| {
                [
                    (names[i].clone(), dns::TYPE_SRV),
                    (names[i].clone(), dns::TYPE_TXT),
                ]
            })
            .collect();
        for q in engine::query_datagrams(&qs, &engine::Ask::DEVICE) {
            send(&s, &q, None);
        }
        let round_end = std::time::Instant::now() + timeout / 3;
        let end = if round == 2 {
            until
        } else {
            round_end.min(until)
        };
        while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
            let _ = s.set_read_timeout(Some(left.max(Duration::from_millis(1))));
            let Ok((n, from)) = s.recv_from(&mut buf) else {
                break;
            };
            let (Some(m), std::net::IpAddr::V4(f)) = (dns::parse(&buf[..n]), from.ip()) else {
                continue;
            };
            if !m.is_response() {
                continue;
            }
            for (i, name) in names.iter().enumerate() {
                if out[i].is_none() {
                    out[i] = resolved_from(&m, name, f);
                }
            }
            if out.iter().all(Option::is_some) {
                return out;
            }
        }
    }
    out
}

/// The name a multicast group is held by (§2.6): `<d>.<c>.<b>.<a>.in-addr.local`.
pub fn reservation_name(g: Ipv4Addr) -> Name {
    let o = g.octets();
    let mut n: Name = o.iter().rev().map(|b| b.to_string()).collect();
    n.extend(["in-addr".to_owned(), "local".to_owned()]);
    n
}

pub(crate) fn reservation(g: Ipv4Addr, ttl: u32) -> Record {
    Record {
        name: reservation_name(g),
        rtype: dns::TYPE_A,
        class: UNIQUE,
        ttl,
        data: RData::A(g),
    }
}

/// The name of the marker a device adds to its group answers, so its own check after
/// reserving can leave its own answer out (§2.6: other implementations have a marker of their own;
/// this is IDN's, with the same purpose).
pub(crate) fn origin_name() -> Name {
    vec!["_idn-aoip-origin".into(), "local".into()]
}

/// This process's marker: unique to it among the devices on one address.
pub fn origin() -> String {
    static ORIGIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ORIGIN
        .get_or_init(|| {
            let t = idn_common::epoch::now().as_nanos();
            format!("{:x},{}", t, std::process::id())
        })
        .clone()
}

/// The marker a device's group answers carry (an additional record): this process's
/// [`origin`].
pub(crate) fn origin_marker() -> Record {
    Record {
        name: origin_name(),
        rtype: dns::TYPE_TXT,
        class: dns::CLASS_IN,
        ttl: 120,
        data: RData::Txt(vec![origin().into_bytes()]),
    }
}

/// A query of `questions` with `known` in its answer section (RFC 6762 §7.1), without the
/// QU bit: the lookup engine's.
pub fn query_with_known(questions: &[(Name, u16)], known: &[Record]) -> Vec<u8> {
    engine::query_datagram(questions, known, false)
}

/// Whether another device holds `group` (§2.6): its `in-addr.local` name asked for three
/// times, 400 ms apart, on the interface `ip`; this process's own answer (its marker) left
/// out, so the check after reserving (§2.6 step 3) sees only others.
pub fn group_taken(ip: Ipv4Addr, group: Ipv4Addr) -> bool {
    let own = origin().into_bytes();
    let name = reservation_name(group);
    let Ok(s) = engine::asking_socket(ip, &engine::Ask::DEVICE) else {
        return false;
    };
    let q = engine::query_datagram(
        &[(name.clone(), dns::TYPE_A)],
        &[],
        engine::Ask::DEVICE.unicast,
    );
    let mut buf = vec![0u8; 2048];
    for _ in 0..3 {
        send(&s, &q, None);
        let until = std::time::Instant::now() + Duration::from_millis(400);
        while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
            let _ = s.set_read_timeout(Some(left.max(Duration::from_millis(1))));
            let Ok((n, _)) = s.recv_from(&mut buf) else {
                break;
            };
            if dns::parse(&buf[..n]).is_some_and(|m| {
                let mine = m.records.iter().any(|r| {
                    dns::name_eq(&r.name, &origin_name())
                        && matches!(&r.data, RData::Txt(v) if v.first() == Some(&own))
                });
                m.is_response()
                    && !mine
                    && m.records.iter().any(|r| {
                        r.ttl > 0 && r.rtype == dns::TYPE_A && dns::name_eq(&r.name, &name)
                    })
            }) {
                return true;
            }
        }
    }
    false
}

/// A socket on the mDNS port (shared), the group joined on the interface `ip` (the
/// responder engine's socket): for a browser without a responder in its program.
pub fn listener(ip: Ipv4Addr) -> io::Result<UdpSocket> {
    // Only the group joined here, on `ip`'s interface (bug run K3-1).
    let s = engine::socket(ip, true)?;
    s.join_multicast_v4(&GROUP, &ip)?;
    Ok(s)
}

/// Sends `d` to the mDNS group (or `to`).
pub fn send(s: &UdpSocket, d: &[u8], to: Option<SocketAddr>) {
    let to = to.unwrap_or(SocketAddr::V4(SocketAddrV4::new(GROUP, PORT)));
    let _ = s.send_to(d, to);
}
