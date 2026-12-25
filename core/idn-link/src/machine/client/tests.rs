//! Tests of the link client: the outbox following the site, a join with no answer, a
//! command sent twice at once.

use super::*;
use std::sync::atomic::Ordering::Relaxed;

/// A link client with no site, in a folder of its own (kept while the test runs).
fn client(name: &str) -> (LinkClient, idn_common::testing::TempDir) {
    let dir = idn_common::testing::TempDir::new(name);
    let c = LinkClient::start(LinkConfig {
        state_dir: dir.to_path_buf(),
        name: "test machine".into(),
        version: "0".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    (c, dir)
}

/// Items queued for a site that is no longer the active one, which can't be deleted: the
/// outbox keeps the old site's note and nothing is sent from it until they are gone
/// (noted as the new site's, they went to its Site Manager).
#[test]
fn another_sites_items_are_not_sent_while_they_cant_be_deleted() {
    let (c, dir) = client("link-outbox-foreign");
    let note = dir.join("outbox.site");
    std::fs::write(&note, "aaaa").unwrap();
    c.send("note", b"for site aaaa".to_vec()).unwrap();
    c.0.outbox.fail_removes.store(true, Relaxed);
    // The active site is none now: the items were site aaaa's.
    c.follow_outbox(None);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "aaaa");
    assert!(!c.outbox_is_ours(), "nothing sent while they are there");
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    // Once they can be deleted: gone, and the note follows the active site.
    c.0.outbox.fail_removes.store(false, Relaxed);
    assert!(c.outbox_is_ours());
    assert_eq!(c.0.outbox.len().unwrap(), 0);
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "");
    c.stop();
}

/// A Site Manager that takes the join and never answers: the join gives up after its
/// wait (it waited for ever, and the Node's join call with it).
#[test]
fn a_join_never_answered_gives_up() {
    let (c, dir) = client("link-join-silent");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let (creds, ca) = (a.server_creds(), a.ca_der());
    let me = c.clone();
    let (r, took) = runtime().block_on(async move {
        let door = Arc::new(
            idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), transport::door_limits())
                .unwrap(),
        );
        let port = door.local_addr().unwrap().port();
        let server = transport::QuicServer::on_door(door, creds, ca, None);
        // The Site Manager: takes the join's stream and its item, and never answers.
        tokio::spawn(async move {
            while let Some(link) = server.accept().await {
                tokio::spawn(async move {
                    if let Ok((_s, mut r)) = link.accept().await {
                        let _ = wire::read_item(&mut r).await;
                        std::future::pending::<()>().await;
                    }
                });
            }
        });
        let token =
            crate::token::Token::new(&a.ca_fingerprint(), vec![format!("idn://127.0.0.1:{port}")])
                .unwrap();
        let t = std::time::Instant::now();
        let r = me.join(&token, Duration::from_secs(1)).await;
        (r, t.elapsed())
    });
    let e = r.err().expect("no join without an answer");
    assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    c.stop();
}

/// The same command arriving twice at once (sent again after a reconnect) runs once, and
/// both get its answer (the second could be answered "may have
/// run" while the first ran).
#[test]
fn a_command_sent_twice_at_once_runs_once() {
    let (c, _dir) = client("link-command-twice");
    let mut programs = c.commands().unwrap();
    let it = Item::new(wire::OP_REQUEST, "plant.start", b"{}".to_vec());
    let (one, two) = (c.clone(), c.clone());
    let (a, b, runs) = runtime().block_on(async move {
        // The program: answers each command after a moment, counting them.
        let program = tokio::spawn(async move {
            let mut runs = 0;
            while let Ok(Some(cmd)) =
                tokio::time::timeout(Duration::from_secs(2), programs.recv()).await
            {
                runs += 1;
                tokio::time::sleep(Duration::from_millis(200)).await;
                cmd.answer(true, b"done".to_vec());
            }
            runs
        });
        let (i1, i2) = (it.clone(), it);
        let a = tokio::spawn(async move { one.command(i1, "site-1").await });
        let b = tokio::spawn(async move { two.command(i2, "site-1").await });
        (a.await.unwrap(), b.await.unwrap(), program.await.unwrap())
    });
    assert_eq!(runs, 1);
    assert_eq!(a, (wire::ST_OK, b"done".to_vec()));
    assert_eq!(b, a);
    c.stop();
}

