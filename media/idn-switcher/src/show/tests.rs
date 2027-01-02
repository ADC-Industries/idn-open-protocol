/// A desk's snapshot by OSC to an IPv6 address goes out (it was sent from an IPv4
/// socket, which can't send there).
#[test]
fn a_desk_snapshot_goes_to_an_ipv6_osc_address() {
    let Ok(desk) = std::net::UdpSocket::bind("[::1]:0") else {
        idn_common::testing::skip("network", "no IPv6 loopback");
        return;
    };
    desk.set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let port = desk.local_addr().unwrap().port();
    super::run_external(
        &super::Action::Mixer {
            desk: String::new(),
            url: format!("osc://[::1]:{port}"),
            snapshot: "Sermon".into(),
        },
        false,
    )
    .unwrap();
    let mut buf = [0u8; 256];
    let (n, _) = desk.recv_from(&mut buf).unwrap();
    assert!(buf[..n].starts_with(b"/snapshot/recall"));
}

/// Cues added, removed and moved: the current and next stay on their cues.
#[test]
fn a_rearranged_show_keeps_its_places() {
    let cue = |n: &str| super::Cue {
        name: n.into(),
        kind: "item".into(),
        ..Default::default()
    };
    let show = |names: &[&str]| super::Show {
        cues: names.iter().map(|n| cue(n)).collect(),
        ..Default::default()
    };
    let mut r = super::Runner::new(show(&["a", "b", "c", "d"]));
    r.fire(1); // b current, c next
    // A cue put first: b and c move down one.
    r.rearrange(
        show(&["x", "a", "b", "c", "d"]),
        &[None, Some(0), Some(1), Some(2), Some(3)],
    );
    assert_eq!((r.current.map(|c| c.0), r.next), (Some(2), Some(3)));
    // The next (c) removed: d (now at 3) stands by.
    r.rearrange(
        show(&["x", "a", "b", "d"]),
        &[Some(0), Some(1), Some(2), Some(4)],
    );
    assert_eq!((r.current.map(|c| c.0), r.next), (Some(2), Some(3)));
    // d moved first: it is still the next.
    r.rearrange(
        show(&["d", "x", "a", "b"]),
        &[Some(3), Some(0), Some(1), Some(2)],
    );
    assert_eq!((r.current.map(|c| c.0), r.next), (Some(3), Some(0)));
}

/// A show's version follows its content, and the runner's is always its show's.
#[test]
fn the_shows_version_follows_its_content() {
    let mut s = super::Show::default();
    let a = s.version();
    s.name = "Sunday".into();
    assert_ne!(a, s.version());
    assert!(s.version() < 1 << 53);
    let mut r = super::Runner::new(super::Show::default());
    assert_eq!(r.version(), a);
    r.rename("Sunday".into());
    assert_eq!(r.version(), s.version());
    s.source = "A plan".into();
    r.replace(s.clone());
    assert_eq!(r.version(), s.version());
    s.cues.push(super::Cue::default());
    r.rearrange(s.clone(), &[None]);
    assert_eq!(r.version(), s.version());
    // (Firing a cue is no edit.)
    r.fire(0);
    assert_eq!(r.version(), s.version());
}

/// One action this build can't read costs that action, not the show.
#[test]
fn a_saved_show_keeps_everything_but_the_action_it_cant_read() {
    let saved = serde_json::json!({"name": "Sunday", "cues": [
        {"name": "Welcome", "actions": [
            {"do": "switcher", "command": "cut"},
            {"do": "nonsense"},
            {"do": "osc", "to": "10.0.0.9:8000", "path": "/lights", "args": [1]},
        ]},
        {"name": "Song", "actions": [{"do": "switcher", "command": "auto"}]},
    ]});
    let (show, notes) = Show::from_saved(&saved);
    assert_eq!(show.name, "Sunday");
    assert_eq!(show.cues.len(), 2);
    assert_eq!(show.cues[0].actions.len(), 2);
    assert_eq!(show.cues[1].actions.len(), 1);
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].starts_with("cue 1: no action \"nonsense\""),
        "{notes:?}"
    );
    // Nothing wrong: no notes.
    assert!(Show::from_saved(&show.to_json()).1.is_empty());
}

