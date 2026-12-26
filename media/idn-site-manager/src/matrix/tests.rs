use super::*;
use std::time::Duration;

fn report(fp: &str, xml: &str) -> NodeReport {
    NodeReport {
        fingerprint: fp.into(),
        report: idn_open_protocol::xml::parse(xml).unwrap().into(),
        age: Duration::ZERO,
        address: None,
    }
}

/// A site: machine A (IDN only: a desk receiver), machine B running a network audio
/// device (B-IDN) with its pool, both reading the stage box "Box"; "Amp" subscribed to
/// Box, to a pool output and to a device no one reads.
fn site() -> Vec<NodeReport> {
    vec![
        report(
            "aa",
            r#"<idn_node_report name="A"><audio_tx name="A (Mic)" channels="2"/>
                <audio_rx name="Desk" channels="4"><route ch="0" tx="A (Mic)" tx_ch="1" state="ok"/><route ch="1" tx="B-IDN (AoIP)" tx_ch="2" state="connecting"/><route ch="2" tx="Gone (X)" tx_ch="5"/></audio_rx>
                <network_devices><device name="Box" instance="Box-1" maker="Acme" model="S16"><tx n="1" name="Vox"/><tx n="2" name="Gtr"/></device><device name="B-IDN" instance="B-IDN"><rx n="1" name="01"/></device></network_devices></idn_node_report>"#,
        ),
        report(
            "bb",
            r#"<idn_node_report name="B"><audio_tx name="B-IDN (AoIP)" channels="8"/>
                <audio_rx name="AoIP" channels="8"><route ch="0" tx="A (Mic)" tx_ch="0" state="ok"/></audio_rx>
                <network_devices><device name="B-IDN" instance="B-IDN" this="true"><rx n="3" name="03" from_device="Box" from_channel="Gtr" status="9"/><tx n="1" name="p1"/></device><device name="Box" instance="Box-1"><tx n="1" name="Vox"/><tx n="2" name="Gtr"/></device>
                <device name="Amp" instance="Amp" tx_from="announced"><rx n="1" name="L" from_device="Box" from_channel="Vox" status="0x10"/><rx n="2" name="R" from_device="B-IDN" from_channel="p1" status="9"/><rx n="3" name="C" from_device="Far" from_channel="x" status="1"/><rx n="4" name="D"/></device>
                <pool source="B-IDN (AoIP)" in="8" out="8"><in k="3" device="Box" channel="Gtr"/><out k="1" tx="A (Mic)" tx_ch="0"/></pool></network_devices></idn_node_report>"#,
        ),
    ]
}

fn find<'a>(list: &'a Value, id: &str) -> &'a Value {
    arr(list)
        .iter()
        .find(|x| s(x, "id") == id)
        .unwrap_or_else(|| panic!("no {id}"))
}

/// Who receives each transmitter (§A.16): per receiver, its kind, its channels and how
/// they arrive (this machine's ring, the network, multicast); a transmitter's origin as
/// its program said, and a pool source's from its inputs.
#[test]
fn who_receives_each_output() {
    let reports = vec![
        report(
            "aa",
            r#"<idn_node_report name="A"><audio_tx name="A (Mic)" channels="2" origin_kind="sound_card" origin_device="Focusrite" origin_channels="In 1,In 2"/>
                <audio_rx name="Desk" channels="4" app="idn-mixer" kind="desk"><route ch="0" tx="A (Mic)" tx_ch="0" state="ok" via="machine"/><route ch="1" tx="A (Mic)" tx_ch="1" state="ok" via="machine"/></audio_rx>
                <audio_rx name="Old" channels="2" app="old-app"><route ch="0" tx="A (Mic)" tx_ch="0" state="connecting"/></audio_rx></idn_node_report>"#,
        ),
        report(
            "bb",
            r#"<idn_node_report name="B"><audio_tx name="B-IDN (AoIP)" channels="8"/>
                <audio_rx name="Stage" channels="2" app="idn-audio" kind="sound_card"><route ch="0" tx="A (Mic)" tx_ch="1" state="ok" via="multicast"/><route ch="1" tx="A (Mic)" tx_ch="0" state="ok" via="quic"/></audio_rx>
                <network_devices><device name="B-IDN" instance="B-IDN" this="true"><rx n="2" name="02" from_device="Box" from_channel="Gtr" status="9"/></device><device name="Box" instance="Box-1"><tx n="1" name="Vox"/><tx n="2" name="Gtr"/></device>
                <pool source="B-IDN (AoIP)" in="8" out="8"><in k="2" device="Box" channel="Gtr"/></pool></network_devices></idn_node_report>"#,
        ),
    ];
    let m = build(&reports, &[]);
    let mic = find(&m["transmitters"], "A (Mic)");
    assert_eq!(mic["origin"]["device"], "Focusrite");
    assert_eq!(mic["origin"]["channels"][1], "In 2");
    let by = arr(&mic["received_by"]);
    assert_eq!(by.len(), 3, "{by:?}");
    let of = |name: &str| by.iter().find(|r| r["receiver"] == name).unwrap();
    let desk = of("Desk");
    assert_eq!(
        (
            desk["kind"].as_str(),
            desk["via"].as_str(),
            desk["program"].as_str()
        ),
        (Some("desk"), Some("machine"), Some("idn-mixer"))
    );
    assert_eq!(arr(&desk["channels"]).len(), 2);
    assert_eq!(of("Old")["kind"], "other");
    assert!(of("Old")["via"].is_null(), "no sound yet: no via");
    let stage = of("Stage");
    assert_eq!(stage["via"], "network");
    assert_eq!(stage["machine"], "B");
    let route = &find(&m["receivers"], "idn/bb/Stage")["routes"][0];
    assert_eq!(
        (
            route["via"].as_str(),
            route["cast"].as_str(),
            route["transport"].as_str()
        ),
        (Some("network"), Some("multicast"), Some("multicast"))
    );
    assert_eq!(find(&m["receivers"], "idn/aa/Desk")["rx_kind"], "desk");
    // The pool's source: its channel 1 (pool input 2) is Box's Gtr.
    let pool = find(&m["transmitters"], "B-IDN (AoIP)");
    assert_eq!(pool["origin"]["kind"], "network_device");
    assert_eq!(pool["origin"]["channels"][1], "Box/Gtr");
    // The same, by itself.
    let r = receivers_of_outputs(&m);
    assert_eq!(
        find(&r["transmitters"], "A (Mic)")["received_by"],
        mic["received_by"]
    );
}

