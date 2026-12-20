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
        ob.ping(tokio::time::Instant::now(), 0);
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
        ob.ping(tokio::time::Instant::now(), 0);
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
