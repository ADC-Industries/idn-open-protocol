use super::*;

/// Answers to one address are held to its budget; another address has its own, and
/// the budget comes back with time.
#[test]
fn answers_are_rate_limited_per_address() {
    let mut a = Answered::default();
    let t = Instant::now();
    let ip: IpAddr = "192.168.1.20".parse().unwrap();
    let big = ANSWER_BURST as usize;
    assert!(a.take(ip, big, t), "the first answer goes whole");
    assert!(
        !a.take(ip, 100, t),
        "then nothing until the budget comes back"
    );
    assert!(
        a.take("192.168.1.21".parse().unwrap(), 100, t),
        "its own budget"
    );
    assert!(a.take(ip, 100, t + Duration::from_millis(10)));
    // Past the tracked addresses' limit, new ones wait for an old one to be whole.
    for i in 0..MAX_ANSWERED {
        let ip = IpAddr::from([10, 0, (i >> 8) as u8, i as u8]);
        a.take(ip, big, t);
    }
    assert!(!a.take("10.9.9.9".parse().unwrap(), 1, t));
    assert!(a.take("10.9.9.9".parse().unwrap(), 1, t + Duration::from_secs(5)));
}

/// The settings are flattened only when the desk's version moved; fast
/// changes wait together, the newest value of each; a push held back (the address's
/// budget) is kept, not lost; one who left is let go.
#[test]
fn pushes_are_coalesced_and_kept_until_sent() {
    let mut s = crate::desk::Settings::new(4);
    let json = |s: &crate::desk::Settings| Arc::new(serde_json::to_value(s).unwrap());
    let a: SocketAddr = "192.168.1.20:9000".parse().unwrap();
    let b: SocketAddr = "192.168.1.21:9000".parse().unwrap();
    let mut p = Pusher::default();
    // The first round only takes the desk as it is (the subscriber has it all).
    p.update(&[a, b], 1, || json(&s), Flat::new());
    assert!(!p.flush(|_, _| panic!("nothing changed")));
    // The same version: not flattened again.
    p.update(&[a, b], 1, || panic!("flattened again"), Flat::new());
    // Two quick changes to one fader, then one push with the newest.
    s.channels[1].fader = -6.0;
    p.update(&[a, b], 2, || json(&s), Flat::new());
    s.channels[1].fader = -12.0;
    p.update(&[a, b], 3, || json(&s), Flat::new());
    let mut got: Vec<(SocketAddr, Vec<Message>)> = Vec::new();
    // `b`'s budget is spent: its push waits.
    assert!(p.flush(|to, msgs| {
        got.push((to, msgs.to_vec()));
        to == a
    }));
    let to_a = &got.iter().find(|g| g.0 == a).unwrap().1;
    let faders: Vec<&Message> = to_a.iter().filter(|m| m.addr == "/ch/2/fader").collect();
    assert_eq!(faders.len(), 1);
    assert_eq!(faders[0].args, vec![Arg::Float(-12.0)]);
    // Next round: only `b`'s, still there.
    let mut again = Vec::new();
    assert!(p.flush(|to, _| {
        again.push(to);
        true
    }));
    assert_eq!(again, vec![b]);
    assert!(!p.flush(|_, _| panic!("all sent")));
    // A preamp read from an X32 changes; `b` has left.
    p.update(
        &[a],
        3,
        || panic!("flattened again"),
        Flat::from([("/ch/1/preamp/gain".to_owned(), json!(20.0))]),
    );
    let mut to = Vec::new();
    p.flush(|t, msgs| {
        to.push((t, msgs.len()));
        true
    });
    assert_eq!(to, vec![(a, 1)]);
    // No one left: nothing kept.
    p.clear();
    assert!(p.flat.is_none() && p.pending.is_empty());
}

