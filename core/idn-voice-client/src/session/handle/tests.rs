use super::*;
use crate::Config;
use crate::conn::LinkTarget;
use crate::outbox::Item;
use std::time::Duration;
use tokio::sync::watch;

fn shared(cfg: &str) -> Shared {
    let mut cfg = Config::from_json(cfg).unwrap();
    cfg.check().unwrap();
    Shared::new(cfg, Box::new(|_| {}), watch::channel(false).0)
}

#[test]
fn hello_and_settings_say_the_latency_and_frame_length() {
    let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
    sh.on_json(
        &json!({"t": "hello", "sid": 1, "latency": "low", "frame_ms": 10,
                    "channels": [{"id": 4, "name": "Desk", "jitter_start_ms": 10}]})
        .to_string(),
        true,
    );
    {
        let st = sh.state.lock_ok();
        assert_eq!((st.latency, st.frame_ms), (Latency::Low, 10));
        assert_eq!(st.channels, [(4, "Desk".to_owned())]);
    }
    assert!(!sh.path.lock_ok().datagram);
    // The outbox's frame length is a talk's, set at its start: not yet.
    assert_eq!(sh.outbox.lock_ok().pace(), Duration::from_millis(5));
    // A talk held (an all-call: the site's mode); datagrams follow its mode.
    sh.state.lock_ok().talk = Some((1, json!({"t": "talk", "on": true, "all": true})));
    sh.on_json(
        &json!({"t": "settings", "latency": "datagram", "frame_ms": 10,
                    "link": {"jitter_start_ms": 20, "jitter_max_ms": 1000}})
        .to_string(),
        false,
    );
    assert!(sh.path.lock_ok().datagram);
    // The link block's jitter settings for every stream (a call's too).
    assert_eq!(sh.speaker.lock_ok().site_limits(), (20, 1000));
    // Never connected (so not over QUIC): the reliable way, held while away.
    sh.send_mic(1, &[0xf8, 1, 2]);
    assert_eq!(sh.outbox.lock_ok().held(), 1, "held while away");
    // Last on QUIC: dropped while away, not held.
    sh.path.lock_ok().quic_last = true;
    sh.send_mic(1, &[0xf8, 1, 2]);
    let ob = sh.outbox.lock_ok();
    assert_eq!((ob.held(), ob.dropped), (1, 1));
    drop(ob);
    sh.path.lock_ok().quic_last = false;
    sh.on_json(
        &json!({"t": "settings", "latency": "standard", "frame_ms": 20}).to_string(),
        false,
    );
    sh.send_mic(1, &[0xf8, 1, 2]);
    assert_eq!(sh.outbox.lock_ok().held(), 2, "held while away");
    assert_eq!(sh.state.lock_ok().frame_ms, 20);
    assert_eq!(sh.speaker.lock_ok().site_limits(), (20, 1000), "kept");
    assert!(!sh.path.lock_ok().datagram);
}

/// A channel's own mode (its list entry's `latency` and `frame_ms`): a talk there is
/// coded in its frames and sent as datagrams where it is `datagram`, whatever the
/// site's; the server's `talking` has the last word on the frame length.
#[test]
fn a_channel_s_own_mode_is_its_talks() {
    let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
    sh.on_json(
        &json!({"t": "hello", "sid": 1, "latency": "standard", "frame_ms": 20,
                    "channels": [{"id": 4, "name": "Fast", "latency": "datagram",
                                  "frame_ms": 10},
                                 {"id": 5, "name": "Plain"}]})
        .to_string(),
        true,
    );
    {
        let st = sh.state.lock_ok();
        let talk = |c: u32| json!({"t": "talk", "on": true, "channel": c});
        assert_eq!(st.sound_for(&talk(4)), (Latency::Datagram, 10));
        assert_eq!(st.sound_for(&talk(5)), (Latency::Standard, 20));
        assert_eq!(
            st.sound_for(&talk(9)),
            (Latency::Standard, 20),
            "not listed"
        );
        assert_eq!(st.talk_sound(), None);
    }
    // A talk into the fast channel: datagrams.
    sh.state.lock_ok().talk = Some((1, json!({"t": "talk", "on": true, "channel": 4})));
    sh.talk_datagrams();
    assert!(sh.path.lock_ok().datagram);
    // Its mode taken off (the channel now the site's): reliable at once.
    sh.on_json(
        &json!({"t": "channels", "channels": [{"id": 4, "name": "Fast",
                    "latency": "standard", "frame_ms": 20}]})
        .to_string(),
        false,
    );
    assert!(!sh.path.lock_ok().datagram);
    // The server's `talking` names the frame length: the outbox paces by it.
    sh.on_json(
        &json!({"t": "talking", "on": true, "n": 1, "latency": "low", "frame_ms": 10}).to_string(),
        false,
    );
    assert_eq!(sh.outbox.lock_ok().pace(), Duration::from_micros(2500));
    assert!(!sh.path.lock_ok().datagram);
}

