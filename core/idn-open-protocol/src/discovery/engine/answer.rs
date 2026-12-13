//! The pure parts of the responder: the records it answers with, the answer to a query,
//! datagrams within size, one-shot replies and the rates it keeps to (RFC 6762, RFC 6763).
//! No sockets and no clock here: the time is given.
//!
//! Where IDN's responders answered differently before they shared this engine, the
//! difference is a choice in [`Rules`], each user keeping what it sent: the device
//! (`idn-aoip-device`) [`Rules::DEVICE`], the NDI sources and the DNS-SD services
//! [`Rules::SOURCES`].

use crate::discovery::MDNS_PORT;
use crate::discovery::dns::{self, Message, Name, RData, Record};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

/// The most a reply or announcement datagram carries (RFC 6762 §17: an mDNS packet fits
/// the link's MTU unless it can't be split; bug run I3-1: one datagram of every record was
/// 21 KB at 64 channels and over 64 KB, never sent, at 128).
pub const PACKET_MOST: usize = 1400;
/// Questions of one query looked at, under every [`Questions`] rule (bug run I3-3: a 9 KB
/// query repeating one question 1300 times made megabyte replies; bug run 2026-12: under
/// [`Questions::All`] too).
pub const QUESTIONS_MOST: usize = 64;
/// The largest [`OneShot::Flat`] reply datagram (RFC 6762 §17).
pub const LEGACY_MOST: usize = 8900;
/// The most datagrams of one [`OneShot::Flat`] reply (a one-shot resolver reads the first).
pub const LEGACY_DATAGRAMS: usize = 4;
/// [`UnicastLimit::Shared`]: the most unicast replies a second, all askers together (bug
/// run K3-4: a spoofed 45-byte query brought 21 KB to anyone, as often as asked).
pub const UNICAST_MOST_PER_SECOND: usize = 64;
/// [`UnicastLimit::Shared`]: the most bytes of unicast replies a second, all askers
/// together (bug run L3-2).
pub const UNICAST_BYTES_PER_SECOND: usize = 256 << 10;
/// [`UnicastLimit::Shared`]: replies to one asker for the same questions a second (a
/// lookup asks again when an answer is lost: bug run L3-7).
pub const UNICAST_REPEATS_PER_SECOND: usize = 3;
/// The TTL of the host's address record (RFC 6762 §10: 120 s for host names).
pub const HOST_TTL: u32 = 120;

/// The class of a unique record: the cache-flush bit set (RFC 6762 §10.2).
pub const UNIQUE: u16 = dns::CLASS_IN | dns::CLASS_TOP_BIT;

/// RFC 6762 §6's one second, and the window of every rate here.
const SECOND: Duration = Duration::from_secs(1);

/// Which questions of a query are looked at, and which count as answered (for the QU bit
/// and the questions a [`OneShot::Sections`] reply echoes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Questions {
    /// Each question once, at most [`QUESTIONS_MOST`], each record once in the answer; a
    /// question counts when it added a record. The device (bug run I3-3).
    EachOnce,
    /// Every question as asked (but one asked again is answered once, and at most
    /// [`QUESTIONS_MOST`]); a question counts when a record matched it, even one the asker
    /// holds. The NDI sources and the DNS-SD services, as the NDI responder always
    /// answered.
    All,
}

/// Which records the asker already holds (RFC 6762 §7.1) are held back. Held: among its
/// known answers with at least half our TTL left, as [`known`] says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    /// PTR records only, half the TTL rounded down (a known TTL of 60 holds back a TTL of
    /// 121). The device, as bug run K3-6 made it.
    PtrOnly,
    /// Every answer record, half the TTL not rounded (a known TTL of 60 doesn't hold back
    /// a TTL of 121). The NDI sources and the DNS-SD services.
    All,
}

/// Which additional records ride along with the answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Additional {
    /// A PTR brings its own instance's SRV and TXT; the host's address goes with every
    /// answer unless asked for itself. Each answer and its additional records stay in one
    /// datagram. The device.
    Instance,
    /// A PTR brings every instance's SRV and TXT and the host's address; an SRV brings the
    /// host's address; a TXT or an address nothing. Records are kept together per instance
    /// when packed. The NDI sources and the DNS-SD services, as the NDI responder always
    /// answered.
    Everything,
}

/// Where the host's address record goes in the datagrams.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlace {
    /// Ahead of the other additional records in every answer datagram; in an announcement
    /// once, at its end (the last datagram). The device.
    AheadOnce,
    /// After the other records in every datagram: an answer when asked for or announced,
    /// else an additional record. The NDI sources and the DNS-SD services.
    Every,
}

/// Which askers get a reply of their own (QU questions, one-shot queries).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    /// Any asker. The device, on its one interface.
    Anywhere,
    /// Only an asker on one of this host's networks (RFC 6762 §11: an off-link, spoofable,
    /// sender must not make the host a reflector): a one-shot query from off the link is
    /// not answered, a QU question from there gets the multicast answer. The NDI sources
    /// and the DNS-SD services.
    OnLink,
}