/// A show saved with `mqtt` or `voice` actions (the switcher has no MQTT): loaded
/// without them, each named.
#[test]
fn mqtt_and_voice_actions_are_left_out() {
    let saved = serde_json::json!({"name": "Sunday", "cues": [
        {"name": "Welcome", "actions": [
            {"do": "switcher", "command": "cut"},
            {"do": "mqtt", "topic": "church/lights", "payload": "1"},
            {"do": "voice", "channel": "Stage", "text": "Go"},
        ]},
    ]});
    let (show, notes) = Show::from_saved(&saved);
    assert_eq!(show.cues[0].actions.len(), 1);
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].contains("no action \"mqtt\""), "{notes:?}");
    assert!(notes[1].contains("no action \"voice\""), "{notes:?}");
}

use super::*;

fn cue(name: &str, kind: &str) -> Cue {
    Cue {
        name: name.into(),
        kind: kind.into(),
        ..Default::default()
    }
}

#[test]
fn go_passes_over_headers_back_and_standby() {
    let show = Show {
        cues: vec![
            cue("Pre-service", "header"),
            cue("Welcome", "item"),
            cue("Worship", "header"),
            cue("Song 1", "song"),
            cue("Song 2", "song"),
        ],
        ..Default::default()
    };
    let mut r = Runner::new(show);
    assert_eq!(r.next, Some(1));
    assert_eq!(r.go(), Some(1));
    assert_eq!(r.next, Some(3), "the header is passed over");
    assert_eq!(r.go(), Some(3));
    assert_eq!(r.go(), Some(4));
    assert_eq!(r.go(), None, "the end");
    assert_eq!(r.back(), Some(3));
    assert_eq!(r.next, Some(4));
    r.standby(0).unwrap();
    assert_eq!(r.next, Some(1));
    assert!(r.standby(9).is_err());
    // Edited shorter: the places that no longer exist go.
    r.replace(Show {
        cues: vec![cue("Only", "item")],
        ..Default::default()
    });
    assert_eq!((r.current.map(|c| c.0), r.next), (None, Some(0)));
}

#[test]
fn a_cue_follows_on_after_its_time() {
    let mut c = cue("Countdown", "item");
    c.follow = Some(0.05);
    let mut r = Runner::new(Show {
        cues: vec![c, cue("Welcome", "item")],
        ..Default::default()
    });
    r.go();
    assert!(!r.follow_due());
    std::thread::sleep(Duration::from_millis(80));
    assert!(r.follow_due());
    r.go();
    assert!(!r.follow_due(), "the last cue has nothing to follow on to");
}

/// Cues of these names, each with its follow time.
fn following(cues: &[(&str, Option<f64>)]) -> Show {
    let cues = cues.iter().map(|(name, follow)| Cue {
        follow: *follow,
        ..cue(name, "item")
    });
    Show {
        cues: cues.collect(),
        ..Default::default()
    }
}

/// The current cue fired `secs` ago.
fn fired_ago(r: &mut Runner, secs: u64) {
    let (k, _) = r.current.unwrap();
    let at = Instant::now().checked_sub(Duration::from_secs(secs));
    r.current = Some((k, at.expect("a clock older than that")));
}

/// A follow time that passed at the show's end is spent: a cue stood by on, or added, later
/// doesn't fire by itself. The cue fired again, it counts again.
#[test]
fn a_follow_time_passed_at_the_end_is_spent() {
    let show = following(&[("a", None), ("b", Some(5.0))]);
    let mut r = Runner::new(show.clone());
    r.fire(1);
    fired_ago(&mut r, 9);
    r.standby(0).unwrap();
    assert_eq!(r.next, Some(0));
    assert!(!r.follow_due(), "stood by on, not fired");

    let more = following(&[("a", None), ("b", Some(5.0)), ("c", None)]);
    let mut r = Runner::new(show);
    r.fire(1);
    fired_ago(&mut r, 9);
    r.rearrange(more, &[Some(0), Some(1), None]);
    assert_eq!(r.next, Some(2));
    assert!(!r.follow_due(), "added, not fired");
    r.fire(1);
    fired_ago(&mut r, 9);
    assert!(r.follow_due(), "fired again: it follows on");
}

