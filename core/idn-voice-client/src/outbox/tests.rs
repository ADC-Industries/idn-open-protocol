use super::*;

const ON: &str = r#"{"t":"talk","on":true,"channel":3}"#;
const ON7: &str = r#"{"t":"talk","on":true,"channel":7}"#;
const OFF: &str = r#"{"t":"talk","on":false}"#;

fn on(o: &mut Outbox, json: &str) -> TalkId {
    let id = o.new_talk(json);
    o.push(Item::Talk {
        id,
        json: json.into(),
        on: true,
    });
    id
}

fn off(id: TalkId) -> Item {
    Item::Talk {
        id,
        json: OFF.into(),
        on: false,
    }
}

/// A 20 ms packet (as queued in a 20 ms outbox; [`Outbox::push`] sets its length).
fn snd(talk: TalkId, n: u8) -> Item {
    Item::Sound {
        talk,
        bytes: vec![1, n],
        ms: 20,
    }
}

/// Sends everything waiting: what went, in order (talks as "on N"/"off", packets as
/// their byte, commands as "cmd").
fn send_all(o: &mut Outbox) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(i) = o.front().cloned() {
        o.sent();
        out.push(match i {
            Item::Talk { id, on: true, .. } => format!("on {id}"),
            Item::Talk { on: false, .. } => "off".into(),
            Item::Sound { bytes, .. } => bytes[1].to_string(),
            Item::Cmd(_) => "cmd".into(),
        });
    }
    out
}

#[test]
fn what_a_pong_confirms_is_let_go_and_the_rest_is_sent_again_after_a_drop() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    o.push(snd(t, 1));
    o.push(snd(t, 2));
    o.push_cmd(Cmd::new(r#"{"t":"join","channel":3}"#.into()));
    assert_eq!(send_all(&mut o).len(), 4);
    o.talking_on(None);
    o.ping(Ping::at(Instant::now(), 0));
    o.push(snd(t, 3));
    o.push(snd(t, 4));
    send_all(&mut o);
    o.ping(Ping::at(Instant::now(), 0));
    // The first ping answered: the talk, packets 1–2 and the join arrived; 3–4 not known.
    let _ = o.pong();
    assert_eq!(o.held(), 2);
    // The link dies; packet 5 is made while away.
    o.push(snd(t, 5));
    o.requeue(Some(t));
    assert_eq!(
        send_all(&mut o),
        ["on 1", "3", "4", "5"],
        "the talk again first, then everything not confirmed, in order"
    );
    // An unanswered ping from the dead link doesn't confirm anything later.
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    assert_eq!((o.held(), o.dropped), (0, 0));
}

#[test]
fn a_talk_released_while_away_still_sends_its_packets_then_ends() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    send_all(&mut o);
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    // Away: the driver talks, then lets go of the button.
    o.push(snd(t, 1));
    o.push(snd(t, 2));
    o.push(off(t));
    o.requeue(None);
    assert_eq!(send_all(&mut o), ["on 1", "1", "2", "off"]);
    // Confirmed off: a later drop starts nothing (nothing held).
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    o.requeue(None);
    assert_eq!(o.waiting(), 0);
    // A held talk with no packets waiting is started again at the end.
    o.requeue(Some(t));
    assert_eq!(send_all(&mut o), ["on 1"]);
}

#[test]
fn a_drop_while_restarting_starts_the_talk_once() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    o.push(snd(t, 1));
    o.push(snd(t, 2));
    // Sent, then the link dies: [on, 1, 2] again.
    send_all(&mut o);
    o.requeue(Some(t));
    // Half of that sent again, then the link dies once more.
    o.sent();
    o.sent();
    o.push(snd(t, 3));
    o.requeue(Some(t));
    assert_eq!(
        send_all(&mut o),
        ["on 1", "1", "2", "3"],
        "one start, in front"
    );
}

#[test]
fn a_restart_uses_the_talk_its_packets_belong_to() {
    let mut o = Outbox::new(30, 20);
    let a = on(&mut o, ON);
    o.push(snd(a, 1));
    o.push(off(a));
    let b = on(&mut o, ON7);
    o.push(snd(b, 2));
    send_all(&mut o);
    o.requeue(Some(b));
    let q: Vec<Item> = o.queue.iter().cloned().collect();
    assert_eq!(
        q[0],
        Item::Talk {
            id: a,
            json: ON.into(),
            on: true
        }
    );
    assert_eq!(send_all(&mut o), ["on 1", "1", "off", "on 2", "2"]);
}