/// Sites a test sets: the active one as `site` says.
struct TestSites {
    key: idn_open_protocol::trust::pki::KeyFile,
    site: Mutex<Option<LinkSite>>,
}

impl SiteStore for TestSites {
    fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
        &self.key
    }
    fn active(&self) -> Option<LinkSite> {
        self.site.lock_ok().clone()
    }
    fn join(&self, _j: &Joined) -> io::Result<String> {
        Err(err("no joins here"))
    }
    fn keep_crl(&self, _slot: &str, _der: &[u8]) {}
    fn leave(&self) -> io::Result<()> {
        Ok(())
    }
}

/// The new site's hello coming as soon as the site is the active one, while the switch
/// is still under way: its settings are kept (the switch cleared them
/// after following the outbox, so a hello in between lost them until the next one).
#[test]
fn a_new_sites_settings_from_a_hello_during_the_switch_are_kept() {
    let dir = idn_common::testing::TempDir::new("link-site-switch");
    let sites = Arc::new(TestSites {
        key: idn_open_protocol::trust::pki::KeyFile::load_or_create(&dir.join("device.key"))
            .unwrap(),
        site: Mutex::new(None),
    });
    let c = LinkClient::start(LinkConfig {
        state_dir: dir.join("link"),
        name: "test machine".into(),
        version: "0".into(),
        sites: Some(sites.clone()),
        settings: None,
        carrier: None,
    })
    .unwrap();
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let creds = Arc::new(DeviceCreds {
        key: sites.key.clone(),
        cert_der: Vec::new(),
        anchor: Arc::new(idn_open_protocol::trust::pki::Anchor::new(a.ca_der()).unwrap()),
    });
    let b = LinkSite {
        slot: "site-2".into(),
        urls: vec!["ws://127.0.0.1:1/l".into()],
        ca: a.ca_der(),
        cert: b"site 2".to_vec(),
        crl: Vec::new(),
        name: String::new(),
        tags: BTreeMap::new(),
    };
    let settings = br#"{"modules":{"m":1}}"#;
    // A hand-over running: the switch (this one, or the 2 s look's) waits for it.
    let one = c.0.config.one.lock_ok();
    *sites.site.lock_ok() = Some(b.clone());
    let me = c.clone();
    let switch = std::thread::spawn(move || me.refresh_site());
    // The hello, as soon as the new site is the active one.
    let t = std::time::Instant::now();
    let mut hello = false;
    while t.elapsed() < Duration::from_millis(500) {
        if c.still_site(&b) {
            c.apply_config(settings, &creds, &b, true);
            hello = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(one);
    switch.join().unwrap();
    if !hello {
        c.apply_config(settings, &creds, &b, true);
    }
    assert_eq!(c.site_config(), serde_json::json!({"modules": {"m": 1}}));
    c.stop();
}

/// A command the program's queue had no room for is run when sent again once there is
/// room (the "not taken" answer was kept as the command's for good).
#[test]
fn a_command_refused_for_a_full_queue_runs_when_sent_again() {
    let (c, _dir) = client("link-command-full");
    let mut programs = c.commands().unwrap();
    // The program's queue full.
    loop {
        let (reply, _) = oneshot::channel();
        let filler = Command {
            kind: "filler".into(),
            payload: Vec::new(),
            id: String::new(),
            slot: String::new(),
            reply,
        };
        if c.0.commands.try_send(filler).is_err() {
            break;
        }
    }
    let it = Item::new(wire::OP_REQUEST, "plant.start", b"{}".to_vec());
    let me = c.clone();
    let (first, again) = runtime().block_on(async move {
        let first = me.command(it.clone(), "site-1").await;
        // The queue drained; the program answers what comes next.
        while programs.try_recv().is_ok() {}
        let program = tokio::spawn(async move {
            if let Some(cmd) = programs.recv().await {
                // (It carries the slot whose link it came on.)
                assert_eq!(cmd.slot(), "site-1");
                cmd.answer(true, b"done".to_vec());
            }
        });
        let again = me.command(it, "site-1").await;
        program.await.unwrap();
        (first, again)
    });
    assert_eq!(first.0, wire::ST_UNKNOWN);
    let no = idn_common::code::Refusal::read(&first.1, idn_common::code::Code::Internal);
    assert_eq!(no.code, idn_common::code::Code::NotRunning);
    assert_eq!(no.text, "no program takes commands on this machine");
    assert_eq!(again, (wire::ST_OK, b"done".to_vec()));
    c.stop();
}

/// The name a join or a hello offers: the Node's, a default said to be one whatever its
/// files said at the start (a name one site gave the machine was offered to the next as set
/// on purpose); without a Node the files', else the one the link started with; blanks
/// skipped.
#[test]
fn the_name_offered_is_the_nodes() {
    let node = |name: &str, set: bool| {
        Some(MachineName {
            name: name.into(),
            set,
        })
    };
    let offered = |node, files, started| {
        let n = name_to_offer(node, files, started);
        (n.name, n.set)
    };
    let set = |n: &str| (n.to_owned(), true);
    assert_eq!(offered(node("U4", true), None, "HOST"), set("U4"));
    assert_eq!(offered(node("U4", true), Some("HOST"), "HOST"), set("U4"));
    assert_eq!(offered(node(" U4 ", true), Some("  "), "HOST"), set("U4"));
    // The default: offered as one.
    let default = ("HOST".to_owned(), false);
    assert_eq!(
        offered(node("HOST", false), Some("Stage"), "Stage"),
        default
    );
    assert_eq!(offered(node("HOST", false), None, "host"), default);
    // No Node here, or one with no name.
    assert_eq!(offered(None, Some(" Booth "), "HOST"), set("Booth"));
    assert_eq!(
        offered(node("", false), Some("Booth"), "HOST"),
        set("Booth")
    );
    assert_eq!(offered(None, None, "HOST"), set("HOST"));
}

/// A client with no Node around it offers the name it started with, and its status says
/// the name offered.
#[test]
fn a_client_on_its_own_offers_its_start_name() {
    let (c, _dir) = client("idn-link-name-now");
    assert_eq!(c.name_in("site-1").name, "test machine");
    assert_eq!(c.name_for(&[7; 32]).name, "test machine");
    assert_eq!(c.machine_name(), "test machine");
    assert_eq!(c.status().name, "test machine");
    c.stop();
}

/// The site's name picks its service on a door several sites share: a door with no room
/// for the site closes the connection as busy, and the client reads that as busy (tried
/// again soon), not as QUIC failing; another site's name isn't answered at all. A door of
/// one site's own takes any name (an older machine's `idn-site-manager` too).
#[test]
fn a_busy_door_is_read_as_busy_and_the_name_picks_the_site() {
    use crate::busy::{Attempt, classify};
    let dir = idn_common::testing::TempDir::new("link-door-busy");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let (creds, ca) = (a.server_creds(), a.ca_der());
    let fp: [u8; 32] = idn_common::hex::unhex(&a.ca_fingerprint())
        .unwrap()
        .try_into()
        .unwrap();
    let name = crate::tls::site_name(&fp);
    assert_eq!(name, crate::tls::site_name_of(&ca).unwrap());
    runtime().block_on(async move {
        let tls = || crate::tls::join_config(fp, Arc::default()).unwrap();
        let limits = idn_nat::door::DoorLimits {
            handshakes_per_site: 1,
            ..transport::door_limits()
        };
        let shared =
            Arc::new(idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), limits).unwrap());
        let at = shared.local_addr().unwrap().to_string();
        // The site's service, its arrivals not taken: each holds the site's place.
        let _site = transport::QuicServer::on_door(
            shared.clone(),
            creds.clone(),
            ca.clone(),
            Some(name.clone()),
        );
        let first = transport::connect_quic(&at, tls(), &name)
            .await
            .expect("room for one");
        let e = transport::connect_quic(&at, tls(), &name)
            .await
            .err()
            .expect("no room for a second");
        assert_eq!(classify(&e), Attempt::Busy, "{e}");
        assert_eq!(shared.turned_away(&name).busy, 1);
        // Another site's name: no such site on this door, the handshake fails.
        let other = crate::tls::site_name(&[7u8; 32]);
        let e = transport::connect_quic(&at, tls(), &other)
            .await
            .err()
            .expect("not a site of this door");
        assert_eq!(classify(&e), Attempt::Failed, "{e}");
        assert_eq!(shared.turned_away(&name).unknown_site, 1);
        drop(first);
        // A door of one site's own: the site's name and the old one both reach it.
        let own = Arc::new(
            idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), transport::door_limits())
                .unwrap(),
        );
        let at = own.local_addr().unwrap().to_string();
        let _own = transport::QuicServer::on_door(own, creds, ca, None);
        for n in [name.as_str(), crate::tls::SERVER_NAME] {
            let l = transport::connect_quic(&at, tls(), n)
                .await
                .unwrap_or_else(|e| panic!("{n}: {e}"));
            assert_eq!(l.alpn, crate::tls::ALPN_JOIN);
        }
    });
}

