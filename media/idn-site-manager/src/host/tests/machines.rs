//! Machines joining, renamed, leaving, revoked, and what is sent to them.

use super::*;

/// A machine enrolled on the LAN, renamed there before its join and linked before its
/// restart (N22, Beta37): its hello still has the old name; the record takes the join's.
#[test]
fn a_lan_joined_machine_links_under_the_name_it_joined_with() {
    let (_dir, site) = with_link("idn-sm-link-joined-name");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "node5", "app")
        .unwrap();
    let hello = serde_json::json!({ "name": "NODE5", "version": "test" });
    let m = link
        .record_at_link(&dev.fingerprint, &hello)
        .expect("its record");
    assert_eq!(m.name, "node5");
    site.stop();
}

/// A machine enrolled under a label (a token's name) and linked under its own name is
/// listed by its own name in the typed device list too, as in every other machine list.
#[test]
fn the_device_list_names_a_machine_as_its_link_record_does() {
    let (_dir, site) = with_link("idn-sm-link-health-name");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "LABEL", "app")
        .unwrap();
    let hello = serde_json::json!({ "name": "LABEL", "version": "test" });
    link.record_at_link(&dev.fingerprint, &hello)
        .expect("its record");
    let named = || {
        site.device_health()
            .into_iter()
            .find(|d| d.fingerprint == dev.fingerprint)
            .expect("listed")
            .name
    };
    // (Read once only: the link's side of the list is built at most once a second.)
    link.follow_name(&dev.fingerprint, "OWN-NAME");
    assert_eq!(named(), "OWN-NAME");
    site.stop();
}

/// A machine on the link alone renamed (on its panel, by its host, over the link): its
/// Node's `node/name` value renames its record, so the device list says the new name
/// before its next hello.
#[test]
fn a_link_only_machines_name_value_renames_it() {
    let (_dir, site) = with_link("idn-sm-link-name-value");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "OLD", "app")
        .unwrap();
    let hello = serde_json::json!({ "name": "OLD", "version": "test" });
    link.record_at_link(&dev.fingerprint, &hello)
        .expect("its record");
    let value = |name: &str, v: serde_json::Value| idn_link::Value {
        name: name.into(),
        value: v,
        time_ms: 1,
        quality: "good".into(),
    };
    link.note_name(
        &dev.fingerprint,
        &[
            value("node/services", serde_json::json!([])),
            value("node/name", "Vestry Desk".into()),
        ],
    );
    // (Read once only: the link's side of the list is built at most once a second.)
    let named = site
        .device_health()
        .into_iter()
        .find(|d| d.fingerprint == dev.fingerprint)
        .expect("listed")
        .name;
    assert_eq!(named, "Vestry Desk");
    site.stop();
}

/// A machine that left the site (its certificates withdrawn, no longer in the CA's list)
/// and is then revoked is denied at the site CA: it can't simply join again (§SM.4.5).
#[test]
fn a_machine_that_left_and_is_revoked_cant_join_again() {
    let (_dir, site) = with_link("idn-sm-link-left-revoked");
    let link = site.link().unwrap();
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "booth", "app")
        .unwrap();
    site.authority().leave(&dev.fingerprint).unwrap();
    assert!(
        site.authority()
            .devices()
            .iter()
            .all(|d| d.fingerprint != dev.fingerprint)
    );
    assert!(link.revoke_machine(&dev.fingerprint, "test").unwrap());
    assert!(site.authority().is_denied(&dev.fingerprint));
    assert!(
        site.authority()
            .enrol_approved(&key.spki(), "booth", "app")
            .is_err(),
        "joined again after a revoke"
    );
    site.stop();
}

/// One revoke whichever side: the link's API and the LAN's both list the fingerprint and
/// mark the record; the machine let in again comes off the list. A machine that leaves is
/// marked and taken back when it joins again. Joins at once never share a topic.
#[test]
fn revoking_leaving_and_joining_again() {
    let (_dir, site) = with_link("idn-sm-link-revoke");
    let link = site.link().unwrap();
    let fp = "ab".repeat(32);
    let record = |fp: &str| {
        link.machines()
            .unwrap()
            .into_iter()
            .find(|m| m.fingerprint == fp)
            .expect("its record")
    };
    let listed = |fp: &str| {
        link.revocations()
            .unwrap()
            .iter()
            .any(|r| r["fingerprint"] == fp)
    };
    // A join on the LAN makes no record (N14, Beta36): a machine only on the LAN has no
    // `link` in the list. Its first link makes one (here: as a machine the site CA here
    // doesn't list, recovered).
    link.machine_joined(&fp, "Booth", "approval");
    assert!(
        link.machines().unwrap().iter().all(|m| m.fingerprint != fp),
        "no record for a LAN join"
    );
    let hello = |name: &str| serde_json::json!({ "name": name, "version": "test" });
    assert!(link.record_at_link(&fp, &hello("Booth")).is_some());
    assert!(!record(&fp).revoked);
    // The link's API.
    assert!(link.revoke_machine(&fp, "test").unwrap());
    assert!(record(&fp).revoked && listed(&fp));
    // Denied at the site CA too, though it holds no certificate of it.
    assert!(site.authority().is_denied(&fp));
    // Let in again by the site CA: off the list, the record taken back.
    link.machine_joined(&fp, "Booth", "approval");
    assert!(!record(&fp).revoked && !listed(&fp));
    // The LAN's revoke (the site CA's `Revoked`): the same.
    link.machine_revoked(&fp);
    assert!(record(&fp).revoked && listed(&fp));
    link.machine_joined(&fp, "Booth", "code");
    assert!(!record(&fp).revoked && !listed(&fp));
    // Leaving, and back.
    link.machine_left(&fp);
    assert!(record(&fp).left);
    link.machine_joined(&fp, "Booth 2", "code");
    let m = record(&fp);
    assert!(!m.left && m.name == "Booth 2", "{m:?}");
    // Eight machines of one name linking for the first time at once: eight topics.
    let fps: Vec<String> = (0..8).map(|i| format!("{i:02x}").repeat(32)).collect();
    std::thread::scope(|s| {
        for f in &fps {
            let h = hello("Lobby");
            s.spawn(move || link.record_at_link(f, &h));
        }
    });
    let mut topics: Vec<String> = fps.iter().map(|f| record(f).topic).collect();
    topics.sort();
    topics.dedup();
    assert_eq!(topics.len(), fps.len(), "{topics:?}");
    site.stop();
}

