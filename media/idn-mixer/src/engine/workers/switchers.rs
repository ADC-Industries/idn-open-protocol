//! Switchers watched: audio follows video, their outputs onto desk inputs, site origins.

use super::*;

/// Audio follows video (§M.12): while it is on, a metadata-only connection to the
/// switcher's program source; its tally messages tell the desk what is on air. Not heard
/// from for 6 s (or off): the desk is told nothing is known, and following channels stay
/// up.
pub(in crate::engine) fn watch_switcher(sh: &Arc<Shared>) {
    use idn_open_protocol::input::{Input, InputConfig, InputEvent, Reopen};
    // A switcher that couldn't be opened, and its tries.
    let mut again: Option<(String, Reopen)> = None;
    let mut current: Option<(String, Input)> = None;
    let mut heard: Option<Instant> = None;
    // Opened without the Node's encryption, which hadn't answered.
    let mut waited = sh.late_node.waits();
    let forget = |sh: &Shared| {
        // (What was on air before freed with the desk let go.)
        drop(asks::tell(sh, Ask::OnAir(None)));
        let mut st = sh.afv.lock_ok();
        if st.connected {
            *st = AfvStatus::default();
        }
    };
    while !sh.stop.load(Ordering::Relaxed) {
        let afv = sh.said.settings().afv.clone();
        let want = (afv.on && !afv.switcher.is_empty()).then_some(afv.switcher);
        if waited && !sh.late_node.waits() {
            // (Opened again, with it.)
            waited = false;
            current = None;
            again = None;
        }
        if current.as_ref().map(|(n, _)| n) != want.as_ref() {
            current = None;
            heard = None;
            forget(sh);
            // (Another switcher chosen meanwhile is tried at once.)
            if again.as_ref().map(|(n, _)| n) != want.as_ref() {
                again = None;
            }
            if again.as_ref().is_some_and(|(_, a)| !a.due()) {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            if let Some(name) = want {
                let cfg = InputConfig {
                    receiver_name: sh.cfg.name.clone(),
                    secure: late_node::secure(sh),
                    discovery_server: sh.cfg.discovery_server.clone(),
                    mdns_fallback: sh.mdns_fallback.clone(),
                    receive_video: false,
                    audio_channels: Some(Vec::new()),
                    kind: Some(idn_open_protocol::node::routing::ReceiverKind::Desk),
                    ..InputConfig::new(&name)
                };
                match Input::open(cfg) {
                    Ok(i) => {
                        if again.take().is_some() {
                            idn_open_protocol::log::log(&format!(
                                "mixer: audio follows video: {name}: opened"
                            ));
                        }
                        current = Some((name, i));
                    }
                    Err(e) => {
                        let (name, a) = again.get_or_insert_with(|| (name, Reopen::default()));
                        if a.failed(&e) {
                            idn_open_protocol::log::log(&format!(
                                "mixer: audio follows video: {name}: {e} (trying again)"
                            ));
                        }
                        continue;
                    }
                }
            }
        }
        let Some((_, input)) = &current else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        match input.recv(Duration::from_millis(250)) {
            Some(InputEvent::Metadata { xml, .. }) => {
                if let Some((program, on_air, inputs)) = parse_tally(&xml) {
                    heard = Some(Instant::now());
                    // (Made before the desk is taken, the one before freed after.)
                    let names = on_air.iter().cloned().collect();
                    drop(asks::tell(sh, Ask::OnAir(Some(names))));
                    let now = AfvStatus {
                        connected: true,
                        found_by: input.found_by().map(|f| f.name()),
                        program,
                        on_air,
                        inputs,
                    };
                    let mut st = sh.afv.lock_ok();
                    let changed =
                        (st.connected, &st.on_air, &st.inputs) != (true, &now.on_air, &now.inputs);
                    *st = now;
                    drop(st);
                    if changed {
                        sh.version.bump();
                    }
                }
            }
            _ => {
                if heard.is_some_and(|t| t.elapsed() > Duration::from_secs(6)) {
                    heard = None;
                    forget(sh);
                    sh.version.bump();
                }
            }
        }
    }
}

/// How long the network is browsed before its sources count as listed: right after the
/// start only some of them (or none) have answered, and a switcher's output not yet among
/// them would count as an ordinary source and go on the desk.
pub(super) const LISTING_SETTLE: Duration = Duration::from_secs(5);

/// How long a routed transmitter heard but not listed is held back from the desk: a
/// switcher's output started after the desk is heard before it is listed (mDNS asks
/// again every 5 s, the watcher looks every 2 s). One never listed (on another network,
/// routed through the site) goes on after this.
pub(super) const UNLISTED_HOLD: Duration = Duration::from_secs(15);

/// Brings each switcher output on the network onto two desk inputs the first time it is
/// seen (§M.17); gives back the inputs of one gone for an hour that no channel uses; and
/// notices inputs the user took off (they stay off).
pub(in crate::engine) fn watch_switcher_outputs(sh: &Arc<Shared>) {
    use crate::switchers::{GONE_SECS, Known, ROLE, free_pair, in_place, routes_for};
    // Where the desk's site lists its sources: the Discovery Server set for the desk, else
    // the IDN Node's, followed; else mDNS. (Asked for without the Node's, the switchers of a
    // site, listed there only, were never seen.)
    let open = || {
        idn_open_protocol::discovery::shared(idn_open_protocol::discovery::BrowserConfig {
            interface: None,
            discovery_server: sh.cfg.discovery_server.clone(),
            secure: late_node::secure(sh),
            mdns_fallback: Some(sh.mdns_fallback.clone()),
        })
    };
    // Opened without the Node's, which hadn't answered.
    let mut waited = sh.late_node.waits();
    let mut browser = match open() {
        Ok(b) => b,
        Err(e) => {
            idn_open_protocol::log::log(&format!("mixer: switchers' outputs: {e}"));
            // (Nothing to wait for: `update_routed` places routed channels, each once
            // heard for `UNLISTED_HOLD`.)
            *sh.listed.lock_ok() = Some(Default::default());
            return;
        }
    };
    let mut started = Instant::now();
    let mut next = started;
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
        if Instant::now() < next {
            continue;
        }
        next = Instant::now() + Duration::from_secs(2);
        if waited && !sh.late_node.waits() {
            waited = false;
            // (Its sources count as listed once it has looked for a while, as at the start.)
            match open() {
                Ok(b) => (browser, started) = (b, Instant::now()),
                Err(e) => idn_open_protocol::log::log(&format!("mixer: switchers' outputs: {e}")),
            }
        }
        // (Those only the local network has as well: one may be routed, and is then no source
        // that isn't there.)
        let found = browser.sources_found();
        // Every source's name, for a lost route's cause (§M.27), and for which routes are
        // from a switcher: once the network has been browsed for a while (before, the
        // routed channels wait).
        if started.elapsed() >= LISTING_SETTLE {
            *sh.listed.lock_ok() = Some(found.iter().map(|(s, _)| s.name.clone()).collect());
        }
        let is_switcher = |s: &idn_open_protocol::discovery::Source| {
            s.offers(ROLE.split('/').next().unwrap_or(ROLE))
        };
        // (Brought onto the desk by itself: only what the site's list has, where there is one.)
        let mut sources = browser.sources();
        sources.retain(is_switcher);
        let here: std::collections::BTreeSet<String> =
            sources.iter().map(|s| s.name.clone()).collect();
        // The feeds (§M.18), to every switcher listening, each time round.
        send_feeds(sh);
        // (A switcher only the local network has: no ordinary source either, once routed.)
        *sh.switchers_here.lock_ok() = found
            .iter()
            .filter(|(s, _)| is_switcher(s))
            .map(|(s, _)| s.name.clone())
            .chain(here.iter().cloned())
            .collect();
        let Some(rx) = sh.receiver.lock_ok().clone() else {
            continue;
        };
        // (Its turn, from the routes read to the write: a panel's change made meanwhile
        // was written over; see `switchers_turn`.)
        let _turn = sh.switchers_turn.lock_ok();
        let routes = rx.routes();
        let now = unix_now();
        let mut saved = sh.switchers.lock_ok().clone();
        let before = saved.clone();
        // Inputs a channel uses (its input, or its backup); and those of channels on the
        // desk now (placed, by a route once or by hand: not for a switcher's output).
        let (used, on_desk): (Vec<usize>, Vec<u16>) = {
            let s = sh.said.settings();
            let inputs_of = |i: usize, c: &crate::desk::Channel| {
                [c.source.unwrap_or(i + 1), c.input_b]
                    .into_iter()
                    .filter(|&k| k > 0)
            };
            let chans = &s.channels;
            (
                chans
                    .iter()
                    .enumerate()
                    .flat_map(|(i, c)| inputs_of(i, c))
                    .collect(),
                chans
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.shown == Some(true))
                    .flat_map(|(i, c)| inputs_of(i, c))
                    .map(|k| (k - 1) as u16)
                    .collect(),
            )
        };
        for name in &here {
            let k = saved.outputs.entry(name.clone()).or_insert(Known {
                inputs: None,
                seen: 0,
                confirmed: false,
                takes_feed: false,
            });
            let new = k.seen == 0;
            k.seen = now;
            k.takes_feed = sources
                .iter()
                .any(|s| s.name == *name && s.offers(crate::switchers::FEED_ROLE));
            if new && saved.on {
                let taken: Vec<u16> = saved
                    .outputs
                    .values()
                    .filter_map(|k| k.inputs)
                    .flatten()
                    .chain(on_desk.iter().copied())
                    .collect();
                // It goes on no channel (§M.17): the channels on its two inputs, not
                // yet placed, are parked before its routes are made; the user brings
                // one on when wanted. (A channel's input is its own number unless
                // patched, and a channel is placed the first time its input is routed:
                // every switcher output went on two channels at 0 dB to main by
                // itself, and with the switcher taking the desk's mix the sound went
                // round, to +45 dBFS.)
                // (One routed to the desk already, its two sides, by routes kept from
                // before: those are its inputs. It took a second pair.)
                let side = |n: u16| routes.iter().find(|r| r.tx == *name && r.tx_ch == n);
                if let (Some(l), Some(r)) = (side(0), side(1)) {
                    let k = saved.outputs.get_mut(name).expect("just added");
                    k.inputs = Some([l.ch, r.ch]);
                    continue;
                }
                let pair = free_pair(&routes, rx.channels(), &taken);
                let parked = pair.map(|p| park_for(sh, p, name)).unwrap_or_default();
                match pair {
                    Some(pair) => match send_routes(sh, &routes_for(rx.name(), name, pair, true)) {
                        Ok(()) => {
                            let k = saved.outputs.get_mut(name).expect("just added");
                            k.inputs = Some(pair);
                        }
                        Err(e) => {
                            unpark(sh, &parked);
                            // Still new: tried again next round (it was
                            // left as if the user had taken it off, for good).
                            if let Some(k) = saved.outputs.get_mut(name) {
                                k.seen = 0;
                            }
                            idn_open_protocol::log::log(&format!("mixer: {name}: {e}"));
                        }
                    },
                    None => idn_open_protocol::log::log(&format!(
                        "mixer: {name}: no two desk inputs free"
                    )),
                }
            }
        }
        let mut give_back = Vec::new();
        for (name, k) in saved.outputs.iter_mut() {
            let Some(pair) = k.inputs else {
                continue;
            };
            let placed = in_place(&routes, name, pair);
            if placed {
                k.confirmed = true;
            } else if k.confirmed {
                // The user (or the matrix) took it off: it stays off.
                k.inputs = None;
                k.confirmed = false;
                continue;
            }
            let in_use = pair.iter().any(|&c| used.contains(&(c as usize + 1)));
            if !here.contains(name) && now.saturating_sub(k.seen) > GONE_SECS && !in_use {
                give_back.push((name.clone(), pair));
            }
        }
        for (name, pair) in give_back {
            if send_routes(sh, &routes_for(rx.name(), &name, pair, false)).is_ok() {
                saved.outputs.remove(&name);
            }
        }
        if saved != before {
            // Kept apart from `seen` alone changing (once every 2 s).
            let worth = saved.outputs.len() != before.outputs.len()
                || saved.outputs.iter().any(|(n, k)| {
                    before
                        .outputs
                        .get(n)
                        .is_none_or(|b| (b.inputs, b.confirmed) != (k.inputs, k.confirmed))
                });
            {
                // (The channels parked meanwhile are noted there, not in this copy.)
                let mut now = sh.switchers.lock_ok();
                saved.parked = std::mem::take(&mut now.parked);
                *now = saved;
            }
            if worth {
                save_switchers(sh);
                sh.version.bump();
            }
        }
    }
}