/// A channel is remembered once the server says `joined`; one refused is not, nor
/// one no longer listed; a fresh session joins the remembered ones again, once each
/// (not those still waiting to go); a resumed one keeps those it still has.
#[test]
fn joins_are_remembered_as_the_server_answers_them() {
    let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
    let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"},
                          {"id": 5, "name": "Gate"}]);
    sh.on_json(
        &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
        true,
    );
    let join = |c: u32| json!({"t": "join", "channel": c});
    sh.join(3, &join(3));
    sh.join(9, &join(9));
    sh.join(4, &join(4));
    // All three sent.
    {
        let mut ob = sh.outbox.lock_ok();
        while ob.front().is_some() {
            ob.sent();
        }
        ob.ping(crate::uplink::Ping::at(tokio::time::Instant::now(), 0));
        let _ = ob.pong();
    }
    sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
    sh.on_json(
        &json!({"t": "error", "what": "join", "channel": 9, "error": "no such channel"})
            .to_string(),
        false,
    );
    sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
    {
        let st = sh.state.lock_ok();
        assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [3, 4]);
        assert!(st.joining.is_empty());
    }
    // Channel 4 deleted: forgotten.
    sh.on_json(
        &json!({"t": "channels", "channels": [{"id": 3, "name": "Crew"},
                                                  {"id": 5, "name": "Gate"}]})
        .to_string(),
        false,
    );
    // A join of the app's waits when a fresh session starts: sent once, in its turn.
    sh.join(5, &join(5));
    sh.on_json(
        &json!({"t": "hello", "sid": 2, "channels": list}).to_string(),
        true,
    );
    let mut sent = Vec::new();
    {
        let mut ob = sh.outbox.lock_ok();
        while let Some(Item::Cmd(c)) = ob.front().cloned() {
            sent.push(c.json);
            ob.sent();
        }
    }
    assert_eq!(sent, [join(3).to_string(), join(5).to_string()]);
    // Pending again until answered.
    assert!(sh.state.lock_ok().joined.is_empty());
    sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
    sh.on_json(&json!({"t": "joined", "channel": 5}).to_string(), false);
    // Resumed without channel 5 (taken out meanwhile): 5 forgotten.
    sh.on_json(
        &json!({"t": "hello", "sid": 2, "resumed": true, "channels": list,
                    "joined": [{"channel": 3, "may_talk": true}]})
        .to_string(),
        true,
    );
    assert_eq!(
        sh.state
            .lock_ok()
            .joined
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [3]
    );
    assert_eq!(sh.outbox.lock_ok().waiting(), 0, "nothing joined again");
}

