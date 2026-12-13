//! Tests of the engine's pure parts: answers, datagrams, one-shot replies, rates and the
//! announcement schedule.
//!
//! Each rule's two values are held to what the responder that used it sent before the
//! engine was shared: `old_device` and `old_sources` below are those responders' answering
//! code as it was (`idn-aoip-device`'s `mdns`, and `discovery::responder` for the NDI
//! sources), over [`Entry`]s, and the engine must send the same bytes to the same places
//! for the same queries ([`Rules::DEVICE`], [`Rules::SOURCES`]).

use super::*;
use crate::discovery::MDNS_PORT;
use crate::discovery::dns::{RData, TYPE_A, TYPE_ANY, TYPE_PTR, TYPE_SRV, TYPE_TXT};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

const IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 7);
/// A second interface of the host.
const OTHER: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 7);
const DEVICE: Rules = Rules::DEVICE;
const SOURCES: Rules = Rules::SOURCES;

fn chan(i: usize) -> Entry {
    Entry {
        service: dns::name("_test-chan._udp.local"),
        instance: format!("A-long-channel-name-{i:03}-xxxxx@Booth"),
        port: 4455,
        txt: vec![b"txtvers=2".to_vec(), format!("id={i}").into_bytes()],
        ttl: Ttls::all(120),
    }
}

fn arc() -> Entry {
    Entry {
        service: dns::name("_test-arc._udp.local"),
        instance: "Booth".into(),
        port: 4440,
        txt: Vec::new(),
        ttl: Ttls::all(4500),
    }
}

/// A device's services: its ARC service (an odd TTL, for the rounding of half of it) and
/// `n` channels.
fn device_entries(n: usize) -> Vec<Entry> {
    let mut v = vec![Entry {
        txt: vec![b"txtvers=2".to_vec()],
        ttl: Ttls::all(4501),
        ..arc()
    }];
    v.extend((0..n).map(chan));
    v
}

/// An NDI source.
fn source(i: usize) -> Entry {
    Entry {
        service: dns::name("_ndi._tcp.local"),
        instance: format!("STUDIO (Stage display number {i} for the band)"),
        port: 5961 + i as u16,
        txt: vec![b"groups=public".to_vec(), b"discovery=5960".to_vec()],
        ttl: Ttls::STANDARD,
    }
}

fn host(shared: bool) -> Host {
    Host {
        label: "Booth".into(),
        shared,
    }
}

/// The NDI sources' host: the machine's name, shared.
fn studio() -> Host {
    Host {
        label: "studio".into(),
        shared: true,
    }
}

/// The device's record set.
fn set_of(entries: &[Entry]) -> RecordSet {
    record_set(entries, &host(false), IP, DEVICE.lone_host)
}

fn ask(qs: &[(Name, u16)], qu: bool) -> Message {
    dns::parse(&dns::encode_query(1, qs, qu)).unwrap()
}

/// A query of `qs` (name, type, class) with the known answers `known`, ID `id`.
fn query(id: u16, qs: &[(Name, u16, u16)], known: &[Record]) -> Message {
    let mut b = dns::encode_response_with_questions(id, qs, known, &[]);
    // A query: flags 0.
    b[2] = 0;
    b[3] = 0;
    dns::parse(&b).unwrap()
}

/// A question's class with the QU bit.
const QU: u16 = dns::CLASS_IN | dns::CLASS_TOP_BIT;

/// A query from port 5353 of `ip` (a responder's own asking).
fn mdns_from(ip: Ipv4Addr) -> SocketAddr {
    SocketAddr::from((ip, MDNS_PORT))
}

/// A one-shot query's sender: another port than 5353.
fn one_shot_from(ip: Ipv4Addr) -> SocketAddr {
    SocketAddr::from((ip, 50000))
}

/// What the engine's thread does with a query heard on `iface`: its name filter
/// (`names_of`, [`may_be_ours`]), the on-link look-up the rules want, then [`reply`].
#[allow(clippy::too_many_arguments)]
fn engine_reply(
    q: &Message,
    from: SocketAddr,
    on_link: bool,
    iface: Ipv4Addr,
    entries: &[Entry],
    host: &Host,
    held: &[Group],
    rules: &Rules,
    sent: &mut Sent,
    now: Instant,
) -> Vec<Out> {
    let (suffixes, exact) = names_of(entries, host, held);
    if q.is_response() || !may_be_ours(q, &suffixes, &exact) {
        return Vec::new();
    }
    let on_link = rules.reach == Reach::Anywhere || on_link;
    reply(
        q,
        from,
        on_link,
        iface,
        || record_set(entries, host, iface, rules.lone_host),
        held,
        rules,
        sent,
        now,
    )
}

/// `idn-aoip-device`'s responder as it answered before the engine (its code then, over
/// [`Entry`]s): the reference [`Rules::DEVICE`] is held to.
mod old_device {
    use super::*;
    use std::collections::BTreeSet;

    fn host_name(host: &str) -> Name {
        vec![host.to_owned(), "local".into()]
    }

    fn ptr(s: &Entry, ttl: u32) -> Record {
        Record {
            name: s.service.clone(),
            rtype: TYPE_PTR,
            class: dns::CLASS_IN,
            ttl,
            data: RData::Ptr(s.name()),
        }
    }

    fn srv(s: &Entry, host: &str, ttl: u32) -> Record {
        Record {
            name: s.name(),
            rtype: TYPE_SRV,
            class: UNIQUE,
            ttl,
            data: RData::Srv {
                priority: 0,
                weight: 0,
                port: s.port,
                target: host_name(host),
            },
        }
    }

    fn txt(s: &Entry, ttl: u32) -> Record {
        Record {
            name: s.name(),
            rtype: TYPE_TXT,
            class: UNIQUE,
            ttl,
            data: RData::Txt(s.txt.clone()),
        }
    }

    fn a(host: &str, ip: Ipv4Addr, ttl: u32) -> Record {
        Record {
            name: host_name(host),
            rtype: TYPE_A,
            class: UNIQUE,
            ttl,
            data: RData::A(ip),
        }
    }

    fn known(q: &Message, r: &Record) -> bool {
        q.records.iter().any(|k| {
            k.rtype == r.rtype
                && dns::name_eq(&k.name, &r.name)
                && k.data == r.data
                && k.ttl >= r.ttl / 2
        })
    }

    fn pack(groups: &[(Vec<Record>, Vec<Record>)], extra: &[Record]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let (mut ans, mut add): (Vec<Record>, Vec<Record>) = (Vec::new(), extra.to_vec());
        for (g_ans, g_add) in groups {
            let (mut a2, mut d2) = (ans.clone(), add.clone());
            a2.extend(g_ans.iter().cloned());
            d2.extend(g_add.iter().cloned());
            if !ans.is_empty() && dns::encode_response(0, &a2, &d2).len() > PACKET_MOST {
                out.push(dns::encode_response(0, &ans, &add));
                ans = g_ans.clone();
                add = extra.to_vec();
                add.extend(g_add.iter().cloned());
            } else {
                (ans, add) = (a2, d2);
            }
        }
        if !ans.is_empty() {
            out.push(dns::encode_response(0, &ans, &add));
        }
        out
    }

