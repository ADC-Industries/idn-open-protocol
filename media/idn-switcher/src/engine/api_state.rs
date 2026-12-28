//! The switcher's state as the API reads it.

use super::*;
// The state's typed parts: built as their types, so the state and its schema agree.
use crate::service::state_schema as t;

impl Switcher {
    /// The state as every client reads it: the secrets in its inputs' addresses (a
    /// camera's password, a key) hidden, `user:***@`, `token=***`.
    pub fn state(&self) -> Value {
        self.state_as(false)
    }

    /// The state for what is kept in the switcher's own folder: addresses whole, and each
    /// input's `uid`. Never for a client.
    pub(crate) fn state_to_keep(&self) -> Value {
        self.state_as(true)
    }

    fn state_as(&self, to_keep: bool) -> Value {
        let sh = &self.shared;
        let s = sh.state.lock_ok().clone();
        // Tally: what program and preview show, through their scenes (§S.23), by the one
        // rule.
        let (on_air, on_preview) = {
            let inputs = sh.inputs.lock_ok().clone();
            let scenes = effective_scenes(sh);
            on_air_and_preview(&s, &scenes, &facts_of(sh, &inputs))
        };
        let inputs: Vec<Value> = sh
            .inputs
            .lock_ok()
            .values()
            .map(|i| input_state(sh, i, &on_air, &on_preview, to_keep))
            .collect();
        let tiles: Vec<Value> = self
            .multiview_layout()
            .iter()
            .map(crate::multiview::TileSpec::to_json)
            .collect();
        let global_layers: Vec<t::Layer> = sh
            .layers
            .globals
            .lock_ok()
            .values()
            .map(t::Layer::from)
            .collect();
        let timers: Vec<Value> = timers_json(sh);
        let captions = captions_state(sh);
        // The stream sound's input buffer (its underruns are gaps in the sound), with
        // whether it is locked to its source (idn-clock.md §C.3): the heard input's (in a
        // scene, its loudest input's), or, while the stream takes the sound routed to the
        // program's pair (a desk's mix, §S.26), that sound's lane (null before: a lab
        // check). Each routed lane too (the program's and the mixes' feeds), by sender.
        let heard = sh.sound.heard.lock_ok().clone();
        let lane_json = program_lane_json(sh, &s, &heard);
        let routed_lanes: Vec<Value> = routed_lanes_json(sh);
        let feeds: Vec<t::Feed> = feeds_state(sh);
        let mut state = json!({
            // (The public version: the timers' seconds moving on count, see `version`.)
            "version": s.version + sh.titling.timer_ticks.load(Ordering::Relaxed),
            "multiview": {
                "tiles": tiles,
                "output": sh.mv.multiview_out.lock_ok().is_some(),
                "custom": sh.mv.multiview_layout.lock_ok().is_some(),
            },
            "format": t::Format {
                width: sh.cfg.width as u32,
                height: sh.cfg.height as u32,
                fps: (sh.cfg.fps.0, sh.cfg.fps.1),
            },
            "name": sh.cfg.name,
            "inputs": inputs,
            "program": s.program,
            "preview": s.preview,
            // A wipe's soft edge; a luma wipe's pattern input, soft edge and direction.
            "transition": t::Transition {
                kind: s.kind.name().to_owned(),
                duration: s.duration as f64,
                position: s.position as f64,
                running: s.running,
                soft: wipe_soft(s.kind),
                luma: luma(s.kind),
            },
            "mixes": mixes_state(&s),
            "stingers": s.stingers.iter().map(|st| st.as_ref().map(|st| t::Stinger {
                input: st.input,
                duration: st.duration as f64,
                cut: st.cut as f64,
            })).collect::<Vec<_>>(),
            "global_layers": global_layers,
            "ftb": t::Ftb { on: s.ftb, level: s.ftb_level as f64 },
            "audio": self.audio_state(&s, lane_json, routed_lanes, &heard),
            // The desks' feeds taken (§S.26), by this switcher's output.
            // `linked`: the desk heard from in the last 5 s (§S.37: its loss an event).
            "feeds": feeds,
            "captions": captions,
            "monitor": t::Monitor {
                preview: s.monitor.preview,
                solo: s.monitor.solo.clone(),
                volume_db: s.monitor.volume_db as f64,
                mute: s.monitor.mute,
                card: s.monitor.card.clone(),
                card_status: Some(json!(self.monitor_card_status())).filter(|v| !v.is_null()),
            },
            "receivers": sh.outs.program_out.receivers(),
            // Announced on the network (§S.2); off: running, found by no receiver.
            "published": sh.outs.program_out.listed(),
            "compositor": *sh.comp.compositor.lock_ok(),
            // An HDR program (§S.34): where its pictures are made HDR.
            "hdr_path": match sh.comp.hdr_path.load(Ordering::Relaxed) {
                1 => "gpu",
                2 => "cpu",
                _ => "",
            },
            "chroma": self.chroma_status(&s),
            "triggers": triggers_json(&s),
            "timers": timers,
            "frame_ms": sh.clock.frame_us.load(Ordering::Relaxed) as f64 / 1000.0,
            // Where the last frame's time went: compositing (with the inputs' pictures
            // scaled, on the CPU path), the multiview, sending.
            "frame_parts_ms": {
                "compose": sh.clock.parts[0].load(Ordering::Relaxed) as f64 / 1000.0,
                "multiview": sh.clock.parts[1].load(Ordering::Relaxed) as f64 / 1000.0,
                "send": sh.clock.parts[2].load(Ordering::Relaxed) as f64 / 1000.0,
            },
            // On the GPU, what composing was: pictures written up for it (all that
            // changed), waiting for it (the last frame's pass), the program read back.
            "gpu_ms": {
                "upload": sh.clock.gpu_parts[0].load(Ordering::Relaxed) as f64 / 1000.0,
                "wait": sh.clock.gpu_parts[1].load(Ordering::Relaxed) as f64 / 1000.0,
                "read": sh.clock.gpu_parts[2].load(Ordering::Relaxed) as f64 / 1000.0,
            },
            // The scenes drawn on the GPU this frame, likewise (before composing).
            "scene_gpu_ms": {
                "upload": sh.clock.scene_parts[0].load(Ordering::Relaxed) as f64 / 1000.0,
                "wait": sh.clock.scene_parts[1].load(Ordering::Relaxed) as f64 / 1000.0,
                "read": sh.clock.scene_parts[2].load(Ordering::Relaxed) as f64 / 1000.0,
            },
            "frame_ms_worst_10s": sh.clock.worst.lock_ok().last.0 as f64 / 1000.0,
            "start_late_ms_worst_10s": sh.clock.worst.lock_ok().last.1 as f64 / 1000.0,
            "late_frames": sh.clock.late.load(Ordering::Relaxed),
            "late_sound_lost_ms": sh.clock.late_sound.load(Ordering::Relaxed) * 1000
                / u64::from(sh.rate().max(1)),
            // What the frame clock follows: "site" (the site's time: frames at the same
            // moments and rate on every machine of the site) or "own".
            "clock_source": *sh.clock.source.lock_ok(),
            // The setting in force: "auto" (the site's time while usable) or "own" (set,
            // or held there by `IDN_SWITCHER_CLOCK=own` whatever is set).
            "clock": if sh.clock.own_forced || sh.clock.own_clock.load(Ordering::Relaxed) { "own" } else { "auto" },
            // The frame synchroniser's setting (on unless set off).
            "frame_sync": sh.clock.frame_sync.load(Ordering::Relaxed),
            // The frame clock running (a frame within the last 2 s; true before it starts),
            // and its restarts after a panic.
            "clock_alive": !sh.clock.frame_beat.started() || sh.clock.frame_beat.alive(std::time::Duration::from_secs(2)),
            "clock_restarts": sh.clock.frame_beat.restarts(),
        });
        // The preview output's pictures its thread had no time for.
        state["preview_dropped_frames"] = json!(sh.outs.preview_dropped.load(Ordering::Relaxed));
        // Its outputs take no receiver: the Node hasn't answered yet.
        state["waiting_for_node"] = json!(sh.waits_for_node());
        state
    }

