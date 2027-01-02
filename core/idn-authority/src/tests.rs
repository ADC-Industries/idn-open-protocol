//! Tests of the site authority.

use super::*;
use idn_common::sync::RwLockOk as _;
use std::io::Write as _;

/// A machine's alert as its Node sends it: the event's name and fields apart from the
/// text, control characters gone, fields that are no JSON object left out.
#[test]
fn an_alert_is_read_with_its_event() {
    let m = Element::new("idn_node_alert")
        .with_attr("at", "3000")
        .with_attr("app", "idn-switcher")
        .with_attr("level", "warning")
        .with_attr("event", "lost")
        .with_attr("detail", r#"{"input":3}"#)
        .with_text("Cam 3\tlost\n");
    let a = MachineAlert::read("abc", &m);
    assert_eq!(
        (a.at, a.fingerprint.as_str(), a.app.as_str()),
        (3000, "abc", "idn-switcher")
    );
    assert_eq!(
        (a.level.as_str(), a.text.as_str(), a.event.as_str()),
        ("warning", "Cam 3 lost ", "lost")
    );
    assert_eq!(a.detail["input"], 3);
    // A plain one; fields that aren't an object.
    let plain = Element::new("idn_node_alert")
        .with_attr("detail", "[1]")
        .with_text("t");
    let a = MachineAlert::read("abc", &plain);
    assert_eq!((a.at, a.event.as_str()), (0, ""));
    assert_eq!(a.detail, serde_json::json!({}));
}

/// Alerts that come before anyone takes them are held (the newest 1000), given first and
/// in order; from then on each as it comes.
#[test]
fn alerts_wait_for_who_takes_them() {
    let alert = |k: u64| {
        let m = Element::new("idn_node_alert")
            .with_attr("at", &k.to_string())
            .with_text("t");
        MachineAlert::read("abc", &m)
    };
    let to = alerts::Alerts::default();
    for k in 0..1001 {
        to.tell(alert(k));
    }
    let got: Arc<Mutex<Vec<u64>>> = Arc::default();
    let g = got.clone();
    to.set(Arc::new(move |a: MachineAlert| g.lock_ok().push(a.at)));
    to.tell(alert(5000));
    let got = got.lock_ok();
    assert_eq!(got.len(), 1001);
    assert_eq!((got[0], got[999], got[1000]), (1, 1000, 5000));
}

/// An alert sent again (its Node lost the connection it went on) is told once; another
/// machine's of the same id, and those without one, are told each time.
#[test]
fn an_alert_sent_again_is_told_once() {
    let to = alerts::Alerts::default();
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let taken = got.clone();
    to.set(Arc::new(move |a: MachineAlert| {
        taken.lock_ok().push(a.fingerprint);
    }));
    let m = Element::new("idn_node_alert")
        .with_attr("id", "0a")
        .with_text("t");
    assert!(!to.known("abc", &m));
    to.take("abc", &m);
    assert!(to.known("abc", &m) && !to.known("def", &m));
    to.take("abc", &m);
    to.take("def", &m);
    let plain = Element::new("idn_node_alert").with_text("t");
    to.take("ghi", &plain);
    to.take("ghi", &plain);
    assert_eq!(*got.lock_ok(), ["abc", "def", "ghi", "ghi"]);
}

/// One sent again to a Site Manager that was restarted meanwhile is known too; a machine's
/// oldest ids are let go of, in the file as in memory.
#[test]
fn an_alert_sent_again_over_a_restart_is_told_once() {
    let dir = idn_common::testing::TempDir::new("auth-alert-ids");
    let alert = |id: &str| {
        Element::new("idn_node_alert")
            .with_attr("id", id)
            .with_text("t")
    };
    let count = |to: &alerts::Alerts| {
        let got: Arc<Mutex<Vec<String>>> = Arc::default();
        let taken = got.clone();
        to.set(Arc::new(move |a: MachineAlert| {
            taken.lock_ok().push(a.fingerprint);
        }));
        got
    };
    let to = alerts::Alerts::kept_in(&dir);
    let got = count(&to);
    for k in 0..450 {
        to.take("abc", &alert(&format!("{k:04x}")));
    }
    to.take("def", &alert("0001"));
    // (Held while this runs only: it can't be a line's word.)
    to.take("def", &alert("a b"));
    assert_eq!(got.lock_ok().len(), 452);
    drop(to);
    let to = alerts::Alerts::kept_in(&dir);
    let got = count(&to);
    assert!(to.known("abc", &alert("01c1")) && to.known("def", &alert("0001")));
    assert!(!to.known("abc", &alert("0001")) && !to.known("def", &alert("01c1")));
    assert!(!to.known("def", &alert("a b")));
    to.take("abc", &alert("01c1"));
    to.take("abc", &alert("new"));
    assert_eq!(*got.lock_ok(), ["abc"]);
    // Written whole at the start: the 400 newest of one, the one of the other.
    let kept = std::fs::read_to_string(dir.join("alert-ids")).unwrap();
    assert_eq!(kept.lines().count(), 402, "{kept}");
}

/// An alert that came over a machine's link is that machine's, whatever it says of itself,
/// and taken once; over the machine's notice rate it isn't taken, and is once there is room;
/// another machine has its own.
#[test]
fn an_alert_over_the_link_is_taken_once_at_the_machines_rate() {
    let dir = idn_common::testing::TempDir::new("auth-alert-link");
    let a = authority_on(&dir, Arc::default());
    let got: Arc<Mutex<Vec<MachineAlert>>> = Arc::default();
    let g = got.clone();
    a.set_alerts(move |m| g.lock_ok().push(m));
    let alert = |id: &str| {
        Element::new("idn_node_alert")
            .with_attr("id", id)
            .with_attr("fingerprint", "def")
            .with_text("t")
    };
    assert!(a.take_alert("abc", &alert("first")));
    let over = (0..1000)
        .map(|k| k.to_string())
        .find(|id| !a.take_alert("abc", &alert(id)))
        .expect("the rate reached");
    let taken = got.lock_ok().len();
    assert!(taken >= 20, "{taken}");
    assert!(got.lock_ok().iter().all(|m| m.fingerprint == "abc"));
    // Sent again: answered as taken, and not told again, over the rate too.
    assert!(a.take_alert("abc", &alert("first")));
    assert_eq!(got.lock_ok().len(), taken);
    assert!(a.take_alert("def", &alert("first")));
    idn_common::testing::wait_for("room again", Duration::from_secs(10), || {
        a.take_alert("abc", &alert(&over))
    });
    assert_eq!(got.lock_ok().len(), taken + 2);
}

/// A crash report that came over a machine's link is kept once, under that machine; over
/// the machine's notice rate it isn't taken, and one kept before is answered as kept all the
/// same; a name that is no report's is refused.
#[test]
fn a_crash_report_over_the_link_is_kept_once_at_the_machines_rate() {
    let dir = idn_common::testing::TempDir::new("auth-crash-link");
    let a = authority_on(&dir, Arc::default());
    let report = |name: &str, text: &str| {
        Element::new("idn_node_crash")
            .with_attr("name", name)
            .with_text(text)
    };
    assert!(
        a.take_crash_report("abc", &report("crash-x-1.txt", "first"))
            .unwrap()
    );
    assert!(
        a.take_crash_report("abc", &report("crash-x-1.txt", "again"))
            .unwrap()
    );
    assert_eq!(a.crash_report("abc", "crash-x-1.txt").unwrap(), "first");
    let e = a
        .take_crash_report("abc", &report("../x", "t"))
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    let over = (2..1000)
        .map(|k| format!("crash-x-{k}.txt"))
        .find(|n| !a.take_crash_report("abc", &report(n, "t")).unwrap())
        .expect("the rate reached");
    assert!(a.crash_report("abc", &over).is_err());
    assert!(
        a.take_crash_report("abc", &report("crash-x-1.txt", "t"))
            .unwrap()
    );
    assert!(a.take_crash_report("def", &report(&over, "t")).unwrap());
}

/// An application whose code panics over one alert gets the machine's next ones.
#[test]
fn an_alert_that_panics_is_lost_alone() {
    let to = alerts::Alerts::default();
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let taken = got.clone();
    to.set(Arc::new(move |a: MachineAlert| {
        assert!(a.text != "bad", "as asked");
        taken.lock_ok().push(a.text);
    }));
    for text in ["bad", "good"] {
        let m = Element::new("idn_node_alert").with_text(text);
        to.tell(MachineAlert::read("abc", &m));
    }
    assert_eq!(*got.lock_ok(), ["good"]);
}

/// One machine's alert that takes long to be taken holds up nobody else: another machine's is
/// taken meanwhile, and its own next ones wait without holding who brings them, in order.
#[test]
fn a_slow_alert_holds_up_its_own_machine_only() {
    use std::sync::mpsc::channel;
    let alert = |fingerprint: &str, k: u64| {
        let m = Element::new("idn_node_alert").with_attr("at", &k.to_string());
        MachineAlert::read(fingerprint, &m)
    };
    let to = Arc::new(alerts::Alerts::default());
    let (took, taken) = channel();
    let (go, wait) = channel::<()>();
    let wait = Mutex::new(wait);
    to.set(Arc::new(move |a: MachineAlert| {
        took.send((a.fingerprint, a.at)).unwrap();
        if a.at == 1 {
            let _ = wait.lock_ok().recv();
        }
    }));
    let next = || taken.recv_timeout(Duration::from_secs(10)).unwrap();
    let (slow, first) = (to.clone(), alert("slow", 1));
    let t = std::thread::spawn(move || slow.tell(first));
    assert_eq!(next(), ("slow".to_owned(), 1));
    to.tell(alert("slow", 2));
    to.tell(alert("slow", 3));
    to.tell(alert("other", 4));
    assert_eq!(next(), ("other".to_owned(), 4));
    go.send(()).unwrap();
    assert_eq!(next(), ("slow".to_owned(), 2));
    assert_eq!(next(), ("slow".to_owned(), 3));
    t.join().unwrap();
    to.tell(alert("slow", 5));
    assert_eq!(next(), ("slow".to_owned(), 5));
}

/// One join over a fresh connection to `a`: the status the authority answers.
fn join_state(a: &Authority, join: &Element) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve(s));
    let _ok = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN).unwrap();
    proto::send(&mut c, &join.to_xml()).unwrap();
    let st = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .and_then(|e| e.attr("state").map(str::to_owned))
        .unwrap_or_default();
    drop(c);
    let _ = t.join();
    st
}

#[test]
fn a_passphrase_proof_is_good_once_and_for_its_own_name() {
    let dir = idn_common::testing::TempDir::new("auth-proof");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: Some("St Mark's AV team".into()),
    })
    .unwrap();
    let site = idn_open_protocol::secure::SiteKey::from_passphrase("St Mark's AV team").unwrap();
    let ca = a.0.ca.key().spki();
    let dev = KeyFile::generate().unwrap();
    let spki = dev.spki();
    let now = idn_common::epoch::secs();
    let join = |name: &str, mac_name: &str, at: u64, second: bool| {
        let mut e = Element::new("idn_join")
            .with_attr("name", name)
            .with_attr("kind", "app")
            .with_attr("key", &b64(&spki));
        if second {
            e = e.with_attr("psk_at", &at.to_string()).with_attr(
                "psk_mac2",
                &b64(&site.join_mac2(&spki, &ca, mac_name, "app", at)),
            );
        }
        e
    };
    let good = join("Cam (App)", "Cam (App)", now, true);
    assert_eq!(join_state(&a, &good), "approved");
    // The same proof again (a replay), the proof under another name, a stale one, and
    // no proof: none is approved by itself (the pairing window is shut).
    assert_eq!(join_state(&a, &good), "closed", "replayed");
    assert_eq!(
        join_state(&a, &join("Evil (App)", "Cam (App)", now + 1, true)),
        "closed",
        "another name"
    );
    assert_eq!(
        join_state(&a, &join("Cam (App)", "Cam (App)", now - 3600, true)),
        "closed",
        "an hour old"
    );
    assert_eq!(
        join_state(&a, &join("Cam (App)", "Cam (App)", now, false)),
        "closed",
        "the first form alone"
    );
}

