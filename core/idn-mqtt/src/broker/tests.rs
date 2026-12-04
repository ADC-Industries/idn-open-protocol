use super::*;

#[test]
fn messages_keep_their_properties_in_storage() {
    let mut m = Msg::new("idn/pd/m/batch.ticket", Bytes::from_static(b"{}"), 1, false);
    m.props.response_topic = Some("app/answers".into());
    m.props.correlation = Some(vec![1, 2, 3]);
    m.props.user = vec![("id".into(), "ab".into())];
    assert_eq!(Msg::decode(&m.encode()), Some(m));
}

#[test]
fn only_the_site_manager_writes_what_machines_send() {
    assert!(reserved("idn/pd/v/silo/3"));
    assert!(reserved("idn/pd/status"));
    assert!(reserved("idn/site/events"));
    assert!(!reserved("idn/pd/cmd/plant.scan"));
    assert!(!reserved("idn/pd/res/abc"));
    assert!(!reserved("app/anything"));
    // A machine's report (its Node's, as the API shows it) is the Site Manager's too.
    assert!(reserved("idn/pd/report"));
    assert!(Role::Site.reserves("idn/site/devices"));
    assert!(Role::Site.reserves("idn/site"));
    // IDN Voice's own topics are the Site Manager's: it publishes, clients read.
    assert!(Role::Site.reserves("idn/site/voice/cmd/message"));
    assert!(Role::Site.reserves("idn/site/voice/presence"));
    // A program's own topics under a machine's name stay open.
    assert!(!Role::Site.reserves("idn/sanctuary/switcher/program"));
    assert!(!Role::Site.reserves("idn/sanctuary-pc/lights/aisle"));
    assert!(!Role::Local.reserves("idn/site/devices"));
}

/// A broker hands over nothing published to a command topic until the program turns
/// commands on (idn-site-manager.md §SM.6): off is what it opens with.
#[tokio::test]
async fn commands_are_off_until_a_program_turns_them_on() {
    let d = idn_common::testing::TempDir::new("mqtt-commands-off");
    let (b, mut hooks) = Broker::open(&d.join("mqtt.redb")).unwrap();
    assert!(!b.commands(), "a broker opens with commands off");
    let cmd = Msg::new("idn/pd/cmd/plant.scan", Bytes::from_static(b"{}"), 1, false);
    // Off: carried (a subscriber would get it), nothing handed over.
    assert!(b.hook(&cmd).is_none());
    assert!(hooks.try_recv().is_err());
    // On: handed over as a command, and the publisher waits until it is kept.
    b.set_commands(true);
    assert!(b.hook(&cmd).is_some());
    assert!(matches!(
        hooks.try_recv(),
        Ok(Hook::Command { ref kind, .. }) if kind == "plant.scan"
    ));
    // And off again.
    b.set_commands(false);
    assert!(b.hook(&cmd).is_none());
    assert!(hooks.try_recv().is_err());
}

/// A persistent session subscribed to `filter`, as one connected and gone would leave it.
fn kept_session(b: &Broker, client: &str, filter: &str) {
    b.0.state.lock_ok().sessions.insert(
        client.to_owned(),
        SessionRec {
            subs: vec![Sub {
                filter: filter.to_owned(),
                qos: 1,
                nolocal: false,
                rap: false,
            }],
            expiry_s: 3600,
            gone_ms: Some(now_ms()),
            ..Default::default()
        },
    );
}

/// The sequence number the store holds for `client`'s session (what a restart takes up).
fn stored_seq(b: &Broker, client: &str) -> u64 {
    let rec = b.0.db.read(|r| r.get(SESSIONS, client)).unwrap().unwrap();
    serde_json::from_slice::<SessionRec>(&rec).unwrap().next_seq
}

