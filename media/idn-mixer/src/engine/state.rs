//! What the desk says of itself: its state, its meters, a channel's spectrum, the receiver's messages.

use super::*;

/// A channel's place in the EQ analyzer was taken by others before its sound was in.
pub(super) const ANALYZERS_FULL: &str = "too many channels' spectra asked for at once: ask again";

impl Console {
    /// The state (§M.5) as JSON: the settings, snapshots, outputs, load.
    pub fn state(&self) -> Value {
        let sh = &self.shared;
        // Where each routed transmitter was found.
        let found = (self.router.get())
            .map(Router::found_by)
            .unwrap_or_default();
        let lanes = sources_json(sh, &found);
        let s = self.settings();
        let latency = latency_json(sh, &s);
        let switchers = sh.switchers.lock_ok().clone();
        let here = sh.switchers_here.lock_ok().clone();
        let (plugin_latency, block, io) = (sh.said.plugin_latency(), sh.said.block(), sh.said.io());
        // What only the desk knows: as it last showed it.
        let seen = asks::seen(sh);
        let (resting_banks, learning) = (seen.resting_banks, seen.learning);
        let (active, on_b, asleep) = (seen.active, seen.on_b, seen.sleeping);
        // The snapshot last saved or recalled, and whether the desk has changed since.
        let snapshot = snapshot_json(sh, &s);
        let settings = settings_json(&s);
        // Recording and soundcheck (§M.13): with each channel kept live by its input.
        // (Made with the recorder let go: a start and a stop take it.)
        let record = sh
            .recorder
            .lock_ok()
            .as_ref()
            .map(crate::record::Recorder::status_later);
        let record = record.map(|made| made());
        let soundcheck = soundcheck_json(sh, &s);
        let afv = {
            let a = sh.afv.lock_ok().clone();
            json!({"connected": a.connected, "program": a.program, "on_air": a.on_air, "inputs": a.inputs, "found_by": a.found_by})
        };
        // (Each lock taken and let go here: in the struct below a guard lives to the end of
        // the statement, and a second lock of the same mutex waited for ever.)
        let input_names = json!(sh.input_names.lock_ok().clone());
        let mut input_sources = sh.input_sources.lock_ok().clone();
        for i in input_sources
            .iter_mut()
            .filter(|i| i.kind.as_deref() == Some("idn"))
        {
            let by = i.via.as_ref().and_then(|tx| found.get(tx));
            i.found_by = by.map(|f| f.name().to_owned());
        }
        let presets: Vec<String> = sh.presets.lock_ok().keys().cloned().collect();
        let plugin_restarts = *sh.plugins.restarts.lock_ok();
        let network_audio = json!(
            sh.cfg
                .network_audio
                .as_ref()
                .and_then(|c| sh.net_audio.lock_ok().map(|s| s.json(c)))
        );
        let clock_source = *sh.clock_source.lock_ok();
        let start_late = sh.start_late.worst() as f64 / 1000.0;
        let snapshots_iem = snapshots_with_iem(sh);
        let snapshots = ordered_snapshots(sh);
        let channels_next = self.channels_next();
        let iem = self.iem_state(&s);
        let problems = self.problems();
        // Feedback detection's rings and notches (§M.31), the desk let go.
        let feedback = {
            let watch = sh.feedback.lock_ok();
            json!(watch.as_ref().map(|w| w.view(&s)).unwrap_or_default())
        };
        // The track player (§M.32).
        let player = self.player_state();
        // Mix moves (§M.35).
        let moves = self.moves_state();
        // The edit list open (§M.37).
        let edit = self.edit_state();
        // Who is on the OSC port (§M.38): counts only.
        let osc = self.osc_state();
        // How its sound goes out: by its own output, and by each endpoint's.
        let sound = sh.out.stats();
        let (endpoints_lost, endpoints_threads) = sh.endpoints.sound_sent();
        let st = DeskState {
            version: self.version(),
            name: sh.cfg.name.clone(),
            routable: self.router.get().is_some(),
            settings,
            buses: json!(s.output_labels()),
            bus_ext: (0..crate::desk::OUTPUTS).collect(),
            outputs: (0..io.1).map(|o| s.output_label(o)).collect(),
            inputs: io.0,
            active,
            snapshot: json!(snapshot),
            locked: self.locked(),
            bus_names: (0..BUS_STRIPS).map(bus_strip_name).collect(),
            input_names,
            input_sources,
            on_b,
            presets,
            plugins: plugins_json(sh, plugin_latency, asleep, plugin_restarts),
            snapshots,
            afv,
            switcher_inputs: switcher_inputs_json(&switchers, &here, &s),
            record: json!(record),
            soundcheck: json!(soundcheck),
            offline: sh.cfg.offline,
            waiting_for_node: sh.late_node.waits(),
            mdns_fallback: sh.mdns_fallback.is_on(),
            render: sh.cfg.offline.then(|| self.render_state()),
            player,
            moves,
            edit,
            osc,
            recordings_dir: self.recordings_dir().to_string_lossy().into_owned(),
            receivers: json!(sh.out.receivers()),
            receivers_sound_lost: sound.sound_dropped + endpoints_lost,
            sound_threads: sound.sound_threads.max(endpoints_threads),
            listeners: self.listeners_state(),
            cards: json!(self.cards.as_ref().map(Cards::status)),
            network_audio,
            block_ms: sh.block_us.load(Ordering::Relaxed) as f64 / 1000.0,
            block,
            rate: sh.rate,
            rate_fixed: sh
                .cfg
                .rate
                .is_some_and(idn_open_protocol::node::rate::valid),
            resting_banks: json!(resting_banks),
            late_blocks: sh.late.load(Ordering::Relaxed),
            out_dropped: sh.out_dropped.load(Ordering::Relaxed),
            clock_realtime: sh.realtime.load(Ordering::Relaxed),
            clock_alive: !sh.clock_beat.started()
                || sh.clock_beat.alive(std::time::Duration::from_secs(1)),
            clock_restarts: json!(sh.clock_beat.restarts()),
            clock: clock_json(clock_source),
            start_late_ms_worst_10s: start_late,
            samples_run: sh.behind.samples_run(),
            behind: sh.behind.state(sh.rate),
            clock_held: sh.held.state(),
            clock_timer: sh.card_engine.timer().map(|t| t.name().to_owned()),
            lanes: json!(lanes),
            starters: super::commands::starters_list(),
            channels_next,
            restartable: idn_common::switches::on("IDN_SUPERVISED"),
            latency,
            preamp: Value::Null,
            x32: Value::Null,
            iem,
            endpoints: sh.endpoints.state(),
            problems,
            feedback,
            slow_blocks: json!(sh.slow_blocks.load(Ordering::Relaxed)),
            slow_blocks_by: sh.slow_by.counts().json(),
            snapshots_iem,
            derived: Derived::default(),
        };
        let mut v = serde_json::to_value(&st).unwrap_or_default();
        // Each channel's X32 preamp, or null, and the X32 itself (§M.23.1).
        let (preamp, x32) = self.x32_state(&s);
        v["preamp"] = preamp;
        v["x32"] = x32;
        // The strips, sizes and values a client would otherwise work out (made apart:
        // the json! above is at the macro's recursion limit).
        super::describe::describe(&mut v, &s);
        super::learn::describe(&mut v, &s, &learning);
        v
    }