/// A follow time set or changed on the current cue counts while it is ahead, not once past.
#[test]
fn a_follow_time_set_when_past_does_not_count() {
    let with = |f: Option<f64>| following(&[("a", f), ("b", None)]);
    let same = [Some(0), Some(1)];
    for was in [None, Some(60.0)] {
        let mut r = Runner::new(with(was));
        r.go();
        fired_ago(&mut r, 9);
        r.rearrange(with(Some(5.0)), &same);
        assert!(!r.follow_due(), "past as it was set (from {was:?})");
        // (The show set as a whole: the same.)
        r.replace(with(was));
        r.replace(with(Some(5.0)));
        assert!(!r.follow_due(), "past as the show was set (from {was:?})");
        // Another one, still ahead: it counts when it passes.
        r.rearrange(with(Some(20.0)), &same);
        assert!(!r.follow_due());
        fired_ago(&mut r, 21);
        assert!(r.follow_due(), "set while ahead (from {was:?})");
    }
    // An edit of something else as the time has just passed doesn't lose it.
    let mut r = Runner::new(with(Some(5.0)));
    r.go();
    fired_ago(&mut r, 6);
    let mut noted = with(Some(5.0));
    noted.cues[0].notes = "slowly".into();
    r.rearrange(noted, &same);
    assert!(r.follow_due());
}

/// A cue stood by on, or added, before the follow time is the one fired when it passes.
#[test]
fn a_standby_before_the_follow_time_is_fired_at_it() {
    let show = following(&[("a", None), ("b", Some(5.0))]);
    let mut r = Runner::new(show.clone());
    r.fire(1);
    r.standby(0).unwrap();
    assert!(!r.follow_due());
    fired_ago(&mut r, 6);
    assert!(r.follow_due());
    assert_eq!(r.go(), Some(0));

    let more = following(&[("a", None), ("b", Some(5.0)), ("c", None)]);
    let mut r = Runner::new(show);
    r.fire(1);
    r.rearrange(more, &[Some(0), Some(1), None]);
    fired_ago(&mut r, 6);
    assert!(r.follow_due());
    assert_eq!(r.go(), Some(2));
}

#[test]
fn shows_round_trip_and_bad_actions_are_named() {
    let v = json!({"name": "Sunday", "cues": [
            {"name": "Welcome", "length": 120, "actions": [
                {"do": "switcher", "command": "program", "body": {"input": "Cam 1"}},
                {"do": "mixer", "url": "http://127.0.0.1:29214", "snapshot": "Speech"},
                {"do": "http", "url": "http://show.local/api/next", "method": "post"},
                {"do": "osc", "to": "127.0.0.1:9000", "path": "/go", "args": [1, 0.5, "x", true]}]}]});
    let s = Show::from_json(&v).unwrap();
    assert_eq!(s.cues[0].actions.len(), 4);
    assert_eq!(s.cues[0].kind, "item");
    assert!(matches!(&s.cues[0].actions[2], Action::Http { method, .. } if method == "POST"));
    assert_eq!(Show::from_json(&s.to_json()).unwrap(), s);
    let bad = json!({"cues": [{}, {"actions": [{"do": "teleport"}]}]});
    assert!(Show::from_json(&bad).unwrap_err().starts_with("cue 2:"));
    assert!(
        Show::from_json(
            &json!({"cues": [{"actions": [{"do": "osc", "to": "x:1", "path": "go"}]}]})
        )
        .is_err()
    );
    // An http method is one word: no request line of its own smuggled in.
    let http = |m: &str| {
        Action::from_json(&json!({"do": "http", "url": "http://show.local/", "method": m}))
    };
    assert!(matches!(http("patch"), Ok(Action::Http { method, .. }) if method == "PATCH"));
    assert!(http("GET /x HTTP/1.1\r\nHost: a\r\n\r\nPOST").is_err());
    assert!(http("DELETE /").is_err());
}