#[test]
fn a_quiet_end_while_connected_sends_the_dropped_packets_again() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    send_all(&mut o);
    o.talking_on(None);
    o.push_cmd(Cmd::new(r#"{"t":"sos"}"#.into()));
    o.push(snd(t, 1));
    o.push(snd(t, 2));
    send_all(&mut o);
    o.ping(Ping::at(Instant::now(), 0));
    // A dead zone on QUIC: the server ended the talk ("no sound") and dropped 1–2.
    assert_eq!(o.server_ended(), Some(t));
    assert!(o.interrupted(t, None));
    assert_eq!(
        send_all(&mut o),
        ["on 1", "1", "2"],
        "the sos isn't sent twice"
    );
    // The ping's pong confirms the sos, not the packets sent again after it.
    let _ = o.pong();
    assert_eq!(o.held(), 2);
    // A late "link lost" for an older talk: nothing on, nothing ended.
    assert_eq!(o.server_ended(), None);
}

#[test]
fn a_held_talk_ended_by_a_move_starts_again_with_nothing_waiting() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    o.push(snd(t, 1));
    send_all(&mut o);
    o.talking_on(None);
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    // Everything confirmed; the session moves to QUIC between two packets and the
    // server ends the talk ("link lost").
    assert_eq!(o.server_ended(), Some(t));
    assert!(!o.interrupted(t, None), "not held: over");
    assert_eq!(o.waiting(), 0);
    assert!(o.interrupted(t, Some(t)), "held: started again");
    assert_eq!(send_all(&mut o), ["on 1"]);
}

#[test]
fn a_late_end_of_an_old_talk_leaves_a_newer_one() {
    let mut o = Outbox::new(30, 20);
    let a = on(&mut o, ON);
    send_all(&mut o);
    o.talking_on(None);
    o.push(snd(a, 1));
    o.push(off(a));
    let b = on(&mut o, ON7);
    o.push(snd(b, 2));
    // The server's time limit for a, before any of this was sent.
    assert_eq!(o.server_ended(), Some(a));
    o.end_talk(a);
    assert_eq!(o.dropped, 1);
    assert_eq!(send_all(&mut o), ["on 2", "2"]);
    // b is refused (busy): its packets go too.
    assert_eq!(o.refused(), Some(b));
}

#[test]
fn a_start_with_nothing_before_its_end_is_not_sent_again() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    o.push(off(t));
    o.requeue(None);
    assert_eq!(o.waiting(), 0);
}

#[test]
fn the_hold_is_bounded_and_counts_only_what_never_went() {
    let mut o = Outbox::new(1, 20);
    let t = on(&mut o, ON);
    for n in 0..60u8 {
        o.push(snd(t, n));
    }
    assert_eq!(o.held(), 50);
    assert_eq!(o.dropped, 10);
    // The oldest went; the talk command stays.
    assert!(matches!(o.front(), Some(Item::Talk { on: true, .. })));
    o.sent();
    assert_eq!(o.front(), Some(&snd(t, 10)));
    // A talk ended for good drops what waits of it.
    o.end_talk(t);
    assert_eq!((o.held(), o.dropped), (0, 60));
}

#[test]
fn channels_joined_again_go_before_a_held_talk() {
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    o.push(snd(t, 1));
    send_all(&mut o);
    o.requeue(Some(t));
    o.push_front_cmds(vec!["a".into(), "b".into()]);
    assert_eq!(send_all(&mut o), ["cmd", "cmd", "on 1", "1"]);
}

