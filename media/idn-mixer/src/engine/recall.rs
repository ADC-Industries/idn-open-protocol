//! The snapshot rules: what of a snapshot a recall takes, and what stays the desk's.

use super::*;

/// Parking, manual or automatic, stays as the desk has it when a snapshot is recalled
/// (with automatic parking a recalled snapshot showed as changed at once).
pub(super) fn keep_parking(s: &mut Settings, desk: &Settings) {
    s.auto_park = desk.auto_park;
    s.last_stage = desk.last_stage;
    s.block = desk.block;
    s.rate = desk.rate;
    s.x32 = desk.x32.clone();
    s.iem_control = desk.iem_control;
    s.iem_meter_hz = desk.iem_meter_hz;
    s.iem_frame_ms = desk.iem_frame_ms;
    // The track player's patch too (§M.32).
    s.player_patch = desk.player_patch.clone();
    // The recorder's format and place too (§M.34).
    (s.record_format, s.recordings_place) =
        (desk.record_format.clone(), desk.recordings_place.clone());
    // The edit lists' history kept (§M.37).
    s.edit_history_max = desk.edit_history_max;
    s.edit_cut_fade_ms = desk.edit_cut_fade_ms;
    // How long the OSC port remembers a sender (§M.38).
    s.osc_client_keep_s = desk.osc_client_keep_s;
    // How late a block may start before the desk counts itself behind.
    s.behind_ms = desk.behind_ms;
    // How long a level takes to a new value.
    s.level_ramp_ms = desk.level_ramp_ms;
    // How long a network source's sound is waited for.
    (s.net_wait, s.net_wait_ms) = (desk.net_wait.clone(), desk.net_wait_ms);
    // How much of its own way's delay it is waited for on top.
    s.net_safety_pct = desk.net_safety_pct;
    // Whether sources the site's list doesn't have are looked for on the local network.
    s.mdns_fallback = desk.mdns_fallback;
    // For how long a network source's delay is remembered.
    s.net_kept_days = desk.net_kept_days;
    // How often its clock may be woken late before that is a problem.
    s.clock_held_max = desk.clock_held_max;
    // How long its clock started again, and a source's missing sound, stay problems.
    s.clock_restarted_keep_s = desk.clock_restarted_keep_s;
    s.sound_missing_clear_s = desk.sound_missing_clear_s;
    // The most silence a recording has for one gap.
    s.record_gap_max_s = desk.record_gap_max_s;
    // How much of one can wait for its disk, and when one that is behind is a problem.
    s.record_buffer_s = desk.record_buffer_s;
    s.record_buffer_mb = desk.record_buffer_mb;
    s.record_late_s = desk.record_late_s;
    s.record_late_clear_s = desk.record_late_clear_s;
    // Whether a strip plays without a plugin that can't be loaded.
    s.plugins_run_without_failed = desk.plugins_run_without_failed;
    // Whether and when silent strips' plugins sleep.
    s.plugins_sleep = desk.plugins_sleep;
    s.plugins_sleep_after_s = desk.plugins_sleep_after_s;
    // The share of a block one plugin may take before it is counted.
    s.plugins_over_share = desk.plugins_over_share;
    // The output endpoints too: the desk's (an endpoint edited showed the snapshot changed).
    s.endpoints = desk.endpoints.clone();
    // The IEM mixes and marks: the desk's, unless the snapshot holds them (§M.26).
    if !s.includes_iem {
        s.iem_mixes = desk.iem_mixes.clone();
        for (c, d) in s.channels.iter_mut().zip(&desk.channels) {
            c.iem = d.iem;
        }
    }
    s.includes_iem = desk.includes_iem;
    // The recall safes too: the desk's, not the snapshot's (a safe set after the snapshot was
    // saved showed it changed after a recall).
    for (c, d) in s.channels.iter_mut().zip(&desk.channels) {
        c.shown = d.shown;
        c.safe = d.safe;
        // (A snapshot never puts a click on the PA, §M.32.)
        c.iem_only = d.iem_only;
    }
    // Feedback detection too (§M.31): which buses are watched and how, the desk's.
    s.feedback = desk.feedback;
    for k in 0..BUS_STRIPS {
        if let (Some(b), Some(d)) = (s.bus_mut(k), desk.bus(k)) {
            b.safe = d.safe;
            b.feedback = d.feedback;
        }
    }
}