    pub fn answer(
        q: &Message,
        services: &[Entry],
        host: &str,
        ip: Ipv4Addr,
    ) -> Option<(Vec<Vec<u8>>, bool)> {
        if q.is_response() {
            return None;
        }
        let mut groups: Vec<(Vec<Record>, Vec<Record>)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut asked = BTreeSet::new();
        let mut unicast = false;
        let mut host_asked = false;
        let any = |t: u16, want: u16| t == want || t == TYPE_ANY;
        for (name, qtype, qclass) in q.questions.iter().take(QUESTIONS_MOST) {
            if !asked.insert(format!("{name:?}/{qtype}").to_ascii_lowercase()) {
                continue;
            }
            let before = groups.len();
            let mut once = |g: (Vec<Record>, Vec<Record>), key: String| {
                if seen.insert(key) {
                    groups.push(g);
                }
            };
            for s in services {
                let ttl = s.ttl.ptr;
                let inst = s.name();
                if dns::name_eq(name, &s.service)
                    && any(*qtype, TYPE_PTR)
                    && !known(q, &ptr(s, ttl))
                {
                    once(
                        (vec![ptr(s, ttl)], vec![srv(s, host, ttl), txt(s, ttl)]),
                        format!("ptr {inst:?}"),
                    );
                } else if dns::name_eq(name, &inst) {
                    if any(*qtype, TYPE_SRV) {
                        once((vec![srv(s, host, ttl)], vec![]), format!("srv {inst:?}"));
                    }
                    if any(*qtype, TYPE_TXT) {
                        once((vec![txt(s, ttl)], vec![]), format!("txt {inst:?}"));
                    }
                }
            }
            if dns::name_eq(name, &host_name(host)) && any(*qtype, TYPE_A) {
                host_asked = true;
                once((vec![a(host, ip, 120)], vec![]), "a".into());
            }
            if groups.len() > before && qclass & dns::CLASS_TOP_BIT != 0 {
                unicast = true;
            }
        }
        if groups.is_empty() {
            return None;
        }
        let extra = if host_asked {
            vec![]
        } else {
            vec![a(host, ip, 120)]
        };
        Some((pack(&groups, &extra), unicast))
    }

    pub fn legacy_reply(q: &Message, packets: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let questions: Vec<(Name, u16, u16)> = q.questions.iter().take(1).cloned().collect();
        let mut q = q.clone();
        q.questions = questions;
        let q = &q;
        let mut records: Vec<Record> = Vec::new();
        for r in packets
            .iter()
            .filter_map(|p| dns::parse(p))
            .flat_map(|m| m.records)
        {
            let mut r = r;
            r.class &= !dns::CLASS_TOP_BIT;
            r.ttl = r.ttl.min(10);
            if !records.contains(&r) {
                records.push(r);
            }
        }
        let mut out = Vec::new();
        let mut part: Vec<Record> = Vec::new();
        for r in records {
            part.push(r);
            if part.len() > 1
                && dns::encode_response_with_questions(q.id, &q.questions, &part, &[]).len()
                    > LEGACY_MOST
            {
                let last = part.pop().expect("two or more");
                out.push(dns::encode_response_with_questions(
                    q.id,
                    &q.questions,
                    &part,
                    &[],
                ));
                part = vec![last];
            }
        }
        if !part.is_empty() {
            out.push(dns::encode_response_with_questions(
                q.id,
                &q.questions,
                &part,
                &[],
            ));
        }
        out.truncate(LEGACY_DATAGRAMS);
        out
    }

    /// The reservations' answer (`held`: their A records; `marker`: the process's own).
    fn answer_reservation(
        q: &Message,
        held: &[Record],
        marker: &Record,
    ) -> Option<(Vec<u8>, bool)> {
        if q.is_response() || held.is_empty() {
            return None;
        }
        let mut answers = Vec::new();
        let mut unicast = false;
        for (name, qtype, qclass) in &q.questions {
            for g in held {
                if dns::name_eq(name, &g.name) && (*qtype == TYPE_A || *qtype == TYPE_ANY) {
                    answers.push(g.clone());
                    unicast |= qclass & dns::CLASS_TOP_BIT != 0;
                }
            }
        }
        (!answers.is_empty()).then(|| {
            (
                dns::encode_response(0, &answers, std::slice::from_ref(marker)),
                unicast,
            )
        })
    }

    pub fn announcement(
        services: &[Entry],
        host: &str,
        ip: Ipv4Addr,
        goodbye: bool,
        with_host: bool,
    ) -> Vec<Vec<u8>> {
        let t = |s: &Entry| if goodbye { 0 } else { s.ttl.ptr };
        let mut groups: Vec<(Vec<Record>, Vec<Record>)> = services
            .iter()
            .map(|s| (vec![ptr(s, t(s)), srv(s, host, t(s)), txt(s, t(s))], vec![]))
            .collect();
        if with_host && !services.is_empty() {
            groups.push((vec![a(host, ip, if goodbye { 0 } else { 120 })], vec![]));
        }
        pack(&groups, &[])
    }

    /// The thread's own state.
    #[derive(Default)]
    pub struct State {
        recent: HashMap<String, Instant>,
        unicast_sent: Vec<(Instant, SocketAddr, String, usize)>,
    }

    /// One query heard, as the thread answered it.
    #[allow(clippy::too_many_arguments)]
    pub fn reply(
        q: &Message,
        from: SocketAddr,
        services: &[Entry],
        host: &str,
        ip: Ipv4Addr,
        held: &[Record],
        marker: &Record,
        st: &mut State,
        now: Instant,
    ) -> Vec<Out> {
        let mut out: Vec<Out> = Vec::new();
        if q.is_response() {
            return out;
        }
        let legacy = from.port() != MDNS_PORT;
        st.unicast_sent
            .retain(|(t, _, _, _)| now.duration_since(*t) < Duration::from_secs(1));
        let asked = format!("{:?}", q.questions).to_ascii_lowercase();
        let unicast_ok = st.unicast_sent.len() < UNICAST_MOST_PER_SECOND
            && st.unicast_sent.iter().map(|x| x.3).sum::<usize>() < UNICAST_BYTES_PER_SECOND
            && st
                .unicast_sent
                .iter()
                .filter(|(_, f, a, _)| *f == from && *a == asked)
                .count()
                < 3;
        let mut unicast_used = false;
        let mut unicast_bytes = 0usize;
        if let Some((resp, unicast)) = answer_reservation(q, held, marker) {
            if legacy {
                if unicast_ok {
                    unicast_used = true;
                    for d in legacy_reply(q, &[resp]) {
                        unicast_bytes += d.len();
                        out.push((d, Some(from)));
                    }
                }
            } else if !unicast {
                out.push((resp, None));
            } else if unicast_ok {
                unicast_used = true;
                unicast_bytes += resp.len();
                out.push((resp, Some(from)));
            }
        }
        if legacy {
            if unicast_ok && let Some((resp, _)) = answer(q, services, host, ip) {
                unicast_used = true;
                for d in legacy_reply(q, &resp) {
                    unicast_bytes += d.len();
                    out.push((d, Some(from)));
                }
            }
            if unicast_used {
                st.unicast_sent.push((now, from, asked, unicast_bytes));
            }
            return out;
        }
        st.recent
            .retain(|_, t| now.duration_since(*t) < Duration::from_secs(1));
        let mut q = q.clone();
        let qu = q
            .questions
            .iter()
            .any(|(_, _, c)| c & dns::CLASS_TOP_BIT != 0);
        if !qu {
            q.questions.retain(|(n, t, _)| {
                let k = format!("{n:?}/{t}").to_ascii_lowercase();
                !st.recent.contains_key(&k)
            });
        }
        if let Some((resp, unicast)) = answer(&q, services, host, ip) {
            if !unicast {
                for (n, t, _) in q.questions.iter().take(QUESTIONS_MOST) {
                    st.recent
                        .insert(format!("{n:?}/{t}").to_ascii_lowercase(), now);
                }
                out.extend(resp.into_iter().map(|d| (d, None)));
            } else if unicast_ok {
                unicast_used = true;
                for d in resp {
                    unicast_bytes += d.len();
                    out.push((d, Some(from)));
                }
            }
        }
        if unicast_used {
            st.unicast_sent.push((now, from, asked, unicast_bytes));
        }
        out
    }
}

/// The NDI sources' responder (`discovery::responder`) as it answered before the engine
/// (its code then, over [`Entry`]s): the reference [`Rules::SOURCES`] is held to.
mod old_sources {
    use super::*;

