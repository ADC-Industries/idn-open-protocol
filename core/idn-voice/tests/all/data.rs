//! App data end to end over the WebSocket: a request and its answer in no channel with
//! voice and messaging off, each refusal, long messages in pieces both ways, pushes to
//! every session of a person, and what the site's program is told of sessions.

use crate::handsets::{handset, provision, server};
use crate::voice::{Client, login};
use futures_util::StreamExt as _;
use idn_common::code::{Code, Refusal};
use idn_common::sync::LockOk as _;
use idn_voice::model::Settings;
use idn_voice::{DataAnswer, DataFrom, DataHost, DataReply, DataRequest, SessionEvent, Voice};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The site's program: answers by the topic, and keeps what it was told.
#[derive(Default)]
pub(crate) struct Program {
    asked: Mutex<Vec<DataRequest>>,
    sessions: Mutex<Vec<(SessionEvent, DataFrom)>>,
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

    let push = |topic: &str, payload: &str| v.send_data(&["nobody".into()], topic, payload);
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
/// resume has none, now or later. The program is told of each session in order.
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
    assert_eq!(sent.join().unwrap(), Ok(2));
    for b in [&mut b1, &mut b2] {
        let m = json!({"t": "data", "topic": "news", "payload": "hi"});
        assert_eq!(b.wait("data").await, m);
    }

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
    assert_eq!(
        v.send_data(std::slice::from_ref(&key), "news", "missed"),
        Ok(0)
    );
    let mut h = handset(addr, &cred, &format!("?resume={token}")).await;
    assert_eq!(h.hello["resumed"], true);
    assert_eq!(
        v.send_data(std::slice::from_ref(&key), "news", "got"),
        Ok(1)
    );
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
