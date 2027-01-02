//! Joining a site with a typed code (§E.10.10): the join modes, single use, wrong tries
//! and burning, expiry, codes kept across a restart, and a rogue authority.

use crate::common::{Site, device_config, open_site, site, wait_event, wait_state};
use idn_authority::{Authority, AuthorityConfig, AuthorityEvent};
use idn_common::testing::{TempDir, wait_for};
use idn_open_protocol::discovery::DiscoveryServer;
use idn_open_protocol::trust::{CODE_NOT_TAKEN, Enrollment, JoinMode, TrustState, proto};
use idn_open_protocol::xml::Element;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// A site without a passphrase, joined in `mode`.
fn coded_site(tag: &str, mode: JoinMode) -> Site {
    let s = site(tag, None);
    s.authority.set_join_mode(mode).unwrap();
    s
}

/// [`coded_site`] with its authority's state in `dir`: opened again after a restart.
fn site_in(dir: &Path, mode: JoinMode) -> (Authority, DiscoveryServer, String) {
    let s = open_site(dir, None);
    s.0.set_join_mode(mode).unwrap();
    s
}

/// A device as the IDN Node runs it, its state in `dir`: its person confirms comparison
/// codes (a typed code needs no such step).
fn device(server: &str, dir: &Path, name: &str) -> Arc<Enrollment> {
    Enrollment::start_confirming(device_config(server, &dir.join(name), name, None), None).unwrap()
}

/// Waits until the device has heard the site's join mode (its first hello).
fn knows_mode(e: &Enrollment) {
    wait_for("the site's join mode", Duration::from_secs(10), || {
        e.site_join_mode().is_some()
    });
}

fn enrolled(s: &TrustState) -> bool {
    matches!(s, TrustState::Enrolled { connected: true })
}

#[test]
fn code_or_approval_a_good_code_joins_at_once_and_none_waits_for_approval() {
    let site = coded_site("jc-or", JoinMode::CodeOrApproval);
    let (a, server) = (&site.authority, &site.server);
    // No pairing window open, no approval: the code alone.
    let c = a.issue_join_code("op").unwrap();
    assert_eq!(c.code.len(), 6);
    let d = device(server, &site.dir, "OR-A (App)");
    knows_mode(&d);
    assert_eq!(d.site_join_mode(), Some(JoinMode::CodeOrApproval));
    // Typed as people see it, with the space.
    let shown = format!("{} {}", &c.code[..3], &c.code[3..]);
    d.join_with_code(&shown).unwrap();
    let st = wait_state(&d, 15, enrolled);
    assert!(enrolled(&st), "{st:?}");
    assert!(
        wait_event(
            a,
            5,
            |e| matches!(e, AuthorityEvent::CodeUsed { id, .. } if *id == c.id)
        )
        .is_some()
    );
    assert!(a.join_codes().is_empty(), "used once, gone");

    // Without a code: the comparison code and approval, as before.
    let b = device(server, &site.dir, "OR-B (App)");
    let st = wait_state(&b, 10, |s| matches!(s, TrustState::WaitingForPairing));
    assert_eq!(st, TrustState::WaitingForPairing);
    a.open_pairing(Duration::from_secs(60));
    b.retry_now();
    let st = wait_state(&b, 10, |s| matches!(s, TrustState::Pending { .. }));
    let TrustState::Pending { code } = st else {
        panic!("{st:?}")
    };
    let req = a
        .pending()
        .into_iter()
        .find(|r| r.name == "OR-B (App)")
        .unwrap();
    assert_eq!(req.code, code);
    assert!(!req.by_code);
}

