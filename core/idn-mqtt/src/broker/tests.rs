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
    assert_eq!(b.retained("#", usize::MAX).len(), 3);
    // The first one takes it past the limit: the read stops there.
    assert_eq!(b.retained("#", 1).len(), 1);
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