/// How often replies go to askers alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnicastLimit {
    /// All askers together at most [`UNICAST_MOST_PER_SECOND`] replies and
    /// [`UNICAST_BYTES_PER_SECOND`] bytes a second, one asker at most
    /// [`UNICAST_REPEATS_PER_SECOND`] for the same questions. The device (bug runs K3-4,
    /// L3-2, L3-7; its own lookups ask for many instances at once from one address).
    Shared,
    /// This many replies a second to one asker's address, whatever it asks; a query that
    /// would be answered to the asker counts even when nothing is left to send. The NDI
    /// sources and the DNS-SD services: 4.
    PerAsker(u32),
}

/// How often an answer is multicast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MulticastLimit {
    /// A question answered by multicast isn't answered by multicast again within the
    /// second (its query's other questions are); a QU query isn't held back. The device
    /// (bug run I3-3).
    PerQuestion,
    /// A record (name, type and data) isn't multicast again on an interface within the second
    /// (RFC 6762 §6), and a query all of whose questions were so answered costs nothing.
    /// The NDI sources and the DNS-SD services (R1-93).
    PerRecord,
}

/// The form of the reply to a one-shot ("legacy") query from another port than 5353
/// (RFC 6762 §6.7). Both echo its ID and send TTLs of at most 10 s without the
/// cache-flush bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShot {
    /// Its first question echoed, every record once as an answer (no additional section),
    /// in datagrams of up to [`LEGACY_MOST`] bytes, at most [`LEGACY_DATAGRAMS`]. The
    /// device (bug runs K3-5, L3-2).
    Flat,
    /// The questions that brought an answer echoed, answers and additional records in
    /// their sections, datagrams of up to [`PACKET_MOST`] bytes (never fragmented), as
    /// many as needed. The NDI sources (IDN's own browser asks this way, of hosts with
    /// many sources) and the DNS-SD services (their finder asks this way).
    Sections,
}

/// How a responder answers: what differed between IDN's responders, each kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// Which questions are looked at.
    pub questions: Questions,
    /// Which known answers are held back.
    pub known: Known,
    /// Which additional records go along.
    pub additional: Additional,
    /// Where the host's address goes.
    pub host: HostPlace,
    /// Who gets a reply of its own.
    pub reach: Reach,
    /// How often replies go to askers alone.
    pub unicast: UnicastLimit,
    /// How often answers are multicast.
    pub multicast: MulticastLimit,
    /// The form of one-shot replies.
    pub one_shot: OneShot,
    /// The host's address is answered even while no instance is published: the device
    /// (its name is its own), as it always was; not the NDI sources or the DNS-SD services
    /// (the system's responder answers for the machine's name).
    pub lone_host: bool,
}

impl Rules {
    /// The device's (`idn-aoip-device`), as its responder always answered.
    pub const DEVICE: Rules = Rules {
        questions: Questions::EachOnce,
        known: Known::PtrOnly,
        additional: Additional::Instance,
        host: HostPlace::AheadOnce,
        reach: Reach::Anywhere,
        unicast: UnicastLimit::Shared,
        multicast: MulticastLimit::PerQuestion,
        one_shot: OneShot::Flat,
        lone_host: true,
    };

    /// The NDI sources', as their responder always answered; the DNS-SD services take
    /// them too.
    pub const SOURCES: Rules = Rules {
        questions: Questions::All,
        known: Known::All,
        additional: Additional::Everything,
        host: HostPlace::Every,
        reach: Reach::OnLink,
        unicast: UnicastLimit::PerAsker(4),
        multicast: MulticastLimit::PerRecord,
        one_shot: OneShot::Sections,
        lone_host: false,
    };
}

/// The TTLs of an instance's PTR, SRV and TXT records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ttls {
    /// Its PTR's.
    pub ptr: u32,
    /// Its SRV's.
    pub srv: u32,
    /// Its TXT's.
    pub txt: u32,
}

impl Ttls {
    /// DNS-SD's usual ones (RFC 6762 §10): 75 minutes for PTR and TXT, 2 for the SRV.
    pub const STANDARD: Ttls = Ttls {
        ptr: 4500,
        srv: 120,
        txt: 4500,
    };

    /// One TTL for all three.
    pub const fn all(ttl: u32) -> Ttls {
        Ttls {
            ptr: ttl,
            srv: ttl,
            txt: ttl,
        }
    }
}

/// One instance published: `<instance>.<service>` at a port of the host, with its TXT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The service type's labels (`_ndi`, `_tcp`, `local`).
    pub service: Name,
    /// The instance's name: one label, whatever it holds (dots, brackets).
    pub instance: String,
    /// The port it listens on.
    pub port: u16,
    /// Its TXT strings (none: one empty string, as DNS-SD has it).
    pub txt: Vec<Vec<u8>>,
    /// Its records' TTLs.
    pub ttl: Ttls,
}