#[test]
fn a_planning_center_plan_becomes_a_show() {
    // Shaped as Planning Center's API answers (JSON:API).
    let plan = json!({"id": "77", "attributes": {"title": "Hope", "series_title": "Advent", "dates": "November 29, 2026"}});
    let items = json!({"data": [
            {"id": "3", "attributes": {"title": "Amazing Grace", "item_type": "song", "length": 300, "sequence": 3, "description": null}},
            {"id": "1", "attributes": {"title": "Pre-service", "item_type": "header", "length": 0, "sequence": 1}},
            {"id": "2", "attributes": {"title": "Countdown", "item_type": "media", "length": 300, "sequence": 2, "description": "5 min"}},
            {"id": "4", "attributes": {"title": "Sermon", "item_type": "item", "length": 1800, "sequence": 4}}]});
    let s = show_from_plan(&plan, &items);
    assert_eq!(s.name, "Advent · Hope · November 29, 2026");
    let names: Vec<_> = s
        .cues
        .iter()
        .map(|c| (c.name.as_str(), c.kind.as_str(), c.length))
        .collect();
    assert_eq!(
        names,
        vec![
            ("Pre-service", "header", None),
            ("Countdown", "media", Some(300.0)),
            ("Amazing Grace", "song", Some(300.0)),
            ("Sermon", "item", Some(1800.0))
        ]
    );
    assert_eq!(s.cues[1].notes, "5 min");
    assert_eq!(idn_common::text::base64(b"app:secret"), "YXBwOnNlY3JldA==");
    assert_eq!(idn_common::text::base64(b"ab"), "YWI=");
}

/// A desk by name (over IDN) or by address (desks outside a site).
#[test]
fn mixer_actions_by_desk_or_address() {
    let by_name = json!({"do": "mixer", "desk": "FOH (Mixer)", "snapshot": "Sermon"});
    let a = Action::from_json(&by_name).unwrap();
    assert_eq!(a.to_json(), by_name);
    assert!(run_external(&a, false).is_err());
    let by_url = json!({"do": "mixer", "url": "http://10.0.0.5:29214", "snapshot": "Band"});
    assert_eq!(Action::from_json(&by_url).unwrap().to_json(), by_url);
    // The address only: the action's own path is added.
    for bad in [
        "http://127.0.0.1:29214/api/v1/restart?x=",
        "http://10.0.0.5:29214/x",
        "http://u@10.0.0.5",
        "ftp://10.0.0.5",
        "osc://10.0.0.5:10023/x",
    ] {
        let a = json!({"do": "mixer", "url": bad, "snapshot": "Band"});
        assert!(Action::from_json(&a).is_err(), "{bad}");
    }
    let ok = json!({"do": "mixer", "url": "http://[fd00::5]:29214/", "snapshot": "Band"});
    assert!(Action::from_json(&ok).is_ok());
    // A cue can't run an administrator's command.
    for c in [
        "address_whole",
        "destination_save",
        "destination_remove",
        "cue_go",
        "show_set",
        "pco_login",
    ] {
        let a = json!({"do": "switcher", "command": c});
        assert!(Action::from_json(&a).is_err(), "{c}");
    }
    // Nor one there isn't: said as the cue is made, not as it fires.
    let e = Action::from_json(&json!({"do": "switcher", "command": "progam"})).unwrap_err();
    assert!(e.contains("no command"), "{e}");
    let e = Action::from_json(&json!({"do": "mixer", "snapshot": "Band"})).unwrap_err();
    assert!(e.contains("desk"), "{e}");
    let e = Action::from_json(&json!({"do": "mixer", "desk": "FOH (Mixer)"})).unwrap_err();
    assert!(e.contains("snapshot"), "{e}");
}

#[test]
fn osc_and_mixer_actions_reach_the_network() {
    let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let to = rx.local_addr().unwrap().to_string();
    run_external(
        &Action::Mixer {
            desk: String::new(),
            url: format!("osc://{to}"),
            snapshot: "Speech".into(),
        },
        false,
    )
    .unwrap();
    let mut buf = [0u8; 512];
    let (n, _) = rx.recv_from(&mut buf).unwrap();
    let m = idn_open_protocol::osc::decode(&buf[..n]).unwrap();
    assert_eq!(m[0].addr, "/snapshot/recall");
    assert_eq!(
        m[0].args,
        vec![idn_open_protocol::osc::Arg::Str("Speech".into())]
    );
    // A web request to nowhere says where it failed.
    let e = run_external(
        &Action::Http {
            method: "POST".into(),
            url: "http://127.0.0.1:9/x".into(),
            body: String::new(),
        },
        false,
    )
    .unwrap_err();
    assert!(e.starts_with("http://127.0.0.1:9/x"), "{e}");
}