    /// The meters, compact (§M.5): per channel [in peak, in RMS, out peak, out RMS, gate
    /// reduction, compressor reduction, limiter reduction, de-esser reduction] and per
    /// internal bus channel [peak, RMS], in dB, one decimal; per desk output its last
    /// stage's [times it turned the sound down, the most in dB, samples cut] (none where
    /// no last stage runs); per bus strip its late blocks, gain reduction and loudness
    /// where metered. Typed: [`Console::meters_view`].
    pub fn meters(&self) -> Value {
        // (As the last block left them: the desk isn't taken, 20 times a second a panel.)
        let m = self.shared.said.meters();
        let r = |v: f32| (v * 10.0).round() / 10.0;
        let ch: Vec<Value> = (0..m.channel_in.len())
            .map(|i| {
                json!([
                    r(to_db(m.channel_in[i].peak)),
                    r(to_db(m.channel_in[i].rms)),
                    r(to_db(m.channel_out[i].peak)),
                    r(to_db(m.channel_out[i].rms)),
                    r(m.channel_gr[i].0),
                    r(m.channel_gr[i].1),
                    r(m.channel_gr[i].2),
                    r(m.channel_gr[i].3)
                ])
            })
            .collect();
        let out: Vec<Value> = m
            .outputs
            .iter()
            .map(|o| json!([r(to_db(o.peak)), r(to_db(o.rms))]))
            .collect();
        // Blocks whose plugins were late (passed on dry), per channel and per bus.
        let bus_gr: Vec<Value> = m.bus_gr.iter().map(|g| json!([r(g.0), r(g.1)])).collect();
        // What the automix, duckers and audio follows video do to each channel, dB (§M.12).
        let auto: Vec<f32> = m.channel_auto.iter().map(|&g| r(g.max(-144.0))).collect();
        let bus_lufs: Vec<Value> = m
            .bus_lufs
            .iter()
            .map(|l| l.map_or(Value::Null, |(a, b, c)| json!([r(a), r(b), r(c)])))
            .collect();
        // Each desk output's last stage: times it turned the sound down, by how much at
        // most (dB), samples it cut.
        let last: Vec<Value> = m.last.iter().map(|l| json!([l.0, r(l.1), l.2])).collect();
        json!({"ch": ch, "out": out, "last": last, "late": m.channel_late, "bus_late": m.bus_late,
               "bus_lufs": bus_lufs,
               "bus_gr": bus_gr, "lufs": [r(m.lufs_m), r(m.lufs_s), r(m.lufs_i)],
               "stream_lufs": [r(m.stream_lufs.0), r(m.stream_lufs.1), r(m.stream_lufs.2)],
               "auto": auto})
    }