    pub fn records(sources: &[Entry], host: &str, addr: Ipv4Addr, ttl_scale: u32) -> Vec<Record> {
        let target = dns::name(&format!("{host}.local"));
        let mut out = Vec::new();
        for s in sources {
            let inst = s.name();
            out.push(Record {
                name: s.service.clone(),
                rtype: TYPE_PTR,
                class: dns::CLASS_IN,
                ttl: 4500 * ttl_scale,
                data: RData::Ptr(inst.clone()),
            });
            out.push(Record {
                name: inst.clone(),
                rtype: TYPE_SRV,
                class: dns::CLASS_IN | dns::CLASS_TOP_BIT,
                ttl: 120 * ttl_scale,
                data: RData::Srv {
                    priority: 0,
                    weight: 0,
                    port: s.port,
                    target: target.clone(),
                },
            });
            out.push(Record {
                name: inst,
                rtype: TYPE_TXT,
                class: dns::CLASS_IN | dns::CLASS_TOP_BIT,
                ttl: 4500 * ttl_scale,
                data: RData::Txt(s.txt.clone()),
            });
        }
        if !sources.is_empty() && ttl_scale != 0 {
            out.push(Record {
                name: target,
                rtype: TYPE_A,
                class: dns::CLASS_IN,
                ttl: 120,
                data: RData::A(addr),
            });
        }
        out
    }

    fn answer(all: &[Record], q: &Name, qtype: u16) -> (Vec<Record>, Vec<Record>) {
        let matches =
            |r: &Record| dns::name_eq(&r.name, q) && (qtype == TYPE_ANY || qtype == r.rtype);
        let ans: Vec<Record> = all.iter().filter(|r| matches(r)).cloned().collect();
        let add = if ans.iter().any(|r| r.rtype == TYPE_PTR) {
            all.iter()
                .filter(|r| r.rtype != TYPE_PTR)
                .cloned()
                .collect()
        } else if ans.iter().any(|r| r.rtype == TYPE_SRV) {
            all.iter().filter(|r| r.rtype == TYPE_A).cloned().collect()
        } else {
            Vec::new()
        };
        (ans, add)
    }

    const MAX_PACKET: usize = 1400;

    fn packets(ans: &[Record], add: &[Record], encode: Encoder) -> Vec<Vec<u8>> {
        let key = |r: &Record| match &r.data {
            RData::Ptr(t) => Some(t.join(".").to_lowercase()),
            RData::A(_) => None,
            _ => Some(r.name.join(".").to_lowercase()),
        };
        let (a_ans, a_add): (Vec<Record>, Vec<Record>) = (
            ans.iter().filter(|r| key(r).is_none()).cloned().collect(),
            add.iter().filter(|r| key(r).is_none()).cloned().collect(),
        );
        let mut groups: Vec<(String, Vec<Record>, Vec<Record>)> = Vec::new();
        for (r, in_ans) in ans
            .iter()
            .map(|r| (r, true))
            .chain(add.iter().map(|r| (r, false)))
        {
            let Some(k) = key(r) else { continue };
            let i = match groups.iter().position(|g| g.0 == k) {
                Some(i) => i,
                None => {
                    groups.push((k, Vec::new(), Vec::new()));
                    groups.len() - 1
                }
            };
            if in_ans {
                groups[i].1.push(r.clone());
            } else {
                groups[i].2.push(r.clone());
            }
        }
        let build = |ga: &[Record], gd: &[Record]| {
            let ans: Vec<Record> = ga.iter().chain(&a_ans).cloned().collect();
            let add: Vec<Record> = gd.iter().chain(&a_add).cloned().collect();
            encode(&ans, &add)
        };
        let mut out = Vec::new();
        let (mut cur_a, mut cur_d): (Vec<Record>, Vec<Record>) = (Vec::new(), Vec::new());
        for (_, ga, gd) in groups {
            let (mut try_a, mut try_d) = (cur_a.clone(), cur_d.clone());
            try_a.extend(ga.iter().cloned());
            try_d.extend(gd.iter().cloned());
            if (!cur_a.is_empty() || !cur_d.is_empty()) && build(&try_a, &try_d).len() > MAX_PACKET
            {
                out.push(build(&cur_a, &cur_d));
                (cur_a, cur_d) = (ga, gd);
            } else {
                (cur_a, cur_d) = (try_a, try_d);
            }
        }
        if !cur_a.is_empty() || !cur_d.is_empty() || !a_ans.is_empty() {
            out.push(build(&cur_a, &cur_d));
        }
        out
    }

    /// An announcement (`ttl_scale` 0: goodbyes) on the interface `addr`.
    pub fn announce(sources: &[Entry], host: &str, addr: Ipv4Addr, ttl_scale: u32) -> Vec<Vec<u8>> {
        let recs = records(sources, host, addr, ttl_scale);
        packets(&recs, &[], &|a, d| dns::encode_response(0, a, d))
    }

    /// The thread's own state.
    #[derive(Default)]
    pub struct State {
        last_sent: HashMap<(String, u16, Ipv4Addr), Instant>,
        unicast_sent: HashMap<IpAddr, (Instant, u32)>,
    }

    /// One query heard on `iface`, as the thread answered it.
    #[allow(clippy::too_many_arguments)]
    pub fn reply(
        m: &Message,
        from: SocketAddr,
        on_link: bool,
        iface: Ipv4Addr,
        sources: &[Entry],
        host: &str,
        st: &mut State,
        now: Instant,
    ) -> Vec<Out> {
        if m.is_response() {
            return Vec::new();
        }
        let service = dns::name("_ndi._tcp.local");
        let host_name = dns::name(&format!("{host}.local"));
        let oneshot = from.port() != MDNS_PORT;
        if oneshot && !on_link {
            return Vec::new();
        }
        let ours = |q: &[String]| {
            let n = q.len();
            (n >= service.len()
                && q[n - service.len()..]
                    .iter()
                    .zip(&service)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b)))
                || (n == host_name.len()
                    && q.iter()
                        .zip(&host_name)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b)))
        };
        if !m.questions.iter().any(|(q, _, _)| ours(q)) {
            return Vec::new();
        }
        let wants_unicast = oneshot
            || m.questions
                .iter()
                .any(|(_, _, c)| c & dns::CLASS_TOP_BIT != 0);
        if !(wants_unicast && on_link) {
            let recent = |(q, t, _): &(Name, u16, u16)| {
                st.last_sent
                    .get(&(q.join(".").to_ascii_lowercase(), *t, iface))
                    .is_some_and(|s| now.duration_since(*s) < Duration::from_secs(1))
            };
            if m.questions.iter().all(recent) {
                return Vec::new();
            }
        }
        let all = records(sources, host, iface, 1);
        let (mut ans, mut add) = (Vec::new(), Vec::new());
        let mut qs = Vec::new();
        let mut unicast = oneshot;
        // (Since bug run 2026-12 a question asked again is answered once, its QU bit
        // still heard; it was answered again.)
        let mut asked = std::collections::BTreeSet::new();
        for (q, t, c) in &m.questions {
            let (a, d) = answer(&all, q, *t);
            if !asked.insert((q.join(".").to_ascii_lowercase(), *t)) {
                if !a.is_empty() {
                    unicast |= c & dns::CLASS_TOP_BIT != 0;
                }
                continue;
            }
            if !a.is_empty() {
                qs.push((q.clone(), *t, *c));
                unicast |= c & dns::CLASS_TOP_BIT != 0;
            }
            ans.extend(a);
            add.extend(d);
        }
        ans.retain(|r| {
            !m.records.iter().any(|k| {
                k.rtype == r.rtype
                    && k.data == r.data
                    && dns::name_eq(&k.name, &r.name)
                    && 2 * k.ttl >= r.ttl
            })
        });
        let multicast = !(unicast && on_link);
        let rkey = |r: &Record| (r.name.join(".").to_ascii_lowercase(), r.rtype, iface);
        if multicast {
            st.last_sent
                .retain(|_, t| now.duration_since(*t) < Duration::from_secs(1));
            ans.retain(|r| !st.last_sent.contains_key(&rkey(r)));
            for r in &ans {
                st.last_sent.insert(rkey(r), now);
            }
        }
        if !multicast {
            if st.unicast_sent.len() > 1024 {
                st.unicast_sent
                    .retain(|_, (t, _)| now.duration_since(*t) < Duration::from_secs(1));
            }
            let e = st.unicast_sent.entry(from.ip()).or_insert((now, 0));
            if now.duration_since(e.0) >= Duration::from_secs(1) {
                *e = (now, 0);
            }
            if e.1 >= 4 {
                return Vec::new();
            }
            e.1 += 1;
        }
        if ans.is_empty() {
            return Vec::new();
        }
        add.retain(|r| !ans.contains(r));
        add.dedup();
        let pkts = if oneshot {
            for r in ans.iter_mut().chain(add.iter_mut()) {
                r.ttl = r.ttl.min(10);
                r.class &= !dns::CLASS_TOP_BIT;
            }
            packets(&ans, &add, &|a, d| {
                dns::encode_response_with_questions(m.id, &qs, a, d)
            })
        } else {
            packets(&ans, &add, &|a, d| dns::encode_response(0, a, d))
        };
        let to = (unicast && on_link).then_some(from);
        pkts.into_iter().map(|p| (p, to)).collect()
    }
}