    /// The state's `audio`: where the stream's sound comes from and how it is taken,
    /// with its lanes (`lane_json`, `routed_lanes`) and the inputs `heard`.
    fn audio_state(
        &self,
        s: &State,
        lane_json: Option<Value>,
        routed_lanes: Vec<Value>,
        heard: &[(u32, f32)],
    ) -> Value {
        let sh = &self.shared;
        json!({
            "source": match &s.audio {
                AudioSource::None => json!("none"),
                AudioSource::FollowProgram => json!("program"),
                AudioSource::Input(id) => json!({"input": id}),
                AudioSource::Routed => json!("routed"),
                // (Wider than u16: channel 65535 from 0 is 65536.)
                AudioSource::Card { device, first } => json!({"card": device, "first": u32::from(*first) + 1}),
            },
            "routable": sh.routing.router.lock_ok().is_some(),
            "gain_db": s.gain_db,
            "card": self.card_status(),
            "delay_ms": s.delay_ms,
            "denoise": s.audio_denoise,
            "take_feed": s.take_feed,
            // The stream sound's input buffer (its underruns are gaps in the sound)
            // and whether it is locked to its source.
            "lane": lane_json,
            // Each sender's routed sound while it is taken (the program's, the mixes'
            // feeds): locked, or corrected and by how much.
            "routed_lanes": routed_lanes,
            // Each pair with sound routed to it, lined up with the picture: how late its
            // desk's processing has it, how long it is held back here, and what of the
            // lateness `delay_ms` was too short to take in.
            "desk_sound": desk_sound_json(sh, s),
            // The inputs heard (a scene's several), each at its level, loudest first.
            "heard": heard.iter().map(|&(id, g)| json!({
                "id": id,
                "gain_db": if g > 0.0 { (20.0 * g.log10() * 10.0).round() / 10.0 } else { -144.0 },
            })).collect::<Vec<_>>(),
        })
    }

