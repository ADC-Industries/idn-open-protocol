//! The routing matrix for any UI (idn-routing.md §A.6, roadmap R.32 stages 1b and 1c; the
//! UI is the client's): `GET /api/v1/matrix`, every IDN transmitter and receiver with the
//! network's devices as one table, and what a click on one of its cells means
//! (`POST /api/v1/route_cell`). What the Site Manager's own page once worked out in its
//! script, served so every UI gets the same.
//!
//! - Transmitters (`id` = `name`): IDN's (`kind` "idn"; `known` false for a Discovery
//!   Server source or a route's transmitter not listed), the network's devices' outputs
//!   (`kind` "network", `name` "DEVICE (network audio)"), and "unmatched" read-only
//!   columns (`kind` "unmatched", `unread`) for subscriptions to channels no device list
//!   has.
//! - Receivers: IDN's (`id` "idn/FINGERPRINT/NAME") and the devices' inputs (`id`
//!   "net/DEVICE", `net`, `readonly` for plain IDN routes). A machine's own IDN device is
//!   no row (its receive side is IDN's "(AoIP)" source).
//! - Routes through a machine's pool are drawn where a person expects them: an IDN
//!   receiver's route from a pool input in the device's column, a device input fed from a
//!   pool output in the IDN transmitter's column.
//! - Each route's `state` and `words` (a device subscription's status as the device gives
//!   it, [`net_status`]).

use crate::SiteError;
use idn_authority::NodeReport;
use idn_common::code::Code;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The highest pool input a member's report is taken with (a pool is at most a few
/// hundred channels).
const MAX_POOL_INPUT: i64 = 4096;

/// What a device's columns and rows are named by after its own name.
pub(crate) const NET: &str = " (network audio)";

/// A device subscription's status (§3.7 of the device's spec): its state and the words for
/// it. Another sample rate has its own.
pub(crate) fn net_status(status: &Value) -> (&'static str, &'static str) {
    let n = match status {
        Value::Number(n) => n.as_u64().unwrap_or(0),
        Value::String(s) => {
            let s = s.trim();
            match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                Some(h) => u64::from_str_radix(h, 16).unwrap_or(0),
                None => s.parse().unwrap_or(0),
            }
        }
        _ => 0,
    };
    match n & 0xffff {
        0 => ("", ""),
        9 | 10 => ("ok", "working"),
        8 => ("connecting", "being set up"),
        1 => ("no_source", "source not found"),
        0x10 | 0x11 => ("rates_differ", "sample rates don\u{2019}t match"),
        0x14 | 0x15 => ("failed", "failed"),
        _ => ("no_channel", "no such channel"),
    }
}

/// The words for a route's state (IDN's own states and the devices').
pub(crate) fn words(state: &str) -> &'static str {
    match state {
        "ok" => "working",
        "connecting" => "being set up",
        "no_source" => "source not found",
        "no_channel" => "no such channel",
        "rates_differ" => "sample rates don\u{2019}t match",
        "failed" => "failed",
        _ => "",
    }
}

