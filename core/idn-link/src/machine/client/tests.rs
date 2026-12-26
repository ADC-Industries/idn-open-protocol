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
    fn revoked(&self, _site: &LinkSite) {}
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
            c.apply_config(settings, &creds, &b, true).unwrap();
            hello = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(one);
    switch.join().unwrap();
    if !hello {
        c.apply_config(settings, &creds, &b, true).unwrap();
    }
    assert_eq!(c.site_config(), serde_json::json!({"modules": {"m": 1}}));
    c.stop();
}

/// Settings from a site this machine has just left are answered as a conflict, and ones that
/// don't read as a bad request; neither changes the settings held. (Both were answered as
/// taken, and the Site Manager showed them as applied.)
#[test]
fn settings_not_applied_are_refused() {
    let dir = idn_common::testing::TempDir::new("link-settings-refused");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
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
    let (left, now) = (site("site-1"), site("site-2"));
    let sites = Arc::new(TestSites {
        key: idn_open_protocol::trust::pki::KeyFile::load_or_create(&dir.join("device.key"))
            .unwrap(),
        site: Mutex::new(Some(now.clone())),
    });
    let creds = Arc::new(DeviceCreds {
        key: sites.key.clone(),
        cert_der: Vec::new(),
        anchor: Arc::new(idn_open_protocol::trust::pki::Anchor::new(a.ca_der()).unwrap()),
    });
    let c = LinkClient::start(LinkConfig {
        state_dir: dir.join("link"),
        name: "test machine".into(),
        version: "0".into(),
        sites: Some(sites),
        settings: None,
        carrier: None,
    })
    .unwrap();
    let held = br#"{"modules":{"m":1}}"#;
    c.apply_config(held, &creds, &now, false).unwrap();
    let late = br#"{"modules":{"m":2}}"#;
    let no = c.apply_config(late, &creds, &left, false).unwrap_err();
    assert_eq!(no.code, idn_common::code::Code::Conflict, "{}", no.text);
    let no = c.apply_config(b"{", &creds, &now, false).unwrap_err();
    assert_eq!(no.code, idn_common::code::Code::BadRequest, "{}", no.text);
    assert_eq!(c.site_config(), serde_json::json!({"modules": {"m": 1}}));
    c.stop();
}