/// Settings that come while a program is first given the ones held reach it too, after
/// those.
#[test]
fn settings_that_come_during_the_first_hand_over_are_not_lost() {
    let (c, _dir) = client("link-config-first");
    c.take_settings(serde_json::json!({"modules": {"m": 1}}));
    let (tx, rx) = std::sync::mpsc::channel();
    let me = c.clone();
    let first = std::sync::atomic::AtomicBool::new(true);
    c.set_on_config(move |cfg| {
        // The newer ones while the first are being taken.
        if first.swap(false, Relaxed) {
            me.take_settings(serde_json::json!({"modules": {"m": 2}}));
        }
        let _ = tx.send(cfg["modules"]["m"].as_i64());
    });
    let wait = Duration::from_secs(20);
    assert_eq!(rx.recv_timeout(wait).unwrap(), Some(1));
    assert_eq!(rx.recv_timeout(wait).unwrap(), Some(2));
    c.stop();
}

/// Items queued once another site is the active one, while the last site's link is still
/// up: not sent on it (its Site Manager took them, and they were forgotten as delivered).
#[test]
fn items_queued_after_a_switch_dont_go_out_on_the_last_sites_link() {
    let dir = idn_common::testing::TempDir::new("link-drain-switch");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let (creds, ca) = (a.server_creds(), a.ca_der());
    let fp: [u8; 32] = idn_common::hex::unhex(&a.ca_fingerprint())
        .unwrap()
        .try_into()
        .unwrap();
    let site = |slot: &str| LinkSite {
        slot: slot.into(),
        urls: vec!["ws://127.0.0.1:1/l".into()],
        ca: a.ca_der(),
        cert: Vec::new(),
        crl: Vec::new(),
        name: String::new(),
        tags: BTreeMap::new(),
    };
    let (last, now) = (site("site-1"), site("site-2"));
    let c = LinkClient::start(LinkConfig {
        state_dir: dir.join("link"),
        name: "test machine".into(),
        version: "0".into(),
        sites: Some(Arc::new(TestSites {
            key: idn_open_protocol::trust::pki::KeyFile::load_or_create(&dir.join("device.key"))
                .unwrap(),
            site: Mutex::new(Some(now.clone())),
        })),
        settings: None,
        carrier: None,
    })
    .unwrap();
    c.send("note", b"for site 2".to_vec()).unwrap();
    let me = c.clone();
    runtime().block_on(async move {
        let door = Arc::new(
            idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), transport::door_limits())
                .unwrap(),
        );
        let at = door.local_addr().unwrap().to_string();
        let server = transport::QuicServer::on_door(door, creds, ca, None);
        // A Site Manager that stores every batch.
        tokio::spawn(async move {
            while let Some(link) = server.accept().await {
                tokio::spawn(async move {
                    while let Ok((mut s, mut r)) = link.accept().await {
                        let mut n = 0;
                        while wire::read_item(&mut r).await.is_ok() {
                            n += 1;
                        }
                        let _ =
                            wire::write_answer(&mut s, wire::ST_OK, &vec![wire::ST_OK; n]).await;
                    }
                });
            }
        });
        let tls = crate::tls::join_config(fp, Arc::default()).unwrap();
        let link = transport::connect_quic(&at, tls, crate::tls::SERVER_NAME)
            .await
            .unwrap();
        // The last site's link: ends without sending.
        let e = tokio::time::timeout(Duration::from_secs(1), me.drain(&link, &last)).await;
        assert!(e.is_ok(), "the last site's link stops sending");
        assert_eq!(me.0.outbox.len().unwrap(), 1, "kept for the new site");
        // The new site's: sent and forgotten.
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::select! {
                e = me.drain(&link, &now) => panic!("{e}"),
                _ = async {
                    while me.0.outbox.len().unwrap() > 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
        })
        .await
        .expect("sent to the new site");
    });
    c.stop();
}
