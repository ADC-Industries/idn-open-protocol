//! A dispatch line (idn-voice.md §V.4) end to end: drivers on handsets of two sites, a
//! dispatcher covering both and one covering one, each given their channels by the site's
//! program; who hears, what the record lists, and what happens when who covers what
//! changes. (The rule itself, side path by side path, is tested beside it in the hub.)

use crate::handsets::{call, handset, provision, published, server};
use crate::people::person;
use crate::voice::{Client, login, make_channel};
use serde_json::{Value, json};
use std::net::SocketAddr;

/// A dispatch line named `name`.
async fn line(addr: SocketAddr, admin: &str, name: &str) -> u64 {
    make_channel(
        addr,
        admin,
        json!({"name": name, "kind": "walkie", "access": "auth", "allow": [],
            "limit_s": 0, "dispatch_line": true}),
    )
    .await
}

async fn post(addr: SocketAddr, admin: &str, path: &str, body: Value) -> Value {
    let (st, r) = call(addr, "POST", path, &[("Cookie", admin)], &body).await;
    assert_eq!(st, 200, "{path}: {r}");
    r
}

async fn get(addr: SocketAddr, admin: &str, path: &str) -> Value {
    let (st, r) = call(addr, "GET", path, &[("Cookie", admin)], &Value::Null).await;
    assert_eq!(st, 200, "{path}: {r}");
    r
}

/// Handset `truck` given to driver `id`, with these channels.
async fn drive(addr: SocketAddr, admin: &str, truck: &str, id: &str, channels: Value) {
    let body = json!({"handset": truck, "driver":
        {"id": id, "name": format!("Driver {id}"), "roles": ["driver"], "channels": channels}});
    post(addr, admin, "/voice/api/driver", body).await;
}

/// A dispatcher the site's program signs in, covering these lines; or given again so.
async fn cover(addr: SocketAddr, admin: &str, id: &str, channels: Value, again: bool) -> Value {
    let mut body = json!({"person":
        {"id": id, "name": format!("Desk {id}"), "dispatch": true, "channels": channels}});
    if again {
        body["credential"] = json!("keep");
    }
    post(addr, admin, "/voice/api/person", body).await
}

async fn talk(c: &mut Client, to: Value) {
    let mut m = json!({"t": "talk", "on": true});
    for (k, v) in to.as_object().unwrap() {
        m[k] = v.clone();
    }
    c.send(m).await;
    while c.wait("talking").await["on"] != true {}
}

async fn let_go(c: &mut Client) {
    c.send(json!({"t": "talk", "on": false})).await;
    while c.wait("talking").await["on"] != false {}
}

