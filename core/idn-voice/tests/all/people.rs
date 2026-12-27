//! People the site's program signs in (idn-voice.md §V.13) end to end: a person signed in
//! by the WebSocket's first message (`?auth=first`) or its Bearer, with the channels and
//! talk rights its assignment gives and its default talk channel; never a site user of
//! the same name; given again with a new credential (the old one's sessions end) or with
//! it kept (its sessions follow); withdrawn; and the direct-talk rules an assignment sets.

use crate::handsets::{call, handset, provision, published, server};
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
pub(crate) async fn person(addr: SocketAddr, credential: &str) -> Client {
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
        json!([{"id": "U17", "name": "Lee Ann", "key": "person:U17", "dispatch": false}])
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
        json!({"t": "error", "what": "auth", "error": "the first frame is auth", "code": "bad_request"})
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
    // A field that isn't one of a driver's or a person's is refused, not passed over.
    for (path, body) in [
        (
            "driver",
            json!({"handset": "Truck 1", "driver": {"id": "D1", "name": "A", "dispatch": true}}),
        ),
        (
            "person",
            json!({"person": {"id": "P9", "name": "Desk", "rolls": ["driver"]}}),
        ),
    ] {
        let to = format!("/voice/api/{path}");
        let (st, r) = as_admin(addr, &ann, "POST", &to, body).await;
        assert_eq!(st, 422, "{r}");
        assert!(
            r["error"].as_str().unwrap().contains("unknown field"),
            "{r}"
        );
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

/// The next message of type `t` that is as `ok` says (others of the type skipped).
async fn until(c: &mut Client, t: &str, ok: impl Fn(&Value) -> bool) -> Value {
    loop {
        let m = c.wait(t).await;
        if ok(&m) {
            return m;
        }
    }
}

/// A person signed in by the site's program, connected.
async fn signed_in(addr: SocketAddr, ann: &str, person_given: Value) -> Client {
    let (st, r) = as_admin(
        addr,
        ann,
        "POST",
        "/voice/api/person",
        json!({"person": person_given}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    person(addr, r["credential"].as_str().unwrap()).await
}

/// A person's channels given again: what ends and what it leaves says `access changed`,
/// not a handset's `driver changed`.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_given_again_is_told_its_access_changed() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let mut ids = Vec::new();
    for name in ["A", "B"] {
        let c = json!({"name": name, "kind": "walkie", "access": "auth", "allow": []});
        ids.push(make_channel(addr, &ann, c).await);
    }
    let kim = |name: &str, channels: Value| json!({"id": "K1", "name": name, "channels": channels});
    let mut p = signed_in(addr, &ann, kim("Kim", json!(["A", "B"]))).await;
    joined(&mut p, 2).await;
    let again = |person: Value| json!({"person": person, "credential": "keep"});
    // Talking in A as A is taken away: the talk ends, then it is out of A.
    p.send(json!({"t": "talk", "on": true, "channel": ids[0]}))
        .await;
    until(&mut p, "talking", |m| m["on"] == true).await;
    let body = again(kim("Kim", json!(["B"])));
    let (st, r) = as_admin(addr, &ann, "POST", "/voice/api/person", body).await;
    assert_eq!(st, 200, "{r}");
    let t = until(&mut p, "talking", |m| m["on"] == false).await;
    assert_eq!(t["why"], "access changed");
    let l = p.wait("left").await;
    assert_eq!(l["channel"].as_u64(), Some(ids[0]));
    assert_eq!(l["why"], "access changed");
    // Listening only in B now: the talk there ends the same way.
    p.send(json!({"t": "talk", "on": true, "channel": ids[1]}))
        .await;
    until(&mut p, "talking", |m| m["on"] == true).await;
    let body = again(kim("Kim", json!([{"name": "B", "talk": false}])));
    as_admin(addr, &ann, "POST", "/voice/api/person", body).await;
    let t = until(&mut p, "talking", |m| m["on"] == false).await;
    assert_eq!(t["why"], "access changed");
    // Another name: a call it is in ends.
    let bob = login(addr, "bob").await;
    let mut b = Client::connect(addr, &bob, "").await;
    p.send(json!({"t": "call", "user": "bob"})).await;
    b.wait("ring").await;
    let body = again(kim("Kim Lee", json!(["B"])));
    as_admin(addr, &ann, "POST", "/voice/api/person", body).await;
    let c = until(&mut p, "call", |m| m["state"] == "ended").await;
    assert_eq!(c["why"], "access changed");
}

/// Presence says of each person and handset whether it has the dispatch permission, and a
/// channel's members carry it with each session's key; both are sent again when the
/// site's `dispatch` list or a person's `dispatch` changes.
#[tokio::test(flavor = "multi_thread")]
async fn presence_and_members_say_who_is_dispatch() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let yard = make_channel(
        addr,
        &ann,
        json!({"name": "Yard", "kind": "walkie", "access": "open"}),
    )
    .await;
    let mut a = Client::connect(addr, &ann, "").await;
    a.send(json!({"t": "join", "channel": yard})).await;
    a.wait("joined").await;
    let kim = json!({"id": "K1", "name": "Kim", "roles": ["desk"], "channels": ["Yard"]});
    let _p = signed_in(addr, &ann, kim.clone()).await;
    let (_, cred) = provision(addr, &ann, "Truck 1").await;
    let _h = handset(addr, &cred, "").await;
    let m = until(&mut a, "members", |m| {
        m["members"].as_array().unwrap().len() == 2
    })
    .await;
    assert_eq!(m["members"], json!(["ann", "Kim"]));
    assert_eq!(
        m["who"],
        json!([
            {"name": "ann", "key": "ann", "dispatch": true},
            {"name": "Kim", "key": "person:K1", "dispatch": false},
        ])
    );
    let both = |m: &Value| !m["people"][0].is_null() && !m["handsets"][0].is_null();
    let m = until(&mut a, "presence", both).await;
    assert_eq!(
        m["people"],
        json!([{"id": "K1", "name": "Kim", "key": "person:K1", "dispatch": false}])
    );
    assert_eq!(m["handsets"][0]["dispatch"], false);

    // The site's list takes in Kim's role, and handsets without a driver.
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/settings",
        json!({"dispatch": [{"role": "desk"}, {"role": "handset"}]}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let m = until(&mut a, "presence", |m| m["people"][0]["dispatch"] == true).await;
    assert_eq!(m["handsets"][0]["dispatch"], true);
    until(&mut a, "members", |m| m["who"][1]["dispatch"] == true).await;
    let (st, _) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/settings",
        json!({"dispatch": []}),
    )
    .await;
    assert_eq!(st, 200);
    until(&mut a, "presence", |m| m["people"][0]["dispatch"] == false).await;
    until(&mut a, "members", |m| m["who"][1]["dispatch"] == false).await;

    // The program gives Kim the permission itself.
    let mut given = kim;
    given["dispatch"] = json!(true);
    let (st, _) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        json!({"person": given, "credential": "keep"}),
    )
    .await;
    assert_eq!(st, 200);
    until(&mut a, "presence", |m| m["people"][0]["dispatch"] == true).await;
    until(&mut a, "members", |m| m["who"][1]["dispatch"] == true).await;
}

/// A guest is told a channel's members by name alone (no key, nothing of the dispatch
/// permission) and who talks there by session and name, as it is told no presence; a
/// signed-in session there has them all, and so has the site's own program.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_is_told_no_keys() {
    use idn_voice::hub::{Out, Program, Who};
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let hall = make_channel(
        addr,
        &ann,
        json!({"name": "Hall", "kind": "walkie", "access": "guest"}),
    )
    .await;
    let join = json!({"t": "join", "channel": hall});
    let mut a = Client::connect(addr, &ann, "").await;
    a.send(join.clone()).await;
    a.wait("joined").await;
    let mut g = Client::connect(addr, "", "?guest=Visitor").await;
    g.send(join).await;
    let two = |m: &Value| m["who"].as_array().unwrap().len() == 2;
    // Twice: the list at the join, and the one sent to all as the members changed.
    for _ in 0..2 {
        let m = until(&mut g, "members", two).await;
        let names = m["members"].as_array().unwrap();
        assert_eq!(names[0], "ann");
        let want: Vec<Value> = names
            .iter()
            .map(|n| json!({"name": n, "key": null}))
            .collect();
        assert_eq!(m["who"], json!(want));
    }
    let m = until(&mut a, "members", two).await;
    assert_eq!(
        m["who"][0],
        json!({"name": "ann", "key": "ann", "dispatch": true})
    );
    assert_eq!(m["who"][1]["key"], Value::Null);
    assert_eq!(m["who"][1]["dispatch"], false);

    // Who talks: as the talk starts, and to a guest who joins during it.
    a.send(json!({"t": "talk", "on": true, "channel": hall}))
        .await;
    let on = |m: &Value| !m["talkers"][0].is_null();
    let told = until(&mut a, "talkers", on).await["talkers"][0].clone();
    assert_eq!(
        (&told["name"], &told["key"]),
        (&json!("ann"), &json!("ann"))
    );
    let bare = json!([{"sid": told["sid"], "name": "ann", "key": null}]);
    assert_eq!(until(&mut g, "talkers", on).await["talkers"], bare);
    let mut late = Client::connect(addr, "", "?guest=Late").await;
    late.send(json!({"t": "join", "channel": hall})).await;
    assert_eq!(until(&mut late, "talkers", on).await["talkers"], bare);

    // The channel's own program (its IDN source): not signed in, but no guest.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let program = Who {
        name: "Voice Hall (source)".into(),
        feed: Some(hall as u32),
        program: Program::Out,
        ..Who::default()
    };
    let (sid, _frames) = v.hub.connect(program, tx).unwrap();
    v.hub.join(sid, hall as u32, None).unwrap();
    let (mut members, mut talkers) = (Value::Null, Value::Null);
    while let Ok(o) = rx.try_recv() {
        match o {
            Out::Json(m) if m["t"] == "members" => members = m,
            Out::Json(m) if m["t"] == "talkers" => talkers = m,
            _ => {}
        }
    }
    assert_eq!(
        members["who"][0],
        json!({"name": "ann", "key": "ann", "dispatch": true})
    );
    assert_eq!(talkers["talkers"], json!([told]));
}