#[test]
fn revoke_covers_every_certificate_of_the_device() {
    let dir = idn_common::testing::TempDir::new("auth-revoke");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    // The same device key enrolled twice (it joined again after losing its first
    // certificate), plus another device.
    let dev = KeyFile::generate().unwrap();
    let other = KeyFile::generate().unwrap();
    let (_, first) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let (_, second) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    a.enrol(&other.spki(), "Other", "camera").unwrap();
    assert_ne!(first.info.serial, second.info.serial);
    a.revoke(&first.info.fingerprint).unwrap();
    {
        let st = a.0.lists.lock_ok();
        let fp = &first.info.fingerprint;
        assert!(
            st.devices
                .iter()
                .filter(|r| &r.info.fingerprint == fp)
                .all(|r| r.revoked)
        );
        assert!(
            st.devices
                .iter()
                .any(|r| r.info.name == "Other" && !r.revoked)
        );
        let (_, crl) = x509_parser::parse_x509_crl(&st.crl_der).unwrap();
        assert_eq!(
            crl.iter_revoked_certificates().count(),
            3,
            "both serials and the machine itself listed"
        );
    }
    // Revoking again finds nothing active.
    assert!(a.revoke(&first.info.fingerprint).is_err());
}

/// A machine denied by its fingerprint whose certificate the site doesn't know (enrolled
/// after the backup it was restored from): the site's machines refuse it by the list they
/// are sent, over a restart too; let in again, its new certificate is good and the old one
/// stays refused.
#[test]
fn a_denied_machine_is_refused_by_the_sites_machines() {
    let dir = idn_common::testing::TempDir::new("auth-deny-listed");
    let lists = Arc::new(FailingLists::default());
    let a = authority_on(&dir, lists.clone());
    let dev = KeyFile::generate().unwrap();
    let fp = dev.fingerprint();
    // (Issued by the site's CA, in no list of the site.)
    let (old, _) = a.0.ca.issue(&dev.spki(), "Booth", "app").unwrap();
    let machine = Anchor::new(a.ca_der()).unwrap();
    assert!(machine.verify(&old).is_ok());
    let mut other = online_peer(&a, "someone-else", 7);
    assert_eq!(a.deny_fingerprints(&[fp.as_str()]).unwrap(), 1);
    assert!(a.unlisted(std::slice::from_ref(&fp)).is_empty());
    let m = proto::recv(&mut other).unwrap().expect("a message");
    assert_eq!(m.name, "idn_crl", "sent to the machines at once");
    machine
        .accept_crl(&unb64(m.attr("crl").unwrap()).unwrap())
        .unwrap();
    assert!(machine.verify(&old).is_err());
    a.close();
    drop(a);
    let a = authority_on(&dir, lists.clone());
    let fresh = Anchor::new(a.ca_der()).unwrap();
    fresh.accept_crl(&a.crl_der()).unwrap();
    assert!(fresh.verify(&old).is_err(), "listed after a restart");
    a.clear_denied(&fp).unwrap();
    let (new, _) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    machine.accept_crl(&a.crl_der()).unwrap();
    for anchor in [&fresh, &machine] {
        assert!(anchor.verify(&new).is_ok(), "let in again");
        assert!(anchor.verify(&old).is_err());
    }
    // Revoked once more: the new one too.
    a.revoke(&fp).unwrap();
    machine.accept_crl(&a.crl_der()).unwrap();
    assert!(machine.verify(&new).is_err());
    // The authority's own key is never named, nor what is no fingerprint.
    let own = a.0.server.key.fingerprint();
    a.deny_fingerprints(&[own.as_str(), "someone"]).unwrap();
    assert_eq!(a.0.lists.lock_ok().machines.len(), 1);
}

/// A site restored from a backup takes back what was revoked since from the list one of its
/// machines holds: a machine it still had as active, one it never knew, and the certificate of
/// one that left; a list another CA signed, one it has already and the machines let in again
/// since change nothing.
#[test]
fn a_restored_site_takes_its_revocations_back() {
    let dir = idn_common::testing::TempDir::new("auth-take-back");
    let lists = Arc::new(FailingLists::default());
    let a = authority_on(&dir, lists.clone());
    let devs: Vec<KeyFile> = (0..4).map(|_| KeyFile::generate().unwrap()).collect();
    let [revoked, left, good, later] = &devs[..] else {
        unreachable!()
    };
    let enrol = |a: &Authority, d: &KeyFile| a.enrol_approved(&d.spki(), "Cam", "app").unwrap().0;
    let certs = [revoked, left, good].map(|d| enrol(&a, d));
    // (Revoked and let in again before the backup: named in the list, and good.)
    a.revoke(&good.fingerprint()).unwrap();
    a.clear_denied(&good.fingerprint()).unwrap();
    let good_cert = enrol(&a, good);
    let backup = lists.parts.lock_ok().clone();
    let later_cert = enrol(&a, later);
    a.revoke(&revoked.fingerprint()).unwrap();
    a.revoke(&later.fingerprint()).unwrap();
    a.leave(&left.fingerprint()).unwrap();
    let machine = Anchor::new(a.ca_der()).unwrap();
    machine.accept_crl(&a.crl_der()).unwrap();
    a.close();
    drop(a);

    *lists.parts.lock_ok() = backup;
    let a = authority_on(&dir, lists.clone());
    assert!(a.has_active_certificate(&revoked.fingerprint()));
    assert!(a.take_back(&a.crl_der()).unwrap().is_empty());
    let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let named = BTreeMap::from([(good.fingerprint(), i64::from(u32::MAX))]);
    assert!(
        a.take_back(&other.crl_with(99, &[], &named).unwrap())
            .is_err()
    );
    let held = machine.crl.read_ok().der.clone();
    let got = a.take_back(&held).unwrap();
    assert_eq!(
        got.machines.iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([&revoked.fingerprint(), &later.fingerprint()])
    );
    // (Left; and the serial of the one it never knew.)
    assert_eq!(got.certificates, 2);
    assert!(a.take_back(&held).unwrap().is_empty(), "once");
    a.revoke(&revoked.fingerprint()).unwrap();
    for d in [revoked, later] {
        assert!(a.is_denied(&d.fingerprint()));
    }
    assert!(!a.is_denied(&good.fingerprint()) && !a.is_denied(&left.fingerprint()));
    a.close();
    drop(a);
    // Kept over a restart, and in the list a machine that never had the older one gets.
    let a = authority_on(&dir, lists);
    let fresh = Anchor::new(a.ca_der()).unwrap();
    fresh.accept_crl(&a.crl_der()).unwrap();
    for cert in certs.iter().chain([&later_cert]) {
        assert!(fresh.verify(cert).is_err());
    }
    assert!(fresh.verify(&good_cert).is_ok());
}

/// The list names so many machines and no more: the first ones stay, and the rest are said.
#[test]
fn the_revocation_list_has_an_end() {
    let dir = idn_common::testing::TempDir::new("auth-deny-most");
    let a = authority_on(&dir, Arc::default());
    let fps: Vec<String> = (0..devices::MACHINES_MOST + 2)
        .map(|i| format!("{i:064x}"))
        .collect();
    assert_eq!(a.deny_fingerprints(&fps).unwrap(), fps.len());
    assert_eq!(a.unlisted(&fps), fps[devices::MACHINES_MOST..]);
    assert!(fps.iter().all(|f| a.is_denied(f)));
    // Twice over (an older list beside it), as the message carries it: within its room.
    assert!(b64(&a.crl_der()).len() * 2 < proto::MAX_MESSAGE);
}

/// The part that can't be read stops the authority, its place and line said.
#[test]
fn a_damaged_revoked_list_is_reported_not_dropped() {
    let dir = idn_common::testing::TempDir::new("auth-revoked-damaged");
    let lists = Arc::new(FailingLists::default());
    drop(authority_on(&dir, lists.clone()));
    let put = |t: &str| {
        lists
            .parts
            .lock_ok()
            .insert(REVOKED_PART.to_owned(), t.as_bytes().to_vec())
    };
    let open = || {
        Authority::open_with_stores(
            AuthorityConfig {
                state_dir: dir.to_path_buf(),
                passphrase: None,
            },
            Arc::new(idn_open_protocol::trust::options::OptionsFile(
                dir.join("options.xml"),
            )),
            lists.clone(),
        )
    };
    let fp = "ab".repeat(32);
    put(&format!("machine\t{fp}\t17\n\ncertificate\t0a0b\n"));
    {
        let a = open().unwrap();
        let st = a.0.lists.lock_ok();
        assert_eq!(st.machines, BTreeMap::from([(fp.clone(), 17)]));
        assert_eq!(st.serials, BTreeSet::from([vec![10, 11]]));
    }
    for bad in [
        format!("machine\t{fp}"),
        format!("machine\t{fp}\t-1"),
        "machine\tab\t17".to_owned(),
        "certificate\t".to_owned(),
        "certificate\tzz".to_owned(),
    ] {
        put(&format!("certificate\t0a\n{bad}\n"));
        let e = open().expect_err("refused").to_string();
        assert!(e.contains(REVOKED_PART) && e.contains("line 2"), "{e}");
    }
}

#[test]
fn a_device_that_left_can_still_be_denied() {
    let dir = idn_common::testing::TempDir::new("auth-deny-left");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let fp = rec.info.fingerprint.clone();
    a.leave(&fp).unwrap();
    // Withdrawn: not listed, nothing active to revoke, but the site knows it.
    assert!(a.devices().iter().all(|d| d.fingerprint != fp));
    assert!(!a.has_active_certificate(&fp));
    assert!(a.ever_enrolled(&fp));
    assert!(a.revoke(&fp).is_err());
    assert!(!a.is_denied(&fp), "leaving alone doesn't deny");
    assert_eq!(a.deny_fingerprints(&[fp.as_str()]).unwrap(), 1);
    assert_eq!(a.deny_fingerprints(&[fp.as_str()]).unwrap(), 0, "once");
    assert!(a.is_denied(&fp));
    assert!(a.enrol_approved(&dev.spki(), "Cam", "app").is_err());
    // Kept across a restart.
    drop(a);
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    assert!(a.is_denied(&fp));
}

#[test]
fn huge_pairing_windows_and_unread_events_are_bounded() {
    let dir = idn_common::testing::TempDir::new("auth-bounds");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.open_pairing(Duration::MAX); // used to overflow the clock and poison the lock
    assert!(a.pairing_open());
    a.close_pairing();
    for _ in 0..1000 {
        a.event(AuthorityEvent::JoinCancelled(1));
    }
    assert_eq!(a.0.events.0.lock_ok().len(), MAX_EVENTS);
}

/// A window a caller opened for itself is closed again only while it is still that one: an
/// administrator's opened meanwhile stays open.
#[test]
fn closing_ones_own_pairing_window_leaves_a_newer_one_open() {
    let dir = idn_common::testing::TempDir::new("auth-own-window");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let mine = a.open_pairing_until(Duration::from_secs(30));
    a.close_pairing_opened(mine);
    assert!(!a.pairing_open(), "its own closed");
    let mine = a.open_pairing_until(Duration::from_secs(30));
    std::thread::sleep(Duration::from_millis(5));
    a.open_pairing(Duration::from_secs(600));
    a.close_pairing_opened(mine);
    assert!(a.pairing_open(), "the administrator's stays");
}

#[test]
fn a_stalled_device_does_not_hold_up_the_authority() {
    use std::time::Instant;
    let dir = idn_common::testing::TempDir::new("auth-stall");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    // An "online device" that never reads: fill its socket buffers, so that the next
    // CRL push blocks until the write timeout.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let _peer = l.accept().unwrap();
    w.set_nonblocking(true).unwrap();
    let junk = vec![0u8; 1 << 16];
    while std::io::Write::write(&mut &w, &junk).is_ok() {}
    w.set_nonblocking(false).unwrap();
    w.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
    a.0.sessions
        .lock_ok()
        .online
        .push(("stalled".into(), 99, Arc::new(Mutex::new(w))));
    let pusher = {
        let a = a.clone();
        std::thread::spawn(move || a.reissue_crl())
    };
    std::thread::sleep(Duration::from_millis(300)); // the push is blocked by now
    let t = Instant::now();
    let _ = a.devices();
    a.open_pairing(Duration::from_secs(1));
    assert!(
        t.elapsed() < Duration::from_millis(200),
        "{:?}",
        t.elapsed()
    );
    pusher.join().unwrap().unwrap();
    assert!(
        a.0.sessions.lock_ok().online.is_empty(),
        "the stalled device was dropped"
    );
}