    /// The EQ analyzer (§M.11): channel `n`'s processed sound as 120 bands from 20 Hz to
    /// 20 kHz in dBFS. Asking for a channel starts listening to it, beside the others asked
    /// for ([`crate::desk::ANALYZERS`] at once), until it hasn't been asked for in
    /// [`crate::desk::ANALYZER_KEEP_S`]. Refused when more channels than that were asked for
    /// while its sound came in.
    pub fn spectrum(&self, n: usize) -> Result<Value, String> {
        if n == 0 || n > self.shared.said.shape().0 {
            return Err("no such channel".into());
        }
        let sh = &self.shared;
        let analyze = Ask::Analyze {
            ch: n - 1,
            fresh: false,
        };
        // A channel that just joined: its scope filled first (the first answer was all
        // silence, −144 dB).
        if let Ask::Analyze { fresh: true, .. } = asks::ask(sh, analyze)? {
            std::thread::sleep(Duration::from_secs_f64(
                crate::desk::SCOPE as f64 / f64::from(sh.rate) + 0.02,
            ));
        }
        // (Its room made here: the desk only fills it.)
        let scope = Ask::Scope {
            ch: n - 1,
            out: Vec::with_capacity(crate::desk::SCOPE),
            listened: false,
        };
        let Ask::Scope {
            out: x, listened, ..
        } = asks::ask(sh, scope)?
        else {
            return Err(asks::CLOCK_ENDED.into());
        };
        // (Its place taken by others asked for while its scope filled.)
        if !listened {
            return Err(ANALYZERS_FULL.into());
        }
        let bands: Vec<f32> = crate::dsp::spectrum(&x, self.shared.rate as f32, 120)
            .into_iter()
            .map(|v| (v * 10.0).round() / 10.0)
            .collect();
        Ok(json!({ "channel": n, "bands": bands }))
    }

    /// The metadata messages receivers of the desk's output sent since the last call,
    /// with whether each came from a device of this site ([`crate::cues`]).
    pub fn receiver_messages(&self) -> Vec<idn_open_protocol::api::ReceiverMessage> {
        self.shared.out.recv_messages()
    }
}

impl Console {
    /// One client's push channel (`GET /api/v1/events`,
    /// [`idn_web::events`]): the whole state at once and again whenever it
    /// changes (`{"type": "state", "version", "state"}`: at most every ~50 ms; looked at
    /// once a second too, for what changes without a new version: the recorder, the
    /// soundcheck's place, its sources' figures, plugin errors); the meters every ~50 ms once
    /// asked for (`{"subscribe": ["meters"]}`; `{"type": "meters", …}` as `GET /api/v1/meters`);
    /// commands (`{"id", "cmd", "body"}`) answered in order (`plugins_scan` with the list,
    /// as over HTTP). Locked (§M.11), only `lock`. On this machine: see
    /// [`events_as`](Self::events_as).
    pub fn events(self: &Arc<Self>, ws: idn_web::WebSocket) {
        self.events_as(ws, idn_web::Who::host(""));
    }

    /// One client's push channel as `who` (`web::engine::events_as`, the desk's
    /// [`Engine`](idn_web::engine::Engine), `engine/front.rs`): the state as
    /// this caller sees it when that changes, typed failure events (not to a bus's or an
    /// IEM mix's token), `meters` every 40 ms once subscribed (`iem_meters` at the desk's
    /// `iem_meter_hz`, idn-iem.md §I.7.1), the audit, commands
    /// answered in order; a `denied` event for a command refused for its rights or the
    /// lock.
    pub fn events_as(self: &Arc<Self>, ws: idn_web::WebSocket, who: idn_web::Who) {
        idn_web::engine::events_as(self, ws, who);
    }
}

/// Each transmitter's sound into the desk and each in-process feed's ([`Console::feed`]), as
/// the state's `lanes` gives them.
fn sources_json(sh: &Shared, found: &BTreeMap<String, FoundBy>) -> Vec<Value> {
    // (Taken out first, the JSON made with the map let go: each block fed takes it.)
    let fed: Vec<(String, Arc<str>, FeedRoom)> = sh
        .feeds
        .lock_ok()
        .iter()
        .map(|(name, f)| (name.clone(), f.0.clone(), f.2))
        .collect();
    let sources = sh.card_engine.net_state();
    let wait = sh.said.settings().network_wait();
    // (Two or more off by the same, and none believed: this machine's clock, then.)
    let here_off = idn_audio::timed_desk::here_is_off(&sources);
    let one = |s: idn_audio::timed_desk::NetState| {
        let mut v = json!({"engine": true, "by_time": true,
            "blocks": s.blocks, "target_ms": s.needs_ms, "delay_ms": s.delay_ms,
            "missing_samples": s.missing_samples, "rises": s.rises,
            "slow_rises": s.slow_rises, "away": s.away,
            // (How its time is known; and, where it says it is on this machine's
            // clock and is not, by how much.)
            "clock": s.clock, "clock_off_ms": s.clock_off_ms,
            "clock_here_off": here_off && s.clock_off_ms.is_some(),
            // (Not believed yet, though right by now as far as can be told.)
            "clock_looks_right": s.clock_looks_right,
            "late_least_ms": s.late_least_ms, "clock_left_out": s.clock_left_out,
            "clock_beside": s.clock_beside,
            // (What the network is waited for, and what it would be by itself.)
            "net_ms": s.net_ms, "net_learned_ms": s.net_learned_ms,
            // (What is waited on top of all that its path needs.)
            "safety_ms": s.safety_ms,
            // (How often it brought nothing for a while and then all at once, which no
            // delay is made for.)
            "dead_moments": s.dead_moments, "longest_dead_ms": s.longest_dead_ms});
        // (Set by hand to less than it needs: sound will be missing.)
        if let Some((set, needs)) = s.wait_too_short(wait) {
            v["wait_set_ms"] = json!(set);
            v["wait_needs_ms"] = json!(needs);
        }
        // (A host's own feed, or a transmitter.)
        match fed.iter().find(|(_, key, _)| **key == *s.source) {
            Some((name, _, room)) => {
                v["feed"] = json!(name);
                v["room"] = room_json(*room);
            }
            None => {
                v["tx"] = json!(s.source);
                v["found_by"] = json!(found.get(&*s.source).map(|f| f.name()));
            }
        }
        // (It began with a lateness remembered from the desk's run before.)
        if let Some(ms) = s.learned_from_kept_ms {
            v["learned_from_kept_ms"] = json!(ms);
        }
        v
    };
    sources.into_iter().map(one).collect()
}