/// What the Site Manager's answer to a batch does to the outbox: an item it couldn't store
/// now stays with all after it, in order; one it refused for good, or has already, goes; an
/// answer that isn't one status an item forgets nothing.
#[test]
fn a_batchs_answer_decides_what_stays_in_the_outbox() {
    let dir = idn_common::testing::TempDir::new("link-drain-statuses");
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
    let site = LinkSite {
        slot: "site-1".into(),
        urls: vec!["ws://127.0.0.1:1/l".into()],
        ca: a.ca_der(),
        cert: Vec::new(),
        crl: Vec::new(),
        name: String::new(),
        tags: BTreeMap::new(),
    };
    let c = LinkClient::start(LinkConfig {
        state_dir: dir.join("link"),
        name: "test machine".into(),
        version: "0".into(),
        sites: Some(Arc::new(TestSites {
            key: idn_open_protocol::trust::pki::KeyFile::load_or_create(&dir.join("device.key"))
                .unwrap(),
            site: Mutex::new(Some(site.clone())),
        })),
        settings: None,
        carrier: None,
    })
    .unwrap();
    for i in 1..=4 {
        c.send("note", vec![i]).unwrap();
    }
    let me = c.clone();
    runtime().block_on(async move {
        let door = Arc::new(
            idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), transport::door_limits())
                .unwrap(),
        );
        let at = door.local_addr().unwrap().to_string();
        let server = transport::QuicServer::on_door(door, creds, ca, None);
        // A Site Manager that says what the test wants to each batch; what it was sent.
        let answers: [&[u8]; 4] = [
            &[wire::ST_OK, wire::ST_REFUSED, wire::ST_ERROR, wire::ST_OK],
            // (No room now, for an item that is no file: as one that couldn't be stored.)
            &[wire::ST_LATER, wire::ST_OK],
            &[wire::ST_OK],
            &[wire::ST_OK, wire::ST_DUPLICATE],
        ];
        let (tx, mut sent) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let link = server.accept().await.expect("a link");
            for say in answers {
                let (mut s, mut r) = link.accept().await.expect("a batch");
                let mut batch = Vec::new();
                while let Ok(it) = wire::read_item(&mut r).await {
                    batch.push(it.payload);
                }
                let _ = tx.send(batch);
                let _ = wire::write_answer(&mut s, wire::ST_OK, say).await;
            }
            // (Kept up until the test ends.)
            std::future::pending::<()>().await;
        });
        let tls = crate::tls::join_config(fp, Arc::default()).unwrap();
        let link = transport::connect_quic(&at, tls, crate::tls::SERVER_NAME)
            .await
            .unwrap();
        let limit = Duration::from_secs(20);
        // The third couldn't be stored: it and the fourth stay, the second is dropped.
        let e = tokio::time::timeout(limit, me.drain(&link, &site)).await;
        let e = e.expect("sending ends at an item not stored");
        assert!(e.to_string().contains("couldn't store"), "{e}");
        assert_eq!(sent.recv().await.unwrap(), [[1], [2], [3], [4]]);
        assert_eq!(waiting(&me), [[3], [4]]);
        let e = tokio::time::timeout(limit, me.drain(&link, &site)).await;
        e.expect("sending ends at an item there is no room for");
        assert_eq!(sent.recv().await.unwrap(), [[3], [4]]);
        assert_eq!(waiting(&me), [[3], [4]]);
        // One status for two items: nothing is taken as stored.
        let e = tokio::time::timeout(limit, me.drain(&link, &site)).await;
        e.expect("sending ends at an answer that doesn't fit");
        assert_eq!(sent.recv().await.unwrap(), [[3], [4]]);
        assert_eq!(waiting(&me), [[3], [4]]);
        // Stored now, one of them had before: both forgotten.
        tokio::time::timeout(limit, async {
            tokio::select! {
                e = me.drain(&link, &site) => panic!("{e}"),
                _ = async {
                    while me.0.outbox.len().unwrap() > 0 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
        })
        .await
        .expect("the outbox empties");
        assert_eq!(sent.recv().await.unwrap(), [[3], [4]]);
    });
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