/// The authority's hello answer and its first answer to `join`, for a device saying
/// `hello` (§E.10.2, §E.10.10).
fn answers(a: &Authority, hello: &str, join: &Element) -> (Element, Element) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let (a2, h) = (a.clone(), hello.to_owned());
    let t = std::thread::spawn(move || a2.serve_hello(s, &h));
    let ok = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .unwrap();
    proto::send(&mut c, &join.to_xml()).unwrap();
    let first = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .unwrap();
    drop(c);
    let _ = t.join();
    (ok, first)
}

#[test]
fn devices_are_told_the_join_mode_and_version_1_is_not_served() {
    let dir = idn_common::testing::TempDir::new("auth-hello");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let join = Element::new("idn_join")
        .with_attr("name", "Lobby (App)")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()));
    const V2: &str = r#"<idn_trust version="2"/>"#;
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let (ok, first) = answers(&a, V2, &join);
    assert_eq!(ok.attr("version"), Some("2"));
    assert_eq!(ok.attr("join"), Some("code_or_approval"));
    assert_eq!(first.name, "idn_commit");
    // Code and approval: a join without a code is told it needs one.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeAndApproval)
        .unwrap();
    let (_, first) = answers(&a, V2, &join);
    assert_eq!(first.attr("state"), Some("code_needed"));
    // A version 1 hello, or one without a version, gets no answer: the connection is
    // closed.
    for hello in [r#"<idn_trust version="1"/>"#, "<idn_trust/>"] {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let (a2, h) = (a.clone(), hello.to_owned());
        std::thread::spawn(move || a2.serve_hello(s, &h))
            .join()
            .unwrap();
        assert!(
            matches!(
                proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN),
                Ok(None) | Err(_)
            ),
            "{hello}"
        );
    }
}

#[test]
fn join_names_cannot_carry_terminal_controls() {
    assert_eq!(
        display_name("Stage \x1b[2J\x1b]0;x\x07left"),
        "Stage  [2J ]0;x left"
    );
    assert_eq!(
        display_name("a\u{202e}gnp.exe\r\napproved"),
        "a gnp.exe  approved"
    );
    assert_eq!(display_name(&"é".repeat(500)).chars().count(), MAX_NAME);
    assert_eq!(display_name("  Lobby TV  "), "Lobby TV");
}

/// The gateway's own address a relayed connection was made to, in these tests.
const REACHED: std::net::SocketAddr =
    std::net::SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(192, 0, 2, 1)), 5959);

/// A join relayed by the site gateway is limited and listed under the address the gateway
/// vouches for, never under one an ordinary client claims, one signed by a machine that
/// isn't the site's (or no longer is), or one vouched for before (§E.10.10).
#[test]
fn a_gateways_relayed_address_is_believed_and_no_one_elses() {
    let dir = idn_common::testing::TempDir::new("auth-relayed");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let gw = KeyFile::generate().unwrap();
    let (gw_cert, _) = a.enrol_approved(&gw.spki(), "Gateway", "app").unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    a.issue_join_code("test").unwrap();
    // Address A has used up its wrong codes; this machine's own (127.0.0.1) hasn't.
    let far: IpAddr = "203.0.113.7".parse().unwrap();
    {
        let now = idn_common::epoch::secs();
        let mut st = a.0.joins.lock_ok();
        for _ in 0..idn_open_protocol::trust::codes::ADDRESS_FAILS {
            st.codes.note_fail(Some(far), now);
        }
    }
    let dev = KeyFile::generate().unwrap();
    let join = Element::new("idn_join")
        .with_attr("name", "Remote booth")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()))
        .with_attr("nd", &b64(&[7u8; 32]))
        .with_attr("pake", &b64(&[0x41u8; 33]));
    let state = |hello: &str| {
        let (_, first) = answers(&a, hello, &join);
        first.attr("state").unwrap_or_default().to_owned()
    };
    let plain = Element::new("idn_trust").with_attr("version", "2");
    // A member neither named a gateway nor marked a pairing relay: its word isn't taken.
    let unmarked = proto::vouched(&plain, &gw, &gw_cert, far, REACHED)
        .unwrap()
        .to_xml();
    assert_ne!(state(&unmarked), "code_limited");
    a.set_relay(&gw.fingerprint(), true).unwrap();
    // Vouched for by the gateway: the far address's limit applies.
    let good = proto::vouched(&plain, &gw, &gw_cert, far, REACHED)
        .unwrap()
        .to_xml();
    assert_eq!(state(&good), "code_limited");
    // The same vouching again (a replay) is ignored: the connection's own address.
    assert_ne!(state(&good), "code_limited");
    // An ordinary client saying it is from there, unsigned.
    let claimed = plain
        .clone()
        .with_attr("relayed_from", "203.0.113.7")
        .to_xml();
    assert_ne!(state(&claimed), "code_limited");
    // Signed by a machine of another site.
    let other_dir = idn_common::testing::TempDir::new("auth-relayed-other");
    let other = Authority::open(AuthorityConfig {
        state_dir: other_dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let stranger = KeyFile::generate().unwrap();
    let (stranger_cert, _) = other
        .enrol_approved(&stranger.spki(), "Stranger", "app")
        .unwrap();
    let foreign = proto::vouched(&plain, &stranger, &stranger_cert, far, REACHED)
        .unwrap()
        .to_xml();
    assert_ne!(state(&foreign), "code_limited");
    // The gateway's certificate with another machine's key signing.
    let forged = proto::vouched(&plain, &stranger, &gw_cert, far, REACHED)
        .unwrap()
        .to_xml();
    assert_ne!(state(&forged), "code_limited");
    // A pending join is listed under the vouched-for address.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let near: IpAddr = "198.51.100.20".parse().unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    let hello = proto::vouched(&plain, &gw, &gw_cert, near, REACHED)
        .unwrap()
        .to_xml();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve_hello(s, &hello));
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_trust_ok");
    let ask = Element::new("idn_join")
        .with_attr("name", "Remote booth")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()));
    proto::send(&mut c, &ask.to_xml()).unwrap();
    let commit = next(&mut c);
    assert_eq!(commit.name, "idn_commit");
    let proof = proto::join_proof(
        &dev.spki(),
        &a.0.ca.key().spki(),
        &commit.attr("c").and_then(unb64).unwrap(),
        &[9u8; 32],
    );
    proto::send(
        &mut c,
        &Element::new("idn_nonce")
            .with_attr("n", &b64(&[9u8; 32]))
            .with_attr("sig", &b64(&dev.sign(&proof).unwrap()))
            .to_xml(),
    )
    .unwrap();
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    let pending = a.pending();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].address, Some(near));
    a.close_pairing();
    drop(c);
    let _ = t.join();
    // A revoked gateway vouches for no one.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    a.issue_join_code("test").unwrap();
    a.revoke(&gw.fingerprint()).unwrap();
    let late = proto::vouched(&plain, &gw, &gw_cert, far, REACHED)
        .unwrap()
        .to_xml();
    assert_ne!(state(&late), "code_limited");
}

/// A join by approval with `dev`'s public key, up to the nonce; signed with `signer`'s
/// key. Gives the device's end and the authority's thread once the nonce is sent.
fn join_to_nonce(
    a: &Authority,
    dev: &KeyFile,
    signer: &KeyFile,
) -> (TcpStream, std::thread::JoinHandle<()>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve_hello(s, r#"<idn_trust version="2"/>"#));
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_trust_ok");
    let ask = Element::new("idn_join")
        .with_attr("name", "Cam")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()));
    proto::send(&mut c, &ask.to_xml()).unwrap();
    let commit = next(&mut c);
    assert_eq!(commit.name, "idn_commit");
    let proof = proto::join_proof(
        &dev.spki(),
        &a.0.ca.key().spki(),
        &commit.attr("c").and_then(unb64).unwrap(),
        &[9u8; 32],
    );
    proto::send(
        &mut c,
        &Element::new("idn_nonce")
            .with_attr("n", &b64(&[9u8; 32]))
            .with_attr("sig", &b64(&signer.sign(&proof).unwrap()))
            .to_xml(),
    )
    .unwrap();
    (c, t)
}

#[test]
fn a_join_with_another_machines_key_asks_no_one_and_a_deny_spares_a_member() {
    let dir = idn_common::testing::TempDir::new("auth-key-proof");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let member = KeyFile::generate().unwrap();
    a.enrol_approved(&member.spki(), "Cam", "app").unwrap();
    let fp = member.fingerprint();
    // Someone who only knows the member's public key: its own key signs, so the join
    // ends before the reveal, and no operator is asked about it.
    let stranger = KeyFile::generate().unwrap();
    let (mut c, t) = join_to_nonce(&a, &member, &stranger);
    let got = proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN);
    assert!(!matches!(got, Ok(Some(_))), "nothing more is sent: {got:?}");
    let _ = t.join();
    assert!(a.pending().is_empty());
    // The member itself asks again and is denied: this request is refused, but it is
    // not put on the deny list, which would end its membership.
    let (mut c, t) = join_to_nonce(&a, &member, &member);
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    let pending = a.pending();
    assert_eq!(pending.len(), 1);
    a.deny(pending[0].id).unwrap();
    assert_eq!(next(&mut c).attr("state"), Some("denied"));
    let _ = t.join();
    assert!(
        !a.is_denied(&fp),
        "an enrolled machine is not denied by a join"
    );
    assert!(a.has_active_certificate(&fp));
    // A machine the site doesn't hold is denied as before.
    let new = KeyFile::generate().unwrap();
    let (mut c, t) = join_to_nonce(&a, &new, &new);
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    a.deny(a.pending()[0].id).unwrap();
    assert_eq!(next(&mut c).attr("state"), Some("denied"));
    let _ = t.join();
    assert!(a.is_denied(&new.fingerprint()));
}

/// An "online device" of `fp` on a local socket: the authority's end is put on its online
/// list; the device's end is returned.
fn online_peer(a: &Authority, fp: &str, id: u64) -> TcpStream {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let w = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (peer, _) = l.accept().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    a.0.sessions
        .lock_ok()
        .online
        .push((fp.into(), id, Arc::new(Mutex::new(w))));
    peer
}

/// A device whose connection takes nothing for now doesn't hold a message back from the
/// others, and one whose connection is gone is named.
#[test]
fn a_message_to_all_is_not_held_up_by_one_device() {
    let dir = idn_common::testing::TempDir::new("auth-send-all");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let _stuck = online_peer(&a, "stuck", 1);
    let _gone = online_peer(&a, "gone", 2);
    let mut last = online_peer(&a, "last", 3);
    let to = a.0.sessions.lock_ok().online.clone();
    to[1]
        .2
        .lock_ok()
        .shutdown(std::net::Shutdown::Write)
        .unwrap();
    // Its writer is held, as by a write that waits.
    let held = to[0].2.lock_ok();
    std::thread::scope(|s| {
        let sent = s.spawn(|| send_to_all(&to, "<idn_test/>"));
        let m = proto::recv(&mut last).unwrap().expect("a message");
        assert_eq!(m.name, "idn_test");
        assert!(!sent.is_finished());
        drop(held);
        assert_eq!(sent.join().unwrap(), [2]);
    });
    assert!(send_to_all(&[], "<idn_test/>").is_empty());
}

/// The options of a store opened later reach every device, whichever one takes nothing for
/// now.
#[test]
fn options_kept_elsewhere_are_not_held_up_by_one_device() {
    use idn_open_protocol::trust::options::{OptionScope, OptionsStore, SiteOptions};
    struct Kept(SiteOptions);
    impl OptionsStore for Kept {
        fn load(&self) -> io::Result<Option<SiteOptions>> {
            Ok(Some(self.0.clone()))
        }
        fn save(&self, _: &SiteOptions) -> io::Result<()> {
            Ok(())
        }
    }
    let dir = idn_common::testing::TempDir::new("auth-options-all");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let mut doc = a.options();
    doc.set(&OptionScope::Site, "quality", "80", "").unwrap();
    let _stuck = online_peer(&a, "stuck", 1);
    let mut last = online_peer(&a, "last", 2);
    let stuck = a.0.sessions.lock_ok().online[0].2.clone();
    let held = stuck.lock_ok();
    std::thread::scope(|s| {
        let kept = s.spawn(|| a.keep_options_in(Arc::new(Kept(doc))));
        let m = proto::recv(&mut last).unwrap().expect("a message");
        assert_eq!(m.name, "idn_options");
        assert!(!kept.is_finished());
        drop(held);
        kept.join().unwrap().unwrap();
    });
}