/// A code typed for a site that takes none: said so, with nobody there asked for approval,
/// then or later by itself. Asked again without the code, it waits for approval.
#[test]
fn a_code_for_a_site_that_takes_none_never_becomes_an_approval() {
    let site = coded_site("jc-none", JoinMode::Approval);
    let (a, server) = (&site.authority, &site.server);
    let not_taken = TrustState::Error(CODE_NOT_TAKEN.into());
    // Typed while it waits for the pairing window.
    let waits = device(server, &site.dir, "NONE-A (App)");
    let st = wait_state(&waits, 10, |s| matches!(s, TrustState::WaitingForPairing));
    assert_eq!(st, TrustState::WaitingForPairing);
    waits.join_with_code("482913").unwrap();
    let st = wait_state(&waits, 10, |s| matches!(s, TrustState::Error(_)));
    assert_eq!(st, not_taken);
    // Started with the code, the window open.
    a.open_pairing(Duration::from_secs(60));
    let cfg = device_config(server, &site.dir.join("NONE-B"), "NONE-B (App)", None);
    let starts = Enrollment::start_with_code(cfg, "482 913").unwrap();
    let st = wait_state(&starts, 10, |s| matches!(s, TrustState::Error(_)));
    assert_eq!(st, not_taken);
    // (Longer than the wait after any other error.)
    std::thread::sleep(Duration::from_secs(6));
    assert!(a.pending().is_empty(), "nobody is asked");
    assert_eq!(
        (waits.state(), starts.state()),
        (not_taken.clone(), not_taken)
    );
    // On purpose: without the code.
    starts.retry_now();
    let st = wait_state(&starts, 10, |s| matches!(s, TrustState::Pending { .. }));
    assert!(matches!(st, TrustState::Pending { .. }), "{st:?}");
    assert!(a.pending().iter().any(|r| r.name == "NONE-B (App)"));
}

/// A device started without a code asks a site that takes none for approval.
#[test]
fn a_join_without_a_code_asks_for_approval() {
    let site = coded_site("jc-codeless", JoinMode::Approval);
    site.authority.open_pairing(Duration::from_secs(60));
    let d = device(&site.server, &site.dir, "PLAIN (App)");
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::Pending { .. }));
    assert!(matches!(st, TrustState::Pending { .. }), "{st:?}");
    assert!(
        site.authority
            .pending()
            .iter()
            .any(|r| r.name == "PLAIN (App)")
    );
}

/// An authority that says it takes codes and then answers a join with one as if it had none
/// gets no nonce for an approval: the join ends as at a site that takes no codes.
#[test]
fn a_join_with_a_code_is_not_turned_into_an_approval() {
    let dir = TempDir::new("jc-turned");
    let throwaway = Authority::open(AuthorityConfig {
        state_dir: dir.join("fake-ca-turned"),
        passphrase: None,
    })
    .unwrap();
    let ca = proto::b64(&throwaway.ca_der());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = l.local_addr().unwrap().to_string();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        proto::recv(&mut s).unwrap().expect("the hello");
        let ok = format!(r#"<idn_trust_ok version="2" ca="{ca}" join="code_or_approval"/>"#);
        proto::send(&mut s, &ok).unwrap();
        let join = proto::recv(&mut s).unwrap().expect("the join");
        assert!(join.attr("pake").is_some(), "with the code");
        let c = proto::b64(&proto::commit(&[7u8; 32]));
        proto::send(&mut s, &format!(r#"<idn_commit c="{c}"/>"#)).unwrap();
        proto::recv(&mut s).ok().flatten().map(|m| m.name)
    });
    let cfg = device_config(&server, &dir.join("TURNED"), "TURNED (App)", None);
    let d = Enrollment::start_with_code(cfg, "482913").unwrap();
    assert_eq!(t.join().unwrap(), None, "the device closed");
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::Error(_)));
    assert_eq!(st, TrustState::Error(CODE_NOT_TAKEN.into()));
}