/// A query in a run: the query, who sent it, whether that one is on the link, the
/// interface it came in on, and when (ms after the start).
type Step = (Message, SocketAddr, bool, Ipv4Addr, u64);

/// The device's held record (a multicast group's name) and its process's marker.
fn reservation() -> (Record, Record) {
    let group = Record {
        name: dns::name("1.0.0.239.in-addr.local"),
        rtype: TYPE_A,
        class: UNIQUE,
        ttl: 120,
        data: RData::A(Ipv4Addr::new(239, 0, 0, 1)),
    };
    let marker = Record {
        name: dns::name("_marker.local"),
        rtype: TYPE_TXT,
        class: dns::CLASS_IN,
        ttl: 120,
        data: RData::Txt(vec![b"me".to_vec()]),
    };
    (group, marker)
}

/// Queries a device hears, each rule's cases among them.
fn device_steps(entries: &[Entry]) -> Vec<Step> {
    let arc = entries[0].clone();
    let c0 = entries.get(1).cloned().unwrap_or_else(|| chan(0));
    let me = host(false).name();
    let near = mdns_from(Ipv4Addr::new(10, 0, 0, 9));
    let other = mdns_from(Ipv4Addr::new(10, 0, 0, 10));
    let far = mdns_from(Ipv4Addr::new(192, 0, 2, 77));
    let (group, _) = reservation();
    let in_ = dns::CLASS_IN;
    let rec = |e: &Entry, i: usize, ttl: u32| {
        let mut r = e.records(&me, false)[i].clone();
        r.ttl = ttl;
        r
    };
    let mut q500 = Vec::new();
    for _ in 0..500 {
        q500.push((chan(0).service, TYPE_PTR, in_));
    }
    vec![
        // Multicast, then held back within the second (PerQuestion).
        (
            query(1, &[(arc.service.clone(), TYPE_PTR, in_)], &[]),
            near,
            true,
            IP,
            0,
        ),
        (
            query(1, &[(arc.service.clone(), TYPE_PTR, in_)], &[]),
            other,
            true,
            IP,
            100,
        ),
        // One question held back, the other answered.
        (
            query(
                2,
                &[
                    (arc.service.clone(), TYPE_PTR, in_),
                    (chan(0).service, TYPE_PTR, in_),
                ],
                &[],
            ),
            near,
            true,
            IP,
            150,
        ),
        // QU: to the asker, three times a second for the same questions (Shared).
        (
            query(
                3,
                &[(c0.name(), TYPE_SRV, QU), (c0.name(), TYPE_TXT, QU)],
                &[],
            ),
            near,
            true,
            IP,
            200,
        ),
        (
            query(
                3,
                &[(c0.name(), TYPE_SRV, QU), (c0.name(), TYPE_TXT, QU)],
                &[],
            ),
            near,
            true,
            IP,
            210,
        ),
        (
            query(
                3,
                &[(c0.name(), TYPE_SRV, QU), (c0.name(), TYPE_TXT, QU)],
                &[],
            ),
            near,
            true,
            IP,
            220,
        ),
        (
            query(
                3,
                &[(c0.name(), TYPE_SRV, QU), (c0.name(), TYPE_TXT, QU)],
                &[],
            ),
            near,
            true,
            IP,
            230,
        ),
        // QU from off the link: to the asker too (Anywhere).
        (
            query(4, &[(c0.name(), TYPE_SRV, QU)], &[]),
            far,
            false,
            IP,
            240,
        ),
        // One-shot: Flat; from off the link too.
        (
            query(
                0x1234,
                &[
                    (chan(0).service, TYPE_PTR, in_),
                    (arc.service.clone(), TYPE_PTR, in_),
                ],
                &[],
            ),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 9)),
            true,
            IP,
            250,
        ),
        (
            query(0x1235, &[(c0.name(), TYPE_ANY, in_)], &[]),
            one_shot_from(Ipv4Addr::new(192, 0, 2, 77)),
            false,
            IP,
            260,
        ),
        // ANY on an instance, the host's address, a TXT alone.
        (
            query(5, &[(c0.name(), TYPE_ANY, in_)], &[]),
            near,
            true,
            IP,
            270,
        ),
        (
            query(6, &[(me.clone(), TYPE_A, in_)], &[]),
            near,
            true,
            IP,
            280,
        ),
        (
            query(
                7,
                &[(me.clone(), TYPE_ANY, in_), (c0.name(), TYPE_SRV, in_)],
                &[],
            ),
            other,
            true,
            IP,
            285,
        ),
        (
            query(8, &[(arc.name(), TYPE_TXT, in_)], &[]),
            near,
            true,
            IP,
            290,
        ),
        // Known answers (PtrOnly, half rounded down: 2250 of 4501 holds it back).
        (
            query(
                9,
                &[(arc.service.clone(), TYPE_PTR, QU)],
                &[rec(&arc, 0, 4501)],
            ),
            near,
            true,
            IP,
            300,
        ),
        (
            query(
                10,
                &[(arc.service.clone(), TYPE_PTR, QU)],
                &[rec(&arc, 0, 2250)],
            ),
            near,
            true,
            IP,
            310,
        ),
        (
            query(
                11,
                &[(arc.service.clone(), TYPE_PTR, QU)],
                &[rec(&arc, 0, 1000)],
            ),
            near,
            true,
            IP,
            320,
        ),
        (
            query(12, &[(arc.name(), TYPE_SRV, QU)], &[rec(&arc, 1, 4501)]),
            near,
            true,
            IP,
            330,
        ),
        // Not ours; a response.
        (
            query(13, &[(dns::name("_ndi._tcp.local"), TYPE_PTR, in_)], &[]),
            near,
            true,
            IP,
            340,
        ),
        (
            dns::parse(&dns::encode_response(0, &arc.records(&me, false), &[])).unwrap(),
            near,
            true,
            IP,
            350,
        ),
        // Mixed: a QU question and a plain one.
        (
            query(
                14,
                &[
                    (arc.service.clone(), TYPE_PTR, QU),
                    (c0.name(), TYPE_TXT, in_),
                ],
                &[],
            ),
            other,
            true,
            IP,
            360,
        ),
        // The held record: multicast, QU, one-shot.
        (
            query(15, &[(group.name.clone(), TYPE_A, in_)], &[]),
            near,
            true,
            IP,
            400,
        ),
        (
            query(15, &[(group.name.clone(), TYPE_A, in_)], &[]),
            near,
            true,
            IP,
            410,
        ),
        (
            query(
                16,
                &[
                    (group.name.clone(), TYPE_ANY, QU),
                    (arc.service.clone(), TYPE_PTR, QU),
                ],
                &[],
            ),
            other,
            true,
            IP,
            420,
        ),
        (
            query(17, &[(group.name.clone(), TYPE_A, in_)], &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 9)),
            true,
            IP,
            430,
        ),
        // A second on: multicast again; one question 500 times (EachOnce, at most 64).
        (
            query(1, &[(arc.service.clone(), TYPE_PTR, in_)], &[]),
            near,
            true,
            IP,
            1100,
        ),
        (query(18, &q500, &[]), near, true, IP, 1200),
        (
            query(19, &q500, &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 11)),
            true,
            IP,
            1210,
        ),
    ]
}