/// A store that is slow to read holds nobody up: the options are read meanwhile, and one
/// changed meanwhile is not lost to an older document there. The devices' names are looked
/// up with the options' lock free.
#[test]
fn a_store_being_read_doesnt_hold_the_options() {
    use idn_open_protocol::trust::options::{OptionScope, OptionsStore, SiteOptions};
    struct Slow {
        authority: Authority,
        doc: SiteOptions,
        saved: Mutex<Option<SiteOptions>>,
    }
    impl OptionsStore for Slow {
        fn load(&self) -> io::Result<Option<SiteOptions>> {
            assert!(self.authority.0.options.try_lock().is_ok(), "held up");
            assert!(self.authority.0.lists.try_lock().is_ok(), "held up");
            // (Two changes: newer than the one kept here.)
            for v in ["70", "75"] {
                self.authority
                    .set_option(&OptionScope::Site, "quality", v)?;
            }
            Ok(Some(self.doc.clone()))
        }
        fn save(&self, doc: &SiteOptions) -> io::Result<()> {
            // (Another thread may be reading them just now.)
            let free = || {
                let a = &self.authority.0;
                a.options.try_lock().is_ok() && a.lists.try_lock().is_ok()
            };
            let within = std::time::Duration::from_secs(5);
            assert!(idn_common::testing::wait_until(within, free), "held up");
            *self.saved.lock_ok() = Some(doc.clone());
            Ok(())
        }
    }
    let dir = idn_common::testing::TempDir::new("auth-options-slow");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let mut doc = a.options();
    doc.set(&OptionScope::Site, "quality", "80", "").unwrap();
    let store = Arc::new(Slow {
        authority: a.clone(),
        doc,
        saved: Mutex::default(),
    });
    a.keep_options_in(store.clone()).unwrap();
    let kept = a.options();
    assert!(kept.to_xml().contains("75"), "{}", kept.to_xml());
    assert_eq!(store.saved.lock_ok().as_ref(), Some(&kept));
    // A change is saved with the options free too, and several at once are all kept.
    let ids = ["a", "b", "c", "d"];
    std::thread::scope(|s| {
        for id in ids {
            let a = &a;
            s.spawn(move || {
                let scope = OptionScope::Device(id.to_owned());
                a.set_option(&scope, "quality", "60").unwrap();
            });
        }
    });
    let now = a.options();
    assert_eq!(now.version, kept.version + ids.len() as u64);
    assert_eq!(now.entries().len(), kept.entries().len() + ids.len());
    assert_eq!(store.saved.lock_ok().as_ref(), Some(&now));
}

#[test]
fn a_crl_is_pushed_even_when_its_number_cannot_be_written() {
    let dir = idn_common::testing::TempDir::new("auth-crl-unwritable");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let mut other = online_peer(&a, "someone-else", 7);
    // crl.number can't be written: a folder is in its place (as a full disk would fail).
    let number = dir.join("crl.number");
    let _ = std::fs::remove_file(&number);
    std::fs::create_dir_all(number.join("in-the-way")).unwrap();
    assert!(
        a.revoke(&rec.info.fingerprint).is_err(),
        "the failed write is reported"
    );
    // The other devices got the new CRL all the same.
    let m = proto::recv(&mut other).unwrap().expect("a message");
    assert_eq!(m.name, "idn_crl");
    let st = a.0.lists.lock_ok();
    let (_, crl) = x509_parser::parse_x509_crl(&st.crl_der).unwrap();
    assert_eq!(crl.iter_revoked_certificates().count(), 2);
}

#[test]
fn a_machine_that_leaves_over_its_link_is_not_left_online() {
    let dir = idn_common::testing::TempDir::new("auth-leave-online");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    let fp = rec.info.fingerprint.clone();
    let mut session = online_peer(&a, &fp, 7);
    let _other = online_peer(&a, "someone-else", 8);
    // Held here too, as a session's pump holds it: taking it off the list alone doesn't
    // close it, only the authority's shutdown does.
    let _pump = a.0.sessions.lock_ok().online[0].2.clone();
    a.leave(&fp).unwrap();
    {
        let st = a.0.sessions.lock_ok();
        assert!(st.online.iter().all(|(f, _, _)| f != &fp), "off the list");
        assert_eq!(st.online.len(), 1, "the others stay");
    }
    // Its session is closed from the authority's side, with no "revoked" notice: the
    // new CRL (sent to all before), then the end (not the read timeout).
    let mut names = Vec::new();
    let end = loop {
        match proto::recv(&mut session) {
            Ok(Some(m)) => names.push(m.name.clone()),
            other => break other,
        }
    };
    assert!(matches!(end, Ok(None)), "closed, not timed out: {end:?}");
    assert!(names.iter().any(|n| n == "idn_crl"), "{names:?}");
    assert!(!names.iter().any(|n| n == "idn_revoked"), "{names:?}");
}

/// A command to a Node goes on its newest session: after a reconnect its old one may stay
/// listed, half open, for a while.
#[test]
fn a_command_goes_to_a_nodes_newest_session() {
    let dir = idn_common::testing::TempDir::new("auth-newest-session");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let fp = "node-fp";
    let mut old = online_peer(&a, fp, 7);
    let mut new = online_peer(&a, fp, 8);
    {
        let mut st = a.0.sessions.lock_ok();
        for c in [7, 8] {
            let report = Arc::new(Element::new(idn_open_protocol::node::report::ELEMENT));
            st.node_reports
                .insert(c, (fp.into(), report, Instant::now(), None));
        }
    }
    // No answer comes; what matters is where it went.
    let _ = a.node_set(fp, Element::new("idn_node_set"), Duration::from_millis(200));
    let m = proto::recv(&mut new).unwrap().expect("sent on the newest");
    assert_eq!(m.name, "idn_node_set");
    old.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let got = proto::recv(&mut old);
    assert!(
        !matches!(got, Ok(Some(_))),
        "nothing on the old one: {got:?}"
    );
}

/// A session relayed through a site gateway (a loopback socket here, as the link's relay
/// hands it on) is listed under the address the gateway vouches for (the
/// relay's loopback address went to the directory and the Node reports).
#[test]
fn a_relayed_session_is_listed_under_its_vouched_address() {
    use idn_open_protocol::trust::pki::{Anchor, DeviceCreds};
    let dir = idn_common::testing::TempDir::new("auth-relayed-session");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let gw = KeyFile::generate().unwrap();
    let (gw_cert, _) = a.enrol_approved(&gw.spki(), "Gateway", "app").unwrap();
    a.set_relay(&gw.fingerprint(), true).unwrap();
    let dev = KeyFile::generate().unwrap();
    let (dev_cert, booth) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let far: IpAddr = "203.0.113.7".parse().unwrap();
    let plain = Element::new("idn_trust").with_attr("version", "2");
    let hello = proto::vouched(&plain, &gw, &gw_cert, far, REACHED)
        .unwrap()
        .to_xml();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    std::thread::spawn(move || a2.serve_relayed(s, &hello));
    let ok = proto::recv(&mut c).unwrap().unwrap();
    assert_eq!(ok.name, "idn_trust_ok");
    proto::send(&mut c, "<idn_starttls/>").unwrap();
    assert_eq!(
        proto::recv(&mut c).unwrap().unwrap().name,
        "idn_starttls_ok"
    );
    let creds = Arc::new(DeviceCreds {
        key: dev,
        cert_der: dev_cert,
        anchor: Arc::new(Anchor::new(a.ca_der()).unwrap()),
    });
    let config = creds
        .client_config_for(proto::TRUST_ALPN, Some("authority"))
        .unwrap();
    let conn =
        rustls::ClientConnection::new(Arc::new(config), "idn-site".try_into().unwrap()).unwrap();
    let mut tls = idn_open_protocol::secure::wrap(c, rustls::Connection::Client(conn)).unwrap();
    let report = Element::new(idn_open_protocol::node::report::ELEMENT);
    proto::send(&mut tls, &report.to_xml()).unwrap();
    idn_common::testing::wait_for("its report", Duration::from_secs(10), || {
        !a.node_reports().is_empty()
    });
    let r = &a.node_reports()[0];
    assert_eq!(r.fingerprint, booth.fingerprint);
    assert_eq!(r.address, Some(far));
}

/// A device option is labelled with the device's newest name, not the one it first
/// joined under.
#[test]
fn a_device_option_carries_the_devices_newest_name() {
    let dir = idn_common::testing::TempDir::new("auth-option-name");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, first) = a.enrol(&dev.spki(), "Cam", "camera").unwrap();
    a.enrol(&dev.spki(), "Stage Cam", "camera").unwrap();
    let scope = idn_open_protocol::trust::options::OptionScope::Device(first.info.fingerprint);
    a.set_option(&scope, "quality", "80").unwrap();
    let doc = a.options().to_element();
    let d = doc
        .children
        .iter()
        .find(|c| c.name == "device")
        .expect("the device's options");
    assert_eq!(d.attr("name"), Some("Stage Cam"));
}

/// Revoking a pairing relay takes its pairing code away too, as every other way of ending
/// it being one does.
#[test]
fn a_revoked_relay_keeps_no_pairing_code() {
    let dir = idn_common::testing::TempDir::new("auth-revoke-relay");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    let (_, rec) = a.enrol(&dev.spki(), "Hall", "app").unwrap();
    let fp = rec.info.fingerprint.clone();
    a.set_relay(&fp, true).unwrap();
    let _code = a.pairing_code_for(&fp);
    assert!(a.0.keys.lock_ok().pairing_codes.contains_key(&fp));
    a.revoke(&fp).unwrap();
    assert!(!a.is_relay(&fp));
    assert!(
        !a.0.keys.lock_ok().pairing_codes.contains_key(&fp),
        "its code is gone with it"
    );
}

/// A line of the device list that can't be read stops the authority, naming the line,
/// and a copy of the file is set aside; the file itself is left for a person to mend
/// (the line was dropped without a word, and a revoked
/// certificate with it from the CRL).
#[test]
fn a_damaged_device_list_is_reported_not_dropped() {
    let dir = idn_common::testing::TempDir::new("auth-devices-damaged");
    let cfg = || AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    };
    let a = Authority::open(cfg()).unwrap();
    for name in ["Cam", "Hall"] {
        let dev = KeyFile::generate().unwrap();
        a.enrol(&dev.spki(), name, "app").unwrap();
    }
    drop(a);
    let path = dir.join("devices.tsv");
    let good = std::fs::read_to_string(&path).unwrap();
    assert_eq!(good.lines().count(), 2);
    // The second line cut short (its state and name gone), and a blank line (passed over).
    let first = good.lines().next().unwrap();
    let second: Vec<&str> = good.lines().nth(1).unwrap().split('\t').take(3).collect();
    let damaged = format!("{first}\n\n{}\n", second.join("\t"));
    std::fs::write(&path, &damaged).unwrap();
    let e = Authority::open(cfg()).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    assert!(e.to_string().contains("line 3 "), "{e}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        damaged,
        "left in place"
    );
    let copies = idn_common::fsutil::set_aside_copies(&path);
    assert_eq!(copies.len(), 1);
    assert_eq!(std::fs::read_to_string(&copies[0]).unwrap(), damaged);
    // Mended, it opens with both again.
    std::fs::write(&path, &good).unwrap();
    assert_eq!(Authority::open(cfg()).unwrap().devices().len(), 2);
}