impl Entry {
    /// Its full name: the instance label, then the service type's.
    pub fn name(&self) -> Name {
        let mut n = vec![self.instance.clone()];
        n.extend(self.service.iter().cloned());
        n
    }

    /// The key an announcement names it by (case is ignored where it is compared).
    pub fn key(&self) -> String {
        format!("{:?}", self.name())
    }

    /// Its PTR, SRV and TXT records, in that order, the SRV naming `host` (`goodbye`: TTL
    /// 0). The PTR is shared; the SRV and TXT are unique (cache-flush bit).
    pub fn records(&self, host: &Name, goodbye: bool) -> Vec<Record> {
        let t = |ttl: u32| if goodbye { 0 } else { ttl };
        let name = self.name();
        vec![
            Record {
                name: self.service.clone(),
                rtype: dns::TYPE_PTR,
                class: dns::CLASS_IN,
                ttl: t(self.ttl.ptr),
                data: RData::Ptr(name.clone()),
            },
            Record {
                name: name.clone(),
                rtype: dns::TYPE_SRV,
                class: UNIQUE,
                ttl: t(self.ttl.srv),
                data: RData::Srv {
                    priority: 0,
                    weight: 0,
                    port: self.port,
                    target: host.clone(),
                },
            },
            Record {
                name,
                rtype: dns::TYPE_TXT,
                class: UNIQUE,
                ttl: t(self.ttl.txt),
                data: RData::Txt(if self.txt.is_empty() {
                    vec![Vec::new()]
                } else {
                    self.txt.clone()
                }),
            },
        ]
    }
}

/// The host the SRV records name, and how its address record is published.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Host {
    /// Its label: `studio` of `studio.local`.
    pub label: String,
    /// The name is the machine's own, which the system's responder owns too: its address
    /// is published as a shared record (no cache-flush bit, which would evict the host's
    /// other addresses) and never said goodbye to. A name of the responder's own (a
    /// device's) is unique: cache-flush bit set, and a goodbye when it goes.
    pub shared: bool,
}

impl Host {
    /// `<label>.local`.
    pub fn name(&self) -> Name {
        dns::name(&format!("{}.local", self.label))
    }

    /// Its address record on the interface with the address `addr` (`goodbye`: TTL 0;
    /// none then for a shared one).
    pub fn record(&self, addr: Ipv4Addr, goodbye: bool) -> Option<Record> {
        if goodbye && self.shared {
            return None;
        }
        Some(Record {
            name: self.name(),
            rtype: dns::TYPE_A,
            class: if self.shared { dns::CLASS_IN } else { UNIQUE },
            ttl: if goodbye { 0 } else { HOST_TTL },
            data: RData::A(addr),
        })
    }
}

/// Records answered together: an instance's PTR, SRV and TXT, or a record a responder
/// holds for itself (a multicast group's name) with its additional records.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Group {
    /// The records answered when asked for by name and type.
    pub records: Vec<Record>,
    /// Sent along as additional records with any of them; never answered by themselves.
    pub extra: Vec<Record>,
    /// The host's address goes along when one of these is answered (an SRV names it).
    pub with_host: bool,
}

/// What a responder answers with on one interface.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordSet {
    /// Its instances' groups of records.
    pub groups: Vec<Group>,
    /// The host's address record on that interface (none while nothing is published).
    pub host: Option<Record>,
}

/// The record set of `entries` (their SRVs naming `host`) on the interface with the
/// address `addr`; the host's address only with entries, or with `lone_host`
/// ([`Rules::lone_host`]).
pub fn record_set(entries: &[Entry], host: &Host, addr: Ipv4Addr, lone_host: bool) -> RecordSet {
    let target = host.name();
    RecordSet {
        groups: entries
            .iter()
            .map(|e| Group {
                records: e.records(&target, false),
                extra: Vec::new(),
                with_host: true,
            })
            .collect(),
        host: if entries.is_empty() && !lone_host {
            None
        } else {
            host.record(addr, false)
        },
    }
}

/// The records of an answer, as [`Rules::additional`] gathers them.
#[derive(Debug, Clone, PartialEq)]
pub enum Records {
    /// [`Additional::Instance`]: each answer with its additional records.
    Grouped(Vec<(Vec<Record>, Vec<Record>)>),
    /// [`Additional::Everything`]: the answers and the additional records as the questions
    /// brought them, in order.
    Flat {
        /// The answers.
        answers: Vec<Record>,
        /// The additional records.
        additional: Vec<Record>,
    },
}

/// The answer to a query.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// Its records.
    pub records: Records,
    /// [`Additional::Instance`]: the host's address, an additional record of every
    /// datagram (none when it was asked for itself).
    pub host: Option<Record>,
    /// A question with the QU bit counted as answered.
    pub unicast: bool,
    /// The questions that counted as answered (as [`Rules::questions`] counts).
    pub questions: Vec<(Name, u16, u16)>,
}