/// The first subscriber's first push counts from the desk it was sent when it
/// subscribed: a mute made before the out thread's first look reaches it (
/// that look took the desk as it found it, and the mute went to no one).
#[test]
fn a_change_just_after_the_first_subscription_is_pushed() {
    let mut s = crate::desk::Settings::new(4);
    let json = |s: &crate::desk::Settings| Arc::new(serde_json::to_value(s).unwrap());
    let a: SocketAddr = "192.168.1.20:9000".parse().unwrap();
    let mut p = Pusher::default();
    // Sent the desk whole as it subscribes; then channel 4 muted.
    let sent = json(&s);
    let gain = |g: f64| Flat::from([("/ch/1/preamp/gain".to_owned(), json!(g))]);
    s.channels[3].mute = true;
    p.welcome(a, sent, gain(10.0));
    p.update(&[a], 2, || json(&s), gain(20.0));
    let mut got: Vec<Message> = Vec::new();
    assert!(p.flush(|_, msgs| {
        got.extend_from_slice(msgs);
        true
    }));
    assert!(got.iter().any(|m| m.addr == "/ch/4/mute"), "{got:?}");
    assert!(got.iter().any(|m| m.addr == "/ch/1/preamp/gain"), "{got:?}");
    assert!(!got.iter().any(|m| m.addr == "/ch/3/mute"), "{got:?}");
    // Nothing else changed: nothing more.
    p.update(&[a], 2, || panic!("flattened again"), gain(20.0));
    assert!(!p.flush(|_, _| panic!("nothing changed")));
}

/// A new subscriber its address's budget kept the desk from (welcomed with nothing
/// sent) is pushed the desk whole, kept until it goes (it was never
/// sent, the values that don't change left at its defaults).
#[test]
fn a_desk_not_sent_on_subscribing_is_pushed_whole() {
    let s = crate::desk::Settings::new(4);
    let json = |s: &crate::desk::Settings| Arc::new(serde_json::to_value(s).unwrap());
    let a: SocketAddr = "192.168.1.20:9000".parse().unwrap();
    let mut p = Pusher::default();
    p.welcome(a, Arc::new(Value::Null), Flat::new());
    p.update(&[a], 1, || json(&s), Flat::new());
    // The budget still spent: kept.
    assert!(!p.flush(|_, _| false));
    let mut got: Vec<Message> = Vec::new();
    assert!(p.flush(|_, msgs| {
        got.extend_from_slice(msgs);
        true
    }));
    assert!(got.iter().any(|m| m.addr == "/ch/4/fader"), "{got:?}");
    assert!(got.iter().any(|m| m.addr == "/ch/3/mute"), "{got:?}");
}

#[test]
fn the_push_interval_is_a_setting() {
    assert_eq!(push_every(None), PUSH_EVERY);
    assert_eq!(push_every(Some("20".into())), Duration::from_millis(20));
    assert_eq!(push_every(Some("0".into())), Duration::from_millis(10));
    assert_eq!(push_every(Some("junk".into())), PUSH_EVERY);
}

/// A subscription is taken only from a sender the desk listens to: the allow list,
/// else this network.
#[test]
fn who_is_listened_to() {
    let lan: IpAddr = "192.168.1.20".parse().unwrap();
    let far: IpAddr = "8.8.8.8".parse().unwrap();
    assert!(listened_to(&[], lan) && !listened_to(&[], far));
    assert!(listened_to(&[far], far) && !listened_to(&[far], lan));
}