/// A cue's web request to this machine is refused unless allowed (`local_cue_web`),
/// and the refusal is the action's error.
#[test]
fn a_cue_web_request_to_this_machine_needs_local_cue_web() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = hits.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            let Ok(mut c) = c else { break };
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // The whole request (its body after the head), or closing early resets it.
            let mut got = Vec::new();
            let mut b = [0u8; 1024];
            while !got.ends_with(b"{}") {
                match c.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => got.extend_from_slice(&b[..n]),
                }
            }
            let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
        }
    });
    let url = format!("http://127.0.0.1:{port}/next");
    let e = http_action("POST", &url, "{}", false).unwrap_err();
    assert!(e.contains("local_cue_web"), "{e}");
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
    http_action("POST", &url, "{}", true).unwrap();
    assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A cue's OSC message to this machine is refused unless allowed (`local_cue_web`,
/// which covers OSC too), nothing sent; allowed, it arrives.
#[test]
fn a_cue_osc_message_to_this_machine_needs_local_cue_web() {
    let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let to = rx.local_addr().unwrap().to_string();
    let args = [json!(1), json!("go")];
    let e = osc_action(&to, "/next", &args, false).unwrap_err();
    assert!(e.contains("local_cue_web"), "{e}");
    let mut buf = [0u8; 512];
    assert!(rx.recv_from(&mut buf).is_err(), "nothing sent");
    // Also by name, and the unspecified address.
    let port = rx.local_addr().unwrap().port();
    for to in [format!("localhost:{port}"), format!("0.0.0.0:{port}")] {
        let e = osc_action(&to, "/next", &args, false).unwrap_err();
        assert!(e.contains("local_cue_web"), "{e}");
    }
    assert!(rx.recv_from(&mut buf).is_err(), "nothing sent");
    // No port: said.
    let e = osc_action("10.0.0.9", "/next", &args, false).unwrap_err();
    assert!(e.contains("host:port"), "{e}");
    rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    osc_action(&to, "/next", &args, true).unwrap();
    let (n, _) = rx.recv_from(&mut buf).unwrap();
    let m = idn_open_protocol::osc::decode(&buf[..n]).unwrap();
    assert_eq!(m[0].addr, "/next");
}

/// An outside action's error has its address without its secrets, also where the answer
/// quotes it: the error may outlast the cue, and with it what the state hides by.
#[test]
fn an_actions_error_has_no_secret() {
    use std::io::{Read, Write};
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut c, _) = l.accept().unwrap();
        let mut got = Vec::new();
        let mut b = [0u8; 1024];
        while !got.windows(4).any(|w| w == b"\r\n\r\n") {
            match c.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(n) => got.extend_from_slice(&b[..n]),
            }
        }
        let head = String::from_utf8_lossy(&got).into_owned();
        let path = head.split(' ').nth(1).unwrap_or("");
        let body = format!("no page {path}");
        let _ = write!(
            c,
            "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        head
    });
    let url = format!("http://127.0.0.1:{port}/x?token=SECRET1&n=2");
    let e = http_action("GET", &url, "", true).unwrap_err();
    let sent = server.join().unwrap();
    assert!(sent.contains("token=SECRET1"), "it is asked for whole");
    let shown = format!("http://127.0.0.1:{port}/x?token=***&n=2");
    assert_eq!(e, format!("{shown}: 404 no page /x?token=***&n=2"));
    // Refused, not reached, and a desk's address that isn't one.
    for local in [false, true] {
        let e = http_action("GET", "http://127.0.0.1:9/x?key=SECRET1", "", local).unwrap_err();
        assert!(e.starts_with("http://127.0.0.1:9/x?key=***: "), "{e}");
        assert!(!e.contains("SECRET"), "{e}");
    }
    let secret = "http://me:SECRET2@h.example/x?key=SECRET1#top";
    let hidden = hide_password(secret);
    assert!(!hidden.contains("SECRET"), "{hidden}");
    for (said, shown) in [
        (
            "me:SECRET2@h.example: no address",
            "me:***@h.example: no address",
        ),
        ("GET /x?key=SECRET1 failed", "GET /x?key=*** failed"),
        ("timed out", "timed out"),
    ] {
        assert_eq!(hide_quoted(said, secret, &hidden), shown);
    }
    let desk = json!({"do": "mixer", "url": secret, "snapshot": "Band"});
    let e = Action::from_json(&desk).unwrap_err();
    assert!(e.contains("me:***@") && !e.contains("SECRET"), "{e}");
}