/// The device's rules send what the device's responder sent: the same datagrams to the
/// same places, query after query (its rates kept), with few and many channels, with
/// nothing published, and with a held record or none.
#[test]
fn the_device_sends_what_it_sent() {
    let (group, marker) = reservation();
    for (n, publish) in [(0, false), (1, true), (128, true)] {
        // (Nothing published: the same names still asked.)
        let steps = device_steps(&device_entries(n));
        let entries = if publish {
            device_entries(n)
        } else {
            Vec::new()
        };
        for holding in [false, true] {
            let held_recs: Vec<Record> = if holding {
                vec![group.clone()]
            } else {
                Vec::new()
            };
            let held: Vec<Group> = held_recs
                .iter()
                .map(|r| Group {
                    records: vec![r.clone()],
                    extra: vec![marker.clone()],
                    with_host: false,
                })
                .collect();
            let (mut old, mut new) = (old_device::State::default(), Sent::default());
            let t0 = Instant::now();
            for (i, (q, from, on_link, iface, at)) in steps.iter().enumerate() {
                let now = t0 + Duration::from_millis(*at);
                let want = old_device::reply(
                    q, *from, &entries, "Booth", *iface, &held_recs, &marker, &mut old, now,
                );
                let got = engine_reply(
                    q,
                    *from,
                    *on_link,
                    *iface,
                    &entries,
                    &host(false),
                    &held,
                    &DEVICE,
                    &mut new,
                    now,
                );
                assert_eq!(
                    got, want,
                    "{n} channels ({publish}), held {holding}, step {i}"
                );
            }
        }
    }
}

/// Queries the NDI sources' responder hears, each rule's cases among them.
fn sources_steps(entries: &[Entry]) -> Vec<Step> {
    let s0 = entries.first().cloned().unwrap_or_else(|| source(0));
    let s1 = entries.get(1).cloned().unwrap_or_else(|| source(1));
    let svc = s0.service.clone();
    let me = studio().name();
    let near = mdns_from(Ipv4Addr::new(10, 0, 0, 9));
    let other = mdns_from(Ipv4Addr::new(10, 0, 0, 10));
    let far = mdns_from(Ipv4Addr::new(192, 0, 2, 77));
    let in_ = dns::CLASS_IN;
    let rec = |e: &Entry, i: usize, ttl: u32| {
        let mut r = e.records(&me, false)[i].clone();
        r.ttl = ttl;
        r
    };
    vec![
        // Multicast, then nothing within the second on that interface (PerRecord); on
        // the other interface, answered.
        (
            query(1, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            near,
            true,
            IP,
            0,
        ),
        (
            query(1, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            other,
            true,
            IP,
            100,
        ),
        (
            query(1, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            near,
            true,
            OTHER,
            110,
        ),
        // Only the records not sent within the second.
        (
            query(
                2,
                &[(svc.clone(), TYPE_PTR, in_), (s0.name(), TYPE_SRV, in_)],
                &[],
            ),
            near,
            true,
            IP,
            120,
        ),
        // QU on the link: to the asker, four times a second (PerAsker), whatever it asks.
        (
            query(3, &[(s0.name(), TYPE_SRV, QU)], &[]),
            near,
            true,
            IP,
            200,
        ),
        (
            query(4, &[(s1.name(), TYPE_TXT, QU)], &[]),
            near,
            true,
            IP,
            210,
        ),
        (
            query(
                5,
                &[
                    (dns::name("nobody.local"), TYPE_A, QU),
                    (me.clone(), TYPE_A, QU),
                ],
                &[],
            ),
            near,
            true,
            IP,
            220,
        ),
        (
            query(6, &[(s0.name(), TYPE_SRV, QU)], &[rec(&s0, 1, 120)]),
            near,
            true,
            IP,
            230,
        ),
        (
            query(7, &[(s0.name(), TYPE_SRV, QU)], &[]),
            near,
            true,
            IP,
            240,
        ),
        // Another asker: its own four.
        (
            query(7, &[(s0.name(), TYPE_SRV, QU)], &[]),
            other,
            true,
            IP,
            250,
        ),
        // QU from off the link: the multicast answer.
        (
            query(8, &[(s1.name(), TYPE_ANY, QU)], &[]),
            far,
            false,
            IP,
            260,
        ),
        // One-shot (Sections): the matching questions echoed, short TTLs, every
        // datagram within PACKET_MOST, as many as needed; from off the link: none.
        (
            query(
                0x1234,
                &[
                    (svc.clone(), TYPE_PTR, in_),
                    (dns::name("_x._tcp.local"), TYPE_PTR, in_),
                ],
                &[],
            ),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 11)),
            true,
            IP,
            270,
        ),
        (
            query(0x1235, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            one_shot_from(Ipv4Addr::new(192, 0, 2, 78)),
            false,
            IP,
            280,
        ),
        // A second on: one question twice (All: answered once), an SRV (the host's
        // address with it), a TXT alone, the host's address, ANY on an instance.
        (
            query(
                9,
                &[(svc.clone(), TYPE_PTR, in_), (svc.clone(), TYPE_PTR, in_)],
                &[],
            ),
            near,
            true,
            IP,
            1100,
        ),
        (
            query(10, &[(s1.name(), TYPE_SRV, in_)], &[]),
            near,
            true,
            OTHER,
            1110,
        ),
        (
            query(11, &[(s1.name(), TYPE_TXT, in_)], &[]),
            near,
            true,
            OTHER,
            1120,
        ),
        (
            query(12, &[(me.clone(), TYPE_A, in_)], &[]),
            near,
            true,
            OTHER,
            1130,
        ),
        (
            query(13, &[(s0.name(), TYPE_ANY, in_)], &[]),
            near,
            true,
            OTHER,
            1140,
        ),
        // Known answers (All, half not rounded): the PTR held back, the SRV too.
        (
            query(
                14,
                &[(svc.clone(), TYPE_PTR, QU), (s1.name(), TYPE_SRV, QU)],
                &[rec(&s0, 0, 2250), rec(&s1, 1, 60)],
            ),
            other,
            true,
            IP,
            1200,
        ),
        (
            query(15, &[(svc.clone(), TYPE_PTR, QU)], &[rec(&s0, 0, 2249)]),
            other,
            true,
            IP,
            1210,
        ),
        // Mixed QU and plain; not ours; a response.
        (
            query(
                16,
                &[(svc.clone(), TYPE_PTR, in_), (s0.name(), TYPE_TXT, QU)],
                &[],
            ),
            far,
            false,
            OTHER,
            2300,
        ),
        (
            query(
                17,
                &[(dns::name("_netaudio-arc._udp.local"), TYPE_PTR, in_)],
                &[],
            ),
            near,
            true,
            IP,
            2310,
        ),
        (
            dns::parse(&dns::encode_response(0, &s0.records(&me, false), &[])).unwrap(),
            near,
            true,
            IP,
            2320,
        ),
        // Many one-shots from one asker: four a second.
        (
            query(20, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 12)),
            true,
            IP,
            3400,
        ),
        (
            query(21, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 12)),
            true,
            IP,
            3410,
        ),
        (
            query(22, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 12)),
            true,
            IP,
            3420,
        ),
        (
            query(23, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 12)),
            true,
            IP,
            3430,
        ),
        (
            query(24, &[(svc.clone(), TYPE_PTR, in_)], &[]),
            one_shot_from(Ipv4Addr::new(10, 0, 0, 12)),
            true,
            IP,
            3440,
        ),
    ]
}

/// The NDI sources' rules send what the NDI responder sent: the same datagrams to the
/// same places, query after query (its rates kept), with few and many sources and none.
#[test]
fn the_sources_send_what_they_sent() {
    for n in [0, 2, 40] {
        let entries: Vec<Entry> = (0..n).map(source).collect();
        let steps = sources_steps(&entries);
        let (mut old, mut new) = (old_sources::State::default(), Sent::default());
        let t0 = Instant::now();
        for (i, (q, from, on_link, iface, at)) in steps.iter().enumerate() {
            let now = t0 + Duration::from_millis(*at);
            let want = old_sources::reply(
                q, *from, *on_link, *iface, &entries, "studio", &mut old, now,
            );
            let got = engine_reply(
                q,
                *from,
                *on_link,
                *iface,
                &entries,
                &studio(),
                &[],
                &SOURCES,
                &mut new,
                now,
            );
            assert_eq!(got, want, "{n} sources, step {i}");
        }
    }
}