/// Events that only ask or tell are the first to go from a full queue: a peer repeating
/// them doesn't push out what changed the site. A denied key's refusals are told once in
/// a while, not each time.
#[test]
fn a_flood_of_requests_pushes_no_approval_out() {
    let dir = idn_common::testing::TempDir::new("auth-event-flood");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let dev = KeyFile::generate().unwrap();
    a.enrol_approved(&dev.spki(), "Cam", "app").unwrap();
    for _ in 0..1000 {
        a.event(AuthorityEvent::JoinCancelled(1));
    }
    {
        let q = a.0.events.0.lock_ok();
        assert_eq!(q.len(), MAX_EVENTS);
        assert!(matches!(q.front(), Some(AuthorityEvent::Approved(_))));
    }
    // Nothing but kept ones: still bounded.
    for _ in 0..2 * MAX_KEPT_EVENTS {
        a.event(AuthorityEvent::CodeBurned {
            id: 1,
            replaced: false,
        });
    }
    assert_eq!(a.0.events.0.lock_ok().len(), MAX_KEPT_EVENTS);
    a.0.events.0.lock_ok().clear();
    let denied = KeyFile::generate().unwrap();
    let fp = denied.fingerprint();
    a.deny_fingerprints(&[fp.as_str()]).unwrap();
    for _ in 0..50 {
        assert!(a.enrol_approved(&denied.spki(), "X", "app").is_err());
    }
    let q = a.0.events.0.lock_ok();
    let refused = q
        .iter()
        .filter(|e| matches!(e, AuthorityEvent::Refused { .. }))
        .count();
    assert_eq!(refused, 1);
}

/// A join approved after its device was denied (revoked by another operator while the
/// request waited) gets no certificate.
#[test]
fn a_join_approved_after_a_deny_gets_no_certificate() {
    let dir = idn_common::testing::TempDir::new("auth-approve-denied");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    let dev = KeyFile::generate().unwrap();
    let fp = dev.fingerprint();
    let (mut c, t) = join_to_nonce(&a, &dev, &dev);
    let mut buf = Vec::new();
    let mut next = |c: &mut TcpStream| {
        proto::recv_into(c, &mut buf, proto::MAX_PLAIN)
            .unwrap()
            .unwrap()
    };
    assert_eq!(next(&mut c).name, "idn_reveal");
    assert_eq!(next(&mut c).attr("state"), Some("pending"));
    let id = a.pending()[0].id;
    a.deny_fingerprints(&[fp.as_str()]).unwrap();
    a.approve(id, None).unwrap();
    assert_eq!(next(&mut c).attr("state"), Some("denied"));
    let _ = t.join();
    assert!(!a.has_active_certificate(&fp));
    assert!(a.devices().iter().all(|d| d.fingerprint != fp));
}

/// The lists in memory, their writes failing while `fail` is set.
#[derive(Default)]
struct FailingLists {
    parts: Mutex<std::collections::HashMap<String, Vec<u8>>>,
    fail: std::sync::atomic::AtomicBool,
}

impl store::ListStore for FailingLists {
    fn read(&self, part: &str) -> io::Result<Option<Vec<u8>>> {
        Ok(self.parts.lock_ok().get(part).cloned())
    }

    fn write(&self, parts: &[(&str, &[u8])]) -> io::Result<()> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("the store is away"));
        }
        let mut kept = self.parts.lock_ok();
        for (part, bytes) in parts {
            kept.insert((*part).to_owned(), bytes.to_vec());
        }
        Ok(())
    }

    fn place(&self, part: &str) -> String {
        part.to_owned()
    }

    fn copy_aside(&self, part: &str, _bytes: &[u8]) -> io::Result<String> {
        Ok(part.to_owned())
    }
}

/// An authority with its lists in `lists`, joins by approval, its window open.
fn authority_on(dir: &std::path::Path, lists: Arc<FailingLists>) -> Authority {
    let options = idn_open_protocol::trust::options::OptionsFile(dir.join("options.xml"));
    let a = Authority::open_with_stores(
        AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        },
        Arc::new(options),
        lists,
    )
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::Approval)
        .unwrap();
    a.open_pairing(Duration::from_secs(60));
    a
}

/// An approved machine that can't be kept isn't on the site: not listed, and its request
/// told as failed, with why. The same by token; once the store is back it joins.
#[test]
fn a_join_that_cannot_be_kept_leaves_no_machine() {
    let dir = idn_common::testing::TempDir::new("auth-join-unkept");
    let lists = Arc::new(FailingLists::default());
    let a = authority_on(&dir, lists.clone());
    let fail = |on| lists.fail.store(on, std::sync::atomic::Ordering::SeqCst);
    let dev = KeyFile::generate().unwrap();
    let (_c, t) = join_to_nonce(&a, &dev, &dev);
    let asked = || a.pending().len() == 1;
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(10),
        asked
    ));
    let id = a.pending()[0].id;
    fail(true);
    a.approve(id, None).unwrap();
    t.join().unwrap();
    assert!(a.devices().is_empty());
    assert!(!a.has_active_certificate(&dev.fingerprint()));
    {
        let q = a.0.events.0.lock_ok();
        let failed = |e: &AuthorityEvent| {
            matches!(e, AuthorityEvent::JoinFailed { id: i, fingerprint, reason, .. }
                if *i == id && *fingerprint == dev.fingerprint() && !reason.is_empty())
        };
        assert!(q.iter().any(failed));
        assert!(
            !q.iter()
                .any(|e| matches!(e, AuthorityEvent::JoinCancelled(_)))
        );
        assert!(!q.iter().any(|e| matches!(e, AuthorityEvent::Approved(_))));
    }
    assert!(a.enrol_approved(&dev.spki(), "Cam", "app").is_err());
    assert!(a.devices().is_empty());
    fail(false);
    a.enrol_approved(&dev.spki(), "Cam", "app").unwrap();
    assert_eq!(a.devices().len(), 1);
}

/// A revocation that couldn't be written is written when it is asked again, and by itself
/// once the store is back: opened again, the machine is still revoked.
#[test]
fn a_revocation_that_cannot_be_kept_is_kept_later() {
    let dir = idn_common::testing::TempDir::new("auth-revoke-unkept");
    let lists = Arc::new(FailingLists::default());
    let a = authority_on(&dir, lists.clone());
    let fail = |on| lists.fail.store(on, std::sync::atomic::Ordering::SeqCst);
    let (one, two) = (KeyFile::generate().unwrap(), KeyFile::generate().unwrap());
    for dev in [&one, &two] {
        a.enrol_approved(&dev.spki(), "Cam", "app").unwrap();
    }
    fail(true);
    assert!(a.revoke(&one.fingerprint()).is_err());
    let again = a.revoke(&one.fingerprint()).unwrap_err();
    assert_ne!(again.kind(), io::ErrorKind::NotFound, "{again}");
    fail(false);
    // (On a slow machine it was written by itself before this asks.)
    if let Err(e) = a.revoke(&one.fingerprint()) {
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
    }
    assert!(!a.0.lists.lock_ok().unsaved);
    // The other by itself.
    fail(true);
    assert!(a.revoke(&two.fingerprint()).is_err());
    fail(false);
    let kept = || !a.0.lists.lock_ok().unsaved;
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        kept
    ));
    a.close();
    drop(a);
    let a = authority_on(&dir, lists.clone());
    assert!(!a.has_active_certificate(&one.fingerprint()));
    assert!(!a.has_active_certificate(&two.fingerprint()));
}

/// The authority opens though its CRL's number can't be written.
#[test]
fn the_authority_opens_with_a_crl_number_that_cannot_be_kept() {
    let dir = idn_common::testing::TempDir::new("auth-crl-number");
    let lists = Arc::new(FailingLists::default());
    lists.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let a = authority_on(&dir, lists);
    assert!(!a.crl_der().is_empty());
}

/// A crash report being written isn't listed.
#[test]
fn a_report_being_written_is_not_listed() {
    let dir = idn_common::testing::TempDir::new("auth-reports");
    let a = authority_on(&dir, Arc::default());
    let mut m = Element::new("idn_node_crash").with_attr("name", "crash-1.txt");
    m.text = "all of it".to_owned();
    keep_report(&dir, "ab12", &m).unwrap();
    std::fs::write(
        dir.join("reports/ab12/crash-2.txt.1.2.0123456789abcdef.tmp"),
        "cut",
    )
    .unwrap();
    let all = a.crash_reports();
    assert_eq!(all.len(), 1);
    assert_eq!(a.crash_report("ab12", "crash-1.txt").unwrap(), "all of it");
}

/// A device that goes away as it is approved is on the site all the same, and told so.
#[test]
fn an_approved_device_that_went_away_is_told_as_joined() {
    let dir = idn_common::testing::TempDir::new("auth-join-gone");
    let a = authority_on(&dir, Arc::default());
    let dev = KeyFile::generate().unwrap();
    let spki = dev.spki();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (mut s, _) = l.accept().unwrap();
    // (Nothing can be sent to it any more.)
    s.shutdown(std::net::Shutdown::Write).unwrap();
    let approved = "<idn_join_status state=\"approved\"/>";
    assert!(
        a.finish_join(&mut s, &spki, "Cam", "app", approved, join::How::Asked(1))
            .is_err()
    );
    drop(c);
    assert!(a.has_active_certificate(&dev.fingerprint()));
    let q = a.0.events.0.lock_ok();
    assert!(q.iter().any(|e| matches!(e, AuthorityEvent::Approved(_))));
    assert!(
        !q.iter()
            .any(|e| matches!(e, AuthorityEvent::JoinCancelled(_)))
    );
}

/// Machines listed and the CA key gone (a restore cut short): the authority doesn't start
/// with a new CA of its own.
#[test]
fn a_missing_ca_key_beside_listed_machines_stops_the_authority() {
    let dir = idn_common::testing::TempDir::new("auth-ca-gone");
    let cfg = || AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    };
    let a = Authority::open(cfg()).unwrap();
    let ca = a.ca_der();
    drop(a);
    // No machines yet: a missing key is a new site's.
    std::fs::remove_file(dir.join("ca.key")).unwrap();
    let a = Authority::open(cfg()).unwrap();
    assert_ne!(a.ca_der(), ca);
    a.enrol_approved(&KeyFile::generate().unwrap().spki(), "Cam", "app")
        .unwrap();
    drop(a);
    std::fs::remove_file(dir.join("ca.key")).unwrap();
    let e = Authority::open(cfg()).expect_err("no new CA");
    assert!(e.to_string().contains("CA key is missing"), "{e}");
    assert!(!dir.join("ca.key").exists());
}

/// Request ids begin elsewhere at every start, and stay exact as JSON numbers: one from an
/// event of the run before is nobody's now.
#[test]
fn request_ids_are_not_given_again_after_a_restart() {
    let dir = idn_common::testing::TempDir::new("auth-request-ids");
    let cfg = || AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    };
    let first = |a: &Authority| {
        let (join, key) = (
            a.0.joins.lock_ok().next_id,
            a.0.keys.lock_ok().next_key_request,
        );
        for id in [join, key] {
            assert!(
                id > 0 && id < (1 << 49) && id.to_string().len() < 16,
                "{id}"
            );
        }
        (join, key)
    };
    let a = Authority::open(cfg()).unwrap();
    let before = first(&a);
    drop(a);
    let a = Authority::open(cfg()).unwrap();
    let after = first(&a);
    // (Two starts within a thousand of each other: one in two trillion.)
    assert!(before.0.abs_diff(after.0) > 1000);
    assert!(before.1.abs_diff(after.1) > 1000);
    let e = a.approve(before.0, None).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
}

