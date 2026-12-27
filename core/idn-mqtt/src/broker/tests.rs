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

/// The sequence number a restart would go on from for `client`'s session.
fn stored_seq(b: &Broker, client: &str) -> u64 {
    b.0.db.read(|r| last_seq(r, client)).unwrap()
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

/// A message stored for a session writes its queue row alone, not the session's record
/// again.
#[tokio::test]
async fn a_stored_message_leaves_the_session_record_alone() {
    let d = idn_common::testing::TempDir::new("mqtt-record-alone");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "app", "a/#");
    b.save_session("app", false).unwrap();
    // A record that would differ, were it written.
    let mut st = b.0.state.lock_ok();
    st.sessions.get_mut("app").unwrap().gone_ms = Some(1);
    drop(st);
    let before = b.0.db.read(|r| r.get(SESSIONS, "app")).unwrap();
    let m = Msg::new("a/b", Bytes::from_static(b"x"), 1, false);
    assert_eq!(b.publish(&m).unwrap().0, 1);
    assert_eq!(b.0.db.read(|r| r.get(SESSIONS, "app")).unwrap(), before);
    assert_eq!(stored_seq(&b, "app"), 1);
}

/// After a restart a session's numbers go on past those still stored, whatever gaps the
/// messages delivered left: none is written over.
#[test]
fn numbers_go_on_from_the_queue_after_a_restart() {
    let d = idn_common::testing::TempDir::new("mqtt-seq-restart");
    let path = d.join("mqtt.redb");
    let rt = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let m = |p: &'static [u8]| Msg::new("a/b", Bytes::from_static(p), 1, false);
    {
        let rt = rt();
        let _in = rt.enter();
        let (b, _hooks) = Broker::open_as(&path, Role::Site).unwrap();
        kept_session(&b, "app", "a/#");
        // Another client whose id begins the same: its queue isn't this one's.
        kept_session(&b, "app2", "a/#");
        b.save_session("app", false).unwrap();
        b.save_session("app2", false).unwrap();
        for p in [b"1", b"2", b"3"] {
            assert_eq!(b.publish(&m(p)).unwrap().0, 2);
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        let live = Live {
            tx,
            conn: 7,
            queued: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        b.0.state.lock_ok().live.insert("app".into(), live);
        // Not the connection's session any more: left alone.
        b.unqueue("app", 6, &[1, 2, 3]).unwrap();
        assert_eq!(b.queued("app", 0, 10).unwrap().len(), 3);
        // The first and the last delivered.
        b.unqueue("app", 7, &[1, 3]).unwrap();
        assert_eq!(b.queued("app", 0, 10).unwrap().len(), 1);
    }
    let rt = rt();
    let _in = rt.enter();
    let (b, _hooks) = Broker::open_as(&path, Role::Site).unwrap();
    assert_eq!(b.publish(&m(b"4")).unwrap().0, 2);
    let got = |c: &str| -> Vec<Vec<u8>> {
        let q = b.queued(c, 0, 10).unwrap();
        q.iter().map(|(_, m)| m.payload.to_vec()).collect()
    };
    assert_eq!(got("app"), [b"2", b"4"]);
    assert_eq!(got("app2"), [b"1", b"2", b"3", b"4"]);
}

/// PUBACKs that arrive together all leave the stored queue.
#[tokio::test]
async fn pubacks_together_empty_the_queue() {
    let d = idn_common::testing::TempDir::new("mqtt-pubacks");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "app", "a/#");
    b.save_session("app", false).unwrap();
    for i in 0..5u8 {
        assert_eq!(b.publish(&Msg::new("a/b", vec![i], 1, false)).unwrap().0, 1);
    }
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(3600);
    let (mut io, mut buf) = connect5(&b, "app", props, None).await;
    let mut acks = BytesMut::new();
    for i in 0..5u8 {
        let Some(Packet::Publish(p)) = next_packet(&mut io, &mut buf).await else {
            panic!("no message {i}");
        };
        assert_eq!(&p.payload[..], &[i]);
        let ack = PubAck {
            pkid: p.pkid,
            reason: PubAckReason::Success,
            properties: None,
        };
        Packet::PubAck(ack).write(&mut acks, None).unwrap();
    }
    assert!(packets::puback_next(&acks));
    assert!(!packets::puback_next(&acks[..3]), "not whole yet");
    assert!(!packets::puback_next(&[]));
    // And the start of a packet whose rest never comes: the queue doesn't wait for it.
    acks.extend_from_slice(&[0x40]);
    io.write_all(&acks).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !b.queued("app", 0, 10).unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the queue empties");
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
    // Its queue's keys as long as the store takes, and no longer.
    let longest = "c".repeat(CLIENT_ID_MOST);
    assert!(client::client_id_ok(&longest));
    assert_eq!(queue_key(&longest, 1).len(), idn_store::KEY_MOST);
    assert!(!client::client_id_ok(&format!("{longest}c")));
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

/// A clock put right after the start isn't time gone by for the sessions left since.
#[tokio::test]
async fn a_clock_put_right_expires_no_session() {
    let d = idn_common::testing::TempDir::new("mqtt-clock");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "gone", "a/#");
    // As opened with the clock a year behind.
    let then = now_ms() - 365 * 24 * 3600 * 1000;
    b.0.state
        .lock_ok()
        .sessions
        .get_mut("gone")
        .unwrap()
        .gone_ms = Some(then);
    *b.0.clock.lock_ok() = Clock::from(then);
    b.expire().unwrap();
    assert!(b.0.state.lock_ok().sessions.contains_key("gone"));
}

// ---- clients on an in-memory connection

use rumqttc::mqttbytes::{self as m4, v4};
use rumqttc::v5::mqttbytes::v5::{Connect, ConnectProperties, LastWill};
use tokio::io::DuplexStream;

/// A connection served by `b` as its loopback endpoint does: the client's end.
fn open_conn(b: &Broker) -> DuplexStream {
    let (io, server) = tokio::io::duplex(1 << 20);
    let b = b.clone();
    tokio::spawn(async move { b.serve_open(server, "test".into()).await });
    io
}

async fn send(io: &mut DuplexStream, p: &Packet) {
    let mut b = BytesMut::new();
    p.write(&mut b, None).unwrap();
    io.write_all(&b).await.unwrap();
}

/// The next MQTT 5 packet from the broker; `None`: it closed the connection.
async fn next_packet(io: &mut DuplexStream, buf: &mut BytesMut) -> Option<Packet> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match Packet::read(buf, None) {
                Ok(p) => return Some(p),
                Err(mb::Error::InsufficientBytes(_)) => {}
                Err(e) => panic!("{e:?}"),
            }
            if io.read_buf(buf).await.unwrap_or(0) == 0 {
                return None;
            }
        }
    })
    .await
    .expect("nothing from the broker in 5 s")
}

/// As [`next_packet`], for a 3.1.1 client.
async fn next_v311(io: &mut DuplexStream, buf: &mut BytesMut) -> Option<v4::Packet> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match v4::Packet::read(buf, 1 << 20) {
                Ok(p) => return Some(p),
                Err(m4::Error::InsufficientBytes(_)) => {}
                Err(e) => panic!("{e:?}"),
            }
            if io.read_buf(buf).await.unwrap_or(0) == 0 {
                return None;
            }
        }
    })
    .await
    .expect("nothing from the broker in 5 s")
}

/// An MQTT 5 client `id` connected (its session kept if there is one), CONNACK read.
async fn connect5(
    b: &Broker,
    id: &str,
    props: ConnectProperties,
    will: Option<LastWill>,
) -> (DuplexStream, BytesMut) {
    let mut io = open_conn(b);
    let c = Connect {
        keep_alive: 30,
        client_id: id.into(),
        clean_start: false,
        properties: Some(props),
    };
    send(&mut io, &Packet::Connect(c, will, None)).await;
    let mut buf = BytesMut::new();
    let ack = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(ack, Some(Packet::ConnAck(ref a)) if a.code == ConnectReturnCode::Success),
        "{ack:?}"
    );
    (io, buf)
}

/// What the broker still sends, read until it closes the connection.
async fn to_the_end(io: &mut DuplexStream, buf: &mut BytesMut) {
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        while io.read_buf(buf).await.unwrap_or(0) != 0 {}
    });
    end.await.expect("the broker ended the connection");
}

/// Client `id` connected to `b` from `remote` as on the network, with `login` (name,
/// password) and a session to keep: the broker's answer, and the connection.
async fn log_in5(
    b: &Broker,
    id: &str,
    login: Option<(&str, &str)>,
    remote: &str,
) -> (rumqttc::v5::mqttbytes::v5::ConnAck, DuplexStream, BytesMut) {
    let (mut io, server) = tokio::io::duplex(1 << 20);
    let (broker, from) = (b.clone(), remote.to_owned());
    tokio::spawn(async move { broker.serve(server, from).await });
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(3600);
    let c = Connect {
        keep_alive: 30,
        client_id: id.into(),
        clean_start: false,
        properties: Some(props),
    };
    let login = login.map(|(name, password)| rumqttc::v5::mqttbytes::v5::Login {
        username: name.into(),
        password: password.into(),
    });
    send(&mut io, &Packet::Connect(c, None, login)).await;
    let mut buf = BytesMut::new();
    match next_packet(&mut io, &mut buf).await {
        Some(Packet::ConnAck(a)) => (a, io, buf),
        p => panic!("not a CONNACK: {p:?}"),
    }
}