    /// The compositor's chroma for the state (§S.2a): the setting in `s`, the mode in use
    /// and why, and the program output's pictures as last sent.
    fn chroma_status(&self, s: &State) -> t::Chroma {
        // (The reason's text made here, with the inputs' labels, not each frame.)
        let why = super::chroma_choice::chroma_why(&self.shared);
        let run = self.shared.comp.chroma.lock_ok();
        t::Chroma {
            setting: s.chroma.setting.name().to_owned(),
            graphics_422: s.chroma.graphics_422,
            hold_s: s.chroma.hold_s as f64,
            mode: run.chooser.mode().name().to_owned(),
            why,
            switches: run.chooser.switches(),
            program_out: run.sent.name().to_owned(),
        }
    }
}

/// One input as the state has it (`on_air`, `on_preview`: the tally); `to_keep`: as
/// [`Switcher::state_to_keep`] has it.
fn input_state(
    sh: &Shared,
    i: &Arc<Slot>,
    on_air: &std::collections::BTreeSet<u32>,
    on_preview: &std::collections::BTreeSet<u32>,
    to_keep: bool,
) -> Value {
    let (w, h) = i
        .pics
        .latest
        .lock_ok()
        .as_ref()
        .map_or((0, 0), |f| (f.width, f.height));
    let mut v = serde_json::to_value(t::Input {
        id: i.id,
        label: i.label.lock_ok().clone(),
        source: input_source(sh, i),
        connected: i.status.connected.load(Ordering::Relaxed),
        // Receiving now (§S.3): in use (or kept active); else disconnected.
        active: i.link.active.load(Ordering::Relaxed),
        keep_active: i.link.keep_active.load(Ordering::Relaxed),
        on_air_snapshot: i
            .on_air_snapshot
            .lock_ok()
            .as_ref()
            .map(|(d, s)| json!({"desk": d, "snapshot": s})),
        width: w as u32,
        height: h as u32,
        small: i.link.small(),
        fps: i.status.fps.load(Ordering::Relaxed) as f64 / 100.0,
        grid_skipped: i.status.off_grid.load(Ordering::Relaxed),
        frame_sync_ms: f64::from(i.pics.sync_us.load(Ordering::Relaxed)) / 1000.0,
        frame_sync_sound_ms: f64::from(i.sound.sync_held_us.load(Ordering::Relaxed)) / 1000.0,
        // Left out by its receiver above the program's rate (its own count,
        // this connection's).
        thinned: {
            // (In a block: the lock let go before the next field takes it
            // again; one statement holding it twice never returned.)
            let input = i.link.input.lock_ok();
            input.as_ref().map_or(0, |x| x.stats().thinned) as u64
        },
        delay: {
            let (picture_ms, sound_ms) = delays_of(i);
            let sound = input_lined_up(i);
            let (pictures, bytes) = held_now(i);
            let mb = |b: usize| (b as f64 / 1_048_576.0 * 10.0).round() / 10.0;
            t::InputDelay {
                picture_ms,
                sound_ms,
                desk_late_ms: hundredths(sound.late_ms),
                desk_short_ms: hundredths(sound.short_ms),
                held: pictures as u32,
                held_mb: mb(bytes),
                held_mb_most: mb(i.pics.held_most),
                hold_ms: picture_hold_ms(i),
                reached_ms: i.pics.reached_ms.load(Ordering::Relaxed),
                cut_short: cut_by(i).map(|c| c.name().to_owned()),
            }
        },
        camera: sh.cams.cameras.lock_ok().get(&i.id).map(|c| {
            // A VISCA camera's replies; none to read over the control channel.
            let replies = c.visca.as_ref().map(|l| l.status());
            json!({
                "control": c.control.to_json(),
                "preset": c.last_preset,
                "error": c.error,
                "reply": replies.map(|r| r.reply_json()),
                "answering": replies.map(|r| r.answering),
            })
        }),
        ptz_capable: i.status.ptz_capable.load(Ordering::Relaxed),
        // How its pictures are decoded, and the receiver's last error (30 s).
        decode: decode_state(
            i.status.decode_path.load(Ordering::Relaxed),
            *i.status.decoder.lock_ok(),
        )
        .to_owned(),
        error: i
            .status
            .last_error
            .lock_ok()
            .as_ref()
            .filter(|(at, _)| at.elapsed() < std::time::Duration::from_secs(30))
            .map(|(_, e)| e.clone()),
        read_back_error: {
            #[cfg(feature = "gpu")]
            {
                i.pics.reads.error()
            }
            #[cfg(not(feature = "gpu"))]
            {
                None
            }
        },
        // Lost while in use (§S.37): why, and the attempts to reach it since.
        lost: i.status.lost.lock_ok().clone(),
        attempts: {
            // (In a block: the lock let go before the next field takes it
            // again; one statement holding it twice never returned.)
            let input = i.link.input.lock_ok();
            input.as_ref().map_or(0, |x| x.stats().retries) as u64
        },
        data: sh.titling.title_data.lock_ok().get(&i.id).map(|d| {
            json!({
                "row": d.row,
                "rows": d.rows.len(),
                "columns": d.rows.first().map_or(Vec::new(), |r| r.keys().cloned().collect()),
                "advancing": d.advancing,
                "error": d.error,
                "read": d.read_at.is_some(),
            })
        }),
        filters: i.pics.filters.lock_ok().as_ref().map_or(Vec::new(), |c| {
            c.items().iter().map(crate::filter::Item::to_json).collect()
        }),
        // Tally: shown on program (on air) or on preview, itself or in a scene.
        program: on_air.contains(&i.id),
        preview: on_preview.contains(&i.id),
        chroma: crate::chroma::Native::from_code(i.status.chroma_in.load(Ordering::Relaxed))
            .name()
            .to_owned(),
        summary: None,
    })
    .unwrap_or_default();
    if to_keep {
        v["uid"] = json!(*i.uid.lock_ok());
    } else {
        crate::address::hide_addresses(&mut v);
    }
    v
}