#[test]
fn code_and_approval_needs_both() {
    let site = coded_site("jc-and", JoinMode::CodeAndApproval);
    let (a, server) = (&site.authority, &site.server);
    // No code: told so (even with the window open).
    a.open_pairing(Duration::from_secs(60));
    let d = device(server, &site.dir, "AND (App)");
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::CodeNeeded));
    assert_eq!(st, TrustState::CodeNeeded);
    a.close_pairing();
    // A good code, then an operator's approval (no window needed).
    let c = a.issue_join_code("op").unwrap();
    d.join_with_code(&c.code).unwrap();
    let st = wait_state(&d, 15, |s| matches!(s, TrustState::CodeAccepted));
    assert_eq!(st, TrustState::CodeAccepted);
    let Some(AuthorityEvent::JoinRequested(req)) = wait_event(
        a,
        5,
        |e| matches!(e, AuthorityEvent::JoinRequested(r) if r.name == "AND (App)"),
    ) else {
        panic!("no request")
    };
    assert!(req.by_code);
    assert!(req.code.is_empty());
    std::thread::sleep(Duration::from_millis(500));
    assert!(!enrolled(&d.state()), "not before approval");
    // Approved under the operator's name: the certificate,
    // the authority's record and the device all carry it.
    a.approve(req.id, Some("Booth")).unwrap();
    let st = wait_state(&d, 15, enrolled);
    assert!(enrolled(&st), "{st:?}");
    assert_eq!(d.name_in_site().as_deref(), Some("Booth"));
    let rec = a
        .devices()
        .into_iter()
        .find(|r| r.fingerprint == d.fingerprint());
    assert_eq!(rec.map(|r| r.name).as_deref(), Some("Booth"));
}

#[test]
fn wrong_codes_count_and_burn_after_five() {
    let site = coded_site("jc-wrong", JoinMode::CodeOrApproval);
    let (a, server) = (&site.authority, &site.server);
    let c = a.issue_join_code("op").unwrap();
    let wrong = format!("{:06}", (c.code.parse::<u32>().unwrap() + 1) % 1_000_000);
    let d = device(server, &site.dir, "WRONG (App)");
    knows_mode(&d);
    for left in (0..5u32).rev() {
        d.join_with_code(&wrong).unwrap();
        let st = wait_state(&d, 15, |s| matches!(s, TrustState::WrongCode { .. }));
        assert_eq!(st, TrustState::WrongCode { left }, "try {}", 5 - left);
        assert!(
            wait_event(
                a,
                5,
                |e| matches!(e, AuthorityEvent::CodeWrong { left: l, .. } if *l == left)
            )
            .is_some()
        );
    }
    assert!(
        wait_event(
            a,
            5,
            |e| matches!(e, AuthorityEvent::CodeBurned { id, replaced: false } if *id == c.id)
        )
        .is_some()
    );
    assert!(a.join_codes().is_empty());
    // Burned: the right code no longer joins.
    d.join_with_code(&c.code).unwrap();
    let st = wait_state(&d, 15, |s| matches!(s, TrustState::CodeExpired));
    assert_eq!(st, TrustState::CodeExpired);
    assert!(!enrolled(&d.state()));
}

#[test]
fn a_code_is_single_use() {
    let site = coded_site("jc-once", JoinMode::CodeOrApproval);
    let (a, server) = (&site.authority, &site.server);
    let c = a.issue_join_code("op").unwrap();
    let first = device(server, &site.dir, "ONCE-1 (App)");
    knows_mode(&first);
    first.join_with_code(&c.code).unwrap();
    assert!(enrolled(&wait_state(&first, 15, enrolled)));
    let second = device(server, &site.dir, "ONCE-2 (App)");
    knows_mode(&second);
    second.join_with_code(&c.code).unwrap();
    let st = wait_state(&second, 15, |s| matches!(s, TrustState::CodeExpired));
    assert_eq!(st, TrustState::CodeExpired);
    assert_eq!(a.devices().len(), 1);
}