/// A machine that joins, which has shown nothing yet, can send little before it is read and
/// open next to no streams: it had an enrolled machine's, tens of megabytes on hundreds of
/// streams.
#[test]
fn a_join_holds_little_before_its_token_is_checked() {
    use tokio::io::AsyncWriteExt as _;
    let dir = idn_common::testing::TempDir::new("link-join-little");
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
    runtime().block_on(async move {
        let door = Arc::new(
            idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), transport::door_limits())
                .unwrap(),
        );
        let at = door.local_addr().unwrap().to_string();
        let server = transport::QuicServer::on_door(door, creds, ca, None);
        let tls = crate::tls::join_config(fp, Arc::default()).unwrap();
        let near = transport::connect_quic(&at, tls, crate::tls::SERVER_NAME)
            .await
            .unwrap();
        // (Taken, and nothing of it read.)
        let _far = server.accept().await.expect("the join");
        let soon = Duration::from_millis(500);
        let (mut streams, mut sent) = (Vec::new(), 0);
        while let Ok(s) = tokio::time::timeout(soon, near.open()).await {
            let (mut s, r) = s.unwrap();
            while let Ok(n) = tokio::time::timeout(soon, s.write(&[0u8; 4096])).await {
                sent += n.unwrap();
                assert!(sent <= 64 << 10, "{sent} bytes taken");
            }
            streams.push((s, r));
            assert!(streams.len() <= 2, "{} streams", streams.len());
        }
        assert!(sent > 0);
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

/// The active site can't be read for a moment: the link keeps the site it has, and the
/// outbox what was queued for it (taken for no site at all, one failed read emptied it). The
/// same when the client starts in that moment: it takes the site up once it reads again.
#[test]
fn a_site_that_cant_be_read_keeps_the_outbox() {
    use crate::machine::sites::Standalone;
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("link-site-unread");
    let sites = Standalone::open(&dir).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&sites.key().spki(), "PC", "app").unwrap();
    sites
        .join(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["ws://127.0.0.1:1/l".into()],
            name: "PC".into(),
            name_given: true,
            site_name: None,
            tags: BTreeMap::new(),
        })
        .unwrap();
    let start = || {
        LinkClient::start(LinkConfig {
            state_dir: dir.to_path_buf(),
            name: "test machine".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap()
    };
    let crt = dir.join("sites").join("site-1").join("device.crt");
    let bytes = std::fs::read(&crt).unwrap();
    let note = || std::fs::read_to_string(dir.join("outbox.site")).unwrap();
    // (A folder in its place: there, and not readable as a file. Under the look's own hold:
    // the look every 2 s sees either, never the moment between.)
    let break_it = |c: &LinkClient| {
        let _one = c.0.site.refreshing.lock_ok();
        std::fs::remove_file(&crt).unwrap();
        std::fs::create_dir(&crt).unwrap();
    };
    let mend_it = |c: &LinkClient| {
        let _one = c.0.site.refreshing.lock_ok();
        std::fs::remove_dir(&crt).unwrap();
        std::fs::write(&crt, &bytes).unwrap();
    };
    let c = start();
    let whose = note();
    assert!(!whose.is_empty());
    c.send("note", b"for the site".to_vec()).unwrap();
    break_it(&c);
    c.refresh_site();
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    assert_eq!((c.status().enrolled, note()), (true, whose.clone()));
    assert_eq!(c.site_slot().as_deref(), Some("site-1"));
    c.stop();
    c.close_outbox();
    drop(c);
    // Started while it can't be read.
    let c = start();
    c.refresh_site();
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    assert_eq!((c.status().enrolled, note()), (false, whose.clone()));
    assert!(!c.outbox_is_ours(), "nothing sent, and nothing deleted");
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    mend_it(&c);
    c.refresh_site();
    assert!(c.status().enrolled && c.outbox_is_ours());
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    assert_eq!(note(), whose);
    c.stop();
}

/// Started with the site's CA certificate damaged: the status says why there is no link,
/// naming the file, until it reads again.
#[test]
fn a_start_with_a_damaged_site_says_why_in_the_status() {
    let dir = idn_common::testing::TempDir::new("link-start-damaged-ca");
    use crate::machine::sites::Standalone;
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let sites = Standalone::open(&dir).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&sites.key().spki(), "PC", "app").unwrap();
    sites
        .join(&Joined {
            ca: ca.cert_der(),
            cert,
            crl: Vec::new(),
            urls: vec!["ws://127.0.0.1:1/l".into()],
            name: "PC".into(),
            name_given: true,
            site_name: None,
            tags: BTreeMap::new(),
        })
        .unwrap();
    let crt = dir.join("sites").join("site-1").join("ca.crt");
    std::fs::write(&crt, b"not a certificate").unwrap();
    let c = LinkClient::start(LinkConfig {
        state_dir: dir.to_path_buf(),
        name: "test machine".into(),
        version: "0".into(),
        sites: None,
        settings: None,
        carrier: None,
    })
    .unwrap();
    let why = || c.status().last_error.unwrap_or_default();
    assert!(why().contains("ca.crt"), "{}", why());
    c.refresh_site();
    assert!(why().contains("ca.crt"), "{}", why());
    assert!(!c.status().enrolled);
    std::fs::write(&crt, ca.cert_der()).unwrap();
    c.refresh_site();
    assert!(c.status().enrolled);
    // (It may say by now that nobody answers at the site's address.)
    assert!(!why().contains("ca.crt"), "{}", why());
    c.stop();
}

/// Two sites a test switches between; the active one may be one that can't be read.
struct SwitchSites {
    key: idn_open_protocol::trust::pki::KeyFile,
    /// The active site's slot, and the site when it can be read.
    active: Mutex<(String, Option<LinkSite>)>,
}

