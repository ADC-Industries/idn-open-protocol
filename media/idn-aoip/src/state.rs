//! What a device keeps across restarts (idn-aoip-device.md §1.4): its channels' names,
//! its receive channels' subscriptions, its name when a controller renamed it, its
//! latency and the multicast flows controllers made (§6.6). One file, written whole
//! (§1.4: a crash never leaves half of it).

use idn_aoip_device::device::{Device, Subscription, status};
use serde_json::{Value, json};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Mutex;

/// What a save keeps beside the device itself (this run's, set at start).
#[derive(Default)]
struct Kept {
    /// The latency the device was started with (the Node's setting): a saved latency is
    /// taken only while that setting is the one it was saved under (a new
    /// setting was overwritten by the saved one at every start).
    started_latency_ns: Option<u32>,
    /// Saved channels past the ones it has now (fewer channels set): kept for when they
    /// come back (once, 64 → 16 → 64 lost channels 17–64's names and subscriptions).
    rx_beyond: Vec<Value>,
    tx_beyond: Vec<Value>,
    /// The saved multicast flows with a channel past the ones it has now, as they were
    /// saved: a flow keeps its channels' positions, sends silence for the missing ones,
    /// and is saved with all of them (once, 64 → 16 → 64 lost a flow over channels 17–24,
    /// and moved channel 2 of a flow over 1, 40, 2 to another position).
    flows_beyond: Vec<Value>,
    /// The name it wanted and the "-2" it took for a clash at start: the wanted one saved,
    /// tried again next start (before, the clash name was kept for good).
    clash: Option<(String, String)>,
}
static KEPT: Mutex<Option<Kept>> = Mutex::new(None);

fn kept<R>(f: impl FnOnce(&mut Kept) -> R) -> R {
    use idn_common::sync::LockOk as _;
    f(KEPT.lock_ok().get_or_insert_with(Kept::default))
}

/// The latency this run was started with (before [`load`]).
pub fn started_with_latency(ns: u32) {
    kept(|k| k.started_latency_ns = Some(ns));
}

/// The name taken at start for a clash (`used`) instead of `wanted`.
pub fn clash_name(wanted: &str, used: &str) {
    kept(|k| k.clash = Some((wanted.to_owned(), used.to_owned())));
}

/// A saved flow's channels, in their positions; `None` for a list that isn't channel
/// numbers.
fn flow_channels(f: &Value) -> Option<Vec<u16>> {
    f["channels"]
        .as_array()?
        .iter()
        .map(|c| c.as_u64().and_then(|c| u16::try_from(c).ok()))
        .collect()
}

/// `channels` for a device with `have` transmit channels: the ones past them silent (0),
/// so the others stay in their positions.
fn within(channels: &[u16], have: usize) -> Vec<u16> {
    channels
        .iter()
        .map(|&c| if usize::from(c) <= have { c } else { 0 })
        .collect()
}

/// The multicast flows as saved: the device's own, one cut for its channel count with all
/// the channels it was saved with; then the saved ones it has no channel of (`beyond`),
/// unless a flow made since has the number.
fn flows_json(d: &Device, beyond: &[Value]) -> Vec<Value> {
    let kept = |n: usize| {
        beyond
            .iter()
            .find(|v| v["number"].as_u64() == Some(n as u64))
            .and_then(flow_channels)
    };
    let mut flows: Vec<Value> = d
        .tx_flows
        .flows
        .iter()
        .enumerate()
        .filter_map(|(i, f)| f.as_ref().filter(|f| f.multicast).map(|f| (i + 1, f)))
        .map(|(n, f)| {
            // (Still the flow that was cut: one a controller made since has no silent
            // channel, so it differs.)
            let channels = kept(n)
                .filter(|all| within(all, d.tx.len()) == f.channels)
                .unwrap_or_else(|| f.channels.clone());
            json!({"number": n, "name": f.name, "channels": channels,
                   "group": f.to.0.to_string(), "port": f.to.1})
        })
        .collect();
    let unused = beyond.iter().filter(|v| {
        let number = v["number"].as_u64().unwrap_or(0) as usize;
        let none_here =
            flow_channels(v).is_some_and(|all| within(&all, d.tx.len()).iter().all(|&c| c == 0));
        let taken = number
            .checked_sub(1)
            .and_then(|i| d.tx_flows.flows.get(i))
            .is_some_and(|f| f.as_ref().is_some_and(|f| f.multicast));
        none_here && !taken
    });
    flows.extend(unused.cloned());
    flows
}