impl Answer {
    /// No answer record.
    pub fn is_empty(&self) -> bool {
        match &self.records {
            Records::Grouped(g) => g.is_empty(),
            Records::Flat { answers, .. } => answers.is_empty(),
        }
    }

    /// Keeps the answers `keep` says yes to (with [`Records::Grouped`], their additional
    /// records go with them).
    fn retain_answers(&mut self, mut keep: impl FnMut(&Record) -> bool) {
        match &mut self.records {
            Records::Grouped(g) => g.retain(|(a, _)| a.iter().all(&mut keep)),
            Records::Flat { answers, .. } => answers.retain(|r| keep(r)),
        }
    }
}

/// Whether the asker of `q` already holds `r` (RFC 6762 §7.1: among its known answers
/// with at least half our TTL left), half counted as `how` says. Not whether `how` looks
/// at `r`'s type.
pub fn known(q: &Message, r: &Record, how: Known) -> bool {
    q.records.iter().any(|k| {
        k.rtype == r.rtype
            && dns::name_eq(&k.name, &r.name)
            && k.data == r.data
            && match how {
                Known::PtrOnly => k.ttl >= r.ttl / 2,
                Known::All => 2 * u64::from(k.ttl) >= u64::from(r.ttl),
            }
    })
}

/// The answer to the query `q` from `set` under `rules`: the records asked for by name
/// and type (or ANY) that the asker doesn't hold (as [`Rules::known`] says), with their
/// additional records (as [`Rules::additional`] says). Empty when nothing is ours.
pub fn answer(q: &Message, set: &RecordSet, rules: &Rules) -> Answer {
    let each_once = rules.questions == Questions::EachOnce;
    let instance = rules.additional == Additional::Instance;
    let mut grouped: Vec<(Vec<Record>, Vec<Record>)> = Vec::new();
    let (mut answers, mut additional): (Vec<Record>, Vec<Record>) = (Vec::new(), Vec::new());
    let mut questions = Vec::new();
    let mut unicast = false;
    // Each record once (EachOnce): its type and owner (a PTR's target, else its name).
    let mut seen: BTreeSet<String> = BTreeSet::new();
    // The questions looked at, and whether each counted.
    let mut asked: HashMap<String, bool> = HashMap::new();
    let (mut host_asked, mut host_wanted) = (false, false);
    let fits = |r: &Record, name: &Name, qtype: u16| {
        dns::name_eq(name, &r.name) && (qtype == r.rtype || qtype == dns::TYPE_ANY)
    };
    let held_back = |r: &Record| match rules.known {
        Known::All => known(q, r, Known::All),
        Known::PtrOnly => r.rtype == dns::TYPE_PTR && known(q, r, Known::PtrOnly),
    };
    let owner = |r: &Record| match &r.data {
        RData::Ptr(t) => format!("{} {t:?}", r.rtype),
        _ => format!("{} {:?}", r.rtype, r.name),
    };
    // Each question once, under every rule (bug run 2026-12: a query repeating one
    // question 1365 times held the responder for seconds; All answered every copy).
    for (name, qtype, qclass) in q.questions.iter().take(QUESTIONS_MOST) {
        let key = format!("{name:?}/{qtype}").to_ascii_lowercase();
        if let Some(&counted) = asked.get(&key) {
            // (All: a repeat's QU bit still counts, as when it was answered again.)
            if !each_once && counted {
                unicast |= qclass & dns::CLASS_TOP_BIT != 0;
            }
            continue;
        }
        let (mut matched, mut added, mut any_ptr, mut any_srv) = (false, false, false, false);
        for g in &set.groups {
            for (ri, r) in g.records.iter().enumerate() {
                if !fits(r, name, *qtype) {
                    continue;
                }
                matched = true;
                any_ptr |= r.rtype == dns::TYPE_PTR;
                any_srv |= r.rtype == dns::TYPE_SRV;
                if held_back(r) || (each_once && !seen.insert(owner(r))) {
                    continue;
                }
                added = true;
                if instance {
                    let mut add: Vec<Record> = Vec::new();
                    if r.rtype == dns::TYPE_PTR {
                        add.extend(
                            g.records
                                .iter()
                                .enumerate()
                                .filter(|(i, _)| *i != ri)
                                .map(|(_, x)| x.clone()),
                        );
                    }
                    add.extend(g.extra.iter().cloned());
                    host_wanted |= g.with_host;
                    grouped.push((vec![r.clone()], add));
                } else {
                    answers.push(r.clone());
                }
            }
        }
        if let Some(h) = &set.host
            && fits(h, name, *qtype)
        {
            matched = true;
            host_asked = true;
            if !held_back(h) && (!each_once || seen.insert(owner(h))) {
                added = true;
                if instance {
                    grouped.push((vec![h.clone()], Vec::new()));
                } else {
                    answers.push(h.clone());
                }
            }
        }
        if !instance {
            // As the NDI responder had it: what this question's matches bring, whether or
            // not the asker holds them.
            if any_ptr {
                let all = set
                    .groups
                    .iter()
                    .filter(|g| g.with_host)
                    .flat_map(|g| g.records.iter())
                    .chain(set.host.iter());
                additional.extend(all.filter(|r| r.rtype != dns::TYPE_PTR).cloned());
            } else if any_srv {
                additional.extend(set.host.iter().cloned());
            }
        }
        let counts = if each_once { added } else { matched };
        if counts {
            questions.push((name.clone(), *qtype, *qclass));
            unicast |= qclass & dns::CLASS_TOP_BIT != 0;
        }
        asked.insert(key, counts);
    }
    Answer {
        records: if instance {
            Records::Grouped(grouped)
        } else {
            Records::Flat {
                answers,
                additional,
            }
        },
        host: if instance && host_wanted && !host_asked {
            set.host.clone()
        } else {
            None
        },
        unicast,
        questions,
    }
}