/// Settings for a Node with no trust connection go over the link the application gave;
/// a Node on neither is said to be offline, and the trust connection's own settings
/// (`set_node_lan`) never take the link.
#[test]
fn settings_for_a_node_on_the_link_alone_go_there() {
    struct Link(Mutex<Vec<(String, String)>>);
    impl NodeLink for Link {
        fn node_set(&self, fp: &str, msg: &Element, _t: Duration) -> io::Result<Element> {
            if fp != "on-link" {
                return Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "not on the link",
                ));
            }
            self.0.lock_ok().push((fp.to_owned(), msg.to_xml()));
            Ok(Element::new("idn_node_set_result").with_attr("ok", "true"))
        }
        fn node_report(&self, fp: &str, _t: Duration) -> io::Result<Element> {
            match fp {
                "on-link" => Ok(Element::new(idn_open_protocol::node::report::ELEMENT)
                    .with_attr("name", "Over the link")),
                "not-a-node" => Ok(Element::new("something_else")),
                _ => Err(io::Error::new(
                    io::ErrorKind::NotConnected,
                    "not on the link",
                )),
            }
        }
    }
    let dir = idn_common::testing::TempDir::new("auth-node-link");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    let t = Duration::from_millis(200);
    // No link given: offline, as before.
    let e = a.set_node("on-link", &[("name", "Desk")], t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    let e = a.node_report_now("on-link", t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    let link = Arc::new(Link(Mutex::new(Vec::new())));
    a.set_node_link(Some(link.clone()));
    let r = a.set_node("on-link", &[("name", "Desk")], t).unwrap();
    assert_eq!(r.attr("ok"), Some("true"));
    let sent = link.0.lock_ok().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0].1.contains("idn_node_set") && sent[0].1.contains("Desk"),
        "{sent:?}"
    );
    // On neither: the trust connection's word.
    let e = a.set_node("nowhere", &[("name", "Desk")], t).unwrap_err();
    assert!(e.to_string().contains("isn't online"), "{e}");
    // The LAN-only call doesn't take the link.
    assert!(a.set_node_lan("on-link", &[("name", "Desk")], t).is_err());
    assert_eq!(link.0.lock_ok().len(), 1);
    // Its report read over the link; on neither, not reporting; an answer that isn't a
    // report refused.
    let r = a.node_report_now("on-link", t).unwrap();
    assert_eq!(r.fingerprint, "on-link");
    assert_eq!(r.report.attr("name"), Some("Over the link"));
    assert_eq!(r.address, None);
    let e = a.node_report_now("nowhere", t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    assert!(e.to_string().contains("isn't reporting"), "{e}");
    let e = a.node_report_now("not-a-node", t).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    // A report on the trust connection is the one read, the link not asked.
    a.0.sessions.lock_ok().node_reports.insert(
        9,
        (
            "on-link".into(),
            Arc::new(
                Element::new(idn_open_protocol::node::report::ELEMENT)
                    .with_attr("name", "On the LAN"),
            ),
            Instant::now(),
            None,
        ),
    );
    let r = a.node_report_now("on-link", t).unwrap();
    assert_eq!(r.report.attr("name"), Some("On the LAN"));
}

const HELLO: &str = r#"<idn_trust version="2"/>"#;

/// A trust connection to `a` with its hello said, and the authority's thread.
fn greeted(a: &Authority) -> (TcpStream, std::thread::JoinHandle<()>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let (s, _) = l.accept().unwrap();
    let a2 = a.clone();
    let t = std::thread::spawn(move || a2.serve_hello(s, HELLO));
    assert_eq!(heard(&mut c).name, "idn_trust_ok");
    (c, t)
}

/// The next message.
fn heard(c: &mut TcpStream) -> Element {
    proto::recv_into(c, &mut Vec::new(), proto::MAX_MESSAGE)
        .unwrap()
        .expect("open")
}

/// The next message named `name`, the others passed over.
fn heard_named(c: &mut TcpStream, name: &str) -> Element {
    loop {
        let m = heard(c);
        if m.name == name {
            return m;
        }
    }
}

/// An enrolled device's TLS connection, opened with `start`, and the authority's thread.
fn device_tls(
    a: &Authority,
    key: &KeyFile,
    cert: &[u8],
    start: &str,
) -> (TcpStream, std::thread::JoinHandle<()>) {
    let (mut c, t) = greeted(a);
    proto::send(&mut c, start).unwrap();
    assert_eq!(heard(&mut c).name, "idn_starttls_ok");
    let creds = Arc::new(DeviceCreds {
        key: key.clone(),
        cert_der: cert.to_vec(),
        anchor: Arc::new(Anchor::new(a.ca_der()).unwrap()),
    });
    let config = creds
        .client_config_for(proto::TRUST_ALPN, Some("authority"))
        .unwrap();
    let conn =
        rustls::ClientConnection::new(Arc::new(config), "idn-site".try_into().unwrap()).unwrap();
    let tls = idn_open_protocol::secure::wrap(c, rustls::Connection::Client(conn)).unwrap();
    tls.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (tls, t)
}

/// A device can't join as the authority itself: a certificate of that kind would let it
/// stand in for the Site Manager before every machine of the site.
#[test]
fn a_device_never_gets_an_authoritys_certificate() {
    let dir = idn_common::testing::TempDir::new("auth-kind");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: Some("St Mark's AV team".into()),
    })
    .unwrap();
    let site = SiteKey::from_passphrase("St Mark's AV team").unwrap();
    let ca = a.0.ca.key().spki();
    let dev = KeyFile::generate().unwrap();
    let at = idn_common::epoch::secs();
    let mac = site.join_mac2(&dev.spki(), &ca, "Cam", "authority", at);
    let (mut c, t) = greeted(&a);
    let join = Element::new("idn_join")
        .with_attr("name", "Cam")
        .with_attr("kind", "authority")
        .with_attr("key", &b64(&dev.spki()))
        .with_attr("psk_at", &at.to_string())
        .with_attr("psk_mac2", &b64(&mac));
    proto::send(&mut c, &join.to_xml()).unwrap();
    assert_eq!(heard(&mut c).attr("state"), Some("approved"));
    let by_passphrase = heard_named(&mut c, "idn_cert")
        .attr("cert")
        .and_then(unb64)
        .unwrap();
    drop(c);
    let _ = t.join();
    // And one approved in another way (a token's).
    let other = KeyFile::generate().unwrap();
    let (by_token, _) = a.enrol_approved(&other.spki(), "Two", "authority").unwrap();
    for cert in [by_passphrase, by_token] {
        assert_eq!(a.0.anchor.verify(&cert).unwrap().kind, "app");
    }
    assert_eq!(a.devices().len(), 2);
    assert!(a.devices().iter().all(|d| d.kind == "app"));
}

/// A good code is not enough: the device proves that it holds the key it joins with.
/// Someone with a code could otherwise join with another machine's public key.
#[test]
fn a_typed_code_without_the_keys_proof_is_a_wrong_try() {
    use idn_open_protocol::trust::join_code::DeviceSide;
    let dir = idn_common::testing::TempDir::new("auth-code-proof");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: None,
    })
    .unwrap();
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    let ca = a.0.ca.key().spki();
    let dev = KeyFile::generate().unwrap();
    let stranger = KeyFile::generate().unwrap();
    let code = a.issue_join_code("test").unwrap().code;
    for (signer, want) in [
        (None, "wrong_code"),
        (Some(&stranger), "wrong_code"),
        (Some(&dev), "approved"),
    ] {
        let side = DeviceSide::new(&code, &dev.spki(), &ca);
        let (mut c, t) = greeted(&a);
        let join = Element::new("idn_join")
            .with_attr("name", "Lobby")
            .with_attr("kind", "app")
            .with_attr("key", &b64(&dev.spki()))
            .with_attr("nd", &b64(&side.nd))
            .with_attr("pake", &b64(&side.x));
        proto::send(&mut c, &join.to_xml()).unwrap();
        let m = heard(&mut c);
        assert_eq!(m.name, "idn_code_challenge");
        let na = m.attr("na").and_then(unb64).unwrap();
        let of = |r: &Element, k: &str| r.attr(k).and_then(unb64).unwrap();
        let runs: Vec<_> = m
            .children_named("run")
            .map(|r| (of(r, "y"), of(r, "confirm")))
            .collect();
        // The code itself is right each time.
        let confirm = side
            .check(&dev.spki(), &ca, "Lobby", "app", &na, &runs)
            .unwrap();
        let mut reply = Element::new("idn_code_confirm").with_attr("confirm", &b64(&confirm));
        if let Some(k) = signer {
            let proof = proto::join_proof(&dev.spki(), &ca, &na, &side.nd);
            reply = reply.with_attr("sig", &b64(&k.sign(&proof).unwrap()));
        }
        proto::send(&mut c, &reply.to_xml()).unwrap();
        assert_eq!(heard(&mut c).attr("state"), Some(want));
        assert_eq!(a.devices().is_empty(), want != "approved");
        drop(c);
        let _ = t.join();
    }
}

/// Where every machine types a code and is approved, the site's passphrase alone lets
/// nobody in.
#[test]
fn a_passphrase_doesnt_skip_code_and_approval() {
    let dir = idn_common::testing::TempDir::new("auth-both");
    let a = Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: Some("St Mark's AV team".into()),
    })
    .unwrap();
    let site = SiteKey::from_passphrase("St Mark's AV team").unwrap();
    let dev = KeyFile::generate().unwrap();
    let at = idn_common::epoch::secs();
    let mac = site.join_mac2(&dev.spki(), &a.0.ca.key().spki(), "Cam", "app", at);
    let join = Element::new("idn_join")
        .with_attr("name", "Cam")
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()))
        .with_attr("psk_at", &at.to_string())
        .with_attr("psk_mac2", &b64(&mac));
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeAndApproval)
        .unwrap();
    assert_eq!(join_state(&a, &join), "code_needed");
    assert!(a.devices().is_empty());
    // The proof was good: the same one is taken in another mode.
    a.set_join_mode(idn_open_protocol::trust::JoinMode::CodeOrApproval)
        .unwrap();
    assert_eq!(join_state(&a, &join), "approved");
}

/// An authority in `dir` with this passphrase.
fn with_passphrase(dir: &std::path::Path, passphrase: &str) -> Authority {
    Authority::open(AuthorityConfig {
        state_dir: dir.to_path_buf(),
        passphrase: Some(passphrase.into()),
    })
    .unwrap()
}

/// The key of the passphrase `p`.
fn site_key(p: &str) -> Arc<SiteKey> {
    SiteKey::from_passphrase(p).unwrap()
}

/// A new device's join with a proof made with the passphrase of `site`.
fn proved_join(a: &Authority, site: &SiteKey, name: &str) -> (KeyFile, Element) {
    let dev = KeyFile::generate().unwrap();
    let at = idn_common::epoch::secs();
    let mac = site.join_mac2(&dev.spki(), &a.0.ca.key().spki(), name, "app", at);
    let join = Element::new("idn_join")
        .with_attr("name", name)
        .with_attr("kind", "app")
        .with_attr("key", &b64(&dev.spki()))
        .with_attr("psk_at", &at.to_string())
        .with_attr("psk_mac2", &b64(&mac));
    (dev, join)
}

