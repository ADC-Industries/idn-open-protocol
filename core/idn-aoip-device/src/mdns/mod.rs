//! The device's mDNS (§2): its services' records, answers to queries (unicast when asked
//! with the QU bit), an announcement at start and goodbyes (TTL 0) at exit and when a
//! service goes (§2.1's advice: as a normal responder does).
//!
//! Built on IDN's own mDNS pieces: the DNS messages (`idn_open_protocol::discovery::dns`),
//! the group and port, and the responder engine every IDN responder runs on
//! (`idn_open_protocol::discovery::engine`, consolidation F3e, code review): answers with
//! known-answer suppression, unicast to QU and one-shot askers, the rates kept to,
//! announcements and goodbyes. What is the device's own: its services and their TXT
//! (§2.2–§2.5), one interface, a host name of its own (its address record unique), the
//! multicast groups it holds (§2.6) and the lookups' asking loops. The lookups' queries,
//! sockets and reading of answers are the engine's lookup side (`engine::Ask::DEVICE`,
//! `engine::Pick::DEVICE`), shared with the NDI browser and the DNS-SD `find`.

use crate::device::Device;
use idn_open_protocol::discovery::dns::{self, Name, RData, Record};
use idn_open_protocol::discovery::engine::{self, Entry, Host, RecordSet, Ttls};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::time::Duration;

mod lookup;
mod records;
mod responder;
pub use lookup::*;
pub use records::*;
pub use responder::*;