#[test]
fn the_matrix_with_the_networks_devices_and_pools() {
    let m = build(&site(), &["C (Talk)".into(), "A (Mic)".into()]);
    let (txs, rxs) = (&m["transmitters"], &m["receivers"]);
    assert_eq!(m["read_only"], false);
    // IDN's transmitters, a Discovery Server guess, the devices' outputs (one Box though
    // two machines read it), the unmatched column, a route's unlisted transmitter.
    assert_eq!(find(txs, "A (Mic)")["kind"], "idn");
    assert_eq!(find(txs, "C (Talk)")["known"], false);
    let bx = find(txs, "Box (network audio)");
    assert_eq!(
        (bx["device"].as_str(), bx["channels"].as_u64()),
        (Some("Box-1"), Some(2))
    );
    assert_eq!(
        arr(txs).iter().filter(|t| s(t, "devname") == "Box").count(),
        1
    );
    assert_eq!(find(txs, "B-IDN (network audio)")["own"], true);
    let far = find(txs, "Far (network audio)");
    assert_eq!(
        (far["kind"].as_str(), far["unread"].as_bool()),
        (Some("unmatched"), Some(true))
    );
    assert_eq!(find(txs, "Gone (X)")["channels"], 6);
    // The pool input drawn in Box's column; the plain route stays.
    let desk = find(rxs, "idn/aa/Desk");
    let r1 = &desk["routes"][1];
    assert_eq!(
        (s(r1, "tx"), r1["tx_ch"].as_u64(), s(r1, "words")),
        ("Box (network audio)", Some(1), "being set up")
    );
    assert_eq!(desk["routes"][0]["words"], "working");
    // The devices' inputs: not B-IDN's own (it is IDN's "(AoIP)"); Amp's routes: Box
    // (rates differ), the pool output in A (Mic)'s column, the unmatched one.
    assert!(arr(rxs).iter().all(|r| s(r, "id") != "net/B-IDN"));
    let amp = find(rxs, "net/Amp");
    assert_eq!(amp["channels"], 4);
    let rs = arr(&amp["routes"]);
    assert_eq!(rs.len(), 3);
    assert_eq!(
        (s(&rs[0], "tx"), s(&rs[0], "state"), s(&rs[0], "words")),
        (
            "Box (network audio)",
            "rates_differ",
            "sample rates don\u{2019}t match"
        )
    );
    assert_eq!(
        (s(&rs[1], "tx"), rs[1]["tx_ch"].as_u64()),
        ("A (Mic)", Some(0))
    );
    assert_eq!(
        (s(&rs[2], "tx"), s(&rs[2], "state")),
        ("Far (network audio)", "no_source")
    );
    // The devices' flags.
    let devs = &m["devices"];
    let dev = |n: &str| {
        arr(devs)
            .iter()
            .find(|d| s(d, "name") == n)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (
            dev("B-IDN")["own"].as_bool(),
            dev("B-IDN")["renamable"].as_bool()
        ),
        (Some(true), Some(false))
    );
    assert_eq!(
        (
            dev("Amp")["renamable"].as_bool(),
            dev("Amp")["outputs_renamable"].as_bool()
        ),
        (Some(true), Some(false))
    );
    assert_eq!(dev("Box")["read_by"].as_array().unwrap().len(), 2);
    // A machine set read only: the site is.
    let mut ro = site();
    ro[0].report = idn_open_protocol::xml::parse(
        r#"<idn_node_report name="A"><netaudio read_only="true"/></idn_node_report>"#,
    )
    .unwrap()
    .into();
    let m = build(&ro, &[]);
    assert_eq!(
        (m["read_only"].as_bool(), m["read_only_on"][0].as_str()),
        (Some(true), Some("A"))
    );
    assert!(arr(&m["devices"]).iter().all(|d| d["renamable"] == false));
}

