//! Tests of the source list: TXT and listing parsing, the mDNS cache, change merging.

use super::dns::{
    CLASS_IN, CLASS_TOP_BIT, Name, RData, Record, TYPE_A, TYPE_PTR, TYPE_SRV, TYPE_TXT,
    encode_response, name,
};
use super::mdns::{
    GOODBYE_GRACE, MAX_HOSTS, MAX_INSTANCES, MAX_PER_SENDER, MdnsQuerier, mdns_interfaces,
};
use super::*;

#[test]
fn a_screen_that_takes_control_says_so_with_its_machine_and_site() {
    let hint = parse_txt_idn(&[
        b"x_idn_ext=resume/1 link/1 control/1 idnfp/0123456789abcdef idnca/fedcba9876543210"
            .to_vec(),
    ]);
    let s = Source {
        name: "DESK (Screen 1)".into(),
        addr: None,
        port: 1,
        host: String::new(),
        groups: vec![],
        routing: false,
        listing_port: None,
        idn_ext: hint,
    };
    assert!(s.takes_control());
    assert_eq!(s.announced("idnfp"), Some("0123456789abcdef"));
    assert_eq!(s.announced("idnca"), Some("fedcba9876543210"));
    let plain = Source {
        idn_ext: vec!["resume/1".into()],
        ..s
    };
    assert!(!plain.takes_control() && plain.announced("idnfp").is_none());
}

#[test]
fn txt_keys() {
    let (g, r, l) = parse_txt(&[
        b"groups=Studio A,Cam".to_vec(),
        b"discovery=5960".to_vec(),
        b"routing".to_vec(),
        b"x=y".to_vec(),
    ]);
    assert_eq!(g, ["Studio A", "Cam"]);
    assert!(r);
    assert_eq!(l, Some(5960));
    assert_eq!(parse_txt(&[]).0, ["public"]);
    assert!(parse_txt(&[b"groups=".to_vec()]).0.is_empty());
}

#[test]
fn group_filter() {
    let s = vec!["Studio A".to_owned(), "Cam".to_owned()];
    assert!(groups_match(&s, &["cam".to_owned()]));
    assert!(!groups_match(&s, &["public".to_owned()]));
    assert!(groups_match(
        &[" studio a".to_owned()],
        &["Studio A".to_owned()]
    ));
    assert!(!groups_match(&[], &["public".to_owned()]));
}

#[test]
fn listing_document() {
    let xml = r#"<ndi><services><service name="SND (TWO)" port="5962"><groups><group>public</group></groups></service><service name="SND (A&amp;B)" port="5961"><groups><group>x</group><group>y</group></groups></service></services></ndi>"#;
    let v = parse_listing(xml, None);
    assert_eq!(v.len(), 2);
    assert_eq!((v[0].name.as_str(), v[0].port), ("SND (TWO)", 5962));
    assert_eq!(v[1].name, "SND (A&B)");
    assert_eq!(v[1].groups, ["x", "y"]);
}