/// Where an input's pictures come from, with what its source is doing now.
fn input_source(sh: &Shared, i: &Arc<Slot>) -> t::InputSource {
    match i.source() {
        Source::Network(n) => t::InputSource {
            network: Some(n.clone()),
            ..Default::default()
        },
        Source::Colour(c) => t::InputSource {
            colour: Some(c.to_hex()),
            ..Default::default()
        },
        Source::Still { path, .. } => t::InputSource {
            picture: Some(path.clone()),
            ..Default::default()
        },
        Source::Feed => t::InputSource {
            feed: Some(true),
            ..Default::default()
        },
        // (Why is the service's to say.)
        Source::Waiting => t::InputSource {
            waiting: Some(String::new()),
            ..Default::default()
        },
        Source::Delay { input, by_ms } => t::InputSource {
            delay: Some(json!({ "input": input, "ms": by_ms })),
            ..Default::default()
        },
        Source::Scene => t::InputSource {
            scene: Some(t::Scene {
                items: sh
                    .layers
                    .scenes
                    .lock_ok()
                    .get(&i.id)
                    .map_or(Vec::new(), |v| v.iter().map(t::Layer::from).collect()),
            }),
            ..Default::default()
        },
        Source::Ptz { camera, preset } => t::InputSource {
            ptz: Some(json!({"camera": camera, "preset": preset})),
            ..Default::default()
        },
        Source::Virtual { input, .. } => {
            let run = sh.cams.views.lock_ok().get(&i.id).copied();
            let (v, moving) = run.map_or((View::WHOLE, false), |r| r.now());
            let to = run.map_or(View::WHOLE, |r| r.to);
            let r = crate::json_num::r4;
            t::InputSource {
                r#virtual: Some(json!({
                    "input": input,
                    "view": {"x": r(v.x), "y": r(v.y), "zoom": r(v.zoom)},
                    "to": {"x": r(to.x), "y": r(to.y), "zoom": r(to.zoom)},
                    "moving": moving,
                })),
                ..Default::default()
            }
        }
        Source::Title => t::InputSource {
            title: Some(
                sh.titling
                    .titles
                    .lock_ok()
                    .get(&i.id)
                    .map_or(json!({"layers": []}), crate::title::Title::to_json),
            ),
            ..Default::default()
        },
        Source::Slideshow(show) => {
            let ctl = sh.media.slides.lock_ok().get(&i.id).cloned();
            let run = ctl.as_ref().map(|c| {
                let r = c.run.lock_ok();
                json!({"index": r.index, "picture": r.order.get(r.index),
                       "playing": r.playing, "ended": r.ended, "error": r.error})
            });
            t::InputSource {
                slideshow: Some(json!({
                    "pictures": show.pictures, "every": show.every,
                    "fade": show.fade, "loop": show.looped,
                    "shuffle": show.shuffle, "now": run,
                })),
                ..Default::default()
            }
        }
    }
}

