//! The desk's commands (the panel's, OSC's, a surface's): the one way in, by name; the changes
//! themselves by area in the child modules. The starters.

use super::*;

mod buttons;
mod outputs;
mod settings;
mod strips;

impl Console {
    /// `snapshot_save` and `preset_save`, `v` their body: the plugins whose state couldn't
    /// be read ([`Console::snapshot_save`]).
    pub(super) fn save_command(&self, cmd: &str, v: &Value) -> Result<Vec<Value>, String> {
        typed::parse(cmd, v)?;
        let name = v["name"].as_str().unwrap_or("");
        if cmd == "preset_save" {
            let n = v["n"].as_u64().ok_or("n: the channel, from 1")?;
            return self.preset_save(name, n as usize);
        }
        // With "include_iem": true, the IEM mixes and marks too (§M.26).
        match &v["include_iem"] {
            Value::Null => self.snapshot_save(name),
            Value::Bool(iem) => self.snapshot_save_with(name, *iem),
            _ => Err("include_iem: true or false".into()),
        }
    }

    /// Does an API command (`POST /api/v1/<cmd>`'s body, spec §M.5) — the panel's, the
    /// OSC control's (§M.16) and an embedding program's one way in. The caller checks
    /// the lock (§M.11).
    pub fn command(&self, cmd: &str, v: &Value) -> Result<(), String> {
        // The typed commands are the contract (`GET /api/v1/schema`, refactor 4): what
        // doesn't parse as its typed form is refused before it runs, whichever way it
        // came (HTTP, the push channel, OSC, a host, a starter, a cue). Identify's
        // `seconds` and `tone` first, so a wrong one is refused in plain words (§M.30).
        if matches!(cmd, "identify_input" | "identify_receiver") {
            identify_seconds(v)?;
            identify_tone(v)?;
        }
        if cmd == "identify_input" && !v["input"].is_u64() {
            return Err("input: the desk input, from 1".into());
        }
        typed::parse(cmd, v)?;
        // A press turns over what it finds: done on the settings it is put in force on, so
        // of two at once each counts.
        let press = cmd == "press" && self.joins(cmd, v);
        if let Some(done) = self.step(cmd, v) {
            return done;
        } else if press && !together::stepping(&self.shared) {
            let (done, failed) = self.together(|| self.command(cmd, v));
            return done.and(failed.into_iter().next().map_or(Ok(()), |(_, e)| Err(e)));
        }
        let _apart = self.apart(cmd, v)?;
        self.command_now(cmd, v)
    }