#[test]
fn codes_survive_a_restart_and_expire() {
    let t = TempDir::new("jc-restart");
    let dir = t.join("restart");
    let c = {
        let (a, ds, _) = site_in(&dir, JoinMode::CodeOrApproval);
        let c = a.issue_join_code("op").unwrap();
        drop(ds);
        c
    };
    // Opened again: the code waits still, the mode too.
    let (a, _ds, server) = site_in(&dir, JoinMode::CodeOrApproval);
    let listed = a.join_codes();
    assert_eq!(listed.len(), 1);
    assert_eq!((listed[0].id, listed[0].expires), (c.id, c.expires));
    let d = device(&server, &t, "RESTART (App)");
    knows_mode(&d);
    d.join_with_code(&c.code).unwrap();
    assert!(enrolled(&wait_state(&d, 15, enrolled)));

    // A code whose 10 minutes are over (its file says so): refused as expired.
    let dir2 = t.join("expired");
    {
        let (a, ds, _) = site_in(&dir2, JoinMode::CodeOrApproval);
        a.issue_join_code("op").unwrap();
        drop(ds);
    }
    let f = dir2.join("join_codes.tsv");
    let tsv = std::fs::read_to_string(&f).unwrap();
    let mut cols: Vec<&str> = tsv.trim_end().split('\t').collect();
    let past = (idn_common::epoch::secs() - 1).to_string();
    cols[2] = &past;
    std::fs::write(&f, cols.join("\t") + "\n").unwrap();
    let code = String::from_utf8(idn_common::hex::unhex(cols[1]).unwrap()).unwrap();
    let (a2, _ds2, server2) = site_in(&dir2, JoinMode::CodeOrApproval);
    assert!(a2.join_codes().is_empty());
    let d2 = device(&server2, &t, "LATE (App)");
    knows_mode(&d2);
    d2.join_with_code(&code).unwrap();
    let st = wait_state(&d2, 15, |s| matches!(s, TrustState::CodeExpired));
    assert_eq!(st, TrustState::CodeExpired);
}

#[test]
fn a_site_in_approval_mode_takes_no_codes() {
    let site = coded_site("jc-approval", JoinMode::Approval);
    let (a, server) = (&site.authority, &site.server);
    let c = a.issue_join_code("op").unwrap();
    a.open_pairing(Duration::from_secs(60));
    let d = device(server, &site.dir, "APPROVAL (App)");
    knows_mode(&d);
    assert_eq!(d.site_join_mode(), Some(JoinMode::Approval));
    d.join_with_code(&c.code).unwrap();
    // The usual join: a comparison code to approve; the issued code untouched.
    let st = wait_state(&d, 15, |s| matches!(s, TrustState::Pending { .. }));
    assert!(matches!(st, TrustState::Pending { .. }), "{st:?}");
    assert_eq!(a.join_codes().len(), 1);
    assert_eq!(a.join_codes()[0].tries_left, 5);
}

/// A rogue authority (its own CA, its own code) the device was pointed at: the code from
/// the real site matches none of its runs, so the device sends no confirmation, pins
/// nothing, and the rogue learns only that its guess was wrong.
#[test]
fn a_rogue_authority_cannot_complete_a_code_join() {
    let real = coded_site("jc-real", JoinMode::CodeOrApproval);
    let rogue = coded_site("jc-rogue", JoinMode::CodeOrApproval);
    let good = real.authority.issue_join_code("op").unwrap();
    rogue.authority.issue_join_code("attacker").unwrap(); // its own guess
    let name = "VICTIM (App)";
    let d = device(&rogue.server, &rogue.dir, name);
    knows_mode(&d);
    d.join_with_code(&good.code).unwrap();
    let st = wait_state(&d, 15, |s| {
        matches!(
            s,
            TrustState::WrongCode { .. } | TrustState::Enrolled { .. }
        )
    });
    assert!(matches!(st, TrustState::WrongCode { .. }), "{st:?}");
    assert!(d.creds().is_none());
    assert!(
        !rogue.dir.join(name).join("ca.crt").exists(),
        "no CA pinned"
    );
}