/// Each start sent carries a new number `n`; a `datagram` site's packets go as
/// datagrams only once the server's `talking on` names the start sent last and
/// nothing of the talk waits on the stream, each numbered after every packet of the
/// start before it, on the stream or not.
#[test]
fn each_start_sent_is_numbered_and_its_packets_counted() {
    let n_of = |j: String| serde_json::from_str::<serde_json::Value>(&j).unwrap()["n"].clone();
    let mut o = Outbox::new(30, 20);
    let t = on(&mut o, ON);
    o.push(snd(t, 1));
    assert_eq!(o.datagram_slot(t), None, "not sent");
    assert_eq!(n_of(o.start_json(ON)), 1);
    send_all(&mut o);
    assert_eq!(o.datagram_slot(t), None, "not answered");
    // The answer to an older start: still the stream.
    o.awaiting.push_front(t);
    o.talking_on(Some(9));
    assert_eq!(o.datagram_slot(t), None);
    o.talking_on(Some(1));
    // Packet 0 went on the stream and isn't confirmed: no datagram may overtake it.
    assert_eq!(o.datagram_slot(t), None, "packet 0 unconfirmed");
    assert!(o.sound_unconfirmed(t) && o.needs_ping());
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    assert!(!o.needs_ping());
    // Confirmed: the first datagram is 1.
    assert_eq!(o.datagram_slot(t), Some((1, 1)));
    o.datagram_sent();
    assert_eq!(o.datagram_slot(t + 1), None, "another talk's");
    // One too big for a datagram, on the stream: the stream until it went.
    o.push(snd(t, 2));
    assert_eq!(o.datagram_slot(t), None);
    send_all(&mut o);
    assert_eq!(o.datagram_slot(t), None, "packet 2 unconfirmed");
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    assert_eq!(o.datagram_slot(t), Some((1, 3)));
    // Another on the stream, not confirmed when the link drops: the start goes again
    // with a new number, counted from 0 again, and that packet after it.
    o.push(snd(t, 3));
    send_all(&mut o);
    o.requeue(Some(t));
    assert_eq!(o.datagram_slot(t), None);
    assert_eq!(n_of(o.start_json(ON)), 2);
    assert_eq!(send_all(&mut o), ["on 1", "3"]);
    o.talking_on(Some(2));
    assert_eq!(o.datagram_slot(t), None, "3 unconfirmed");
    o.ping(Ping::at(Instant::now(), 0));
    let _ = o.pong();
    assert_eq!(o.datagram_slot(t), Some((2, 1)));
    // Its end waits, then went: no more datagrams.
    o.push(off(t));
    assert_eq!(o.datagram_slot(t), None);
    send_all(&mut o);
    assert_eq!(o.datagram_slot(t), None);
    // Released, then a quiet end of the server's own: nothing on.
    o.released();
    assert_eq!(o.server_ended(), None);
}

#[test]
fn ten_ms_packets_keep_the_same_times() {
    let mut o = Outbox::new(1, 10);
    assert_eq!(o.pace(), Duration::from_micros(2_500));
    let t = on(&mut o, ON);
    for n in 0..120u8 {
        o.push(snd(t, n));
    }
    // A second of 10 ms packets kept.
    assert_eq!((o.held(), o.dropped), (100, 20));
    // Live: up to 40 ms waiting goes at once.
    let mut o = Outbox::new(30, 10);
    let t = on(&mut o, ON);
    send_all(&mut o);
    for n in 0..4u8 {
        o.push(snd(t, n));
    }
    assert!(!o.backlog());
    o.push(snd(t, 4));
    assert!(o.backlog());
    // Back at 20 ms: the hold counted in 20 ms packets again.
    o.set_frame_ms(20);
    assert_eq!(o.pace(), Duration::from_millis(5));
}

/// The hold is a time across a change of frame length: 10 ms packets held, then a
/// 20 ms talk; none of the held goes, and the hold fills to the same time.
#[test]
fn a_frame_length_change_keeps_the_held_time() {
    let mut o = Outbox::new(1, 10);
    let a = on(&mut o, ON);
    for n in 0..100u8 {
        o.push(snd(a, n));
    }
    assert_eq!((o.held(), o.dropped), (100, 0));
    o.set_frame_ms(20);
    assert_eq!((o.held(), o.dropped), (100, 0), "a second held: kept");
    let b = on(&mut o, ON7);
    // 200 ms more at 20 ms: the 200 ms oldest (20 packets of 10 ms) go.
    for n in 0..10u8 {
        o.push(snd(b, n));
    }
    assert_eq!((o.held(), o.dropped), (90, 20));
    // From 20 ms to 10: a second held, then 100 ms more of 10 ms packets; no more
    // than a second waits (50 ms of the 20 ms packets goes, not none).
    let mut o = Outbox::new(1, 20);
    let a = on(&mut o, ON);
    for n in 0..50u8 {
        o.push(snd(a, n));
    }
    o.set_frame_ms(10);
    let b = on(&mut o, ON7);
    for n in 0..10u8 {
        o.push(snd(b, n));
    }
    assert_eq!((o.held(), o.dropped), (55, 5));
}