/// A join refused names its channel: the app's pending join of that channel is the
/// one taken out, never another's. Join A, join B, leave A, A refused: B is still
/// remembered at its `joined` (the oldest pending was taken, B's, and B was never
/// joined again on a fresh session). A join left before its answer is not remembered.
#[test]
fn a_refused_join_takes_out_its_own_channel_only() {
    let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
    let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"}]);
    sh.on_json(
        &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
        true,
    );
    let join = |c: u32| json!({"t": "join", "channel": c});
    sh.join(3, &join(3));
    sh.join(4, &join(4));
    sh.left(3);
    sh.on_json(
        &json!({"t": "error", "what": "join", "channel": 3, "error": "the channel is full"})
            .to_string(),
        false,
    );
    sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
    {
        let st = sh.state.lock_ok();
        assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [4]);
        assert!(st.joining.is_empty());
    }
    // Joined and left before the answer came: answered, not remembered.
    sh.join(3, &join(3));
    sh.left(3);
    sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
    // The server's `left` (the answer to the leave) touches no pending join.
    sh.join(3, &join(3));
    sh.on_json(
        &json!({"t": "left", "channel": 3, "why": "left"}).to_string(),
        false,
    );
    sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
    let st = sh.state.lock_ok();
    assert_eq!(st.joined.keys().copied().collect::<Vec<_>>(), [3, 4]);
    assert!(st.joining.is_empty());
}

/// What waits in the outbox, taken as sent.
fn sent(sh: &Shared) -> Vec<String> {
    let mut sent = Vec::new();
    let mut ob = sh.outbox.lock_ok();
    while let Some(Item::Cmd(c)) = ob.front().cloned() {
        sent.push(c.json);
        ob.sent();
    }
    sent
}