/// A host that sends its listing a byte now and then is given up on once the timeout is
/// spent in all, not only between bytes.
#[test]
fn a_dripping_listing_is_given_up_on() {
    use std::io::Write as _;
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        for _ in 0..100 {
            if c.write_all(b"<").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let t = std::time::Instant::now();
    let r = query_listing(addr, Duration::from_millis(300));
    assert!(r.is_err());
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

/// A machine of the network for each 100 sources.
fn sender(i: usize) -> IpAddr {
    IpAddr::from([10, 9, 9, (i / 100) as u8])
}

/// The records of a source `n` on the host `h.local` at `ip`, its TXT record `txt`.
fn a_source(n: &str, port: u16, ip: Ipv4Addr, txt: Vec<Vec<u8>>) -> dns::Message {
    let inst = name(&format!("{n}._ndi._tcp.local"));
    let rec = |n: &Name, rtype, data| Record {
        name: n.clone(),
        rtype,
        class: CLASS_IN,
        ttl: 120,
        data,
    };
    let srv = RData::Srv {
        priority: 0,
        weight: 0,
        port,
        target: name("h.local"),
    };
    dns::Message {
        id: 0,
        flags: 0x8400,
        questions: Vec::new(),
        records: vec![
            rec(&name(SERVICE), TYPE_PTR, RData::Ptr(inst.clone())),
            rec(&inst, TYPE_SRV, srv),
            rec(&inst, TYPE_TXT, RData::Txt(txt)),
            rec(&name("h.local"), TYPE_A, RData::A(ip)),
        ],
    }
}

/// A TXT record of thousands of strings, empty or long, is kept within its limits; the keys
/// at its beginning are read.
#[test]
fn a_large_txt_record_is_cut() {
    let ip = Ipv4Addr::new(10, 0, 0, 1);
    let mut c = Cache::default();
    c.apply(&a_source("A", 1, ip, vec![Vec::new(); 8900]), sender(0));
    assert!(c.txt_of("a._ndi._tcp.local").is_empty());
    assert_eq!(c.limited(), 0, "nothing said was left out");
    for (filler, kept) in [(1, 64), (255, 8)] {
        let mut txt = vec![b"groups=Cam".to_vec()];
        txt.extend(vec![vec![b'x'; filler]; 2000]);
        let was = c.limited();
        c.apply(&a_source("A", 1, ip, txt), sender(0));
        let held = c.txt_of("a._ndi._tcp.local");
        assert_eq!(held.len(), kept);
        assert_eq!(c.limited(), was + 1);
        assert_eq!(c.sources()[0].groups, ["Cam"]);
    }
}

/// One sender's made-up sources stop at its share: another's is still listed.
#[test]
fn one_sender_cant_fill_the_list() {
    let ip = Ipv4Addr::new(10, 0, 0, 1);
    let mut c = Cache::default();
    for i in 0..2 * MAX_INSTANCES {
        c.apply(&a_source(&format!("X{i}"), 1, ip, Vec::new()), sender(0));
    }
    assert_eq!(c.instances.len(), MAX_PER_SENDER);
    assert!(c.limited() > 0);
    c.apply(&a_source("REAL", 1, ip, Vec::new()), sender(100));
    assert!(c.sources().iter().any(|s| s.name == "REAL"));
}

/// Only what changes the list says so: not the same said again, or a source with no address
/// yet.
#[test]
fn only_a_change_of_the_list_is_one() {
    let (one, two) = (Ipv4Addr::new(10, 0, 0, 1), Ipv4Addr::new(10, 0, 0, 2));
    let txt = || vec![b"groups=Cam".to_vec()];
    let mut c = Cache::default();
    let mut changed = |m: &dns::Message| {
        c.apply(m, sender(0));
        c.take_changed()
    };
    let mut part = a_source("A", 1, one, txt());
    let host = part.records.pop().unwrap();
    assert!(!changed(&part), "no address yet");
    part.records = vec![host];
    assert!(changed(&part));
    for _ in 0..10 {
        assert!(!changed(&a_source("A", 1, one, txt())));
    }
    assert!(changed(&a_source("A", 2, one, txt())), "its port");
    assert!(changed(&a_source("A", 2, one, Vec::new())), "its groups");
    assert!(changed(&a_source("A", 2, two, Vec::new())), "its address");
    assert!(changed(&a_source("a", 2, two, Vec::new())), "its name");
    let mut bye = a_source("A", 2, two, Vec::new());
    bye.records.truncate(1);
    bye.records[0].ttl = 0;
    assert!(changed(&bye));
    assert!(!changed(&bye), "gone already");
}

#[test]
fn the_cache_is_bounded() {
    let mut c = Cache::default();
    let ptr = |i: usize| Record {
        name: name(SERVICE),
        rtype: TYPE_PTR,
        class: CLASS_IN,
        ttl: 4500,
        data: RData::Ptr(name(&format!("FLOOD ({i})._ndi._tcp.local"))),
    };
    let a = |i: usize| Record {
        name: name(&format!("h{i}.local")),
        rtype: TYPE_A,
        class: CLASS_IN,
        ttl: 120,
        data: RData::A(Ipv4Addr::new(10, 0, (i >> 8) as u8, i as u8)),
    };
    for i in 0..MAX_INSTANCES + 100 {
        c.apply(
            &dns::parse(&encode_response(0, &[ptr(i), a(i)], &[])).unwrap(),
            sender(i),
        );
    }
    assert_eq!(
        (c.instances.len(), c.hosts.len()),
        (MAX_INSTANCES, MAX_HOSTS)
    );
    // Known entries are still updated.
    c.apply(
        &dns::parse(&encode_response(0, &[a(0)], &[])).unwrap(),
        sender(0),
    );
    assert!(c.hosts.contains_key("h0.local"));
}

#[test]
fn silent_sources_expire() {
    let inst = name("GONE (X)._ndi._tcp.local");
    let mut c = Cache::default();
    let rec = Record {
        name: name(SERVICE),
        rtype: TYPE_PTR,
        class: CLASS_IN,
        ttl: 4500,
        data: RData::Ptr(inst),
    };
    c.apply(
        &dns::parse(&encode_response(0, &[rec], &[])).unwrap(),
        sender(0),
    );
    c.expire(Duration::from_secs(60));
    assert_eq!(c.instances.len(), 1);
    std::thread::sleep(Duration::from_millis(20));
    c.expire(Duration::from_millis(10));
    assert!(c.instances.is_empty());
}

#[test]
fn cache_resolves_and_goodbye() {
    let inst = name("SND (LAB)._ndi._tcp.local");
    let rec = |n: Name, t, ttl, d| Record {
        name: n,
        rtype: t,
        class: CLASS_IN | CLASS_TOP_BIT,
        ttl,
        data: d,
    };
    let mut c = Cache::default();
    c.apply(
        &dns::parse(&encode_response(
            0,
            &[rec(name(SERVICE), TYPE_PTR, 4500, RData::Ptr(inst.clone()))],
            &[],
        ))
        .unwrap(),
        sender(0),
    );
    assert!(c.sources().is_empty());
    assert_eq!(c.missing().len(), 2);
    c.apply(
        &dns::parse(&encode_response(
            0,
            &[
                rec(
                    inst.clone(),
                    TYPE_SRV,
                    120,
                    RData::Srv {
                        priority: 0,
                        weight: 0,
                        port: 5962,
                        target: name("snd.local"),
                    },
                ),
                rec(
                    inst.clone(),
                    TYPE_TXT,
                    4500,
                    RData::Txt(vec![b"groups=public".to_vec(), b"discovery=5960".to_vec()]),
                ),
            ],
            &[rec(
                name("SND.local"),
                TYPE_A,
                120,
                RData::A(Ipv4Addr::new(10, 1, 2, 3)),
            )],
        ))
        .unwrap(),
        sender(0),
    );
    let s = c.sources();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].name, "SND (LAB)");
    assert_eq!(s[0].socket_addr(), Some("10.1.2.3:5962".parse().unwrap()));
    assert!(c.missing().is_empty());
    c.apply(
        &dns::parse(&encode_response(
            0,
            &[rec(name(SERVICE), TYPE_PTR, 0, RData::Ptr(inst.clone()))],
            &[],
        ))
        .unwrap(),
        sender(0),
    );
    assert!(c.sources().is_empty());
    // A response read after the goodbye but sent before it (other socket) must not
    // bring the source back (RFC 6762 §10.1 grace).
    let full = encode_response(
        0,
        &[
            rec(name(SERVICE), TYPE_PTR, 4500, RData::Ptr(inst.clone())),
            rec(
                inst.clone(),
                TYPE_SRV,
                120,
                RData::Srv {
                    priority: 0,
                    weight: 0,
                    port: 5962,
                    target: name("snd.local"),
                },
            ),
        ],
        &[],
    );
    c.apply(&dns::parse(&full).unwrap(), sender(0));
    assert!(c.sources().is_empty(), "stale answer revived the source");
    // A real comeback after the grace period is accepted.
    std::thread::sleep(GOODBYE_GRACE + Duration::from_millis(20));
    c.apply(&dns::parse(&full).unwrap(), sender(0));
    assert_eq!(c.sources().len(), 1);
}