use idn_open_protocol::discovery::{MDNS_GROUP as GROUP, MDNS_PORT as PORT};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Identity;

    fn dev() -> Device {
        let mut d = Device::new(
            Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
            2,
            2,
        );
        d.tx[0].name = "Main L".into();
        d
    }

    #[test]
    fn the_services() {
        let s = services(&dev(), Ports::block(None), &[(2, 1, 2)]);
        let kinds: Vec<(&str, &str)> = s
            .iter()
            .map(|x| (x.kind.as_str(), x.instance.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("_netaudio-arc", "Booth-IDN"),
                ("_netaudio-cmc", "Booth-IDN"),
                ("_netaudio-chan", "01@Booth-IDN"),
                ("_netaudio-chan", "Main L@Booth-IDN"),
                ("_netaudio-chan", "02@Booth-IDN"),
                ("_netaudio-chan", "TX 2@Booth-IDN"),
            ]
        );
        assert_eq!(s[0].port, 4440);
        assert_eq!(s[0].ttl, 4500);
        assert!(s[1].txt.contains(&"id=00000a0000070000".to_owned()));
        let chan = &s[2];
        assert_eq!(chan.port, 4455);
        assert!(chan.txt.contains(&"pcm=3 e".to_owned()));
        assert!(chan.txt.contains(&"default".to_owned()));
        assert!(!s[3].txt.contains(&"default".to_owned()));
        assert!(s[4].txt.contains(&"b.1=2".to_owned()));
        assert_eq!(Ports::block(Some(29240)).settings, 29243);
    }

    #[test]
    fn a_lookup_reads_the_answer() {
        let svc = services(&dev(), Ports::block(None), &[]);
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let inst = instance_name(&svc[3]);
        let q = dns::parse(&dns::encode_query(
            2,
            &[(inst.clone(), dns::TYPE_SRV), (inst.clone(), dns::TYPE_TXT)],
            true,
        ))
        .unwrap();
        let (resp, _) = answer(&q, &svc, "Booth-IDN", ip).unwrap();
        let r = resolved_from(&dns::parse(&resp[0]).unwrap(), &inst, Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(r.addr, SocketAddr::from((ip, 4455)));
        assert!(r.txt.contains(&"id=1".to_owned()));
        let info = crate::receiver::ChanInfo::from_txt(r.addr, &r.txt).unwrap();
        assert_eq!((info.id, info.nchan, info.bits), (1, 2, 24));
    }

    #[test]
    fn queries_answered() {
        let svc = services(&dev(), Ports::block(None), &[]);
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let q = dns::parse(&dns::encode_query(
            1,
            &[(type_name("_netaudio-arc"), dns::TYPE_PTR)],
            false,
        ))
        .unwrap();
        let (resp, unicast) = answer(&q, &svc, "Booth-IDN", ip).unwrap();
        assert!(!unicast);
        let m = dns::parse(&resp[0]).unwrap();
        assert!(m.is_response());
        assert!(
            m.records
                .iter()
                .any(|r| matches!(&r.data, RData::Ptr(n) if n[0] == "Booth-IDN"))
        );
        assert!(
            m.records
                .iter()
                .any(|r| matches!(r.data, RData::A(a) if a == ip))
        );
        assert!(
            m.records
                .iter()
                .any(|r| matches!(&r.data, RData::Srv { port: 4440, .. }))
        );
        // A channel's SRV, asked with the QU bit: unicast, port 4455.
        let inst = instance_name(&svc[3]);
        let q = dns::parse(&dns::encode_query(2, &[(inst, dns::TYPE_SRV)], true)).unwrap();
        let (resp, unicast) = answer(&q, &svc, "Booth-IDN", ip).unwrap();
        assert!(unicast);
        assert!(
            dns::parse(&resp[0])
                .unwrap()
                .records
                .iter()
                .any(|r| matches!(&r.data, RData::Srv { port: 4455, .. }))
        );
        // Not ours.
        let q = dns::parse(&dns::encode_query(
            3,
            &[(type_name("_ndi"), dns::TYPE_PTR)],
            false,
        ))
        .unwrap();
        assert!(answer(&q, &svc, "Booth-IDN", ip).is_none());
        // Goodbyes have TTL 0, the device's own address too.
        let h = host("Booth-IDN");
        let mut bye: Vec<Record> = entries(&svc)
            .iter()
            .flat_map(|e| e.records(&h.name(), true))
            .collect();
        bye.extend(h.record(ip, true));
        assert_eq!(bye.len(), svc.len() * 3 + 1);
        assert!(bye.iter().all(|r| r.ttl == 0));
        assert_eq!(host_label("Booth IDN!"), "Booth-IDN-");
    }

    /// Bug run I3-1 / I3-3: 128 renamed channels each way and a query repeating one
    /// question: every answer there once, each datagram within PACKET_MOST.
    #[test]
    fn big_answers_split_and_questions_once() {
        let mut d = Device::new(
            Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
            128,
            128,
        );
        for (i, c) in d.tx.iter_mut().enumerate() {
            c.name = format!("A-long-channel-name-{i:03}-xxxxx");
        }
        let svc = services(&d, Ports::block(None), &[]);
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let chan = type_name("_netaudio-chan");
        let qs: Vec<_> = (0..500).map(|_| (chan.clone(), dns::TYPE_PTR)).collect();
        let q = dns::parse(&dns::encode_query(1, &qs, false)).unwrap();
        let (resp, _) = answer(&q, &svc, "Booth-IDN", ip).unwrap();
        assert!(resp.len() > 1);
        let mut ptrs = 0;
        for p in &resp {
            assert!(p.len() <= PACKET_MOST, "{}", p.len());
            let m = dns::parse(p).unwrap();
            ptrs += m
                .records
                .iter()
                .filter(|r| r.rtype == dns::TYPE_PTR)
                .count();
            // Each PTR with its SRV and TXT in the same datagram.
            for r in m.records.iter().filter(|r| r.rtype == dns::TYPE_PTR) {
                let RData::Ptr(inst) = &r.data else { panic!() };
                assert!(
                    m.records
                        .iter()
                        .any(|s| s.rtype == dns::TYPE_SRV && dns::name_eq(&s.name, inst))
                );
            }
        }
        let want = svc.iter().filter(|s| s.kind == "_netaudio-chan").count();
        assert_eq!(ptrs, want);
        // Announcements and goodbyes split the same way.
        let h = host("Booth-IDN");
        let groups: Vec<Vec<Record>> = entries(&svc)
            .iter()
            .map(|e| e.records(&h.name(), true))
            .collect();
        let rules = engine::Rules::DEVICE;
        for p in engine::announcement(&groups, h.record(ip, true).as_ref(), rules.host) {
            assert!(p.len() <= PACKET_MOST);
        }
        // A legacy reply: every record once, in datagrams within LEGACY_MOST (K3-5).
        let a = engine::answer(&q, &record_set(&svc, "Booth-IDN", ip), &rules);
        let legacy = engine::datagrams(&q, a, true, &rules);
        assert!(legacy.len() > 1);
        let mut once = std::collections::BTreeSet::new();
        for p in &legacy {
            assert!(p.len() <= engine::LEGACY_MOST + 600, "{}", p.len());
            let m = dns::parse(p).unwrap();
            assert_eq!(m.id, q.id);
            for r in m.records {
                assert!(once.insert(format!("{r:?}")), "twice: {r:?}");
            }
        }
    }

    /// A PTR the asker already has (half our TTL left or more) isn't sent again (K3-6).
    #[test]
    fn known_answers_held_back() {
        let svc = services(&dev(), Ports::block(None), &[]);
        let ip = Ipv4Addr::new(10, 0, 0, 7);
        let arc = type_name("_netaudio-arc");
        // The device's PTR for its ARC service.
        let mine = entry(&svc[0]).records(&host("Booth-IDN").name(), false)[0].clone();
        assert_eq!(mine.rtype, dns::TYPE_PTR);
        let ask = |ttl: u32| {
            let mut k = mine.clone();
            k.ttl = ttl;
            dns::parse(&query_with_known(&[(arc.clone(), dns::TYPE_PTR)], &[k])).unwrap()
        };
        let q = ask(svc[0].ttl);
        assert!(!q.is_response());
        assert!(answer(&q, &svc, "Booth-IDN", ip).is_none());
        // Less than half left: answered.
        assert!(answer(&ask(svc[0].ttl / 4), &svc, "Booth-IDN", ip).is_some());
    }

    /// The device's announcements wait their turn as the engine's schedule has it, twice
    /// (the test moved to the engine: `announcements_merge_and_wait` there); here, that
    /// the device's services are announced by their full instance names, a rename's new
    /// name only.
    #[test]
    fn a_rename_announces_the_new_name() {
        let mut d = dev();
        let before = entries(&services(&d, Ports::block(None), &[]));
        d.tx[1].name = "Main R".into();
        let after = entries(&services(&d, Ports::block(None), &[]));
        let new: Vec<String> = after
            .iter()
            .filter(|e| !before.contains(e))
            .map(Entry::key)
            .collect();
        assert_eq!(new.len(), 1);
        assert!(new[0].contains("Main R@Booth-IDN"));
        let mut p = engine::Schedule::new(2);
        p.add(new.clone());
        assert_eq!(p.due(std::time::Instant::now()), Some(new));
    }
}