/// The site's transmitters' origins (§A.16) by name, as the Node last said: asked again
/// every 5 s while the desk has routes (none without a Node or outside a site).
pub(super) fn site_origins(sh: &Shared, want: bool) -> super::SiteOrigins {
    let mut g = sh.site_origins.lock_ok();
    if want
        && g.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        && let Some(node) = late_node::node(sh)
    {
        g.0 = Some(std::time::Instant::now());
        if let Ok(r) = node.request(idn_open_protocol::xml::Element::new("site_transmitters")) {
            g.1 = r
                .children_named("tx")
                .filter_map(|t| {
                    let o = idn_open_protocol::node::routing::AudioOrigin::from_element(t)?;
                    Some((
                        t.attr("name")?.to_owned(),
                        (t.attr("machine").unwrap_or("").to_owned(), o),
                    ))
                })
                .collect();
        }
    }
    g.1.clone()
}

/// A transmitter's channel `ch` (from 0) as an origin: its label there, `DEVICE/CHANNEL`
/// split where the origin names no device of its own (a pool, a network device's).
pub(super) fn origin_of(
    o: &idn_open_protocol::node::routing::AudioOrigin,
    ch: usize,
) -> Option<state::InputOrigin> {
    let label = o.channels.get(ch).map(String::as_str).unwrap_or("");
    if o.device.is_empty() {
        let (device, channel) = label.split_once('/')?;
        return Some(state::InputOrigin {
            kind: o.kind.clone(),
            device: device.to_owned(),
            channel: channel.to_owned(),
        });
    }
    Some(state::InputOrigin {
        kind: o.kind.clone(),
        device: o.device.clone(),
        channel: label.to_owned(),
    })
}

/// The network-audio device's receive channels' subscriptions `(device, channel)` (R.33),
/// from the `device.json` idn-aoip keeps beside its rings: read again when it changes.
pub(super) fn ring_subscriptions(sh: &Shared) -> super::RingSubs {
    let Some(c) = sh.cfg.network_audio.as_ref() else {
        return Vec::new();
    };
    let file = idn_common::paths::program_dir("aoip")
        .join(&c.device)
        .join("device.json");
    let at = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
    let mut g = sh.ring_subs.lock_ok();
    if at != g.0 {
        g.0 = at;
        g.1 = std::fs::read(&file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .map(|v| ring_subs_of(&v))
            .unwrap_or_default();
    }
    g.1.clone()
}

/// `device.json`'s `rx[].from` as `(device, channel)`.
pub(super) fn ring_subs_of(v: &Value) -> Vec<Option<(String, String)>> {
    v["rx"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            let f = &c["from"];
            Some((
                f["device"].as_str()?.to_owned(),
                f["channel"].as_str()?.to_owned(),
            ))
        })
        .collect()
}