#[test]
fn unread_changes_merge_per_source() {
    use std::collections::VecDeque;
    let src = |name: &str, port| Source {
        name: name.into(),
        addr: None,
        port,
        host: String::new(),
        groups: Vec::new(),
        routing: false,
        listing_port: None,
        idn_ext: Vec::new(),
    };
    let mut q = VecDeque::new();
    // A source flapping for hours while the app only polls sources(): one event.
    queue_change(&mut q, SourceEvent::Added(src("A (x)", 1)));
    for p in 2..10_000 {
        queue_change(&mut q, SourceEvent::Changed(src("a (X)", p)));
    }
    assert_eq!(q.len(), 1);
    assert_eq!(
        q[0],
        SourceEvent::Added(src("a (X)", 9_999)),
        "added, with the latest values"
    );
    // Added then removed: nothing to tell.
    queue_change(&mut q, SourceEvent::Removed(src("A (x)", 9_999)));
    assert!(q.is_empty());
    // Removed then added again: changed.
    queue_change(&mut q, SourceEvent::Removed(src("B (x)", 1)));
    queue_change(&mut q, SourceEvent::Added(src("B (x)", 2)));
    queue_change(&mut q, SourceEvent::Added(src("C (x)", 1)));
    assert_eq!(
        Vec::from(q),
        [
            SourceEvent::Changed(src("B (x)", 2)),
            SourceEvent::Added(src("C (x)", 1))
        ]
    );
}