#[test]
fn addresses_become_patches() {
    let s = serde_json::to_value(crate::desk::Settings::new(8)).unwrap();
    let cmd = |addr: &str, a: Arg| {
        command_for(&Message::new(addr, vec![a]), &s)
            .unwrap()
            .unwrap()
    };
    assert_eq!(
        cmd("/ch/3/fader", Arg::Float(-6.0)),
        ("channel".into(), json!({"n": 3, "fader": -6.0}))
    );
    // An on/off setting from a float (a TouchOSC button) and from T/F.
    assert_eq!(
        cmd("/ch/1/mute", Arg::Float(1.0)).1,
        json!({"n": 1, "mute": true})
    );
    assert_eq!(
        cmd("/aux/2/mute", Arg::Bool(false)).1,
        json!({"bus": 2, "mute": false})
    );
    // Inside arrays, from 1: the others kept (null).
    assert_eq!(
        cmd("/ch/5/eq/2/gain", Arg::Int(3)).1,
        json!({"n": 5, "eq": [null, {"gain": 3.0}]})
    );
    assert_eq!(
        cmd("/ch/5/sends/2/level/travel", Arg::Float(1.0)).1,
        json!({"n": 5, "sends": [null, {"level": 10.0}]})
    );
    assert_eq!(
        cmd("/main/fader/travel", Arg::Float(0.0)).1["fader"],
        json!(-144.0)
    );
    assert_eq!(
        cmd("/mutegroup/2/on", Arg::Int(1)),
        ("mute_group".into(), json!({"group": 2, "on": true}))
    );
    assert_eq!(cmd("/fx/1/effect/size", Arg::Float(0.5)).0, "fx");
    assert_eq!(
        cmd("/desk/automix", Arg::Int(1)),
        ("desk".into(), json!({"automix": true}))
    );
    assert_eq!(
        cmd("/ch/2/name", Arg::Str("Pastor".into())).1,
        json!({"n": 2, "name": "Pastor"})
    );
    assert_eq!(
        cmd("/snapshot/recall", Arg::Str("Sunday".into())),
        ("snapshot_recall".into(), json!({"name": "Sunday"}))
    );
    assert_eq!(
        cmd("/cmd", Arg::Str("clear_solo".into())),
        ("clear_solo".into(), json!({}))
    );
    // A query, and what is refused.
    assert_eq!(
        command_for(&Message::new("/ch/3/fader", vec![]), &s).unwrap(),
        None
    );
    let err = |addr: &str| command_for(&Message::new(addr, vec![Arg::Int(1)]), &s).is_err();
    assert!(err("/ch/0/fader") && err("/nothing") && err("/ch/1/inserts") && err("/ch/1/eq"));
    assert!(err("/ch/1/mute/travel") && err("/desk/channels"));
    // `/cmd`: an operator's commands only.
    let cmd_err =
        |c: &str| command_for(&Message::new("/cmd", vec![Arg::Str(c.into())]), &s).is_err();
    for c in [
        "restart",
        "lock",
        "route",
        "receiver_latency",
        "snapshot_delete",
        "endpoint_add",
        "endpoint_remove",
        "plugins_scan",
        "plugin_set",
        "insert",
        "channel_count",
        "output",
        "desk",
        "starter",
        "",
    ] {
        assert!(cmd_err(c), "{c}");
    }
    for c in [
        "channel",
        "snapshot_recall",
        "snapshot_save",
        "record_start",
        "record_stop",
        "record_marker",
        "send",
    ] {
        assert!(!cmd_err(c), "{c}");
    }
    // A strip's patch never reaches its plugin inserts.
    let with = |c: &str, b: &str| {
        command_for(
            &Message::new("/cmd", vec![Arg::Str(c.into()), Arg::Str(b.into())]),
            &s,
        )
    };
    assert!(with("bus", r#"{"bus":"main","inserts":[]}"#).is_err());
    assert!(with("channels", r#"[{"n":1,"insert_point":"post"}]"#).is_err());
    assert!(with("channel", r#"{"n":1,"fader_db":-3}"#).is_ok());
    assert!(err("/ch/1/insert_point"));
    // The query's replies: everything under the address, faders with their travel.
    let q = query("/ch/3/fader", &s);
    assert_eq!(q.len(), 2);
    assert_eq!(q[1].addr, "/ch/3/fader/travel");
    assert!(query("/ch/3", &s).len() > 50);
}

#[test]
fn a_tablet_moves_a_fader_and_hears_of_changes() {
    let cfg = crate::engine::ConsoleConfig {
        name: "OSC test".into(),
        channels: 8,
        mdns: Some(false),
        ..Default::default()
    };
    let console = Arc::new(Console::start(cfg).unwrap());
    let osc = Osc::start(console.clone(), 0, vec![]).unwrap();
    let tablet = UdpSocket::bind("127.0.0.1:0").unwrap();
    tablet
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let to = ("127.0.0.1", osc.port());
    let send = |m: Message| tablet.send_to(&encode(&m), to).unwrap();
    let recv_all = || {
        let mut got = Vec::new();
        let mut buf = vec![0u8; 65536];
        while let Ok((n, _)) = tablet.recv_from(&mut buf) {
            got.extend(decode(&buf[..n]).unwrap());
        }
        got
    };
    // Subscribing brings everything.
    send(Message::new("/subscribe", vec![]));
    let all = recv_all();
    assert!(all.iter().any(|m| m.addr == "/ch/8/fader"), "{}", all.len());
    // A fader moved by OSC changes the desk.
    send(Message::new("/ch/2/fader", vec![Arg::Float(-12.0)]));
    let back = recv_all();
    assert_eq!(console.settings().channels[1].fader, -12.0);
    assert!(
        back.iter()
            .any(|m| m.addr == "/ch/2/fader" && m.args == vec![Arg::Float(-12.0)])
    );
    // A change made elsewhere (the panel) reaches the subscriber.
    console.channel(4, &json!({"mute": true})).unwrap();
    let back = recv_all();
    assert!(
        back.iter()
            .any(|m| m.addr == "/ch/4/mute" && m.args == vec![Arg::Int(1)]),
        "{back:?}"
    );
    // A query.
    send(Message::new("/ch/2/fader", vec![]));
    let q = recv_all();
    assert!(q.iter().any(|m| m.addr == "/ch/2/fader/travel"));
    // Locked: refused, and the control sent back to where the desk is.
    console.lock(true);
    send(Message::new("/ch/2/fader", vec![Arg::Float(0.0)]));
    let back = recv_all();
    assert_eq!(console.settings().channels[1].fader, -12.0);
    assert!(back.iter().any(|m| m.addr == "/error"));
    assert!(
        back.iter()
            .any(|m| m.addr == "/ch/2/fader" && m.args == vec![Arg::Float(-12.0)])
    );
    console.lock(false);
    // Both written in the desk's audit as this sender's (§M.25).
    let log = console.audit().newest(20);
    let osc_lines: Vec<&Value> = log
        .iter()
        .filter(|l| l["user"] == "osc 127.0.0.1")
        .collect();
    assert!(osc_lines.iter().any(|l| l["ok"] == true), "{log:?}");
    assert!(
        osc_lines
            .iter()
            .any(|l| l["ok"] == false && l["error"] == "the desk is locked"),
        "{log:?}"
    );
    // Meters for those who ask.
    send(Message::new("/subscribe", vec![Arg::Str("meters".into())]));
    let mut buf = vec![0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(3);
    let ch = loop {
        assert!(Instant::now() < deadline, "no meters");
        let (n, _) = tablet.recv_from(&mut buf).unwrap();
        if let Some(m) = decode(&buf[..n])
            .unwrap()
            .into_iter()
            .find(|m| m.addr == "/meters/ch")
        {
            break m;
        }
    };
    assert_eq!(ch.args.len(), 8);
    drop(osc);
}

/// The `osc_client` events said on the desk, oldest first: (what, address, port).
fn client_events(console: &Console) -> Vec<(String, String, u64)> {
    let mut all = console.failure_events().newest(500);
    all.reverse();
    all.iter()
        .filter(|e| e["event"] == "osc_client")
        .map(|e| {
            (
                e["what"].as_str().unwrap_or("").to_owned(),
                e["address"].as_str().unwrap_or("").to_owned(),
                e["port"].as_u64().unwrap_or(0),
            )
        })
        .collect()
}

/// Who is on the port (§M.38): a sender listed with its last address and its count,
/// a subscriber with its meters and what is left of its subscription, a sender
/// forgotten the keep time after its last message; each come, gone, subscribed and
/// unsubscribed said, and the state's counts moved with them. With OSC off, nothing;
/// a sender not on the allow list is among the refused, not the clients.
#[test]
fn who_is_on_the_port() {
    let cfg = crate::engine::ConsoleConfig {
        name: "OSC clients test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    };
    let console = Arc::new(Console::start(cfg).unwrap());
    let off = json!({"port": null, "clients": [], "refused": []});
    assert_eq!(console.osc_clients(), off);
    assert_eq!(
        console.state()["osc"],
        json!({"port": null, "open": false, "clients": 0, "subscribers": 0})
    );
    // The keep time is a desk setting, 10 s to a day.
    assert!(
        console
            .desk(&json!({"osc_client_keep_s": 5}))
            .unwrap_err()
            .starts_with("osc_client_keep_s:")
    );
    console.desk(&json!({"osc_client_keep_s": 60})).unwrap();
    let keep = console.osc_client_keep();
    assert_eq!(keep, Duration::from_secs(60));
    let osc = Osc::start(console.clone(), 0, vec![]).unwrap();
    let tablet = UdpSocket::bind("127.0.0.1:0").unwrap();
    let me = tablet.local_addr().unwrap();
    let to = ("127.0.0.1", osc.port());
    let send = |m: Message| tablet.send_to(&encode(&m), to).unwrap();
    let until = |what: &str, ok: &dyn Fn(&Value) -> bool| -> Value {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let l = console.osc_clients();
            if ok(&l) {
                return l;
            }
            assert!(Instant::now() < deadline, "{what}: {l}");
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let counts = |clients: u64, subscribers: u64| json!({"port": osc.port(), "open": true, "clients": clients, "subscribers": subscribers});
    assert_eq!(console.state()["osc"], counts(0, 0));
    // Two queries: listed once, with the last one's address and both counted.
    let v0 = console.version();
    send(Message::new("/ch/1/mute", vec![]));
    send(Message::new("/ch/2/fader", vec![]));
    let l = until("two messages", &|l: &Value| {
        l["clients"][0]["messages"] == 2
    });
    assert_eq!(l["port"], osc.port());
    assert_eq!(l["clients"].as_array().unwrap().len(), 1, "{l}");
    let c = &l["clients"][0];
    assert_eq!(c["address"], "127.0.0.1");
    assert_eq!(c["port"], me.port());
    assert_eq!(c["last"], "/ch/2/fader");
    assert_eq!(c["subscriber"], false);
    assert_eq!(c["meters"], false);
    assert_eq!(c["subscribed_for_s"], Value::Null);
    assert_eq!(c["held"], false);
    assert!(c["first_heard"].as_u64().unwrap() <= c["last_heard"].as_u64().unwrap());
    assert!(c["ago_s"].as_f64().unwrap() >= 0.0);
    assert!(console.version() > v0, "a sender come moves the state");
    assert_eq!(console.state()["osc"], counts(1, 0));
    // A subscriber, with the meters.
    send(Message::new("/subscribe", vec![Arg::Str("meters".into())]));
    let l = until("subscribed", &|l: &Value| {
        l["clients"][0]["subscriber"] == true
    });
    let c = &l["clients"][0];
    assert_eq!(c["meters"], true);
    assert_eq!(c["last"], "/subscribe");
    let left = c["subscribed_for_s"].as_f64().unwrap();
    assert!(left > 0.0 && left <= SUBSCRIPTION.as_secs_f64(), "{left}");
    assert_eq!(console.state()["osc"], counts(1, 1));
    // Unsubscribed: still a sender.
    send(Message::new("/unsubscribe", vec![]));
    let l = until("unsubscribed", &|l: &Value| {
        l["clients"][0]["subscriber"] == false
    });
    assert_eq!(l["clients"][0]["messages"], 4);
    assert_eq!(l["clients"][0]["last"], "/unsubscribe");
    assert_eq!(console.state()["osc"], counts(1, 0));
    // Not forgotten before the keep time after its last message; forgotten then.
    osc.shared
        .sweep(Instant::now() + keep - Duration::from_secs(5), keep);
    assert_eq!(
        console.osc_clients()["clients"].as_array().unwrap().len(),
        1
    );
    osc.shared.sweep(Instant::now() + keep, keep);
    assert_eq!(console.osc_clients()["clients"], json!([]));
    assert_eq!(console.state()["osc"], counts(0, 0));
    let said: Vec<(String, String, u64)> = ["joined", "subscribed", "unsubscribed", "left"]
        .iter()
        .map(|w| {
            (
                (*w).to_owned(),
                "127.0.0.1".to_owned(),
                u64::from(me.port()),
            )
        })
        .collect();
    assert_eq!(client_events(&console), said);
    // Stopped: nothing.
    drop(osc);
    assert_eq!(console.osc_clients(), off);
    assert_eq!(console.state()["osc"]["port"], Value::Null);
    // A sender not on the allow list: refused, not a client, and nothing changed.
    let osc = Osc::start(console.clone(), 0, vec!["10.9.9.9".parse().unwrap()]).unwrap();
    let to = ("127.0.0.1", osc.port());
    for _ in 0..2 {
        let m = Message::new("/ch/1/mute", vec![Arg::Int(1)]);
        tablet.send_to(&encode(&m), to).unwrap();
    }
    let l = until("refused", &|l: &Value| l["refused"][0]["messages"] == 2);
    assert_eq!(l["refused"][0]["address"], "127.0.0.1");
    assert!(l["refused"][0]["last_heard"].as_u64().unwrap() > 0);
    assert_eq!(l["clients"], json!([]));
    assert!(!console.settings().channels[0].mute);
    drop(osc);
}

/// At most 64 senders: a new one forgets the one heard longest ago that isn't
/// subscribing. A sender is forgotten the keep time after its last message unless it
/// subscribes; a subscription not renewed ends (`unsubscribed`), and with nothing
/// heard for the keep time the sender goes too (`left`). The refused: the 16 heard
/// last, the newest first.
#[test]
fn senders_are_forgotten_oldest_first_and_after_the_keep_time() {
    let cfg = crate::engine::ConsoleConfig {
        name: "OSC book test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    };
    let console = Arc::new(Console::start(cfg).unwrap());
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let sh = Shared::new(console.clone(), socket, 0, vec![]);
    let t = Instant::now();
    let at = |i: u8| SocketAddr::from(([192, 168, 7, i], 9000));
    let ms = |n: u64| Duration::from_millis(n);
    let keep = Duration::from_secs(60);
    let listed = |a: SocketAddr| sh.book.lock_ok().clients.contains_key(&a);
    // The first heard subscribes.
    sh.heard(at(0), Some("/subscribe"), t);
    sh.subscribers.lock_ok().push(Subscriber {
        to: at(0),
        until: t + keep * 2,
        meters: false,
        welcome: None,
    });
    for i in 1..64u8 {
        sh.heard(at(i), Some("/ch/1/fader"), t + ms(u64::from(i)));
    }
    assert_eq!(sh.counts()["clients"], 64);
    assert_eq!(sh.counts()["subscribers"], 1);
    // One more: the one heard longest ago that isn't subscribing goes for it.
    sh.heard(at(64), Some("/ch/2/mute"), t + ms(100));
    assert_eq!(sh.counts()["clients"], 64);
    assert!(listed(at(0)) && !listed(at(1)) && listed(at(2)) && listed(at(64)));
    // Heard again: counted, not listed twice.
    sh.heard(at(64), Some("/ch/3/mute"), t + ms(200));
    let c = sh.book.lock_ok().clients[&at(64)].clone();
    assert_eq!((c.messages, c.last.as_str()), (2, "/ch/3/mute"));
    // Not yet the keep time after anyone's last message: all kept.
    sh.sweep(t + keep - Duration::from_secs(1), keep);
    assert_eq!(sh.counts()["clients"], 64);
    // The keep time after the last one's: all forgotten but the subscriber.
    sh.sweep(t + keep + ms(200), keep);
    assert_eq!(sh.counts()["clients"], 1);
    assert!(listed(at(0)));
    // Its subscription not renewed, nothing heard for the keep time: it goes too.
    sh.sweep(t + keep * 2, keep);
    assert_eq!(
        sh.counts(),
        json!({"port": 0, "open": true, "clients": 0, "subscribers": 0})
    );
    let said = client_events(&console);
    let what = |w: &str| said.iter().filter(|e| e.0 == w).count();
    assert_eq!((what("joined"), what("left")), (65, 65));
    assert_eq!(said[64].0, "left");
    assert_eq!(said[64].1, "192.168.7.1");
    let n = said.len();
    assert_eq!(said[n - 2].0, "unsubscribed");
    assert_eq!(said[n - 1].0, "left");
    assert_eq!(said[n - 1].1, "192.168.7.0");
    // The refused: the 16 heard last, the newest first, each counted.
    for i in 0..20u8 {
        sh.refused(IpAddr::from([8, 8, 8, i]), t);
    }
    sh.refused(IpAddr::from([8, 8, 8, 5]), t + ms(10));
    let l = sh.clients_json(t + Duration::from_secs(2));
    let refused = l["refused"].as_array().unwrap();
    assert_eq!(refused.len(), MAX_REFUSED);
    assert_eq!(refused[0]["address"], "8.8.8.5");
    assert_eq!(refused[0]["messages"], 2);
    assert_eq!(refused[0]["ago_s"], 2.0);
    assert_eq!(refused[1]["address"], "8.8.8.19");
    assert!(!refused.iter().any(|r| r["address"] == "8.8.8.3"));
    assert_eq!(l["clients"], json!([]));
}

/// A port without its threads, for a desk of four channels.
fn shared(name: &str) -> Shared {
    let cfg = crate::engine::ConsoleConfig {
        name: name.into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    };
    let console = Arc::new(Console::start(cfg).unwrap());
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    Shared::new(console, socket, 0, vec![])
}

/// One packet can't hold the port: a bundle's messages are done up to a number, and a
/// query that finds nothing spends its address's budget too, so the rest aren't looked up.
#[test]
fn one_packet_cannot_hold_the_port() {
    let sh = shared("OSC packet test");
    let from: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let nothing = vec![Message::new("/nothing", vec![]); 5000];
    assert!(sh.packet(&nothing, from) <= MAX_MESSAGES);
    // As many queries as the budget has room for, and no more.
    let room = (ANSWER_BURST / QUERY_COST as f64) as usize;
    let ip: SocketAddr = "192.168.7.9:9000".parse().unwrap();
    let looked = (0..room * 4).filter(|_| sh.may_query(ip)).count();
    assert!((room..room * 2).contains(&looked), "{looked}");
}

/// One address has a few of the subscribers' places, not all; another still gets one.
#[test]
fn one_address_cannot_take_every_subscription() {
    let sh = shared("OSC places test");
    let at = |ip: u8, port: u16| SocketAddr::from(([127, 0, 0, ip], port));
    let subscribe = Message::new("/subscribe", vec![]);
    for port in 1..=6 {
        sh.handle(&subscribe, at(1, port));
    }
    assert_eq!(sh.subscribing().len(), MAX_SUBSCRIBERS_PER_ADDRESS);
    // A renewal is no new place.
    sh.handle(&subscribe, at(1, 1));
    sh.handle(&subscribe, at(2, 1));
    let subs = sh.subscribing();
    assert_eq!(subs.len(), MAX_SUBSCRIBERS_PER_ADDRESS + 1);
    assert!(subs.contains(&at(1, 1)) && subs.contains(&at(2, 1)));
}

/// The state says when any sender on the network is listened to.
#[test]
fn a_port_without_an_allow_list_says_it_is_open() {
    let mut sh = shared("OSC open test");
    assert_eq!(sh.counts()["open"], true);
    sh.allow = vec!["192.168.7.1".parse().unwrap()];
    assert_eq!(sh.counts()["open"], false);
}