    /// [`Self::command`]'s work, `v` parsed as its typed form.
    pub(super) fn command_now(&self, cmd: &str, v: &Value) -> Result<(), String> {
        let name = || v["name"].as_str().unwrap_or("").to_owned();
        // Everything but the addressing is the patch.
        let patch = |skip: &str| {
            let mut p = v.clone();
            if let Some(o) = p.as_object_mut() {
                o.remove(skip);
            }
            p
        };
        let num = |k: &str| v[k].as_u64().map(|n| n as usize);
        match cmd {
            // A starter (G6, §M.20): names, colours, filters and groups, by commands. (Not
            // while the desk is locked: it renames and regroups channels.)
            "starter" if self.locked() => Err("the desk is locked".into()),
            "starter" => self.starter(v["name"].as_str().unwrap_or("")),
            // Plugins looked for again (§M.6); the list is `plugin_list`.
            "plugins_scan" => self.plugin_list(true).map(|_| ()),
            // The Routing view's Network tab: through this machine's IDN Node.
            "route" => self.route(v),
            "receiver_latency" => self.receiver_latency(v),
            // A device asked to identify itself (idn-extensions.md §E.29): the transmitter
            // feeding a desk input, or receivers of the desk's output or an endpoint.
            "identify_input" => match num("input") {
                Some(k) => self.identify_input(k, identify_seconds(v)?, identify_tone(v)?),
                None => Err("input: the desk input, from 1".into()),
            },
            "identify_receiver" => self
                .identify_receiver(
                    v["output"].as_str().filter(|o| !o.is_empty()),
                    v["receiver"].as_str().filter(|r| !r.is_empty()),
                    identify_seconds(v)?,
                    identify_tone(v)?,
                )
                .map(|_| ()),
            "lock" => {
                self.lock(v["on"].as_bool().unwrap_or(true));
                Ok(())
            }
            "group" | "matrix" | "fx" => match crate::desk::named_bus(v) {
                Ok(k) => self.bus_strip(k, &patch(cmd)),
                Err(e) => Err(e),
            },
            "mute_group" => match num("group") {
                Some(k) => self.mute_group(k, &patch("group")),
                None => Err(format!("group: the mute group, 1 to {MUTE_GROUPS}")),
            },
            "talkback" => self.talkback(v),
            "button" => match num("button") {
                Some(k) => self.button(k, &patch("button")),
                None => Err("button: 1 to 8".into()),
            },
            "press" => match num("button") {
                Some(k) => self.press_now(k),
                None => Err("button: 1 to 8".into()),
            },
            "clear_solo" => self.clear_solo(),
            "loudness_reset" => {
                self.reset_loudness();
                Ok(())
            }
            // Feedback detection's notches cleared (§M.31): one bus's, or every bus's.
            "feedback_clear" => self.feedback_clear(v),
            // A strip's room learned for its low-delay noise suppression.
            "denoise_learn" => self.denoise_learn(v),
            // Multitrack recording and virtual soundcheck (§M.13).
            "record_start" => self.record_start_command(v).map(|_| ()),
            "record_stop" => self.record_stop_command(v).map(|_| ()),
            // Markers (§M.13): placed while recording, or on any recording.
            "record_marker" | "marker_add" | "marker_set" | "marker_delete" => {
                self.marker_command(cmd, v, None).map(|_| ())
            }
            // A recording's desk settings, waveform data and place (§M.34).
            "recording_desk" | "snapshot_from_recording" | "peaks_make" | "recording_move" => {
                self.recording_command(cmd, v).map(|_| ())
            }
            "recording_rename" | "recording_delete" => self.recording_command(cmd, v).map(|_| ()),
            // A recording's mix moves (§M.35); their playback, an offline desk's.
            "moves" | "moves_set" | "moves_play" | "moves_record" | "moves_ignore" => {
                self.moves_command(cmd, v).map(|_| ())
            }
            // A recording's mix versions (§M.36).
            "mix_open" | "mix_delete" | "mix_store" => self.moves_command(cmd, v).map(|_| ()),
            // An offline desk's edit lists (§M.37).
            "edit" | "edit_open" | "edit_get" | "edit_history" | "edit_store" => {
                self.edit_command(cmd, v, None).map(|_| ())
            }
            "edit_undo" | "edit_redo" | "edit_copy" | "edit_rename" | "edit_delete" => {
                self.edit_command(cmd, v, None).map(|_| ())
            }
            // Who is on the desk's OSC port (§M.38): a read, its answer
            // `command_answer_as`'s ([`Console::osc_clients`]).
            "osc_clients" => Ok(()),
            // Exports (§M.33), an offline desk's.
            "render" => self.render(v).map(|_| ()),
            "render_cancel" => self.render_cancel(v["id"].as_u64()),
            "soundcheck" => self.soundcheck(v["name"].as_str()),
            "soundcheck_transport" => self.command_soundcheck_transport(v),
            "soundcheck_loop" => self.soundcheck_loop(v),
            // The track player (§M.32).
            "player_load" => self.player_command(cmd, v),
            "player_play" => self.player_command(cmd, v),
            "player_pause" => self.player_command(cmd, v),
            "player_stop" => self.player_command(cmd, v),
            "player_next" => self.player_command(cmd, v),
            "player_jump" => self.player_command(cmd, v),
            "player_loop" => self.player_command(cmd, v),
            "player_count_in" => self.player_command(cmd, v),
            "player_patch" => self.player_command(cmd, v),
            "soundcheck_live" => match num("n") {
                Some(n) => self.soundcheck_live(n, v["live"].as_bool().unwrap_or(true)),
                None => Err("n: the channel, from 1".into()),
            },
            // Its source and/or its delay (ms, §M.15): what isn't given stays (an `output`
            // with only a delay patched the output to nothing, silencing it).
            "output" => match num("out") {
                Some(o) => self.command_output(o, v),
                None => Err("out: the desk output, from 1".into()),
            },
            "desk" => self.desk(v),
            // An X32 preamp behind a channel (§M.23.1): not a setting of the desk's.
            "preamp" => match num("n") {
                Some(n) => self.command_preamp(n, v),
                None => Err("n: the channel, from 1".into()),
            },
            "preset_save" | "snapshot_save" => self.save_command(cmd, v).map(drop),
            "preset_load" => match num("n") {
                Some(n) => self.preset_load(&name(), n),
                None => Err("n: the channel, from 1".into()),
            },
            "preset_delete" => self.preset_delete(&name()),
            "channel_count" => match num("n") {
                Some(n) => self.channel_count(n),
                None => Err("n: the channels from the next start, 1 to 64".into()),
            },
            "restart" => self.restart(),
            "latency_test" => self.latency_test(v).map(|_| ()),
            "channel_reset" => match num("n") {
                Some(n) => self.channel_reset(n),
                None => Err("n: the channel, from 1".into()),
            },
            "copy_channel" => match (num("from"), num("n")) {
                (Some(from), Some(n)) => self.copy_channel(from, n),
                _ => Err("from and n: channels, from 1".into()),
            },
            "channel" => match v["n"].as_u64() {
                Some(n) => self.channel(n as usize, &patch("n")),
                None => Err("n: the channel, from 1".into()),
            },
            // The same patch on several channels at once, all or nothing.
            "channels" => match v["n"].as_array() {
                Some(list) if !list.is_empty() => {
                    let ns = list
                        .iter()
                        .map(|n| n.as_u64().map(|n| n as usize))
                        .collect::<Option<Vec<_>>>()
                        .ok_or("n: a list of channels, from 1")?;
                    self.channels(&ns, &patch("n"))
                }
                _ => Err("n: a list of channels, from 1".into()),
            },
            "bus" => match &v["bus"] {
                Value::String(b) => self.bus(b, &patch("bus")),
                Value::Number(b) => self.bus(&b.to_string(), &patch("bus")),
                _ => Err(format!(
                    "bus: \"main\", 1 to {} or \"headphones\"",
                    crate::desk::AUX
                )),
            },
            "dca" => match v["dca"].as_u64() {
                Some(k) => self.dca(k as usize, &patch("dca")),
                None => Err(format!("dca: the group, 1 to {DCA}")),
            },
            // The IEM mixes (§M.26).
            "iem_mix_add" => self.iem_mix_add(&name(), v["id"].as_str()).map(|_| ()),
            "endpoint_add" => self.endpoint_add(v).map(|_| ()),
            "endpoint" => self.endpoint(v),
            "endpoint_remove" => self.endpoint_remove(v),
            "iem_mix" => self.iem_mix(v),
            "iem_mix_delete" => match v["id"].as_str() {
                Some(id) => self.iem_mix_delete(id),
                None => Err("id: the mix's id".into()),
            },
            // One channel's send into one aux bus.
            "send" => self.send(v),
            // With "scope": {"channels": [1, 2] | null, "buses": bool, "outputs": bool}
            // (§M.15); without, everything (but the recall-safe channels and buses).
            "snapshot_order" => match v["names"].as_array() {
                Some(l) => self.snapshot_order(
                    &l.iter()
                        .filter_map(|n| n.as_str().map(str::to_owned))
                        .collect::<Vec<_>>(),
                ),
                None => Err("names: the snapshots, in order".into()),
            },
            "snapshot_recall" => {
                let scope = recall_scope(v)?;
                self.snapshot_recall_scoped(&name(), &scope)
            }
            "snapshot_delete" => self.snapshot_delete(&name()),
            // Switchers' outputs as desk inputs (§M.17).
            "switcher_inputs" => {
                self.switcher_inputs(v["on"].as_bool().unwrap_or(true));
                Ok(())
            }
            "switcher_input" => self.switcher_input(&name(), v["on"].as_bool().unwrap_or(true)),
            // A switcher output's sound from a desk bus (§M.18); "bus": null for its own.
            "switcher_feed" => self.switcher_feed(&name(), v["bus"].as_str()),
            "insert" => self.insert(v),
            "plugin_set" => self.plugin_set(v),
            // A plugin's own window on the desk's machine (§M.10).
            "plugin_window" => self.plugin_editor(v).map(|_| ()),
            other => Err(format!("no command {other:?}")),
        }
    }