/// A person raises an SOS: dispatch, the list, the events and the markers name the person
/// and no handset; the person clears it, another person can't.
#[tokio::test(flavor = "multi_thread")]
async fn a_person_raises_an_sos_and_clears_it() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let mut a = Client::connect(addr, &ann, "").await;
    let mut p = signed_in(addr, &ann, json!({"id": "K1", "name": "Kim"})).await;
    let mut other = signed_in(addr, &ann, json!({"id": "K2", "name": "Lou"})).await;
    let kim = json!({"id": "K1", "name": "Kim", "key": "person:K1"});

    p.send(json!({"t": "sos", "text": "fire at the gate"}))
        .await;
    let id = p.wait("sos_sent").await["id"].as_u64().unwrap();
    let s = a.wait("sos").await["sos"].clone();
    assert_eq!(s["id"].as_u64(), Some(id));
    assert_eq!(s["person"], kim);
    assert!(s["handset"].is_null() && s["driver"].is_null());
    assert_eq!((&s["from"], &s["count"]), (&json!("Kim"), &json!(1)));
    let (_, list) = as_admin(addr, &ann, "GET", "/voice/api/sos", json!({})).await;
    assert_eq!(list[0]["person"], kim);
    assert_eq!(published(&told, "events", "sos").await["person"], kim);
    // Another person's is another alert, and isn't theirs to clear.
    other.send(json!({"t": "sos_ack", "id": id})).await;
    assert_eq!(other.wait("error").await["what"], "sos_ack");
    other.send(json!({"t": "sos"})).await;
    assert_ne!(other.wait("sos_sent").await["id"].as_u64(), Some(id));
    // Pressed again at once: the same alert.
    p.send(json!({"t": "sos"})).await;
    assert_eq!(p.wait("sos_sent").await["id"].as_u64(), Some(id));

    p.send(json!({"t": "sos_ack", "id": id})).await;
    assert_eq!(p.wait("sos_ack").await["by"], "Kim");
    assert_eq!(a.wait("sos_ack").await["id"].as_u64(), Some(id));
    let ev = published(&told, "events", "sos_ack").await;
    assert_eq!(ev["person"], kim);
    assert!(ev["handset"].is_null());
    let (st, l) = as_admin(addr, &ann, "GET", "/voice/api/markers?kind=sos", json!({})).await;
    assert_eq!(st, 200);
    let m = l
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["person_id"] == "K1")
        .unwrap();
    assert_eq!((&m["person"], &m["by"]), (&json!("Kim"), &json!("Kim")));
    assert_eq!(m["from_id"], "person:K1");
    assert!(m["handset"].is_null() && m["handset_id"].is_null());
    assert!(!m["end_ms"].is_null());
    // The other one is dispatch's to acknowledge.
    a.wait("sos").await;
    let left = as_admin(addr, &ann, "GET", "/voice/api/sos", json!({}))
        .await
        .1;
    assert_eq!(left.as_array().unwrap().len(), 1);
    a.send(json!({"t": "sos_ack", "id": left[0]["id"]})).await;
    assert_eq!(other.wait("sos_ack").await["by"], "ann");
}

