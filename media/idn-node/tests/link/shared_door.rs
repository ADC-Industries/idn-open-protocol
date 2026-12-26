//! Several Site Managers in one process on one QUIC door (idn-link.md §L.4.4): each
//! machine reaches its own site by the site's name, one site stopping leaves the others
//! serving, a site's rush is turned away as busy without holding up the others, and the
//! door's settings aren't a site's.

use crate::common;
use common::{dir, link_config, wait};

use idn_node::link::client::LinkClient;
use idn_site_manager::link::server::{
    Config, Door, DoorOptions, Listen, OffSite, SharedDoor, SiteManager,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

/// The door on loopback, with `public` offered; no STUN server on the internet asked.
fn open_door(rt: &tokio::runtime::Runtime, opts: DoorOptions, public: &[&str]) -> Arc<SharedDoor> {
    let _in = rt.enter();
    let off_site = OffSite {
        quic_public: public.iter().map(|s| s.to_string()).collect(),
        stun: Vec::new(),
        ..OffSite::default()
    };
    SharedDoor::open("127.0.0.1:0".parse().unwrap(), off_site, opts).unwrap()
}

/// A Site Manager's settings on `door`, its tokens giving the door's address.
fn on_door(dir: &Path, door: &Arc<SharedDoor>) -> Config {
    let at = door.local_addr().unwrap();
    Config {
        data_dir: dir.to_owned(),
        door: Door::Shared(door.clone()),
        listen: Listen {
            public_urls: vec![format!("idn://{at}")],
            ..Listen::default()
        },
        off_site: OffSite {
            stun: Vec::new(),
            ..OffSite::default()
        },
        ..Config::default()
    }
}

fn node(d: &Path, name: &str) -> LinkClient {
    LinkClient::start(link_config(d.join(name), name)).unwrap()
}

fn token(sm: &SiteManager) -> String {
    sm.mint_token(None, BTreeMap::new(), Duration::from_secs(60))
        .unwrap()
        .0
}

/// Item types stored so far.
fn kinds(sm: &SiteManager) -> Vec<String> {
    sm.inbox(0, 1000)
        .unwrap()
        .into_iter()
        .map(|(_, _, _, it)| it.kind)
        .collect()
}

/// Two sites on one door: each machine links over QUIC to its own site (its name picks
/// it), each site sees only its own machine and items; one site stopped, the other
/// serves on, and the stopped site's machine, trying again, isn't given to the other.
#[test]
fn two_sites_on_one_door_each_get_their_own_machines() {
    let d = dir("shared-door");
    let rt = runtime();
    let door = open_door(&rt, DoorOptions::default(), &[]);
    let a = rt
        .block_on(SiteManager::start(on_door(&d.join("a"), &door)))
        .unwrap();
    let b = rt
        .block_on(SiteManager::start(on_door(&d.join("b"), &door)))
        .unwrap();
    let (name_a, name_b) = (a.door_site_name().unwrap(), b.door_site_name().unwrap());
    assert_ne!(name_a, name_b);
    assert!(name_a.ends_with(".site.idn"), "{name_a}");
    let na = node(&d, "node-a");
    na.enrol(&token(&a)).unwrap();
    let nb = node(&d, "node-b");
    nb.enrol(&token(&b)).unwrap();
    for (sm, n, name) in [(&a, &na, "node-a"), (&b, &nb, "node-b")] {
        // (Both ends: the machine knows of its link a moment before its site does.)
        wait("linked over QUIC", 20, || {
            let s = n.status();
            s.connected
                && s.transport == Some("quic")
                && sm
                    .machines()
                    .is_ok_and(|m| m.first().is_some_and(|m| m.online.is_some()))
        });
        let m = sm.machines().unwrap();
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(m[0].name, name);
        assert_eq!(
            m[0].online.as_ref().map(|o| o.transport.as_str()),
            Some("quic")
        );
    }
    na.send("test.a", b"{}".to_vec()).unwrap();
    nb.send("test.b", b"{}".to_vec()).unwrap();
    wait("A's item", 20, || kinds(&a) == ["test.a"]);
    wait("B's item", 20, || kinds(&b) == ["test.b"]);
    let h = a.health();
    assert_eq!(h["door"]["shared"], true, "{h}");
    assert_eq!(h["door"]["addr"], door.local_addr().unwrap().to_string());
    assert_eq!(h["door"]["turned_away"]["busy"], 0);

    // A stops: the door stays, B serves on.
    rt.block_on(a.shutdown());
    wait("A's machine off", 20, || !na.status().connected);
    nb.send("test.b2", b"{}".to_vec()).unwrap();
    wait("B's second item", 20, || kinds(&b) == ["test.b", "test.b2"]);
    assert_eq!(nb.status().transport, Some("quic"));
    // A's machine tries again, naming a site the door no longer serves: turned away, never
    // given to B.
    wait("A's machine turned away", 30, || {
        b.health()["door"]["turned_away"]["unknown_site"]
            .as_u64()
            .is_some_and(|n| n > 0)
    });
    assert_eq!(b.machines().unwrap().len(), 1);
    assert!(!na.status().connected);

    na.stop();
    nb.stop();
    rt.block_on(b.shutdown());
    rt.block_on(door.shutdown());
    rt.shutdown_timeout(Duration::from_secs(2));
}

/// A site whose connections aren't taken (a stalled one) gets one at a time: the next is
/// closed as busy, which the client reads as busy, not as QUIC failing. Another site on
/// the door isn't held up by it; a name of a site the door has no service for isn't
/// answered; once the stalled site's places are free, its next try gets in.
#[test]
fn a_sites_rush_is_turned_away_as_busy_not_the_door() {
    use idn_link::busy::{Attempt, classify};
    let d = dir("shared-door-busy");
    let rt = runtime();
    let door = open_door(
        &rt,
        DoorOptions {
            handshakes_per_site: 1,
            ..DoorOptions::default()
        },
        &[],
    );
    let at = door.local_addr().unwrap().to_string();
    let a = rt
        .block_on(SiteManager::start(on_door(&d.join("a"), &door)))
        .unwrap();
    // The stalled site: its service on the door, its arrivals never taken.
    let c = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("c"),
        passphrase: None,
    })
    .unwrap();
    let fp: [u8; 32] = idn_common::hex::unhex(&c.ca_fingerprint())
        .unwrap()
        .try_into()
        .unwrap();
    let name = idn_link::tls::site_name(&fp);
    let serve_c = || {
        let _in = rt.enter();
        idn_link::transport::QuicServer::on_door(
            door.door(),
            c.server_creds(),
            c.ca_der(),
            Some(name.clone()),
        )
    };
    let stalled = serve_c();
    let tls = || idn_link::tls::join_config(fp, Arc::default()).unwrap();
    let first = rt
        .block_on(idn_link::transport::connect_quic(&at, tls(), &name))
        .expect("room for one");
    let e = rt
        .block_on(idn_link::transport::connect_quic(&at, tls(), &name))
        .err()
        .expect("no room for a second");
    assert_eq!(classify(&e), Attempt::Busy, "{e}");
    assert_eq!(door.turned_away(&name).busy, 1);
    // Site C's name with A's CA expected: C's certificate, not A's, so it fails.
    let fp_a: [u8; 32] = idn_common::hex::unhex(&a.ca_fingerprint())
        .unwrap()
        .try_into()
        .unwrap();
    let tls_a = || idn_link::tls::join_config(fp_a, Arc::default()).unwrap();
    let e = rt
        .block_on(idn_link::transport::connect_quic(&at, tls_a(), &name))
        .err()
        .expect("another site's certificate");
    assert_eq!(classify(&e), Attempt::Failed, "{e}");
    // A's own name reaches A, meanwhile.
    let name_a = a.door_site_name().unwrap();
    let l = rt
        .block_on(idn_link::transport::connect_quic(&at, tls_a(), &name_a))
        .expect("A isn't held up by C");
    assert_eq!(l.alpn, idn_link::tls::ALPN_JOIN);
    drop(l);
    // A site the door has no service for: not answered.
    let none = idn_link::tls::site_name(&[7u8; 32]);
    let e = rt
        .block_on(idn_link::transport::connect_quic(&at, tls(), &none))
        .err()
        .expect("no such site on the door");
    assert_eq!(classify(&e), Attempt::Failed, "{e}");
    assert!(door.turned_away(&name).unknown_site >= 1);
    // The stalled service gone, the places it held are free: the next try gets in.
    drop(first);
    drop(stalled);
    let _c = serve_c();
    rt.block_on(idn_link::transport::connect_quic(&at, tls(), &name))
        .expect("room again");

    rt.block_on(a.shutdown());
    rt.block_on(door.shutdown());
    rt.shutdown_timeout(Duration::from_secs(2));
}