#[tokio::test]
async fn stored_sequence_numbers_never_fall_behind_the_queue() {
    let dir = std::env::temp_dir().join(format!(
        "idn-mqtt-seq-{}-{}",
        std::process::id(),
        idn_open_protocol::random::token_hex(4)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (b, _hooks) = Broker::open_as(&dir.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "app", "a/#");
    b.save_session("app", false).unwrap();
    for i in 0..3u8 {
        assert_eq!(b.publish(&Msg::new("a/b", vec![i], 1, false)).unwrap().0, 1);
        assert_eq!(stored_seq(&b, "app"), u64::from(i) + 1);
    }
    // A save after the routing (a SUBSCRIBE, the client going) keeps the numbers taken.
    b.save_session("app", false).unwrap();
    assert_eq!(stored_seq(&b, "app"), 3);
    let q = b.queued("app", 0, 10).unwrap();
    assert_eq!(q.iter().map(|(s, _)| *s).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(&q[2].1.payload[..], &[2]);
    // A clean start forgets the queue and starts over.
    b.0.state.lock_ok().sessions.insert(
        "app".to_owned(),
        SessionRec {
            expiry_s: 3600,
            ..Default::default()
        },
    );
    b.save_session("app", true).unwrap();
    assert_eq!(stored_seq(&b, "app"), 0);
    assert!(b.queued("app", 0, 10).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Node's local broker (idn-node.md §N.47.5) started again: a persistent session kept
/// from before is restored with its subscriptions as the broker opens, so a message the
/// bridge publishes before the device is back (a `to/` message the Site Manager kept while
/// the Node was stopped) is queued for it, not lost.
#[test]
fn a_kept_session_gets_what_is_published_after_a_restart() {
    let d = idn_common::testing::TempDir::new("mqtt-restart-queue");
    let path = d.join("mqtt.redb");
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _in = rt.enter();
        let (b, _hooks) = Broker::open_as(&path, Role::Local).unwrap();
        kept_session(&b, "plc", "setpoint/#");
        b.save_session("plc", false).unwrap();
        drop(b);
        // (The runtime ends with its expiry task, the broker's last holder: the store is
        // closed before it is opened again.)
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _in = rt.enter();
    let (b, _hooks) = Broker::open_as(&path, Role::Local).unwrap();
    assert!(b.has_persistent_subscriber("setpoint/silo3"));
    // As the bridge takes it from the link.
    let m = bridge_decode(&bridge_encode(&Msg::new(
        "setpoint/silo3",
        Bytes::from_static(b"80"),
        1,
        false,
    )))
    .unwrap();
    assert_eq!(b.publish(&m).unwrap(), (1, 0));
    let q = b.queued("plc", 0, 10).unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(&q[0].1.payload[..], b"80");
}

/// A Node's `to/` message for a device that hasn't subscribed yet (no session at all) is
/// held, survives a restart, and goes once a session subscribes, in order; a retained one
/// isn't held (the retained copy is what a subscriber gets); too old, it is forgotten.
#[test]
fn a_message_nobody_took_is_held_until_a_session_subscribes() {
    let d = idn_common::testing::TempDir::new("mqtt-held");
    let path = d.join("mqtt.redb");
    let m = |p: &'static [u8]| Msg::new("setpoint/silo3", Bytes::from_static(p), 1, false);
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _in = rt.enter();
        let (b, _hooks) = Broker::open_as(&path, Role::Local).unwrap();
        assert!(b.publish_or_hold(&m(b"1")).unwrap());
        assert!(b.publish_or_hold(&m(b"2")).unwrap());
        let r = Msg::new("setpoint/silo4", Bytes::from_static(b"r"), 1, true);
        assert!(!b.publish_or_hold(&r).unwrap());
        assert_eq!(b.held(), 2);
        // Nobody yet: nothing goes, nothing is lost.
        assert_eq!(b.release_held(None).unwrap(), 0);
        assert_eq!(b.held(), 2);
        drop(b);
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _in = rt.enter();
    let (b, _hooks) = Broker::open_as(&path, Role::Local).unwrap();
    assert_eq!(b.held(), 2);
    kept_session(&b, "plc", "setpoint/#");
    assert_eq!(b.release_held(None).unwrap(), 2);
    assert_eq!(b.held(), 0);
    let q = b.queued("plc", 0, 10).unwrap();
    let got: Vec<&[u8]> = q.iter().map(|(_, m)| &m.payload[..]).collect();
    assert_eq!(got, [b"1".as_slice(), b"2".as_slice()]);
    // Taken at once now that a session has it: not held.
    assert!(!b.publish_or_hold(&m(b"3")).unwrap());
    // Held too long: forgotten, not delivered.
    b.0.state.lock_ok().sessions.clear();
    assert!(b.publish_or_hold(&m(b"4")).unwrap());
    std::thread::sleep(std::time::Duration::from_millis(5));
    kept_session(&b, "plc2", "setpoint/#");
    assert_eq!(b.release_held(Some(1)).unwrap(), 0);
    assert_eq!(b.held(), 0);
}

/// A newer message of a topic with messages held goes behind them, not before; a hold
/// and a release never interleave (each held message delivered once).
#[test]
fn a_held_topic_keeps_its_order_and_each_goes_once() {
    let d = idn_common::testing::TempDir::new("mqtt-held-order");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _in = rt.enter();
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Local).unwrap();
    let m = |p: &'static [u8]| Msg::new("setpoint/a", Bytes::from_static(p), 1, false);
    assert!(b.publish_or_hold(&m(b"1")).unwrap());
    // A session subscribes; before the release runs, a newer one comes.
    kept_session(&b, "plc", "setpoint/#");
    assert!(b.publish_or_hold(&m(b"2")).unwrap());
    // Another topic, nothing held for it: straight through.
    let other = Msg::new("setpoint/b", Bytes::from_static(b"x"), 1, false);
    assert!(!b.publish_or_hold(&other).unwrap());
    assert_eq!(b.release_held(None).unwrap(), 2);
    assert_eq!(b.release_held(None).unwrap(), 0);
    let q = b.queued("plc", 0, 10).unwrap();
    let got: Vec<&[u8]> = q.iter().map(|(_, m)| &m.payload[..]).collect();
    assert_eq!(got, [b"x".as_slice(), b"1".as_slice(), b"2".as_slice()]);
    assert!(!b.publish_or_hold(&m(b"3")).unwrap());
}

/// A release reads the held messages a part at a time: more than one part's worth all
/// go, in order, each once.
#[test]
fn held_messages_are_released_a_part_at_a_time() {
    let d = idn_common::testing::TempDir::new("mqtt-held-parts");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _in = rt.enter();
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Local).unwrap();
    let n = super::RELEASE_ROWS + 4;
    for i in 0..n {
        let m = Msg::new("setpoint/a", Bytes::from(i.to_string()), 1, false);
        assert!(b.publish_or_hold(&m).unwrap());
    }
    assert_eq!(b.held(), n);
    kept_session(&b, "plc", "setpoint/#");
    assert_eq!(b.release_held(None).unwrap(), n);
    assert_eq!(b.held(), 0);
    let q = b.queued("plc", 0, n + 1).unwrap();
    let got: Vec<String> = q
        .iter()
        .map(|(_, m)| String::from_utf8_lossy(&m.payload).into_owned())
        .collect();
    let want: Vec<String> = (0..n).map(|i| i.to_string()).collect();
    assert_eq!(got, want);
}

/// A session belongs to the kind of client that made it: an open (loopback) client's to
/// open clients only, a login's to that login only.
#[test]
fn a_session_is_taken_only_by_its_own_kind_of_client() {
    let alice = Some("alice".to_owned());
    let open: Option<String> = None;
    // No session yet: anyone.
    assert!(client::may_take(None, alice.as_ref()));
    assert!(client::may_take(None, open.as_ref()));
    // An open client's session: not a login's.
    assert!(client::may_take(Some(&None), open.as_ref()));
    assert!(!client::may_take(Some(&None), alice.as_ref()));
    // A login's session: that login's alone.
    assert!(client::may_take(Some(&alice), alice.as_ref()));
    assert!(!client::may_take(Some(&alice), open.as_ref()));
    assert!(!client::may_take(Some(&Some("bob".into())), alice.as_ref()));
}

/// A client id with a NUL is refused: its queue's key range would take in another's.
#[test]
fn a_client_id_with_a_nul_is_refused() {
    assert!(client::client_id_ok("app"));
    assert!(client::client_id_ok(""));
    assert!(!client::client_id_ok("a\0"));
    // Why: "a\0\u{1}"'s keys fall inside "a"'s queue range.
    let a_end = queue_key("a", u64::MAX);
    let other = queue_key("a\0\u{1}", 0);
    assert!(other.as_slice() <= a_end.as_slice() && other > queue_key("a", 0));
}

/// Expiry forgets a session still gone past its time, not one whose client is back.
#[tokio::test]
async fn expiry_forgets_only_sessions_still_gone() {
    let d = idn_common::testing::TempDir::new("mqtt-expire-recheck");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "gone", "a/#");
    kept_session(&b, "back", "a/#");
    for c in ["gone", "back"] {
        b.0.state.lock_ok().sessions.get_mut(c).unwrap().gone_ms = Some(now_ms() - 7_200_000);
    }
    // "back" reconnected: live, its gone time cleared.
    {
        let mut st = b.0.state.lock_ok();
        st.sessions.get_mut("back").unwrap().gone_ms = None;
    }
    b.expire().unwrap();
    let st = b.0.state.lock_ok();
    assert!(!st.sessions.contains_key("gone"));
    assert!(st.sessions.contains_key("back"));
}