/// On the network a client gets in with a right login only, and is closed when its login is
/// removed or gets another password; an address with too many wrong tries is refused the
/// right one too.
#[tokio::test]
async fn a_client_on_the_network_needs_a_login_and_loses_it() {
    let d = idn_common::testing::TempDir::new("mqtt-network-login");
    let (b, _hooks) = Broker::open(&d.join("mqtt.redb")).unwrap();
    let right = Some(("desk", "a long password"));
    b.set_user("desk", "a long password").unwrap();
    for bad in [
        None,
        Some(("desk", "another password")),
        Some(("nobody", "a long password")),
    ] {
        let (ack, mut io, mut buf) = log_in5(&b, "app", bad, "10.0.0.1:4000").await;
        assert_eq!(ack.code, ConnectReturnCode::BadUserNamePassword);
        to_the_end(&mut io, &mut buf).await;
        assert!(buf.is_empty(), "nothing after the refusal");
    }
    assert!(b.0.state.lock_ok().sessions.is_empty());
    // Its password changed, then the login removed: DISCONNECT, not authorized (0x87).
    let (ack, mut io, mut buf) = log_in5(&b, "app", right, "10.0.0.2:4000").await;
    assert_eq!(ack.code, ConnectReturnCode::Success);
    b.set_user("desk", "a newer password").unwrap();
    to_the_end(&mut io, &mut buf).await;
    assert_eq!(&buf[..], [0xE0, 0x01, 0x87]);
    let newer = Some(("desk", "a newer password"));
    let (ack, mut io, mut buf) = log_in5(&b, "app", newer, "10.0.0.2:4000").await;
    assert_eq!(ack.code, ConnectReturnCode::Success);
    assert!(b.remove_user("desk").unwrap());
    to_the_end(&mut io, &mut buf).await;
    assert_eq!(&buf[..], [0xE0, 0x01, 0x87]);
    // Five wrong from one address: not even the right one now.
    b.set_user("desk", "a long password").unwrap();
    for _ in 0..5 {
        let wrong = Some(("desk", "another password"));
        let (ack, ..) = log_in5(&b, "app", wrong, "10.0.0.3:4000").await;
        assert_eq!(ack.code, ConnectReturnCode::BadUserNamePassword);
    }
    let (ack, ..) = log_in5(&b, "app", right, "10.0.0.3:4000").await;
    assert_eq!(ack.code, ConnectReturnCode::BadUserNamePassword);
}

/// The one login a program's settings name takes the place of the one before: the old one
/// no longer gets in, and its client ids, with what waited for them, are free for the new
/// one. (Renamed, the old login went on working, and the new one was refused its own
/// clients' ids.)
#[tokio::test]
async fn a_renamed_login_leaves_nothing_of_the_old_one() {
    let d = idn_common::testing::TempDir::new("mqtt-renamed-login");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    b.only_login("old", "a long password").unwrap();
    // A session of the old login's, a message waiting in it.
    kept_session(&b, "app", "a/#");
    {
        let mut st = b.0.state.lock_ok();
        st.sessions.get_mut("app").unwrap().user = Some("old".into());
    }
    b.save_session("app", false).unwrap();
    let m = Msg::new("a/b", Bytes::from_static(b"x"), 1, false);
    assert_eq!(b.publish(&m).unwrap().0, 1);
    // The same login set again (every start does): all kept.
    b.only_login("old", "a long password").unwrap();
    assert_eq!(b.queued("app", 0, 10).unwrap().len(), 1);
    b.only_login("new", "a long password").unwrap();
    assert_eq!(b.users().unwrap(), ["new"]);
    assert!(b.queued("app", 0, 10).unwrap().is_empty());
    let (ack, ..) = log_in5(&b, "app", Some(("old", "a long password")), "10.0.0.1:1").await;
    assert_eq!(ack.code, ConnectReturnCode::BadUserNamePassword);
    let new = Some(("new", "a long password"));
    let (ack, _io, _buf) = log_in5(&b, "app", new, "10.0.0.2:1").await;
    assert_eq!(ack.code, ConnectReturnCode::Success);
    assert!(!ack.session_present, "nothing of the old login's");
}

/// A session whose login is gone (its removal cut short) is forgotten when the broker
/// opens, with its queue; one of a login still there, and an open client's, are kept.
#[test]
fn a_session_of_a_login_that_is_gone_is_forgotten_at_a_start() {
    let d = idn_common::testing::TempDir::new("mqtt-orphan-session");
    let path = d.join("mqtt.redb");
    let rt = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    {
        let rt = rt();
        let _in = rt.enter();
        let (b, _hooks) = Broker::open_as(&path, Role::Site).unwrap();
        b.set_user("here", "a long password").unwrap();
        for (client, user) in [("a", Some("gone")), ("b", Some("here")), ("c", None)] {
            kept_session(&b, client, "a/#");
            let mut st = b.0.state.lock_ok();
            st.sessions.get_mut(client).unwrap().user = user.map(str::to_owned);
            drop(st);
            b.save_session(client, false).unwrap();
        }
        let m = Msg::new("a/b", Bytes::from_static(b"x"), 1, false);
        assert_eq!(b.publish(&m).unwrap().0, 3);
    }
    let rt = rt();
    let _in = rt.enter();
    let (b, _hooks) = Broker::open_as(&path, Role::Site).unwrap();
    let mut left: Vec<String> = b.0.state.lock_ok().sessions.keys().cloned().collect();
    left.sort();
    assert_eq!(left, ["b", "c"]);
    let waiting = |c: &str| b.queued(c, 0, 10).unwrap().len();
    assert_eq!((waiting("a"), waiting("b"), waiting("c")), (0, 1, 1));
}

/// A connection's "too far behind" count takes in a message's topic and a share for the
/// message itself, not its payload alone: empty messages with long topics added nothing.
#[test]
fn messages_with_no_payload_count_toward_too_far_behind() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let l = Live {
        tx,
        conn: 1,
        queued: Arc::new(std::sync::atomic::AtomicUsize::new(MAX_BEHIND - 4096)),
    };
    let topic = "t/".repeat(512);
    for _ in 0..10 {
        l.deliver(Msg::new(&topic, Bytes::new(), 0, false));
    }
    let mut behind = false;
    while let Ok(o) = rx.try_recv() {
        behind |= matches!(o, Out::Behind);
    }
    assert!(behind, "never told it was too far behind");
}

/// A returning session whose first stored messages have all expired still gets the
/// ones behind them (a batch that all expired put nothing in flight, and no PUBACK came
/// to ask for more).
#[tokio::test]
async fn a_stored_queue_goes_on_past_a_batch_that_all_expired() {
    let d = idn_common::testing::TempDir::new("mqtt-expired-batch");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "app", "a/#");
    b.save_session("app", false).unwrap();
    for i in 0..3u8 {
        let mut m = Msg::new("a/b", vec![i], 1, false);
        m.props.expires_ms = Some(now_ms() - 1000);
        assert_eq!(b.publish(&m).unwrap().0, 1);
    }
    let live = Msg::new("a/b", Bytes::from_static(b"live"), 1, false);
    assert_eq!(b.publish(&live).unwrap().0, 1);
    // A window of one: each read of the queue is one message.
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(3600);
    props.receive_maximum = Some(1);
    let (mut io, mut buf) = connect5(&b, "app", props, None).await;
    let p = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(p, Some(Packet::Publish(ref p)) if &p.payload[..] == b"live"),
        "{p:?}"
    );
    // The expired ones are gone; the one sent waits for its PUBACK.
    let q = b.queued("app", 0, 10).unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(&q[0].1.payload[..], b"live");
}

/// A message larger than the client's Maximum Packet Size is dropped unsent, as if sent
/// (MQTT-3.1.2-25): stored, it leaves the queue; live, it is skipped.
#[tokio::test]
async fn a_message_larger_than_the_client_takes_is_dropped_unsent() {
    let d = idn_common::testing::TempDir::new("mqtt-max-packet");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "app", "a/#");
    b.save_session("app", false).unwrap();
    let big = |qos| Msg::new("a/b", vec![0u8; 4096], qos, false);
    let small = |qos| Msg::new("a/b", Bytes::from_static(b"small"), qos, false);
    assert_eq!(b.publish(&big(1)).unwrap().0, 1);
    assert_eq!(b.publish(&small(1)).unwrap().0, 1);
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(3600);
    props.max_packet_size = Some(1024);
    let (mut io, mut buf) = connect5(&b, "app", props, None).await;
    let p = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(p, Some(Packet::Publish(ref p)) if &p.payload[..] == b"small"),
        "{p:?}"
    );
    let q = b.queued("app", 0, 10).unwrap();
    assert_eq!(q.len(), 1, "the large one left the queue");
    assert_eq!(&q[0].1.payload[..], b"small");
    // Live (QoS 0, not stored): the large one is skipped, the next one comes.
    assert_eq!(b.publish(&big(0)).unwrap(), (0, 1));
    assert_eq!(b.publish(&small(0)).unwrap(), (0, 1));
    let p = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(p, Some(Packet::Publish(ref p)) if &p.payload[..] == b"small" && p.pkid == 0),
        "{p:?}"
    );
}