/// The device as it is worth keeping.
pub fn to_json(d: &Device) -> Value {
    let id = idn_common::hex::hex(&d.identity.device_id);
    let (started, rx_beyond, tx_beyond, flows, name) = kept(|k| {
        let name = match &k.clash {
            Some((wanted, used)) if *used == d.identity.name => wanted.clone(),
            _ => d.identity.name.clone(),
        };
        (
            k.started_latency_ns,
            k.rx_beyond.clone(),
            k.tx_beyond.clone(),
            flows_json(d, &k.flows_beyond),
            name,
        )
    });
    let mut rx: Vec<Value> = d.rx.iter().map(|c| json!({
        "name": c.name,
        "from": c.subscription.as_ref().map(|s| json!({"channel": s.channel, "device": s.device})),
    })).collect();
    rx.extend(rx_beyond);
    let mut tx: Vec<Value> = d.tx.iter().map(|c| json!(c.name)).collect();
    tx.extend(tx_beyond);
    json!({
        // Its device ID, kept: a new address (DHCP) isn't a new device to the network's
        // controllers (a bug run; spec §1.1 lets it be set).
        "device_id": id,
        "name": name,
        "rx": rx,
        "tx": tx,
        "rx_latency_ns": d.rx_latency_ns,
        "started_latency_ns": started,
        "multicast": flows,
    })
}

/// Where the IDN source's channels come from (idn-routing.md §A.16): receive channel k is
/// its channel k, `DEVICE/CHANNEL` where subscribed ("" where not).
pub fn origin(d: &Device) -> idn_open_protocol::node::routing::AudioOrigin {
    idn_open_protocol::node::routing::AudioOrigin {
        kind: "network_device".into(),
        device: String::new(),
        channels: d
            .rx
            .iter()
            .map(|c| {
                c.subscription
                    .as_ref()
                    .map_or(String::new(), |s| format!("{}/{}", s.device, s.channel))
            })
            .collect(),
    }
}