/// The room a host gives its feed ([`Console::feed_room`]), as the state says it.
fn room_json(room: FeedRoom) -> Value {
    match room {
        FeedRoom::Desk => json!("desk"),
        FeedRoom::AtLeast(ms) => json!({"at_least_ms": ms}),
        FeedRoom::Fixed(ms) => json!({"fixed_ms": ms}),
    }
}

/// The delay of the desk's inputs, in ms: the longest a source that is heard is played at, or
/// the wait for the input card (`card_waits_ns`; 0: there is none). 0 while nothing comes in:
/// nothing is waited for then.
pub(super) fn longest_input_ms(
    sources: &[idn_audio::timed_desk::NetState],
    card_waits_ns: i64,
) -> f64 {
    let heard = sources.iter().filter(|s| !s.away).map(|s| s.delay_ms);
    let longest = heard.fold(card_waits_ns.max(0) as f64 / 1e6, f64::max);
    (longest * 100.0).round() / 100.0
}

/// The delays the desk knows, ms, as the state gives them.
fn latency_json(sh: &Shared, s: &Settings) -> Value {
    // The delays the desk knows (§M.28.2), ms: its inputs' (the longest), a block, its
    // plugins, its noise suppression, its longest output delay.
    let ms_of = |samples: f64| (samples * 100_000.0 / f64::from(sh.rate)).round() / 100.0;
    let input_ms = longest_input_ms(&sh.card_engine.net_state(), sh.card_engine.waits_ns());
    let block_ms = ms_of(sh.said.block() as f64);
    let plugin_ms = ms_of(f64::from(sh.said.plugin_latency()));
    let denoise_ms = ms_of(sh.said.denoise_latency() as f64);
    // Each bus's own noise suppression, by bus strip: that bus alone is later by it, so it
    // isn't in the total.
    let bus_denoise_ms: Vec<f64> = (0..BUS_STRIPS)
        .map(|k| ms_of(crate::desk::bus_denoise_latency(s, k, sh.rate) as f64))
        .collect();
    let out_delay_ms = f64::from(s.output_delay.iter().copied().fold(0.0f32, f32::max));
    // The outputs' last stage: every output alike.
    let last_ms = ms_of(sh.said.last_delay() as f64);
    let round = |ms: f64| (ms * 100.0).round() / 100.0;
    // The output card, as it really plays: from a block's own time on, so the block and the
    // last stage are in it.
    let card_out = sh.card_engine.output();
    let to_card_ms =
        card_out.map(|c| round(input_ms + plugin_ms + denoise_ms + out_delay_ms + c.delay_ms));
    json!({
        "input_ms": input_ms,
        "block_ms": block_ms,
        "plugins_ms": plugin_ms,
        "denoise_ms": denoise_ms,
        "bus_denoise_ms": bus_denoise_ms,
        // (Each desk output's, by what it carries, the last stage included.)
        "outputs_late_ms": outputs_late_ms(sh),
        "output_delay_ms": out_delay_ms,
        "last_stage_ms": last_ms,
        "total_ms": round(input_ms + block_ms + plugin_ms + denoise_ms + out_delay_ms + last_ms),
        "card_out": card_out.map(|c| json!({
            "delay_ms": round(c.delay_ms),
            "wanted_ms": round(c.wanted_ms),
            "faults": c.faults,
            "stalls": c.stalls,
            "falls_at_once": c.falls,
            "rises": c.rises,
            "missing_samples": c.missing_samples,
        })),
        "to_card_ms": to_card_ms,
        "measured": *sh.round_trip_last.lock_ok(),
    })
}