/// A fake authority speaking the wire protocol (its CA made in `dir`): what the device
/// sends back.
fn fake_authority(dir: &Path, runs: usize) -> (String, std::thread::JoinHandle<Option<String>>) {
    let throwaway = Authority::open(AuthorityConfig {
        state_dir: dir.join(format!("fake-ca-{runs}")),
        passphrase: None,
    })
    .unwrap();
    let ca = idn_open_protocol::trust::proto::b64(&throwaway.ca_der());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = l.local_addr().unwrap().to_string();
    let t = std::thread::spawn(move || {
        let read_msg = |s: &mut std::net::TcpStream| -> Option<String> {
            let mut out = Vec::new();
            let mut b = [0u8; 1];
            loop {
                if s.read(&mut b).ok()? == 0 {
                    return None;
                }
                if b[0] == 0 {
                    return String::from_utf8(out).ok();
                }
                out.push(b[0]);
            }
        };
        // Each try of the device's: joins without a code are told to wait.
        loop {
            let (mut s, _) = l.accept().ok()?;
            s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
            let hello = read_msg(&mut s)?;
            assert!(hello.contains(r#"version="2""#), "{hello}");
            s.write_all(
                format!(r#"<idn_trust_ok version="2" ca="{ca}" join="code_or_approval"/>"#)
                    .as_bytes(),
            )
            .ok()?;
            s.write_all(&[0]).ok()?;
            let join = read_msg(&mut s)?;
            if !join.contains("pake=") {
                s.write_all(b"<idn_join_status state=\"closed\"/>\0").ok()?;
                continue;
            }
            // Runs with random messages (a rogue guessing): never the device's code.
            let mut ch = String::from(
                r#"<idn_code_challenge na="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=">"#,
            );
            for _ in 0..runs {
                let mut y = vec![0x42u8];
                y.extend(idn_open_protocol::random::secure_random::<32>());
                ch += &format!(
                    r#"<run y="{}" confirm="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="/>"#,
                    idn_open_protocol::trust::proto::b64(&y)
                );
            }
            ch += "</idn_code_challenge>";
            s.write_all(ch.as_bytes()).ok()?;
            s.write_all(&[0]).ok()?;
            return read_msg(&mut s);
        }
    });
    (server, t)
}

#[test]
fn the_device_confirms_nothing_to_wrong_runs_and_refuses_too_many() {
    let dir = TempDir::new("jc-fake");
    // One wrong run: an empty confirmation, nothing usable.
    let (server, t) = fake_authority(&dir, 1);
    let d = device(&server, &dir, "FAKE-1 (App)");
    knows_mode(&d);
    d.join_with_code("123456").unwrap();
    let reply = t.join().unwrap().unwrap_or_default();
    assert!(reply.starts_with("<idn_code_confirm"), "{reply}");
    assert!(!reply.contains("confirm="), "{reply}");
    drop(d);
    // Five runs (more than a site holds codes: five guesses at once): refused, nothing
    // sent back.
    let (server, t) = fake_authority(&dir, 5);
    let d = device(&server, &dir, "FAKE-5 (App)");
    knows_mode(&d);
    d.join_with_code("123456").unwrap();
    assert_eq!(t.join().unwrap(), None);
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::Error(_)));
    assert!(
        matches!(&st, TrustState::Error(x) if x.contains("too many runs")),
        "{st:?}"
    );
}

/// An authority that commits a second time in one join (each commitment gives a new
/// comparison code: it would try codes until one matched a real authority's) is refused
/// at the second: no second nonce goes out, and the join ends as an error.
#[test]
fn a_second_commitment_in_one_join_is_refused() {
    use idn_open_protocol::trust::proto::{b64, commit};
    let dir = TempDir::new("jc-commit-twice");
    let throwaway = Authority::open(AuthorityConfig {
        state_dir: dir.join("fake-ca-commit"),
        passphrase: None,
    })
    .unwrap();
    let ca = b64(&throwaway.ca_der());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = l.local_addr().unwrap().to_string();
    // What the device sent after the second commitment (`None`: it closed, sending nothing).
    let t = std::thread::spawn(move || -> Option<Option<String>> {
        let read_msg = |s: &mut std::net::TcpStream| -> Option<String> {
            let mut out = Vec::new();
            let mut b = [0u8; 1];
            loop {
                if s.read(&mut b).ok()? == 0 {
                    return None;
                }
                if b[0] == 0 {
                    return String::from_utf8(out).ok();
                }
                out.push(b[0]);
            }
        };
        let send = |s: &mut std::net::TcpStream, m: &str| -> Option<()> {
            s.write_all(m.as_bytes()).ok()?;
            s.write_all(&[0]).ok()
        };
        let (mut s, _) = l.accept().ok()?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
        read_msg(&mut s)?; // the hello
        send(
            &mut s,
            &format!(r#"<idn_trust_ok version="2" ca="{ca}" join="approval"/>"#),
        )?;
        read_msg(&mut s)?; // the join
        // The first round, done honestly: a commitment, the device's nonce, the reveal.
        let na = [7u8; 32];
        send(
            &mut s,
            &format!(r#"<idn_commit c="{}"/>"#, b64(&commit(&na))),
        )?;
        let nonce = read_msg(&mut s)?;
        assert!(nonce.starts_with("<idn_nonce"), "{nonce}");
        send(&mut s, &format!(r#"<idn_reveal n="{}"/>"#, b64(&na)))?;
        // A second commitment: another try at the code.
        let nb = [8u8; 32];
        send(
            &mut s,
            &format!(r#"<idn_commit c="{}"/>"#, b64(&commit(&nb))),
        )?;
        Some(read_msg(&mut s))
    });
    // (The device joins by itself once started.)
    let d = device(&server, &dir, "TWICE (App)");
    assert_eq!(
        t.join().unwrap(),
        Some(None),
        "no second nonce: the device closed"
    );
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::Error(_)));
    assert!(
        matches!(&st, TrustState::Error(x) if x.contains("second commitment")),
        "{st:?}"
    );
}

/// A fake authority that serves join after join, counting them (all, and those with a
/// typed code): with `limited` each is answered "too many wrong codes" with a wait no
/// clock can add; else one with a code gets a challenge with a wrong run, its
/// confirmation is read and the connection closed (a rogue guessing at the code).
fn fake_authority_for_good(
    dir: &Path,
    limited: bool,
) -> (
    String,
    Arc<std::sync::atomic::AtomicUsize>,
    Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let throwaway = Authority::open(AuthorityConfig {
        state_dir: dir.join("fake-ca-for-good"),
        passphrase: None,
    })
    .unwrap();
    let ca = idn_open_protocol::trust::proto::b64(&throwaway.ca_der());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = l.local_addr().unwrap().to_string();
    let (joins, coded) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (j, c) = (joins.clone(), coded.clone());
    std::thread::spawn(move || {
        let read_msg = |s: &mut std::net::TcpStream| -> Option<String> {
            let mut out = Vec::new();
            let mut b = [0u8; 1];
            loop {
                if s.read(&mut b).ok()? == 0 {
                    return None;
                }
                if b[0] == 0 {
                    return String::from_utf8(out).ok();
                }
                out.push(b[0]);
            }
        };
        let one = |s: &mut std::net::TcpStream| -> Option<()> {
            s.set_read_timeout(Some(Duration::from_secs(10))).ok()?;
            read_msg(s)?;
            s.write_all(
                format!(r#"<idn_trust_ok version="2" ca="{ca}" join="code_or_approval"/>"#)
                    .as_bytes(),
            )
            .ok()?;
            s.write_all(&[0]).ok()?;
            let join = read_msg(s)?;
            j.fetch_add(1, Ordering::SeqCst);
            if limited {
                s.write_all(
                    b"<idn_join_status state=\"code_limited\" retry=\"18446744073709551615\"/>\0",
                )
                .ok()?;
                return Some(());
            }
            if !join.contains("pake=") {
                s.write_all(b"<idn_join_status state=\"closed\"/>\0").ok()?;
                return Some(());
            }
            c.fetch_add(1, Ordering::SeqCst);
            let mut y = vec![0x42u8];
            y.extend(idn_open_protocol::random::secure_random::<32>());
            let ch = format!(
                r#"<idn_code_challenge na="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="><run y="{}" confirm="AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="/></idn_code_challenge>"#,
                idn_open_protocol::trust::proto::b64(&y)
            );
            s.write_all(ch.as_bytes()).ok()?;
            s.write_all(&[0]).ok()?;
            read_msg(s)?;
            Some(())
        };
        while let Ok((mut s, _)) = l.accept() {
            let _ = one(&mut s);
        }
    });
    (server, joins, coded)
}

/// An authority that ends each join after the device answered its code challenge gets
/// the typed code tried once: the joins after it carry no code, until the person types
/// one again.
#[test]
fn a_code_is_tried_once_however_the_join_ends() {
    use std::sync::atomic::Ordering;
    let dir = TempDir::new("jc-guess");
    let (server, joins, coded) = fake_authority_for_good(&dir, false);
    let d = device(&server, &dir, "GUESSED (App)");
    knows_mode(&d);
    d.join_with_code("123456").unwrap();
    wait_for("the code tried", Duration::from_secs(10), || {
        coded.load(Ordering::SeqCst) == 1
    });
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::Error(_)));
    assert!(
        matches!(&st, TrustState::Error(x) if x.contains("type the code again")),
        "{st:?}"
    );
    // The tries after it (every 5 s) come without the code.
    let before = joins.load(Ordering::SeqCst);
    wait_for("a later join", Duration::from_secs(20), || {
        joins.load(Ordering::SeqCst) >= before + 2
    });
    assert_eq!(coded.load(Ordering::SeqCst), 1);
    assert!(d.creds().is_none());
}

/// "Too many wrong codes" with a wait no clock can add doesn't stop the device's trust
/// thread: asked again, it joins again.
#[test]
fn a_huge_wait_from_the_authority_does_not_stop_the_device() {
    use std::sync::atomic::Ordering;
    let dir = TempDir::new("jc-huge-wait");
    let (server, joins, _) = fake_authority_for_good(&dir, true);
    let d = device(&server, &dir, "WAITS (App)");
    let st = wait_state(&d, 10, |s| matches!(s, TrustState::Error(_)));
    assert!(
        matches!(&st, TrustState::Error(x) if x.contains("wait 1440 minutes")),
        "{st:?}"
    );
    let before = joins.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(300));
    d.retry_now();
    wait_for("a join after Try again", Duration::from_secs(10), || {
        joins.load(Ordering::SeqCst) > before
    });
}

/// A membership held from its files alone (a machine joined over the link) takes a
/// revocation list naming it as the end of its membership, read again while it runs or
/// found at its start.
#[test]
fn a_files_only_member_revoked_by_its_folders_list_is_revoked() {
    let s = site("jc-files-revoked", Some("the site's passphrase"));
    // (Both joined first: a revocation ends the joins by passphrase.)
    let joined = [("LINKED-A (App)", true), ("LINKED-B (App)", false)]
        .map(|(name, running)| (name, running, s.member(name).fingerprint()));
    for (name, running, fp) in joined {
        let dir = s.dir.join(name);
        let files_only = || Enrollment::start(device_config("", &dir, name, None)).unwrap();
        let mut d = running.then(files_only);
        if let Some(d) = &d {
            assert_eq!(d.state(), TrustState::Enrolled { connected: false });
        }
        s.authority.revoke(&fp).unwrap();
        std::fs::write(dir.join("crl.der"), s.authority.crl_der()).unwrap();
        match &d {
            Some(d) => d.reload_crl(),
            None => d = Some(files_only()),
        }
        let d = d.unwrap();
        assert_eq!(d.state(), TrustState::Revoked, "{name}");
        assert!(d.creds().is_none());
    }
}

/// What a device joining a scripted authority ends with as its error. `script` plays the
/// authority from the join (given) on, with a CA of its own; the device pins nothing.
fn refusal(
    tag: &str,
    passphrase: Option<&str>,
    script: impl FnOnce(&mut std::net::TcpStream, &Element, &Authority) + Send + 'static,
) -> String {
    let dir = TempDir::new(tag);
    let fake = Authority::open(AuthorityConfig {
        state_dir: dir.join("fake"),
        passphrase: None,
    })
    .unwrap();
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let server = l.local_addr().unwrap().to_string();
    let t = std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        next(&mut s); // the hello
        let ok = Element::new("idn_trust_ok")
            .with_attr("version", "2")
            .with_attr("ca", &proto::b64(&fake.ca_der()))
            .with_attr("join", "approval");
        proto::send(&mut s, &ok.to_xml()).unwrap();
        let join = next(&mut s);
        script(&mut s, &join, &fake);
        // Until the device closes.
        while matches!(s.read(&mut [0u8; 256]), Ok(n) if n > 0) {}
    });
    // (Without a person at it: nothing but the checks keeps it from joining.)
    let state = dir.join("device");
    let d = Enrollment::start(device_config(&server, &state, "ROGUE (App)", passphrase)).unwrap();
    let st = wait_state(&d, 20, |s| {
        matches!(s, TrustState::Error(_) | TrustState::Enrolled { .. })
    });
    assert!(!state.join("ca.crt").exists(), "a CA pinned: {st:?}");
    assert!(!state.join("device.crt").exists(), "{st:?}");
    t.join().unwrap();
    match st {
        TrustState::Error(e) => e,
        st => panic!("not refused: {st:?}"),
    }
}

