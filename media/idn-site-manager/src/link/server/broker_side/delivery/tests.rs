//! The inbox handed over: while a store fails, with nobody listening, and with an item
//! that can't be carried.

use super::super::bridge_tests::{press, quiet};
use super::*;

/// With no persistent session the held items aren't read again at each fallback
/// wait, only once the idle period passed; with one, they are.
#[test]
fn the_inbox_isnt_read_again_at_each_wait_with_no_session() {
    assert!(!fallback_rescan(false, RESCAN_EVERY));
    assert!(!fallback_rescan(
        false,
        RESCAN_IDLE - Duration::from_secs(1)
    ));
    assert!(fallback_rescan(false, RESCAN_IDLE));
    assert!(fallback_rescan(true, RESCAN_EVERY));
}

/// A machine's record that can't be read is not a machine that is gone: its item, and
/// those after it, stay in the inbox and are handed over at the next try. One damaged
/// leaves its own item only.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_stays_when_its_machines_record_cant_be_read() {
    let d = idn_common::testing::TempDir::new("idn-sm-inbox-unread");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    // (The delivery of its own ended: the batches here are handed over by hand.)
    sm.end_tasks();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let me = sm.clone();
    tokio::task::spawn_blocking(move || {
        let sm = me;
        let machine = |fp: &str, name: &str| Machine {
            fingerprint: fp.to_owned(),
            name: name.into(),
            topic: name.into(),
            tags: BTreeMap::new(),
            enrolled_ms: 0,
            last_seen_ms: 0,
            version: String::new(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        let (a, b, gone) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
        for (fp, name) in [(&a, "booth"), (&b, "stage")] {
            let rec = serde_json::to_vec(&machine(fp, name)).unwrap();
            sm.0.store
                .write(|w| w.insert(MACHINES, fp.as_str(), rec.as_slice()))
                .unwrap();
        }
        // (Values: done once handed over, whoever listens.)
        let value = || {
            let v = r#"[{"name": "line/speed", "value": 1, "time_ms": 1, "quality": "good"}]"#;
            Item::new(wire::OP_VALUES, "values", v.as_bytes().to_vec())
        };
        for fp in [&a, &gone, &b, &a] {
            sm.store_all(fp, vec![value()]).unwrap();
        }
        let inbox = || sm.inbox(0, 256).unwrap();
        let left = || inbox().iter().map(|i| i.1.clone()).collect::<Vec<_>>();
        let first = inbox()[0].0;
        // The connection is lost between the inbox's read and the second machine's.
        let lost = |fp: &str| {
            if fp == b {
                Err(io::Error::new(io::ErrorKind::ConnectionReset, "lost"))
            } else {
                sm.find_machine(fp)
            }
        };
        let publish = |msg: &Msg, _: bool| sm.0.broker.publish(msg).map(|r| r.0);
        let publish_together = |msgs: &[Msg]| sm.0.broker.publish_together(msgs);
        let done = |seqs: &[u64]| sm.inbox_done_all(seqs);
        let ways = |find| Ways {
            find,
            publish: &publish,
            publish_together: &publish_together,
            done: &done,
        };
        let h = sm.deliver_batch(inbox(), 0, 0, 0, None, &ways(&lost));
        assert!(h.stopped.is_some());
        assert_eq!((h.cursor, h.published_upto), (first + 1, first));
        // (The first handed over, the one of a machine that is gone let go.)
        assert_eq!(left(), [b.clone(), a.clone()]);
        // Damaged: its item stays, the one after it goes.
        sm.0.store
            .write(|w| w.insert(MACHINES, b.as_str(), &b"{"[..]))
            .unwrap();
        assert_eq!(
            sm.find_machine(&b).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(sm.find_machine(&gone).unwrap().is_none());
        let find = |fp: &str| sm.find_machine(fp);
        let h2 = sm.deliver_batch(inbox(), h.cursor, h.published_upto, 0, None, &ways(&find));
        assert!(h2.stopped.is_none());
        assert_eq!(h2.cursor, first + 3);
        assert_eq!(left(), std::slice::from_ref(&b));
        // Read again: handed over.
        let rec = serde_json::to_vec(&machine(&b, "stage")).unwrap();
        sm.0.store
            .write(|w| w.insert(MACHINES, b.as_str(), rec.as_slice()))
            .unwrap();
        let h = sm.deliver_batch(inbox(), h.cursor, h.published_upto, 0, None, &ways(&find));
        assert!(h.stopped.is_none());
        assert!(left().is_empty());
    })
    .await
    .unwrap();
    sm.shutdown().await;
}

/// An item the broker's store doesn't take is neither lost nor taken for one nobody
/// listens to: it is handed over once the store works, from the message that failed. One
/// refused for good is given up on once others are taken. What was handed over and
/// couldn't be taken out of the inbox is given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_item_waits_while_the_brokers_store_fails() {
    use std::cell::{Cell, RefCell};
    let d = idn_common::testing::TempDir::new("idn-sm-inbox-broker-away");
    let sm = SiteManager::start(Config {
        data_dir: d.path().to_owned(),
        off_site: OffSite {
            stun: Vec::new(),
            ..Default::default()
        },
        ..Default::default()
    })
    .await
    .unwrap();
    sm.end_tasks();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let me = sm.clone();
    tokio::task::spawn_blocking(move || {
        let sm = me;
        let fp = "a".repeat(64);
        let values = |names: &[&str]| {
            let list: Vec<_> = names
                .iter()
                .map(|n| {
                    serde_json::json!({"name": n, "value": 1, "time_ms": 1,
                        "quality": "good"})
                })
                .collect();
            Item::new(
                wire::OP_VALUES,
                "values",
                serde_json::to_vec(&list).unwrap(),
            )
        };
        sm.store_all(&fp, vec![values(&["one", "two"]), values(&["three"])])
            .unwrap();
        let inbox = || sm.inbox(0, 256).unwrap();
        let first = inbox()[0].0;
        let booth = |_: &str| {
            Ok(Some(Machine {
                fingerprint: fp.clone(),
                name: "booth".into(),
                topic: "booth".into(),
                tags: BTreeMap::new(),
                enrolled_ms: 0,
                last_seen_ms: 0,
                version: String::new(),
                carrier: String::new(),
                revoked: false,
                left: false,
                online: None,
            }))
        };
        // The topics the store refuses, those published, and whether the inbox's commit
        // fails.
        let refused = RefCell::new(vec!["two", "three"]);
        let published = RefCell::new(Vec::<String>::new());
        let full = Cell::new(false);
        let publish = |msg: &Msg, _: bool| {
            if refused.borrow().iter().any(|t| msg.topic.ends_with(t)) {
                return Err(io::Error::other("database: away"));
            }
            published.borrow_mut().push(msg.topic.clone());
            Ok(0)
        };
        // (All of an item's values, or none.)
        let writes = Cell::new(0);
        let publish_together = |msgs: &[Msg]| {
            writes.set(writes.get() + 1);
            let no = |m: &Msg| refused.borrow().iter().any(|t| m.topic.ends_with(t));
            if msgs.iter().any(no) {
                return Err(io::Error::other("database: away"));
            }
            let mut all = published.borrow_mut();
            all.extend(msgs.iter().map(|m| m.topic.clone()));
            Ok(0)
        };
        let done = |seqs: &[u64]| match full.get() {
            true => Err(io::Error::other("database: full")),
            false => sm.inbox_done_all(seqs),
        };
        let ways = Ways {
            find: &booth,
            publish: &publish,
            publish_together: &publish_together,
            done: &done,
        };
        let mut h = sm.deliver_batch(inbox(), 0, 0, 0, None, &ways);
        assert!(published.borrow().is_empty(), "none of the item's values");
        assert_eq!(writes.get(), 1);
        // Tried on while nothing is taken, however often: before that item still.
        for _ in 0..=STUCK_TRIES {
            assert!(h.stopped.is_some());
            assert_eq!((h.cursor, h.published_upto), (0, 0));
            assert_eq!(inbox().len(), 2);
            h = sm.deliver_batch(inbox(), 0, 0, 0, h.stuck, &ways);
        }
        assert_eq!(published.borrow().len(), 1, "the first message went once");
        // Taken again: the rest of it, then the next; their commit fails.
        refused.borrow_mut().clear();
        full.set(true);
        let ok = sm.deliver_batch(inbox(), 0, 0, 0, h.stuck, &ways);
        assert_eq!(
            *published.borrow(),
            ["idn/booth/v/one", "idn/booth/v/two", "idn/booth/v/three"]
        );
        assert!(ok.stopped.is_some() && ok.stuck.is_none());
        assert_eq!(ok.owed, [first, first + 1]);
        assert_eq!(ok.cursor, first + 1);
        full.set(false);
        // One item refused for good: the next one goes, and it is given up on.
        refused.borrow_mut().push("two");
        let bad = sm.deliver_batch(inbox(), 0, 0, 0, h.stuck, &ways);
        assert!(bad.stopped.is_none() && bad.stuck.is_none());
        assert_eq!(bad.cursor, first + 1);
        assert!(inbox().is_empty());
        // An item's values in one write, whatever their number.
        refused.borrow_mut().clear();
        published.borrow_mut().clear();
        writes.set(0);
        sm.store_all(&fp, vec![values(&["one", "two", "three", "four"])])
            .unwrap();
        let h = sm.deliver_batch(inbox(), bad.cursor, bad.published_upto, 0, None, &ways);
        assert!(h.stopped.is_none() && inbox().is_empty());
        assert_eq!((published.borrow().len(), writes.get()), (4, 1));
    })
    .await
    .unwrap();
    sm.shutdown().await;
}

/// A machine's message with a property (or a topic) MQTT can't carry is let go of, and
/// what comes after it goes on: neither kept for someone to take it, nor waited for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_mqtt_cant_carry_holds_nothing_up() {
    let d = idn_common::testing::TempDir::new("idn-sm-inbox-too-long");
    let sm = quiet(d.path()).await;
    let me = sm.clone();
    tokio::task::spawn_blocking(move || {
        let sm = me;
        let fp = press().fingerprint;
        let mut local = Msg::new("line/speed", b"12".to_vec(), 1, false);
        local.props.user = vec![("unit".into(), "x".repeat(70_000))];
        let long = Item::new(wire::OP_MESSAGE, KIND_MQTT, idn_mqtt::bridge_encode(&local));
        let next = Item::new(wire::OP_MESSAGE, "ticket", b"{}".to_vec());
        sm.store_all(&fp, vec![long, next]).unwrap();
        let published = std::cell::RefCell::new(Vec::<String>::new());
        let ways = Ways {
            find: &|_: &str| Ok(Some(press())),
            publish: &|msg: &Msg, _: bool| {
                published.borrow_mut().push(msg.topic.clone());
                sm.0.broker.publish(msg).map(|r| r.0)
            },
            publish_together: &|msgs: &[Msg]| sm.0.broker.publish_together(msgs),
            done: &|seqs: &[u64]| sm.inbox_done_all(seqs),
        };
        let h = sm.deliver_batch(sm.inbox(0, 256).unwrap(), 0, 0, 0, None, &ways);
        assert!(h.stopped.is_none() && h.stuck.is_none());
        assert_eq!(*published.borrow(), ["idn/press-1/m/ticket"]);
        // (Nobody took the second: held, as ever.)
        let left = sm.inbox(0, 256).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].3.kind, "ticket");
    })
    .await
    .unwrap();
    sm.shutdown().await;
}