impl SwitchSites {
    fn set(&self, slot: &str, site: Option<&LinkSite>) {
        *self.active.lock_ok() = (slot.to_owned(), site.cloned());
    }
}

impl SiteStore for SwitchSites {
    fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
        &self.key
    }
    fn active(&self) -> Option<LinkSite> {
        self.active.lock_ok().1.clone()
    }
    fn active_checked(&self) -> io::Result<Option<LinkSite>> {
        match self.active() {
            Some(s) => Ok(Some(s)),
            None => Err(err("not readable now (a test)")),
        }
    }
    fn switched_from(&self, slot: &str) -> bool {
        self.active.lock_ok().0 != slot
    }
    fn join(&self, _j: &Joined) -> io::Result<String> {
        Err(err("no joins here"))
    }
    fn keep_crl(&self, _slot: &str, _der: &[u8]) {}
    fn revoked(&self, _site: &LinkSite) {}
    fn leave(&self) -> io::Result<()> {
        Ok(())
    }
}

/// A client whose active site is the first of two (`site-1` and `site-2`, each with a CA
/// of its own), those two, and its folder.
fn switching(
    name: &str,
) -> (
    LinkClient,
    Arc<SwitchSites>,
    [LinkSite; 2],
    idn_common::testing::TempDir,
) {
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new(name);
    let two = ["site-1", "site-2"].map(|slot| LinkSite {
        slot: slot.into(),
        urls: vec!["ws://127.0.0.1:1/l".into()],
        ca: Ca::from_key(KeyFile::generate().unwrap())
            .unwrap()
            .cert_der(),
        cert: Vec::new(),
        crl: Vec::new(),
        name: String::new(),
        tags: BTreeMap::new(),
    });
    let sites = Arc::new(SwitchSites {
        key: KeyFile::load_or_create(&dir.join("device.key")).unwrap(),
        active: Mutex::new(("site-1".into(), Some(two[0].clone()))),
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
    (c, sites, two, dir)
}

/// Started while the active site can't be read: when it reads and is the site of the last
/// run, the link starts on it and nobody is told of another site (what the Site Manager had
/// set here was cleared). Another site is told as ever.
#[test]
fn the_same_site_read_late_after_a_start_is_no_change() {
    let (c, sites, [one, two], dir) = switching("link-start-unread");
    c.send("note", b"first".to_vec()).unwrap();
    let closed = |c: LinkClient| {
        c.stop();
        c.close_outbox();
    };
    closed(c);
    for (site, told) in [(&one, 0), (&two, 1)] {
        sites.set("site-1", None);
        let c = LinkClient::start(LinkConfig {
            state_dir: dir.join("link"),
            name: "test machine".into(),
            version: "0".into(),
            sites: Some(sites.clone()),
            settings: None,
            carrier: None,
        })
        .unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = count.clone();
        c.set_on_site(move || {
            n.fetch_add(1, Relaxed);
        });
        c.refresh_site();
        assert!(c.site_slot().is_none());
        sites.set(&site.slot, Some(site));
        c.refresh_site();
        assert!(c.still_site(site) && c.outbox_is_ours());
        assert_eq!(count.load(Relaxed), told);
        assert_eq!(waiting(&c).len(), 1 - told, "{}", site.slot);
        closed(c);
    }
}

/// The payloads waiting in the outbox, in order.
fn waiting(c: &LinkClient) -> Vec<Vec<u8>> {
    let items = c.0.outbox.peek(0, 100).unwrap();
    items.into_iter().map(|(_, it)| it.payload).collect()
}

/// Switched to a site that can't be read: the last site's link ends all the same, and the
/// outbox is held, neither sent nor emptied (the machine stayed linked to the last site and
/// sent it everything, what was queued after the switch too). Once the new site reads, the
/// last one's items go and those queued since are the new one's; switched back instead,
/// nothing is lost.
#[test]
fn a_switch_to_a_site_that_cant_be_read_ends_the_last_sites_link() {
    let (c, sites, [one, two], dir) = switching("link-switch-unread");
    let note = || {
        let s = std::fs::read_to_string(dir.join("link").join("outbox.site")).unwrap();
        s.lines().next().unwrap().to_owned()
    };
    let id = |s: &LinkSite| crate::machine::sites::ca_id(&s.ca).unwrap();
    assert!(c.still_site(&one));
    c.send("note", b"first".to_vec()).unwrap();
    // Not readable, and still the same site: as it was.
    sites.set("site-1", None);
    c.refresh_site();
    assert!(c.still_site(&one));
    // Another one.
    sites.set("site-2", None);
    c.refresh_site();
    assert!(!c.still_site(&one) && c.site_slot().is_none());
    let st = c.status();
    assert!(!st.enrolled && !st.connected && st.site.is_none(), "{st:?}");
    c.send("note", b"second".to_vec()).unwrap();
    c.refresh_site();
    assert!(!c.outbox_is_ours(), "nothing sent");
    assert_eq!(waiting(&c), [b"first".to_vec(), b"second".to_vec()]);
    assert_eq!(note(), id(&one));
    // Back to the first: linked again, with all that waits.
    sites.set("site-1", Some(&one));
    c.refresh_site();
    assert!(c.still_site(&one) && c.outbox_is_ours());
    assert_eq!(waiting(&c).len(), 2);
    // To the second again, which then reads.
    sites.set("site-2", None);
    c.refresh_site();
    c.send("note", b"third".to_vec()).unwrap();
    sites.set("site-2", Some(&two));
    c.refresh_site();
    assert!(c.still_site(&two) && c.outbox_is_ours());
    assert_eq!(waiting(&c), [b"third".to_vec()]);
    assert_eq!(note(), id(&two));
    c.stop();
}

/// Restarted while the outbox is held for a site that can't be read: which items were the
/// last site's is still known. The new site gets those queued since the switch, before and
/// after the restart, and none of the last one's; switched back instead, nothing is lost and
/// nothing of the hold is left behind.
#[test]
fn a_held_outbox_is_still_parted_after_a_restart() {
    let (c, sites, [one, two], dir) = switching("link-held-restart");
    let note = || std::fs::read_to_string(dir.join("link").join("outbox.site")).unwrap();
    let id = |s: &LinkSite| crate::machine::sites::ca_id(&s.ca).unwrap();
    let again = |c: LinkClient| {
        c.stop();
        c.close_outbox();
        drop(c);
        LinkClient::start(LinkConfig {
            state_dir: dir.join("link"),
            name: "test machine".into(),
            version: "0".into(),
            sites: Some(sites.clone()),
            settings: None,
            carrier: None,
        })
        .unwrap()
    };
    let queue = |c: &LinkClient, what: &[u8]| c.send("note", what.to_vec()).unwrap();
    queue(&c, b"first");
    sites.set("site-2", None);
    c.refresh_site();
    queue(&c, b"second");
    // Back to the first, over a restart.
    let c = again(c);
    assert!(!c.outbox_is_ours());
    assert_eq!(waiting(&c).len(), 2);
    sites.set("site-1", Some(&one));
    c.refresh_site();
    assert!(c.outbox_is_ours());
    assert_eq!(waiting(&c), [b"first".to_vec(), b"second".to_vec()]);
    assert_eq!(note(), id(&one), "nothing held");
    // To the second, over a restart, which then reads.
    sites.set("site-2", None);
    c.refresh_site();
    queue(&c, b"third");
    let c = again(c);
    queue(&c, b"fourth");
    assert!(!c.outbox_is_ours());
    sites.set("site-2", Some(&two));
    c.refresh_site();
    assert!(c.still_site(&two) && c.outbox_is_ours());
    assert_eq!(waiting(&c), [b"third".to_vec(), b"fourth".to_vec()]);
    assert_eq!(note(), id(&two));
    c.stop();
}

/// The copies of files the last site's Site Manager was offered go when the site changes,
/// whether it had taken the offer or not (they were kept for 30 days); one offered to the
/// new site stays.
#[test]
fn a_site_change_takes_the_copies_offered_to_the_last_site() {
    let (c, sites, [_, two], _dir) = switching("link-switch-files");
    let big = vec![7u8; crate::files::INLINE_MAX as usize + 1];
    let offer = |name: &str| c.files().offer_bytes(&c, name, big.clone()).unwrap();
    let taken = offer("taken.bin");
    // (The Site Manager has the offer, and not the file yet.)
    let (seq, _) = c.0.outbox.peek(0, 1).unwrap().remove(0);
    c.0.outbox.remove(seq).unwrap();
    let queued = offer("queued.bin");
    assert_eq!(c.files().kept_out(), HashSet::from([taken, queued]));
    sites.set("site-2", None);
    c.refresh_site();
    assert_eq!(
        c.files().kept_out().len(),
        2,
        "not known yet whose they are"
    );
    let new = offer("new.bin");
    sites.set("site-2", Some(&two));
    c.refresh_site();
    assert_eq!(c.files().kept_out(), HashSet::from([new]));
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    c.stop();
}

/// The active site's `link.json` is damaged: set aside, the link is off, and the outbox
/// keeps what was queued for that site, over a restart too, until a token join brings its
/// addresses back.
#[test]
fn damaged_link_addresses_keep_the_outbox() {
    use crate::machine::sites::{LINK_FILE, Standalone};
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("link-addresses-damaged");
    let sites = Standalone::open(&dir).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (cert, _) = ca.issue(&sites.key().spki(), "PC", "app").unwrap();
    let joined = Joined {
        ca: ca.cert_der(),
        cert,
        crl: Vec::new(),
        urls: vec!["ws://127.0.0.1:1/l".into()],
        name: "PC".into(),
        name_given: true,
        site_name: None,
        tags: BTreeMap::new(),
    };
    sites.join(&joined).unwrap();
    let start = || {
        LinkClient::start(LinkConfig {
            state_dir: dir.to_path_buf(),
            name: "test machine".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap()
    };
    let link = dir.join("sites").join("site-1").join(LINK_FILE);
    let c = start();
    c.send("note", b"for the site".to_vec()).unwrap();
    std::fs::write(&link, b"{\"urls\": [").unwrap();
    c.refresh_site();
    assert!(!c.status().enrolled && !link.exists());
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    c.stop();
    c.close_outbox();
    drop(c);
    let c = start();
    assert!(!c.status().enrolled);
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    {
        // (Under the look's own hold: it never sees the slot half made.)
        let _one = c.0.site.refreshing.lock_ok();
        sites.join(&joined).unwrap();
    }
    c.refresh_site();
    assert!(c.status().enrolled && c.outbox_is_ours());
    assert_eq!(c.0.outbox.len().unwrap(), 1);
    c.stop();
}

/// A site that revoked this machine is asked no more: the link is off, the status says why,
/// and a restart doesn't ask it again. (It was asked for ever.)
#[test]
fn a_site_that_revoked_the_machine_is_asked_no_more() {
    use crate::machine::sites::Standalone;
    use idn_open_protocol::trust::pki::{Ca, KeyFile};
    let dir = idn_common::testing::TempDir::new("link-revoked");
    let sites = Standalone::open(&dir).unwrap();
    let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let join = || {
        let (cert, _) = ca.issue(&sites.key().spki(), "PC", "app").unwrap();
        sites
            .join(&Joined {
                ca: ca.cert_der(),
                cert,
                crl: Vec::new(),
                urls: vec!["ws://127.0.0.1:1/l".into()],
                name: "PC".into(),
                name_given: true,
                site_name: None,
                tags: BTreeMap::new(),
            })
            .unwrap();
    };
    join();
    let start = || {
        LinkClient::start(LinkConfig {
            state_dir: dir.to_path_buf(),
            name: "test machine".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap()
    };
    let c = start();
    let site = c.0.site.now.lock_ok().clone().expect("the site");
    // Said of a certificate from before a new join: nothing.
    c.site_revoked(&LinkSite {
        cert: vec![1],
        ..site.clone()
    });
    assert!(c.status().enrolled && !c.status().revoked);
    c.site_revoked(&site);
    let st = c.status();
    assert!(st.revoked && !st.enrolled && !st.connected);
    assert_eq!(c.site_slot(), None);
    // Joined again: over.
    join();
    c.refresh_site();
    assert!(c.status().enrolled && !c.status().revoked);
    let site = c.0.site.now.lock_ok().clone().expect("the site");
    c.site_revoked(&site);
    c.stop();
    c.close_outbox();
    drop(c);
    let c = start();
    assert!(!c.status().enrolled);
    c.stop();
}

/// The outbox's note of its site can't be read for a moment: nothing is sent from it until
/// it says whose items those are (taken for no site's, they went to the site active now).
#[test]
fn an_outbox_that_cant_say_whose_it_is_is_not_sent() {
    let (c, dir) = client("link-outbox-note");
    let note = dir.join("outbox.site");
    c.send("note", b"for site aaaa".to_vec()).unwrap();
    std::fs::create_dir(&note).unwrap();
    c.follow_outbox(None);
    assert!(!c.outbox_is_ours());
    assert_eq!(c.0.outbox.len().unwrap(), 1, "not deleted either");
    // It reads again: another site's, deleted.
    std::fs::remove_dir(&note).unwrap();
    std::fs::write(&note, "aaaa").unwrap();
    assert!(c.outbox_is_ours());
    assert_eq!(c.0.outbox.len().unwrap(), 0);
    c.stop();
}

/// A waiting token join that is cancelled joins nothing, even when its site admits the
/// machine in the very moment it is asked; one left alone joins once admitted.
#[test]
fn a_cancelled_waiting_join_joins_nothing() {
    use std::sync::atomic::Ordering::SeqCst;
    let (c, dir) = client("link-join-cancel");
    let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
        state_dir: dir.join("authority"),
        passphrase: None,
    })
    .unwrap();
    let (creds, ca) = (a.server_creds(), a.ca_der());
    let me = c.clone();
    let wait = Duration::from_secs(20);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (asked_tx, mut asked) = mpsc::channel::<()>(8);
    runtime().block_on(async move {
        let door = Arc::new(
            idn_nat::door::Door::bind("127.0.0.1:0".parse().unwrap(), transport::door_limits())
                .unwrap(),
        );
        let port = door.local_addr().unwrap().port();
        let token =
            crate::token::Token::new(&a.ca_fingerprint(), vec![format!("idn://127.0.0.1:{port}")])
                .unwrap();
        let ca_spki = idn_open_protocol::trust::pki::Anchor::new(ca.clone())
            .unwrap()
            .ca_der_spki()
            .unwrap();
        let server = transport::QuicServer::on_door(door, creds, ca, None);
        // The Site Manager: says it was asked, and admits the machine once the gate lets it.
        let (t, let_in) = (token.clone(), gate.clone());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Some(link) = server.accept().await {
                let Ok((mut s, mut r)) = link.accept().await else {
                    continue;
                };
                let Ok(it) = wire::read_item(&mut r).await else {
                    continue;
                };
                if it.op == wire::OP_JOIN {
                    let _ = asked_tx.send(()).await;
                    let_in.acquire().await.unwrap().forget();
                    let body: serde_json::Value = serde_json::from_slice(&it.payload).unwrap();
                    let spki = unb64(body["key"].as_str().unwrap()).unwrap();
                    let (cert, _) = a.enrol_approved(&spki, "PC", "app").unwrap();
                    let answer = serde_json::json!({
                        "cert": b64(&cert),
                        "mac": b64(t.mac("authority", &spki, &ca_spki)),
                    });
                    let _ = wire::write_answer(&mut s, wire::ST_OK, answer.to_string().as_bytes())
                        .await;
                }
                held.push((link, s, r));
            }
        });
        let waiting = |turn: u64| {
            me.0.waiting_join.store(turn, SeqCst);
            me.0.status.lock_ok().waiting = Some("Annex".into());
            let (me, token) = (me.clone(), token.clone());
            async move {
                me.ask_until_admitted(token, "Annex".into(), turn, Duration::from_millis(1))
                    .await
            }
        };
        // Cancelled while it asks, and admitted right after.
        let task = tokio::spawn(waiting(1));
        tokio::time::timeout(wait, asked.recv())
            .await
            .expect("asked")
            .unwrap();
        me.cancel_waiting();
        assert!(me.status().waiting.is_none());
        gate.add_permits(1);
        tokio::time::timeout(wait, task)
            .await
            .expect("it ends")
            .unwrap();
        assert!(!me.status().enrolled && me.site_slot().is_none());
        // Cancelled before it asks again: not asked.
        let next = waiting(2);
        me.cancel_waiting();
        tokio::time::timeout(wait, next).await.expect("it ends");
        assert!(asked.try_recv().is_err());
        // Left alone, and admitted while the site can't be kept here (a file where its folder
        // goes): it waits on, says why, and joins once it can.
        let sites = me.0.cfg.state_dir.join("sites");
        let _ = std::fs::remove_dir_all(&sites);
        std::fs::write(&sites, b"").unwrap();
        let task = tokio::spawn(waiting(10));
        gate.add_permits(1);
        let end = std::time::Instant::now() + wait;
        while me.status().waiting_error.is_none() {
            assert!(std::time::Instant::now() < end, "the failure is said");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(me.status().waiting.as_deref(), Some("Annex"));
        std::fs::remove_file(&sites).unwrap();
        gate.add_permits(1);
        tokio::time::timeout(wait, task)
            .await
            .expect("it ends")
            .unwrap();
        assert!(me.status().waiting_error.is_none());
        let st = me.status();
        assert!(st.enrolled && st.waiting.is_none(), "{st:?}");
    });
    c.stop();
}

/// A join that waits to be admitted is asked again after a restart, until it is given up;
/// its file, which holds the token, is for this account alone.
#[test]
fn a_waiting_join_outlives_a_restart() {
    let dir = idn_common::testing::TempDir::new("link-join-restart");
    let start = || {
        LinkClient::start(LinkConfig {
            state_dir: dir.to_path_buf(),
            name: "test machine".into(),
            version: "0".into(),
            sites: None,
            settings: None,
            carrier: None,
        })
        .unwrap()
    };
    let stop = |c: LinkClient| {
        c.stop();
        c.close_outbox();
    };
    let file = dir.join("waiting-join.json");
    let c = start();
    assert!(c.status().waiting.is_none());
    let token = crate::token::Token::new(&"ab".repeat(32), vec!["idn://127.0.0.1:1".into()]);
    let token = token.unwrap();
    c.0.waiting_join.store(1, Relaxed);
    c.keep_waiting(1, Some((&token, "Annex")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0);
    }
    stop(c);
    let c = start();
    assert_eq!(c.status().waiting.as_deref(), Some("Annex"));
    // (A turn that is over writes nothing.)
    c.cancel_waiting();
    c.keep_waiting(1, Some((&token, "Annex")));
    assert!(!file.exists() && c.status().waiting.is_none());
    stop(c);
    // Damaged: set aside, nothing waited for.
    std::fs::write(&file, b"{").unwrap();
    let c = start();
    assert!(!file.exists() && c.status().waiting.is_none());
    assert_eq!(idn_common::fsutil::set_aside_copies(&file).len(), 1);
    stop(c);
}

/// A `node.toml` that is there and can't be read: the outbox's limit then leaves what is
/// queued; none at all is the defaults.
#[test]
fn an_unreadable_settings_file_trims_nothing() {
    let dir = idn_common::testing::TempDir::new("link-settings-unread");
    assert!(own_settings(&dir).is_some());
    std::fs::create_dir(dir.join("node.toml")).unwrap();
    assert!(own_settings(&dir).is_none());
    let most = crate::store::OUTBOX_MAX_BYTES;
    assert_eq!(limit_unread(0), most);
    let queued = 3 * most;
    let limit = limit_unread(queued);
    assert!(limit - limit / 32 > queued, "a trim leaves it");
}