fn next(s: &mut std::net::TcpStream) -> Element {
    proto::recv_into(s, &mut Vec::new(), proto::MAX_PLAIN)
        .unwrap()
        .expect("open")
}

/// The comparison exchange up to the reveal of `reveal`, committed to as `na`.
fn compare(s: &mut std::net::TcpStream, na: [u8; 32], reveal: [u8; 32]) {
    let c = Element::new("idn_commit").with_attr("c", &proto::b64(&proto::commit(&na)));
    proto::send(s, &c.to_xml()).unwrap();
    assert_eq!(next(s).name, "idn_nonce");
    let r = Element::new("idn_reveal").with_attr("n", &proto::b64(&reveal));
    // (Refused at once by the device: it may have closed.)
    let _ = proto::send(s, &r.to_xml());
}

fn status(state: &str) -> Element {
    Element::new("idn_join_status").with_attr("state", state)
}

/// A certificate message for the device key `spki`, issued by `fake`.
fn cert_for(fake: &Authority, spki: &[u8]) -> String {
    let (cert, _) = fake.enrol_approved(spki, "ROGUE (App)", "app").unwrap();
    Element::new("idn_cert")
        .with_attr("cert", &proto::b64(&cert))
        .to_xml()
}

/// The device's key, from its join.
fn key_in(join: &Element) -> Vec<u8> {
    join.attr("key").and_then(proto::unb64).unwrap()
}