/// A door shut down with a machine's connection on it lets its port go: opened again on
/// the same port at once, in the same runtime.
#[test]
fn a_door_shut_down_can_be_opened_again_at_once() {
    let d = dir("shared-door-again");
    let rt = runtime();
    let door = open_door(&rt, DoorOptions::default(), &[]);
    let at = door.local_addr().unwrap();
    let c = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: d.join("c"),
        passphrase: None,
    })
    .unwrap();
    let fp: [u8; 32] = idn_common::hex::unhex(&c.ca_fingerprint())
        .unwrap()
        .try_into()
        .unwrap();
    let name = idn_link::tls::site_name(&fp);
    let service = {
        let _in = rt.enter();
        idn_link::transport::QuicServer::on_door(
            door.door(),
            c.server_creds(),
            c.ca_der(),
            Some(name.clone()),
        )
    };
    let tls = idn_link::tls::join_config(fp, Arc::default()).unwrap();
    // (Held to the end: the client doesn't close its side first.)
    let client = rt
        .block_on(idn_link::transport::connect_quic(
            &at.to_string(),
            tls,
            &name,
        ))
        .expect("connected");
    let again = rt.block_on(async {
        door.shutdown().await;
        drop(service);
        drop(door);
        let off_site = OffSite {
            stun: Vec::new(),
            ..OffSite::default()
        };
        SharedDoor::open(at, off_site, DoorOptions::default())
    });
    let again = again.expect("the port is free once the door has shut down");
    assert_eq!(again.local_addr().unwrap(), at);
    drop(client);
    rt.block_on(again.shutdown());
    rt.shutdown_timeout(Duration::from_secs(2));
}