/// Saved state onto `d` (what fits: more channels saved than it has are left out of use
/// and kept for the next save).
/// Subscriptions come back unresolved (§7.1).
pub fn apply(d: &mut Device, v: &Value) {
    // Sixteen hex digits.
    if let Some(id) = v["device_id"].as_str()
        && let Some(bytes) = idn_common::hex::unhex(id).filter(|b| b.len() == 8)
        && bytes.iter().any(|&b| b != 0)
    {
        d.identity.device_id.copy_from_slice(&bytes);
        d.identity.factory_name = format!("idn-aoip-{}", id.to_ascii_lowercase());
    }
    if let Some(n) = v["name"]
        .as_str()
        .filter(|n| idn_aoip_device::device::device_name_ok(n))
    {
        d.identity.name = n.to_owned();
    }
    for (c, s) in
        d.rx.iter_mut()
            .zip(v["rx"].as_array().into_iter().flatten())
    {
        if let Some(n) = s["name"]
            .as_str()
            .filter(|n| idn_aoip_device::device::channel_name_ok(n))
        {
            c.name = n.to_owned();
        }
        if let (Some(ch), Some(dev)) = (s["from"]["channel"].as_str(), s["from"]["device"].as_str())
        {
            c.subscription = Some(Subscription {
                channel: ch.to_owned(),
                device: dev.to_owned(),
            });
            c.status = status::UNRESOLVED;
        }
    }
    for (c, n) in
        d.tx.iter_mut()
            .zip(v["tx"].as_array().into_iter().flatten())
    {
        if let Some(n) = n
            .as_str()
            .filter(|n| idn_aoip_device::device::channel_name_ok(n))
        {
            c.name = n.to_owned();
        }
    }
    // A controller's latency, while the device runs with the setting it was saved
    // under; a file from before that was kept: the setting.
    let started = kept(|k| k.started_latency_ns);
    if let Some(l) = v["rx_latency_ns"].as_u64().map(|l| l as u32)
        && (d.latency_min_ns..=d.latency_max_ns).contains(&l)
        && (started.is_none() || v["started_latency_ns"].as_u64() == started.map(u64::from))
    {
        d.rx_latency_ns = l;
    }
    // Channels saved past the ones it has: kept for the next save.
    let beyond = |k: &str, have: usize| -> Vec<Value> {
        v[k].as_array()
            .map(|a| a.iter().skip(have).cloned().collect())
            .unwrap_or_default()
    };
    let (rx_beyond, tx_beyond) = (beyond("rx", d.rx.len()), beyond("tx", d.tx.len()));
    if !rx_beyond.is_empty() || !tx_beyond.is_empty() {
        kept(|k| {
            k.rx_beyond = rx_beyond;
            k.tx_beyond = tx_beyond;
        });
    }
    let bytes = usize::from(d.format.bits / 8);
    let mut flows_beyond = Vec::new();
    for f in v["multicast"].as_array().into_iter().flatten() {
        let (Some(n), Some(g), Some(p)) = (
            f["number"].as_u64(),
            f["group"].as_str().and_then(|g| g.parse::<Ipv4Addr>().ok()),
            f["port"].as_u64(),
        ) else {
            continue;
        };
        let Some(saved) = flow_channels(f) else {
            continue;
        };
        // A group, a port, at most 8 channels (a corrupt file's port 0 made every packet
        // fail).
        // (And a group a controller may ask for: an edited file's 224.0.0.x or port 5353
        // flooded the network or its mDNS.)
        if saved.iter().all(|&c| c == 0)
            || saved.len() > 8
            || p == 0
            || p > 65535
            || !idn_aoip_device::flows::group_ok(g, p as u16)
            || n == 0
            || n > 32
        {
            continue;
        }
        let chans = within(&saved, d.tx.len());
        if chans != saved {
            flows_beyond.push(f.clone());
        }
        // None of its channels here now: not sent, only kept.
        if chans.iter().all(|&c| c == 0) {
            continue;
        }
        let name = f["name"].as_str().map(str::to_owned);
        d.tx_flows
            .create_multicast(n as u16, name, chans, (g, p as u16), bytes);
    }
    if !flows_beyond.is_empty() {
        kept(|k| k.flows_beyond = flows_beyond);
    }
}

/// The state saved in `file` onto `d`. A damaged file is said and set aside. The error: the
/// file can't be read now, and the device isn't to start (it would be another device to the
/// network, with a new ID and no subscriptions, and that would be saved over its state).
pub fn load(file: &Path, d: &mut Device) -> Result<(), String> {
    let saved = idn_common::fsutil::read_or_busy(
        file,
        |e| eprintln!("idn-aoip: {e}"),
        |b| serde_json::from_slice::<Value>(b).ok(),
    )?;
    if let Some(v) = saved {
        apply(d, &v);
    }
    Ok(())
}