/// The snapshot last saved or recalled, with whether the desk has changed since.
fn snapshot_json(sh: &Shared, s: &Settings) -> Option<Value> {
    sh.snapshot.lock_ok().clone().map(|name| {
        let changed = sh.snapshots.lock_ok().get(&name).is_none_or(|saved| {
            let mut saved = without_states(saved);
            keep_parking(&mut saved, s);
            saved != without_states(s)
        });
        json!({ "name": name, "changed": changed })
    })
}

/// The settings as the state gives them: without the plugins' saved states.
fn settings_json(s: &Settings) -> Value {
    // Plugins' saved states are for snapshots, not the panel: left out.
    // (Before the JSON is made: a copy shares them, and each was copied into it, hundreds
    // of kB, to be taken out again.)
    let mut settings = serde_json::to_value(without_states(s)).unwrap_or_default();
    let strip_states = |list: &mut Value| {
        for i in list.as_array_mut().into_iter().flatten() {
            i.as_object_mut().map(|o| o.remove("state"));
        }
    };
    for c in settings["channels"].as_array_mut().into_iter().flatten() {
        strip_states(&mut c["inserts"]);
    }
    strip_states(&mut settings["main"]["inserts"]);
    strip_states(&mut settings["monitor"]["inserts"]);
    // (The FX buses' too: their plugins' states went out with every long poll.)
    for list in ["aux", "groups", "matrix", "fx"] {
        for b in settings[list].as_array_mut().into_iter().flatten() {
            strip_states(&mut b["inserts"]);
        }
    }
    settings
}

/// The virtual soundcheck's status, with each channel kept live by its input.
fn soundcheck_json(sh: &Shared, s: &Settings) -> Option<Value> {
    // (Made with the soundcheck let go: its commands take it.)
    let made = sh
        .soundcheck
        .lock_ok()
        .as_ref()
        .map(crate::record::Soundcheck::status_later)?;
    let mut v = made();
    let live = sh.live.lock_ok().clone();
    v["live"] = json!(
        s.channels
            .iter()
            .enumerate()
            .map(|(i, c)| {
                c.source
                    .unwrap_or(i + 1)
                    .checked_sub(1)
                    .and_then(|k| live.get(k).copied())
                    .unwrap_or(false)
            })
            .collect::<Vec<_>>()
    );
    Some(v)
}

/// The snapshots that hold the IEM mixes too.
fn snapshots_with_iem(sh: &Shared) -> Vec<String> {
    sh.snapshots
        .lock_ok()
        .iter()
        .filter(|(_, x)| x.includes_iem)
        .map(|(k, _)| k.clone())
        .collect()
}

/// The blocks chain `chain`'s plugins weren't done with in time, by the meters `m`.
pub(super) fn chain_late(m: &crate::desk::Meters, chain: u32) -> u64 {
    let n = match crate::desk::chain_strip(chain) {
        Some(k) => m.bus_late.get(k),
        None => m.channel_late.get((chain as usize).wrapping_sub(1)),
    };
    n.copied().unwrap_or(0)
}

/// The plugins' host: running, its latency, errors and restarts, the chains `asleep`, and
/// what each plugin costs.
fn plugins_json(sh: &Shared, plugin_latency: u32, asleep: Vec<u32>, plugin_restarts: u64) -> Value {
    let asleep: Vec<String> = asleep.into_iter().map(plugins::strip_name).collect();
    // What each plugin costs, with its chain's late blocks (the meters' `late`, `bus_late`).
    let times = sh.plugins.times();
    let told: Vec<f64> = times.iter().filter_map(|t| t.block_us()).collect();
    let block_us = (!told.is_empty()).then(|| told.iter().sum::<f64>().round());
    let period_us = sh.said.block() as f64 * 1e6 / f64::from(sh.rate);
    let m = sh.said.meters();
    let late = |chain: u32| chain_late(&m, chain);
    json!({
        "running": sh.plugins.running(),
        // The strips whose plugins aren't run now, the strip being silent.
        "asleep": asleep,
        "latency_ms": plugin_latency as f64 * 1000.0 / f64::from(sh.rate),
        "errors": sh.plugins.errors(),
        "restarts": plugin_restarts,
        // What the host was in when it last crashed.
        "last_crash": sh.plugins.last_crash(),
        // All plugins' mean time a block, added up, and strip by strip.
        "block_us": block_us,
        "strips": plugins::listed_times(&times, period_us, late),
    })
}

/// The switchers' outputs as desk inputs, and the ones on this machine.
fn switcher_inputs_json(
    switchers: &crate::switchers::Saved,
    here: &std::collections::BTreeSet<String>,
    s: &Settings,
) -> Value {
    json!({
        "on": switchers.on,
        "outputs": switchers.outputs.iter().map(|(name, k)| json!({
            "name": name,
            "short": crate::switchers::short_name(name),
            "inputs": k.inputs.map(|p| [p[0] + 1, p[1] + 1]),
            "here": here.contains(name),
            "takes_feed": k.takes_feed,
            "feed": switchers.feeds.get(name),
            "feed_outputs": switchers.feeds.get(name)
                .and_then(|b| feed_outputs(s, b)).map(|[l, r]| [l + 1, r + 1]),
        })).collect::<Vec<_>>(),
    })
}