/// An authority that opens its commitment with another nonce, chosen once it has the
/// device's, could make the codes match.
#[test]
fn a_reveal_that_isnt_the_committed_nonce_ends_the_join() {
    let e = refusal("jc-reveal", None, |s, join, fake| {
        compare(s, [7; 32], [8; 32]);
        let _ = proto::send(s, &status("pending").to_xml());
        let _ = proto::send(s, &status("approved").to_xml());
        let _ = proto::send(s, &cert_for(fake, &key_in(join)));
    });
    assert!(e.contains("does not match its commitment"), "{e}");
}

/// "Approved" at once, with nothing that proves the site: anyone who answers at the
/// Discovery Server's address could say so.
#[test]
fn an_approval_that_proves_nothing_ends_the_join() {
    for passphrase in [None, Some("St Mark's AV team")] {
        let e = refusal("jc-bare", passphrase, |s, join, fake| {
            let _ = proto::send(s, &status("approved").to_xml());
            let _ = proto::send(s, &cert_for(fake, &key_in(join)));
        });
        assert!(e.contains("without a code or passphrase proof"), "{e}");
    }
}

/// An authority that doesn't know the passphrase is not trusted for saying it does.
#[test]
fn an_authority_with_a_wrong_passphrase_proof_is_not_trusted() {
    let e = refusal("jc-proof", Some("St Mark's AV team"), |s, join, fake| {
        let ok = status("approved").with_attr("psk_mac", &proto::b64(&[0u8; 32]));
        let _ = proto::send(s, &ok.to_xml());
        let _ = proto::send(s, &cert_for(fake, &key_in(join)));
    });
    assert!(e.contains("passphrase proof is wrong"), "{e}");
}

/// A certificate sent before anything was compared or proven.
#[test]
fn a_certificate_before_the_approval_ends_the_join() {
    let e = refusal("jc-early", None, |s, join, fake| {
        let _ = proto::send(s, &cert_for(fake, &key_in(join)));
    });
    assert!(e.contains("certificate before approval"), "{e}");
}

/// A certificate for another machine's key, after an approval as it should be.
#[test]
fn a_certificate_for_another_key_ends_the_join() {
    let e = refusal("jc-other-key", None, |s, _, fake| {
        compare(s, [7; 32], [7; 32]);
        let other = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        proto::send(s, &status("pending").to_xml()).unwrap();
        proto::send(s, &status("approved").to_xml()).unwrap();
        let _ = proto::send(s, &cert_for(fake, &other.spki()));
    });
    assert!(e.contains("not for this device"), "{e}");
}