/// A held item is published again only in the reading after a session subscribed,
/// never at each fallback reading.
#[test]
fn a_held_item_is_published_again_only_after_a_subscription() {
    // Not published yet: published.
    assert!(publish_now(11, 10, 0));
    // Published already, no session subscribed since (a fallback reading): not again.
    assert!(!publish_now(5, 10, 0));
    assert!(!publish_now(10, 10, 0));
    // A session subscribed when 8 was the newest published: up to 8 again; 9 and 10,
    // published to everyone after it subscribed, not.
    assert!(publish_now(1, 10, 8));
    assert!(publish_now(8, 10, 8));
    assert!(!publish_now(9, 10, 8));
}

/// New items every second (each a pass of the deliver loop) don't hold the fallback
/// off: with a persistent session it fires every [`RESCAN_EVERY`], with none (the
/// idle reading that lets expired items go) once [`RESCAN_IDLE`] passed.
#[test]
fn the_fallback_fires_however_busy_the_site_is() {
    for (persistent, limit) in [(true, RESCAN_EVERY), (false, RESCAN_IDLE)] {
        let t0 = std::time::Instant::now();
        let mut fb = Fallback::new(t0);
        let mut fired = None;
        for s in 1..=2 * RESCAN_IDLE.as_secs() {
            let now = t0 + Duration::from_secs(s);
            if fb.due(now) && fb.fire(now, persistent) {
                fired = Some(now - t0);
                break;
            }
        }
        assert_eq!(fired, Some(limit), "persistent: {persistent}");
    }
}
