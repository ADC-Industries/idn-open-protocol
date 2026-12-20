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
mod tests;