/// A message with a topic or a property longer than MQTT can carry is refused before it is
/// kept or sent: it was stored under a wrapped length, and each connect of a client it was
/// sent to ended with it. One of the longest length goes as it is.
#[tokio::test]
async fn a_message_longer_than_mqtt_carries_is_refused() {
    let d = idn_common::testing::TempDir::new("mqtt-too-long");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "app", "#");
    b.save_session("app", false).unwrap();
    let ok = || Msg::new("a/b", Bytes::from_static(b"1"), 1, false);
    let long = "x".repeat(70_000);
    let mut each = vec![Msg::new(&format!("a/{long}"), Vec::new(), 1, true)];
    let props: [fn(&mut Props, String); 5] = [
        |p, l| p.user = vec![("k".into(), l)],
        |p, l| p.user = vec![(l, "v".into())],
        |p, l| p.content_type = Some(l),
        |p, l| p.response_topic = Some(l),
        |p, l| p.correlation = Some(l.into_bytes()),
    ];
    for set in props {
        let mut m = ok();
        set(&mut m.props, long.clone());
        each.push(m);
    }
    for m in &each {
        let what = m.too_long().expect("too long");
        let e = b.publish(m).unwrap_err();
        assert_eq!(idn_common::code::code_of(&e), Code::TooLarge, "{what}");
        assert!(b.publish_or_hold(m).is_err(), "{what}");
    }
    assert_eq!(b.held(), 0);
    assert!(b.retained_matching("#").is_empty());
    assert!(b.queued("app", 0, 10).unwrap().is_empty());
    // The longest.
    let mut m = Msg::new(&"t".repeat(TEXT_MOST), Bytes::from_static(b"2"), 1, false);
    m.props.user = vec![("k".into(), "v".repeat(TEXT_MOST))];
    assert_eq!(m.too_long(), None);
    assert_eq!(Msg::decode(&m.encode()).as_ref(), Some(&m));
    assert_eq!(b.publish(&m).unwrap().0, 1);
    // The client connects, and has it.
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(3600);
    let (mut io, mut buf) = connect5(&b, "app", props, None).await;
    let p = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(p, Some(Packet::Publish(ref p)) if p.topic.len() == TEXT_MOST),
        "the message"
    );
}

/// A message to retain whose topic the store can't keep is refused for good: a 3.1.1
/// client gets its PUBACK (it reconnected and sent it again for ever), and as a will, or one
/// already waiting to be stored, it doesn't keep the others from being stored.
#[tokio::test]
async fn a_topic_too_long_to_retain_is_refused_once() {
    let d = idn_common::testing::TempDir::new("mqtt-long-retained");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let topic = format!("a/{}", "x".repeat(RETAINED_TOPIC_MOST));
    let long = Msg::new(&topic, "1", 1, true);
    let e = b.publish(&long).unwrap_err();
    assert_eq!(idn_common::code::code_of(&e), Code::TooLarge);
    // Not to be retained, or deleting what is: as any other.
    b.publish(&Msg::new(&topic, "1", 1, false)).unwrap();
    b.publish(&Msg::new(&topic, "", 1, true)).unwrap();

    let mut io = open_conn(&b);
    let mut out = BytesMut::new();
    let c = v4::Connect {
        protocol: m4::Protocol::V4,
        keep_alive: 30,
        client_id: "dev".into(),
        clean_session: true,
        last_will: None,
        login: None,
    };
    v4::Packet::Connect(c).write(&mut out, 1 << 20).unwrap();
    io.write_all(&out).await.unwrap();
    let mut buf = BytesMut::new();
    let ack = next_v311(&mut io, &mut buf).await;
    assert!(matches!(ack, Some(v4::Packet::ConnAck(_))), "{ack:?}");
    let mut p = v4::Publish::new(topic.as_str(), m4::QoS::AtLeastOnce, "1");
    p.pkid = 7;
    p.retain = true;
    out.clear();
    v4::Packet::Publish(p).write(&mut out, 1 << 20).unwrap();
    io.write_all(&out).await.unwrap();
    let got = next_v311(&mut io, &mut buf).await;
    assert!(
        matches!(&got, Some(v4::Packet::PubAck(a)) if a.pkid == 7),
        "{got:?}"
    );
    assert!(b.retained_matching("#").is_empty());

    // A will with it isn't kept to be stored; one that is there all the same goes.
    assert!(b.route(&long, Some("dev"), Take::Once).is_err());
    assert!(b.0.unstored.lock_ok().matching("#").is_empty());
    b.0.unstored.lock_ok().put(&long, None);
    let state = Msg::new("a/state", "2", 1, true);
    b.0.unstored.lock_ok().put(&state, None);
    assert!(b.store_unstored());
    assert_eq!(b.retained("#", usize::MAX).unwrap().len(), 1);
    assert_eq!(
        &b.retained("a/state", usize::MAX).unwrap()[0].payload[..],
        b"2"
    );
}