/// Announcements and goodbyes as each side sent them: the device's host address once, in
/// the last datagram (AheadOnce), the NDI sources' in every one (Every) and never said
/// goodbye to.
#[test]
fn announcements_as_before() {
    for n in [0, 1, 128] {
        let e = device_entries(n);
        let h = host(false);
        for goodbye in [false, true] {
            for with_host in [false, true] {
                let want = old_device::announcement(&e, "Booth", IP, goodbye, with_host);
                let groups: Vec<Vec<Record>> =
                    e.iter().map(|x| x.records(&h.name(), goodbye)).collect();
                let hr = if with_host {
                    h.record(IP, goodbye)
                } else {
                    None
                };
                assert_eq!(
                    announcement(&groups, hr.as_ref(), DEVICE.host),
                    want,
                    "{n} {goodbye} {with_host}"
                );
            }
        }
    }
    for n in [0, 2, 40] {
        let e: Vec<Entry> = (0..n).map(source).collect();
        let h = studio();
        for goodbye in [false, true] {
            let want = old_sources::announce(&e, "studio", IP, u32::from(!goodbye));
            let groups: Vec<Vec<Record>> =
                e.iter().map(|x| x.records(&h.name(), goodbye)).collect();
            let hr = h.record(IP, goodbye);
            assert_eq!(
                announcement(&groups, hr.as_ref(), SOURCES.host),
                want,
                "{n} {goodbye}"
            );
        }
    }
}

/// The records themselves as each side built them.
#[test]
fn records_as_before() {
    let e: Vec<Entry> = (0..3).map(source).collect();
    let set = record_set(&e, &studio(), IP, SOURCES.lone_host);
    let mut flat: Vec<Record> = set.groups.iter().flat_map(|g| g.records.clone()).collect();
    flat.extend(set.host.clone());
    assert_eq!(flat, old_sources::records(&e, "studio", IP, 1));
    // Nothing published: no address (the NDI sources); the device's own name: answered.
    assert!(
        record_set(&[], &studio(), IP, SOURCES.lone_host)
            .host
            .is_none()
    );
    assert!(
        record_set(&[], &host(false), IP, DEVICE.lone_host)
            .host
            .is_some()
    );
}

#[test]
fn a_ptr_brings_its_srv_txt_and_the_host() {
    let entries = vec![arc(), chan(1)];
    let a = answer(
        &ask(&[(arc().service, TYPE_PTR)], false),
        &set_of(&entries),
        &DEVICE,
    );
    assert!(!a.unicast);
    let Records::Grouped(groups) = &a.records else {
        panic!("grouped")
    };
    assert_eq!(groups.len(), 1);
    let (ans, add) = &groups[0];
    assert!(matches!(&ans[0].data, RData::Ptr(n) if n[0] == "Booth"));
    assert_eq!(
        add.iter().map(|r| r.rtype).collect::<Vec<_>>(),
        [TYPE_SRV, TYPE_TXT]
    );
    assert!(matches!(a.host.as_ref().map(|h| &h.data), Some(RData::A(x)) if *x == IP));
    // An empty TXT is one empty string (DNS-SD).
    assert_eq!(add[1].data, RData::Txt(vec![Vec::new()]));
    // The SRV and TXT are unique records, the PTR shared.
    assert_eq!(ans[0].class, dns::CLASS_IN);
    assert!(add.iter().all(|r| r.class == UNIQUE));
    // Everything: every instance's SRV and TXT and the host's address, flat.
    let a = answer(
        &ask(&[(arc().service, TYPE_PTR)], false),
        &set_of(&entries),
        &SOURCES,
    );
    let Records::Flat {
        answers,
        additional,
    } = &a.records
    else {
        panic!("flat")
    };
    assert_eq!(answers.len(), 1);
    assert_eq!(
        additional.iter().map(|r| r.rtype).collect::<Vec<_>>(),
        [TYPE_SRV, TYPE_TXT, TYPE_SRV, TYPE_TXT, TYPE_A]
    );
}

#[test]
fn qu_srv_unicast_and_not_ours_empty() {
    let entries = vec![arc(), chan(1)];
    let set = set_of(&entries);
    for rules in [DEVICE, SOURCES] {
        let a = answer(&ask(&[(chan(1).name(), TYPE_SRV)], true), &set, &rules);
        assert!(a.unicast);
        assert!(!a.is_empty());
        assert!(
            answer(
                &ask(&[(dns::name("_ndi._tcp.local"), TYPE_PTR)], false),
                &set,
                &rules
            )
            .is_empty()
        );
    }
    // The host's address asked for: an answer of its own, not an additional record.
    let a = answer(&ask(&[(host(false).name(), TYPE_A)], false), &set, &DEVICE);
    assert!(matches!(&a.records, Records::Grouped(g) if g.len() == 1));
    assert!(a.host.is_none());
    // A response is never answered.
    let resp = dns::parse(&dns::encode_response(0, &set.groups[0].records, &[])).unwrap();
    assert!(
        reply(
            &resp,
            mdns_from(IP),
            true,
            IP,
            || set.clone(),
            &[],
            &DEVICE,
            &mut Sent::default(),
            Instant::now()
        )
        .is_empty()
    );
}

/// Bug run I3-1 / I3-3: 128 channels and a query repeating one question: every answer
/// there once (EachOnce), each datagram within PACKET_MOST, each PTR with its SRV.
#[test]
fn big_answers_split_and_questions_once() {
    let entries: Vec<Entry> = (0..128).map(chan).collect();
    let set = set_of(&entries);
    let qs: Vec<_> = (0..500).map(|_| (chan(0).service, TYPE_PTR)).collect();
    let q = ask(&qs, false);
    let a = answer(&q, &set, &DEVICE);
    assert!(matches!(&a.records, Records::Grouped(g) if g.len() == 128));
    let pkts = datagrams(&q, a.clone(), false, &DEVICE);
    assert!(pkts.len() > 1);
    let mut ptrs = 0;
    for p in &pkts {
        assert!(p.len() <= PACKET_MOST, "{}", p.len());
        let m = dns::parse(p).unwrap();
        assert!(
            m.records.iter().any(|r| r.rtype == TYPE_A),
            "A in every datagram"
        );
        for r in m.records.iter().filter(|r| r.rtype == TYPE_PTR) {
            let RData::Ptr(inst) = &r.data else { panic!() };
            assert!(
                m.records
                    .iter()
                    .any(|s| s.rtype == TYPE_SRV && dns::name_eq(&s.name, inst))
            );
            ptrs += 1;
        }
    }
    assert_eq!(ptrs, 128);
    // All: the question asked twice, the PTRs once (bug run 2026-12).
    let twice = ask(
        &[(chan(0).service, TYPE_PTR), (chan(0).service, TYPE_PTR)],
        false,
    );
    let a = answer(&twice, &set, &SOURCES);
    assert!(matches!(&a.records, Records::Flat { answers, .. } if answers.len() == 128));
    // A one-shot reply (Flat): every record once, in datagrams within LEGACY_MOST (K3-5),
    // its ID and its first question only (L3-2), no cache-flush bit, TTLs of 10 s at most.
    let legacy = datagrams(&q, answer(&q, &set, &DEVICE), true, &DEVICE);
    assert!(legacy.len() > 1 && legacy.len() <= LEGACY_DATAGRAMS);
    let mut once = std::collections::BTreeSet::new();
    for p in &legacy {
        assert!(p.len() <= LEGACY_MOST + 600, "{}", p.len());
        let m = dns::parse(p).unwrap();
        assert_eq!(m.id, q.id);
        assert_eq!(m.questions.len(), 1);
        for r in m.records {
            assert!(r.class & dns::CLASS_TOP_BIT == 0 && r.ttl <= 10);
            assert!(once.insert(format!("{r:?}")), "twice: {r:?}");
        }
    }
    // Sections: within PACKET_MOST, as many as needed, the questions echoed.
    let one = ask(&[(chan(0).service, TYPE_PTR)], false);
    let sections = datagrams(&one, answer(&one, &set, &SOURCES), true, &SOURCES);
    assert!(sections.len() > LEGACY_DATAGRAMS);
    for p in &sections {
        assert!(p.len() <= PACKET_MOST, "{}", p.len());
        let m = dns::parse(p).unwrap();
        assert_eq!(m.questions.len(), 1);
        assert!(
            m.records
                .iter()
                .all(|r| r.class & dns::CLASS_TOP_BIT == 0 && r.ttl <= 10)
        );
    }
}