/// A site whose keys a Node made first (a site made on a Node, §N.43) is still new to the
/// Site Manager: it takes machines by code or approval; a mode set since is kept at the
/// next start.
#[test]
fn a_site_a_node_made_takes_join_codes() {
    use idn_authority::AuthorityConfig;
    use idn_open_protocol::trust::JoinMode;
    let dir = idn_common::testing::TempDir::new("idn-sm-node-made");
    drop(
        Authority::open(AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap(),
    );
    assert!(dir.join("ca.key").exists());
    let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
    let settings = crate::site_settings::SiteSettings::open(&store).unwrap();
    let a = open_authority(&dir, None, false, None, &settings, &|_| {}, None).unwrap();
    assert_eq!(a.join_mode(), JoinMode::CodeOrApproval);
    a.set_join_mode(JoinMode::Approval).unwrap();
    drop(a);
    let a = open_authority(&dir, None, false, None, &settings, &|_| {}, None).unwrap();
    assert_eq!(a.join_mode(), JoinMode::Approval);
}

/// An item sent down that its machine refuses (or never takes) doesn't hold up the
/// machine's queue for ever: it leaves the queue as a dead letter
/// (`down`), the next goes on, and sent again from there it goes down again. One waiting
/// is listed and dropped through the API.
#[test]
fn a_refused_item_sent_down_leaves_its_queue() {
    use idn_link::wire::{Item, OP_MESSAGE};
    let (_dir, site) = with_link("idn-sm-link-down-dead");
    let link = site.link().unwrap();
    let at = site.link_http().expect("its HTTP port");
    let key = "test-key-0123456789abcdef0123456789";
    let mk = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&mk.spki(), "press", "app")
        .unwrap();
    let fp = dev.fingerprint.clone();
    link.record_at_link(
        &fp,
        &serde_json::json!({ "name": "press", "version": "test" }),
    )
    .expect("its record");
    let first = Item::new(OP_MESSAGE, "plant.recipe", b"one".to_vec());
    let second = Item::new(OP_MESSAGE, "plant.recipe", b"two".to_vec());
    link.send_down(&fp, &first).unwrap();
    link.send_down(&fp, &second).unwrap();
    // The machine refused the first: out of the queue, a dead letter; the second next.
    let (k, it) = link.next_down(&fp).unwrap().expect("waiting");
    assert_eq!(it.id, first.id);
    let n = link
        .down_to_dead(&fp, &k, &it, "error", "not taken: bad")
        .unwrap()
        .expect("a dead letter");
    assert_eq!(link.waiting_down(&fp), 1);
    assert_eq!(link.next_down(&fp).unwrap().unwrap().1.id, second.id);
    let d = link.dead_letter(n).unwrap().expect("kept");
    assert_eq!(d["down"], true, "{d}");
    assert_eq!(d["code"], "error", "{d}");
    // Gone from the queue already: no second dead letter.
    assert_eq!(
        link.down_to_dead(&fp, &k, &it, "error", "again").unwrap(),
        None
    );
    // Sent again: down to the machine again, behind the second.
    assert!(link.retry_dead(n, "test").unwrap());
    assert_eq!(link.waiting_down(&fp), 2);
    // Listed and dropped on the API.
    let (st, list) = link_http(at, "GET", &format!("/api/machines/{fp}/to"), Some(key), "");
    assert_eq!(st, 200, "{list}");
    assert_eq!(list.as_array().map(Vec::len), Some(2), "{list}");
    assert_eq!(list[0]["id"], second.id_hex(), "{list}");
    let drop = format!("/api/machines/{fp}/to/{}", second.id_hex());
    assert_eq!(link_http(at, "DELETE", &drop, Some(key), "").0, 204);
    assert_eq!(link_http(at, "DELETE", &drop, Some(key), "").0, 404);
    assert_eq!(link.waiting_down(&fp), 1);
    site.stop();
}

