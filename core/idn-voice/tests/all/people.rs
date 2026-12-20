//! People the site's program signs in (idn-voice.md §V.13) end to end: a person signed in
//! by the WebSocket's first message (`?auth=first`) or its Bearer, with the channels and
//! talk rights its assignment gives and its default talk channel; never a site user of
//! the same name; given again with a new credential (the old one's sessions end) or with
//! it kept (its sessions follow); withdrawn; and the direct-talk rules an assignment sets.

use crate::handsets::{call, handset, server};
use crate::voice::{Client, login, make_channel};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;

/// `METHOD path body` as an administrator (`cookie`): (status, body).
async fn as_admin(
    addr: SocketAddr,
    cookie: &str,
    method: &str,
    path: &str,
    body: Value,
) -> (u16, Value) {
    call(addr, method, path, &[("Cookie", cookie)], &body).await
}

/// A WebSocket upgraded with `?auth=first`, its first message `first` sent.
async fn first_message(addr: SocketAddr, first: Value) -> crate::voice::Ws {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/voice/ws?auth=first"))
        .await
        .unwrap();
    ws.send(Message::Text(first.to_string().into()))
        .await
        .unwrap();
    ws
}

/// A person's connection, signed in by its first message.
async fn person(addr: SocketAddr, credential: &str) -> Client {
    let ws = first_message(addr, json!({"t": "auth", "credential": credential})).await;
    let mut c = Client {
        ws,
        sid: 0,
        held: vec![],
        frames: vec![],
        hello: Value::Null,
    };
    let h = c.wait("hello").await;
    c.sid = h["sid"].as_u64().unwrap();
    c.hello = h;
    c
}

/// What a connection signing in by its first message is answered: its first JSON
/// message.
async fn refused(addr: SocketAddr, first: Value) -> Value {
    let mut ws = first_message(addr, first).await;
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) => return serde_json::from_str(&t).unwrap(),
            Ok(Some(Ok(_))) => {}
            other => panic!("no answer: {other:?}"),
        }
    }
}