/// Two addresses of one interface (the loopback one): the second can only join the group
/// once the first has left it, and the socket goes on hearing through the change.
#[cfg(target_os = "linux")]
#[test]
fn a_changed_address_keeps_the_browsers_membership() {
    let (old, new) = (Ipv4Addr::new(127, 0, 0, 1), Ipv4Addr::new(127, 0, 0, 2));
    let mut q = MdnsQuerier::open(&BrowseOptions {
        interface: Some(old),
    })
    .unwrap();
    let joined = |q: &MdnsQuerier| q.joined.iter().map(|i| i.0).collect::<Vec<_>>();
    if joined(&q) != [old] {
        idn_common::testing::skip("network", "no multicast on the loopback interface here");
        return;
    }
    q.use_interfaces(vec![(new, 0)]);
    assert_eq!(joined(&q), [new]);
    assert!(q.shared.is_some());
}

/// A card that went away and came back with the same address is in no group: it is joined
/// again, and asked through a new socket. A look that doesn't know its number changes nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_card_that_came_back_is_joined_again() {
    let addr = Ipv4Addr::LOCALHOST;
    let mut q = MdnsQuerier::open(&BrowseOptions {
        interface: Some(addr),
    })
    .unwrap();
    if q.joined.is_empty() || q.oneshot.is_empty() {
        idn_common::testing::skip("network", "no multicast on the loopback interface here");
        return;
    }
    // SAFETY: a NUL-terminated name.
    let lo = unsafe { libc::if_nametoindex(c"lo".as_ptr()) };
    // (As the system numbers it, so that it can be left by that.)
    q.use_interfaces(vec![(addr, lo)]);
    q.joined = vec![(addr, lo)];
    q.oneshot[0].0 = (addr, lo);
    q.use_interfaces(vec![(addr, 0)]);
    assert_eq!(q.joined, [(addr, lo)]);
    assert_eq!(q.oneshot[0].0, (addr, lo));
    // (The system refuses a group joined twice: that it is in with the new number says the
    // old one was left and the group joined again.)
    q.use_interfaces(vec![(addr, lo + 1)]);
    assert_eq!(q.joined, [(addr, lo + 1)]);
    assert_eq!(q.oneshot[0].0, (addr, lo + 1));
}

/// The preferred interface is chosen again when asked, and says whether it changed.
#[test]
fn the_preferred_interface_is_chosen_again() {
    // (An address no interface has: none is preferred.)
    let mut cache = Cache::preferring(Some(Ipv4Addr::new(192, 0, 2, 1)));
    let real = super::mdns::preferred_interface(None);
    assert_eq!(cache.prefer_again(None), real.is_some());
    assert!(!cache.prefer_again(None), "the same one again");
}