/// The titles' timers, each with its value now.
fn timers_json(sh: &Shared) -> Vec<Value> {
    let now = crate::clock::local_now();
    sh.titling.timers.lock_ok().iter().map(|(name, t)| {
        let (secs, ended) = t.value(&now);
        json!({
            "name": name,
            "mode": match t.mode {
                TimerMode::Down(d) => json!({"down": d.as_secs_f64()}),
                TimerMode::Up => json!("up"),
                TimerMode::Until { hour, minute } => json!({"until": format!("{hour:02}:{minute:02}")}),
            },
            "running": t.since.is_some(),
            "ended": ended || t.ended,
            "seconds": secs,
            "value": crate::clock::duration_text(secs),
        })
    }).collect::<Vec<_>>()
}

/// The captions' settings and what is shown and waiting.
fn captions_state(sh: &Shared) -> t::Captions {
    let c = sh.captions.lock_ok();
    t::Captions {
        on: c.on,
        clear_after: c.clear_after,
        recent: c.recent.iter().map(|x| json!(x)).collect(),
        waiting: c.captioner.pending() as u64,
        from: (!json!(c.from).is_null()).then(|| json!(c.from)),
    }
}

/// The stream sound's input buffer: the routed sound's lane while the stream takes it,
/// else the heard input's (the first of `heard`); `None` before there is one.
fn program_lane_json(sh: &Shared, s: &State, heard: &[(u32, f32)]) -> Option<Value> {
    let routes = sh
        .routing
        .receiver
        .lock_ok()
        .as_ref()
        .map(|rx| rx.routes())
        .unwrap_or_default();
    // (As the frame's sound takes it, `ProgramSound::frame`. The routed lanes' lock
    // taken alone, after the inputs' are let go.)
    let lane = if program_takes_routed(s, &routes) {
        program_sender(&routes).and_then(|tx| {
            let st = sh.routing.routed.lock_ok().get(tx)?.stats();
            Some((json!({"routed": tx}), st))
        })
    } else {
        heard.first().map(|h| h.0).and_then(|i| {
            let slot = sh.inputs.lock_ok().get(&i).cloned()?;
            let st = slot.sound.lane.lock_ok().as_ref()?.stats();
            Some((json!({"input": i}), st))
        })
    };
    lane.map(|(from, st)| {
        json!({
            "from": from,
            "underruns": st.underruns, "pauses": st.pauses,
            "held_silent": st.held_silent,
            "target_ms": st.target_ms, "margin_ms": st.margin_ms,
            "fill_ms": st.fill_ms, "source_block_ms": st.source_block_ms,
            "dropped_ms": st.dropped_ms,
            "by_time": st.by_time,
            "lock": st.lock_state().json(),
        })
    })
}

/// Each sender's routed sound lane, locked or corrected.
fn routed_lanes_json(sh: &Shared) -> Vec<Value> {
    sh.routing
        .routed
        .lock_ok()
        .iter()
        .map(|(tx, l)| {
            let st = l.stats();
            json!({"from": tx, "by_time": st.by_time, "lock": st.lock_state().json()})
        })
        .collect()
}

/// A wipe's soft edge.
fn wipe_soft(k: Kind) -> Option<f64> {
    match k {
        Kind::Wipe(_, soft) => Some(soft as f64),
        _ => None,
    }
}