/// The ids of the next `n` `joined`, with their `may_talk`, sorted.
async fn joined(c: &mut Client, n: usize) -> Vec<(u64, bool)> {
    let mut out = Vec::new();
    for _ in 0..n {
        let j = c.wait("joined").await;
        out.push((
            j["channel"].as_u64().unwrap(),
            j["may_talk"].as_bool().unwrap(),
        ));
    }
    out.sort();
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_signs_in_by_its_first_message_with_its_channels_and_rights() {
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let dispatch = make_channel(
        addr,
        &ann,
        json!({"name": "Dispatch", "kind": "walkie", "access": "auth", "allow": [{"role": "dispatcher"}]}),
    )
    .await;
    let yard = make_channel(
        addr,
        &ann,
        json!({"name": "Yard A", "kind": "walkie", "access": "auth", "allow": [{"role": "crew"}]}),
    )
    .await;
    // An Auth channel for the site user "Lee Ann" alone.
    let ops = make_channel(
        addr,
        &ann,
        json!({"name": "Ops", "kind": "walkie", "access": "auth", "allow": [{"user": "Lee Ann"}]}),
    )
    .await;
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        json!({"person": {
            "id": "U17", "name": "Lee Ann", "roles": ["dispatcher"],
            "channels": ["Dispatch", {"name": "yard a", "talk": false}, "Nowhere"],
            "talk_default": "Dispatch",
        }, "ttl_s": 3600}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(
        r["person"],
        json!({"id": "U17", "name": "Lee Ann", "key": "person:U17"})
    );
    let cred = r["credential"].as_str().unwrap().to_owned();
    assert!(cred.starts_with("idnp1."));
    assert!(!cred.contains("U17"));
    assert_eq!(r["channels"], json!(["Dispatch", "Yard A"]));
    assert_eq!(r["past_gates"], json!(["Dispatch", "Yard A"]));
    assert_eq!(r["unknown_channels"], json!(["Nowhere"]));
    let expires = r["expires_ms"].as_i64().unwrap();

    // Signed in by its first message: who the program said, never an administrator.
    let mut p = person(addr, &cred).await;
    let me = &p.hello["me"];
    assert_eq!(me["name"], "Lee Ann");
    assert_eq!(me["key"], "person:U17");
    assert_eq!(me["person"], json!({"id": "U17", "name": "Lee Ann"}));
    assert_eq!(me["roles"], json!(["dispatcher"]));
    assert_eq!(me["admin"], false);
    assert!(me["handset"].is_null());
    assert_eq!(me["talk_default"].as_u64(), Some(dispatch));
    assert!(p.hello.get("resume").is_none());
    // Its channels joined past their gates: Yard A to listen in only.
    assert_eq!(
        joined(&mut p, 2).await,
        vec![(dispatch, true), (yard, false)]
    );
    p.send(json!({"t": "talk", "on": true, "channel": yard}))
        .await;
    assert_eq!(
        p.wait("error").await["error"],
        "you can't talk in this channel"
    );
    p.send(json!({"t": "talk", "on": true, "channel": dispatch}))
        .await;
    while p.wait("talking").await["on"] != true {}
    p.send(json!({"t": "talk", "on": false})).await;
    // A user entry names a site user: not a person of that name.
    p.send(json!({"t": "join", "channel": ops})).await;
    assert_eq!(
        p.wait("error").await["error"],
        "not allowed in this channel"
    );

    // Presence: the person among `people`, not among the site's users.
    let s = v.hub.status();
    assert_eq!(
        s["people"],
        json!([{"id": "U17", "name": "Lee Ann", "key": "person:U17"}])
    );
    assert!(
        !s["users"]
            .as_array()
            .unwrap()
            .iter()
            .any(|u| u == "Lee Ann")
    );
    let (st, list) = as_admin(addr, &ann, "GET", "/voice/api/people", json!({})).await;
    assert_eq!(st, 200);
    assert_eq!(list[0]["id"], "U17");
    assert_eq!(list[0]["connected"], 1);
    assert_eq!(list[0]["expires_ms"].as_i64(), Some(expires));
    // (As given: the names are looked up as the channels are when they count.)
    assert_eq!(
        list[0]["channels"][1],
        json!({"name": "yard a", "talk": false})
    );

    // A second session of the same person (another tab), by its Bearer this time.
    let p2 = handset(addr, &cred, "").await;
    assert_eq!(p2.hello["me"]["key"], "person:U17");
    p.send(json!({"t": "ping"})).await;
    p.wait("pong").await;

    // Anything but `auth` first is refused; so is a credential not this site's.
    let e = refused(addr, json!({"t": "ping"})).await;
    assert_eq!(
        e,
        json!({"t": "error", "what": "auth", "error": "the first frame is auth"})
    );
    let e = refused(
        addr,
        json!({"t": "auth", "credential": "idnp1.pxxxxx.nope"}),
    )
    .await;
    assert_eq!(e["what"], "auth");
    assert!(e["error"].as_str().unwrap().starts_with("not a sign-in"));

    // Not for anyone but an administrator or the program.
    let bob = login(addr, "bob").await;
    let (st, _) = as_admin(
        addr,
        &bob,
        "POST",
        "/voice/api/person",
        json!({"person": {"id": "U18", "name": "X"}}),
    )
    .await;
    assert_eq!(st, 403);
    // A time outside the site's range: refused, nothing changed.
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        json!({"person": {"id": "U18", "name": "X"}, "ttl_s": 5}),
    )
    .await;
    assert_eq!(st, 400, "{r}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_given_again_has_a_new_credential_or_keeps_its_own() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let a = make_channel(
        addr,
        &ann,
        json!({"name": "A", "kind": "walkie", "access": "auth", "allow": []}),
    )
    .await;
    let b = make_channel(
        addr,
        &ann,
        json!({"name": "B", "kind": "walkie", "access": "auth", "allow": []}),
    )
    .await;
    let give = |channels: Value, keep: bool| {
        let mut body = json!({"person": {"id": "D5", "name": "Kim", "channels": channels}});
        if keep {
            body["credential"] = json!("keep");
        }
        body
    };
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        give(json!(["A"]), false),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let first = r["credential"].as_str().unwrap().to_owned();
    let mut p1 = person(addr, &first).await;
    assert_eq!(joined(&mut p1, 1).await, vec![(a, true)]);

    // Given again: a new credential; the old one's session ends and it signs in no more.
    let (_, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        give(json!(["A"]), false),
    )
    .await;
    let second = r["credential"].as_str().unwrap().to_owned();
    assert_ne!(first, second);
    assert_eq!(p1.wait("bye").await["why"], "your sign-in was replaced");
    let e = refused(addr, json!({"t": "auth", "credential": first})).await;
    assert_eq!(e["what"], "auth");
    let mut p2 = person(addr, &second).await;
    assert_eq!(joined(&mut p2, 1).await, vec![(a, true)]);

    // Given again keeping its credential: the session stays, its channels follow.
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        give(json!([{"name": "A", "talk": false}, "B"]), true),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    assert!(r["credential"].is_null());
    assert_eq!(joined(&mut p2, 1).await, vec![(b, true)]);
    let ch = p2.wait("channels").await;
    let talk_in_a = ch["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_u64() == Some(a))
        .map(|c| c["may_talk"].clone());
    assert_eq!(talk_in_a, Some(json!(false)));
    p2.send(json!({"t": "talk", "on": true, "channel": a}))
        .await;
    assert_eq!(
        p2.wait("error").await["error"],
        "you can't talk in this channel"
    );
    // The same credential still signs in.
    let p3 = person(addr, &second).await;
    assert_eq!(p3.hello["me"]["key"], "person:D5");

    // Withdrawn: its sessions end, it is forgotten.
    let (st, _) = as_admin(addr, &ann, "DELETE", "/voice/api/person/D5", json!({})).await;
    assert_eq!(st, 200);
    assert_eq!(p2.wait("bye").await["why"], "your sign-in was withdrawn");
    let (_, list) = as_admin(addr, &ann, "GET", "/voice/api/people", json!({})).await;
    assert_eq!(list, json!([]));
    let (st, _) = as_admin(addr, &ann, "DELETE", "/voice/api/person/D5", json!({})).await;
    assert_eq!(st, 404);
}

/// Drivers whose assignment says `instant_from: dispatch`, `talk_to: nobody`, `call_to:
/// dispatch`: no instant talk or call to another driver, a call to dispatch rings, and
/// dispatch talks to them straight away; their own setting can't change it.
#[tokio::test(flavor = "multi_thread")]
async fn direct_rules_keep_drivers_to_dispatch() {
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let yard = make_channel(
        addr,
        &ann,
        json!({"name": "Yard", "kind": "walkie", "access": "open"}),
    )
    .await;
    let rules = json!({"instant_from": "dispatch", "talk_to": "nobody", "call_to": "dispatch"});
    let mut trucks = Vec::new();
    for (truck, id) in [("Truck 1", "D1"), ("Truck 2", "D2")] {
        let (st, r) = as_admin(
            addr,
            &ann,
            "POST",
            "/voice/api/handsets",
            json!({"name": truck, "issue": "credential"}),
        )
        .await;
        assert_eq!(st, 200, "{r}");
        let cred = r["credential"].as_str().unwrap().to_owned();
        let (st, r) = as_admin(
            addr,
            &ann,
            "POST",
            "/voice/api/driver",
            json!({"handset": truck, "driver": {
                "id": id, "name": format!("Driver {id}"), "roles": ["driver"],
                "channels": ["Yard"], "talk_default": "Yard", "direct": rules,
            }}),
        )
        .await;
        assert_eq!(st, 200, "{r}");
        assert_eq!(r["handset"]["driver"]["direct"], rules);
        trucks.push(handset(addr, &cred, "").await);
    }
    // A misspelt rule is refused, not ignored.
    let (st, _) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/driver",
        json!({"handset": "Truck 1", "driver": {"id": "D1", "name": "Driver D1", "direct": {"talk_too": "nobody"}}}),
    )
    .await;
    assert!(st == 400 || st == 422, "{st}");
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        json!({"person": {"id": "P1", "name": "Desk", "dispatch": true}}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let mut desk = person(addr, r["credential"].as_str().unwrap()).await;
    assert_eq!(desk.hello["me"]["dispatch"], true);
    let [t1, t2] = &mut trucks[..] else {
        unreachable!()
    };
    assert_eq!(
        t1.hello["settings"],
        json!({"instant_from": "dispatch", "instant_fixed": true})
    );
    assert_eq!(t1.hello["me"]["talk_default"].as_u64(), Some(yard));

    // No instant talk, no call to another driver.
    t1.send(json!({"t": "talk", "on": true, "user": "driver:D2", "n": 1}))
        .await;
    assert_eq!(
        t1.wait("error").await["error"],
        "not allowed to talk to them directly"
    );
    t1.send(json!({"t": "call", "user": "driver:D2"})).await;
    assert_eq!(t1.wait("error").await["error"], "not allowed to call them");
    // A call to dispatch rings.
    t1.send(json!({"t": "call", "user": "person:P1"})).await;
    let ring = desk.wait("ring").await;
    assert_eq!(ring["from"], "driver:D1");
    assert_eq!(t1.wait("call").await["state"], "ringing");
    desk.send(json!({"t": "hangup", "call": ring["call"]}))
        .await;
    // Dispatch talks to a driver straight away.
    desk.send(json!({"t": "talk", "on": true, "user": "driver:D2", "n": 1}))
        .await;
    while desk.wait("talking").await["on"] != true {}
    let i = t2.wait("instant").await;
    assert_eq!(
        (i["from"].as_str(), i["on"].as_bool()),
        (Some("person:P1"), Some(true))
    );
    desk.send(json!({"t": "talk", "on": false})).await;
    while desk.wait("talking").await["on"] != false {}
    // The driver answers back into it, though its rule lets it talk to nobody.
    t2.send(json!({"t": "talk", "on": true, "user": "person:P1", "n": 2}))
        .await;
    while t2.wait("talking").await["on"] != true {}
    let back = desk.wait("instant").await;
    assert_eq!(
        (back["from"].as_str(), back["on"].as_bool()),
        (Some("driver:D2"), Some(true))
    );
    t2.send(json!({"t": "talk", "on": false})).await;
    // Someone without dispatch may not: the driver's rule is fixed.
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    b.send(json!({"t": "talk", "on": true, "user": "driver:D2", "n": 1}))
        .await;
    assert_eq!(b.wait("error").await["error"], "driver:D2 takes calls only");
    // ... and the driver's own setting can't change it.
    t2.send(json!({"t": "settings", "settings": {"instant_from": "anyone"}}))
        .await;
    assert_eq!(t2.wait("error").await["error"], "set by your organisation");
    drop(v);
}