/// The authority's answer to `join` as if it came from `from` (its first message).
fn join_from(a: &Authority, join: &Element, from: [u8; 4]) -> String {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (mut s, _) = l.accept().unwrap();
    let _ = a.join(&mut s, join, Some(IpAddr::from(from)));
    drop(s);
    proto::recv_into(&mut c, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .and_then(|e| e.attr("state").map(str::to_owned))
        .unwrap_or_default()
}

/// A revoked machine that knows the passphrase doesn't come back with a new key: the
/// passphrase alone lets nobody join, also after a restart, until it is changed.
#[test]
fn a_revocation_stops_joins_by_passphrase_until_it_is_changed() {
    let dir = idn_common::testing::TempDir::new("auth-passphrase-spent");
    let (old, new) = ("St Mark's AV team", "St Mark's new AV team");
    let old_key = site_key(old);
    let a = with_passphrase(&dir, old);
    let (dev, join) = proved_join(&a, &old_key, "Cam");
    assert_eq!(join_state(&a, &join), "approved");
    assert_eq!(a.passphrase_joins(), PassphraseJoins::On);
    a.revoke(&dev.fingerprint()).unwrap();
    assert_eq!(a.passphrase_joins(), PassphraseJoins::Stopped);
    let (_, again) = proved_join(&a, &old_key, "Cam");
    assert_eq!(join_state(&a, &again), "closed", "a new key of its own");
    let stopped = a.0.events.0.lock_ok().iter().any(|e| {
        matches!(e, AuthorityEvent::PassphraseStopped { name, fingerprint }
            if name == "Cam" && *fingerprint == dev.fingerprint())
    });
    assert!(stopped, "the operator is told");
    drop(a);
    let a = with_passphrase(&dir, old);
    let (_, again) = proved_join(&a, &old_key, "Cam");
    assert_eq!(join_state(&a, &again), "closed", "after a restart");
    drop(a);
    // Changed: joins by it work again, and the old one stays spent.
    let a = with_passphrase(&dir, new);
    assert_eq!(a.passphrase_joins(), PassphraseJoins::On);
    let (_, join) = proved_join(&a, &site_key(new), "Hall");
    assert_eq!(join_state(&a, &join), "approved");
    drop(a);
    let a = with_passphrase(&dir, old);
    assert_eq!(a.passphrase_joins(), PassphraseJoins::Stopped);
}

/// A machine that left and is then denied knows the passphrase as well; a key the site
/// never enrolled stops nothing.
#[test]
fn denying_a_machine_that_left_stops_joins_by_passphrase() {
    let dir = idn_common::testing::TempDir::new("auth-passphrase-left");
    let a = with_passphrase(&dir, "St Mark's AV team");
    let stranger = KeyFile::generate().unwrap().fingerprint();
    a.deny_fingerprints(&[&stranger]).unwrap();
    assert_eq!(a.passphrase_joins(), PassphraseJoins::On);
    let (dev, join) = proved_join(&a, &site_key("St Mark's AV team"), "Cam");
    assert_eq!(join_state(&a, &join), "approved");
    a.leave(&dev.fingerprint()).unwrap();
    a.deny_fingerprints(&[&dev.fingerprint()]).unwrap();
    assert_eq!(a.passphrase_joins(), PassphraseJoins::Stopped);
}

/// Wrong proofs are counted by address: past the limit even a right one from there isn't
/// taken, one from elsewhere is, and it is told once.
#[test]
fn wrong_passphrase_proofs_from_one_address_are_limited() {
    let dir = idn_common::testing::TempDir::new("auth-passphrase-guess");
    let right = "St Mark's AV team";
    let a = with_passphrase(&dir, right);
    let guess = site_key("a wrong passphrase");
    for k in 0..idn_open_protocol::trust::codes::ADDRESS_FAILS {
        let (_, wrong) = proved_join(&a, &guess, &format!("Cam {k}"));
        assert_eq!(join_from(&a, &wrong, [192, 0, 2, 1]), "closed");
    }
    let (_, good) = proved_join(&a, &site_key(right), "Hall");
    assert_eq!(join_from(&a, &good, [192, 0, 2, 1]), "closed");
    let told =
        a.0.events
            .0
            .lock_ok()
            .iter()
            .filter(|e| matches!(e, AuthorityEvent::PassphraseWrong { .. }))
            .count();
    assert_eq!(told, 1);
    assert_eq!(join_from(&a, &good, [192, 0, 2, 2]), "approved");
}

/// Guesses spread over many addresses are limited together.
#[test]
fn wrong_passphrase_proofs_are_limited_in_all() {
    let mut f = join::ProofFails::default();
    let addr = |k: usize| Some(IpAddr::from([10, 0, (k / 200) as u8, (k % 200) as u8]));
    for k in 0..join::MAX_WRONG_PROOFS {
        assert!(!f.limited(addr(k), 1000), "{k}");
        f.note(addr(k), 1000);
    }
    let fresh = Some(IpAddr::from([192, 0, 2, 1]));
    assert!(f.limited(fresh, 1000));
    assert!(!f.limited(fresh, 1000 + 600), "ten minutes later");
}

/// A join by passphrase is told as such, just before the device is told as approved; one
/// by another way isn't.
#[test]
fn a_join_by_passphrase_is_told_as_such() {
    let dir = idn_common::testing::TempDir::new("auth-passphrase-told");
    let a = with_passphrase(&dir, "St Mark's AV team");
    let (dev, join) = proved_join(&a, &site_key("St Mark's AV team"), "Cam");
    assert_eq!(join_state(&a, &join), "approved");
    let other = KeyFile::generate().unwrap();
    a.enrol_approved(&other.spki(), "Hall", "app").unwrap();
    let q = a.0.events.0.lock_ok();
    let used: Vec<usize> = (0..q.len())
        .filter(|&i| matches!(q[i], AuthorityEvent::PassphraseUsed { .. }))
        .collect();
    let [at] = used[..] else {
        panic!("told {} times", used.len())
    };
    assert!(
        matches!(&q[at], AuthorityEvent::PassphraseUsed { fingerprint, .. }
        if *fingerprint == dev.fingerprint())
    );
    assert!(matches!(&q[at + 1], AuthorityEvent::Approved(d)
        if d.fingerprint == dev.fingerprint()));
}

/// One host repeating join requests with keys of its own fills its few places in the list,
/// not everybody's: the oldest stay, and another address is still asked about.
#[test]
fn one_address_cannot_bury_the_other_join_requests() {
    let dir = idn_common::testing::TempDir::new("auth-pending-cap");
    let a = authority_on(&dir, Arc::default());
    let ca = a.0.ca.key().spki();
    let ask = |name: &str, from: [u8; 4]| {
        let spki = KeyFile::generate().unwrap().spki();
        a.ask_operator(
            &join::Joiner {
                spki: &spki,
                ca_spki: &ca,
                name_sent: name,
                kind_sent: "app",
                name,
                kind: "app",
                fp: name,
                peer: Some(IpAddr::from(from)),
            },
            "000000".into(),
            false,
        )
    };
    let bad = [192, 0, 2, 1];
    let first: Vec<u64> = (0..MAX_WAITING_EACH)
        .map(|k| ask(&format!("Bad {k}"), bad).unwrap())
        .collect();
    assert!(ask("Bad again", bad).is_none());
    assert!(ask("The real one", [192, 0, 2, 2]).is_some());
    let ids: Vec<u64> = a.pending().iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), MAX_WAITING_EACH + 1);
    assert!(first.iter().all(|id| ids.contains(id)), "the oldest stay");
    // And in all, however many addresses ask.
    for k in 0..100u8 {
        ask("Bad", [198, 51, 100, k]);
    }
    assert_eq!(a.pending().len(), MAX_WAITING);
}

/// Connections that never say who they are hold only so many places from one address, and
/// give them back when they end.
#[test]
fn unknown_connections_from_one_address_are_limited() {
    let dir = idn_common::testing::TempDir::new("auth-joining-places");
    let a = authority_on(&dir, Arc::default());
    let (one, two) = (IpAddr::from([192, 0, 2, 1]), IpAddr::from([192, 0, 2, 2]));
    let mut held: Vec<_> = (0..MAX_JOINING_EACH)
        .map(|_| a.joining_place(one).unwrap())
        .collect();
    assert!(a.joining_place(one).is_none());
    assert!(a.joining_place(two).is_some());
    held.pop();
    assert!(a.joining_place(one).is_some());
}

/// A machine revoked while connected is served nothing more, from the moment it is off
/// the list, before its connection is closed: no alert taken, no endpoint listed.
#[test]
fn a_device_revoked_while_connected_is_served_nothing_more() {
    let dir = idn_common::testing::TempDir::new("auth-revoked-session");
    let a = authority_on(&dir, Arc::default());
    let told: Arc<Mutex<Vec<u64>>> = Arc::default();
    let g = told.clone();
    a.0.alerts
        .set(Arc::new(move |m: MachineAlert| g.lock_ok().push(m.at)));
    let dev = KeyFile::generate().unwrap();
    let (cert, d) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let (mut tls, t) = device_tls(&a, &dev, &cert, "<idn_starttls/>");
    let say = |tls: &mut TcpStream, at: &str| {
        let endpoint = Element::new("idn_endpoint").with_attr("port", "29000");
        let alert = Element::new("idn_node_alert").with_attr("at", at);
        // (Closed by the first, the second may find nobody there.)
        let _ = proto::send(tls, &endpoint.to_xml());
        let _ = proto::send(tls, &alert.with_text("x").to_xml());
    };
    say(&mut tls, "1");
    idn_common::testing::wait_for("its alert", Duration::from_secs(10), || {
        *told.lock_ok() == [1]
    });
    assert_eq!(a.0.sessions.lock_ok().endpoints.len(), 1);
    // The notice held up (its connection busy): off the list, not yet closed.
    let w = a.0.sessions.lock_ok().online[0].2.clone();
    let held = w.lock_ok();
    let (a2, fp) = (a.clone(), d.fingerprint.clone());
    let ending = std::thread::spawn(move || a2.end_sessions(&fp, Some("<idn_revoked/>")));
    idn_common::testing::wait_for("off the list", Duration::from_secs(10), || {
        a.0.sessions.lock_ok().online.is_empty()
    });
    say(&mut tls, "2");
    idn_common::testing::wait_for("the session's end", Duration::from_secs(10), || {
        t.is_finished()
    });
    assert_eq!(*told.lock_ok(), [1]);
    assert!(a.0.sessions.lock_ok().endpoints.is_empty());
    drop(held);
    ending.join().unwrap();
}

/// A device's question whether the site is there is answered while a message of its is still
/// being served, as an alert whose taker is slow.
#[test]
fn a_ping_is_answered_while_a_message_is_served() {
    let dir = idn_common::testing::TempDir::new("auth-ping");
    let a = authority_on(&dir, Arc::default());
    let (took, taken) = std::sync::mpsc::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let wait = Mutex::new(wait);
    a.0.alerts.set(Arc::new(move |m: MachineAlert| {
        took.send(m.at).unwrap();
        let _ = wait.lock_ok().recv();
    }));
    let dev = KeyFile::generate().unwrap();
    let (cert, _) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let (mut tls, t) = device_tls(&a, &dev, &cert, "<idn_starttls/>");
    let alert = Element::new("idn_node_alert").with_attr("at", "1");
    proto::send(&mut tls, &alert.with_text("x").to_xml()).unwrap();
    let wait_for = Duration::from_secs(10);
    assert_eq!(taken.recv_timeout(wait_for).unwrap(), 1);
    for _ in 0..2 {
        proto::send(&mut tls, &Element::new(proto::PING).to_xml()).unwrap();
        heard_named(&mut tls, proto::PING_ANSWERED);
    }
    // Served on afterwards, and ended as the device goes.
    drop(go);
    proto::send(&mut tls, "<idn_directory/>").unwrap();
    heard_named(&mut tls, "idn_directory_result");
    drop(tls);
    idn_common::testing::wait_for("the session's end", wait_for, || t.is_finished());
}