/// The snapshots' names in their order (§M.28): those in the order set first, the rest
/// after by name.
pub(super) fn ordered_snapshots(sh: &Shared) -> Vec<String> {
    let names: Vec<String> = sh.snapshots.lock_ok().keys().cloned().collect();
    let order = sh.snapshot_order.lock_ok().clone();
    let first: Vec<String> = order.into_iter().filter(|n| names.contains(n)).collect();
    let rest = names.into_iter().filter(|n| !first.contains(n));
    first.iter().cloned().chain(rest).collect()
}

/// Where a desk input's sound comes from (§M.28.3).
#[derive(
    Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct InputSource {
    /// The desk input, from 1.
    pub input: usize,
    /// `idn` (a route of the site's routing matrix), `net` (a network-audio device's
    /// channels used directly, R.33) or `card` (a sound card); null: nothing feeds it.
    pub kind: Option<String>,
    /// In words, as `input_names` ("Stage box 13", "Net 5").
    pub label: String,
    /// What feeds it here: the IDN transmitter (`HOST (name)`), the network-audio device
    /// or the sound card; and its channel there (from 1).
    pub via: Option<String>,
    pub via_channel: Option<u32>,
    /// The machine sending it (an IDN route).
    pub machine: Option<String>,
    /// Where its name was found (an IDN route): `site` (the Discovery Server's list) or
    /// `local_network` (mDNS; in a site, as the list doesn't have it: it gets none of the
    /// site's encryption). Absent until it was found, and for a source that is no route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_by: Option<String>,
    /// Where the sound starts, where known: a network device's channel ("Stage Box Left",
    /// "Mic 5"), a sound card's input, a desk's bus.
    pub origin: Option<InputOrigin>,
    /// Who is talking on it now, by name, when its transmitter says (`<idn_talkers>` in
    /// its metadata: an IDN Voice channel's program output); empty while nobody is.
    /// Absent for a source that never said; forgotten when its route goes, or when its
    /// transmitter hasn't said it again for 5 s (it repeats it every 2 s).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talkers: Option<Vec<String>>,
    /// Each talker's lasting id beside [`InputSource::talkers`], in the same order (the
    /// `id` of its `<talker>`: a handset's `handset:<id>` or `driver:<id>`, a site user's
    /// name): the same through a rename, apart from a namesake. Null for a talker its
    /// sender gave none (a guest, an older sender). Present exactly when `talkers` is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talkers_ids: Option<Vec<Option<String>>>,
}

/// A device and its channel, where a desk input's sound starts (§M.28.3).
#[derive(
    Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct InputOrigin {
    /// `network_device`, `sound_card`, `desk`, `program`, … (as the sender said).
    pub kind: String,
    pub device: String,
    /// The channel's name there ("Mic 5", "In 3", "Main L"); "" where not said.
    pub channel: String,
}

/// The state's `clock`: what the desk's blocks are led by, and which clock is gone by.
fn clock_json(source: &str) -> Value {
    let clock = idn_open_protocol::node::clock::in_use();
    let mut v = json!({"source": source, "in_use": clock.name()});
    if let Some(s) = clock.held_s() {
        v["held_s"] = json!(s);
    }
    v
}