/// Connections that don't log in hold only their address's places, and none past them are
/// taken: another address, and this machine, still log in.
#[tokio::test]
async fn silent_connections_from_one_address_leave_room_for_others() {
    let d = idn_common::testing::TempDir::new("mqtt-silent");
    let (b, _hooks) = Broker::open(&d.join("mqtt.redb")).unwrap();
    b.set_user("app", "a long password").unwrap();
    let mut silent = Vec::new();
    for n in 0..LOGGING_IN_PER_ADDRESS + 1 {
        let (io, server) = tokio::io::duplex(1024);
        let b = b.clone();
        tokio::spawn(async move { b.serve(server, format!("10.0.0.5:{}", 4000 + n)).await });
        silent.push(io);
    }
    // The one past the limit is closed; the others wait for their CONNECT.
    let mut last = silent.pop().unwrap();
    let mut buf = BytesMut::new();
    to_the_end(&mut last, &mut buf).await;
    assert!(buf.is_empty());
    assert_eq!(b.refused(), 1);
    assert!(!b.has_room("10.0.0.5"));
    let login = Some(("app", "a long password"));
    let (a, _io, _buf) = log_in5(&b, "far", login, "10.0.0.6:4000").await;
    assert_eq!(a.code, ConnectReturnCode::Success);
    // (Logged in, it holds no place.)
    assert_eq!(b.0.logging_in.held(), LOGGING_IN_PER_ADDRESS);
    drop(silent);
    tokio::time::timeout(Duration::from_secs(5), async {
        while b.0.logging_in.held() > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("their places are free");
}

/// On a Node's local broker a device's will goes up the link (handed over as `Local`),
/// as anything it publishes does, not to the local subscribers alone.
#[tokio::test]
async fn a_local_brokers_will_goes_up_the_link() {
    let d = idn_common::testing::TempDir::new("mqtt-local-will");
    let (b, mut hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Local).unwrap();
    let will = LastWill::new("plc/online", "false", QoS::AtLeastOnce, true, None);
    let (io, _buf) = connect5(&b, "plc", ConnectProperties::new(), Some(will)).await;
    // Gone without a DISCONNECT (its power lost).
    drop(io);
    let h = tokio::time::timeout(Duration::from_secs(5), hooks.recv())
        .await
        .expect("the will wasn't handed over")
        .unwrap();
    assert!(
        matches!(h, Hook::Local { ref msg, .. }
            if msg.topic == "plc/online" && &msg.payload[..] == b"false" && msg.retain),
        "{h:?}"
    );
}

/// A session holds at most MAX_SUBS filters: more in one SUBSCRIBE are refused (Quota
/// exceeded), one it holds may be subscribed again.
#[tokio::test]
async fn a_session_holds_a_limited_number_of_filters() {
    use rumqttc::v5::mqttbytes::v5::{Filter, Subscribe};
    let d = idn_common::testing::TempDir::new("mqtt-max-subs");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let (mut io, mut buf) = connect5(&b, "many", ConnectProperties::new(), None).await;
    let mut filters: Vec<Filter> = (0..=MAX_SUBS)
        .map(|i| Filter::new(format!("x/{i}"), QoS::AtLeastOnce))
        .collect();
    filters.push(Filter::new("x/0", QoS::AtLeastOnce));
    let s = Subscribe {
        pkid: 1,
        filters,
        properties: None,
    };
    send(&mut io, &Packet::Subscribe(s)).await;
    let Some(Packet::SubAck(a)) = next_packet(&mut io, &mut buf).await else {
        panic!("no SUBACK");
    };
    assert_eq!(a.return_codes.len(), MAX_SUBS + 2);
    assert!(matches!(a.return_codes[0], SubscribeReasonCode::Success(_)));
    assert_eq!(a.return_codes[MAX_SUBS], SubscribeReasonCode::QuotaExceeded);
    assert!(matches!(
        a.return_codes[MAX_SUBS + 1],
        SubscribeReasonCode::Success(_)
    ));
    assert_eq!(b.0.state.lock_ok().sessions["many"].subs.len(), MAX_SUBS);
}

/// A connection taken over, its kick not read yet, changes nothing in the session (the
/// new connection's) with a SUBSCRIBE: it is ended as the kick would.
#[tokio::test]
async fn a_connection_taken_over_leaves_the_session_alone() {
    use rumqttc::v5::mqttbytes::v5::{Filter, Subscribe};
    let d = idn_common::testing::TempDir::new("mqtt-taken-over");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let (mut io, mut buf) = connect5(&b, "app", ConnectProperties::new(), None).await;
    // Another connection takes the session (its kick to this one not sent here).
    let (tx, _rx) = mpsc::unbounded_channel();
    let new = Live {
        tx,
        conn: u64::MAX,
        queued: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    // (The old entry kept: dropped, its closed channel would end the connection first.)
    let _old = b.0.state.lock_ok().live.insert("app".into(), new);
    let s = Subscribe {
        pkid: 1,
        filters: vec![Filter::new("x/1", QoS::AtLeastOnce)],
        properties: None,
    };
    send(&mut io, &Packet::Subscribe(s)).await;
    // Read as bytes to the end: DISCONNECT, a length of 1, session taken over (0x8E), and
    // nothing after it.
    let end = tokio::time::timeout(Duration::from_secs(5), async {
        while io.read_buf(&mut buf).await.unwrap_or(0) != 0 {}
    });
    end.await.expect("the broker ended the connection");
    assert_eq!(&buf[..], [0xE0, 0x01, 0x8E]);
    assert!(b.0.state.lock_ok().sessions["app"].subs.is_empty());
}

/// A connection taken over, its kick not read yet, changes nothing in the session with its
/// DISCONNECT's expiry either; the session's own connection does. (A client back before its
/// old connection's DISCONNECT was read had its session end with the new one.)
#[tokio::test]
async fn a_connection_taken_over_does_not_end_the_session_with_its_disconnect() {
    let d = idn_common::testing::TempDir::new("mqtt-taken-over-disconnect");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    // DISCONNECT, normal, with a session expiry interval (0x11) of 0.
    let gone = [0xE0, 0x07, 0x00, 0x05, 0x11, 0, 0, 0, 0];
    let kept = || {
        let mut p = ConnectProperties::new();
        p.session_expiry_interval = Some(3600);
        p
    };
    let (mut io, mut buf) = connect5(&b, "app", kept(), None).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    let new = Live {
        tx,
        conn: u64::MAX,
        queued: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    // (The old entry kept: dropped, its closed channel would end the connection first.)
    let _old = b.0.state.lock_ok().live.insert("app".into(), new);
    io.write_all(&gone).await.unwrap();
    to_the_end(&mut io, &mut buf).await;
    assert_eq!(b.0.state.lock_ok().sessions["app"].expiry_s, 3600);
    // The session's own connection: its last word is taken, and the session is gone.
    let (mut io, mut buf) = connect5(&b, "other", kept(), None).await;
    assert_eq!(b.0.state.lock_ok().sessions["other"].expiry_s, 3600);
    io.write_all(&gone).await.unwrap();
    to_the_end(&mut io, &mut buf).await;
    assert!(!b.0.state.lock_ok().sessions.contains_key("other"));
}

/// A SUBSCRIBE's retained messages are read no further than its limit, not the whole
/// retained store first.
#[tokio::test]
async fn retained_messages_are_read_no_further_than_the_limit() {
    let d = idn_common::testing::TempDir::new("mqtt-retained-limit");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    for i in 0..3u8 {
        b.publish(&Msg::new(&format!("a/{i}"), vec![i; 1000], 0, true))
            .unwrap();
    }
    assert_eq!(b.retained("#", usize::MAX).unwrap().len(), 3);
    // The first one takes it past the limit: the read stops there.
    assert_eq!(b.retained("#", 1).unwrap().len(), 1);
}

/// What the program publishes, and a will, that the store doesn't take still goes to the
/// clients connected; the newest retained one of a topic is stored once the store works.
#[tokio::test]
async fn the_programs_own_messages_outlive_a_store_that_fails() {
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-own-unstored");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "gone", "a/#");
    let (mut io, mut buf) = connect5(&b, "panel", ConnectProperties::new(), None).await;
    let subscribe = Packet::Subscribe(rumqttc::v5::mqttbytes::v5::Subscribe {
        pkid: 1,
        filters: vec![rumqttc::v5::mqttbytes::v5::Filter::new(
            "a/#",
            QoS::AtMostOnce,
        )],
        properties: None,
    });
    send(&mut io, &subscribe).await;
    next_packet(&mut io, &mut buf).await.expect("a SUBACK");
    b.publish(&Msg::new("a/state", "old", 1, true)).unwrap();
    b.0.fail_writes.store(true, Ordering::Relaxed);
    assert!(b.publish(&Msg::new("a/state", "1", 1, true)).is_err());
    assert!(b.publish(&Msg::new("a/state", "2", 1, true)).is_err());
    assert!(b.publish(&Msg::new("a/event", "sos", 1, false)).is_err());
    for payload in ["old", "1", "2", "sos"] {
        let got = next_packet(&mut io, &mut buf).await;
        assert!(
            matches!(&got, Some(Packet::Publish(p)) if p.payload == payload),
            "{got:?}"
        );
    }
    // Whoever subscribes meanwhile gets the newest, and a client back takes its will away.
    let now = |b: &Broker| b.retained_matching("a/state")[0].payload.clone();
    assert_eq!(now(&b), "2");
    let will = Msg::new("a/will", "offline", 1, true);
    assert!(b.route(&will, Some("dev"), Take::Once).is_err());
    assert_eq!(b.retained_matching("a/will").len(), 1);
    let _dev = connect5(&b, "dev", ConnectProperties::new(), None).await;
    assert!(b.retained_matching("a/will").is_empty());
    assert!(!b.store_unstored());
    b.0.fail_writes.store(false, Ordering::Relaxed);
    assert!(b.store_unstored());
    assert_eq!(now(&b), "2");
    let queued = b.queued("gone", 0, 100).unwrap();
    let last = queued.last().expect("stored for the one away");
    assert_eq!(last.1.payload, "2");
}

/// Messages published together are one write, handed over in order as those published one by
/// one are; when the store fails none of them is kept or handed over, and
/// [`Broker::publish_all`] then does as for each alone.
#[tokio::test]
async fn messages_published_together_are_one_write() {
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-together");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    kept_session(&b, "gone", "a/#");
    let (mut io, mut buf) = connect5(&b, "panel", ConnectProperties::new(), None).await;
    let subscribe = Packet::Subscribe(rumqttc::v5::mqttbytes::v5::Subscribe {
        pkid: 1,
        filters: vec![rumqttc::v5::mqttbytes::v5::Filter::new(
            "a/#",
            QoS::AtMostOnce,
        )],
        properties: None,
    });
    send(&mut io, &subscribe).await;
    next_packet(&mut io, &mut buf).await.expect("a SUBACK");
    let msgs = |of: &str| -> Vec<Msg> {
        ["x", "y", "x"]
            .iter()
            .enumerate()
            .map(|(n, t)| Msg::new(&format!("a/{t}"), format!("{of}{n}"), 1, true))
            .collect()
    };
    let queued = |b: &Broker| b.queued("gone", 0, 100).unwrap().len();
    let kept = |b: &Broker, t: &str| b.retained_matching(t)[0].payload.clone();
    let writes = |b: &Broker| b.0.writes.swap(0, Ordering::Relaxed);
    writes(&b);
    assert_eq!(b.publish_together(&msgs("one")).unwrap(), 3);
    assert_eq!(writes(&b), 1);
    assert_eq!(
        (kept(&b, "a/x"), kept(&b, "a/y")),
        ("one2".into(), "one1".into())
    );
    assert_eq!(queued(&b), 3);
    // What is retained is counted as the store has it.
    let counted = *b.0.order.lock_ok();
    assert_eq!(counted, Some(b.retained_size(&mut None).unwrap()));
    // The store fails: none of them, to nobody.
    b.0.fail_writes.store(true, Ordering::Relaxed);
    assert!(b.publish_together(&msgs("two")).is_err());
    assert_eq!((kept(&b, "a/x"), queued(&b)), ("one2".into(), 3));
    // Not to be published again: to who is connected, and stored later.
    b.publish_all(&msgs("three"));
    assert_eq!(kept(&b, "a/x"), "three2");
    b.0.fail_writes.store(false, Ordering::Relaxed);
    assert!(b.store_unstored());
    for payload in ["one0", "one1", "one2", "three0", "three1", "three2"] {
        let got = next_packet(&mut io, &mut buf).await;
        assert!(
            matches!(&got, Some(Packet::Publish(p)) if p.payload == payload),
            "{payload}: {got:?}"
        );
    }
    // Nobody to store it for: no write at all.
    writes(&b);
    let brief = [
        Msg::new("b/x", "1", 1, false),
        Msg::new("b/y", "2", 1, false),
    ];
    assert_eq!(b.publish_together(&brief).unwrap(), 0);
    assert_eq!(writes(&b), 0);
}

/// With a store that takes no writes, a client with nothing to keep still connects; one
/// with a session to keep is told to try later, and its old messages don't come back
/// after the clean start it asked for.
#[tokio::test]
async fn a_client_with_nothing_to_keep_connects_without_the_store() {
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-connect-unsaved");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let mut keep = ConnectProperties::new();
    keep.session_expiry_interval = Some(3600);
    kept_session(&b, "app", "a/#");
    b.publish(&Msg::new("a/x", "old", 1, false)).unwrap();
    b.0.fail_writes.store(true, Ordering::Relaxed);
    let _brief = connect5(&b, "brief", ConnectProperties::new(), None).await;
    let mut io = open_conn(&b);
    let c = Connect {
        keep_alive: 30,
        client_id: "app".into(),
        clean_start: true,
        properties: Some(keep.clone()),
    };
    send(&mut io, &Packet::Connect(c, None, None)).await;
    let mut buf = BytesMut::new();
    let ack = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(&ack, Some(Packet::ConnAck(a)) if a.code == ConnectReturnCode::ServerBusy),
        "{ack:?}"
    );
    assert!(next_packet(&mut io, &mut buf).await.is_none());
    b.0.fail_writes.store(false, Ordering::Relaxed);
    let _app = connect5(&b, "app", keep, None).await;
    assert!(b.queued("app", 0, 100).unwrap().is_empty());
}

/// A SUBSCRIBE whose retained messages can't be read is refused, not acknowledged without
/// them.
#[tokio::test]
async fn a_subscription_whose_retained_messages_cant_be_read_is_refused() {
    use rumqttc::v5::mqttbytes::v5::{Filter, Subscribe};
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-retained-unread");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let (mut io, mut buf) = connect5(&b, "panel", ConnectProperties::new(), None).await;
    b.0.fail_reads.store(true, Ordering::Relaxed);
    let subscribe = Packet::Subscribe(Subscribe {
        pkid: 1,
        filters: vec![Filter::new("a/#", QoS::AtLeastOnce)],
        properties: None,
    });
    send(&mut io, &subscribe).await;
    let got = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(&got, Some(Packet::SubAck(a))
            if a.return_codes == [SubscribeReasonCode::Unspecified]),
        "{got:?}"
    );
    assert!(b.0.state.lock_ok().sessions["panel"].subs.is_empty());
}

/// A 3.1.1 client's QoS 1 publish that is not kept (nobody takes a local broker's
/// messages) isn't acknowledged: 3.1.1 has no failure PUBACK, so the connection is closed
/// and the client sends it again. One to a reserved topic is acknowledged and dropped: it
/// would be refused every time.
#[tokio::test]
async fn a_v311_publish_not_kept_closes_the_connection_unacked() {
    for (role, topic) in [(Role::Site, "idn/site/x"), (Role::Local, "plc/x")] {
        let d = idn_common::testing::TempDir::new("mqtt-v311-not-taken");
        let (b, hooks) = Broker::open_as(&d.join("mqtt.redb"), role).unwrap();
        drop(hooks);
        let mut io = open_conn(&b);
        let mut out = BytesMut::new();
        let c = v4::Connect {
            protocol: m4::Protocol::V4,
            keep_alive: 30,
            client_id: "dev".into(),
            clean_session: true,
            last_will: None,
            login: None,
        };
        v4::Packet::Connect(c).write(&mut out, 1 << 20).unwrap();
        io.write_all(&out).await.unwrap();
        let mut buf = BytesMut::new();
        let ack = next_v311(&mut io, &mut buf).await;
        assert!(matches!(ack, Some(v4::Packet::ConnAck(_))), "{ack:?}");
        let mut p = v4::Publish::new(topic, m4::QoS::AtLeastOnce, "1");
        p.pkid = 7;
        out.clear();
        v4::Packet::Publish(p).write(&mut out, 1 << 20).unwrap();
        io.write_all(&out).await.unwrap();
        let got = next_v311(&mut io, &mut buf).await;
        match role {
            Role::Site => assert!(
                matches!(&got, Some(v4::Packet::PubAck(a)) if a.pkid == 7),
                "{got:?}"
            ),
            _ => assert!(got.is_none(), "{role:?}: {got:?}"),
        }
    }
}

/// A message whose store write fails (a full disk) is handed to nobody: not to the
/// program, not to a client connected. Sent again once the store works, it comes once.
#[tokio::test]
async fn a_message_not_stored_reaches_nobody_until_it_is() {
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-write-fails");
    let (b, mut hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Local).unwrap();
    // One session kept (so the message is stored), and one client connected now.
    kept_session(&b, "gone", "plc/#");
    b.0.state.lock_ok().sessions.insert(
        "panel".into(),
        SessionRec {
            subs: vec![Sub {
                filter: "plc/#".into(),
                qos: 1,
                nolocal: false,
                rap: false,
            }],
            ..Default::default()
        },
    );
    let (tx, mut panel) = mpsc::unbounded_channel();
    b.0.state.lock_ok().live.insert(
        "panel".into(),
        Live {
            tx,
            conn: 9,
            queued: Arc::default(),
        },
    );
    let (mut io, mut buf) = connect5(&b, "dev", ConnectProperties::new(), None).await;
    while hooks.try_recv().is_ok() {}
    let publish = |dup: bool| {
        let mut p = Publish::new("plc/x", QoS::AtLeastOnce, "1", None);
        p.pkid = 7;
        p.dup = dup;
        Packet::Publish(p)
    };
    b.0.fail_writes.store(true, Ordering::Relaxed);
    send(&mut io, &publish(false)).await;
    let got = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(&got, Some(Packet::PubAck(a)) if a.reason == PubAckReason::UnspecifiedError),
        "{got:?}"
    );
    assert!(hooks.try_recv().is_err(), "handed to the program");
    assert!(panel.try_recv().is_err(), "handed to a client");
    // The store works again, and the client sends it again.
    b.0.fail_writes.store(false, Ordering::Relaxed);
    send(&mut io, &publish(true)).await;
    match hooks.recv().await {
        Some(Hook::Local { msg, saved }) => {
            assert_eq!(msg.topic, "plc/x");
            saved.done(true);
        }
        h => panic!("{h:?}"),
    }
    let got = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(&got, Some(Packet::PubAck(a)) if a.reason == PubAckReason::Success),
        "{got:?}"
    );
    assert!(matches!(panel.try_recv(), Ok(Out::Deliver(_))));
    assert!(panel.try_recv().is_err(), "once");
    assert!(hooks.try_recv().is_err(), "once");
}