    /// `record_start`, `v` its body: the recording's folder name.
    pub(super) fn record_start_command(&self, v: &Value) -> Result<String, String> {
        let channels = v["channels"].as_array().map(|a| {
            a.iter()
                .filter_map(|n| n.as_u64())
                .map(|n| n as usize)
                .collect()
        });
        let name = v["name"].as_str().filter(|n| !n.is_empty());
        self.record_start_as(channels, name, v["wait"].as_bool().unwrap_or(true))
    }

    /// `record_stop`, `v` its body: how the recording went, or (`wait` false) where it was.
    pub(super) fn record_stop_command(&self, v: &Value) -> Result<Value, String> {
        match v["wait"].as_bool().unwrap_or(true) {
            true => self.record_stop(),
            false => self.record_stop_later(),
        }
    }

    /// `soundcheck_transport`: the virtual soundcheck's play, pause, locate or loop.
    fn command_soundcheck_transport(&self, v: &Value) -> Result<(), String> {
        use crate::record::Transport;
        match v["action"].as_str().unwrap_or("") {
            "play" => self.soundcheck_transport(Transport::Play),
            "pause" => self.soundcheck_transport(Transport::Pause),
            "locate" => {
                self.soundcheck_transport(Transport::Locate(v["seconds"].as_f64().unwrap_or(0.0)))
            }
            "loop" => self.soundcheck_transport(Transport::Loop(v["on"].as_bool().unwrap_or(true))),
            _ => Err("action: play, pause, locate or loop".into()),
        }
    }