/// The desk's state (`GET /api/v1/state`, §M.5), typed: its schema is
/// `GET /api/v1/state_schema` (refactor 4). A bus's or an IEM mix's token sees a part of
/// it ([`Console::state_for`]).
#[derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct DeskState {
    /// Moves with every change.
    pub version: u64,
    pub name: String,
    /// Its receiver takes routes from the routing matrix (with an IDN Node).
    pub routable: bool,
    /// The settings (`Settings`, without the plugins' saved states).
    pub settings: Value,
    /// The internal buses' channels (output patch `bus:J`), and the desk outputs.
    pub buses: Value,
    /// Each bus channel's number in the output patch (`bus:J`): its own, as the meters
    /// number it (an outside numbering kept the numbers of before 2026-11-08 until code
    /// review).
    pub bus_ext: Vec<usize>,
    /// Each desk output's label.
    pub outputs: Vec<String>,
    /// Desk inputs.
    pub inputs: usize,
    /// Channels in use (their input routed, not hidden); the others are parked.
    pub active: Vec<bool>,
    /// The snapshot last saved or recalled, and whether the desk has changed since.
    pub snapshot: Value,
    pub locked: bool,
    /// Each bus strip's name.
    pub bus_names: Vec<String>,
    /// Each desk input's source in words.
    pub input_names: Value,
    /// Each desk input's source, typed: what feeds it here and, where known, the device
    /// and channel its sound starts at (§M.28.3).
    pub input_sources: Vec<InputSource>,
    /// Each channel's backup input in use.
    pub on_b: Vec<bool>,
    /// The channel presets' names.
    pub presets: Vec<String>,
    /// The plugin host: running, latency, errors, restarts, the strips whose plugins sleep
    /// (§M.6), what each plugin costs (`strips`).
    pub plugins: Value,
    /// The snapshots' names, in the order set (§M.28), the rest after by name.
    pub snapshots: Vec<String>,
    /// The switcher audio follows video hears (§M.12).
    pub afv: Value,
    /// Switchers' outputs as desk inputs (§M.17).
    pub switcher_inputs: Value,
    /// A recording in progress (§M.13).
    pub record: Value,
    /// The virtual soundcheck (§M.13).
    pub soundcheck: Value,
    /// Whether this is an offline desk (§M.33): it plays recordings and makes exports,
    /// and has no output on the network but the endpoints it was given.
    pub offline: bool,
    /// An offline desk's exports: the one under way, those waiting, the last one's end;
    /// null on any other desk.
    pub render: Option<Value>,
    /// The desk started without the IDN Node, whose encryption it uses: its IDN outputs take
    /// no receiver (they would be unencrypted) until the Node answers.
    #[serde(default)]
    pub waiting_for_node: bool,
    /// Whether a source the site's Discovery Server doesn't have is looked for on the local
    /// network, as it holds now (the settings' `mdns_fallback`, null where the desk goes by
    /// how it was started).
    #[serde(default)]
    pub mdns_fallback: bool,
    /// The track player (§M.32): its set list, where it is, its unpatched roles; null while
    /// nothing is loaded.
    pub player: Value,
    /// Mix moves (§M.35): `{recording, count, play, record, ignore, dropped}` for the
    /// recording being made (a live desk) or the one loaded (an offline desk); null with
    /// neither.
    pub moves: Value,
    /// An offline desk's edit list open on the loaded recording (§M.37): `{name, rev,
    /// seconds, can_undo, can_redo, undo, redo, store}` (`undo`, `redo`: the descriptions
    /// of the steps an undo or a redo would do now; `store`: `"local"` or `"library"`);
    /// null with none.
    pub edit: Value,
    /// Who is on the desk's OSC port (§M.38): `{port, open, clients, subscribers}`, the
    /// port (null with OSC off), whether any sender on the network is listened to (no
    /// allow list), the senders remembered and the subscribers, counted. It
    /// changes as a sender comes or goes or a subscription starts or ends, never for a
    /// message; `osc_clients` lists them.
    pub osc: Value,
    pub recordings_dir: String,
    /// Receivers of the desk's output.
    pub receivers: Value,
    /// Blocks of sound that receivers of the desk's output and its endpoints didn't get, since
    /// those were made, counted for each receiver: it was behind, or this machine can't send to
    /// all of them in time.
    #[serde(default)]
    pub receivers_sound_lost: u64,
    /// How many threads send the sound of the desk's output now, or of the endpoint that has the
    /// most: one, and more while that has too much to do.
    #[serde(default)]
    pub sound_threads: usize,
    /// Who listens to each output (§M.28): `{"desk": [...], "<endpoint id>": [...]}`, each
    /// receiver `{name, kind, transport}` (`kind`: `program`, `sound_card`, `asio_driver`,
    /// `network_device`, `desk`, `switcher` or `other`).
    pub listeners: Value,
    /// Sound cards in use (R.26).
    pub cards: Value,
    /// A network-audio device used directly (R.33): its state, or null.
    pub network_audio: Value,
    /// A block's processing time, ms.
    pub block_ms: f64,
    /// Samples a block the desk runs now (the settings' `block` from its next start).
    pub block: usize,
    /// The rate it runs at now (the settings' `rate` from its next start; §N.40).
    pub rate: u32,
    /// Started with `--rate` (the desk in a network device's rings): its own setting
    /// isn't used.
    pub rate_fixed: bool,
    /// Banks of four channels at rest (§M.24).
    pub resting_banks: Value,
    pub late_blocks: u64,
    pub out_dropped: u64,
    pub clock_realtime: bool,
    /// The clock running (a block within the last second; true before it starts).
    pub clock_alive: bool,
    /// Its restarts after a panic.
    pub clock_restarts: Value,
    /// What the desk's clock follows (R.26): `source` ("site": the site clock leads; "card":
    /// without one, the input card; "own": without either, this machine's clock); `in_use`,
    /// which clock is known from the IDN Node ("site"; "held": the site's as last heard, with
    /// `held_s`, for how many seconds; "own": this machine's, as the Node gives it; "none").
    pub clock: Value,
    /// The latest a block started after its time, the worst over 10 s.
    pub start_late_ms_worst_10s: f64,
    /// The desk's clock: the sample frames it has run since the desk started, at `rate`
    /// (blocks processed, and those passed on silent while an export has the desk; not
    /// those skipped after a stall, `late_blocks`). Place things in desk time by it.
    pub samples_run: u64,
    /// How often and how far the desk fell behind real time since it started (§M.39).
    pub behind: BehindState,
    /// How often its clock's thread was woken late since it started (§M.39).
    pub clock_held: ClockHeldState,
    /// How fine its clock's timed wait is (§M.39): "system" (not Windows: the system's own,
    /// fine as it is); on Windows "high_resolution", or without that "1ms" or "coarse" (steps
    /// of up to 15.6 ms: blocks start late by them); null before the clock runs.
    pub clock_timer: Option<String>,
    /// Its sources' figures: each routed transmitter's (`tx`) and each in-process feed's
    /// (`feed`), played by the numbers of its samples: the delay it is played at
    /// (`delay_ms`) and needs (`target_ms`), its `missing_samples`, how its time is known
    /// (`clock`), whether it is `away`.
    pub lanes: Value,
    /// The starters built in (§M.20).
    pub starters: Value,
    /// The channel count from the next start, when another (§M.28).
    pub channels_next: Option<usize>,
    /// `restart` can start it again (run by the IDN Node).
    pub restartable: bool,
    /// The round trip, calculated and last measured (§M.28.2).
    pub latency: Value,
    /// Each channel's X32 preamp, or null (§M.23.1).
    pub preamp: Value,
    /// The X32 itself (§M.23.1).
    pub x32: Value,
    /// In-ear monitoring (§M.26): the flow's channels, the mixes, the phones.
    pub iem: Value,
    /// The named output endpoints as published (§M.28).
    pub endpoints: Value,
    /// What is wrong now (§M.27).
    pub problems: Vec<Value>,
    /// Feedback detection (§M.31): `{"buses": [{strip, bus, name, mode, rings: [{hz,
    /// level_db}], notches: [{hz, depth_db}]}]}`, each bus watched (and any still holding
    /// notches).
    pub feedback: Value,
    /// Blocks over their time.
    pub slow_blocks: Value,
    /// Those blocks by why: `{work, not_run, waited, plugins}`: more processor time than the
    /// block's own; the clock's thread not run; the wait for the desk's lock; the wait for
    /// the plugin host's results. (Where the
    /// system doesn't say a thread's processor time, a block is `not_run` until several in
    /// a row were over their time, and `work` from then on.)
    pub slow_blocks_by: Value,
    /// The snapshots that hold the IEM mixes.
    pub snapshots_iem: Vec<String>,
    /// Worked out from the rest (`describe`): what a client would otherwise compute.
    #[serde(flatten)]
    pub derived: Derived,
}