/// A message published whole while the store takes nothing goes to nobody and isn't stored
/// later by itself: tried again until the store works, it comes once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_published_whole_comes_once_however_often_it_is_tried() {
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-whole-once");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    b.0.state.lock_ok().sessions.insert(
        "panel".into(),
        SessionRec {
            subs: vec![Sub {
                filter: "idn/+/v/#".into(),
                qos: 0,
                nolocal: false,
                rap: false,
            }],
            ..Default::default()
        },
    );
    let (tx, mut panel) = mpsc::unbounded_channel();
    b.0.state.lock_ok().live.insert(
        "panel".into(),
        Live {
            tx,
            conn: 9,
            queued: Arc::default(),
        },
    );
    let value = Msg::new("idn/booth/v/one", Bytes::from_static(b"1"), 1, true);
    b.0.fail_writes.store(true, Ordering::Relaxed);
    for _ in 0..3 {
        assert!(b.publish_together(std::slice::from_ref(&value)).is_err());
    }
    assert!(panel.try_recv().is_err(), "handed to a client");
    assert!(b.0.unstored.lock_ok().matching("#").is_empty());
    b.0.fail_writes.store(false, Ordering::Relaxed);
    b.publish_together(std::slice::from_ref(&value)).unwrap();
    assert!(matches!(panel.try_recv(), Ok(Out::Deliver(_))));
    assert!(panel.try_recv().is_err(), "once");
}