/// Each ping's mark keeps when it went and the bytes written up to it: the oldest one
/// unanswered is what the link's dead time counts from, and its `pong` gives them back.
/// A drop forgets them all.
#[test]
fn a_ping_s_mark_has_its_time_and_bytes() {
    let mut o = Outbox::new(30, 20);
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_secs(1);
    assert_eq!(o.oldest_ping(), None);
    o.ping(Ping::at(t0, 100));
    o.ping(Ping::at(t1, 250));
    assert_eq!(o.oldest_ping(), Some(Ping::at(t0, 100)));
    assert_eq!(o.pong(), Some(Ping::at(t0, 100)));
    assert_eq!(o.oldest_ping(), Some(Ping::at(t1, 250)));
    o.requeue(None);
    assert_eq!(o.oldest_ping(), None);
    assert_eq!(o.pong(), None, "a pong of a ping before the drop");
}

fn whats(d: Vec<DroppedCmd>) -> Vec<String> {
    d.into_iter().map(|d| d.what).collect()
}

/// A command that waited past its kind's age (the link down) is dropped when it would
/// go, not sent late, and told once; a message and an SOS may wait longer; a join
/// never goes.
#[test]
fn a_command_past_its_age_is_dropped_not_sent_late() {
    let limits = CmdLimits {
        cmd: Duration::from_secs(30),
        message: Duration::from_secs(600),
        sos: Duration::from_secs(3600),
        count: 100,
    };
    let mut o = Outbox::new(30, 20).with_cmd_limits(limits);
    let t0 = Instant::now();
    let at = |s: u64| t0 + Duration::from_secs(s);
    o.push_cmd(Cmd::at(r#"{"t":"call","user":"ann"}"#.into(), t0));
    o.push_cmd(Cmd::at(
        r#"{"t":"message","channel":3,"text":"hi"}"#.into(),
        t0,
    ));
    o.push_cmd(Cmd::at(r#"{"t":"sos"}"#.into(), t0));
    o.push_cmd(Cmd::at(r#"{"t":"join","channel":3}"#.into(), t0));
    assert!(!o.expire_cmds(at(30)), "not past it yet");
    assert!(o.take_dropped_cmds().is_empty());
    assert!(o.expire_cmds(at(31)));
    let gone = o.take_dropped_cmds();
    assert!(gone[0].why.contains("30 s"), "{}", gone[0].why);
    assert_eq!(whats(gone), ["call"]);
    assert!(o.take_dropped_cmds().is_empty(), "told once");
    assert!(o.expire_cmds(at(601)));
    assert_eq!(whats(o.take_dropped_cmds()), ["message"]);
    assert!(o.expire_cmds(at(3601)));
    assert_eq!(whats(o.take_dropped_cmds()), ["sos"]);
    assert!(!o.expire_cmds(at(100_000)), "a join is never dropped");
    assert_eq!(o.waiting(), 1);
}

/// A command sent and not confirmed when the link died goes back in front with the
/// age it had: past it, it is dropped, not sent again.
#[test]
fn a_command_sent_again_after_a_drop_keeps_its_age() {
    let mut o = Outbox::new(30, 20);
    let t0 = Instant::now();
    o.push_cmd(Cmd::at(
        r#"{"t":"answer","call":1,"accept":true}"#.into(),
        t0,
    ));
    assert_eq!(send_all(&mut o), ["cmd"]);
    o.requeue(None);
    assert_eq!(o.waiting(), 1, "not confirmed: back");
    assert!(
        o.expire_cmds(t0 + Duration::from_secs(31)),
        "the default: 30 s"
    );
    assert_eq!(o.waiting(), 0);
    assert_eq!(whats(o.take_dropped_cmds()), ["answer"]);
}

/// Past the count limit the oldest command waiting goes, an SOS only when no other
/// is left; joins are neither counted nor dropped.
#[test]
fn past_the_count_the_oldest_command_goes_sos_last() {
    let limits = CmdLimits {
        count: 3,
        ..CmdLimits::default()
    };
    let mut o = Outbox::new(30, 20).with_cmd_limits(limits);
    let cmd = |t: &str| Cmd::new(format!(r#"{{"t":"{t}"}}"#));
    assert!(!o.push_cmd(cmd("sos")));
    assert!(!o.push_cmd(cmd("call")));
    assert!(!o.push_cmd(cmd("join")), "a join isn't counted");
    assert!(!o.push_cmd(cmd("message")));
    assert!(o.push_cmd(cmd("hangup")));
    assert_eq!(
        whats(o.take_dropped_cmds()),
        ["call"],
        "the oldest not an SOS"
    );
    for _ in 0..3 {
        assert!(o.push_cmd(cmd("sos")));
    }
    assert_eq!(
        whats(o.take_dropped_cmds()),
        ["message", "hangup", "sos"],
        "an SOS only when no other is left"
    );
    let left: Vec<String> = o
        .queue
        .iter()
        .map(|i| match i {
            Item::Cmd(c) => c.what.clone(),
            _ => String::new(),
        })
        .collect();
    assert_eq!(left, ["join", "sos", "sos", "sos"]);
}

/// How long and how many commands wait, of the cases the browser library's tests read too.
#[test]
fn commands_of_the_shared_cases() {
    let rules = crate::rules::part("commands");
    let limits = CmdLimits::default();
    let kind = |t: &str| Cmd::new(serde_json::json!({ "t": t }).to_string()).kind;
    for (t, s) in rules["holds_s"].as_object().unwrap() {
        let age = limits.age(kind(t)).unwrap();
        assert_eq!(Some(age.as_secs()), s.as_u64(), "{t}");
    }
    assert_eq!(limits.age(kind("join")), None);
    assert_eq!(limits.age(kind("leave")), None);
    assert_eq!(Some(limits.count as u64), rules["most"].as_u64());

    for c in crate::rules::cases("commands") {
        let mut o = Outbox::new(30, 20).with_cmd_limits(CmdLimits {
            count: c["most"].as_u64().unwrap() as usize,
            ..limits
        });
        let cmd = |v: serde_json::Value| Cmd::new(v.to_string());
        for (i, step) in c["steps"].as_array().unwrap().iter().enumerate() {
            let at = format!("{}, step {i}: {step}", c["name"]);
            let (what, v) = step.as_object().unwrap().iter().next().unwrap();
            match what.as_str() {
                "add" => {
                    o.push_cmd(cmd(serde_json::json!({"t": v[0], "id": v[1]})));
                }
                "joins" => {
                    for n in 0..v.as_u64().unwrap() {
                        o.push_cmd(cmd(serde_json::json!({"t": "join", "channel": n})));
                    }
                }
                "send" => {
                    send_all(&mut o);
                    o.ping(Ping::at(Instant::now(), 0));
                }
                "pong" => {
                    let _ = o.pong();
                }
                "drop" => o.requeue(None),
                "waiting" => {
                    let ids: Vec<serde_json::Value> = o
                        .queue
                        .iter()
                        .filter_map(|i| match i {
                            Item::Cmd(c) if c.droppable() => {
                                let v: serde_json::Value = serde_json::from_str(&c.json).unwrap();
                                Some(v["id"].clone())
                            }
                            _ => None,
                        })
                        .collect();
                    assert_eq!(serde_json::json!(ids), *v, "{at}");
                }
                "dropped" => {
                    let what: Vec<String> =
                        o.take_dropped_cmds().into_iter().map(|d| d.what).collect();
                    assert_eq!(serde_json::json!(what), *v, "{at}");
                }
                _ => panic!("an unknown step: {at}"),
            }
        }
    }
}

#[test]
fn the_hold_has_a_margin_for_the_reconnect() {
    assert_eq!(Outbox::held_for(30), 35);
    assert_eq!(Outbox::held_for(0), 0, "nothing held stays nothing held");
    assert_eq!(Outbox::held_for(u64::MAX), u64::MAX);
    // 30 s of talk waiting through an outage, and the second the reconnect takes: all
    // of it still there.
    let mut o = Outbox::new(Outbox::held_for(30), 20);
    let t = on(&mut o, ON);
    for n in 0..(31_000 / 20) {
        o.push(snd(t, n as u8));
    }
    assert_eq!((o.held(), o.dropped), (31_000 / 20, 0));
}