/// The device this program ran last (per port block) and, when `name` has no state of its
/// own yet, that device's folder moved to `name`'s: the old name, when it was. Writes
/// `name` as the last one.
///
/// The error: which device it was can't be read, or its folder can't be moved, now. The
/// device isn't to start then (started, it was a new one on the network for good: its ID,
/// names and subscriptions left behind in the old folder). Nothing was written.
pub fn follow_rename(dir: &Path, name: &str, ports: Option<u16>) -> Result<Option<String>, String> {
    let last = dir.join(match ports {
        Some(p) => format!("last-device-{p}"),
        None => "last-device".to_owned(),
    });
    let new = dir.join(name);
    let mut moved = None;
    let has_state = |folder: &Path| {
        let file = folder.join("device.json");
        file.try_exists()
            .map_err(|e| format!("{}: {e}", file.display()))
    };
    if !has_state(&new)? {
        let old = match std::fs::read(&last) {
            Ok(b) => String::from_utf8_lossy(&b).trim().to_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(format!(
                    "{}: {e} (it says which device this was; delete it to start as a new one)",
                    last.display()
                ));
            }
        };
        let from = dir.join(&old);
        if old != name && idn_aoip_device::device::device_name_ok(&old) && has_state(&from)? {
            // (A folder of the new name that a start cut short left, out of the way: with
            // no state in it, what a run keeps there is only for while it runs.)
            for left in ["rings", "devices.xml"] {
                let _ = std::fs::remove_file(new.join(left));
            }
            let _ = std::fs::remove_dir(&new);
            std::fs::rename(&from, &new).map_err(|e| {
                format!(
                    "renamed {old:?} to {name:?}, but its folder {} can't be moved to {}: {e} (move it by hand, or delete it to start as a new device)",
                    from.display(),
                    new.display()
                )
            })?;
            moved = Some(old);
        }
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = idn_common::fsutil::write_atomic(&last, name.as_bytes());
    Ok(moved)
}

/// What was loaded or imported, made to keep the device's own rules:
/// an output name that another output has (any case), or another's default or factory
/// name, back to its default; a subscription to a name no request could make dropped.
/// How many were changed.
pub fn clean(d: &mut Device) -> usize {
    use idn_aoip_device::device::{channel_name_ok, device_name_ok};
    let mut n = 0;
    let count = d.tx.len();
    for i in 0..count {
        let a = d.tx[i].name.clone();
        let clash = (0..count).any(|j| {
            j != i
                && ((j < i && a.eq_ignore_ascii_case(&d.tx[j].name))
                    || a.eq_ignore_ascii_case(&format!("TX {}", j + 1))
                    || a.eq_ignore_ascii_case(&Device::factory_channel_name(j + 1)))
        });
        if clash || !channel_name_ok(&a) {
            d.tx[i].name = format!("TX {}", i + 1);
            n += 1;
        }
    }
    for c in &mut d.rx {
        let bad = c.subscription.as_ref().is_some_and(|s| {
            // (Another device's name for it: what a subscription may carry, not a rename.)
            !idn_aoip_device::control::channel_name_ok(&s.channel)
                || !(s.device == "." || device_name_ok(&s.device))
        });
        if bad {
            c.subscription = None;
            c.status = status::NONE;
            n += 1;
        }
    }
    n
}