/// Bug run 2026-12: under the NDI sources' rules too, a query repeating one question (1365
/// copies fit a 9 KB query) is answered as if asked once, and no more than
/// [`QUESTIONS_MOST`] questions of a query are looked at.
#[test]
fn a_repeated_question_is_answered_once_under_every_rule() {
    let entries: Vec<Entry> = (0..10).map(source).collect();
    let set = record_set(&entries, &studio(), IP, SOURCES.lone_host);
    let service = source(0).service;
    let asking = |questions: Vec<(Name, u16, u16)>| Message {
        id: 0,
        flags: 0,
        questions,
        records: Vec::new(),
    };
    let many = asking(vec![(service.clone(), TYPE_PTR, dns::CLASS_IN); 1365]);
    let once = asking(vec![(service.clone(), TYPE_PTR, dns::CLASS_IN)]);
    let (a, b) = (answer(&many, &set, &SOURCES), answer(&once, &set, &SOURCES));
    assert_eq!(a.records, b.records);
    assert_eq!(a.questions.len(), 1);
    let pkts = datagrams(&many, a, false, &SOURCES);
    assert_eq!(pkts, datagrams(&once, b, false, &SOURCES));
    assert!(pkts.iter().all(|p| p.len() <= PACKET_MOST));
    // A repeat's QU bit is still heard.
    let qu = asking(vec![
        (service.clone(), TYPE_PTR, dns::CLASS_IN),
        (service.clone(), TYPE_PTR, QU),
    ]);
    assert!(answer(&qu, &set, &SOURCES).unicast);
    // Past the most questions looked at: not answered.
    let mut late: Vec<(Name, u16, u16)> = (0..QUESTIONS_MOST)
        .map(|i| (dns::name(&format!("_x{i}._tcp.local")), TYPE_PTR, dns::CLASS_IN))
        .collect();
    late.push((service, TYPE_PTR, dns::CLASS_IN));
    assert!(answer(&asking(late), &set, &SOURCES).is_empty());
}

/// A record the asker already has (half our TTL left or more) isn't sent again (K3-6):
/// with PtrOnly only a PTR, with All every type.
#[test]
fn known_answers_held_back() {
    let entries = vec![arc()];
    let set = set_of(&entries);
    let recs = arc().records(&host(false).name(), false);
    for (i, qtype) in [TYPE_PTR, TYPE_SRV, TYPE_TXT].into_iter().enumerate() {
        let with = |ttl: u32| {
            let mut k = recs[i].clone();
            k.ttl = ttl;
            query(0, &[(recs[i].name.clone(), qtype, 1)], &[k])
        };
        for rules in [DEVICE, SOURCES] {
            let held = rules.known == Known::All || qtype == TYPE_PTR;
            assert_eq!(
                answer(&with(recs[i].ttl), &set, &rules).is_empty(),
                held,
                "{qtype}"
            );
            assert_eq!(
                answer(&with(recs[i].ttl / 2), &set, &rules).is_empty(),
                held,
                "{qtype}"
            );
            // Less than half left: answered.
            assert!(
                !answer(&with(recs[i].ttl / 4), &set, &rules).is_empty(),
                "{qtype}"
            );
        }
    }
    // Half of an odd TTL: rounded down with PtrOnly, not with All.
    let r = Record {
        ttl: 121,
        ..recs[0].clone()
    };
    let q = query(
        0,
        &[],
        &[Record {
            ttl: 60,
            ..r.clone()
        }],
    );
    assert!(known(&q, &r, Known::PtrOnly));
    assert!(!known(&q, &r, Known::All));
}

/// A record held for itself (a multicast group's name) is answered with its additional
/// records, in a datagram of its own, without the host's address.
#[test]
fn held_records_answered_with_their_extra() {
    let (group, marker) = reservation();
    let held = vec![Group {
        records: vec![group.clone()],
        extra: vec![marker.clone()],
        with_host: false,
    }];
    let (d, unicast) = answer_held(&ask(&[(group.name.clone(), TYPE_A)], true), &held).unwrap();
    assert!(unicast);
    let m = dns::parse(&d).unwrap();
    assert_eq!(m.records, vec![group.clone(), marker.clone()]);
    // A question asked again (or as ANY) brings no second copy of the record.
    let q = (group.name.clone(), TYPE_A);
    let again = ask(&[q.clone(), q.clone(), (group.name.clone(), TYPE_ANY), q], true);
    let (d, _) = answer_held(&again, &held).unwrap();
    assert_eq!(dns::parse(&d).unwrap().records, vec![group.clone(), marker]);
    assert!(answer_held(&ask(&[(arc().service, TYPE_PTR)], true), &held).is_none());
    // Not in the record set: its answer from there is empty.
    let a = answer(
        &ask(&[(group.name.clone(), TYPE_A)], false),
        &set_of(&[arc()]),
        &DEVICE,
    );
    assert!(a.is_empty());
}

/// A shared host address (the machine's own name) has no cache-flush bit and no goodbye;
/// a device's own name has both.
#[test]
fn shared_and_unique_host_addresses() {
    let shared = host(true).record(IP, false).unwrap();
    assert_eq!(shared.class, dns::CLASS_IN);
    assert!(host(true).record(IP, true).is_none());
    let own = host(false).record(IP, true).unwrap();
    assert_eq!((own.class, own.ttl), (UNIQUE, 0));
    assert_eq!(host(false).name(), dns::name("Booth.local"));
}

#[test]
fn only_our_names_are_looked_at() {
    let (suffixes, exact) = names_of(&[arc()], &host(false), &[]);
    let ours = |q: Message| may_be_ours(&q, &suffixes, &exact);
    assert!(ours(ask(&[(arc().service, TYPE_PTR)], false)));
    assert!(ours(ask(&[(arc().name(), TYPE_SRV)], false)));
    assert!(ours(ask(&[(dns::name("BOOTH.LOCAL"), TYPE_A)], false)));
    // The host's name only as it is, not a name under it.
    assert!(!ours(ask(&[(dns::name("x.booth.local"), TYPE_A)], false)));
    assert!(!ours(ask(
        &[(dns::name("_ndi._tcp.local"), TYPE_PTR)],
        false
    )));
}

/// PerRecord: each record at most once a second per interface (RFC 6762 §6).
#[test]
fn multicast_answers_once_a_second() {
    let entries = vec![arc()];
    let q = ask(&[(arc().service, TYPE_PTR)], false);
    let mut sent = Sent::default();
    let t0 = Instant::now();
    let from = mdns_from(Ipv4Addr::new(10, 0, 0, 9));
    let go = |sent: &mut Sent, iface: Ipv4Addr, ms: u64| {
        reply(
            &q,
            from,
            true,
            iface,
            || set_of(&entries),
            &[],
            &SOURCES,
            sent,
            t0 + Duration::from_millis(ms),
        )
    };
    let out = go(&mut sent, IP, 0);
    assert!(!out.is_empty() && out.iter().all(|(_, to)| to.is_none()));
    assert!(go(&mut sent, IP, 500).is_empty());
    // On another interface: answered there.
    assert!(!go(&mut sent, OTHER, 0).is_empty());
    assert!(!go(&mut sent, IP, 1100).is_empty());
}