/// What a snapshot's recall takes (§M.15); outside it, the desk stays as it is.
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotRecallScope {
    /// The channels (from 1); `None`: all.
    pub channels: Option<Vec<usize>>,
    /// The buses (main, aux, groups, matrix, FX, headphones), DCAs, mute groups, talkback,
    /// the user keys, the automix, duckers and audio follows video.
    pub buses: bool,
    /// The output patch and its delays.
    pub outputs: bool,
    /// What of each channel it takes (§M.28); `None`: all of it.
    pub parts: Option<Vec<RecallPart>>,
    /// Faders, sends and pans moved to the snapshot's over this many seconds (0–10);
    /// `None`: 0.2 s.
    pub fade_s: Option<f32>,
}

/// A part of a channel a snapshot recall takes (§M.28).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RecallPart {
    /// Fader, mute, pan, solo.
    Levels,
    /// Aux, FX and stream sends; main, groups, DCA and mute-group membership.
    Sends,
    /// Trim, polarity, delay, filters, gate, EQ, compressor, de-esser, limiter, noise
    /// suppression, inserts.
    Processing,
    /// Its inputs (source, backup input, failover).
    Inputs,
    /// Its name and colour.
    Names,
}

impl Default for SnapshotRecallScope {
    fn default() -> Self {
        SnapshotRecallScope {
            channels: None,
            buses: true,
            outputs: true,
            parts: None,
            fade_s: None,
        }
    }
}

/// `sc`'s `parts` put on `o` (§M.28).
pub(super) fn take_parts(o: &mut Channel, sc: &Channel, parts: &[RecallPart]) {
    for p in parts {
        match p {
            RecallPart::Levels => {
                (o.fader, o.mute, o.pan, o.solo) = (sc.fader, sc.mute, sc.pan, sc.solo);
            }
            RecallPart::Sends => {
                o.sends = sc.sends.clone();
                o.fx_sends = sc.fx_sends.clone();
                o.stream = sc.stream.clone();
                (o.main, o.groups) = (sc.main, sc.groups.clone());
                (o.dca, o.mute_groups) = (sc.dca.clone(), sc.mute_groups.clone());
            }
            RecallPart::Processing => {
                (o.trim, o.polarity, o.delay) = (sc.trim, sc.polarity, sc.delay);
                (o.hpf, o.lpf, o.hpf_last, o.lpf_last) = (sc.hpf, sc.lpf, sc.hpf_last, sc.lpf_last);
                (o.hpf_slope, o.lpf_slope) = (sc.hpf_slope, sc.lpf_slope);
                o.gate = sc.gate.clone();
                (o.eq_on, o.eq) = (sc.eq_on, sc.eq.clone());
                o.comp = sc.comp.clone();
                o.deesser = sc.deesser.clone();
                o.limiter = sc.limiter.clone();
                (o.denoise, o.denoise_amount) = (sc.denoise, sc.denoise_amount);
                o.denoise_kind = sc.denoise_kind;
                o.denoise_print = sc.denoise_print.clone();
                (o.inserts, o.insert_point) = (sc.inserts.clone(), sc.insert_point);
            }
            RecallPart::Inputs => {
                (o.source, o.input_b) = (sc.source, sc.input_b);
                (o.use_b, o.failover) = (sc.use_b, sc.failover);
            }
            RecallPart::Names => {
                o.name = sc.name.clone();
                o.color = sc.color.clone();
            }
        }
    }
}