/// The door's public addresses, STUN and port mapping are the door's: a site on it offers
/// the door's addresses, refuses to set its own, and a site's settings naming its own
/// public addresses are refused at the start.
#[test]
fn the_door_s_settings_are_not_a_site_s() {
    let d = dir("shared-door-settings");
    let rt = runtime();
    let door = open_door(&rt, DoorOptions::default(), &["10.8.0.1:29206"]);
    // A site's own public addresses beside a shared door: refused.
    let mut cfg = on_door(&d.join("refused"), &door);
    cfg.off_site.quic_public = vec!["203.0.113.5:29206".into()];
    let e = cfg.check().unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("the door is shared"), "{e}");
    assert!(rt.block_on(SiteManager::start(cfg)).is_err());

    let a = rt
        .block_on(SiteManager::start(on_door(&d.join("a"), &door)))
        .unwrap();
    assert_eq!(a.quic_addresses(), ["10.8.0.1:29206"]);
    assert_eq!(a.quic_offer().quic, ["10.8.0.1:29206"]);
    assert_eq!(a.health()["door"]["public"][0], "10.8.0.1:29206");
    for e in [
        a.set_quic_public(&["203.0.113.5:29206".into()])
            .unwrap_err(),
        a.set_stun_servers(&["stun.example.org".into()])
            .unwrap_err(),
        a.set_portmap(true).unwrap_err(),
    ] {
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(e.to_string(), "the door is shared: set on the process");
    }
    // The remote access setting: the door's three as read pass, a change is refused.
    let ra = a.remote_access();
    assert_eq!(ra.quic_public, ["10.8.0.1:29206"]);
    a.set_remote_access(ra.clone()).unwrap();
    let mut changed = ra.clone();
    changed.quic_public = vec!["203.0.113.5:29206".into()];
    let e = a.set_remote_access(changed).unwrap_err();
    assert_eq!(e.to_string(), "the door is shared: set on the process");
    assert_eq!(a.quic_addresses(), ["10.8.0.1:29206"]);

    rt.block_on(a.shutdown());
    rt.block_on(door.shutdown());
    rt.shutdown_timeout(Duration::from_secs(2));
}