#[test]
fn a_browser_picks_up_interfaces_that_come_up_later() {
    let real = mdns_interfaces(&BrowseOptions { interface: None });
    if real == [(Ipv4Addr::UNSPECIFIED, 0)] {
        idn_common::testing::skip("network", "no multicast interface here");
        return;
    }
    let mut q = MdnsQuerier::open(&BrowseOptions { interface: None }).unwrap();
    // As at boot, before DHCP: nothing but the placeholder.
    q.use_interfaces(vec![(Ipv4Addr::UNSPECIFIED, 0)]);
    assert!(q.refresh(), "new interfaces are noticed");
    assert_eq!(q.ifaces, real);
    assert_eq!(q.oneshot.len(), real.len());
    assert!(q.oneshot.iter().all(|(i, _)| real.contains(i)));
    assert!(!q.refresh(), "nothing changed since");
    // A fixed interface is changed for no other.
    let mut fixed = MdnsQuerier::open(&BrowseOptions {
        interface: Some(real[0].0),
    })
    .unwrap();
    assert!(!fixed.refresh());
}

/// The site's list moves to another server: the browser's list never goes empty over it,
/// whether the new one can't be reached yet, has nobody signed up yet, or there is none.
#[test]
fn a_browsers_list_never_goes_empty_as_the_list_server_moves() {
    use std::net::TcpListener;
    let serve = |l: TcpListener| std::thread::spawn(move || ds_server::serve(l));
    let (old, new) = (
        TcpListener::bind("127.0.0.1:0").unwrap(),
        TcpListener::bind("127.0.0.1:0").unwrap(),
    );
    let (a, b) = (old.local_addr().unwrap(), new.local_addr().unwrap());
    serve(old);
    let published = |name: &str, port| responder::Published {
        name: name.into(),
        port,
        groups: vec!["public".into()],
        routing: false,
        idn_ext: None,
    };
    let _at_old = ds::SourceRegistration::start(a, &published("DESK (Main)", 15_991));
    let node = Arc::new(ListAddress::new(Some(&a.to_string())));
    let browser = Browser::on(None, ListServer::Node(node.clone()), None).unwrap();
    let port = || {
        let all = browser.sources();
        all.iter().find(|s| s.name == "DESK (Main)").map(|s| s.port)
    };
    idn_common::testing::wait_for("the desk", Duration::from_secs(15), || port().is_some());
    let stays = |time: Duration| {
        let end = std::time::Instant::now() + time;
        while std::time::Instant::now() < end {
            assert_eq!(port(), Some(15_991));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    // (Taken, and answering nothing yet.)
    node.set(Some(&b.to_string()));
    stays(Duration::from_secs(2));
    serve(new);
    stays(Duration::from_secs(4));
    // Signed up there too, elsewhere: found the new way.
    let _at_new = ds::SourceRegistration::start(b, &published("DESK (Main)", 15_992));
    idn_common::testing::wait_for("the new list's", Duration::from_secs(15), || {
        assert!(port().is_some());
        port() == Some(15_992)
    });
    node.set(None);
    let end = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < end {
        assert_eq!(port(), Some(15_992), "held while mDNS looks");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The Discovery Server stops and starts again at the same address: its list is empty until the
/// programs have signed up again, the browser's never.
#[test]
fn a_browsers_list_never_goes_empty_as_the_list_server_starts_again() {
    let server = DiscoveryServer::start(0).unwrap();
    let port = server.port();
    let at = SocketAddr::from(([127, 0, 0, 1], port));
    let _desk = ds::SourceRegistration::start(
        at,
        &responder::Published {
            name: "DESK (Again)".into(),
            port: 15_993,
            groups: vec!["public".into()],
            routing: false,
            idn_ext: None,
        },
    );
    let browser = Browser::on(None, ListServer::Fixed(at), None).unwrap();
    let there = || browser.sources().iter().any(|s| s.name == "DESK (Again)");
    idn_common::testing::wait_for("the desk", Duration::from_secs(15), there);
    while browser.recv(Duration::ZERO).is_some() {}
    drop(server);
    let _again = DiscoveryServer::start(port).unwrap();
    // (The browser is back after 1 s, the desk signs up again after `ds::RETRY`.)
    let end = std::time::Instant::now() + ds::RETRY * 3;
    while std::time::Instant::now() < end {
        assert!(there());
        std::thread::sleep(Duration::from_millis(5));
    }
    let told = browser.recv(Duration::ZERO);
    assert!(told.is_none(), "{told:?}");
}