/// How the desk fell behind real time since it started (the state's `behind`, §M.39).
///
/// A block is behind when its processing starts more than `threshold_ms` (the desk's
/// `behind_ms`) after it was due: the moment the clock the desk follows reached its first
/// frame (that clock's start plus the frames before it at the desk's rate). Blocks skipped
/// after a stall are behind by how late the first of them was. Not counted: the block, or
/// the blocks skipped, just as site time stepped, and those an export runs while it has
/// the desk.
#[derive(
    Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct BehindState {
    /// The desk's last block was behind.
    pub now: bool,
    /// Times the desk fell behind: blocks behind one after another count once; a block on
    /// time ends it.
    pub count: u64,
    /// The latest any block behind started, ms.
    pub worst_ms: f64,
    /// The latest a block started in the newest time behind (the one going on, if it
    /// still is), ms; 0 before the first.
    pub last_ms: f64,
    /// The desk's time spent behind: the blocks behind and those skipped, as time at its
    /// rate, ms.
    pub total_ms: f64,
    /// The desk's `behind_ms` now.
    pub threshold_ms: f64,
}

/// How often the thread of the desk's clock was not run when it was time (the state's
/// `clock_held`, §M.39): it woke later than it had asked to by more than a block, and by a
/// millisecond or more. Something else had its CPU (another program's real-time thread, or
/// the machine itself: a virtual machine's host), or the system's timer is coarse
/// (`clock_timer`).
#[derive(
    Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
pub struct ClockHeldState {
    /// Times since the desk started.
    pub count: u64,
    /// The latest of them, ms after its time (0: none), and the CPU it then ran on, from 0
    /// (null: none yet, or not Linux).
    pub worst_ms: f64,
    pub worst_cpu: Option<u32>,
    /// The newest of them.
    pub last_ms: f64,
    pub last_cpu: Option<u32>,
}

/// The state's values worked out from the rest (`engine/describe.rs`).
#[derive(Default, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct Derived {
    /// Each strip's kind, name, number and place (channels, buses).
    #[serde(default)]
    pub strips: Value,
    /// How many channels, inputs, outputs, buses of each kind.
    #[serde(default)]
    pub desk_sizes: Value,
    /// The matrix mixes' sources (main, aux, groups, FX), by name.
    #[serde(default)]
    pub matrix_sources: Value,
    /// A channel is soloed.
    #[serde(default)]
    pub any_solo: Value,
    /// Each user button lit or not.
    #[serde(default)]
    pub buttons_lit: Value,
    /// The DSP's load: a block's processing time against the block's own time, %.
    #[serde(default)]
    pub dsp_load_pct: Value,
    /// Beside it, all plugins' time a block added up, against the block's own time, %. It can
    /// be over 100: each strip's plugins run on a thread of their own. Null without any.
    #[serde(default)]
    pub plugins_load_pct: Value,
    /// Through the desk: a block, its plugins and the noise suppression, ms.
    #[serde(default)]
    pub latency_ms: Value,
    /// Settings that take effect from the next start differ from how it runs.
    #[serde(default)]
    pub pending_restart: Value,
    /// Which.
    #[serde(default)]
    pub restart_for: Value,
}

/// [`DeskState`]'s JSON schema.
pub fn state_schema() -> Value {
    schemars::schema_for!(DeskState).to_value()
}