/// The answer to the query `q` from records a responder holds for itself (`held`: the
/// device's multicast groups, §2.6 of idn-aoip-device, their only user), as the device
/// always answered them: every question looked at, no known answers, one datagram of the
/// answers with the groups' additional records; and whether a question that brought one
/// had the QU bit. `None` when nothing is held or asked.
pub fn answer_held(q: &Message, held: &[Group]) -> Option<(Vec<u8>, bool)> {
    if q.is_response() || held.is_empty() {
        return None;
    }
    let mut answers = Vec::new();
    let mut extra: Vec<Record> = Vec::new();
    let mut unicast = false;
    for (name, qtype, qclass) in &q.questions {
        for g in held {
            for r in &g.records {
                if dns::name_eq(name, &r.name) && (*qtype == r.rtype || *qtype == dns::TYPE_ANY) {
                    // Each record once: a query repeating one question (a few bytes each
                    // with name compression) no longer multiplies the answer (bug run
                    // 2026-12).
                    if !answers.contains(r) {
                        answers.push(r.clone());
                    }
                    unicast |= qclass & dns::CLASS_TOP_BIT != 0;
                    for x in &g.extra {
                        if !extra.contains(x) {
                            extra.push(x.clone());
                        }
                    }
                }
            }
        }
    }
    (!answers.is_empty()).then(|| (dns::encode_response(0, &answers, &extra), unicast))
}

/// Builds one DNS message from (answers, additional records).
pub type Encoder<'a> = &'a dyn Fn(&[Record], &[Record]) -> Vec<u8>;

/// Records in datagrams of at most [`PACKET_MOST`] bytes, made by `encode`: each group
/// (answers and their additional records) kept in one datagram, `extra_answers` after the
/// answers of every one, `extra_additional` (the host's address) ahead of the additional
/// records of every one (`extra_first`) or after them.
pub fn pack(
    groups: &[(Vec<Record>, Vec<Record>)],
    extra_answers: &[Record],
    extra_additional: &[Record],
    extra_first: bool,
    encode: Encoder,
) -> Vec<Vec<u8>> {
    let build = |ga: &[Record], gd: &[Record]| {
        let a: Vec<Record> = ga.iter().chain(extra_answers).cloned().collect();
        let d: Vec<Record> = if extra_first {
            extra_additional.iter().chain(gd).cloned().collect()
        } else {
            gd.iter().chain(extra_additional).cloned().collect()
        };
        encode(&a, &d)
    };
    let mut out = Vec::new();
    let (mut cur_a, mut cur_d): (Vec<Record>, Vec<Record>) = (Vec::new(), Vec::new());
    for (ga, gd) in groups {
        let (mut try_a, mut try_d) = (cur_a.clone(), cur_d.clone());
        try_a.extend(ga.iter().cloned());
        try_d.extend(gd.iter().cloned());
        if (!cur_a.is_empty() || !cur_d.is_empty()) && build(&try_a, &try_d).len() > PACKET_MOST {
            out.push(build(&cur_a, &cur_d));
            (cur_a, cur_d) = (ga.clone(), gd.clone());
        } else {
            (cur_a, cur_d) = (try_a, try_d);
        }
    }
    if !cur_a.is_empty() || !cur_d.is_empty() || !extra_answers.is_empty() {
        out.push(build(&cur_a, &cur_d));
    }
    out
}

/// A response, ID 0, without questions.
fn plain(a: &[Record], d: &[Record]) -> Vec<u8> {
    dns::encode_response(0, a, d)
}