/// A command for a machine the site doesn't know is `not_found` (404) on both APIs; one for
/// a machine it knows that isn't connected `machine_offline`, one with a link record alone
/// too.
#[test]
fn a_command_tells_an_unknown_machine_from_one_offline() {
    let (_dir, site) = with_link("idn-sm-link-unknown-machine");
    let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
    let (_, dev) = site
        .authority()
        .enrol_approved(&key.spki(), "Booth", "app")
        .unwrap();
    let recovered = "cd".repeat(32);
    site.link()
        .unwrap()
        .record_at_link(
            &recovered,
            &serde_json::json!({"name": "Stage", "version": "test"}),
        )
        .expect("its record");
    let unknown = "ab".repeat(32);
    let state = &site.api.as_ref().unwrap().state;
    let lan = |cmd: &str, fp: &str| {
        // (`node` takes only its own fields.)
        let body = match cmd {
            "node" => serde_json::json!({"fingerprint": fp, "name": "X"}),
            _ => serde_json::json!({"fingerprint": fp, "service": "display", "on": true}),
        };
        let r = state.command(cmd, &body, "admin", Some(crate::users::Role::Admin));
        let said: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        (r.status, said["code"].as_str().unwrap_or("").to_owned())
    };
    for cmd in ["identify", "restart", "logs", "node"] {
        let missing = ("404 Not Found", "not_found".to_owned());
        assert_eq!(lan(cmd, &unknown), missing, "{cmd}");
        let off = ("400 Bad Request", "machine_offline".to_owned());
        assert_eq!(lan(cmd, &dev.fingerprint), off, "{cmd}");
        assert_eq!(lan(cmd, &recovered), off, "{cmd}");
    }
    assert_eq!(
        lan("relay", &unknown),
        ("404 Not Found", "not_found".to_owned())
    );
    assert_eq!(lan("relay", &dev.fingerprint).0, "200 OK");

    let at = site.link_http().expect("its HTTP port");
    let link = |what: &str, fp: &str, body: &str| {
        let path = format!("/api/machines/{fp}/{what}");
        let key = Some("test-key-0123456789abcdef0123456789");
        let (status, said) = link_http(at, "POST", &path, key, body);
        (status, said["code"].as_str().unwrap_or("").to_owned())
    };
    for (what, body) in [
        ("identify", "{}"),
        ("restart", r#"{"service": "display"}"#),
        ("logs", "{}"),
        ("command", r#"{"type": "probe.ask"}"#),
    ] {
        assert_eq!(
            link(what, &unknown, body),
            (404, "not_found".to_owned()),
            "{what}"
        );
        for fp in [dev.fingerprint.as_str(), recovered.as_str()] {
            assert_eq!(
                link(what, fp, body),
                (503, "machine_offline".to_owned()),
                "{what}"
            );
        }
    }
    site.stop();
}

/// A machine let in by the site's passphrase alone is told as such, not as approved by a
/// person; the start says that the passphrase does this; once such a machine is removed, the
/// passphrase lets nobody in, and the events and the status say so.
#[test]
fn a_join_by_passphrase_is_told_as_one_and_a_removal_ends_them() {
    use idn_open_protocol::trust::{DeviceRole, Enrollment, EnrollmentConfig};
    let dir = idn_common::testing::TempDir::new("idn-sm-host-passphrase");
    let port = idn_common::testing::test_port();
    let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = lines.clone();
    let config = Config {
        passphrase: Some("a hall passphrase".into()),
        discovery_port: port,
        ..Config::new(dir.path())
    };
    let site = start(config, move |l| seen.lock_ok().push(l)).expect("it starts");
    assert!(
        lines
            .lock_ok()
            .iter()
            .any(|l| l.contains("joins by itself") && !l.contains("a hall passphrase"))
    );
    let ddir = idn_common::testing::TempDir::new("idn-sm-host-passphrase-dev");
    let dev = Enrollment::start(EnrollmentConfig {
        discovery_server: format!("127.0.0.1:{port}"),
        state_dir: ddir.to_path_buf(),
        name: "Booth".into(),
        role: DeviceRole::App,
        passphrase: Some("a hall passphrase".into()),
    })
    .unwrap();
    let told = |pick: &dyn Fn(&SiteEvent) -> bool| {
        let end = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let all = site.events(0).events;
            if all.iter().any(|e| pick(&e.event)) {
                return;
            }
            assert!(std::time::Instant::now() < end, "{all:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let fp = dev.fingerprint();
    told(
        &|e| matches!(e, SiteEvent::DeviceJoined { fingerprint, method, .. } if *fingerprint == fp && method == "passphrase"),
    );
    site.authority().revoke(&fp).unwrap();
    told(
        &|e| matches!(e, SiteEvent::Other { name, fields } if name == "passphrase_join_off" && fields["fingerprint"] == fp.as_str()),
    );
    assert_eq!(site.authority().passphrase_joins().as_str(), "stopped");
    site.stop();
}