/// With plain HTTP not allowed for them, a person's and a handset's credentials are neither
/// given nor taken over it, the WebSocket's first message included.
#[tokio::test(flavor = "multi_thread")]
async fn credentials_never_cross_plain_http() {
    let (addr, v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let give = json!({"person": {"id": "K1", "name": "Kim"}});
    let (st, r) = as_admin(addr, &ann, "POST", "/voice/api/person", give.clone()).await;
    assert_eq!(st, 200, "{r}");
    let kim = r["credential"].as_str().unwrap().to_owned();
    let (truck, truck_cred) = provision(addr, &ann, "Truck 1").await;
    let plain = |on: bool| {
        let mut s = v.hub.settings();
        s.plain_handsets = on;
        v.hub.put_settings(s).unwrap();
    };
    plain(false);
    let (st, r) = as_admin(addr, &ann, "POST", "/voice/api/person", give).await;
    assert_eq!((st, &r["credential"]), (403, &Value::Null), "{r}");
    let path = format!("/voice/api/handsets/{truck}/credential");
    let (st, r) = as_admin(addr, &ann, "POST", &path, json!({})).await;
    assert_eq!((st, &r["credential"]), (403, &Value::Null), "{r}");
    for credential in [&kim, &truck_cred] {
        let a = refused(addr, json!({"t": "auth", "credential": credential})).await;
        assert_eq!(
            (&a["t"], &a["code"]),
            (&json!("error"), &json!("not_allowed"))
        );
        assert!(a["error"].as_str().unwrap().contains("HTTPS"), "{a}");
    }
    // Neither was replaced by what was refused.
    plain(true);
    for credential in [&kim, &truck_cred] {
        person(addr, credential).await;
    }
}

/// Connections still to sign in: eight at once from one address, one more refused as too
/// many; one that signs in, or goes, lets its place go.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_signed_in_lets_its_waiting_place_go() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let (st, r) = as_admin(
        addr,
        &ann,
        "POST",
        "/voice/api/person",
        json!({"person": {"id": "U17", "name": "Lee Ann", "roles": [], "channels": []}, "ttl_s": 3600}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let cred = r["credential"].as_str().unwrap();
    let open = || tokio_tungstenite::connect_async(format!("ws://{addr}/voice/ws?auth=first"));
    // Each signed in: more of them than there are places.
    let mut signed = Vec::new();
    for _ in 0..10 {
        signed.push(person(addr, cred).await);
    }
    let mut waiting = Vec::new();
    for k in 0..8 {
        let (ws, _) = open().await.unwrap_or_else(|e| panic!("{k}: {e}"));
        waiting.push(ws);
    }
    match open().await {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => assert_eq!(r.status(), 429),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("one more than its limit"),
    }
    // One signs in: its place is another's.
    let mut ws = waiting.pop().unwrap();
    let first = json!({"t": "auth", "credential": cred}).to_string();
    ws.send(Message::Text(first.into())).await.unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
            Ok(Some(Ok(Message::Text(t)))) if t.contains("\"hello\"") => break,
            Ok(Some(Ok(_))) => {}
            other => panic!("not signed in: {other:?}"),
        }
    }
    waiting.push(open().await.unwrap().0);
    // They go without a word: their places are free once the server has seen it.
    drop(waiting);
    let end = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Err(e) = open().await {
        assert!(tokio::time::Instant::now() < end, "{e}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
