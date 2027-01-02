//! App data end to end over the WebSocket: a request and its answer in no channel with
//! voice and messaging off, each refusal, long messages in pieces both ways, pushes to
//! every session of a person, those kept until acknowledged, and what the site's program
//! is told of sessions and pushes.

use crate::handsets::{handset, provision, server};
use crate::voice::{Client, login};
use futures_util::StreamExt as _;
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice::model::Settings;
use idn_voice::{
    DataAnswer, DataDelivery, DataFrom, DataHost, DataReply, DataRequest, PushState, SessionEvent,
    Voice,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The site's program: answers by the topic, and keeps what it was told.
#[derive(Default)]
pub(crate) struct Program {
    asked: Mutex<Vec<DataRequest>>,
    sessions: Mutex<Vec<(SessionEvent, DataFrom)>>,
    delivered: Mutex<Vec<DataDelivery>>,
}

impl Program {
    /// What it was told of pushes, once that is `n` things.
    async fn told(&self, n: usize) -> Vec<(u64, u64, PushState)> {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let told = self.delivered.lock_ok().clone();
            if told.len() >= n {
                return told.iter().map(|d| (d.push, d.session, d.state)).collect();
            }
            assert!(tokio::time::Instant::now() < end, "{told:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl DataHost for Program {
    fn request(&self, r: DataRequest, answer: DataReply) {
        let ok = |payload| DataAnswer {
            status: "ok".into(),
            payload,
        };
        match r.topic.as_str() {
            "echo" => answer.send(ok(Some(r.payload.clone()))),
            "plain" => answer.send(ok(None)),
            "much" => answer.send(ok(Some("x".repeat(20_000)))),
            "no" => answer.refuse(Code::NotAllowed.why("not yours")),
            "late" => {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    answer.send(ok(None));
                });
            }
            _ => drop(answer),
        }
        self.asked.lock_ok().push(r);
    }
    fn session(&self, what: SessionEvent, who: DataFrom) {
        self.sessions.lock_ok().push((what, who));
    }
    fn delivered(&self, d: DataDelivery) {
        self.delivered.lock_ok().push(d);
    }
}

fn set(v: &Voice, f: impl FnOnce(&mut Settings)) {
    let mut s = v.hub.settings();
    f(&mut s);
    v.hub.put_settings(s).unwrap();
}

/// The code and the `ref` of the refusal request `m` gets.
async fn refused(c: &mut Client, m: Value) -> (String, Value) {
    c.send(m).await;
    let e = c.wait("error").await;
    assert_eq!(e["what"], "data", "{e}");
    (e["code"].as_str().unwrap().to_owned(), e["ref"].clone())
}

fn ask(id: impl Into<Value>, topic: &str, payload: &str) -> Value {
    let id: Value = id.into();
    json!({"t": "data", "id": id, "topic": topic, "payload": payload})
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_is_answered_whatever_else_is_off() {
    let (addr, v, _told) = server().await;
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    assert_eq!(b.hello["features"]["data"], true);
    assert_eq!(b.hello["link"]["data_max_bytes"], 16_384);
    assert_eq!(b.hello["link"]["data_piece_bytes"], 4096);
    let none = refused(&mut b, ask(1, "echo", "x")).await;
    assert_eq!(none, ("not_running".into(), json!(1)));

    let program = Arc::new(Program::default());
    v.set_data_host(Some(program.clone()));
    set(&v, |s| (s.voice_on, s.messaging_on) = (false, false));
    b.send(ask(7, "echo", "hi")).await;
    assert_eq!(
        b.wait("data_answer").await,
        json!({"t": "data_answer", "id": 7, "status": "ok", "payload": "hi"})
    );
    b.send(ask("a-1", "plain", "")).await;
    assert_eq!(
        b.wait("data_answer").await,
        json!({"t": "data_answer", "id": "a-1", "status": "ok"})
    );
    let asked = program.asked.lock_ok().clone();
    assert_eq!((asked[0].id.as_str(), asked[1].id.as_str()), ("7", "a-1"));
    assert_eq!(asked[0].from.key, "bob");
    assert_eq!(asked[0].from.session, b.sid);

    // The site's switch: told, refused both ways, and on again at once.
    b.held.clear();
    set(&v, |s| s.data_on = false);
    assert_eq!(b.wait("features").await["data"], false);
    let off = refused(&mut b, ask(8, "echo", "x")).await;
    assert_eq!(off, ("turned_off".into(), json!(8)));
    let e = v.send_data(&["bob".into()], "t", "x").unwrap_err();
    assert_eq!(e.code, Code::TurnedOff);
    set(&v, |s| s.data_on = true);
    assert_eq!(b.wait("features").await["data"], true);
    b.send(ask(9, "echo", "x")).await;
    assert_eq!(b.wait("data_answer").await["id"], 9);
}

#[tokio::test(flavor = "multi_thread")]
async fn each_refusal_has_its_code() {
    let (addr, v, _told) = server().await;
    v.set_data_host(Some(Arc::new(Program::default())));
    set(&v, |s| (s.data_timeout_s, s.data_max_bytes) = (1, 1024));
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let long = "x".repeat(1025);
    for (m, code) in [
        (ask(1, "echo", &long), "too_large"),
        (ask(2, "much", "x"), "too_large"),
        (ask(3, "no spaces", "x"), "bad_request"),
        (
            json!({"t": "data", "id": 4, "topic": "echo"}),
            "bad_request",
        ),
        (ask(5, "no", "x"), "not_allowed"),
        (ask(6, "never", "x"), "timeout"),
        (ask(7, "late", "x"), "timeout"),
    ] {
        let id = m["id"].clone();
        assert_eq!(refused(&mut b, m).await, (code.to_owned(), id));
    }
    let e = refused(&mut b, ask(json!({}), "echo", "x")).await;
    assert_eq!(e, ("bad_request".into(), Value::Null));
    // The late answer is dropped, and other commands never waited for one.
    b.send(ask(8, "never", "x")).await;
    b.send(json!({"t": "ping"})).await;
    b.wait("pong").await;
    assert!(b.held.iter().all(|m| m["t"] != "error"));
    assert_eq!(b.wait("error").await["ref"], 8);
    assert!(b.held.iter().all(|m| m["t"] != "data_answer"));

    set(&v, |s| s.data_per_min = 10);
    let mut b = Client::connect(addr, &bob, "").await;
    for i in 0..10 {
        b.send(ask(i, "plain", "")).await;
        b.wait("data_answer").await;
    }
    let e = refused(&mut b, ask(10, "plain", "")).await;
    assert_eq!(e, ("too_many".into(), json!(10)));

    let push = |topic: &str, payload: &str| {
        let sent = v.send_data(&["nobody".into()], topic, payload);
        sent.map(|d| d.sessions)
    };
    let code = |r: Result<usize, Refusal>| r.unwrap_err().code;
    assert_eq!(code(push("no spaces", "x")), Code::BadRequest);
    assert_eq!(code(push("t", &long)), Code::TooLarge);
    assert_eq!(push("t", "x"), Ok(0));
    // A guest is nobody the program knows.
    let mut g = Client::connect(addr, "", "?guest=Gil").await;
    let e = refused(&mut g, ask(1, "echo", "x")).await;
    assert_eq!(e.0, "not_signed_in");
    assert!(v.data_sessions().iter().all(|(f, _)| f.key == "bob"));
}

/// A long request in pieces, one unfinished before it, and its answer in pieces.
#[tokio::test(flavor = "multi_thread")]
async fn long_messages_go_in_pieces_both_ways() {
    let (addr, v, _told) = server().await;
    let program = Arc::new(Program::default());
    v.set_data_host(Some(program.clone()));
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let payload = "é\"x".repeat(3000);
    let text = ask(1, "echo", &payload).to_string();
    let chars: Vec<char> = text.chars().collect();
    let parts: Vec<String> = chars.chunks(2000).map(|c| c.iter().collect()).collect();
    let part = |n: u32, i: usize| json!({"t": "data_part", "n": n, "i": i, "of": parts.len(), "s": parts[i]});
    b.send(part(0, 0)).await;
    b.send(part(0, 1)).await;
    for i in 0..parts.len() {
        b.send(part(1, i)).await;
        // (Other messages go between them.)
        b.send(json!({"t": "ping"})).await;
    }
    let first = b.wait("data_part").await;
    let of = first["of"].as_u64().unwrap();
    assert!(of >= 3, "{of}");
    let mut whole = first["s"].as_str().unwrap().to_owned();
    for i in 1..of {
        let p = b.wait("data_part").await;
        assert_eq!((&p["n"], &p["i"]), (&first["n"], &json!(i)));
        assert!(p["s"].as_str().unwrap().len() <= 4096);
        whole.push_str(p["s"].as_str().unwrap());
    }
    let a: Value = serde_json::from_str(&whole).unwrap();
    assert_eq!((&a["t"], &a["id"]), (&json!("data_answer"), &json!(1)));
    assert_eq!(a["payload"], payload.as_str());
    assert_eq!(program.asked.lock_ok().len(), 1);
}

/// Pushes reach each connected session of a person, from any thread; a session waiting to
/// resume has none, now or later, where its client doesn't acknowledge them. The program is told of each session in order.
#[tokio::test(flavor = "multi_thread")]
async fn pushes_reach_connected_sessions_and_the_program_knows_them() {
    let (addr, v, _told) = server().await;
    let program = Arc::new(Program::default());
    v.set_data_host(Some(program.clone()));
    let bob = login(addr, "bob").await;
    let ann = login(addr, "ann").await;
    let mut b1 = Client::connect(addr, &bob, "").await;
    let mut b2 = Client::connect(addr, &bob, "").await;
    let voice = v.clone();
    let sent = std::thread::spawn(move || voice.send_data(&["bob".into()], "news", "hi"));
    let sent = sent.join().unwrap().unwrap();
    assert_eq!((sent.sessions, sent.kept), (2, 0));
    for b in [&mut b1, &mut b2] {
        let m = json!({"t": "data", "topic": "news", "payload": "hi"});
        assert_eq!(b.wait("data").await, m);
        assert!(b.hello["data_from"].is_null());
    }
    // A client that doesn't acknowledge: no more is known, and that is said at once.
    let told = program.told(2).await;
    for b in [&b1, &b2] {
        let sid = b.sid;
        assert!(
            told.contains(&(sent.push, sid, PushState::NoAck)),
            "{told:?}"
        );
    }
    assert_eq!(v.data_state(sent.push).unwrap().len(), 2);
    assert!(v.data_state(sent.push - 1).is_none());

    let (id, cred) = provision(addr, &ann, "Truck 5").await;
    let key = format!("handset:{id}");
    let h = handset(addr, &cred, "").await;
    let (sid, token) = (h.sid, h.hello["resume"].as_str().unwrap().to_owned());
    drop(h);
    let mine = |v: &Voice| {
        let all = v.data_sessions();
        all.iter().find(|(f, _)| f.key == key).map(|(_, on)| *on)
    };
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while mine(&v) != Some(false) {
        assert!(tokio::time::Instant::now() < end, "still connected");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let missed = v.send_data(std::slice::from_ref(&key), "news", "missed");
    let missed = missed.unwrap();
    assert_eq!((missed.sessions, missed.kept), (0, 0));
    assert!(v.data_state(missed.push).unwrap().is_empty());
    let mut h = handset(addr, &cred, &format!("?resume={token}")).await;
    assert_eq!(h.hello["resumed"], true);
    let got = v.send_data(std::slice::from_ref(&key), "news", "got");
    assert_eq!(got.unwrap().sessions, 1);
    assert_eq!(h.wait("data").await["payload"], "got");
    h.send(json!({"t": "bye"})).await;
    while h.ws.next().await.is_some_and(|m| m.is_ok()) {}
    let of_handset = || -> Vec<SessionEvent> {
        let told = program.sessions.lock_ok();
        told.iter()
            .filter(|(_, f)| f.key == key && f.session == sid)
            .map(|(what, _)| *what)
            .collect()
    };
    while of_handset().len() < 3 {
        assert!(tokio::time::Instant::now() < end, "{:?}", of_handset());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    use SessionEvent::{Ended, Resumed, Started};
    assert_eq!(of_handset(), [Started, Resumed, Ended]);
    assert_eq!(mine(&v), None);
    assert_eq!(v.hub.status()["data_dropped"], 0);
}

/// Once `key`'s session is as asked: connected, waiting to resume (`Some(false)`), gone.
async fn until_on(v: &Voice, key: &str, on: Option<bool>) {
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let all = v.data_sessions();
        let now = all.iter().find(|(f, _)| f.key == key).map(|(_, on)| *on);
        if now == on {
            return;
        }
        assert!(tokio::time::Instant::now() < end, "{now:?}, not {on:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A handset whose client acknowledges: what it didn't acknowledge before its link was
/// lost, and what was pushed while it was away, is there as it resumes, in order, each
/// with its number; the program learns that each was delivered.
#[tokio::test(flavor = "multi_thread")]
async fn a_handset_back_has_the_pushes_it_missed() {
    let (addr, v, _told) = server().await;
    let program = Arc::new(Program::default());
    v.set_data_host(Some(program.clone()));
    let ann = login(addr, "ann").await;
    let (id, cred) = provision(addr, &ann, "Truck 5").await;
    let key = format!("handset:{id}");
    let push = |p: &str| {
        let sent = v.send_data(std::slice::from_ref(&key), "news", p);
        sent.unwrap()
    };
    let mut h = handset(addr, &cred, "?data_ack=1").await;
    let sid = h.sid;
    let had = push("0");
    assert_eq!(
        h.wait("data").await,
        json!({"t": "data", "seq": 1, "topic": "news", "payload": "0"})
    );
    h.send(json!({"t": "data_ack", "seq": [1]})).await;
    assert_eq!(
        program.told(1).await,
        [(had.push, sid, PushState::Delivered)]
    );

    // (Read, never acknowledged: its word was lost with the link.)
    let mut sent = vec![push("1")];
    assert_eq!((sent[0].sessions, sent[0].kept), (1, 0));
    assert_eq!(h.wait("data").await["seq"], 2);
    let word = |k: &str| h.hello[k].as_str().unwrap().to_owned();
    let (token, from) = (word("resume"), word("data_from"));
    drop(h);
    until_on(&v, &key, Some(false)).await;
    for p in ["2", "3"] {
        let d = push(p);
        assert_eq!((d.sessions, d.kept), (0, 1));
        sent.push(d);
    }
    assert_eq!(
        v.data_state(sent[2].push).unwrap()[0].state,
        PushState::Waiting
    );
    let back = format!("?resume={token}&data_ack=1&data_from={from}");
    let mut h = handset(addr, &cred, &back).await;
    assert_eq!(h.hello["resumed"], true);
    assert_eq!(h.hello["data_from"], from.as_str());
    for (seq, p) in [(2, "1"), (3, "2"), (4, "3")] {
        let m = h.wait("data").await;
        assert_eq!((&m["seq"], &m["payload"]), (&json!(seq), &json!(p)));
    }
    h.send(json!({"t": "data_ack", "seq": [2, 3, 4]})).await;
    let told = program.told(4).await;
    let want = sent.iter().map(|d| (d.push, sid, PushState::Delivered));
    assert_eq!(told[1..], want.collect::<Vec<_>>());
    assert_eq!(v.hub.status()["data_dropped"], 0);

    // Signed off with one not acknowledged: not kept for anyone.
    let last = push("4");
    h.send(json!({"t": "bye"})).await;
    let told = program.told(5).await;
    assert_eq!(told[4], (last.push, sid, PushState::NotInTime));
}

/// A site user's sessions don't resume: their app, back with its stream's name, has what
/// was pushed meanwhile on its new session. Back without it, or not in time, it has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_s_app_back_on_a_new_session_has_what_it_missed() {
    let (addr, v, _told) = server().await;
    let program = Arc::new(Program::default());
    v.set_data_host(Some(program.clone()));
    let bob = login(addr, "bob").await;
    let b = Client::connect(addr, &bob, "?data_ack=1").await;
    let (sid, from) = (b.sid, b.hello["data_from"].as_str().unwrap().to_owned());
    drop(b);
    until_on(&v, "bob", None).await;
    let d = v.send_data(&["bob".into()], "news", "hi").unwrap();
    assert_eq!((d.sessions, d.kept), (0, 1));
    let again = format!("?data_ack=1&data_from={from}");
    let mut b = Client::connect(addr, &bob, &again).await;
    assert_ne!(b.sid, sid);
    let m = b.wait("data").await;
    assert_eq!((&m["seq"], &m["payload"]), (&json!(1), &json!("hi")));
    b.send(json!({"t": "data_ack", "seq": [1]})).await;
    let want = (d.push, sid, PushState::Delivered);
    assert_eq!(program.told(1).await, [want]);

    // The shortest time a site can set, past it: dropped, counted, and the program told.
    set(&v, |s| s.data_keep_s = 1);
    drop(b);
    until_on(&v, "bob", None).await;
    let late = v.send_data(&["bob".into()], "news", "late").unwrap();
    assert_eq!(late.kept, 1);
    let told = program.told(2).await;
    assert_eq!((told[1].0, told[1].2), (late.push, PushState::NotInTime));
    assert_eq!(v.hub.status()["data_dropped"], 1);
    // None kept at all: as for a client that doesn't acknowledge.
    set(&v, |s| s.data_keep_s = 0);
    let mut b = Client::connect(addr, &bob, &again).await;
    let d = v.send_data(&["bob".into()], "news", "now").unwrap();
    assert_eq!((d.sessions, d.kept), (1, 0));
    assert!(b.wait("data").await["seq"].is_null());
    let told = program.told(3).await;
    assert_eq!(told[2], (d.push, b.sid, PushState::NoAck));
}

/// A program that panics in its calls, or lets go of Voice in one: Voice goes on, its
/// sessions and its tick with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_that_fails_takes_nothing_with_it() {
    struct Panics;
    impl DataHost for Panics {
        fn request(&self, _: DataRequest, _: DataReply) {
            panic!("in a request");
        }
        fn session(&self, _: SessionEvent, _: DataFrom) {
            panic!("told of a session");
        }
    }
    /// Voice lets go of it when it is first told of a session.
    struct Leaves(Mutex<Option<Voice>>);
    impl DataHost for Leaves {
        fn request(&self, _: DataRequest, _: DataReply) {}
        fn session(&self, _: SessionEvent, _: DataFrom) {
            let v = self.0.lock_ok().take();
            if let Some(v) = v {
                v.clear_data_host();
            }
        }
    }
    let (addr, v, _told) = server().await;
    set(&v, |s| s.data_timeout_s = 1);
    v.set_data_host(Some(Arc::new(Panics)));
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    let e = refused(&mut b, ask(1, "echo", "x")).await;
    assert_eq!(e, ("timeout".into(), json!(1)));
    b.send(json!({"t": "ping"})).await;
    b.wait("pong").await;
    // Its end is noticed: the session is let go though the program panics at that too.
    b.send(json!({"t": "bye"})).await;
    while b.ws.next().await.is_some_and(|m| m.is_ok()) {}
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while !v.data_sessions().is_empty() {
        assert!(tokio::time::Instant::now() < end, "still a session");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    v.set_data_host(Some(Arc::new(Leaves(Mutex::new(Some(v.clone()))))));
    let mut b = Client::connect(addr, &bob, "").await;
    let e = refused(&mut b, ask(2, "echo", "x")).await;
    assert_eq!(e, ("not_running".into(), json!(2)));
    // (And the next session finds nothing held.)
    let mut b = Client::connect(addr, &bob, "").await;
    let e = refused(&mut b, ask(3, "echo", "x")).await;
    assert_eq!(e, ("not_running".into(), json!(3)));
}