/// A luma wipe's pattern input, soft edge and direction.
fn luma(k: Kind) -> Option<Value> {
    match k {
        Kind::Luma {
            pattern,
            soft,
            invert,
        } => Some(json!({"pattern": pattern, "soft": soft, "invert": invert})),
        _ => None,
    }
}

/// The desks' feeds taken, by this switcher's output.
fn feeds_state(sh: &Shared) -> Vec<t::Feed> {
    let desks = sh.routing.desks.lock_ok();
    sh.routing
        .feeds
        .lock_ok()
        .iter()
        .map(|(out, f)| t::Feed {
            output: json!(out),
            desk: f.desk.clone(),
            channels: [f.ch[0] as u32 + 1, f.ch[1] as u32 + 1],
            linked: desks.get(&f.desk).is_some_and(|(_, at)| heard_lately(*at)),
        })
        .collect()
}

/// The mixes, each with its buses and transition.
fn mixes_state(s: &State) -> Vec<t::Mix> {
    s.mixes
        .iter()
        .map(|(id, m)| t::Mix {
            id: *id,
            name: m.name.clone(),
            slot: m.slot as u32 + 1,
            width: m.width as u32,
            height: m.height as u32,
            // (A following mix: the program's buses.)
            program: if m.follow { s.program } else { m.program },
            preview: if m.follow { s.preview } else { m.preview },
            follows_program: m.follow,
            dropped_frames: m.dropped.load(Ordering::Relaxed),
            transition: t::Transition {
                kind: m.kind.name().to_owned(),
                duration: m.duration as f64,
                position: m.position as f64,
                running: m.running,
                soft: wipe_soft(m.kind),
                luma: luma(m.kind),
            },
        })
        .collect::<Vec<_>>()
}

/// The triggers: each one's event and action.
fn triggers_json(s: &State) -> Vec<Value> {
    s.triggers
        .iter()
        .map(|t| {
            json!({
                "on": match &t.on {
                    TriggerEvent::OnAir(id) => json!({"on_air": id}),
                    TriggerEvent::TransitionEnd => json!("transition_end"),
                    TriggerEvent::SlideshowEnd(id) => json!({"slideshow_end": id}),
                    TriggerEvent::TimerEnd(name) => json!({"timer_end": name}),
                },
                "action": match &t.action {
                    TriggerAction::Program(id) => json!({"program": id}),
                    TriggerAction::Preview(id) => json!({"preview": id}),
                    TriggerAction::Cut => json!("cut"),
                    TriggerAction::Ftb { on } => json!({"ftb": on}),
                    TriggerAction::LayerVisible { scene, layer, on } => {
                        json!({"layer_visible": {"scene": scene, "layer": layer, "on": on}})
                    }
                    TriggerAction::Slide { input, action } => json!({"slide": {
                        "input": input, "action": slide_action_name(*action),
                    }}),
                },
            })
        })
        .collect::<Vec<_>>()
}

/// An input's `decode` state: how its pictures are decoded (`path`: 0 none yet, 1 in
/// memory, 2 kept on the GPU, 3 coefficients reconstructed on the GPU), with what decoded
/// compressed video as its decoder says (`decoder`, `VideoIn::decoder`): `vaapi` (kept on
/// the GPU), `vaapi (downloaded)`, `cpu`… SpeedHQ, which says nothing: `cpu` or `gpu`.
pub(super) fn decode_state(path: u8, decoder: &'static str) -> &'static str {
    match (path, decoder) {
        (0, _) => "",
        (3, _) => "gpu-reconstruct",
        (1 | 2, d) if !d.is_empty() => d,
        (2, _) => "gpu",
        _ => "cpu",
    }
}

#[cfg(test)]
mod decode_state_tests {
    use super::decode_state;

    /// It says what really decodes (lab: `cpu` while VA-API decoded and the picture was
    /// downloaded).
    #[test]
    fn an_inputs_decode_state_says_what_decodes() {
        assert_eq!(decode_state(0, ""), "");
        assert_eq!(decode_state(1, ""), "cpu", "SpeedHQ in memory");
        assert_eq!(decode_state(2, ""), "gpu", "SpeedHQ on the GPU");
        assert_eq!(decode_state(3, ""), "gpu-reconstruct");
        assert_eq!(decode_state(1, "vaapi (downloaded)"), "vaapi (downloaded)");
        assert_eq!(decode_state(2, "vaapi"), "vaapi");
        assert_eq!(decode_state(1, "cpu"), "cpu", "software H.264");
    }
}