/// A message for a machine's local MQTT is acknowledged once it is held for the machine:
/// one that couldn't be is answered as failed, and sent again it is handed over again. One
/// let go without a word is taken as held.
#[tokio::test]
async fn a_message_down_is_acknowledged_once_it_is_held() {
    let d = idn_common::testing::TempDir::new("mqtt-down-saved");
    let (b, mut hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    b.set_commands(true);
    let (mut io, mut buf) = connect5(&b, "app", ConnectProperties::new(), None).await;
    while hooks.try_recv().is_ok() {}
    for (pkid, dup, word, want) in [
        (7, false, Some(false), PubAckReason::UnspecifiedError),
        (7, true, Some(true), PubAckReason::Success),
        (8, false, None, PubAckReason::Success),
    ] {
        let mut p = Publish::new("idn/pd/to/plc/x", QoS::AtLeastOnce, "1", None);
        p.pkid = pkid;
        p.dup = dup;
        send(&mut io, &Packet::Publish(p)).await;
        match hooks.recv().await {
            Some(Hook::Down {
                machine,
                topic,
                saved,
                ..
            }) => {
                assert_eq!((machine.as_str(), topic.as_str()), ("pd", "plc/x"));
                let early =
                    tokio::time::timeout(Duration::from_millis(50), io.read_buf(&mut buf)).await;
                assert!(early.is_err(), "acknowledged before it was held");
                match word {
                    Some(ok) => saved.done(ok),
                    None => drop(saved),
                }
            }
            h => panic!("{h:?}"),
        }
        let got = next_packet(&mut io, &mut buf).await;
        assert!(
            matches!(&got, Some(Packet::PubAck(a)) if a.pkid == pkid && a.reason == want),
            "{got:?}"
        );
    }
    // Taken once: the same one sent again isn't handed over a second time.
    let mut p = Publish::new("idn/pd/to/plc/x", QoS::AtLeastOnce, "1", None);
    p.pkid = 7;
    p.dup = true;
    send(&mut io, &Packet::Publish(p)).await;
    let got = next_packet(&mut io, &mut buf).await;
    assert!(
        matches!(&got, Some(Packet::PubAck(a)) if a.reason == PubAckReason::Success),
        "{got:?}"
    );
    assert!(hooks.try_recv().is_err(), "once");
}

/// A SUBSCRIBE of a session to keep is refused while the session can't be saved, and
/// changes nothing; one of a session that ends with its connection has nothing to save.
/// Sent again once the store works, it is taken and stored.
#[tokio::test]
async fn a_subscription_that_cant_be_saved_is_refused() {
    use rumqttc::v5::mqttbytes::v5::{Filter, Subscribe};
    use std::sync::atomic::Ordering;
    let d = idn_common::testing::TempDir::new("mqtt-subscribe-unsaved");
    let (b, mut hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let mut keep = ConnectProperties::new();
    keep.session_expiry_interval = Some(3600);
    let (mut kept, mut kept_buf) = connect5(&b, "kept", keep, None).await;
    let (mut brief, mut brief_buf) = connect5(&b, "brief", ConnectProperties::new(), None).await;
    let subscribe = |pkid| {
        Packet::Subscribe(Subscribe {
            pkid,
            filters: vec![Filter::new("a/#", QoS::AtLeastOnce)],
            properties: None,
        })
    };
    let taken = |p: Option<Packet>| match p {
        Some(Packet::SubAck(a)) => matches!(a.return_codes[..], [SubscribeReasonCode::Success(_)]),
        p => panic!("no SUBACK: {p:?}"),
    };
    b.0.fail_writes.store(true, Ordering::Relaxed);
    send(&mut kept, &subscribe(1)).await;
    assert!(!taken(next_packet(&mut kept, &mut kept_buf).await));
    assert!(b.0.sessions_unsaved.load(Ordering::Relaxed));
    assert!(b.0.state.lock_ok().sessions["kept"].subs.is_empty());
    assert!(hooks.try_recv().is_err(), "nobody subscribed");
    send(&mut brief, &subscribe(1)).await;
    assert!(taken(next_packet(&mut brief, &mut brief_buf).await));
    b.0.fail_writes.store(false, Ordering::Relaxed);
    send(&mut kept, &subscribe(2)).await;
    assert!(taken(next_packet(&mut kept, &mut kept_buf).await));
    assert!(!b.0.sessions_unsaved.load(Ordering::Relaxed));
    let rec = b.0.db.read(|r| r.get(SESSIONS, "kept")).unwrap().unwrap();
    let rec = serde_json::from_slice::<SessionRec>(&rec).unwrap();
    assert_eq!(rec.subs.len(), 1);
}

/// Clients gone from the QoS 1 resend memory are let go, but over 1024 of them the whole
/// map is swept at most every `RECENT_SWEEP`, not on every message.
#[test]
fn clients_gone_are_swept_now_and_then() {
    let Some(old) = std::time::Instant::now().checked_sub(Duration::from_secs(700)) else {
        idn_common::testing::skip("host", "up for less than 700 s");
        return;
    };
    let fill = |st: &mut State| {
        for i in 0..1100 {
            st.recent
                .entry(format!("gone-{i}"))
                .or_default()
                .push_back((1, 0, old));
        }
    };
    let m = Msg::new("app/x", Bytes::from_static(b"1"), 1, false);
    let mut st = State::default();
    fill(&mut st);
    assert!(!st.seen_before("here", 1, &m, false));
    assert_eq!(st.recent.len(), 1);
    // Again at once: not swept again.
    fill(&mut st);
    assert!(!st.seen_before("here", 2, &m, false));
    assert_eq!(st.recent.len(), 1101);
    // Taken, and sent again: still known.
    st.taken("here", 2, &m);
    assert!(st.seen_before("here", 2, &m, true));
}

/// A broker let go of closes its store, so the file opens again: the expiry task held it
/// (and mqtt.redb stayed open after a stop or a failed start).
#[test]
fn a_broker_let_go_of_closes_its_store() {
    let d = idn_common::testing::TempDir::new("mqtt-let-go");
    let path = d.join("mqtt.redb");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let _in = rt.enter();
    let (b, hooks) = Broker::open_as(&path, Role::Local).unwrap();
    drop((b, hooks));
    let (b, _hooks) = Broker::open_as(&path, Role::Local).expect("the store was closed");
    drop(b);
}

/// A machine's programs that all log in at once with the right password all get in, more of
/// them than an address may have tries.
#[tokio::test]
async fn right_logins_at_once_from_one_address_all_get_in() {
    let d = idn_common::testing::TempDir::new("mqtt-logins-at-once");
    let (b, _hooks) = Broker::open(&d.join("mqtt.redb")).unwrap();
    b.set_user("machine", "a long password").unwrap();
    let all: Vec<_> = (0..8)
        .map(|_| {
            let b = b.clone();
            tokio::spawn(
                async move { b.login("machine", "a long password", "10.0.0.5:4000").await },
            )
        })
        .collect();
    for one in all {
        assert_eq!(one.await.unwrap(), Ok(()));
    }
    assert_eq!(
        b.login("machine", "another password", "10.0.0.5:4000")
            .await,
        Err(ConnectReturnCode::BadUserNamePassword)
    );
}

/// Retained messages have a limit in number and in bytes: a client's past it is refused
/// (Quota exceeded) and reaches nobody; its topic's next value, a topic cleared and the
/// program's own still go in.
#[tokio::test]
async fn retained_messages_past_the_limit_are_refused() {
    let d = idn_common::testing::TempDir::new("mqtt-retained-full");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    b.set_retained_limits(RetainedLimits {
        count: 2,
        bytes: 1000,
    });
    kept_session(&b, "app", "a/#");
    b.save_session("app", false).unwrap();
    let (mut io, mut buf) = connect5(&b, "dev", ConnectProperties::new(), None).await;
    let mut pkid = 0;
    let mut publish = async |topic: &str, payload: Vec<u8>| {
        pkid += 1;
        let mut p = Publish::new(topic, QoS::AtLeastOnce, payload, None);
        p.pkid = pkid;
        p.retain = true;
        send(&mut io, &Packet::Publish(p)).await;
        match next_packet(&mut io, &mut buf).await {
            Some(Packet::PubAck(a)) => a.reason,
            p => panic!("{p:?}"),
        }
    };
    let (ok, full) = (PubAckReason::Success, PubAckReason::QuotaExceeded);
    assert_eq!(publish("a/1", vec![1]).await, ok);
    assert_eq!(publish("a/2", vec![1; 500]).await, ok);
    assert_eq!(stored_seq(&b, "app"), 2);
    // A third topic: too many. Nobody got it.
    assert_eq!(publish("a/3", vec![1]).await, full);
    assert_eq!(stored_seq(&b, "app"), 2);
    // Another value of a topic there is no more in number, but may be too large.
    assert_eq!(publish("a/1", vec![2]).await, ok);
    assert_eq!(publish("a/1", vec![2; 600]).await, full);
    assert_eq!(&b.retained("a/1", usize::MAX).unwrap()[0].payload[..], &[2]);
    // One cleared makes room.
    assert_eq!(publish("a/2", vec![]).await, ok);
    assert_eq!(publish("a/3", vec![1]).await, ok);
    // The program's own always goes in.
    b.publish(&Msg::new("idn/site/x", vec![1; 2000], 1, true))
        .unwrap();
    assert_eq!(b.retained("#", usize::MAX).unwrap().len(), 3);
    // What is counted is what the store has.
    let counted = b.0.order.lock_ok().unwrap();
    let read = b.retained_size(&mut None).unwrap();
    assert_eq!((counted.count, counted.bytes), (read.count, read.bytes));
}

/// What the Site Manager hands on from machines takes none of the clients' room, however
/// much it is; a machine's are deleted together, and nobody else's.
#[tokio::test]
async fn machines_values_take_none_of_the_clients_room() {
    let d = idn_common::testing::TempDir::new("mqtt-retained-machines");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    b.set_retained_limits(RetainedLimits {
        count: 1,
        bytes: 1000,
    });
    for i in 0..5 {
        b.publish(&Msg::new(&format!("idn/m1/v/{i}"), vec![1; 900], 1, true))
            .unwrap();
    }
    b.publish(&Msg::new("idn/m10/v/a", vec![1], 1, true))
        .unwrap();
    let client = |topic: &str| {
        let m = Msg::new(topic, vec![1], 1, true);
        b.route(&m, Some("dev"), Take::Whole)
    };
    client("a/1").unwrap();
    assert!(is_retained_full(&client("a/2").unwrap_err()));
    // Counted the same from the store.
    let read = b.retained_size(&mut None).unwrap();
    assert_eq!(read.count, 1);
    let gone = b.forget_retained_under(&["idn/m1/v/".to_owned()]).unwrap();
    assert_eq!(gone, 5);
    assert_eq!(b.retained("#", usize::MAX).unwrap().len(), 2);
    assert!(client("a/2").is_err(), "the clients' limit is as it was");
}

/// Retained messages whose expiry passed are deleted from the store, and no longer count.
#[tokio::test]
async fn expired_retained_messages_are_deleted() {
    let d = idn_common::testing::TempDir::new("mqtt-retained-expired");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    for (topic, expires_ms) in [
        ("a/past", Some(now_ms() - 1000)),
        ("a/later", Some(now_ms() + 3_600_000)),
        ("a/ever", None),
    ] {
        let mut m = Msg::new(topic, vec![1], 1, true);
        m.props.expires_ms = expires_ms;
        b.publish(&m).unwrap();
    }
    assert_eq!(b.0.db.read(|r| r.len(RETAINED)).unwrap(), 3);
    b.expire().unwrap();
    assert_eq!(b.0.db.read(|r| r.len(RETAINED)).unwrap(), 2);
    assert_eq!(b.0.order.lock_ok().unwrap().count, 2);
    let left: Vec<String> = b
        .retained("#", usize::MAX)
        .unwrap()
        .into_iter()
        .map(|m| m.topic)
        .collect();
    assert_eq!(left, ["a/ever", "a/later"]);
}

// ---- packets byte by byte, and what the store and the link hold

/// A packet: its first byte, its length and `parts` one after the other.
fn raw(head: u8, parts: &[&[u8]]) -> Vec<u8> {
    let body = parts.concat();
    assert!(body.len() < 0x80, "a length of one byte");
    [&[head, body.len() as u8][..], &body].concat()
}

/// A text as a packet holds it: its length, then its bytes.
fn text(s: &str) -> Vec<u8> {
    [&(s.len() as u16).to_be_bytes()[..], s.as_bytes()].concat()
}

/// A 3.1.1 CONNECT with `flags`, the client id first in what follows.
fn connect_v311(flags: u8, rest: &[&str]) -> Vec<u8> {
    let rest: Vec<u8> = rest.iter().flat_map(|s| text(s)).collect();
    raw(0x10, &[&text("MQTT"), &[4, flags, 0, 30], &rest])
}

/// Sends `packet` and reads as many bytes as `answer` has: the same.
async fn answered(io: &mut DuplexStream, packet: &[u8], answer: &[u8]) {
    io.write_all(packet).await.unwrap();
    let mut got = vec![0; answer.len()];
    tokio::time::timeout(Duration::from_secs(5), io.read_exact(&mut got))
        .await
        .expect("nothing from the broker in 5 s")
        .expect("the broker's answer");
    assert_eq!(got, answer);
}

/// The broker ends the connection with nothing more sent.
async fn closed(io: &mut DuplexStream) {
    let mut rest = BytesMut::new();
    to_the_end(io, &mut rest).await;
    assert!(rest.is_empty(), "{rest:?}");
}

/// A 3.1.1 client's whole life, in the bytes it sends and gets: it subscribes (a filter
/// that isn't one is refused by itself), gets messages at the QoS it asked for, finds what
/// came while it was away in the session it kept, and gets nothing more of a filter it took
/// off. A clean session forgets it.
#[tokio::test]
async fn a_v311_client_subscribes_and_finds_its_session_again() {
    let d = idn_common::testing::TempDir::new("mqtt-v311-session");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let publish = |topic: &str, payload: &'static [u8]| {
        b.publish(&Msg::new(topic, Bytes::from_static(payload), 1, false))
            .unwrap()
    };
    let kept = connect_v311(0, &["ha"]);
    let mut io = open_conn(&b);
    answered(&mut io, &kept, &[0x20, 2, 0, 0]).await;
    let subscribe = raw(
        0x82,
        &[
            &[0, 1],
            &text("a/#"),
            &[1],
            &text("b/+"),
            &[0],
            &text("a/#/b"),
            &[1],
        ],
    );
    answered(&mut io, &subscribe, &[0x90, 5, 0, 1, 1, 0, 0x80]).await;
    publish("a/b", b"one");
    let one = raw(0x32, &[&text("a/b"), &[0, 1], b"one"]);
    answered(&mut io, &[], &one).await;
    // Acknowledged, and gone with a DISCONNECT.
    io.write_all(&[0x40, 2, 0, 1, 0xE0, 0]).await.unwrap();
    closed(&mut io).await;
    publish("a/b", b"two");

    let mut io = open_conn(&b);
    answered(&mut io, &kept, &[0x20, 2, 1, 0]).await;
    let two = raw(0x32, &[&text("a/b"), &[0, 1], b"two"]);
    answered(&mut io, &[], &two).await;
    answered(&mut io, &[0x40, 2, 0, 1, 0xC0, 0], &[0xD0, 0]).await;
    let unsubscribe = raw(0xA2, &[&[0, 2], &text("a/#")]);
    answered(&mut io, &unsubscribe, &[0xB0, 2, 0, 2]).await;
    publish("a/b", b"three");
    publish("b/x", b"four");
    let four = raw(0x30, &[&text("b/x"), b"four"]);
    answered(&mut io, &[], &four).await;

    // (Its other connection is closed, with no packet: 3.1.1 has none for it.)
    let mut clean = open_conn(&b);
    let start = connect_v311(0x02, &["ha"]);
    answered(&mut clean, &start, &[0x20, 2, 0, 0]).await;
    closed(&mut io).await;
    assert!(b.0.state.lock_ok().sessions["ha"].subs.is_empty());
}

/// A 3.1.1 client refused is told why in 3.1.1's own codes: no client id for a session to
/// keep, a wrong login. Its will comes when it goes without a DISCONNECT.
#[tokio::test]
async fn a_v311_client_is_refused_in_its_own_codes_and_leaves_its_will() {
    let d = idn_common::testing::TempDir::new("mqtt-v311-refused");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let mut io = open_conn(&b);
    answered(&mut io, &connect_v311(0, &[""]), &[0x20, 2, 0, 2]).await;
    closed(&mut io).await;

    b.set_user("desk", "a long password").unwrap();
    for (password, code) in [("another password", 4), ("a long password", 0)] {
        let (mut io, server) = tokio::io::duplex(1 << 20);
        let broker = b.clone();
        tokio::spawn(async move { broker.serve(server, "10.0.0.1:4000".into()).await });
        let c = connect_v311(0xC2, &["desk-1", "desk", password]);
        answered(&mut io, &c, &[0x20, 2, 0, code]).await;
    }

    let mut reads = open_conn(&b);
    answered(&mut reads, &connect_v311(2, &["reads"]), &[0x20, 2, 0, 0]).await;
    let all = raw(0x82, &[&[0, 1], &text("plc/#"), &[1]]);
    answered(&mut reads, &all, &[0x90, 3, 0, 1, 1]).await;
    let mut plc = open_conn(&b);
    // (A will of QoS 1, a clean session.)
    let c = connect_v311(0x0E, &["plc", "plc/online", "no"]);
    answered(&mut plc, &c, &[0x20, 2, 0, 0]).await;
    drop(plc);
    let will = raw(0x32, &[&text("plc/online"), &[0, 1], b"no"]);
    answered(&mut reads, &[], &will).await;
}

/// What isn't MQTT as the broker takes it ends its own connection, with the reason where
/// MQTT 5 has one, and no other: a first packet that is no CONNECT, one too large or cut
/// short, a second CONNECT, QoS 2, a PUBLISH whose topic runs past its end.
#[tokio::test]
async fn a_broken_packet_ends_its_own_connection_alone() {
    let d = idn_common::testing::TempDir::new("mqtt-broken-packets");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let (mut other, mut others) = connect5(&b, "other", ConnectProperties::new(), None).await;
    let first = async |bytes: &[u8]| {
        let (mut io, server) = tokio::io::duplex(1 << 20);
        let b = b.clone();
        let served = tokio::spawn(async move { b.client(server, true, "test").await });
        io.write_all(bytes).await.unwrap();
        // (No more comes: the client's half closed.)
        io.shutdown().await.unwrap();
        closed(&mut io).await;
        served.await.unwrap().unwrap_err().to_string()
    };
    let no_connect = first(&[0xC0, 0].repeat(6)).await;
    assert!(no_connect.contains("wasn't CONNECT"), "{no_connect}");
    for level in [4, 5] {
        // One of 64 KB and a byte more: refused by its length, the rest not waited for.
        let length = [0x10, 0x81, 0x80, 0x04];
        let head = [&length[..], &text("MQTT"), &[level, 2, 0, 30]].concat();
        let large = first(&head).await;
        assert_ne!(large, "closed", "level {level}");
        let cut = connect_v311(2, &["a client's id"]);
        let mut cut = cut[..cut.len() - 3].to_vec();
        cut[8] = level;
        assert_eq!(first(&cut).await, "closed", "level {level}");
    }

    let second = raw(0x10, &[&text("MQTT"), &[5, 2, 0, 30, 0], &text("x")]);
    let qos_2 = raw(0x34, &[&text("a/b"), &[0, 1, 0], b"x"]);
    let past_its_end = raw(0x32, &[&[0, 100], b"a/b"]);
    let ends: [(Vec<u8>, &[u8]); 3] = [
        (second, &[0xE0, 1, 0x82]),
        (qos_2, &[0xE0, 1, 0x9B]),
        (past_its_end, &[]),
    ];
    for (bytes, end) in ends {
        let (mut io, mut buf) = connect5(&b, "bad", ConnectProperties::new(), None).await;
        io.write_all(&bytes).await.unwrap();
        to_the_end(&mut io, &mut buf).await;
        assert_eq!(&buf[..], end, "after {bytes:x?}");
    }
    other.write_all(&[0xC0, 0]).await.unwrap();
    let pong = next_packet(&mut other, &mut others).await;
    assert!(matches!(pong, Some(Packet::PingResp(_))), "{pong:?}");
}

/// A will on a topic only the Site Manager writes is dropped, as a publish to it is: with a
/// CONNECT and a cable pulled a client would have written what machines send.
#[tokio::test]
async fn a_will_on_a_reserved_topic_is_not_published() {
    let d = idn_common::testing::TempDir::new("mqtt-forged-wills");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let topics = [
        "idn/site/events",
        "idn/pd/status",
        "idn/pd/report",
        "idn/pd/v/silo/3",
        "idn/pd/m/batch.ticket",
        "idn/pd/f/report",
        "idn/pd/req/recipe",
        "idn/pd/chat-in",
        "idn/pd/local/plc/x",
        "app/online",
    ];
    for topic in topics {
        assert_eq!(b.client_may_publish(topic), topic == "app/online");
        let will = LastWill::new(topic, "forged", QoS::AtLeastOnce, true, None);
        let (io, _buf) = connect5(&b, "app", ConnectProperties::new(), Some(will)).await;
        drop(io);
        let gone = tokio::time::timeout(Duration::from_secs(5), async {
            while !b.clients().is_empty() {
                tokio::task::yield_now().await;
            }
        });
        gone.await.expect("its connection ended");
    }
    let retained = b.retained("#", usize::MAX).unwrap();
    let retained: Vec<&str> = retained.iter().map(|m| m.topic.as_str()).collect();
    assert_eq!(retained, ["app/online"], "the open topic's alone");
}

/// A login can't take over another login's connection, or its session, by its client id: it
/// is refused, and the first goes on.
#[tokio::test]
async fn another_login_does_not_get_a_client_id_in_use() {
    let d = idn_common::testing::TempDir::new("mqtt-id-in-use");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    b.set_user("alice", "a long password").unwrap();
    b.set_user("bob", "a longer password").unwrap();
    let alice = Some(("alice", "a long password"));
    let bob = Some(("bob", "a longer password"));
    let (ack, mut io, mut buf) = log_in5(&b, "app", alice, "10.0.0.1:4000").await;
    assert_eq!(ack.code, ConnectReturnCode::Success);
    let (ack, mut refused, _) = log_in5(&b, "app", bob, "10.0.0.2:4000").await;
    assert_eq!(ack.code, ConnectReturnCode::NotAuthorized);
    closed(&mut refused).await;
    io.write_all(&[0xC0, 0]).await.unwrap();
    let pong = next_packet(&mut io, &mut buf).await;
    assert!(matches!(pong, Some(Packet::PingResp(_))), "{pong:?}");
    let owner = b.0.state.lock_ok().sessions["app"].user.clone();
    assert_eq!(owner.as_deref(), Some("alice"));
}

/// A session is kept a week at most, whatever its client asks for as it connects or as it
/// leaves, and the client is told.
#[tokio::test]
async fn a_session_is_kept_a_week_at_most() {
    const WEEK: u32 = 604_800;
    let d = idn_common::testing::TempDir::new("mqtt-longest-session");
    let (b, _hooks) = Broker::open_as(&d.join("mqtt.redb"), Role::Site).unwrap();
    let kept = || b.0.state.lock_ok().sessions["app"].expiry_s;
    let mut io = open_conn(&b);
    let mut props = ConnectProperties::new();
    props.session_expiry_interval = Some(30 * 24 * 3600);
    let c = Connect {
        keep_alive: 30,
        client_id: "app".into(),
        clean_start: false,
        properties: Some(props),
    };
    send(&mut io, &Packet::Connect(c, None, None)).await;
    let mut buf = BytesMut::new();
    let Some(Packet::ConnAck(ack)) = next_packet(&mut io, &mut buf).await else {
        panic!("no CONNACK");
    };
    let told = ack.properties.and_then(|p| p.session_expiry_interval);
    assert_eq!(told, Some(WEEK));
    assert_eq!(kept(), WEEK);
    // A DISCONNECT, normal, with a session expiry (0x11) of 30 days.
    let days: u32 = 30 * 24 * 3600;
    let leave = raw(0xE0, &[&[0, 5, 0x11], &days.to_be_bytes()]);
    io.write_all(&leave).await.unwrap();
    to_the_end(&mut io, &mut buf).await;
    assert_eq!(kept(), WEEK);
}

/// What an earlier program kept is read as it lies in the store: a message's bytes, a
/// session's record (one without its login's name), the rows' keys. And a message crosses
/// the link between two brokers in the same JSON.
#[tokio::test]
async fn what_the_store_and_the_link_hold_is_read_by_its_layout() {
    let props = br#"{"response_topic":"app/x","correlation":"AQID","user":[["id","ab"]]}"#;
    let mut row = vec![1, 1, 3, 0];
    row.extend_from_slice(b"a/b");
    row.extend_from_slice(&[props.len() as u8, 0, 0, 0]);
    row.extend_from_slice(props);
    row.extend_from_slice(b"hi");
    let mut m = Msg::new("a/b", Bytes::from_static(b"hi"), 1, true);
    m.props.response_topic = Some("app/x".into());
    m.props.correlation = Some(vec![1, 2, 3]);
    m.props.user = vec![("id".into(), "ab".into())];
    assert_eq!(Msg::decode(&row), Some(m.clone()));
    assert_eq!(m.encode(), row);

    let d = idn_common::testing::TempDir::new("mqtt-kept-layout");
    let path = d.join("mqtt.redb");
    let session = br#"{"subs":[{"filter":"a/#","qos":1,"nolocal":false,"rap":false}],
        "expiry_s":3600,"gone_ms":null}"#;
    let store = Store::open_redb(&path).unwrap();
    store
        .write(|w| {
            w.create_table(SESSIONS)?;
            w.create_table(QUEUE)?;
            w.create_table(RETAINED)?;
            w.insert(SESSIONS, "app", &session[..])?;
            let key: &[u8] = b"app\0\0\0\0\0\0\0\0\x07";
            w.insert(QUEUE, key, row.as_slice())?;
            w.insert(RETAINED, "a/b", row.as_slice())?;
            Ok(())
        })
        .unwrap();
    drop(store);
    let (b, _hooks) = Broker::open_as(&path, Role::Site).unwrap();
    assert_eq!(b.queued("app", 0, 10).unwrap(), [(7, m.clone())]);
    assert_eq!(b.retained("a/b", usize::MAX).unwrap(), [m.clone()]);
    b.publish(&Msg::new("a/c", "next", 1, false)).unwrap();
    let numbers = b.queued("app", 0, 10).unwrap();
    let numbers: Vec<u64> = numbers.iter().map(|(n, _)| *n).collect();
    assert_eq!(numbers, [7, 8], "the session's filter takes the next one");

    let crosses = br#"{"topic":"a/b","payload":"aGk=","retain":true,"qos":1,
        "props":{"response_topic":"app/x","correlation":"AQID","user":[["id","ab"]]}}"#;
    assert_eq!(bridge_decode(crosses), Some(m.clone()));
    let sent: serde_json::Value = serde_json::from_slice(&bridge_encode(&m)).unwrap();
    let as_written: serde_json::Value = serde_json::from_slice(crosses).unwrap();
    assert_eq!(sent, as_written);
    // (One with the least an older broker sends.)
    let least = bridge_decode(br#"{"topic":"a/b","payload":""}"#).unwrap();
    assert_eq!(least, Msg::new("a/b", "", 1, false));
}