    /// `preamp` on channel `n`: its gain, phantom power and polarity, where given.
    fn command_preamp(&self, n: usize, v: &Value) -> Result<(), String> {
        let flag = |k: &str| match &v[k] {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(*b)),
            _ => Err(format!("{k}: true or false")),
        };
        let gain = match &v["gain_db"] {
            Value::Null => None,
            g => Some(g.as_f64().ok_or("gain_db: dB, -12 to 60")? as f32),
        };
        self.preamp(n, gain, flag("phantom")?, flag("invert")?)
    }
}

/// `snapshot_recall`'s scope: the channels, buses, outputs and parts recalled, and the
/// fade.
fn recall_scope(v: &Value) -> Result<SnapshotRecallScope, String> {
    let sc = &v["scope"];
    // Channels: a list, true or absent (all), false (none); anything else is
    // refused ("channels": false recalled every channel).
    let channels = match &sc["channels"] {
        Value::Null | Value::Bool(true) => None,
        Value::Bool(false) => Some(Vec::new()),
        Value::Array(a) => Some(
            a.iter()
                .map(|n| n.as_u64().filter(|&n| n >= 1).map(|n| n as usize))
                .collect::<Option<Vec<_>>>()
                .ok_or("scope channels: numbers from 1")?,
        ),
        _ => return Err("scope channels: a list, true or false".into()),
    };
    let flag = |k: &str| match &sc[k] {
        Value::Null => Ok(true),
        Value::Bool(b) => Ok(*b),
        _ => Err(format!("scope {k}: true or false")),
    };
    let parts = match &sc["parts"] {
        Value::Null => None,
        p => Some(
            serde_json::from_value::<Vec<crate::engine::RecallPart>>(p.clone())
                .map_err(|_| "scope parts: a list of levels, sends, processing, inputs, names")?,
        ),
    };
    let fade_s = match &v["fade_s"] {
        Value::Null => None,
        f => Some(f.as_f64().ok_or("fade_s: seconds, 0 to 10")? as f32),
    };
    let scope = SnapshotRecallScope {
        channels,
        buses: flag("buses")?,
        outputs: flag("outputs")?,
        parts,
        fade_s,
    };
    Ok(scope)
}

/// The starters built in (G6, §M.20): each a name, what it brings, and the desk commands.
const STARTERS: &str = include_str!("../starters.json");

/// The starters' names and what each brings.
pub(super) fn starters_list() -> Value {
    let all: Value = serde_json::from_str(STARTERS).unwrap_or_default();
    Value::Array(
        all.as_array()
            .into_iter()
            .flatten()
            .map(|s| json!({"name": s["name"], "about": s["about"]}))
            .collect(),
    )
}

impl Console {
    /// Applies starter `name`: its commands over the desk as it is (the patch, levels and
    /// snapshots stay), as one change. The first refused stops it, saying which; those
    /// before it are done.
    pub fn starter(&self, name: &str) -> Result<(), String> {
        let all: Value = serde_json::from_str(STARTERS).map_err(|e| e.to_string())?;
        let s = all
            .as_array()
            .and_then(|a| a.iter().find(|x| x["name"] == name))
            .ok_or(format!("no starter {name:?}"))?;
        let said = |k: usize, e: String| {
            let what = s["commands"][k][0].as_str().unwrap_or("");
            format!("starter {name:?}, step {} ({what}): {e}", k + 1)
        };
        let (done, failed) = self.together(|| {
            let steps = s["commands"].as_array().into_iter().flatten();
            for (k, cmd) in steps.enumerate() {
                self.counted();
                self.command(cmd[0].as_str().unwrap_or(""), &cmd[1])
                    .map_err(|e| said(k, e))?;
            }
            Ok(())
        });
        match failed.into_iter().next() {
            Some((k, e)) => Err(said(k, e)),
            None => done,
        }
    }
}

/// An identify command's `seconds` (absent or null: 10); not a whole number: refused.
/// (Out of range: refused by the command.)
fn identify_seconds(v: &Value) -> Result<u32, String> {
    use idn_open_protocol::ext::Identify;
    match &v["seconds"] {
        Value::Null => Ok(Identify::DEFAULT_SECONDS),
        s => s
            .as_u64()
            .and_then(|s| u32::try_from(s).ok())
            .ok_or_else(|| format!("seconds: 1 to {}", Identify::MAX_SECONDS)),
    }
}

/// An identify command's `tone` (absent or null: no tone); not a bool: refused.
fn identify_tone(v: &Value) -> Result<bool, String> {
    match &v["tone"] {
        Value::Null => Ok(false),
        t => t.as_bool().ok_or_else(|| "tone: true or false".into()),
    }
}