/// A channel joined again on a fresh session and refused only for now is joined again
/// after a wait, a few times, then forgotten; each refusal is told with its code and
/// channel. Left meanwhile, it isn't tried; on another fresh session it is joined at once.
#[test]
fn a_rejoin_refused_for_now_is_tried_again() {
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let t2 = told.clone();
    let cfg = Config::from_json(r#"{"credential": "c", "urls": ["https://h/voice"]}"#).unwrap();
    let sh = Shared::new(
        cfg,
        Box::new(move |e| t2.lock_ok().push(e)),
        watch::channel(false).0,
    );
    let hello = json!({"t": "hello", "sid": 1, "channels": [{"id": 3, "name": "Crew"}]});
    let hello = || {
        sh.on_json(&hello.to_string(), true);
    };
    let refuse = |code: &str| {
        let e = json!({"t": "error", "what": "join", "channel": 3, "error": "no", "code": code});
        sh.on_json(&e.to_string(), false);
    };
    let joined = || {
        sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
    };
    let late = || sh.rejoin_due(Instant::now() + Duration::from_secs(3600));
    let cmd = json!({"t": "join", "channel": 3, "password": "pw"});
    let join = [cmd.to_string()];
    // The app's own first join: refused for good, it has its answer.
    hello();
    sh.join(3, &cmd);
    assert_eq!(sent(&sh), join);
    refuse("busy");
    assert_eq!(sh.rejoin_at(), None);
    assert_eq!(
        told.lock_ok().last(),
        Some(&Event::Error {
            what: Some("join".into()),
            error: "no".into(),
            code: Some("busy".into()),
            channel: Some(3),
        })
    );
    sh.join(3, &cmd);
    sent(&sh);
    joined();
    // Joined again on a fresh session, refused once as busy: in after the next.
    hello();
    assert_eq!(sent(&sh), join);
    refuse("busy");
    let at = sh.rejoin_at().expect("tried again");
    sh.rejoin_due(at - Duration::from_millis(1));
    assert!(sent(&sh).is_empty(), "not before its time");
    sh.rejoin_due(at);
    assert_eq!(sent(&sh), join);
    joined();
    assert_eq!(sh.rejoin_at(), None);
    assert!(sh.state.lock_ok().joined.contains_key(&3));
    // Waiting when the link drops: joined at once on the next session. Then each try
    // refused: given up after the last.
    hello();
    sent(&sh);
    refuse("too_many");
    hello();
    assert_eq!(sent(&sh), join);
    assert_eq!(sh.rejoin_at(), None);
    for _ in 0..REJOIN_TRIES {
        refuse("too_many");
        late();
        assert_eq!(sent(&sh), join);
    }
    refuse("too_many");
    assert_eq!(sh.rejoin_at(), None);
    hello();
    assert!(sent(&sh).is_empty(), "forgotten");
    // Left while it waits; and one refused for good.
    for last in ["busy", "code_wrong"] {
        sh.join(3, &cmd);
        sent(&sh);
        joined();
        hello();
        sent(&sh);
        refuse(last);
        sh.left(3);
        assert_eq!(sh.rejoin_at(), None);
        late();
        assert!(sent(&sh).is_empty());
    }
}

/// The waits grow, spread over as long again; other refusals aren't tried again.
#[test]
fn the_waits_before_a_rejoin_grow() {
    for (code, first) in [("busy", REJOIN_BUSY), ("too_many", REJOIN_TOO_MANY)] {
        for n in 1..=REJOIN_TRIES {
            let least = first * 2u32.pow(n - 1);
            let w = rejoin_wait(Some(code), n).unwrap();
            assert!(w >= least && w < least * 2, "{code} {n}: {w:?}");
        }
        assert_eq!(rejoin_wait(Some(code), REJOIN_TRIES + 1), None);
    }
    assert_eq!(rejoin_wait(Some("code_wrong"), 1), None);
    assert_eq!(rejoin_wait(None, 1), None);
}

/// Joined, then left and joined again while the link was down: a fresh session joins
/// the channel again and doesn't leave it after.
#[test]
fn a_leave_then_a_join_while_away_ends_joined_on_a_fresh_session() {
    use crate::outbox::Cmd;
    let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
    let list = json!([{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"}]);
    sh.on_json(
        &json!({"t": "hello", "sid": 1, "channels": list}).to_string(),
        true,
    );
    let join = |c: u32| json!({"t": "join", "channel": c});
    let leave = |c: u32| json!({"t": "leave", "channel": c});
    sh.join(3, &join(3));
    sh.join(4, &join(4));
    {
        let mut ob = sh.outbox.lock_ok();
        while ob.front().is_some() {
            ob.sent();
        }
        ob.ping(crate::uplink::Ping::at(tokio::time::Instant::now(), 0));
        let _ = ob.pong();
    }
    sh.on_json(&json!({"t": "joined", "channel": 3}).to_string(), false);
    sh.on_json(&json!({"t": "joined", "channel": 4}).to_string(), false);
    // Away: leave 3 then join 3 again (as Client::leave and join do); leave 4.
    sh.left(3);
    sh.outbox.lock_ok().push_cmd(Cmd::new(leave(3).to_string()));
    sh.join(3, &join(3));
    sh.left(4);
    sh.outbox.lock_ok().push_cmd(Cmd::new(leave(4).to_string()));
    sh.on_json(
        &json!({"t": "hello", "sid": 2, "channels": list}).to_string(),
        true,
    );
    let mut sent = Vec::new();
    {
        let mut ob = sh.outbox.lock_ok();
        while let Some(Item::Cmd(c)) = ob.front().cloned() {
            sent.push(c.json);
            ob.sent();
        }
    }
    assert_eq!(sent, [join(3).to_string(), leave(4).to_string()]);
}

/// A full `have` restored from a saved resume: a new talker is kept, one restored and
/// not heard since goes in its place.
#[test]
fn a_new_talker_is_kept_in_a_full_restored_have() {
    let max = idn_voice_audio::have::MAX as u32;
    let have = idn_voice_audio::have::format((0..max).map(|t| (t + 1, 7)));
    let sh = shared(
        &json!({"credential": "c", "urls": ["https://h/voice"], "listen": false,
                    "resume": "tok", "have": have})
        .to_string(),
    );
    assert_eq!(sh.state.lock_ok().have.len(), max as usize);
    let frame = |talker: u32, seq: u32| {
        crate::AudioFrame {
            kind: 1,
            talker,
            channel: 3,
            seq,
            packet: &[0xf8],
        }
        .to_bytes()
    };
    sh.on_sound(&frame(900, 1));
    sh.on_sound(&frame(900, 2));
    let st = sh.state.lock_ok();
    assert_eq!(st.have.len(), max as usize);
    assert_eq!(st.have.get(&900), Some(&2));
}

#[test]
fn hello_says_where_the_link_is_and_its_certificate() {
    let sh = shared(
        r#"{"credential": "c", "urls": ["https://10.0.0.5:29203/voice", "https://[fd00::5]:29203/voice"]}"#,
    );
    assert_eq!(sh.quic_target(), None, "no address, no pin yet");
    let hello = |quic: Value| {
        json!({"t": "hello", "sid": 1, "resume": "t1", "link": {"quic": quic}}).to_string()
    };
    let offer = || {
        json!({"port": 29203, "addrs": ["voice.example.com:29203", "bad"],
                   "cert_sha256": "ab".repeat(32)})
    };
    // Over a connection not pinned (plain, or a public authority's certificate):
    // nothing learnt.
    sh.on_json(&hello(offer()), true);
    assert_eq!(sh.quic_target(), None);
    sh.state.lock_ok().pinned = true;
    sh.on_json(
        &hello(
            json!({"port": 29203, "addrs": ["voice.example.com:29203", "bad"],
                          "cert_sha256": "ab".repeat(32),
                          "server_name": "00112233445566778899AABBCCDDEEFF.site.idn"}),
        ),
        true,
    );
    assert_eq!(
        sh.quic_target(),
        Some(LinkTarget {
            addrs: vec![
                "10.0.0.5:29203".into(),
                "[fd00::5]:29203".into(),
                "voice.example.com:29203".into()
            ],
            pin: [0xab; 32],
            server_name: Some("00112233445566778899aabbccddeeff.site.idn".into()),
        })
    );
    // An offer with no name (a server that tells none): none sent.
    sh.on_json(&hello(offer()), true);
    assert_eq!(sh.quic_target().unwrap().server_name, None);
    assert_eq!(sh.state.lock_ok().token.as_deref(), Some("t1"));
    // The site turned it off.
    sh.on_json(&hello(Value::Null), false);
    assert_eq!(sh.quic_target(), None);
    // A configured pin is never replaced by hello's.
    let mine = shared(
        r#"{"credential": "c", "urls": ["https://h/voice"], "link_cert_sha256": "CDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCDCD"}"#,
    );
    mine.state.lock_ok().pinned = true;
    mine.on_json(&hello(offer()), true);
    assert_eq!(mine.quic_target().unwrap().pin, [0xcd; 32]);
    // A configured name too.
    let named = shared(
        r#"{"credential": "c", "urls": ["https://h/voice"], "link_server_name": "aa.site.idn"}"#,
    );
    named.state.lock_ok().pinned = true;
    let mut told = offer();
    told["server_name"] = json!("bb.site.idn");
    named.on_json(&hello(told), true);
    assert_eq!(
        named.quic_target().unwrap().server_name.as_deref(),
        Some("aa.site.idn")
    );
    // A WebSocket-only client never tries it.
    let ws = shared(
        r#"{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB", "transport": "websocket"}"#,
    );
    assert_eq!(ws.quic_target(), None);
}

/// The site turned QUIC off (`bye` "QUIC is off on this site", or `quic: null`): a
/// client that can use the WebSocket stops trying QUIC until it is offered again; a
/// QUIC-only client has no WebSocket to hear that on, so it keeps trying QUIC.
#[test]
fn a_quic_only_client_keeps_trying_quic_after_the_site_turns_it_off() {
    let pin = "AB".repeat(32);
    let only = shared(&format!(
        r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}", "transport": "quic"}}"#
    ));
    let auto = shared(&format!(
        r#"{{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "{pin}"}}"#
    ));
    for sh in [&only, &auto] {
        assert!(sh.quic_target().is_some());
        // As drive does on the `bye`.
        sh.state.lock_ok().link.quic = false;
    }
    assert_eq!(
        only.quic_target(),
        Some(LinkTarget {
            addrs: vec!["h:1".into()],
            pin: [0xab; 32],
            server_name: None,
        })
    );
    assert_eq!(auto.quic_target(), None);
    // The same from a `link` message saying `quic: null`.
    let l = json!({"t": "link", "link": {"quic": null}}).to_string();
    only.state.lock_ok().link.quic = true;
    only.on_json(&l, false);
    assert!(!only.state.lock_ok().link.quic);
    assert!(only.quic_target().is_some());
}

/// `has_quic_target` (the session loop's, nothing copied) says what `quic_target` does:
/// no pin, no address, the site's QUIC off, a WebSocket-only or QUIC-only client.
#[test]
fn has_quic_target_agrees_with_quic_target() {
    let pin = "AB".repeat(32);
    let agree = |sh: &Shared| assert_eq!(sh.has_quic_target(), sh.quic_target().is_some());
    let none = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
    agree(&none);
    assert!(!none.has_quic_target());
    // A pin learnt with no address, then an address.
    none.state.lock_ok().quic_pin = Some([0xab; 32]);
    agree(&none);
    none.state.lock_ok().quic_addrs = vec!["h:1".into()];
    agree(&none);
    assert!(none.has_quic_target());
    for cfg in [
        r#"{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"]}"#.to_owned(),
        format!(
            r#"{{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "{pin}"}}"#
        ),
        format!(
            r#"{{"credential": "c", "urls": ["https://h/voice"], "link": ["h:1"], "link_cert_sha256": "{pin}", "transport": "websocket"}}"#
        ),
        format!(
            r#"{{"credential": "c", "link": ["h:1"], "link_cert_sha256": "{pin}", "transport": "quic"}}"#
        ),
    ] {
        let sh = shared(&cfg);
        agree(&sh);
        // The site turned QUIC off.
        sh.state.lock_ok().link.quic = false;
        agree(&sh);
    }
}

/// The joins of the cases the browser library's tests read too.
#[test]
fn joins_of_the_shared_cases() {
    let id = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap();
    for c in crate::rules::cases("joins") {
        let sh = shared(r#"{"credential": "c", "urls": ["https://h/voice"]}"#);
        sh.on_json(
            &json!({"t": "hello", "sid": 1,
                    "channels": [{"id": 3, "name": "Crew"}, {"id": 4, "name": "Yard"},
                                 {"id": 9, "name": "Gate"}]})
            .to_string(),
            true,
        );
        for (i, step) in c["steps"].as_array().unwrap().iter().enumerate() {
            let at = format!("{}, step {i}: {step}", c["name"]);
            let (what, v) = step.as_object().unwrap().iter().next().unwrap();
            match what.as_str() {
                "join" => sh.join(id(v), &json!({"t": "join", "channel": v})),
                "leave" => sh.left(id(v)),
                "server" => {
                    sh.on_json(&v.to_string(), false);
                }
                "remembered" => {
                    let got: Vec<u32> = sh.state.lock_ok().joined.keys().copied().collect();
                    assert_eq!(json!(got), *crate::rules::native(v), "{at}");
                }
                "pending" => {
                    let got: Vec<u32> = (sh.state.lock_ok().joining.iter())
                        .map(|j| j.channel)
                        .collect();
                    assert_eq!(json!(got), *crate::rules::native(v), "{at}");
                }
                _ => panic!("an unknown step: {at}"),
            }
        }
    }
}

/// The waits before a channel is joined again, of the cases the browser library's tests
/// read too.
#[test]
fn rejoin_waits_of_the_shared_cases() {
    for c in crate::rules::cases("rejoin_wait") {
        let refused = c["refused"].as_u64().unwrap() as u32;
        let wait = rejoin_wait(c["code"].as_str(), refused);
        match c["least_ms"].as_u64().map(Duration::from_millis) {
            Some(least) => {
                let w = wait.unwrap();
                assert!(w >= least && w <= least * 2, "{c}: {w:?}");
            }
            None => assert_eq!(wait, None, "{c}"),
        }
    }
}

/// The frame lengths a server may give, of the cases the browser library's tests read too.
#[test]
fn frame_lengths_of_the_shared_cases() {
    for c in crate::rules::part("numbers")["frame_ms"]
        .as_array()
        .unwrap()
    {
        assert_eq!(
            json!(frame_of(c["given"].as_u64().unwrap())),
            c["used"],
            "{c}"
        );
    }
}