/// PerRecord: a record is its data too (RFC 6762 §6): one instance's PTR multicast
/// doesn't hold back another's, never sent, within the second (bug run 2026-12).
#[test]
fn one_instances_ptr_does_not_hold_back_anothers() {
    let entries = vec![source(0), source(1)];
    let svc = entries[0].service.clone();
    let x_ptr = entries[0].records(&host(false).name(), false)[0].clone();
    let t0 = Instant::now();
    let mut sent = Sent::default();
    let mut go = |q: Message, from: Ipv4Addr, ms: u64| {
        reply(
            &q,
            mdns_from(from),
            true,
            IP,
            || set_of(&entries),
            &[],
            &SOURCES,
            &mut sent,
            t0 + Duration::from_millis(ms),
        )
    };
    // R1 holds X: only Y's PTR is multicast.
    let known = std::slice::from_ref(&x_ptr);
    let first = go(
        query(1, &[(svc.clone(), TYPE_PTR, dns::CLASS_IN)], known),
        Ipv4Addr::new(10, 0, 0, 9),
        0,
    );
    assert!(!first.is_empty());
    // R2 holds nothing, a moment later: X's PTR goes (Y's waits out its second).
    let second = go(
        query(2, &[(svc, TYPE_PTR, dns::CLASS_IN)], &[]),
        Ipv4Addr::new(10, 0, 0, 10),
        300,
    );
    let ptrs: Vec<Record> = second
        .iter()
        .flat_map(|(d, _)| dns::parse(d).unwrap().records)
        .filter(|r| r.rtype == TYPE_PTR)
        .collect();
    assert_eq!(ptrs.len(), 1);
    assert_eq!(ptrs[0].data, x_ptr.data);
}

/// Shared: QU questions get the asker a few replies a second for the same questions
/// (L3-7), and all askers together at most UNICAST_MOST_PER_SECOND (K3-4). OnLink: from
/// off the link, the multicast answer (RFC 6762 §11).
#[test]
fn unicast_replies_and_their_limits() {
    let entries = vec![arc()];
    let q = ask(&[(arc().service, TYPE_PTR)], true);
    let t0 = Instant::now();
    let from = mdns_from(Ipv4Addr::new(10, 0, 0, 9));
    let mut sent = Sent::default();
    for i in 0..UNICAST_REPEATS_PER_SECOND {
        let out = reply(
            &q,
            from,
            true,
            IP,
            || set_of(&entries),
            &[],
            &DEVICE,
            &mut sent,
            t0,
        );
        assert!(
            !out.is_empty() && out.iter().all(|(_, to)| *to == Some(from)),
            "{i}"
        );
    }
    assert!(
        reply(
            &q,
            from,
            true,
            IP,
            || set_of(&entries),
            &[],
            &DEVICE,
            &mut sent,
            t0
        )
        .is_empty()
    );
    let later = t0 + Duration::from_millis(1100);
    assert!(
        !reply(
            &q,
            from,
            true,
            IP,
            || set_of(&entries),
            &[],
            &DEVICE,
            &mut sent,
            later
        )
        .is_empty()
    );
    let mut sent = Sent::default();
    let mut n = 0;
    for i in 0..200u32 {
        let from = mdns_from(Ipv4Addr::from(0x0a00_0100 + i));
        n += usize::from(
            !reply(
                &q,
                from,
                true,
                IP,
                || set_of(&entries),
                &[],
                &DEVICE,
                &mut sent,
                t0,
            )
            .is_empty(),
        );
    }
    assert_eq!(n, UNICAST_MOST_PER_SECOND);
    // PerAsker(4) and OnLink.
    let mut sent = Sent::default();
    let mut n = 0;
    for _ in 0..10 {
        n += usize::from(
            !reply(
                &q,
                from,
                true,
                IP,
                || set_of(&entries),
                &[],
                &SOURCES,
                &mut sent,
                t0,
            )
            .is_empty(),
        );
    }
    assert_eq!(n, 4);
    let far = mdns_from(Ipv4Addr::new(192, 0, 2, 77));
    let out = reply(
        &q,
        far,
        false,
        IP,
        || set_of(&entries),
        &[],
        &SOURCES,
        &mut Sent::default(),
        t0,
    );
    assert!(!out.is_empty() && out.iter().all(|(_, to)| to.is_none()));
}

/// A one-shot query (from another port than 5353): its own reply every time (J3-3), its
/// ID echoed; from off the link: none with OnLink (the records not even built).
#[test]
fn one_shot_queries() {
    let entries = vec![arc()];
    let mut q = ask(&[(arc().service, TYPE_PTR)], false);
    q.id = 0x1234;
    let t0 = Instant::now();
    let from = one_shot_from(Ipv4Addr::new(10, 0, 0, 9));
    for rules in [DEVICE, SOURCES] {
        let mut sent = Sent::default();
        let out = reply(
            &q,
            from,
            true,
            IP,
            || set_of(&entries),
            &[],
            &rules,
            &mut sent,
            t0,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, Some(from));
        let m = dns::parse(&out[0].0).unwrap();
        assert_eq!(m.id, 0x1234);
        assert!(m.records.iter().all(|r| r.ttl <= 10));
        // Not held back by a multicast answer just sent (J3-3).
        let mc = ask(&[(arc().service, TYPE_PTR)], false);
        assert!(
            !reply(
                &mc,
                mdns_from(Ipv4Addr::new(10, 0, 0, 8)),
                true,
                IP,
                || set_of(&entries),
                &[],
                &rules,
                &mut sent,
                t0
            )
            .is_empty()
        );
        assert!(
            !reply(
                &q,
                from,
                true,
                IP,
                || set_of(&entries),
                &[],
                &rules,
                &mut sent,
                t0
            )
            .is_empty()
        );
    }
    let far = one_shot_from(Ipv4Addr::new(192, 0, 2, 77));
    let out = reply(
        &q,
        far,
        false,
        IP,
        || panic!("built"),
        &[],
        &SOURCES,
        &mut Sent::default(),
        t0,
    );
    assert!(out.is_empty());
    // Anywhere: answered.
    let out = reply(
        &q,
        far,
        false,
        IP,
        || set_of(&entries),
        &[],
        &DEVICE,
        &mut Sent::default(),
        t0,
    );
    assert_eq!(out.len(), 1);
}

/// Announcements wait their turn: a burst at most every BURST_EVERY, each name again a
/// second on, once (K1-4, K3-3).
#[test]
fn announcements_merge_and_wait() {
    let t0 = Instant::now();
    let mut p = Schedule::new(2);
    p.add(["a".to_owned(), "b".to_owned()]);
    p.add(["A".to_owned()]);
    assert_eq!(p.due(t0), Some(vec!["a".to_owned(), "b".to_owned()]));
    p.add(["c".to_owned()]);
    assert_eq!(p.due(t0 + Duration::from_millis(100)), None);
    assert_eq!(
        p.due(t0 + Duration::from_millis(300)),
        Some(vec!["c".to_owned()])
    );
    assert_eq!(p.due(t0 + Duration::from_millis(600)), None);
    let again = p.due(t0 + Duration::from_millis(1100)).unwrap();
    assert_eq!(again, vec!["a".to_owned(), "b".to_owned()]);
    // c a second after its own first (bug run 2026-12: it went with a and b).
    assert_eq!(
        p.due(t0 + Duration::from_millis(1350)),
        Some(vec!["c".to_owned()])
    );
    // Twice in all, not again.
    assert_eq!(p.due(t0 + Duration::from_millis(5000)), None);
}

/// A name first announced while others wait to go again waits its own second, not
/// theirs (RFC 6762 §8.3; bug run 2026-12).
#[test]
fn each_name_waits_its_own_second() {
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let mut p = Schedule::new(2);
    p.add(["a".to_owned()]);
    assert_eq!(p.due(t0), Some(vec!["a".to_owned()]));
    p.add(["c".to_owned()]);
    assert_eq!(p.due(at(750)), Some(vec!["c".to_owned()]));
    assert_eq!(p.due(at(1000)), Some(vec!["a".to_owned()]));
    assert_eq!(p.due(at(1500)), None);
    assert_eq!(p.due(at(1750)), Some(vec!["c".to_owned()]));
    assert_eq!(p.due(at(5000)), None);
}

/// Three times (the DNS-SD services' announcer): a second apart, then no more.
#[test]
fn announcements_three_times() {
    let t0 = Instant::now();
    let mut p = Schedule::new(3);
    p.add(["x".to_owned()]);
    assert!(p.due(t0).is_some());
    assert!(p.due(t0 + Duration::from_millis(900)).is_none());
    assert!(p.due(t0 + Duration::from_millis(1000)).is_some());
    assert!(p.due(t0 + Duration::from_millis(1900)).is_none());
    assert!(p.due(t0 + Duration::from_millis(2000)).is_some());
    assert!(p.due(t0 + Duration::from_millis(9000)).is_none());
}