/// `snapshot` recalled onto `desk` within `scope`, safes kept (§M.15): a safe channel or bus,
/// and anything outside the scope, as the desk has it; parking and the safes themselves
/// are the desk's.
pub(super) fn recalled(
    snapshot: &Settings,
    desk: &Settings,
    scope: &SnapshotRecallScope,
) -> Settings {
    let mut out = desk.clone();
    let named = |i: usize| scope.channels.as_ref().is_none_or(|c| c.contains(&(i + 1)));
    // A stereo pair (on the desk or in the snapshot) recalls, or stays safe, as one: either
    // side named or safe stands for both (one side alone would be put back to the other).
    let pair = |s: &Settings, i: usize| {
        let first = i & !1;
        first + 1 < s.channels.len() && s.channels[first].link
    };
    let other = |i: usize| (pair(desk, i) || pair(snapshot, i)).then_some(i ^ 1);
    for (i, (o, sc)) in out.channels.iter_mut().zip(&snapshot.channels).enumerate() {
        let wanted = named(i) || other(i).is_some_and(named);
        let safe = o.safe || other(i).is_some_and(|j| desk.channels[j].safe);
        if wanted && !safe {
            match &scope.parts {
                None => {
                    *o = Channel {
                        shown: o.shown,
                        safe: o.safe,
                        iem_only: o.iem_only,
                        ..sc.clone()
                    }
                }
                Some(parts) => take_parts(o, sc, parts),
            }
        }
    }
    if scope.buses {
        // (A bus's feedback detection is the desk's, §M.31.)
        let take = |o: &mut Bus, sc: &Bus| {
            if !o.safe {
                *o = Bus {
                    safe: o.safe,
                    feedback: o.feedback,
                    ..sc.clone()
                };
            }
        };
        take(&mut out.main, &snapshot.main);
        take(&mut out.monitor, &snapshot.monitor);
        take(&mut out.stream, &snapshot.stream);
        for (list, from) in [
            (&mut out.aux, &snapshot.aux),
            (&mut out.groups, &snapshot.groups),
            (&mut out.matrix, &snapshot.matrix),
            (&mut out.fx, &snapshot.fx),
        ] {
            for (o, sc) in list.iter_mut().zip(from) {
                take(o, sc);
            }
        }
        out.dca = snapshot.dca.clone();
        out.mute_groups = snapshot.mute_groups.clone();
        out.talkback = snapshot.talkback.clone();
        out.buttons = snapshot.buttons.clone();
        out.solo_afl = snapshot.solo_afl;
        out.automix = snapshot.automix;
        out.duckers = snapshot.duckers.clone();
        out.afv = snapshot.afv.clone();
    }
    if scope.outputs {
        out.outputs = snapshot.outputs.clone();
        out.output_delay = snapshot.output_delay.clone();
    }
    // The IEM mixes and every channel's mark, as one, from a snapshot that holds them
    // (§M.26, whatever the scope and the safes: the phones' setup); else the desk's.
    for (o, (sc, d)) in out
        .channels
        .iter_mut()
        .zip(snapshot.channels.iter().zip(&desk.channels))
    {
        o.iem = if snapshot.includes_iem { sc.iem } else { d.iem };
    }
    if snapshot.includes_iem {
        out.iem_mixes = snapshot.iem_mixes.clone();
    }
    out.includes_iem = false;
    out.auto_park = desk.auto_park;
    out
}

/// Settings without the plugins' saved states (they change by themselves), to compare.
pub(super) fn without_states(s: &Settings) -> Settings {
    let mut s = s.clone();
    for c in &mut s.channels {
        c.inserts.iter_mut().for_each(|i| i.state.clear());
    }
    for k in 0..BUS_STRIPS {
        if let Some(b) = s.bus_mut(k) {
            b.inserts.iter_mut().for_each(|i| i.state.clear());
        }
    }
    s
}
