//! The console's background work: switchers and their outputs watched, routes and
//! feeds sent, plugins watched and synced, state saved, the engine's run loop.

use super::*;

/// Audio follows video (§M.12): while it is on, a metadata-only connection to the
/// switcher's program source; its tally messages tell the desk what is on air. Not heard
/// from for 6 s (or off): the desk is told nothing is known, and following channels stay
/// up.
pub(super) fn watch_switcher(sh: &Arc<Shared>) {
    use idn_open_protocol::input::{Input, InputConfig, InputEvent};
    let mut current: Option<(String, Input)> = None;
    let mut heard: Option<Instant> = None;
    let forget = |sh: &Shared| {
        sh.desk.lock_ok().set_on_air(None);
        let mut st = sh.afv.lock_ok();
        if st.connected {
            *st = AfvStatus::default();
        }
    };
    while !sh.stop.load(Ordering::Relaxed) {
        let afv = sh.desk.lock_ok().settings().afv.clone();
        let want = (afv.on && !afv.switcher.is_empty()).then_some(afv.switcher);
        if current.as_ref().map(|(n, _)| n) != want.as_ref() {
            current = None;
            heard = None;
            forget(sh);
            if let Some(name) = want {
                let cfg = InputConfig {
                    receiver_name: sh.cfg.name.clone(),
                    secure: sh.cfg.secure.clone(),
                    discovery_server: sh.cfg.discovery_server.clone(),
                    receive_video: false,
                    audio_channels: Some(Vec::new()),
                    kind: Some(idn_open_protocol::node::routing::ReceiverKind::Desk),
                    ..InputConfig::new(&name)
                };
                match Input::open(cfg) {
                    Ok(i) => current = Some((name, i)),
                    Err(e) => {
                        idn_open_protocol::log::log(&format!(
                            "mixer: audio follows video: {name}: {e}"
                        ));
                        std::thread::sleep(Duration::from_secs(2));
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
                    sh.desk
                        .lock_ok()
                        .set_on_air(Some(on_air.iter().cloned().collect()));
                    let now = AfvStatus {
                        connected: true,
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
const LISTING_SETTLE: Duration = Duration::from_secs(5);

/// How long a routed transmitter heard but not listed is held back from the desk: a
/// switcher's output started after the desk is heard before it is listed (mDNS asks
/// again every 5 s, the watcher looks every 2 s). One never listed (on another network,
/// routed through the site) goes on after this.
const UNLISTED_HOLD: Duration = Duration::from_secs(15);

/// Brings each switcher output on the network onto two desk inputs the first time it is
/// seen (§M.17); gives back the inputs of one gone for an hour that no channel uses; and
/// notices inputs the user took off (they stay off).
pub(super) fn watch_switcher_outputs(sh: &Arc<Shared>) {
    use crate::switchers::{GONE_SECS, Known, ROLE, free_pair, in_place, routes_for};
    let browser =
        idn_open_protocol::discovery::shared(idn_open_protocol::discovery::BrowserConfig {
            interface: None,
            discovery_server: sh.cfg.discovery_server.clone(),
        });
    let browser = match browser {
        Ok(b) => b,
        Err(e) => {
            idn_open_protocol::log::log(&format!("mixer: switchers' outputs: {e}"));
            // (Nothing to wait for: `update_routed` places routed channels, each once
            // heard for `UNLISTED_HOLD`.)
            *sh.listed.lock_ok() = Some(Default::default());
            return;
        }
    };
    let started = Instant::now();
    let mut next = started;
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
        if Instant::now() < next {
            continue;
        }
        next = Instant::now() + Duration::from_secs(2);
        let all = browser.sources();
        // Every source's name, for a lost route's cause (§M.27), and for which routes are
        // from a switcher: once the network has been browsed for a while (before, the
        // routed channels wait).
        if started.elapsed() >= LISTING_SETTLE {
            *sh.listed.lock_ok() = Some(all.iter().map(|s| s.name.clone()).collect());
        }
        let sources: Vec<idn_open_protocol::discovery::Source> = all
            .into_iter()
            .filter(|s| s.offers(ROLE.split('/').next().unwrap_or(ROLE)))
            .collect();
        let here: std::collections::BTreeSet<String> =
            sources.iter().map(|s| s.name.clone()).collect();
        // The feeds (§M.18), to every switcher listening, each time round.
        send_feeds(sh);
        *sh.switchers_here.lock_ok() = here.clone();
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
            let d = sh.desk.lock_ok();
            let inputs_of = |i: usize, c: &crate::desk::Channel| {
                [c.source.unwrap_or(i + 1), c.input_b]
                    .into_iter()
                    .filter(|&k| k > 0)
            };
            let chans = &d.settings().channels;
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
                // round, to +45 dBFS; a lab round.)
                // (One routed to the desk already, its two sides, by routes kept from
                // before: those are its inputs. It took a second pair; lab round
                // 2026-12.)
                let side = |n: u16| routes.iter().find(|r| r.tx == *name && r.tx_ch == n);
                if let (Some(l), Some(r)) = (side(0), side(1)) {
                    let k = saved.outputs.get_mut(name).expect("just added");
                    k.inputs = Some([l.ch, r.ch]);
                    continue;
                }
                let pair = free_pair(&routes, rx.channels(), &taken);
                let parked = pair.map(|p| park_for(sh, p)).unwrap_or_default();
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
            *sh.switchers.lock_ok() = saved;
            if worth {
                save_switchers(sh);
                sh.version.bump();
            }
        }
    }
}

/// The site's transmitters' origins (§A.16) by name, as the Node last said: asked again
/// every 5 s while the desk has routes (none without a Node or outside a site).
fn site_origins(sh: &Shared, want: bool) -> super::SiteOrigins {
    let mut g = sh.site_origins.lock_ok();
    if want
        && g.0.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
        && let Some(node) = &sh.cfg.node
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
fn origin_of(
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
fn ring_subscriptions(sh: &Shared) -> super::RingSubs {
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
fn ring_subs_of(v: &Value) -> Vec<Option<(String, String)>> {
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

/// Talkers not said again for this long are forgotten (§M.28.3): a transmitter repeats
/// them every 2 s (voice-out), so a program that ended without its last `<idn_talkers/>`
/// (killed, crashed) leaves no names behind for longer than this.
pub(super) const TALKERS_FORGET: Duration = Duration::from_secs(5);

/// Names in one `<idn_talkers>` element at most, and characters in one name: what an
/// input's name can show.
const MAX_TALKERS: usize = 32;
const MAX_TALKER_NAME: usize = 64;
/// The longest talker id kept, in characters: a longer one is taken as none (an id cut
/// short would be another's).
const MAX_TALKER_ID: usize = 256;

/// Who is talking, from a transmitter's metadata: each talker in its `<idn_talkers>`
/// element (`<idn_talkers><talker name="Alice" id="alice"/>…</idn_talkers>`; empty:
/// nobody), in order, as (name, lasting id): blank names left out, `id` optional (an
/// older sender gives none; blank or too long: none). `None`: the metadata says nothing
/// about talkers.
pub(super) fn talkers_of(xml: &str) -> Option<Vec<(String, Option<String>)>> {
    if !xml.contains("idn_talkers") {
        return None;
    }
    let all = idn_open_protocol::xml::parse_fragment(xml)?;
    let e = all.iter().find_map(|e| {
        if e.name == "idn_talkers" {
            Some(e)
        } else {
            e.child("idn_talkers")
        }
    })?;
    Some(
        e.children_named("talker")
            .filter_map(|t| {
                let name = t.attr("name")?.trim();
                let id = t
                    .attr("id")
                    .map(str::trim)
                    .filter(|i| !i.is_empty() && i.chars().count() <= MAX_TALKER_ID);
                (!name.is_empty()).then_some((name, id))
            })
            .take(MAX_TALKERS)
            .map(|(n, id)| {
                (
                    n.chars().take(MAX_TALKER_NAME).collect(),
                    id.map(str::to_owned),
                )
            })
            .collect(),
    )
}

/// A transmitter's metadata: its talkers, when it names them, kept (and kept from being
/// forgotten: each element counts, changed or not).
pub(super) fn note_talkers(talkers: &Mutex<super::Talkers>, tx: &str, xml: &str) {
    if let Some(who) = talkers_of(xml) {
        talkers
            .lock_ok()
            .insert(tx.to_owned(), (who, Instant::now()));
    }
}

/// The channels on desk inputs `pair` (from 0; their input or their backup) that are
/// not yet placed: parked, as by the user. Gives which (from 0).
fn park_for(sh: &Shared, pair: [u16; 2]) -> Vec<usize> {
    let mut parked = Vec::new();
    let _ = change_settings(sh, false, |s| {
        parked = to_park(
            &s.channels
                .iter()
                .map(|c| (c.source, c.input_b, c.shown))
                .collect::<Vec<_>>(),
            pair,
        );
        for &i in &parked {
            s.channels[i].shown = Some(false);
        }
        Ok(())
    });
    parked
}

/// [`park_for`]'s channels: of `(input patch, backup input, shown)` each, those not yet
/// placed whose input or backup is one of `pair` (desk inputs from 0).
fn to_park(channels: &[(Option<usize>, usize, Option<bool>)], pair: [u16; 2]) -> Vec<usize> {
    channels
        .iter()
        .enumerate()
        .filter(|(i, (source, b, shown))| {
            shown.is_none()
                && [source.unwrap_or(i + 1), *b]
                    .iter()
                    .any(|&k| k > 0 && pair.contains(&((k - 1) as u16)))
        })
        .map(|(i, _)| i)
        .collect()
}

/// [`park_for`] undone (the routes weren't made): those channels wait again, unplaced.
fn unpark(sh: &Shared, parked: &[usize]) {
    if parked.is_empty() {
        return;
    }
    let _ = change_settings(sh, false, |s| {
        for &i in parked {
            if let Some(c) = s.channels.get_mut(i).filter(|c| c.shown == Some(false)) {
                c.shown = None;
            }
        }
        Ok(())
    });
}

/// Tells the desk which of its inputs something is routed to (the routing matrix's
/// routes to the desk, and a sound card's inputs); channels on the others are parked.
pub(super) fn update_routed(sh: &Shared) {
    let rx = sh.receiver.lock_ok().clone();
    let card = sh.cfg.card_in.as_ref();
    let inputs = sh.desk.lock_ok().io().0;
    // Without a Node or a card every input counts as routed (the desk's own default).
    // (A network-audio device used directly, R.33: its channels count as a card's do,
    // once it is there.)
    let net = sh.cfg.network_audio.as_ref().map(|c| {
        let n = sh.net_audio.lock_ok().map_or(0, |s| s.inputs());
        (c.first, n)
    });
    #[cfg(test)]
    let given = sh.test_routes.lock_ok().clone();
    #[cfg(not(test))]
    let given: Option<Vec<idn_open_protocol::node::routing::Route>> = None;
    let have_routing = rx.is_some() || given.is_some() || card.is_some() || net.is_some();
    let routes = given
        .or_else(|| rx.as_ref().map(|rx| rx.routes()))
        .unwrap_or_default();
    let mut names = vec![String::new(); inputs];
    // Each input's source, typed (§M.28.3): filled beside its name.
    let mut sources: Vec<state::InputSource> = (0..inputs)
        .map(|k| state::InputSource {
            input: k + 1,
            ..Default::default()
        })
        .collect();
    let origins = site_origins(sh, !routes.is_empty());
    let subs = net.map(|_| ring_subscriptions(sh)).unwrap_or_default();
    let mut live = vec![false; inputs];
    let switchers = sh.switchers.lock_ok().outputs.clone();
    // The inputs a switcher's output is routed to (one known, or on the network now).
    let mut from_switcher = vec![false; inputs];
    let switchers_here = sh.switchers_here.lock_ok().clone();
    // Over the Node, until the network's sources have been listed once: which routes
    // are from a switcher isn't known yet, and none is placed.
    let listed = sh.listed.lock_ok().clone();
    let unlisted = rx.is_some() && listed.is_none();
    // The inputs whose transmitter is not listed yet: held back (not parked) and looked
    // at again each round; and since when each such transmitter has been heard.
    let mut waiting = vec![false; inputs];
    let held_since = std::mem::take(&mut *sh.unlisted_heard.lock_ok());
    let mut still_held: BTreeMap<String, Instant> = BTreeMap::new();
    // Who is talking on each transmitter that says (`<idn_talkers>`, §M.28.3).
    let talkers: BTreeMap<String, Vec<(String, Option<String>)>> = {
        let mut t = sh.talkers.lock_ok();
        t.retain(|_, (_, at)| at.elapsed() < TALKERS_FORGET);
        t.iter()
            .map(|(tx, (who, _))| (tx.clone(), who.clone()))
            .collect()
    };
    let routed = have_routing.then(|| {
        let heard = sh.heard.lock_ok();
        let mut routed = vec![false; inputs];
        for r in &routes {
            let k = r.ch as usize;
            if k >= inputs {
                continue;
            }
            routed[k] = true;
            // (Names as the network takes them: whatever their case.)
            let switcher = switchers.keys().any(|n| n.eq_ignore_ascii_case(&r.tx))
                || switchers_here.iter().any(|n| n.eq_ignore_ascii_case(&r.tx));
            from_switcher[k] = unlisted || switcher;
            // Sound arrives: its transmitter was heard within the last 200 ms.
            live[k] = heard
                .get(&r.tx)
                .is_some_and(|t| t.elapsed() < Duration::from_millis(200));
            // A source by name not among those listed (only one by name is listed): it
            // may be a switcher's output not listed yet, so it waits, until listed or
            // heard for `UNLISTED_HOLD` (silent for 2 s: counted afresh).
            let not_listed = !switcher
                && r.tx.contains('(')
                && listed
                    .as_ref()
                    .is_some_and(|l| !l.iter().any(|n| n.eq_ignore_ascii_case(&r.tx)));
            if not_listed {
                let recent = heard
                    .get(&r.tx)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                let since = recent.then(|| {
                    let first = held_since.get(&r.tx).copied();
                    *still_held
                        .entry(r.tx.clone())
                        .or_insert_with(|| first.unwrap_or_else(Instant::now))
                });
                waiting[k] = since.is_none_or(|t| t.elapsed() < UNLISTED_HOLD);
            }
            // "HOST (Stage box)" channel 13 → "Stage box 13"; a switcher's output's
            // two sides L and R (§M.17).
            let short = crate::switchers::short_name(&r.tx);
            names[k] = match r.tx_ch {
                0 | 1 if switchers.keys().any(|n| n.eq_ignore_ascii_case(&r.tx)) => {
                    format!("{short} {}", ["L", "R"][r.tx_ch as usize])
                }
                n => format!("{short} {}", u32::from(n) + 1),
            };
            // A Voice channel's sound (its program output): the input's name says who is
            // talking on it now ("Voice 1: Alice, Bob"), its usual name while nobody is.
            // Their names, and beside them their lasting ids (same order).
            let talking = talkers.get(&r.tx);
            let talker_names: Option<Vec<String>> =
                talking.map(|t| t.iter().map(|(n, _)| n.clone()).collect());
            if let Some(t) = talker_names.as_ref().filter(|t| !t.is_empty()) {
                names[k] = format!("{}: {}", names[k], t.join(", "));
            }
            let o = origins.get(&r.tx);
            sources[k] = state::InputSource {
                input: k + 1,
                kind: Some("idn".into()),
                label: String::new(),
                via: Some(r.tx.clone()),
                via_channel: Some(u32::from(r.tx_ch) + 1),
                machine: o.map(|(m, _)| m.clone()).filter(|m| !m.is_empty()),
                origin: o.and_then(|(_, o)| origin_of(o, r.tx_ch as usize)),
                talkers: talker_names,
                talkers_ids: talking.map(|t| t.iter().map(|(_, id)| id.clone()).collect()),
            };
        }
        if let Some(c) = card {
            let n = c.channels.map_or(inputs, usize::from);
            for k in (c.first..inputs).take(n) {
                routed[k] = true;
                live[k] = true;
                names[k] = format!("Card {}", k - c.first + 1);
                let device = c.device.clone().unwrap_or_else(|| "default".into());
                let n = (k - c.first + 1) as u32;
                sources[k] = state::InputSource {
                    input: k + 1,
                    kind: Some("card".into()),
                    label: String::new(),
                    via: Some(device.clone()),
                    via_channel: Some(n),
                    machine: None,
                    origin: Some(state::InputOrigin {
                        kind: "sound_card".into(),
                        device,
                        channel: format!("In {n}"),
                    }),
                    talkers: None,
                    talkers_ids: None,
                };
            }
        }
        if let Some((first, n)) = net {
            for k in (first..inputs).take(n) {
                routed[k] = true;
                live[k] = true;
                names[k] = format!("Net {}", k - first + 1);
                let j = k - first;
                sources[k] = state::InputSource {
                    input: k + 1,
                    kind: Some("net".into()),
                    label: String::new(),
                    via: sh.cfg.network_audio.as_ref().map(|c| c.device.clone()),
                    via_channel: Some(j as u32 + 1),
                    machine: None,
                    // What its receive channel subscribes to on the network.
                    origin: subs.get(j).cloned().flatten().map(|(device, channel)| {
                        state::InputOrigin {
                            kind: "network_device".into(),
                            device,
                            channel,
                        }
                    }),
                    talkers: None,
                    talkers_ids: None,
                };
            }
        }
        routed
    });
    *sh.unlisted_heard.lock_ok() = still_held;
    for (s, n) in sources.iter_mut().zip(&names) {
        s.label = n.clone();
    }
    // A name or source that changed (someone started or stopped talking on a Voice
    // channel, a route came or went): a new state version.
    let renamed = {
        let mut old_sources = sh.input_sources.lock_ok();
        let mut old_names = sh.input_names.lock_ok();
        let renamed = *old_sources != sources || *old_names != names;
        *old_sources = sources;
        *old_names = names;
        renamed
    };
    let mut d = sh.desk.lock_ok();
    let n = d.settings().channels.len();
    let before: Vec<bool> = (0..n).map(|i| d.active(i)).collect();
    let shown_before: Vec<Option<bool>> = d.settings().channels.iter().map(|c| c.shown).collect();
    if let Some(routed) = routed {
        d.set_routed(routed);
        d.set_live(live);
    }
    // Manual parking (the default): a channel not yet placed stays
    // parked until the first time its input is routed (or it is added by hand), then goes
    // on the desk for good: a route taken away later never parks it, only the user does.
    // (Placed once at the desk's start, every channel without a route then parked for
    // good, so routing one later never brought it on.)
    //
    // A switcher's output goes on no channel by itself (§M.17), a route kept from
    // before as one the desk makes: the channels on its inputs, not yet placed, are
    // parked instead, as by the user, who brings one on when wanted. (A desk started
    // anew with the Node's routes kept: its channels went on at 0 dB to main, and with
    // the switcher taking the desk's mix the sound went round, to +45 dBFS; lab round
    // 2026-12.) Until the network's sources are listed, they wait.
    let park: Vec<usize> = if unlisted {
        Vec::new()
    } else {
        let pairs: Vec<(Option<usize>, usize, Option<bool>)> = d
            .settings()
            .channels
            .iter()
            .map(|c| (c.source, c.input_b, c.shown))
            .collect();
        from_switcher
            .iter()
            .enumerate()
            .filter(|(_, f)| **f)
            .flat_map(|(k, _)| to_park(&pairs, [k as u16, k as u16]))
            .collect()
    };
    let active_now: Vec<bool> = (0..n).map(|i| d.active(i)).collect();
    let mut shown_now = shown_before.clone();
    for (i, c) in d.settings().channels.iter().enumerate() {
        // (Held back from placing: parked below, or waiting for the list or for its
        // transmitter to be listed.)
        let inputs_of = [c.source.unwrap_or(i + 1), c.input_b];
        let held = inputs_of.iter().any(|&k| {
            k > 0
                && (from_switcher.get(k - 1).copied().unwrap_or(false)
                    || waiting.get(k - 1).copied().unwrap_or(false))
        });
        if held && shown_now[i].is_none() {
            shown_now[i] = Some(false);
        }
    }
    if !park.is_empty() {
        drop(d);
        let _ = change_settings(sh, false, |s| {
            for &i in &park {
                if let Some(c) = s.channels.get_mut(i).filter(|c| c.shown.is_none()) {
                    c.shown = Some(false);
                }
            }
            Ok(())
        });
        d = sh.desk.lock_ok();
    }
    let place = to_place(d.settings().auto_park, &shown_now, &active_now);
    if let Some(now) = place {
        // As every change: the desk let go while the settings are made.
        drop(d);
        let _ = change_settings(sh, false, |s| {
            for (c, on) in s.channels.iter_mut().zip(now) {
                if on {
                    c.shown.get_or_insert(true);
                }
            }
            Ok(())
        });
        d = sh.desk.lock_ok();
    }
    let after: Vec<bool> = (0..n).map(|i| d.active(i)).collect();
    let shown_after: Vec<Option<bool>> = d.settings().channels.iter().map(|c| c.shown).collect();
    drop(d);
    if renamed || before != after || shown_before != shown_after {
        sh.version.bump();
    }
}

/// Manual parking: the channels to put on the desk now: not yet placed (`shown` unset)
/// and routed now. `None`: none (or automatic parking, where routing decides each time).
fn to_place(auto_park: bool, shown: &[Option<bool>], active: &[bool]) -> Option<Vec<bool>> {
    if auto_park {
        return None;
    }
    let now: Vec<bool> = shown
        .iter()
        .zip(active)
        .map(|(s, &a)| s.is_none() && a)
        .collect();
    now.iter().any(|&b| b).then_some(now)
}

/// Watches the plugin host: started again when it stops (the strips pass on dry
/// meanwhile, and their plugins come back with their last state); plugins' states read
/// about once a second while they change.
pub(super) fn watch_plugins(sh: &Arc<Shared>) {
    let mut tick = 0u64;
    let mut last_restart: Option<Instant> = None;
    // The wait before the next start of the plugin host, growing while it keeps stopping
    // (a plugin that crashes as it loads); back to the first once it runs for a minute.
    let mut restarts =
        idn_common::backoff::Backoff::new(Duration::from_secs(5), Duration::from_secs(60));
    let mut restart_wait = Duration::ZERO;
    // A rate to run at already said in the log (run by hand: said once).
    let mut rate_said = 0u32;
    let mut saved = SavedDesk {
        bytes: sh
            .cfg
            .state_dir
            .as_ref()
            .and_then(|d| std::fs::read(d.join(DESK_FILE)).ok())
            .unwrap_or_default(),
        from: None,
    };
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        tick += 1;
        // A chain stuck for 10 s: set aside, the host started again without it.
        if let Some(chain) = sh.plugins.stuck_too_long() {
            // (The host let go of with the desk let go: its last drop stops its process.)
            let old = sh.desk.lock_ok().set_plugins(None, BTreeMap::new());
            drop(old);
            idn_open_protocol::log::log(&format!(
                "mixer: {} stopped answering for 10 s: set aside, the plugin host started again",
                crate::plugins::strip_name(chain)
            ));
            sh.plugins.set_aside(chain);
            sync_plugins(sh, false);
            continue;
        }
        if sh.plugins.stopped() {
            let old = sh.desk.lock_ok().set_plugins(None, BTreeMap::new());
            drop(old);
            // Not more than once in 5 s, then 10, 20 … up to a minute (a plugin that
            // crashes as it loads). The rest of the round runs meanwhile: routing, saving,
            // the failure watch (all waited out the wait).
            if !last_restart.is_some_and(|t| t.elapsed() < restart_wait) {
                idn_open_protocol::log::log("mixer: the plugin host stopped; starting it again");
                last_restart = Some(Instant::now());
                restart_wait = restarts.next();
                sync_plugins(sh, false);
            }
        } else if restarts.current().is_some()
            && last_restart.is_some_and(|t| t.elapsed() >= Duration::from_secs(60))
        {
            restarts.reset();
        }
        if tick.is_multiple_of(4) {
            // The failure watch (§M.27), each second.
            super::problems::watch(sh);
            store_states(sh, false);
            save_desk(sh, &mut saved);
            rate_moved(sh, &mut saved, &mut rate_said);
            // (A lost output card is opened again in place, as the input is: card.rs.)
            // `restart` (§M.28): saved, then started again at once by the supervisor (a
            // recording started since: once it ends).
            if sh.restart_wanted.load(Ordering::SeqCst) {
                let _no_start = super::recording::STARTING.lock_ok();
                if sh.recorder.lock_ok().is_none() && sh.recording_busy.load(Ordering::SeqCst) == 0
                {
                    idn_open_protocol::log::log("mixer: restart asked for: starting again");
                    store_states(sh, true);
                    save_desk(sh, &mut saved);
                    std::process::exit(idn_common::supervisor::AGAIN_NOW);
                }
            }
        }
        // Plugins whose latency became known (or changed) once running: the strips line
        // up again.
        if sh.plugins.poll_latency() {
            let chains = sh.plugins.chains();
            idn_open_protocol::log::log(&format!("mixer: plugin latency now {chains:?}"));
            sh.desk.lock_ok().set_chains(chains);
        }
        update_routed(sh);
    }
    // Stopping: the last changes kept.
    store_states(sh, true);
    save_desk(sh, &mut saved);
}

/// Sends route changes for the desk's receiver to this machine's Node.
pub(super) fn send_routes(
    sh: &Shared,
    changes: &[idn_open_protocol::node::routing::RouteChange],
) -> Result<(), String> {
    let node = sh.cfg.node.as_ref().ok_or("no IDN Node")?;
    for c in changes {
        let reply = node.request(c.to_element()).map_err(|e| e.to_string())?;
        if reply.name == "error" {
            return Err(reply
                .attr("text")
                .or(reply.attr("code"))
                .unwrap_or("refused")
                .to_owned());
        }
    }
    Ok(())
}

/// Sends the desk's feeds on its output (§M.18): each switcher output with a bus, the
/// desk channels that carry it.
pub(super) fn send_feeds(sh: &Shared) {
    let feeds = sh.switchers.lock_ok().feeds.clone();
    let s = sh.desk.lock_ok().settings_arc();
    let list: Vec<(String, [usize; 2])> = feeds
        .iter()
        .filter_map(|(name, bus)| Some((name.clone(), feed_outputs(&s, bus)?)))
        .collect();
    let _ = sh.out.send_metadata(&crate::switchers::feeds_xml(&list));
}

/// The desk outputs (from 0) carrying a feed's bus, left and right, if the output patch
/// has them.
pub(super) fn feed_outputs(s: &Settings, bus: &str) -> Option<[usize; 2]> {
    let j = crate::switchers::bus_pair(bus)?;
    let at = |k: usize| s.outputs.iter().position(|o| *o == format!("bus:{k}"));
    Some([at(j)?, at(j + 1)?])
}

/// The rate the desk is to run at now (§N.40): asked for at its start, else its own,
/// else the machine's (from its start's command, else as the Node says now).
fn rate_wanted(sh: &Shared) -> u32 {
    let valid = |r: &u32| idn_open_protocol::node::rate::valid(*r);
    sh.cfg
        .rate
        .filter(valid)
        .or(sh.desk.lock_ok().settings().rate.filter(valid))
        .or(sh.cfg.machine_rate.filter(valid))
        .unwrap_or_else(idn_open_protocol::node::rate::machine)
}

/// A rate other than the one it runs at: under the Node's supervisor (`IDN_SUPERVISED`)
/// the desk is saved and the program ends with `AGAIN_NOW`, which the supervisor starts
/// again at once (a second of silence); run by hand, it says so once. Not while it records
/// (the recording's last two seconds were cut): it waits.
fn rate_moved(sh: &Shared, saved: &mut SavedDesk, said: &mut u32) {
    let want = rate_wanted(sh);
    if want == sh.rate || *said == want {
        return;
    }
    // Not while it records: it starts again once the recording ends. No recording starts
    // from the check to the exit.
    let _no_start = super::recording::STARTING.lock_ok();
    if sh.recorder.lock_ok().is_some()
        || sh.recording_busy.load(std::sync::atomic::Ordering::SeqCst) > 0
    {
        return;
    }
    if idn_common::switches::on("IDN_SUPERVISED") {
        idn_open_protocol::log::log(&format!(
            "mixer: the desk's rate is now {}: starting again",
            idn_open_protocol::node::rate::label(want)
        ));
        store_states(sh, true);
        save_desk(sh, saved);
        std::process::exit(idn_common::supervisor::AGAIN_NOW);
    }
    *said = want;
    idn_open_protocol::log::log(&format!(
        "mixer: the desk's rate is set to {}: start the desk again to use it",
        idn_open_protocol::node::rate::label(want)
    ));
}

/// The desk's settings as last written: their bytes, and the settings they were made
/// from (settings are only ever swapped whole, never changed in place, so the same `Arc`
/// means the same settings).
#[derive(Default)]
pub(super) struct SavedDesk {
    pub(super) bytes: Vec<u8>,
    pub(super) from: Option<Arc<Settings>>,
}

/// Writes the desk's settings (with the plugins' states) if they changed since `last`.
pub(super) fn save_desk(sh: &Shared, last: &mut SavedDesk) {
    let Some(dir) = &sh.cfg.state_dir else {
        return;
    };
    // Whole or not at all, one writer at a time (the watcher and the stop hook), the
    // settings read inside it: read before, an older one could be written last (wide
    // run 2026-12-03).
    static SAVING: Mutex<()> = Mutex::new(());
    let _one = SAVING.lock_ok();
    let s = sh.desk.lock_ok().settings_arc();
    // The same settings as last written: nothing to serialise (this runs each second).
    if last.from.as_ref().is_some_and(|f| Arc::ptr_eq(f, &s)) {
        return;
    }
    // Serialised with the desk let go (it took the clock's lock with it).
    let Ok(b) = serde_json::to_vec(&*s) else {
        return;
    };
    if b == last.bytes {
        last.from = Some(s);
        return;
    }
    let ok = idn_common::fsutil::write_atomic(&dir.join(DESK_FILE), &b);
    match ok {
        Ok(()) => {
            last.bytes = b;
            last.from = Some(s);
        }
        Err(e) => idn_open_protocol::log::log(&format!("mixer: can't save the desk: {e}")),
    }
}

pub(super) fn save_switchers(sh: &Shared) {
    let Some(dir) = &sh.cfg.state_dir else {
        return;
    };
    // One writer at a time, the list read inside it, as `save_desk` (a
    // list read before another's save could be written after it).
    static SAVING: Mutex<()> = Mutex::new(());
    let _one = SAVING.lock_ok();
    let body = serde_json::to_vec_pretty(&*sh.switchers.lock_ok()).unwrap_or_default();
    // (Whole or not at all: a cut-off file lost every switcher.)
    let _ = std::fs::create_dir_all(dir)
        .and_then(|()| idn_common::fsutil::write_atomic(&dir.join(SWITCHERS_FILE), &body));
}

/// Plugins' states read into the settings (those changed, or all), without a new version
/// (nothing the panel shows changed).
pub(super) fn store_states(sh: &Shared, all: bool) {
    let states = sh.plugins.refresh(all);
    if !states.is_empty() {
        let mut stored = Vec::new();
        let _ = change_settings(sh, false, |s| {
            stored = plugins::store_states(s, &states);
            Ok(())
        });
        sh.plugins.committed(&stored);
    }
}

/// Brings the plugin host's chains in line with the settings, and tells the desk.
/// `recall`: after a whole-desk load (its plugin states loaded over ones just read).
pub(super) fn sync_plugins(sh: &Shared, recall: bool) {
    let _turn = sh.syncing.lock_ok();
    let s = sh.desk.lock_ok().settings_arc();
    let (io, chains) = sh.plugins.apply(&s, recall);
    // (The host before dropped with the desk let go: its last drop stops its process.)
    let old = sh.desk.lock_ok().set_plugins(io, chains);
    drop(old);
}

/// Changes the desk's settings: `f` on a copy, normalised, then swapped in. Only the swap
/// holds the desk, which the clock thread takes every block; the clone, the change, the
/// normalising and freeing the old settings are done with it let go. (The plugins' saved
/// states, hundreds of kB, are shared between the copies, not copied.)
/// Changes take turns on `editing`, so none is lost to another made at the same time.
pub(super) fn change_settings(
    sh: &Shared,
    slow: bool,
    f: impl FnOnce(&mut Settings) -> Result<(), String>,
) -> Result<(), String> {
    let _turn = sh.editing.lock_ok();
    let (now, (n, outputs)) = {
        let d = sh.desk.lock_ok();
        (d.settings_arc(), d.shape())
    };
    let mut s = (*now).clone();
    f(&mut s)?;
    let s = s.normalised(n, outputs);
    let iem_meter_hz = s.iem_meter_hz;
    // The suppressors it turns on made first, the desk let go; the effect units of
    // a new kind, the output patch and the IEM lanes too. What they replace is
    // freed below, the desk let go.
    let (nr, fx) = {
        let d = sh.desk.lock_ok();
        (d.denoisers_needed(&s), d.fx_needed(&s))
    };
    let made = crate::desk::Prepared::make(&s, outputs, sh.rate, nr, fx);
    let old = sh.desk.lock_ok().set_normalised_with(s, slow, made);
    // To the mix moves' writer while it records (§M.35).
    super::moves::changed(sh, &now);
    // Mirrored in this edit's turn: two edits racing can't leave it the older one's.
    sh.iem_meter_hz.store(iem_meter_hz, Ordering::Relaxed);
    drop(old);
    drop(now);
    Ok(())
}

/// How late the clock's blocks start, the worst over the last 10 s (µs), in atomics: the
/// clock thread writes it and the status reads it with no lock between them.
#[derive(Default)]
pub(super) struct WorstLate {
    /// The worst over the 10 s just ended, and over the 10 s running.
    ended: AtomicU64,
    running: AtomicU64,
}

impl WorstLate {
    /// A block that started `late_us` late; `new_window`: the 10 s running ended before
    /// it (the worst so far becomes the one just ended).
    pub(super) fn note(&self, late_us: u64, new_window: bool) {
        if new_window {
            // (The ended one first: a reader in between sees the old worst twice, never
            // none.)
            self.ended
                .store(self.running.load(Ordering::Relaxed), Ordering::Relaxed);
            self.running.store(0, Ordering::Relaxed);
        }
        self.running.fetch_max(late_us, Ordering::Relaxed);
    }

    /// The worst over the last 10 to 20 s, µs.
    pub(super) fn worst(&self) -> u64 {
        self.ended
            .load(Ordering::Relaxed)
            .max(self.running.load(Ordering::Relaxed))
    }
}

/// The 2 ms clock: take a block from the inputs, run the desk, send the buses.
pub(super) fn run(sh: &Arc<Shared>, input: &Mixer) {
    idn_common::rt::flush_denormals();
    let n = input.channels() as usize;
    let outputs = sh.desk.lock_ok().io().1;
    // Samples a block (32 to 256) and the rate, as the desk was made.
    let bs = sh.desk.lock_ok().block();
    let hz = sh.rate;
    let period = Duration::from_micros(bs as u64 * 1_000_000 / u64::from(hz));
    // When each block is due: its card, else site time, else its own timer (R.26); a
    // transmitter it receives when the engineer chose one.
    let mut pacer = idn_open_protocol::audio::pace::Pacer::new(
        "mixer: the desk's",
        "card",
        bs as u32,
        hz,
        sh.card_time.lock_ok().clone(),
    );
    // What it follows from here (started again after a panic: what the run before
    // followed is no longer).
    *sh.clock_source.lock_ok() = (pacer.source_name(), pacer.ppm());
    // The IDN audio transmitter the pacer was handed to follow (the desk's `clock_device`
    // while its `clock` is "device").
    let mut clock_device: Option<String> = None;
    let (base, base_mono) = (Instant::now(), idn_open_protocol::ptp::mono_ns());
    let mut k: u64 = 0;
    // What it follows and the network-audio device's state, waiting to be handed to the
    // status: put there with `try_lock` each block until taken, so this thread never
    // waits on a lock a status reader holds.
    let (mut source_due, mut net_due) = (false, false);
    // When the 10 s of the worst late start began (`WorstLate`).
    let mut late_since = Instant::now();
    // The desk inputs kept live during a soundcheck, as last read: read again with
    // `try_lock` each block (held by a control thread, the copy before serves one block
    // more). Room for every input from the start: nothing allocated after.
    let mut live: Vec<bool> = sh.live.lock_ok().clone();
    live.reserve(sh.desk.lock_ok().io().0.max(n).saturating_sub(live.len()));
    // The track player's part of each block (§M.32), its lists made here.
    let mut player_feed = player::ClockFeed::new();
    // (Read once: a lookup in the environment every block or frame otherwise.)
    let crash_test = idn_common::switches::on("IDN_CLOCK_CRASH_TEST");
    // A network-audio device as the desk's sound card (R.33): its rings, block by block.
    let mut net = sh
        .cfg
        .network_audio
        .clone()
        .map(|c| crate::netaudio::NetAudio::new(c, bs, outputs, hz));
    let mut net_scratch = vec![0f32; bs];
    let mut planar = vec![vec![0f32; bs]; n];
    let mut out = vec![vec![0f32; bs]; outputs];
    // The IEM flow's buffer, kept when its thread was too far behind to take a block: the
    // next block's (it was freed here).
    let mut iem_kept: Option<Vec<Vec<f32>>> = None;
    // The outputs leave the clock thread: a block handed to the output thread, which feeds
    // the sound card and sends to the network, and hands back buffers for a block. The
    // block's buffers go on, shared, with the network sends (the desk's own output and
    // every endpoint: none copies a channel), and come back to `pool` when the last
    // receiver has sent them: the buffers handed back are those (shared sound buffers;
    // a block was allocated anew and copied for each endpoint).
    // Nothing is allocated here per block (67 allocations a block, and the card's
    // resampler, on this thread).
    // Blocks in hand: 10 ms or more of them at the desk's rate (4 of 128 and 15 of 32 at 48 kHz;
    // 480 was 5 ms at 96 kHz), whatever the block.
    let depth = ((hz as usize / 100) / bs).max(4);
    // (Each block with its stamp: the site time it was due, 100 ns.)
    let (to_out, from_clock) = std::sync::mpsc::sync_channel::<(Vec<Vec<f32>>, i64)>(2 * depth);
    let (to_clock, spare) = std::sync::mpsc::sync_channel::<Vec<Vec<f32>>>(2 * depth);
    for _ in 0..depth {
        let _ = to_clock.try_send(vec![vec![0f32; bs]; outputs]);
    }
    // (Room for the blocks in hand and those receivers still hold.)
    let pool = idn_open_protocol::api::SamplePool::new(4 * depth * outputs.max(1));
    // Joined when the clock stops, so the desk's output (in `Shared`) goes before the
    // publisher when the console drops.
    let out_thread = {
        let sh = sh.clone();
        std::thread::Builder::new()
            .name("idn-mixer-out".into())
            .spawn(move || {
                while let Ok((block, stamp)) = from_clock.recv() {
                    if let Some(card) = sh.card_out.lock_ok().as_ref() {
                        card.push_all(hz, &block);
                    }
                    let _ =
                        to_clock.try_send((0..block.len()).map(|_| pool.take_silent(bs)).collect());
                    let block: Vec<_> = block.into_iter().map(|c| pool.share(c)).collect();
                    // Cut by the site clock: the clock marks say so (§C.3).
                    let paced_by_site = sh.paced_by_site.load(Ordering::Relaxed);
                    sh.endpoints.send(&block, hz, paced_by_site, stamp);
                    // An offline desk has no output of its own on the network: its card,
                    // and the endpoints it was given, only (§M.33).
                    if sh.cfg.offline {
                        continue;
                    }
                    let _ = sh.out.send_audio(
                        AudioBlock::shared(hz, block),
                        AudioOptions {
                            paced_by_site,
                            // The moment the block was due, not the moment this thread
                            // got to send it: receivers playing by time measure against
                            // it (a lab round: stamped at the send, the clock
                            // thread's and this thread's late starts read as drift).
                            timestamp: Some(stamp),
                            ..AudioOptions::default()
                        },
                    );
                }
            })
            .ok()
    };
    // Blocks in a row that started a period or more late, and how many make 100 ms.
    let mut behind = 0u32;
    let behind_limit = (0.1 * hz as f32) as u32 / bs as u32;
    while !sh.stop.load(Ordering::Relaxed) {
        // In 64 bits: `period * k as u32` wrapped after 2³² blocks (99 days), and the
        // clock then skipped ahead for ever, the desk silent.
        let due_mono = pacer.due(k);
        // On site time: the inputs' lanes and the outputs' marks know (§C.3, §C.4).
        let on_site = pacer.source() == idn_open_protocol::audio::pace::Source::Site;
        sh.paced_by_site.store(on_site, Ordering::Relaxed);
        input.set_site_paced(on_site);
        // Its time stepped (site time set forward or back): blocks skipped for it weren't
        // the desk falling behind.
        let stepped = pacer.stepped();
        let due = base + Duration::from_nanos(due_mono.saturating_sub(base_mono).max(0) as u64);
        if k.is_multiple_of(500) {
            use idn_open_protocol::audio::pace::Source;
            let (prefer, device_changed) = {
                let d = sh.desk.lock_ok();
                let s = d.settings();
                let device = (s.clock == "device" && !s.clock_device.is_empty())
                    .then_some(s.clock_device.as_str());
                // (Copied only when it changes: nothing allocated on this thread otherwise.)
                let changed = device != clock_device.as_deref();
                if changed {
                    clock_device = device.map(str::to_owned);
                }
                let prefer = match s.clock.as_str() {
                    // An offline desk keeps no site's time: its card's, else its own.
                    _ if sh.cfg.offline && sh.cfg.card_out.is_some() => Some(Source::Reference),
                    _ if sh.cfg.offline => Some(Source::Own),
                    "card" => Some(Source::Reference),
                    "site" => Some(Source::Site),
                    "own" => Some(Source::Own),
                    "device" => Some(Source::Device),
                    _ => None,
                };
                (prefer, changed)
            };
            // The transmitter followed: its sound's arrivals as its clock (no reading
            // while the desk doesn't receive it).
            if device_changed {
                pacer.set_device(
                    clock_device
                        .as_ref()
                        .map(|name| (name.clone(), sh.arrivals.clock_of(name))),
                );
            }
            pacer.set_prefer(prefer);
            source_due = true;
            net_due = net.is_some();
        }
        if source_due && let Some(mut c) = sh.clock_source.try_lock_ok() {
            *c = (pacer.source_name(), pacer.ppm());
            source_due = false;
        }
        if net_due
            && let Some(n) = &net
            && let Some(mut g) = sh.net_audio.try_lock_ok()
        {
            *g = Some(n.snapshot());
            net_due = false;
        }
        let now = Instant::now();
        if let Some(d) = due.checked_duration_since(now) {
            if !idn_open_protocol::audio::pace::sleep_unless_stopped(d, &sh.stop) {
                break;
            }
        } else if sh.realtime.load(Ordering::Relaxed) {
            // Late: still blocking for a moment each block. Real-time through RealtimeKit,
            // the process may run 200 ms without blocking (RLIMIT_RTTIME), then the kernel
            // stops it.
            std::thread::sleep(Duration::from_micros(1));
        }
        if now
            .checked_duration_since(due)
            .is_some_and(|l| l > Duration::from_millis(50))
        {
            // Far behind (a stall): skip ahead rather than rush.
            let skip = ((now - due).as_nanos() / period.as_nanos()) as u64;
            if !stepped {
                sh.late.fetch_add(skip, Ordering::Relaxed);
            }
            k += skip;
            continue;
        }
        // An export has the desk (§M.33): its pass runs the blocks, not this clock.
        if sh.render.parks_clock() {
            sh.clock_beat.beat();
            // Silence goes out meanwhile, block by block: the card stays fed, and a
            // receiver of one of its endpoints doesn't count the source lost for the
            // length of the pass. (A spare block is silent; none spare: none sent.)
            if let Ok(silent) = spare.try_recv() {
                let stamp = idn_open_protocol::api::timestamp_at(due_mono);
                let _ = to_out.try_send((silent, stamp));
            }
            k += 1;
            continue;
        }
        let t0 = Instant::now();
        sh.clock_beat.beat();
        // For trying the restart (lab): one panic about 5 s in, with `IDN_CLOCK_CRASH_TEST`.
        if crash_test && k >= 5 * u64::from(hz) / bs as u64 && sh.clock_beat.restarts() == 0 {
            panic!("IDN_CLOCK_CRASH_TEST: the desk's clock stops, as asked");
        }
        // Real-time and its blocks' own work more than their period for 100 ms (the desk
        // can't keep up): back to normal priority, so the threads feeding it get their
        // turn. (Counted on the work, not on starting late: catching up after one stall
        // under 50 ms started every block late and dropped real-time for good.)
        if behind >= behind_limit && sh.realtime.swap(false, Ordering::Relaxed) {
            idn_common::rt::normal_this_thread();
            idn_open_protocol::log::log(
                "mixer: the desk can't keep up with its blocks; its clock back to normal priority",
            );
        }
        {
            let late = t0.saturating_duration_since(due).as_micros() as u64;
            let new_window = t0.saturating_duration_since(late_since) >= Duration::from_secs(10);
            if new_window {
                late_since = t0;
            }
            sh.start_late.note(late, new_window);
        }
        // Summed straight into the channels' buffers (not interleaved to be split).
        // (Taken at the block's due moment, as the lanes by time count it; and sent
        // stamped with it, below.)
        input.fill_planar_at(&mut planar, due_mono);
        let stamp = idn_open_protocol::api::timestamp_at(due_mono);
        // The network's block from the device's rings, onto its channels (and where this
        // block's outputs go, below).
        let net_tick = net.as_mut().and_then(|na| {
            let t = na.tick(idn_open_protocol::node::clock::site_now())?;
            na.read(&t, &mut planar, &mut net_scratch);
            Some(t)
        });
        // The track player's stems in place of their channels' inputs (§M.32).
        player_feed.run(sh, &mut planar);
        // Multitrack recording: the inputs as they came (§M.13), the player's stems
        // included, but not the channels for the musicians' ears only.
        if let Some(r) = sh.recorder.lock_ok().as_ref() {
            r.push_except(&planar, player_feed.quiet());
        }
        // Virtual soundcheck: the recording in place of its inputs (silent while paused),
        // but for the ones kept live.
        if let Some(sc) = sh.soundcheck.lock_ok().as_ref() {
            if let Some(l) = sh.live.try_lock_ok() {
                live.clone_from(&l);
            }
            let kept = |i: usize| live.get(i).copied().unwrap_or(false);
            match sc.next() {
                Some(block) => {
                    for (i, v) in &block {
                        if let Some(p) = planar.get_mut(*i).filter(|_| !kept(*i)) {
                            let k = p.len().min(v.len());
                            p[..k].copy_from_slice(&v[..k]);
                        }
                    }
                    // (Freed by the soundcheck's reader, not here.)
                    sc.done(block);
                }
                None => {
                    for &i in &sc.inputs {
                        if let Some(p) = planar.get_mut(i).filter(|_| !kept(i)) {
                            p.fill(0.0);
                        }
                    }
                }
            }
        }
        // The plugin host's results for the last block waited for with the desk let go
        //: a control thread can take the desk meanwhile, and the block waits
        // for the host alone, not for a control thread that waited for the host.
        let ask = sh.desk.lock_ok().plugin_ask();
        let fetched = ask.map(crate::desk::PluginAsk::wait);
        let mut d = sh.desk.lock_ok();
        let fetched = fetched.map(|(f, host)| {
            d.give_back(host);
            f
        });
        d.process_fetched(&planar, &mut out, fetched);
        // The IEM flow (§M.26): the marked channels before their faders, to its thread
        // (with a buffer it handed back, made ready there for the flow's channels: nothing
        // allocated here once running).
        if d.iem_len() > 0 {
            let mut buf = match iem_kept.take() {
                Some(b) => b,
                None => sh.iem.spare.lock_ok().try_recv().unwrap_or_default(),
            };
            let ids = d.iem_tap(&mut buf);
            drop(d);
            if let Err(e) = sh.iem.to_flow.try_send(iem_link::Block { ids, audio: buf }) {
                sh.iem.dropped.fetch_add(1, Ordering::Relaxed);
                // Its buffer kept for the next block, not freed here.
                use std::sync::mpsc::TrySendError;
                let (TrySendError::Full(b) | TrySendError::Disconnected(b)) = e;
                iem_kept = Some(b.audio);
            }
        } else {
            drop(d);
        }
        if let (Some(n), Some(t)) = (&mut net, &net_tick) {
            n.write(t, &out, idn_open_protocol::node::clock::site_now());
        }
        // (A spare block's buffers, else, rarely, new ones: the output thread behind.)
        let next = spare
            .try_recv()
            .unwrap_or_else(|_| vec![vec![0f32; bs]; out.len()]);
        let block = std::mem::replace(&mut out, next);
        if to_out.try_send((block, stamp)).is_err() {
            sh.out_dropped.fetch_add(1, Ordering::Relaxed);
        }
        let took = t0.elapsed();
        sh.block_us
            .store(took.as_micros() as u64, Ordering::Relaxed);
        // Over its time: the DSP over its budget (§M.27's `overloaded`).
        if took > period {
            sh.slow_blocks.fetch_add(1, Ordering::Relaxed);
        }
        behind = if took > period { behind + 1 } else { 0 };
        k += 1;
    }
    // The output thread ends once its channel closes, with the blocks in hand sent.
    drop(to_out);
    if let Some(t) = out_thread {
        let _ = t.join();
    }
}

#[cfg(test)]
mod late_tests {
    use super::WorstLate;

    /// The worst late start over the 10 s running and the 10 s before; the one before
    /// that forgotten.
    #[test]
    fn the_worst_late_start_over_two_windows() {
        let w = WorstLate::default();
        assert_eq!(w.worst(), 0);
        w.note(300, false);
        w.note(100, false);
        assert_eq!(w.worst(), 300);
        // A new 10 s: the 300 still counts, as the window just ended.
        w.note(50, true);
        assert_eq!(w.worst(), 300);
        w.note(80, false);
        // Another: the 300 is gone, the 80 is the ended window's.
        w.note(10, true);
        assert_eq!(w.worst(), 80);
        w.note(900, false);
        assert_eq!(w.worst(), 900);
    }
}

#[cfg(test)]
mod parking_tests {
    use super::to_place;

    /// Parked until first routed (or added by hand); a route taken away
    /// never parks it again; the user's own parking stays.
    #[test]
    fn placed_the_first_time_routed_and_never_parked_by_routing() {
        // A fresh desk, nothing routed: nothing placed (all wait, parked).
        assert_eq!(to_place(false, &[None, None], &[false, false]), None);
        // Channel 2 routed: it goes on.
        assert_eq!(
            to_place(false, &[None, None], &[false, true]),
            Some(vec![false, true])
        );
        // Its route gone again: nothing to do (it stays on: shown is set).
        assert_eq!(to_place(false, &[None, Some(true)], &[false, false]), None);
        // Parked by the user, then routed: stays parked.
        assert_eq!(
            to_place(false, &[Some(false), Some(true)], &[true, true]),
            None
        );
        // Automatic parking: routing decides every time; nothing placed.
        assert_eq!(to_place(true, &[None, None], &[true, true]), None);
    }

    /// A switcher's output brought in by itself goes on no channel (§M.17; lab round
    /// 2026-12: it went on two, to main): the channels on its two inputs that are not
    /// yet placed are parked; one on the desk already, or parked by the user, is left.
    #[test]
    fn channels_on_a_switchers_inputs_are_parked() {
        use super::to_park;
        // Eight channels on their own inputs, none placed: inputs 7–8 (from 0: 6, 7).
        let fresh = vec![(None, 0, None); 8];
        assert_eq!(to_park(&fresh, [6, 7]), [6, 7]);
        // Channel 1 patched to input 8, channel 2's backup on input 7; channel 8 on the
        // desk already; channel 7 patched away to input 3.
        let mut some = fresh.clone();
        some[0].0 = Some(8);
        some[1].1 = 7;
        some[7].2 = Some(true);
        some[6].0 = Some(3);
        assert_eq!(to_park(&some, [6, 7]), [0, 1]);
        // No input (0): none.
        assert_eq!(to_park(&[(Some(0), 0, None)], [0, 1]), Vec::<usize>::new());
    }
}

#[cfg(test)]
mod source_tests {
    use super::super::{Console, ConsoleConfig};
    use super::*;
    use idn_open_protocol::node::routing::AudioOrigin;
    use std::time::{Duration, Instant};

    /// Who is talking, from a Voice channel's metadata (§M.28.3): the names in order,
    /// escaped ones read back, blank ones left out; each one's id where given (escaped
    /// ones read back; none from an older sender, a blank or an over-long one); an empty
    /// element is nobody; metadata without it says nothing.
    #[test]
    fn talkers_from_metadata() {
        let named = |n: &str| (n.to_owned(), None);
        let with_id = |n: &str, id: &str| (n.to_owned(), Some(id.to_owned()));
        assert_eq!(
            talkers_of(
                r#"<idn_talkers><talker name="Alice"/><talker name="Bob &amp; Co"/><talker name=" "/></idn_talkers>"#
            ),
            Some(vec![named("Alice"), named("Bob & Co")])
        );
        assert_eq!(
            talkers_of(
                r#"<idn_talkers><talker name="Alice" id="alice"/><talker name="Phone" id="handset:7&lt;&amp;&quot;"/><talker name="Guest" id=" "/><talker name=" " id="driver:1"/></idn_talkers>"#
            ),
            Some(vec![
                with_id("Alice", "alice"),
                with_id("Phone", "handset:7<&\""),
                named("Guest"),
            ])
        );
        let long = "x".repeat(MAX_TALKER_ID + 1);
        assert_eq!(
            talkers_of(&format!(
                r#"<idn_talkers><talker name="Eve" id="{long}"/></idn_talkers>"#
            )),
            Some(vec![named("Eve")])
        );
        assert_eq!(talkers_of("<idn_talkers/>"), Some(vec![]));
        assert_eq!(
            talkers_of(r#"<meta><idn_talkers><talker name="Carol"/></idn_talkers></meta>"#),
            Some(vec![named("Carol")])
        );
        assert_eq!(talkers_of("<idn_site_time t=\"1\"/>"), None);
        assert_eq!(talkers_of("<idn_talkers><talker"), None);
        let many: String = (0..40)
            .map(|k| format!("<talker name=\"P{k}\"/>"))
            .collect();
        let list = talkers_of(&format!("<idn_talkers>{many}</idn_talkers>")).unwrap();
        assert_eq!(list.len(), MAX_TALKERS);
    }

    /// A transmitter's channel as a desk input's origin (§M.28.3): a device's own labels,
    /// or a pool's `DEVICE/CHANNEL`; nothing where a pool's channel is unsubscribed.
    #[test]
    fn origins_from_a_transmitters_channels() {
        let card = AudioOrigin {
            kind: "sound_card".into(),
            device: "Focusrite 18i20".into(),
            channels: vec!["In 1".into(), "In 2".into()],
        };
        let o = origin_of(&card, 1).unwrap();
        assert_eq!(
            (o.kind.as_str(), o.device.as_str(), o.channel.as_str()),
            ("sound_card", "Focusrite 18i20", "In 2")
        );
        let pool = AudioOrigin {
            kind: "network_device".into(),
            device: String::new(),
            channels: vec!["Stage Box Left/Mic 5".into(), String::new()],
        };
        let o = origin_of(&pool, 0).unwrap();
        assert_eq!(
            (o.device.as_str(), o.channel.as_str()),
            ("Stage Box Left", "Mic 5")
        );
        assert!(origin_of(&pool, 1).is_none());
        assert!(origin_of(&pool, 9).is_none());
        // A network-audio device's `device.json`: each receive channel's subscription.
        let v = serde_json::json!({"rx": [
            {"name": "RX 1", "from": {"device": "Stage Box Left", "channel": "Mic 5"}},
            {"name": "RX 2", "from": null},
        ]});
        assert_eq!(
            ring_subs_of(&v),
            vec![Some(("Stage Box Left".into(), "Mic 5".into())), None]
        );
    }

    /// A route kept from before, from a switcher's output to the desk: its channels are
    /// parked, not placed (a lab round: a desk started anew with the Node's
    /// routes kept put them on, and the sound went round); another source's go on, and
    /// one the user brought on stays.
    #[test]
    fn channels_on_a_switchers_kept_routes_are_parked() {
        let c = Console::start(ConsoleConfig {
            name: "Kept routes test".into(),
            channels: 4,
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let sh = &c.shared;
        let route = |ch: u16, tx: &str| idn_open_protocol::node::routing::Route {
            ch,
            tx: tx.into(),
            tx_ch: 0,
        };
        sh.switchers_here.lock_ok().insert("HOST (SW)".into());
        *sh.test_routes.lock_ok() = Some(vec![
            route(0, "HOST (Stage box)"),
            route(1, "HOST (SW)"),
            route(2, "HOST (SW)"),
        ]);
        let _ = change_settings(sh, false, |s| {
            s.channels[2].shown = Some(true);
            Ok(())
        });
        update_routed(sh);
        let shown = || -> Vec<Option<bool>> {
            let d = sh.desk.lock_ok();
            d.settings().channels.iter().map(|c| c.shown).collect()
        };
        assert_eq!(shown(), [Some(true), Some(false), Some(true), None]);
        // The switcher gone from the network, the route still there: it stays parked.
        sh.switchers_here.lock_ok().clear();
        update_routed(sh);
        assert_eq!(shown()[1], Some(false));
    }

    /// A source by name that the network's list doesn't have yet waits (neither placed nor
    /// parked): a switcher's output started after the desk is heard before it is listed.
    /// Listed as a switcher's, it is parked; a listed ordinary source goes on at once.
    #[test]
    fn a_named_source_not_listed_yet_waits() {
        let c = Console::start(ConsoleConfig {
            name: "Unlisted test".into(),
            channels: 4,
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let sh = &c.shared;
        let route = |ch: u16, tx: &str| idn_open_protocol::node::routing::Route {
            ch,
            tx: tx.into(),
            tx_ch: 0,
        };
        *sh.listed.lock_ok() = Some(["HOST (Stage box)".to_owned()].into());
        // (The third by the same name in another case: the network takes it as the same.)
        *sh.test_routes.lock_ok() = Some(vec![
            route(0, "HOST (Stage box)"),
            route(1, "HOST (SW)"),
            route(2, "host (sw)"),
        ]);
        for tx in ["HOST (SW)", "host (sw)"] {
            sh.heard.lock_ok().insert(tx.into(), Instant::now());
        }
        let shown = || -> Vec<Option<bool>> {
            let d = sh.desk.lock_ok();
            d.settings().channels.iter().map(|c| c.shown).collect()
        };
        update_routed(sh);
        assert_eq!(shown()[..3], [Some(true), None, None]);
        update_routed(sh);
        assert_eq!(shown()[1..3], [None, None], "still waiting");
        sh.switchers_here.lock_ok().insert("HOST (SW)".into());
        update_routed(sh);
        assert_eq!(shown()[1..3], [Some(false), Some(false)]);
    }

    /// A Voice channel's talkers on the desk (§M.28.3), end to end from the router's
    /// metadata: the input's source and name say who talks, the state's version grows,
    /// and they are forgotten with the transmitter (its route and `Gone`) and when not
    /// said again within `TALKERS_FORGET`.
    #[test]
    fn talkers_name_the_input_until_forgotten() {
        let c = Console::start(ConsoleConfig {
            name: "Talkers test".into(),
            channels: 4,
            mdns: Some(false),
            ..Default::default()
        })
        .unwrap();
        let sh = &c.shared;
        let tx = "HOST (Voice 1)";
        *sh.test_routes.lock_ok() = Some(vec![idn_open_protocol::node::routing::Route {
            ch: 0,
            tx: tx.into(),
            tx_ch: 0,
        }]);
        update_routed(sh);
        let first = || sh.input_sources.lock_ok()[0].clone();
        let plain = first().label;
        assert_eq!(plain, "Voice 1 1");
        assert_eq!(first().talkers, None, "never said");

        let v = c.version();
        note_talkers(
            &sh.talkers,
            tx,
            r#"<idn_talkers><talker name="Alice" id="alice"/><talker name="Bob"/></idn_talkers>"#,
        );
        // Metadata of another kind says nothing about talkers.
        note_talkers(&sh.talkers, tx, r#"<idn_site_time t="1"/>"#);
        update_routed(sh);
        assert_eq!(
            first().talkers,
            Some(vec!["Alice".to_owned(), "Bob".to_owned()])
        );
        // Their ids beside them, null where none was given.
        assert_eq!(
            first().talkers_ids,
            Some(vec![Some("alice".to_owned()), None])
        );
        assert_eq!(first().label, "Voice 1 1: Alice, Bob");
        assert_eq!(sh.input_names.lock_ok()[0], "Voice 1 1: Alice, Bob");
        assert!(c.version() > v, "a new state version");

        // Nobody now: the usual name, an empty list.
        let v = c.version();
        note_talkers(&sh.talkers, tx, "<idn_talkers/>");
        update_routed(sh);
        assert_eq!(
            (first().label, first().talkers),
            (plain.clone(), Some(Vec::new()))
        );
        assert_eq!(first().talkers_ids, Some(Vec::new()));
        assert!(c.version() > v);

        // Renamed mid-service: the name changes, the id stays.
        note_talkers(
            &sh.talkers,
            tx,
            r#"<idn_talkers><talker name="Alice (FOH)" id="alice"/></idn_talkers>"#,
        );
        update_routed(sh);
        assert_eq!(first().label, "Voice 1 1: Alice (FOH)");
        assert_eq!(first().talkers_ids, Some(vec![Some("alice".to_owned())]));

        // Not said again for longer than TALKERS_FORGET (the program died without its
        // last element): forgotten.
        note_talkers(
            &sh.talkers,
            tx,
            r#"<idn_talkers><talker name="Carol"/></idn_talkers>"#,
        );
        update_routed(sh);
        assert_eq!(first().label, "Voice 1 1: Carol");
        let stale = Instant::now()
            .checked_sub(TALKERS_FORGET + Duration::from_secs(1))
            .unwrap();
        sh.talkers.lock_ok().get_mut(tx).unwrap().1 = stale;
        update_routed(sh);
        assert_eq!((first().label, first().talkers), (plain.clone(), None));
        assert_eq!(first().talkers_ids, None);
        assert!(!sh.talkers.lock_ok().contains_key(tx));

        // The transmitter gone (its route taken away, `Gone` forgetting its talkers).
        note_talkers(
            &sh.talkers,
            tx,
            r#"<idn_talkers><talker name="Dan"/></idn_talkers>"#,
        );
        update_routed(sh);
        assert_eq!(first().talkers, Some(vec!["Dan".to_owned()]));
        *sh.test_routes.lock_ok() = Some(Vec::new());
        sh.talkers.lock_ok().remove(tx);
        update_routed(sh);
        assert_eq!(first().talkers, None);
        assert_eq!(first().talkers_ids, None);
        assert_eq!(first().kind, None);
    }
}