/// A text field (empty when missing).
fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// A number given as a number or as text.
fn num(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// "maker model" of a device.
fn what(d: &Value) -> String {
    [s(d, "maker"), s(d, "model")]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// A channel's label: its name, else its number.
fn label(c: &Value) -> String {
    match s(c, "name") {
        "" => c
            .get("n")
            .and_then(num)
            .map_or(String::new(), |n| n.to_string()),
        n => n.to_owned(),
    }
}

/// The matrix of the site now: the machines' `reports` and the Discovery Server's other
/// `sources`.
pub(crate) fn build(reports: &[NodeReport], sources: &[String]) -> Value {
    from_parts(
        crate::status::audio_json(reports, sources),
        &crate::netaudio::devices_json(reports),
    )
}

/// One machine's pool, as the matrix draws it.
struct Pool {
    source: String,
    own: String,
    ins: Vec<Value>,
    outs: Vec<(Value, String)>,
}

/// The matrix from `/api/v1/status`'s `audio` and `/api/v1/network-devices`.
fn from_parts(audio: Value, net: &Value) -> Value {
    let machines = arr(&net["machines"]);
    let read_only_on: Vec<Value> = arr(&net["read_only"]).to_vec();
    let read_only = !read_only_on.is_empty();
    // Each device once, though every machine running a device reads the whole network; the
    // reading that names it "this" (its own) wins, so an IDN device stays out of the rows
    // whoever read it.
    let (devs, read_by) = devices_once(machines);
    let mut txs: Vec<Value> = arr(&audio["transmitters"]).to_vec();
    for t in &mut txs {
        t["id"] = t["name"].clone();
        t["kind"] = "idn".into();
    }
    let mut rxs: Vec<Value> = arr(&audio["receivers"]).to_vec();
    for r in &mut rxs {
        r["id"] = format!("idn/{}/{}", s(r, "fingerprint"), s(r, "name")).into();
        r["kind"] = "idn".into();
    }
    // Each device's outputs' labels.
    let tx_names = device_outputs(&devs, &mut txs);
    // Subscriptions to a channel no read list has (a device not read, or a name its list
    // doesn't have: renamed, or by its other name): a read-only column of their own, by
    // those names (bug runs).
    let mut unmatched: Vec<Value> = Vec::new();
    // The pools (R.32 stage 1c, K.12): each machine's network audio device, its IDN source
    // and what its channels carry.
    let pools = pools_of(machines, &rxs);
    // An IDN receiver's route from a pool input: drawn in the device's own column (where
    // that column can't take it, left in the source's, where it can be cleared).
    pool_inputs_in_device_columns(&mut rxs, &pools, &tx_names);
    // The devices' inputs as rows (not a machine's own IDN device: its receive side is IDN's
    // "(AoIP)" source already).
    device_input_rows(&devs, &pools, &tx_names, &mut unmatched, &mut rxs);
    txs.extend(unmatched);
    // Routes to a transmitter not listed (gone, or named by address) get a column too.
    unlisted_transmitters(&rxs, &mut txs);
    for rx in &mut rxs {
        for r in rx["routes"].as_array_mut().into_iter().flatten() {
            let w = words(s(r, "state"));
            r["words"] = w.into();
        }
    }
    // A pool's IDN source carries network devices' channels (§A.16): its origin, channel
    // by channel ("DEVICE/CHANNEL"; pool input k is its channel k − 1).
    pool_origins(&pools, &mut txs);
    // Who receives each transmitter (§A.16): per receiver, its channels from it and how.
    received_by(&mut txs, &rxs);
    let devices = devices_list(&devs, &read_by, read_only);
    json!({
        "read_only": read_only,
        "read_only_on": read_only_on,
        "transmitters": txs,
        "receivers": rxs,
        "devices": devices,
    })
}

/// Each device once from the machines' readings (its own machine's reading first), and
/// which machines read each.
fn devices_once(machines: &[Value]) -> (Vec<Value>, BTreeMap<String, Vec<String>>) {
    let mut by_name: BTreeMap<String, Value> = BTreeMap::new();
    let mut read_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut ours: BTreeSet<String> = BTreeSet::new();
    for m in machines {
        for d in arr(&m["devices"]) {
            let name = s(d, "name");
            if name.is_empty() {
                continue;
            }
            let by = match s(m, "name") {
                "" => s(m, "fingerprint"),
                n => n,
            };
            read_by.entry(name.into()).or_default().push(by.into());
            if s(d, "this") == "true" {
                ours.insert(name.into());
                by_name.insert(name.into(), d.clone());
            } else {
                by_name.entry(name.into()).or_insert_with(|| d.clone());
            }
        }
    }
    let devs: Vec<Value> = by_name
        .into_values()
        .map(|mut d| {
            if ours.contains(s(&d, "name")) {
                d["this"] = "true".into();
            }
            d
        })
        .collect();
    (devs, read_by)
}

/// The devices' outputs as transmitter columns: each device's output labels, by its name.
fn device_outputs(devs: &[Value], txs: &mut Vec<Value>) -> BTreeMap<String, Vec<String>> {
    let mut tx_names: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for d in devs {
        let labels: Vec<String> = arr(&d["tx"]).iter().map(label).collect();
        tx_names.insert(s(d, "name").into(), labels.clone());
        if !labels.is_empty() {
            // `device` asks by the mDNS instance; a subscription names the device by its
            // name.
            let name = format!("{}{NET}", s(d, "name"));
            txs.push(json!({
                "id": name, "name": name, "kind": "network", "channels": labels.len(),
                "labels": labels, "machine": what(d), "known": true, "netaudio": true,
                "device": device_of(d), "devname": s(d, "name"), "own": s(d, "this") == "true",
            }));
        }
    }
    tx_names
}

/// The read-only column for channel `ch` of device `dev` that no read list has (made in
/// `unmatched` when new): its name and the channel's place in it.
fn unmatched_col(
    unmatched: &mut Vec<Value>,
    tx_names: &BTreeMap<String, Vec<String>>,
    dev: &str,
    ch: &str,
) -> (String, usize) {
    let read = tx_names.contains_key(dev);
    let name = format!("{dev}{NET}{}", if read { " ?" } else { "" });
    let i = match unmatched.iter().position(|u| u["name"] == name.as_str()) {
        Some(i) => i,
        None => {
            unmatched.push(json!({
                "id": name, "name": name, "kind": "unmatched", "channels": 0, "labels": [],
                "machine": if read { "channels not in its list" } else { "not read" },
                "known": true, "netaudio": true, "unread": true,
            }));
            unmatched.len() - 1
        }
    };
    let u = &mut unmatched[i];
    let labels = u["labels"].as_array_mut().expect("labels");
    let at = match labels.iter().position(|l| l == ch) {
        Some(at) => at,
        None => {
            labels.push(ch.into());
            labels.len() - 1
        }
    };
    u["channels"] = (u["labels"].as_array().map_or(0, Vec::len)).into();
    (name, at)
}

/// Each machine's pool: its own device, its IDN source and the inputs and outputs still
/// routed as the pool's.
fn pools_of(machines: &[Value], rxs: &[Value]) -> Vec<Pool> {
    let mut pools: Vec<Pool> = Vec::new();
    for m in machines {
        let p = &m["pool"];
        if !p.is_object() {
            continue;
        }
        let Some(own) = arr(&m["devices"]).iter().find(|d| s(d, "this") == "true") else {
            continue;
        };
        // A pool input is drawn as its device's only while the device's own list still has
        // it subscribed there.
        let ins: Vec<Value> = arr(&p["ins"])
            .iter()
            .filter(|i| {
                arr(&own["rx"]).iter().any(|c| {
                    num(&c["n"]).is_some()
                        && num(&c["n"]) == num(&i["k"])
                        && s(c, "from_device") == s(i, "device")
                        && s(c, "from_channel") == s(i, "channel")
                })
            })
            .cloned()
            .collect();
        // A pool output, only while its IDN route (the device's receiver "AoIP") is still
        // the pool's.
        let aoip = rxs
            .iter()
            .find(|x| s(x, "fingerprint") == s(m, "fingerprint") && s(x, "name") == "AoIP");
        let outs: Vec<(Value, String)> = arr(&p["outs"])
            .iter()
            .filter(|o| {
                aoip.is_some_and(|a| {
                    arr(&a["routes"]).iter().any(|r| {
                        num(&r["ch"]).is_some_and(|c| Some(c + 1) == num(&o["k"]))
                            && s(r, "tx") == s(o, "tx")
                            && num(&r["tx_ch"]).is_some()
                            && num(&r["tx_ch"]) == num(&o["tx_ch"])
                    })
                })
            })
            .map(|o| {
                let k = num(&o["k"]);
                let name = arr(&own["tx"])
                    .iter()
                    .find(|c| num(&c["n"]).is_some() && num(&c["n"]) == k)
                    .map(|c| s(c, "name"))
                    .filter(|n| !n.is_empty())
                    .map_or_else(|| k.unwrap_or(0).to_string(), str::to_owned);
                (o.clone(), name)
            })
            .collect();
        pools.push(Pool {
            source: s(p, "source").into(),
            own: s(own, "name").into(),
            ins,
            outs,
        });
    }
    pools
}

/// The IDN receivers' routes from a pool input moved to the device's own column, where it
/// can take them.
fn pool_inputs_in_device_columns(
    rxs: &mut [Value],
    pools: &[Pool],
    tx_names: &BTreeMap<String, Vec<String>>,
) {
    for rx in rxs {
        let Some(routes) = rx["routes"].as_array_mut() else {
            continue;
        };
        for r in routes {
            let Some(p) = pools.iter().find(|p| p.source == s(r, "tx")) else {
                continue;
            };
            let Some(i) = p.ins.iter().find(|i| {
                num(&i["k"]).is_some() && num(&i["k"]) == num(&r["tx_ch"]).map(|c| c + 1)
            }) else {
                continue;
            };
            let at = tx_names
                .get(s(i, "device"))
                .and_then(|l| l.iter().position(|x| x == s(i, "channel")));
            if let Some(at) = at {
                r["tx"] = format!("{}{NET}", s(i, "device")).into();
                r["tx_ch"] = at.into();
                r["through"] = p.source.clone().into();
            }
        }
    }
}

/// A receiver row for each device with inputs (not a machine's own), its subscriptions as
/// routes; a channel no read list has gets an `unmatched` column.
fn device_input_rows(
    devs: &[Value],
    pools: &[Pool],
    tx_names: &BTreeMap<String, Vec<String>>,
    unmatched: &mut Vec<Value>,
    rxs: &mut Vec<Value>,
) {
    for d in devs {
        if s(d, "this") == "true" || arr(&d["rx"]).is_empty() {
            continue;
        }
        let mut routes = Vec::new();
        for (ch, c) in arr(&d["rx"]).iter().enumerate() {
            let from = s(c, "from_device");
            if from.is_empty() {
                continue;
            }
            let state = match net_status(&c["status"]).0 {
                "" => "no_channel",
                st => st,
            };
            // From a pool output: drawn in the IDN transmitter's column.
            let out = pools
                .iter()
                .find(|p| p.own == from)
                .and_then(|p| p.outs.iter().find(|(_, n)| n == s(c, "from_channel")));
            let (tx, tx_ch) = if let Some((o, _)) = out {
                (
                    s(o, "tx").to_owned(),
                    num(&o["tx_ch"]).unwrap_or(0) as usize,
                )
            } else if let Some(i) = tx_names
                .get(from)
                .and_then(|l| l.iter().position(|x| x == s(c, "from_channel")))
            {
                (format!("{from}{NET}"), i)
            } else {
                let ch_name = match s(c, "from_channel") {
                    "" => "?",
                    x => x,
                };
                unmatched_col(unmatched, tx_names, from, ch_name)
            };
            routes.push(json!({"ch": ch, "tx": tx, "tx_ch": tx_ch, "state": state}));
        }
        let name = s(d, "name");
        rxs.push(json!({
            "id": format!("net/{name}"), "kind": "network", "name": format!("{name}{NET}"),
            "machine": what(d), "channels": arr(&d["rx"]).len(),
            "labels": arr(&d["rx"]).iter().map(label).collect::<Vec<_>>(),
            "routes": routes, "readonly": true, "app": "network", "net": true,
            "device": device_of(d), "devname": name,
        }));
    }
}

/// A column for each transmitter a route names that isn't listed, and enough channels in
/// an unknown one for its routes.
fn unlisted_transmitters(rxs: &[Value], txs: &mut Vec<Value>) {
    for rx in rxs {
        for r in arr(&rx["routes"]) {
            let tx = s(r, "tx");
            if tx.is_empty() {
                continue;
            }
            let want = num(&r["tx_ch"]).map_or(2, |c| (c + 1).max(2));
            match txs.iter_mut().find(|t| s(t, "name") == tx) {
                Some(t) if t["known"] != true => {
                    let have = t["channels"].as_i64().unwrap_or(0);
                    t["channels"] = have.max(want).into();
                }
                Some(_) => {}
                None => txs.push(json!({
                    "id": tx, "name": tx, "kind": "idn", "channels": want, "labels": [],
                    "machine": "", "known": false,
                })),
            }
        }
    }
}

/// Each pool's IDN source given its `origin`: the device channels its inputs carry.
fn pool_origins(pools: &[Pool], txs: &mut [Value]) {
    for p in pools {
        let Some(t) = txs.iter_mut().find(|t| s(t, "name") == p.source) else {
            continue;
        };
        if !t["origin"].is_null() || p.ins.is_empty() {
            continue;
        }
        // (A member's word: a pool input past any pool's size is left out, not a list
        // of billions made.)
        let k_of = |i: &Value| num(&i["k"]).filter(|k| (1..=MAX_POOL_INPUT).contains(k));
        let n = p.ins.iter().filter_map(k_of).max().unwrap_or(0) as usize;
        let mut chans = vec![String::new(); n];
        for i in &p.ins {
            if let Some(k) = k_of(i) {
                chans[k as usize - 1] = format!("{}/{}", s(i, "device"), s(i, "channel"));
            }
        }
        t["origin"] = json!({"kind": "network_device", "device": "", "channels": chans});
    }
}

/// The matrix's `devices`: each device, what may be changed on it and who read it.
fn devices_list(
    devs: &[Value],
    read_by: &BTreeMap<String, Vec<String>>,
    read_only: bool,
) -> Vec<Value> {
    devs.iter()
        .map(|d| {
            let name = s(d, "name");
            let own = s(d, "this") == "true";
            let renamable = !own && !read_only;
            json!({
                "name": name, "instance": s(d, "instance"), "maker": s(d, "maker"),
                "model": s(d, "model"), "own": own, "read_only": read_only,
                "renamable": renamable,
                // Channels only announced (the device refused reads) are named as announced.
                "outputs_renamable": renamable && s(d, "tx_from") != "announced",
                "inputs": arr(&d["rx"]).len(), "outputs": arr(&d["tx"]).len(),
                "read_by": read_by.get(name).cloned().unwrap_or_default(),
            })
        })
        .collect()
}

/// Each transmitter's `received_by` (idn-routing.md §A.16): one entry per receiver with a
/// route from it — `machine`, `fingerprint`, `program` (the app), `receiver`, `kind` (the
/// receiver's: program, sound_card, …, network_device for a device's inputs), `via`
/// (machine, network, or mixed across its channels), and `channels` (`{"ch", "tx_ch",
/// "state", "via"}`).
fn received_by(txs: &mut [Value], rxs: &[Value]) {
    let mut by: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for rx in rxs {
        let net = rx["net"] == true;
        let mut per_tx: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for r in arr(&rx["routes"]) {
            let tx = s(r, "tx");
            if tx.is_empty() {
                continue;
            }
            per_tx.entry(tx.to_owned()).or_default().push(json!({
                "ch": r["ch"], "tx_ch": r["tx_ch"], "state": r["state"],
                "via": if net { json!("network") } else { r["via"].clone() },
                "through": r.get("through").cloned().unwrap_or(Value::Null),
            }));
        }
        for (tx, channels) in per_tx {
            let vias: BTreeSet<&str> = channels.iter().filter_map(|c| c["via"].as_str()).collect();
            let via = match vias.len() {
                0 => Value::Null,
                1 => json!(vias.iter().next()),
                _ => json!("mixed"),
            };
            by.entry(tx).or_default().push(json!({
                "machine": rx["machine"],
                "fingerprint": rx.get("fingerprint").cloned().unwrap_or(Value::Null),
                "program": rx["app"],
                "receiver": rx["name"],
                "receiver_id": rx["id"],
                "kind": if net { "network_device" } else { rx["rx_kind"].as_str().unwrap_or("other") },
                "via": via,
                "channels": channels,
            }));
        }
    }
    for t in txs.iter_mut() {
        t["received_by"] = Value::Array(by.remove(s(t, "name")).unwrap_or_default());
    }
}

/// `GET /api/v1/audio_receivers`: each transmitter with its origin and who receives it,
/// from the matrix `m` (`{"transmitters": [{"id", "name", "machine", "kind", "origin",
/// "received_by"}]}`).
pub(crate) fn receivers_of_outputs(m: &Value) -> Value {
    let txs: Vec<Value> = arr(&m["transmitters"])
        .iter()
        .map(|t| {
            json!({
                "id": t["id"], "name": t["name"], "machine": t["machine"], "kind": t["kind"],
                "channels": t["channels"], "labels": t["labels"],
                "origin": t.get("origin").cloned().unwrap_or(Value::Null),
                "received_by": t["received_by"],
            })
        })
        .collect();
    json!({ "transmitters": txs })
}

/// What a request names a device by: its mDNS instance (unique), else its name.
fn device_of(d: &Value) -> &str {
    match s(d, "instance") {
        "" => s(d, "name"),
        i => i,
    }
}

/// What a click on a cell does: a request to the API's own change, or nothing (already
/// so).
#[derive(Debug, PartialEq)]
pub(crate) enum CellAction {
    Post(&'static str, Value),
    Nothing(&'static str),
}

/// `POST /api/v1/route_cell {receiver_id, ch, tx_id, tx_ch, on}` on the matrix `m`
/// ([`build`]): the receiver's channel `ch` (from 0) from the transmitter's channel `tx_ch`
/// (from 0), `on` the state wanted (none: the other of now, as a click). As the page did:
/// between two devices a subscription; between a device and IDN through a pool (cleared:
/// the IDN receiver's route, or the device input's subscription); IDN to IDN a route.
pub(crate) fn cell_action(m: &Value, v: &Value) -> Result<CellAction, SiteError> {
    let ch = v
        .get("ch")
        .and_then(num)
        .filter(|c| (0..256).contains(c))
        .ok_or("ch: the receiver's channel, 0 to 255")?;
    let tx_ch = v
        .get("tx_ch")
        .and_then(num)
        .filter(|c| (0..256).contains(c))
        .ok_or("tx_ch: the transmitter's channel, 0 to 255")?;
    let rid = s(v, "receiver_id");
    let tid = s(v, "tx_id");
    let rx = arr(&m["receivers"])
        .iter()
        .find(|r| s(r, "id") == rid)
        .ok_or_else(|| Code::NotFound.why(format!("no receiver {rid:?} in the matrix")))?;
    let tx = arr(&m["transmitters"])
        .iter()
        .find(|t| s(t, "id") == tid)
        .ok_or_else(|| Code::NotFound.why(format!("no transmitter {tid:?} in the matrix")))?;
    let flag = |x: &Value, k: &str| x[k] == true;
    let (rx_net, tx_net) = (flag(rx, "net"), flag(tx, "netaudio"));
    let rx_channels = rx["channels"].as_i64().unwrap_or(0);
    let tx_channels = tx["channels"].as_i64().unwrap_or(0);
    if rx_net && ch >= rx_channels {
        return Err(format!("{} has {rx_channels} inputs", s(rx, "devname")).into());
    }
    if tx_net && tx_ch >= tx_channels {
        return Err(format!("{} has {tx_channels} channels", s(tx, "name")).into());
    }
    let now = arr(&rx["routes"])
        .iter()
        .find(|r| num(&r["ch"]) == Some(ch))
        .is_some_and(|r| s(r, "tx") == s(tx, "name") && num(&r["tx_ch"]) == Some(tx_ch));
    let want = v.get("on").and_then(Value::as_bool).unwrap_or(!now);
    if want == now {
        return Ok(CellAction::Nothing(if now {
            "already routed there"
        } else {
            "not routed there"
        }));
    }
    let unread = flag(tx, "unread");
    let net_cell = rx_net && tx_net && !unread;
    let pool_cell = !unread
        && !flag(tx, "own")
        && ((rx_net && !tx_net && flag(tx, "known"))
            || (!rx_net && !flag(rx, "readonly") && tx_net));
    if (net_cell || pool_cell) && m["read_only"] == true {
        return Err(crate::netaudio::devices_read_only());
    }
    let device = s(rx, "device");
    let unsubscribe = || json!({"op": "unsubscribe", "device": device, "channel": ch + 1});
    // The device's channel as a subscription names it: its label, else its number.
    let tx_channel = || {
        tx["labels"]
            .get(tx_ch as usize)
            .and_then(Value::as_str)
            .filter(|l| !l.is_empty())
            .map_or_else(|| (tx_ch + 1).to_string(), str::to_owned)
    };
    let route = |to: Option<(&str, i64)>| {
        let change = match to {
            Some((tx, tx_ch)) => json!({"ch": ch, "tx": tx, "tx_ch": tx_ch}),
            None => json!({"ch": ch, "tx": ""}),
        };
        json!({"fingerprint": s(rx, "fingerprint"), "receiver": s(rx, "name"), "changes": [change]})
    };
    Ok(if net_cell {
        // Between two devices (R.32 stage 1b): the receiving device's subscription.
        let body = if want {
            let txd = match s(tx, "devname") {
                "" => s(tx, "device"),
                n => n,
            };
            json!({"op": "subscribe", "device": device, "channel": ch + 1,
                "tx_device": txd, "tx_channel": tx_channel()})
        } else {
            unsubscribe()
        };
        CellAction::Post("/api/v1/network-devices/do", body)
    } else if pool_cell && rx_net {
        // An IDN transmitter to a device's input, through a pool output.
        if want {
            CellAction::Post(
                "/api/v1/network-devices/pool",
                json!({"dir": "out", "device": device, "channel": ch + 1,
                    "tx": s(tx, "name"), "tx_ch": tx_ch}),
            )
        } else {
            CellAction::Post("/api/v1/network-devices/do", unsubscribe())
        }
    } else if pool_cell {
        // A device's output to an IDN receiver, through a pool input.
        if want {
            CellAction::Post(
                "/api/v1/network-devices/pool",
                json!({"dir": "in", "device": s(tx, "device"), "tx_channel": tx_channel(),
                    "fingerprint": s(rx, "fingerprint"), "receiver": s(rx, "name"), "ch": ch}),
            )
        } else {
            CellAction::Post("/api/v1/route", route(None))
        }
    } else if unread {
        return Err(Code::NotAllowed.why(
            "a subscription to a channel no device's list has: read only here (clear it on the \
             device: network-devices/do unsubscribe)",
        ));
    } else if flag(tx, "own") && !rx_net {
        return Err(Code::NotAllowed.why(format!(
            "{} is a machine's own IDN device: route from its IDN transmitter",
            s(tx, "devname")
        )));
    } else if flag(rx, "readonly") || tx_net {
        return Err(Code::NotAllowed.why("this cell can't be routed"));
    } else {
        CellAction::Post("/api/v1/route", route(want.then(|| (s(tx, "name"), tx_ch))))
    })
}

#[cfg(test)]
mod tests;