#[test]
fn what_a_click_on_each_cell_means() {
    let m = build(&site(), &[]);
    let click = |rx: &str, ch: i64, tx: &str, tx_ch: i64, on: Option<bool>| {
        let mut v = json!({"receiver_id": rx, "ch": ch, "tx_id": tx, "tx_ch": tx_ch});
        if let Some(on) = on {
            v["on"] = on.into();
        }
        cell_action(&m, &v)
    };
    let post = |p: &'static str, b: Value| Ok(CellAction::Post(p, b));
    // IDN to IDN: a route; clicked again (it is on), cleared; already so, nothing.
    assert_eq!(
        click("idn/aa/Desk", 3, "A (Mic)", 0, None),
        post(
            "/api/v1/route",
            json!({"fingerprint": "aa", "receiver": "Desk", "changes": [{"ch": 3, "tx": "A (Mic)", "tx_ch": 0}]})
        )
    );
    assert_eq!(
        click("idn/aa/Desk", 0, "A (Mic)", 1, None),
        post(
            "/api/v1/route",
            json!({"fingerprint": "aa", "receiver": "Desk", "changes": [{"ch": 0, "tx": ""}]})
        )
    );
    assert_eq!(
        click("idn/aa/Desk", 0, "A (Mic)", 1, Some(true)),
        Ok(CellAction::Nothing("already routed there"))
    );
    // A device's output to an IDN receiver: through the pool; the pool route cleared.
    assert_eq!(
        click("idn/aa/Desk", 3, "Box (network audio)", 0, None),
        post(
            "/api/v1/network-devices/pool",
            json!({"dir": "in", "device": "Box-1", "tx_channel": "Vox", "fingerprint": "aa", "receiver": "Desk", "ch": 3})
        )
    );
    assert_eq!(
        click("idn/aa/Desk", 1, "Box (network audio)", 1, None),
        post(
            "/api/v1/route",
            json!({"fingerprint": "aa", "receiver": "Desk", "changes": [{"ch": 1, "tx": ""}]})
        )
    );
    // Device to device: a subscription by names; cleared.
    assert_eq!(
        click("net/Amp", 3, "Box (network audio)", 1, Some(true)),
        post(
            "/api/v1/network-devices/do",
            json!({"op": "subscribe", "device": "Amp", "channel": 4, "tx_device": "Box", "tx_channel": "Gtr"})
        )
    );
    assert_eq!(
        click("net/Amp", 0, "Box (network audio)", 0, None),
        post(
            "/api/v1/network-devices/do",
            json!({"op": "unsubscribe", "device": "Amp", "channel": 1})
        )
    );
    // An IDN transmitter to a device's input: a pool output; the one there cleared.
    assert_eq!(
        click("net/Amp", 3, "A (Mic)", 1, None),
        post(
            "/api/v1/network-devices/pool",
            json!({"dir": "out", "device": "Amp", "channel": 4, "tx": "A (Mic)", "tx_ch": 1})
        )
    );
    assert_eq!(
        click("net/Amp", 1, "A (Mic)", 0, None),
        post(
            "/api/v1/network-devices/do",
            json!({"op": "unsubscribe", "device": "Amp", "channel": 2})
        )
    );
    // Read only: the unmatched column, IDN's own device's outputs to IDN, no such
    // receiver or channel.
    assert!(click("net/Amp", 2, "Far (network audio)", 0, None).is_err());
    assert!(
        click("idn/aa/Desk", 3, "B-IDN (network audio)", 0, None)
            .unwrap_err()
            .text
            .contains("own IDN device")
    );
    assert!(click("idn/zz/Desk", 0, "A (Mic)", 0, None).is_err());
    assert!(click("net/Amp", 9, "A (Mic)", 0, None).is_err());
    assert!(click("idn/aa/Desk", 0, "A (Mic)", 300, None).is_err());
    // A read-only site: no network changes, IDN routes as ever.
    let mut ro = m.clone();
    ro["read_only"] = true.into();
    assert!(
        cell_action(
            &ro,
            &json!({"receiver_id": "net/Amp", "ch": 3, "tx_id": "A (Mic)", "tx_ch": 0})
        )
        .unwrap_err()
        .text
        .contains("read only")
    );
    assert!(
        cell_action(
            &ro,
            &json!({"receiver_id": "idn/aa/Desk", "ch": 3, "tx_id": "A (Mic)", "tx_ch": 0})
        )
        .is_ok()
    );
}

#[test]
fn a_devices_status_in_words() {
    for (st, want) in [
        (json!("9"), "ok"),
        (json!(0x1000a), "ok"),
        (json!("0x10"), "rates_differ"),
        (json!(0x15), "failed"),
        (json!(8), "connecting"),
        (json!(1), "no_source"),
        (json!(0x20), "no_channel"),
        (json!(0), ""),
        (Value::Null, ""),
    ] {
        assert_eq!(net_status(&st).0, want, "{st}");
    }
    assert_eq!(words("no_source"), "source not found");
}