/// Every message and frame sent to `c` so far has been read.
async fn caught_up(c: &mut Client) {
    c.send(json!({"t": "ping"})).await;
    c.wait("pong").await;
    // (Sound goes out by a queue of its own: a moment for one that should not be there.)
    while let Ok(Some(m)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), c.next(1)).await
    {
        c.held.push(m);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn drivers_reach_the_dispatchers_who_cover_their_site() {
    let (addr, _v, told) = server().await;
    let ann = login(addr, "ann").await;
    let north = line(addr, &ann, "North").await;
    let _south = line(addr, &ann, "South").await;
    let mut trucks = Vec::new();
    for (truck, id, site) in [
        ("Truck 1", "D1", "North"),
        ("Truck 2", "D2", "North"),
        ("Truck 3", "D3", "South"),
    ] {
        let (_, cred) = provision(addr, &ann, truck).await;
        drive(addr, &ann, truck, id, json!([site])).await;
        let mut c = handset(addr, &cred, "").await;
        c.wait("joined").await;
        trucks.push(c);
    }
    let [t1, t2, t3] = &mut trucks[..] else {
        unreachable!()
    };
    let both = cover(addr, &ann, "P1", json!(["North", "South"]), false).await;
    let mut both = person(addr, both["credential"].as_str().unwrap()).await;
    let one = cover(addr, &ann, "P2", json!(["North"]), false).await;
    let mut one = person(addr, one["credential"].as_str().unwrap()).await;
    for _ in 0..2 {
        both.wait("joined").await;
    }
    one.wait("joined").await;

    // A driver talks: both dispatchers hear, told whose conversation it is.
    talk(t1, json!({"channel": north})).await;
    t1.talk_frame(&[0xF8, 1]).await;
    both.frames(1).await;
    one.frames(1).await;
    let start = published(&told, "events", "talk_start").await;
    assert_eq!(start["conversation"], "driver:D1");
    assert_eq!(start["conversation_name"], "Driver D1");
    let who = loop {
        let t = one.wait("talkers").await;
        if let Some(x) = t["talkers"].as_array().unwrap().first() {
            break x["conversation"].clone();
        }
    };
    assert_eq!(who, "driver:D1");
    let_go(t1).await;

    // One answers: that driver and the other dispatcher hear, no other driver.
    talk(&mut one, json!({"channel": north, "user": who})).await;
    one.talk_frame(&[0xF8, 2]).await;
    t1.frames(1).await;
    both.frames(2).await;
    let_go(&mut one).await;
    one.send(json!({"t": "message", "channel": north, "user": "driver:D1", "text": "gate 2"}))
        .await;
    let m = t1.wait("message").await;
    assert_eq!(m["message"]["conversation"], "driver:D1");
    for c in [&mut *t2, &mut *t3] {
        caught_up(c).await;
        assert!(c.frames.is_empty());
        for m in &c.held {
            assert_ne!(m["t"], "message");
            if m["t"] == "talkers" {
                assert_eq!(m["talkers"], json!([]));
            }
            if m["t"] == "members" {
                assert!(!m["members"].to_string().contains("Driver D1"), "{m}");
            }
        }
    }

    // Refused: a driver naming another, a driver not in the line.
    t2.send(json!({"t": "talk", "on": true, "channel": north, "user": "driver:D1"}))
        .await;
    assert_eq!(t2.wait("error").await["what"], "talk");
    both.send(json!({"t": "talk", "on": true, "channel": north, "user": "driver:D3"}))
        .await;
    let e = both.wait("error").await;
    assert_eq!(e["error"], "driver:D3 is not a driver in this line");

    // To the whole line: both its drivers, not the other site's.
    talk(&mut both, json!({"channel": north})).await;
    both.talk_frame(&[0xF8, 3]).await;
    t1.frames(2).await;
    t2.frames(1).await;
    let_go(&mut both).await;
    caught_up(t3).await;
    assert!(t3.frames.is_empty());

    // The record: one entry a talk, listed by conversation.
    let mut list = Value::Null;
    for _ in 0..50 {
        list = get(
            addr,
            &ann,
            "/voice/api/recordings?channel=North&conversation=driver:D1",
        )
        .await;
        if list.as_array().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let from: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["from"].as_str().unwrap())
        .collect();
    assert_eq!(from, ["Driver D1", "Desk P2"]);
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|t| t["conversation_name"] == "Driver D1")
    );
    let answer = list[1]["id"].clone();
    let all = get(addr, &ann, "/voice/api/recordings?channel=North").await;
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert!(all[2]["conversation"].is_null() && all[2].get("conversation").is_some());
    let marks = get(addr, &ann, "/voice/api/markers?conversation=driver:D1").await;
    assert_eq!(marks.as_array().unwrap().len(), 1);
    assert_eq!(marks[0]["text"], "gate 2");
    assert_eq!(marks[0]["conversation"], "driver:D1");
    let none = get(addr, &ann, "/voice/api/markers?conversation=driver:D2").await;
    assert_eq!(none, json!([]));
    // Another driver may not replay the answer; its driver may.
    t2.send(json!({"t": "replay", "id": answer})).await;
    assert_eq!(t2.wait("error").await["what"], "replay");
    t1.send(json!({"t": "replay", "id": answer})).await;
    t1.wait("replay_end").await;
}