/// Flat answers and additional records grouped per instance (a PTR's target, else the
/// record's name), as the NDI responder packed them; the address records (the host's) go
/// apart, for every datagram: (groups, address answers, address additional records).
fn by_instance(
    answers: &[Record],
    additional: &[Record],
) -> (Vec<(Vec<Record>, Vec<Record>)>, Vec<Record>, Vec<Record>) {
    let key = |r: &Record| match &r.data {
        RData::Ptr(t) => Some(t.join(".").to_lowercase()),
        RData::A(_) => None,
        _ => Some(r.name.join(".").to_lowercase()),
    };
    let a_ans: Vec<Record> = answers
        .iter()
        .filter(|r| key(r).is_none())
        .cloned()
        .collect();
    let a_add: Vec<Record> = additional
        .iter()
        .filter(|r| key(r).is_none())
        .cloned()
        .collect();
    let mut groups: Vec<(String, Vec<Record>, Vec<Record>)> = Vec::new();
    for (r, in_ans) in answers
        .iter()
        .map(|r| (r, true))
        .chain(additional.iter().map(|r| (r, false)))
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
    let groups = groups.into_iter().map(|(_, a, d)| (a, d)).collect();
    (groups, a_ans, a_add)
}

/// An announcement (or, with TTLs 0, a goodbye): each group's records as answers, kept
/// together, in datagrams of at most [`PACKET_MOST`] bytes; `host` (the host's address)
/// where `place` puts it. Nothing when there are no groups.
pub fn announcement(
    groups: &[Vec<Record>],
    host: Option<&Record>,
    place: HostPlace,
) -> Vec<Vec<u8>> {
    if groups.is_empty() {
        return Vec::new();
    }
    let mut g: Vec<(Vec<Record>, Vec<Record>)> =
        groups.iter().map(|r| (r.clone(), Vec::new())).collect();
    match place {
        HostPlace::AheadOnce => {
            g.extend(host.map(|h| (vec![h.clone()], Vec::new())));
            pack(&g, &[], &[], true, &plain)
        }
        HostPlace::Every => pack(
            &g,
            host.map(std::slice::from_ref).unwrap_or(&[]),
            &[],
            false,
            &plain,
        ),
    }
}

/// The [`OneShot::Flat`] reply to the one-shot query `q`, from the multicast-form
/// datagrams `packets`: its ID and first question echoed (bug run L3-2: 64 long ones
/// repeated in every datagram), every record once, without the cache-flush bit and with a
/// TTL of at most 10 s, in as few datagrams as fit [`LEGACY_MOST`] bytes (bug run K3-5:
/// one datagram of 50–100 KB, past RFC 6762 §17's 9000, or not sent at all), at most
/// [`LEGACY_DATAGRAMS`].
pub fn legacy_flat(q: &Message, packets: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let questions: Vec<(Name, u16, u16)> = q.questions.iter().take(1).cloned().collect();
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
    let encode = |part: &[Record]| dns::encode_response_with_questions(q.id, &questions, part, &[]);
    let mut out = Vec::new();
    let mut part: Vec<Record> = Vec::new();
    for r in records {
        part.push(r);
        if part.len() > 1 && encode(part.as_slice()).len() > LEGACY_MOST {
            let last = part.pop().expect("two or more");
            out.push(encode(part.as_slice()));
            part = vec![last];
        }
    }
    if !part.is_empty() {
        out.push(encode(part.as_slice()));
    }
    out.truncate(LEGACY_DATAGRAMS);
    out
}

/// A record as a one-shot reply carries it: TTL at most 10 s, no cache-flush bit.
fn one_shot_record(r: &mut Record) {
    r.ttl = r.ttl.min(10);
    r.class &= !dns::CLASS_TOP_BIT;
}

/// The datagrams of the answer `a` to `q` (`legacy`: a one-shot query, answered in the
/// form [`Rules::one_shot`] says).
pub fn datagrams(q: &Message, a: Answer, legacy: bool, rules: &Rules) -> Vec<Vec<u8>> {
    let extra_first = rules.host == HostPlace::AheadOnce;
    let (mut groups, mut extra_ans, mut extra_add) = match a.records {
        Records::Grouped(g) => (g, Vec::new(), a.host.into_iter().collect::<Vec<Record>>()),
        Records::Flat {
            answers,
            mut additional,
        } => {
            // As the NDI responder had it: an additional record that is an answer too
            // only once, as an answer; repeats in a row once. (Looked up in a set: a
            // search of the answers for each was quadratic, bug run 2026-12.)
            let answered: HashSet<&Record> = answers.iter().collect();
            additional.retain(|r| !answered.contains(r));
            additional.dedup();
            by_instance(&answers, &additional)
        }
    };
    if !legacy {
        return pack(&groups, &extra_ans, &extra_add, extra_first, &plain);
    }
    match rules.one_shot {
        OneShot::Flat => legacy_flat(
            q,
            &pack(&groups, &extra_ans, &extra_add, extra_first, &plain),
        ),
        OneShot::Sections => {
            for (ga, gd) in &mut groups {
                ga.iter_mut().for_each(one_shot_record);
                gd.iter_mut().for_each(one_shot_record);
            }
            extra_ans.iter_mut().for_each(one_shot_record);
            extra_add.iter_mut().for_each(one_shot_record);
            let qs = &a.questions;
            pack(
                &groups,
                &extra_ans,
                &extra_add,
                extra_first,
                &|x: &[Record], y: &[Record]| dns::encode_response_with_questions(q.id, qs, x, y),
            )
        }
    }
}