/// A machine in the site over its trust connection alone brings back what a restored site
/// lost: the machine revoked since is revoked again, told with where it came from. Lists that
/// aren't the site's, cut short or none at all change nothing and don't end its session.
#[test]
fn revocations_come_back_on_the_trust_connection() {
    let dir = idn_common::testing::TempDir::new("auth-crl-offered");
    let a = authority_on(&dir, Arc::default());
    let dev = |name: &str| {
        let key = KeyFile::generate().unwrap();
        let (cert, d) = a.enrol_approved(&key.spki(), name, "app").unwrap();
        (key, cert, d.fingerprint)
    };
    let ((key, cert, holder), (_, lost, fp)) = (dev("Hall"), dev("Booth"));
    while a.recv(Duration::ZERO).is_some() {}
    // As the site signed it before its restore.
    let at = idn_common::epoch::secs() as i64;
    let names = BTreeMap::from([(fp.clone(), at)]);
    let list = a.0.ca.crl_with(7, &[], &names).unwrap();
    let other = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
    let (mut tls, _) = device_tls(&a, &key, &cert, "<idn_starttls/>");
    let offer = |crl: &str| format!(r#"<idn_crl crl="{crl}"/>"#);
    for bad in [
        b64(&other.crl_with(99, &[], &names).unwrap()),
        b64(&list[..list.len() - 1]),
        "?".to_owned(),
    ] {
        proto::send(&mut tls, &offer(&bad)).unwrap();
    }
    proto::send(&mut tls, "<idn_directory/>").unwrap();
    heard_named(&mut tls, "idn_directory_result");
    assert!(a.has_active_certificate(&fp));
    proto::send(&mut tls, &offer(&b64(&list))).unwrap();
    let told = loop {
        match a.recv(Duration::from_secs(10)).expect("told") {
            AuthorityEvent::TakenBack {
                fingerprint, taken, ..
            } => break (fingerprint, taken.machines),
            AuthorityEvent::Revoked(d) => panic!("before what brought it: {d:?}"),
            _ => {}
        }
    };
    assert_eq!(told, (holder, vec![fp.clone()]));
    idn_common::testing::wait_for("revoked again", Duration::from_secs(10), || {
        !a.has_active_certificate(&fp)
    });
    assert!(a.is_denied(&fp));
    // The other machines get the list with it, this one too.
    let mine = Anchor::new(a.ca_der()).unwrap();
    idn_common::testing::wait_for("the new list", Duration::from_secs(10), || {
        let m = heard_named(&mut tls, "idn_crl");
        mine.accept_crl(&unb64(m.attr("crl").unwrap()).unwrap())
            .unwrap();
        mine.verify(&lost).is_err()
    });
}

/// Only the machine a setting was sent to answers for it.
#[test]
fn a_settings_answer_from_another_machine_is_not_taken() {
    let dir = idn_common::testing::TempDir::new("auth-set-answer");
    let a = authority_on(&dir, Arc::default());
    let node = |name: &str| {
        let key = KeyFile::generate().unwrap();
        let (cert, d) = a.enrol_approved(&key.spki(), name, "app").unwrap();
        let (mut tls, _) = device_tls(&a, &key, &cert, "<idn_starttls/>");
        let report = Element::new(idn_open_protocol::node::report::ELEMENT);
        proto::send(&mut tls, &report.to_xml()).unwrap();
        (tls, d.fingerprint)
    };
    let (mut one, fp) = node("One");
    let (mut two, _) = node("Two");
    idn_common::testing::wait_for("both reports", Duration::from_secs(10), || {
        a.node_reports().len() == 2
    });
    let a2 = a.clone();
    let asked = std::thread::spawn(move || {
        a2.node_set(&fp, Element::new("idn_node_set"), Duration::from_secs(20))
    });
    let id = heard_named(&mut one, "idn_node_set")
        .attr("id")
        .unwrap()
        .to_owned();
    let answer = |by: &str| {
        Element::new("idn_node_set_result")
            .with_attr("id", &id)
            .with_attr("by", by)
            .to_xml()
    };
    proto::send(&mut two, &answer("two")).unwrap();
    // (Its next message answered: that one has been looked at.)
    proto::send(&mut two, "<idn_directory/>").unwrap();
    heard_named(&mut two, "idn_directory_result");
    proto::send(&mut one, &answer("one")).unwrap();
    let got = asked.join().unwrap().unwrap();
    assert_eq!(got.attr("by"), Some("one"));
}

/// The application's side of dedicated streams: reads each to its end.
#[derive(Default)]
struct Streams {
    accepted: std::sync::atomic::AtomicU32,
    ended: std::sync::atomic::AtomicU32,
}

impl NodeTraffic for Streams {
    fn message(&self, _: &str, _: &str, _: &str) {}
    fn accept_stream(&self, _: &str, _: &Element) -> Result<(), idn_common::code::Refusal> {
        self.accepted
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn stream(&self, _: &str, _: &Element, mut s: TcpStream) {
        while matches!(s.read(&mut [0u8; 64]), Ok(n) if n > 0) {}
        self.ended.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// A machine's dedicated stream (its screen) ends as the machine is revoked, at both
/// ends, and it opens no other.
#[test]
fn a_revoked_machines_stream_ends_and_no_other_opens() {
    use std::sync::atomic::Ordering::SeqCst;
    let dir = idn_common::testing::TempDir::new("auth-stream-revoked");
    let a = authority_on(&dir, Arc::default());
    let app: Arc<Streams> = Arc::default();
    a.set_node_traffic(app.clone());
    let dev = KeyFile::generate().unwrap();
    let (cert, d) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let start = r#"<idn_starttls stream="true"/>"#;
    let first = r#"<idn_screen session="1"/>"#;
    let (mut s, t) = device_tls(&a, &dev, &cert, start);
    proto::send(&mut s, first).unwrap();
    assert_eq!(heard(&mut s).attr("ok"), Some("true"));
    s.write_all(b"picture").unwrap();
    assert_eq!(app.ended.load(SeqCst), 0);
    a.revoke(&d.fingerprint).unwrap();
    match s.read(&mut [0u8; 1]) {
        Ok(n) => assert_eq!(n, 0),
        Err(e) => assert!(
            !idn_open_protocol::transport::is_poll_timeout(&e),
            "still open: {e}"
        ),
    }
    idn_common::testing::wait_for("the stream's end", Duration::from_secs(10), || {
        t.is_finished()
    });
    assert_eq!(app.ended.load(SeqCst), 1);
    // Its certificate still completes the handshake (a revoked machine is told so there).
    let (mut s, _t) = device_tls(&a, &dev, &cert, start);
    let _ = proto::send(&mut s, first);
    let got = proto::recv_into(&mut s, &mut Vec::new(), proto::MAX_PLAIN);
    assert!(
        !matches!(&got, Ok(Some(m)) if m.attr("ok") == Some("true")),
        "{got:?}"
    );
    assert_eq!(app.accepted.load(SeqCst), 1);
}

/// A crash report's name and its machine's come from the network: they never lead out of
/// the reports' folder.
#[test]
fn a_reports_name_cannot_leave_its_folder() {
    let dir = idn_common::testing::TempDir::new("auth-report-names");
    let site = dir.join("site");
    std::fs::create_dir_all(&site).unwrap();
    let keep = |fp: &str, name: &str| {
        let m = Element::new("idn_node_crash")
            .with_attr("name", name)
            .with_text("x");
        keep_report(&site, fp, &m)
    };
    for (fp, name) in [
        ("ab12", "../x"),
        ("ab12", "crash-/../../../x"),
        ("ab12", "crash-a/b"),
        ("ab12", "crash-a\\b"),
        ("ab12", ""),
        ("ab12", "other.txt"),
        ("..", "crash-1.txt"),
        ("../..", "crash-1.txt"),
        ("a/b", "crash-1.txt"),
        ("", "crash-1.txt"),
    ] {
        let e = keep(fp, name).expect_err(name);
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{fp:?} {name:?}");
    }
    assert_eq!(std::fs::read_dir(&site).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(&*dir).unwrap().count(), 1);
    keep("ab12", "crash-1.txt").unwrap();
    assert!(site.join("reports/ab12/crash-1.txt").is_file());
}

/// A gateway's word for an address is good for ten minutes around its time, no more: a
/// copy kept is worth nothing later. A remote site's link end may vouch as a marked relay
/// may, until it is revoked.
#[test]
fn a_relayed_address_is_believed_while_fresh_and_from_a_site_s_link_end() {
    let dir = idn_common::testing::TempDir::new("auth-relayed-old");
    let a = authority_on(&dir, Arc::default());
    let gw = KeyFile::generate().unwrap();
    let (cert, d) = a.enrol_approved(&gw.spki(), "Campus", "app").unwrap();
    let far: IpAddr = "203.0.113.7".parse().unwrap();
    let said_at = |at: u64| {
        let (at, n) = (
            at.to_string(),
            idn_open_protocol::random::secure_random::<16>(),
        );
        let sig = gw
            .sign(&proto::relayed_message(
                "203.0.113.7",
                "192.0.2.1:5959",
                &at,
                &n,
            ))
            .unwrap();
        Element::new("idn_trust")
            .with_attr("version", "2")
            .with_attr("relayed_from", "203.0.113.7")
            .with_attr("relayed_to", "192.0.2.1:5959")
            .with_attr("relayed_at", &at)
            .with_attr("relayed_n", &b64(&n))
            .with_attr("relayed_cert", &b64(&cert))
            .with_attr("relayed_sig", &b64(&sig))
    };
    let now = idn_common::epoch::secs();
    let relayed_from = |hello: &Element, via| a.relayed_from(hello, via);
    // The gateway's own address counts whoever of the site's says it, whatever its clock.
    for at in [now, now - 700, now + 700] {
        assert_eq!(a.relay_address(&said_at(at)), Some(REACHED));
    }
    assert_eq!(relayed_from(&said_at(now), None), None, "not a link end");
    a.set_option(
        &idn_open_protocol::trust::options::OptionScope::Device(d.fingerprint.clone()),
        "sitelink.mode",
        "remote",
    )
    .unwrap();
    assert_eq!(relayed_from(&said_at(now), None), Some(far));
    // (Well past the ten minutes on both sides, and well within them.)
    assert_eq!(relayed_from(&said_at(now - 540), None), Some(far));
    assert_eq!(relayed_from(&said_at(now - 700), None), None, "too old");
    assert_eq!(relayed_from(&said_at(now + 700), None), None, "ahead");
    a.revoke(&d.fingerprint).unwrap();
    assert_eq!(relayed_from(&said_at(now), None), None, "revoked");
    assert_eq!(a.relay_address(&said_at(now)), None, "revoked");
}

/// A machine gets one certificate for its HTTPS ports in ten seconds on a connection.
#[test]
fn https_certificates_asked_for_in_a_row_are_refused() {
    let dir = idn_common::testing::TempDir::new("auth-lan-rate");
    let a = authority_on(&dir, Arc::default());
    let dev = KeyFile::generate().unwrap();
    let (cert, _) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let (mut tls, _t) = device_tls(&a, &dev, &cert, "<idn_starttls/>");
    let ask = r#"<idn_lan_cert><name v="booth.local"/></idn_lan_cert>"#;
    proto::send(&mut tls, ask).unwrap();
    assert!(heard_named(&mut tls, "idn_lan_cert").attr("cert").is_some());
    proto::send(&mut tls, ask).unwrap();
    let second = heard_named(&mut tls, "idn_lan_cert");
    assert_eq!(second.attr("code"), Some("too_many"));
    assert!(second.attr("cert").is_none());
}

/// A device that asks which address it reached is told this end's own; through a gateway,
/// the one the gateway signed, named a remote site's end or not, and never one its own hello
/// claims; and the addresses the administrator named.
#[test]
fn a_device_is_told_the_address_it_reached() {
    let dir = idn_common::testing::TempDir::new("auth-reached");
    let a = authority_on(&dir, Arc::default());
    let gw = KeyFile::generate().unwrap();
    let (gw_cert, _) = a.enrol_approved(&gw.spki(), "Campus", "app").unwrap();
    a.set_public_addresses(vec!["[::ffff:198.51.100.4]:15959".parse().unwrap()]);
    let dev = KeyFile::generate().unwrap();
    let (cert, _) = a.enrol_approved(&dev.spki(), "Booth", "app").unwrap();
    let creds = Arc::new(DeviceCreds {
        key: dev,
        cert_der: cert,
        anchor: Arc::new(Anchor::new(a.ca_der()).unwrap()),
    });
    let plain = Element::new("idn_trust").with_attr("version", "2");
    let far: IpAddr = "203.0.113.7".parse().unwrap();
    let vouched = proto::vouched(&plain, &gw, &gw_cert, far, REACHED).unwrap();
    let claimed = plain
        .clone()
        .with_attr("relayed_from", "203.0.113.7")
        .with_attr("relayed_to", &REACHED.to_string());
    for (hello, by_gateway) in [(plain, false), (vouched, true), (claimed, false)] {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let here = l.local_addr().unwrap();
        let mut c = TcpStream::connect(here).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let (s, _) = l.accept().unwrap();
        let (a2, hello) = (a.clone(), hello.to_xml());
        let t = std::thread::spawn(move || a2.serve_relayed(s, &hello));
        assert_eq!(heard(&mut c).name, "idn_trust_ok");
        proto::send(&mut c, r#"<idn_starttls stream="true"/>"#).unwrap();
        assert_eq!(heard(&mut c).name, "idn_starttls_ok");
        let config = creds
            .client_config_for(proto::TRUST_ALPN, Some("authority"))
            .unwrap();
        let conn = rustls::ClientConnection::new(Arc::new(config), "idn-site".try_into().unwrap())
            .unwrap();
        let mut tls = idn_open_protocol::secure::wrap(c, rustls::Connection::Client(conn)).unwrap();
        tls.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        proto::send(&mut tls, "<idn_address/>").unwrap();
        let said = heard(&mut tls);
        assert_eq!(said.name, "idn_address_result");
        let want = if by_gateway { REACHED } else { here };
        assert_eq!(said.attr("at"), Some(want.to_string().as_str()));
        let also: Vec<_> = said
            .children_named("also")
            .filter_map(|x| x.attr("at"))
            .collect();
        assert_eq!(also, ["198.51.100.4:15959"]);
        t.join().unwrap();
    }
}