/// The device saved to `file`. The error: it wasn't, and why (the file is as it was).
pub fn save(file: &Path, d: &Device) -> Result<(), String> {
    let text = to_json(d).to_string();
    idn_common::fsutil::write_atomic(file, text.as_bytes())
        .map_err(|e| format!("{}: {e}", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_aoip_device::device::Identity;

    /// What a save keeps beside the device is one per process: the tests that look at it
    /// one at a time, each with none at first.
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        use idn_common::sync::LockOk as _;
        static ONE: Mutex<()> = Mutex::new(());
        let g = ONE.lock_ok();
        *KEPT.lock_ok() = None;
        g
    }

    /// As the program starts anew: nothing kept from the run before.
    fn new_run() {
        kept(|k| *k = Kept::default());
    }

    fn booth(rx: usize, tx: usize) -> Device {
        let address = Ipv4Addr::new(10, 0, 0, 7);
        Device::new(Identity::idn("Booth-IDN", address, 0), rx, tx)
    }

    fn channels(d: &Device, number: usize) -> Option<Vec<u16>> {
        let f = d.tx_flows.flows[number - 1].as_ref()?;
        Some(f.channels.clone())
    }

    /// Two flows a controller made on a device of 64 outputs.
    fn two_flows() -> Value {
        json!([
            {"number": 1, "name": "Stage", "channels": [17, 18, 19, 20, 21, 22, 23, 24],
             "group": "239.255.1.1", "port": 4321},
            {"number": 2, "name": null, "channels": [1, 40, 2],
             "group": "239.255.1.2", "port": 4321},
        ])
    }

    /// Started once with 16 outputs between two starts with 64: a flow over the missing
    /// outputs isn't sent, one over some of them keeps the others' positions, and both are
    /// back whole with 64.
    #[test]
    fn fewer_channels_keep_the_flows() {
        let _one = alone();
        let saved = json!({"multicast": two_flows()});
        let mut d = booth(0, 16);
        apply(&mut d, &saved);
        assert_eq!(channels(&d, 1), None);
        assert_eq!(channels(&d, 2), Some(vec![1, 0, 2]));
        let mut file = to_json(&d);
        // (Saved in the order of what is sent, then what is only kept.)
        let flows = file["multicast"].as_array_mut().unwrap();
        flows.sort_by_key(|f| f["number"].as_u64());
        assert_eq!(file["multicast"], two_flows());

        new_run();
        let mut d = booth(0, 64);
        apply(&mut d, &file);
        assert_eq!(channels(&d, 1), Some((17..=24).collect()));
        assert_eq!(channels(&d, 2), Some(vec![1, 40, 2]));
        assert_eq!(to_json(&d)["multicast"], two_flows());
    }

    /// With fewer outputs, what a controller does then holds: a flow deleted stays deleted,
    /// and one made with a kept flow's number takes its place.
    #[test]
    fn a_flow_changed_with_fewer_channels_stays_changed() {
        let _one = alone();
        let mut d = booth(0, 16);
        apply(&mut d, &json!({"multicast": two_flows()}));
        assert!(d.tx_flows.delete_multicast(2));
        let left = to_json(&d);
        assert_eq!(left["multicast"], json!([two_flows()[0]]));
        let to = (Ipv4Addr::new(239, 255, 1, 3), 4321);
        d.tx_flows
            .create_multicast(1, None, vec![3, 4], to, 3)
            .unwrap();
        d.tx_flows
            .create_multicast(
                2,
                None,
                vec![1, 2],
                (Ipv4Addr::new(239, 255, 1, 4), 4321),
                3,
            )
            .unwrap();
        assert_eq!(
            to_json(&d)["multicast"],
            json!([
                {"number": 1, "name": null, "channels": [3, 4],
                 "group": "239.255.1.3", "port": 4321},
                {"number": 2, "name": null, "channels": [1, 2],
                 "group": "239.255.1.4", "port": 4321},
            ])
        );
    }

    /// `device.json` as it is written: every key a start reads, by name.
    #[test]
    fn the_keys_on_disk() {
        let _one = alone();
        let mut d = booth(2, 2);
        d.rx[1].name = "Pastor".into();
        d.rx[1].subscription = Some(Subscription {
            channel: "Mic 1".into(),
            device: "Stage-Box".into(),
        });
        d.tx[0].name = "Main L".into();
        d.rx_latency_ns = 5_000_000;
        started_with_latency(2_000_000);
        let to = (Ipv4Addr::new(239, 255, 1, 2), 4321);
        d.tx_flows
            .create_multicast(3, Some("f1".into()), vec![2, 1], to, 3)
            .unwrap();
        let v = json!({
            "device_id": "00000a0000070000",
            "name": "Booth-IDN",
            "rx": [
                {"name": "RX 1", "from": null},
                {"name": "Pastor", "from": {"channel": "Mic 1", "device": "Stage-Box"}},
            ],
            "tx": ["Main L", "TX 2"],
            "rx_latency_ns": 5_000_000,
            "started_latency_ns": 2_000_000,
            "multicast": [{"number": 3, "name": "f1", "channels": [2, 1],
                           "group": "239.255.1.2", "port": 4321}],
        });
        assert_eq!(to_json(&d), v);
        let mut e = booth(2, 2);
        apply(&mut e, &v);
        assert_eq!(e.rx, {
            let mut rx = d.rx.clone();
            rx[1].status = status::UNRESOLVED;
            rx
        });
        assert_eq!(e.tx, d.tx);
        assert_eq!(e.tx_flows.flows[2].as_ref().unwrap().to, to);
        assert_eq!(e.rx_latency_ns, 5_000_000);
        // Started with another latency since: the setting, not the one kept under the old.
        started_with_latency(4_000_000);
        let mut e = booth(2, 2);
        e.rx_latency_ns = 4_000_000;
        apply(&mut e, &v);
        assert_eq!(e.rx_latency_ns, 4_000_000);
    }

    /// Names and subscriptions past the channels it has now stay in the file.
    #[test]
    fn fewer_channels_keep_the_names() {
        let _one = alone();
        let v = json!({
            "rx": [{"name": "A", "from": null},
                   {"name": "B", "from": {"channel": "Mic 1", "device": "Stage-Box"}}],
            "tx": ["C", "D"],
        });
        let mut d = booth(1, 1);
        apply(&mut d, &v);
        assert_eq!((d.rx.len(), d.tx.len()), (1, 1));
        let file = to_json(&d);
        assert_eq!(file["rx"], v["rx"]);
        assert_eq!(file["tx"], v["tx"]);
    }

    /// A name taken for a clash is not the one saved; a rename after it is.
    #[test]
    fn a_clash_name_is_not_kept() {
        let _one = alone();
        let mut d = booth(1, 1);
        clash_name("Booth-IDN", "Booth-IDN-2");
        d.identity.name = "Booth-IDN-2".into();
        assert_eq!(to_json(&d)["name"], "Booth-IDN");
        d.identity.name = "Balcony".into();
        assert_eq!(to_json(&d)["name"], "Balcony");
    }

    /// A flow of an edited file that no controller could ask for is left out: a group or
    /// port of the network's own, no channels, too many, a number out of range.
    #[test]
    fn a_flow_outside_the_rules_is_left_out() {
        let _one = alone();
        let flow = |number: u32, channels: Vec<u16>, group: &str, port: u32| {
            json!({"number": number, "name": null, "channels": channels,
                   "group": group, "port": port})
        };
        let mut d = booth(0, 16);
        apply(
            &mut d,
            &json!({"multicast": [
                flow(1, vec![1], "224.0.0.5", 4321),
                flow(2, vec![1], "239.255.1.2", 5353),
                flow(3, vec![1], "239.255.1.3", 0),
                flow(4, vec![], "239.255.1.4", 4321),
                flow(5, (1..=9).collect(), "239.255.1.5", 4321),
                flow(0, vec![1], "239.255.1.6", 4321),
                flow(33, vec![1], "239.255.1.7", 4321),
                flow(6, vec![1], "10.0.0.9", 4321),
                flow(7, vec![2], "239.255.1.8", 4321),
            ]}),
        );
        let made: Vec<usize> = (1..=32).filter(|&n| channels(&d, n).is_some()).collect();
        assert_eq!(made, [7]);
        assert_eq!(to_json(&d)["multicast"].as_array().unwrap().len(), 1);
    }

    /// Loaded names and subscriptions made to keep the device's rules, and counted.
    #[test]
    fn names_outside_the_rules_go_back() {
        let mut d = booth(3, 4);
        d.tx[1].name = "tx 1".into();
        d.tx[2].name = "Main".into();
        d.tx[3].name = "MAIN".into();
        let from = |channel: &str, device: &str| {
            Some(Subscription {
                channel: channel.into(),
                device: device.into(),
            })
        };
        d.rx[0].subscription = from("Mic 1", ".");
        d.rx[1].subscription = from("Mic 1", "not a device name");
        d.rx[1].status = status::UNRESOLVED;
        d.rx[2].subscription = from("", "Stage-Box");
        assert_eq!(clean(&mut d), 4);
        let names: Vec<&str> = d.tx.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["TX 1", "TX 2", "Main", "TX 4"]);
        assert!(d.rx[0].subscription.is_some());
        assert!(d.rx[1].subscription.is_none() && d.rx[2].subscription.is_none());
        assert_eq!(d.rx[1].status, status::NONE);
        assert_eq!(clean(&mut d), 0);
        // Another device's output may have a name this one wouldn't give its own.
        for name in ["-Mic", "Mic:", " Mic "] {
            d.rx[1].subscription = from(name, "Stage-Box");
            assert_eq!(clean(&mut d), 0, "{name:?}");
            assert!(d.rx[1].subscription.is_some(), "{name:?}");
        }
    }

    /// Renamed in the Node: its folder moved to the new name; a name with a
    /// state of its own keeps it; another port block is another device.
    #[test]
    fn a_renamed_device_keeps_its_state() {
        let dir = idn_common::testing::TempDir::new("aoip-rename");
        std::fs::create_dir_all(dir.join("FOH")).unwrap();
        std::fs::write(dir.join("FOH/device.json"), "{}").unwrap();
        assert_eq!(follow_rename(&dir, "FOH", None), Ok(None));
        // (What a start cut short left under the new name doesn't stop the move.)
        std::fs::create_dir_all(dir.join("Stage")).unwrap();
        std::fs::write(dir.join("Stage/rings"), "x").unwrap();
        assert_eq!(
            follow_rename(&dir, "Stage", None),
            Ok(Some("FOH".to_owned()))
        );
        assert!(dir.join("Stage/device.json").exists() && !dir.join("FOH").exists());
        // Another port block: its own last device.
        assert_eq!(follow_rename(&dir, "Other", Some(2)), Ok(None));
        // Back to a name that has its own state again: kept.
        std::fs::create_dir_all(dir.join("B")).unwrap();
        std::fs::write(dir.join("B/device.json"), "{}").unwrap();
        assert_eq!(follow_rename(&dir, "B", None), Ok(None));
        assert!(dir.join("Stage/device.json").exists());
    }

    /// A folder that can't be moved now, or a last name that can't be read: said, nothing
    /// written, and the next start tries again.
    #[test]
    fn a_rename_that_cant_be_followed_is_no_new_device() {
        let dir = idn_common::testing::TempDir::new("aoip-rename-refused");
        std::fs::create_dir_all(dir.join("FOH")).unwrap();
        std::fs::write(dir.join("FOH/device.json"), "{}").unwrap();
        assert_eq!(follow_rename(&dir, "FOH", None), Ok(None));
        // Something of a person's in the new folder: not deleted, so not moved.
        std::fs::create_dir_all(dir.join("Stage")).unwrap();
        std::fs::write(dir.join("Stage/notes.txt"), "x").unwrap();
        let why = follow_rename(&dir, "Stage", None).unwrap_err();
        assert!(why.contains("FOH") && why.contains("by hand"), "{why}");
        assert_eq!(
            std::fs::read_to_string(dir.join("last-device")).unwrap(),
            "FOH"
        );
        assert!(!dir.join("Stage/device.json").exists());
        std::fs::remove_file(dir.join("Stage/notes.txt")).unwrap();
        assert_eq!(
            follow_rename(&dir, "Stage", None),
            Ok(Some("FOH".to_owned()))
        );
        // The last name's file can't be read (a folder in its place).
        std::fs::remove_file(dir.join("last-device")).unwrap();
        std::fs::create_dir(dir.join("last-device")).unwrap();
        let why = follow_rename(&dir, "Balcony", None).unwrap_err();
        assert!(why.contains("last-device"), "{why}");
    }

    /// A state that can't be read (a folder in its place) is no state to start without: the
    /// device doesn't start, and the file is left as it is.
    #[test]
    fn a_state_that_cant_be_read_is_no_new_device() {
        let dir = idn_common::testing::TempDir::new("aoip-unread");
        let file = dir.join("device.json");
        std::fs::create_dir(&file).unwrap();
        let address = Ipv4Addr::new(10, 0, 0, 7);
        let mut d = Device::new(Identity::idn("FOH-IDN", address, 0), 1, 1);
        let why = load(&file, &mut d).unwrap_err();
        assert!(why.contains("device.json"), "{why}");
        assert!(file.is_dir());
        std::fs::remove_dir(&file).unwrap();
        load(&file, &mut d).unwrap();
        std::fs::write(&file, r#"{"name": "Main-Hall"}"#).unwrap();
        load(&file, &mut d).unwrap();
        assert_eq!(d.identity.name, "Main-Hall");
    }

    /// The IDN source's origin (§A.16): each receive channel's subscription as
    /// `DEVICE/CHANNEL`, "" where none; and `device.json` keeps them for a desk to read.
    #[test]
    fn the_sources_origin_is_its_subscriptions() {
        let mut d = Device::new(
            Identity::idn("FOH-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
            3,
            2,
        );
        d.rx[0].subscription = Some(Subscription {
            channel: "Mic 5".into(),
            device: "Stage Box Left".into(),
        });
        d.rx[2].subscription = Some(Subscription {
            channel: "Mic 6".into(),
            device: "Stage Box Left".into(),
        });
        let o = origin(&d);
        assert_eq!(o.kind, "network_device");
        assert_eq!(
            o.channels,
            vec!["Stage Box Left/Mic 5", "", "Stage Box Left/Mic 6"]
        );
        let v = to_json(&d);
        assert_eq!(v["rx"][0]["from"]["device"], "Stage Box Left");
        assert_eq!(v["rx"][0]["from"]["channel"], "Mic 5");
        assert!(v["rx"][1]["from"].is_null());
    }

    #[test]
    fn kept_and_back() {
        let _one = alone();
        let mut d = Device::new(
            Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 7), 0),
            2,
            2,
        );
        d.identity.name = "Main-Hall".into();
        d.rx[1].name = "Pastor".into();
        d.rx[1].subscription = Some(Subscription {
            channel: "Mic 1".into(),
            device: "Stage-Box".into(),
        });
        d.tx[0].name = "Main L".into();
        d.rx_latency_ns = 5_000_000;
        d.tx_flows
            .create_multicast(
                3,
                Some("f1".into()),
                vec![1, 2],
                (Ipv4Addr::new(239, 255, 1, 2), 4321),
                3,
            )
            .unwrap();
        let v = to_json(&d);
        // Another address now (DHCP): the ID it had is kept.
        let mut e = Device::new(
            Identity::idn("Booth-IDN", Ipv4Addr::new(10, 0, 0, 99), 0),
            2,
            2,
        );
        apply(&mut e, &v);
        assert_eq!(e.identity.device_id, d.identity.device_id);
        assert_eq!(e.identity.name, "Main-Hall");
        assert_eq!(e.rx[1].name, "Pastor");
        assert_eq!(e.rx[1].subscription, d.rx[1].subscription);
        assert_eq!(e.rx[1].status, status::UNRESOLVED);
        assert_eq!(e.tx[0].name, "Main L");
        assert_eq!(e.rx_latency_ns, 5_000_000);
        let f = e.tx_flows.flows[2].as_ref().unwrap();
        assert_eq!(
            (f.name.as_deref(), f.channels.clone()),
            (Some("f1"), vec![1, 2])
        );
    }
}