/// Whether a question of `q` may be for records under these names: its name ends with one
/// of `suffixes` (service types: their instances too) or is one of `exact` (the host's
/// name, held records' names). Most queries on a network are for others: they are
/// skipped before any record is built (R1-100).
pub fn may_be_ours(q: &Message, suffixes: &[Name], exact: &[Name]) -> bool {
    /// Whether the name `n` ends with the labels `tail` (case ignored).
    fn ends_with(n: &[String], tail: &[String]) -> bool {
        n.len() >= tail.len()
            && n[n.len() - tail.len()..]
                .iter()
                .zip(tail)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
    q.questions.iter().any(|(n, _, _)| {
        suffixes.iter().any(|t| ends_with(n, t)) || exact.iter().any(|t| dns::name_eq(n, t))
    })
}

/// What a responder sent lately, for the rates it keeps to.
#[derive(Debug, Default)]
pub struct Sent {
    /// [`MulticastLimit::PerRecord`]: when each record (name, type and data) was last
    /// multicast on each interface.
    multicast: HashMap<(String, u16, Ipv4Addr), Instant>,
    /// [`MulticastLimit::PerQuestion`]: when each question was last answered by multicast
    /// on each interface.
    recent: HashMap<(String, u16, Ipv4Addr), Instant>,
    /// [`UnicastLimit::Shared`]: unicast replies in the last second: when, to whom, for
    /// which questions, bytes.
    unicast: Vec<(Instant, SocketAddr, String, usize)>,
    /// [`UnicastLimit::PerAsker`]: unicast replies per asker's address in its current
    /// second.
    per_asker: HashMap<IpAddr, (Instant, u32)>,
}

impl Sent {
    /// The key a record is remembered under with [`MulticastLimit::PerRecord`]: its data
    /// too, as RFC 6762 §6 counts it (a service type's instances' PTRs share a name and a
    /// type: one sent held back the others for a second; bug run 2026-12).
    fn key(r: &Record, iface: Ipv4Addr) -> (String, u16, Ipv4Addr) {
        let name = r.name.join(".").to_ascii_lowercase();
        (format!("{name}\0{:?}", r.data), r.rtype, iface)
    }

    /// The key a question is remembered under with [`MulticastLimit::PerQuestion`].
    fn question_key(name: &Name, qtype: u16, iface: Ipv4Addr) -> (String, u16, Ipv4Addr) {
        (format!("{name:?}").to_ascii_lowercase(), qtype, iface)
    }

    /// Whether every question of `q` was answered by multicast on `iface` within the
    /// second: each record of `set` it asks for was ([`MulticastLimit::PerRecord`]).
    pub fn all_recent(&self, q: &Message, set: &RecordSet, iface: Ipv4Addr, now: Instant) -> bool {
        let recent = |r: &Record| {
            self.multicast
                .get(&Sent::key(r, iface))
                .is_some_and(|s| now.duration_since(*s) < SECOND)
        };
        q.questions.iter().all(|(n, t, _)| {
            let mut asked = set
                .groups
                .iter()
                .flat_map(|g| g.records.iter())
                .chain(set.host.iter())
                .filter(|r| dns::name_eq(n, &r.name) && (*t == r.rtype || *t == dns::TYPE_ANY))
                .peekable();
            asked.peek().is_some() && asked.all(recent)
        })
    }

    /// [`UnicastLimit::Shared`]: whether a unicast reply to `from` for the questions
    /// `asked` may go now (nothing counted yet).
    pub fn shared_ok(&mut self, from: SocketAddr, asked: &str, now: Instant) -> bool {
        self.unicast
            .retain(|(t, _, _, _)| now.duration_since(*t) < SECOND);
        self.unicast.len() < UNICAST_MOST_PER_SECOND
            && self.unicast.iter().map(|x| x.3).sum::<usize>() < UNICAST_BYTES_PER_SECOND
            && self
                .unicast
                .iter()
                .filter(|(_, f, a, _)| *f == from && a.as_str() == asked)
                .count()
                < UNICAST_REPEATS_PER_SECOND
    }

    /// [`UnicastLimit::PerAsker`]: whether a unicast reply to `ip` may go now, at most
    /// `most` in its second; counted when it may.
    pub fn per_asker(&mut self, ip: IpAddr, most: u32, now: Instant) -> bool {
        if self.per_asker.len() > 1024 {
            self.per_asker
                .retain(|_, (t, _)| now.duration_since(*t) < SECOND);
        }
        let e = self.per_asker.entry(ip).or_insert((now, 0));
        if now.duration_since(e.0) >= SECOND {
            *e = (now, 0);
        }
        if e.1 >= most {
            return false;
        }
        e.1 += 1;
        true
    }
}

/// A datagram of a reply and where it goes: the asker alone, or (none) the mDNS group on
/// the interface the query came in on.
pub type Out = (Vec<u8>, Option<SocketAddr>);

/// The reply to the query `q` from `from`, heard on the interface `iface`, under `rules`:
/// its datagrams and where each goes (none: nothing to say, or not now). `on_link`: the
/// asker is on one of this host's networks ([`Rules::reach`]). `records` gives the record
/// set on `iface`, called only once the asker may get a reply; `held` are the records the
/// responder holds for itself, answered first, in a datagram of their own
/// ([`answer_held`]). One-shot queries (from another port than 5353) are answered every
/// time within the unicast limit (bug run J3-3).
#[allow(clippy::too_many_arguments)]
pub fn reply(
    q: &Message,
    from: SocketAddr,
    on_link: bool,
    iface: Ipv4Addr,
    records: impl FnOnce() -> RecordSet,
    held: &[Group],
    rules: &Rules,
    sent: &mut Sent,
    now: Instant,
) -> Vec<Out> {
    if q.is_response() {
        return Vec::new();
    }
    let legacy = from.port() != MDNS_PORT;
    let on_link = on_link || rules.reach == Reach::Anywhere;
    if legacy && !on_link {
        return Vec::new();
    }
    let qu = q
        .questions
        .iter()
        .any(|(_, _, c)| c & dns::CLASS_TOP_BIT != 0);
    let set = records();
    if rules.multicast == MulticastLimit::PerRecord
        && !((legacy || qu) && on_link)
        && sent.all_recent(q, &set, iface, now)
    {
        return Vec::new();
    }
    let asked = format!("{:?}", q.questions).to_ascii_lowercase();
    // The shared budget is read once, before anything goes (as the device did).
    let shared_ok = match rules.unicast {
        UnicastLimit::Shared => sent.shared_ok(from, &asked, now),
        UnicastLimit::PerAsker(_) => false,
    };
    let may_unicast = |sent: &mut Sent| match rules.unicast {
        UnicastLimit::Shared => shared_ok,
        UnicastLimit::PerAsker(most) => sent.per_asker(from.ip(), most, now),
    };
    let mut out: Vec<Out> = Vec::new();
    let (mut used, mut bytes) = (false, 0usize);
    if let Some((resp, uni)) = answer_held(q, held) {
        if legacy {
            if may_unicast(&mut *sent) {
                used = true;
                for d in legacy_flat(q, std::slice::from_ref(&resp)) {
                    bytes += d.len();
                    out.push((d, Some(from)));
                }
            }
        } else if !(uni && on_link) {
            out.push((resp, None));
        } else if may_unicast(&mut *sent) {
            used = true;
            bytes += resp.len();
            out.push((resp, Some(from)));
        }
    }
    // PerQuestion: the questions answered by multicast within the second left out of a
    // query that wants multicast answers.
    let filtered;
    let asking: &Message = if rules.multicast == MulticastLimit::PerQuestion && !legacy {
        sent.recent.retain(|_, t| now.duration_since(*t) < SECOND);
        if qu {
            q
        } else {
            let mut m = q.clone();
            m.questions
                .retain(|(n, t, _)| !sent.recent.contains_key(&Sent::question_key(n, *t, iface)));
            filtered = m;
            &filtered
        }
    } else {
        q
    };
    let mut a = answer(asking, &set, rules);
    let to_asker = legacy || (a.unicast && on_link);
    let go = if to_asker {
        // (PerAsker: counted before the emptiness is known, as the NDI responder did.)
        may_unicast(&mut *sent)
    } else {
        match rules.multicast {
            MulticastLimit::PerRecord => {
                sent.multicast
                    .retain(|_, t| now.duration_since(*t) < SECOND);
                let recent = &sent.multicast;
                a.retain_answers(|r| !recent.contains_key(&Sent::key(r, iface)));
                let keys: Vec<(String, u16, Ipv4Addr)> = match &a.records {
                    Records::Grouped(g) => g
                        .iter()
                        .flat_map(|(x, _)| x.iter())
                        .map(|r| Sent::key(r, iface))
                        .collect(),
                    Records::Flat { answers, .. } => answers
                        .iter()
                        .map(|r| Sent::key(r, iface))
                        .collect(),
                };
                for k in keys {
                    sent.multicast.insert(k, now);
                }
            }
            MulticastLimit::PerQuestion => {
                if !a.is_empty() {
                    for (n, t, _) in asking.questions.iter().take(QUESTIONS_MOST) {
                        sent.recent.insert(Sent::question_key(n, *t, iface), now);
                    }
                }
            }
        }
        true
    };
    if go && !a.is_empty() {
        let pkts = datagrams(q, a, legacy, rules);
        if to_asker {
            used = true;
            for p in pkts {
                bytes += p.len();
                out.push((p, Some(from)));
            }
        } else {
            out.extend(pkts.into_iter().map(|p| (p, None)));
        }
    }
    if used && rules.unicast == UnicastLimit::Shared {
        sent.unicast.push((now, from, asked, bytes));
    }
    out
}
