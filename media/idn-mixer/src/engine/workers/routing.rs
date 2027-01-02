//! Routing: channels parked and placed, what is routed told to the desk, routes and feeds sent.

use super::*;

/// The channels on desk inputs `pair` (from 0; their input or their backup) that are
/// not yet placed: parked for switcher output `tx`, until the user brings one on or another
/// source is routed there ([`unpark_replaced`]). Gives which (from 0).
pub(super) fn park_for(sh: &Shared, pair: [u16; 2], tx: &str) -> Vec<usize> {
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
    let mut switchers = sh.switchers.lock_ok();
    for &i in &parked {
        switchers.parked.insert(i, tx.to_owned());
    }
    drop(switchers);
    parked
}

/// [`park_for`]'s channels: of `(input patch, backup input, shown)` each, those not yet
/// placed whose input or backup is one of `pair` (desk inputs from 0).
pub(super) fn to_park(
    channels: &[(Option<usize>, usize, Option<bool>)],
    pair: [u16; 2],
) -> Vec<usize> {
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
pub(super) fn unpark(sh: &Shared, parked: &[usize]) {
    if parked.is_empty() {
        return;
    }
    sh.switchers
        .lock_ok()
        .parked
        .retain(|i, _| !parked.contains(i));
    let _ = change_settings(sh, false, |s| {
        for &i in parked {
            if let Some(c) = s.channels.get_mut(i).filter(|c| c.shown == Some(false)) {
                c.shown = None;
            }
        }
        Ok(())
    });
}

/// The channels parked for a switcher's output whose input another source has now: they wait
/// unplaced again, and so go on the desk as on any other input. `held`: the inputs (from 0) a
/// switcher's output is on, or a source not known yet. (They stayed parked: the input had
/// sound and the new source's name, and nothing of it was in the mix.)
fn unpark_replaced(
    sh: &Shared,
    routes: &[idn_open_protocol::node::routing::Route],
    held: impl Fn(usize) -> bool,
) {
    let parked = sh.switchers.lock_ok().parked.clone();
    if parked.is_empty() {
        return;
    }
    let s = sh.said.settings();
    let inputs_of = |i: usize| {
        let of = s
            .channels
            .get(i)
            .map(|c| [c.source.unwrap_or(i + 1), c.input_b]);
        of.into_iter().flatten().filter(|&k| k > 0).map(|k| k - 1)
    };
    // Brought on by the user since: no longer the desk's to bring on.
    let placed: Vec<usize> = parked
        .keys()
        .copied()
        .filter(|&i| s.channels.get(i).is_none_or(|c| c.shown == Some(true)))
        .collect();
    let replaced: Vec<usize> = parked
        .iter()
        .filter(|(i, tx)| {
            // (A linked pair plays both its inputs once its first is on.)
            let l = s.lead_of(**i);
            let linked = s.channels.get(l).is_some_and(|c| c.link);
            let mut all = inputs_of(l).chain(inputs_of(l + 1).filter(|_| linked));
            !placed.contains(i)
                && !all.any(&held)
                && inputs_of(**i).any(|k| {
                    routes
                        .iter()
                        .any(|r| usize::from(r.ch) == k && !r.tx.eq_ignore_ascii_case(tx))
                })
        })
        .map(|(&i, _)| i)
        .collect();
    if placed.is_empty() && replaced.is_empty() {
        return;
    }
    unpark(sh, &replaced);
    sh.switchers
        .lock_ok()
        .parked
        .retain(|i, _| !placed.contains(i));
    save_switchers(sh);
}

/// Tells the desk which of its inputs something is routed to (the routing matrix's
/// routes to the desk, and a sound card's inputs); channels on the others are parked.
pub(in crate::engine) fn update_routed(sh: &Shared) {
    // (Asked before the receiver is: once this is false, the receiver is there.)
    let routes_to_come = late_node::waits_for_routes(sh);
    let rx = sh.receiver.lock_ok().clone();
    let card = sh.cfg.card_in.as_ref();
    let inputs = sh.said.io().0;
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
    // The Node hasn't answered yet, and nothing else says which inputs are in use: those of
    // the channels already on the desk count, and a host's feeds. No other channel is placed
    // for good (one the Node then has a switcher's output routed to would send it to main).
    let unplaced = routes_to_come && !have_routing;
    // (A host's feeds are in use with the routes known too: no route says so. Left out, a fed
    // channel was parked and silent on every desk with a Node.)
    let fed: std::collections::BTreeSet<usize> = {
        let feeds = sh.feeds.lock_ok();
        let maps = feeds.values().flat_map(|(_, map, _)| map.iter());
        maps.map(|&(_, input)| usize::from(input) + 1).collect()
    };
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
        let mut routed = vec![false; inputs];
        for (r, heard) in routes.iter().zip(heard_at(sh, &routes)) {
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
            live[k] = heard.is_some_and(|t| t.elapsed() < Duration::from_millis(200));
            // A source by name not among those listed (only one by name is listed): it
            // may be a switcher's output not listed yet, so it waits, until listed or
            // heard for `UNLISTED_HOLD` (silent for 2 s: counted afresh).
            let not_listed = !switcher
                && r.tx.contains('(')
                && listed
                    .as_ref()
                    .is_some_and(|l| !l.iter().any(|n| n.eq_ignore_ascii_case(&r.tx)));
            if not_listed {
                let recent = heard.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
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
                // (Put in as the state is made, from the router.)
                found_by: None,
                origin: o.and_then(|(_, o)| origin_of(o, r.tx_ch as usize)),
                talkers: talker_names,
                talkers_ids: talking.map(|t| t.iter().map(|(_, id)| id.clone()).collect()),
            };
        }
        for k in fed
            .iter()
            .filter_map(|k| k.checked_sub(1))
            .filter(|&k| k < inputs)
        {
            routed[k] = true;
            live[k] = true;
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
                    found_by: None,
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
                    found_by: None,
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
    let routed =
        routed.or_else(|| unplaced.then(|| used_unrouted(&sh.said.settings(), inputs, &fed)));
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
    unpark_replaced(sh, &routes, |k| {
        let on = |v: &[bool]| v.get(k).copied().unwrap_or(false);
        on(&from_switcher) || on(&waiting)
    });
    let n = sh.said.shape().0;
    // (The lists made here: the desk only fills them. Which inputs sound is told by the
    // routes: not known without them.)
    let live = (routed.is_some() && have_routing).then_some(live);
    let told = Ask::Routed {
        routed,
        live,
        before: Vec::with_capacity(n),
        after: Vec::with_capacity(n),
    };
    let (before, active_now) = match asks::tell(sh, told) {
        Some(Ask::Routed { before, after, .. }) => (before, after),
        // (The clock's thread ended with it: told again at the next look.)
        _ => {
            let active = asks::seen(sh).active;
            (active.clone(), active)
        }
    };
    let s = sh.said.settings();
    // A channel's input and its backup input: sources on the two are played at one
    // delay, so one takes over from the other at the same place in the sound.
    let pairs: Vec<(u16, u16)> = s
        .channels
        .iter()
        .enumerate()
        .filter_map(|(i, c)| {
            let a = c.source.unwrap_or(i + 1).checked_sub(1)?;
            let b = c.input_b.checked_sub(1)?;
            Some((u16::try_from(a).ok()?, u16::try_from(b).ok()?))
        })
        .collect();
    sh.card_engine.set_pairs(&pairs);
    sh.card_engine.set_net_wait(s.network_wait());
    sh.card_engine.set_safety_pct(s.net_safety_pct);
    let shown_before: Vec<Option<bool>> = s.channels.iter().map(|c| c.shown).collect();
    // Manual parking (the default): a channel not yet placed stays
    // parked until the first time its input is routed (or it is added by hand), then goes
    // on the desk for good: a route taken away later never parks it, only the user does.
    // (Placed once at the desk's start, every channel without a route then parked for
    // good, so routing one later never brought it on.)
    //
    // A switcher's output goes on no channel by itself (§M.17), a route kept from
    // before as one the desk makes: the channels on its inputs, not yet placed, are
    // parked instead, until the user brings one on or another source is routed there.
    // (A desk started anew with the Node's routes kept: its channels went on at 0 dB to main, and with
    // the switcher taking the desk's mix the sound went round, to +45 dBFS.) Until the network's sources are listed, they wait.
    let park: Vec<(usize, String)> = if unlisted {
        Vec::new()
    } else {
        let pairs: Vec<(Option<usize>, usize, Option<bool>)> = s
            .channels
            .iter()
            .map(|c| (c.source, c.input_b, c.shown))
            .collect();
        from_switcher
            .iter()
            .enumerate()
            .filter(|(_, f)| **f)
            .flat_map(|(k, _)| {
                let tx = routes.iter().rfind(|r| usize::from(r.ch) == k);
                let tx = tx.map_or("", |r| r.tx.as_str());
                let on_it = to_park(&pairs, [k as u16, k as u16]);
                on_it.into_iter().map(move |i| (i, tx.to_owned()))
            })
            .collect()
    };
    let mut shown_now = shown_before.clone();
    for (i, c) in s.channels.iter().enumerate() {
        // (Held back from placing: parked below, or waiting for the list or for its
        // transmitter to be listed.)
        let inputs_of = [c.source.unwrap_or(i + 1), c.input_b];
        let held = unplaced && !inputs_of.iter().any(|k| fed.contains(k))
            || inputs_of.iter().any(|&k| {
                k > 0
                    && (from_switcher.get(k - 1).copied().unwrap_or(false)
                        || waiting.get(k - 1).copied().unwrap_or(false))
            });
        if held && shown_now[i].is_none() {
            shown_now[i] = Some(false);
        }
    }
    if !park.is_empty() {
        let _ = change_settings(sh, false, |s| {
            for &(i, _) in &park {
                if let Some(c) = s.channels.get_mut(i).filter(|c| c.shown.is_none()) {
                    c.shown = Some(false);
                }
            }
            Ok(())
        });
        sh.switchers.lock_ok().parked.extend(park);
        save_switchers(sh);
    }
    let place = to_place(sh.said.settings().auto_park, &shown_now, &active_now);
    if let Some(now) = place {
        let _ = change_settings(sh, false, |s| {
            for (c, on) in s.channels.iter_mut().zip(now.iter().copied()) {
                if on {
                    c.shown.get_or_insert(true);
                }
            }
            Ok(())
        });
    }
    let after = asks::seen(sh).active;
    let s = sh.said.settings();
    let shown_after: Vec<Option<bool>> = s.channels.iter().map(|c| c.shown).collect();
    if renamed || before != after || shown_before != shown_after {
        sh.version.bump();
    }
}

/// The desk inputs (of `inputs`, from 0) that count as routed while the routes aren't known:
/// those a host feeds (`fed`, from 1), and those of the channels on the desk by their saved
/// settings (a linked pair's by its first's). (All of them counted: channels that nothing had
/// ever been routed to were said to be in use until the routes came.)
fn used_unrouted(
    s: &Settings,
    inputs: usize,
    fed: &std::collections::BTreeSet<usize>,
) -> Vec<bool> {
    let mut used: Vec<bool> = (1..=inputs).map(|k| fed.contains(&k)).collect();
    for (i, c) in s.channels.iter().enumerate() {
        let lead = s.channels.get(s.lead_of(i));
        if lead.is_some_and(|l| l.shown == Some(true)) {
            for k in [c.source.unwrap_or(i + 1), c.input_b] {
                if let Some(u) = k.checked_sub(1).and_then(|k| used.get_mut(k)) {
                    *u = true;
                }
            }
        }
    }
    used
}

/// Manual parking: the channels to put on the desk now: not yet placed (`shown` unset)
/// and routed now. `None`: none (or automatic parking, where routing decides each time).
pub(super) fn to_place(
    auto_park: bool,
    shown: &[Option<bool>],
    active: &[bool],
) -> Option<Vec<bool>> {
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

/// Sends route changes for the desk's receiver to this machine's Node.
pub(in crate::engine) fn send_routes(
    sh: &Shared,
    changes: &[idn_open_protocol::node::routing::RouteChange],
) -> Result<(), String> {
    let node = late_node::node(sh).ok_or("no IDN Node")?;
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
pub(in crate::engine) fn send_feeds(sh: &Shared) {
    let feeds = sh.switchers.lock_ok().feeds.clone();
    let s = sh.said.settings();
    let list: Vec<(String, [usize; 2])> = feeds
        .iter()
        .filter_map(|(name, bus)| Some((name.clone(), feed_outputs(&s, bus)?)))
        .collect();
    let _ = sh.out.send_metadata(&crate::switchers::feeds_xml(&list));
}

/// How late the desk's own processing makes each desk output's sound now
/// ([`Desk::outputs_late`](crate::desk::Desk::outputs_late)), ms to a hundredth.
pub(in crate::engine) fn outputs_late_ms(sh: &Shared) -> Vec<f64> {
    let late = asks::seen(sh).outputs_late;
    late.iter().map(|&n| late_ms(sh, n)).collect()
}

/// `n` samples of the desk in ms, to a hundredth.
fn late_ms(sh: &Shared, n: usize) -> f64 {
    (n as f64 * 100_000.0 / f64::from(sh.rate)).round() / 100.0
}

/// What the receivers are told of [`outputs_late_ms`]: each output's without the last stage's
/// part, and that part by itself, which is the same for all. It is in the numbers the sound
/// goes out with (`idn_audio::timed_desk::Due::account`): a receiver that plays by them and
/// took it off once more would play the sound too soon, and one that plays the sound by when
/// it arrives has to take it off.
pub(in crate::engine) type ToldLate = (Vec<f64>, f64);

fn told_late_ms(sh: &Shared) -> ToldLate {
    let seen = asks::seen(sh);
    let told = |n: &usize| late_ms(sh, n.saturating_sub(seen.last_delay));
    let outputs = seen.outputs_late.iter().map(told).collect();
    (outputs, late_ms(sh, seen.last_delay))
}

/// Tells the receivers of the desk's output and of its endpoints how late its processing
/// has their sound (idn-switcher.md §S.28), and what of it the sound's numbers say
/// ([`told_late_ms`]): when that changed since it was last `said`, and
/// again every 2 s, for one that came since.
pub(in crate::engine) fn say_late(sh: &Shared, said: &mut Option<(Instant, ToldLate)>) {
    let late = told_late_ms(sh);
    let known = said
        .as_ref()
        .is_some_and(|(at, was)| *was == late && at.elapsed() < Duration::from_secs(2));
    if known {
        return;
    }
    let (outputs, last) = &late;
    let _ = sh
        .out
        .send_metadata(&crate::switchers::late_xml(outputs.iter().copied(), *last));
    sh.endpoints.send_late(outputs, *last);
    *said = Some((Instant::now(), late));
}

/// The desk outputs (from 0) carrying a feed's bus, left and right, if the output patch
/// has them.
pub(in crate::engine) fn feed_outputs(s: &Settings, bus: &str) -> Option<[usize; 2]> {
    let j = crate::switchers::bus_pair(bus)?;
    let at = |k: usize| s.outputs.iter().position(|o| *o == format!("bus:{k}"));
    Some([at(j)?, at(j + 1)?])
}