/// Who covers what changes during the day: a dispatcher no longer given a line stops
/// hearing it, their talk there ends; a driver moved to another site ends the talk to
/// them, and the handset's next driver gets nothing of the one before.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_who_covers_what_counts_at_once() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let north = line(addr, &ann, "North").await;
    line(addr, &ann, "South").await;
    let (_, cred) = provision(addr, &ann, "Truck 1").await;
    drive(addr, &ann, "Truck 1", "D1", json!(["North"])).await;
    let mut t1 = handset(addr, &cred, "").await;
    t1.wait("joined").await;
    let r = cover(addr, &ann, "P1", json!(["North"]), false).await;
    let mut p1 = person(addr, r["credential"].as_str().unwrap()).await;
    p1.wait("joined").await;
    let r = cover(addr, &ann, "P2", json!(["North"]), false).await;
    let mut p2 = person(addr, r["credential"].as_str().unwrap()).await;
    p2.wait("joined").await;

    // Taken off the line mid-talk.
    talk(&mut p1, json!({"channel": north, "user": "driver:D1"})).await;
    cover(addr, &ann, "P1", json!(["South"]), true).await;
    let off = p1.wait("talking").await;
    assert_eq!(off["on"], false);
    assert_eq!(off["conversation"], "driver:D1");
    talk(&mut t1, json!({"channel": north})).await;
    t1.talk_frame(&[0xF8, 1]).await;
    p2.frames(1).await;
    caught_up(&mut p1).await;
    assert!(p1.frames.is_empty());
    let_go(&mut t1).await;

    // The handset's driver changed while a dispatcher talks to the one before.
    talk(&mut p2, json!({"channel": north, "user": "driver:D1"})).await;
    drive(addr, &ann, "Truck 1", "D2", json!(["North"])).await;
    let off = p2.wait("talking").await;
    assert_eq!(off["on"], false);
    assert_eq!(off["why"], "driver left");
    p2.send(json!({"t": "message", "channel": north, "user": "driver:D1", "text": "still there?"}))
        .await;
    assert_eq!(p2.wait("error").await["what"], "message");
    t1.send(json!({"t": "missed", "since_ms": 0})).await;
    assert_eq!(t1.wait("missed").await["transmissions"], json!([]));
    talk(&mut p2, json!({"channel": north, "user": "driver:D2"})).await;
}

/// The option as an administrator sets it: half duplex by itself, `auth` access only, not
/// a talkback channel, kept where a change leaves it out.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_is_an_auth_channel() {
    let (addr, _v, _told) = server().await;
    let ann = login(addr, "ann").await;
    let base = json!({"name": "Line", "kind": "walkie", "access": "auth", "dispatch_line": true});
    let with = |extra: Value| {
        let mut b = base.clone();
        for (k, v) in extra.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    for (extra, why) in [
        (json!({"access": "guest"}), "access auth only"),
        (json!({"access": "open"}), "access auth only"),
        (
            json!({"access": "password", "password": "abc"}),
            "access auth only",
        ),
        (json!({"kind": "iem", "source": "PC (Aux 1)"}), "Walkie"),
        (json!({"talk_source": "PC (Mic)"}), "talk_source"),
        (json!({"talkback": true}), "talkback"),
    ] {
        let body = with(extra);
        let (st, r) = call(
            addr,
            "POST",
            "/voice/api/channels",
            &[("Cookie", &ann)],
            &body,
        )
        .await;
        assert_eq!(st, 400, "{body}");
        assert!(r["error"].as_str().unwrap().contains(why), "{body}: {r}");
    }
    let c = post(addr, &ann, "/voice/api/channels", with(json!({}))).await;
    assert_eq!(c["dispatch_line"], true);
    assert_eq!(c["half_duplex"], true);
    // A change that doesn't name it keeps it; off, it is an ordinary channel.
    let mut b = json!({"id": c["id"], "name": "Line 2", "kind": "walkie", "access": "auth"});
    let c = post(addr, &ann, "/voice/api/channels", b.clone()).await;
    assert_eq!(c["dispatch_line"], true);
    b["dispatch_line"] = json!(false);
    let c = post(addr, &ann, "/voice/api/channels", b).await;
    assert_eq!(c["dispatch_line"], false);
    assert_eq!(c["half_duplex"], false);
}
