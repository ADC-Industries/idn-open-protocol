//! `desk`: the desk-wide settings changed.

use super::*;
use idn_sound::delay::NetWait;
use idn_sound::safety::Safety;

impl Console {
    /// Desk-wide settings: `solo_afl`, `auto_park`, `automix`, `duckers`, `afv`, `block`,
    /// `rate`, `output_delay`, `x32`, `iem_control`, `iem_meter_hz`, `iem_frame_ms`,
    /// `feedback`, `record_format`, `recordings_place`, `edit_history_max`,
    /// `edit_cut_fade_ms`, `osc_client_keep_s`, `behind_ms`, `level_ramp_ms`, `last_stage`, `net_wait`,
    /// `net_wait_ms`, `net_safety_pct`, `mdns_fallback`, `net_kept_days`,
    /// `clock_held_max`, `clock_restarted_keep_s`, `sound_missing_clear_s`,
    /// `record_gap_max_s`, `record_buffer_s`, `record_buffer_mb`, `record_late_s`, `record_late_clear_s`,
    /// `plugins_run_without_failed`, `plugins_sleep`, `plugins_sleep_after_s`,
    /// `plugins_over_share`.
    /// A key given as null is unchanged (as the typed `desk` takes it), but for `rate`,
    /// where null is the machine's.
    pub fn desk(&self, patch: &Value) -> Result<(), String> {
        let patch = &desk_without_nulls(patch);
        self.edit(false, |s| {
            if let Some(v) = patch.get("solo_afl") {
                s.solo_afl = v.as_bool().ok_or("solo_afl: true or false")?;
            }
            if let Some(v) = patch.get("auto_park") {
                let on = v.as_bool().ok_or("auto_park: true or false")?;
                // Automatic: every channel follows its routing again. Manual: each stays
                // where it is (placed by the next routing check).
                if on && !s.auto_park {
                    for c in &mut s.channels {
                        c.shown = None;
                    }
                }
                s.auto_park = on;
            }
            // The automix, duckers and audio follows video (§M.12).
            if let Some(v) = patch.get("automix") {
                s.automix = v.as_bool().ok_or("automix: true or false")?;
            }
            if let Some(v) = patch.get("duckers") {
                s.duckers = patched(&s.duckers, v)?;
            }
            if let Some(v) = patch.get("afv") {
                s.afv = patched(&s.afv, v)?;
            }
            // Samples a block from the desk's next start (32, 64, 128 or 256).
            if let Some(v) = patch.get("block") {
                let b = v
                    .as_u64()
                    .map(|b| b as usize)
                    .filter(|b| crate::desk::BLOCKS.contains(b))
                    .ok_or("block: 32, 64, 128 or 256 samples")?;
                s.block = b;
            }
            // The desk's own sample rate from its next start (44100, 48000, 96000; null
            // or "": the machine's; §N.40).
            if let Some(v) = patch.get("rate") {
                s.rate = match v {
                    Value::Null => None,
                    Value::String(t) if t.is_empty() => None,
                    Value::String(t) => Some(
                        idn_open_protocol::node::rate::parse(t)
                            .ok_or("rate: 44100, 48000 or 96000")?,
                    ),
                    _ => Some(
                        v.as_u64()
                            .and_then(|r| u32::try_from(r).ok())
                            .filter(|&r| idn_open_protocol::node::rate::valid(r))
                            .ok_or("rate: 44100, 48000 or 96000")?,
                    ),
                };
            }
            // Whether phones may use a `control` token on the IEM flow.
            if let Some(v) = patch.get("iem_control") {
                s.iem_control = v.as_bool().ok_or("iem_control: true or false")?;
            }
            // The phones' meter messages a second (0: none).
            if let Some(v) = patch.get("iem_meter_hz") {
                s.iem_meter_hz = v
                    .as_u64()
                    .and_then(|h| u32::try_from(h).ok())
                    .filter(|h| crate::iem::METER_HZ_ALLOWED.contains(h))
                    .ok_or("iem_meter_hz: 0, 1, 2, 4, 5, 10 or 20")?;
            }
            // The length of the phones' frames, ms.
            if let Some(v) = patch.get("iem_frame_ms") {
                let ms = v.as_f64().unwrap_or(f64::NAN);
                // (Its refusals name `frame_ms`: the desk's key is said.)
                crate::engine::iem_link::frame_samples(ms).map_err(|e| format!("iem_{e}"))?;
                s.iem_frame_ms = Some(ms);
            }
            // Each desk output's delay, ms (§M.15).
            if let Some(v) = patch.get("output_delay") {
                s.output_delay = patched(&s.output_delay, v)?;
            }
            // The last stage of every desk output (held to its ranges with the rest of
            // the settings).
            if let Some(v) = patch.get("last_stage") {
                s.last_stage = patched(&s.last_stage, v)?;
            }
            // Feedback detection's thresholds and notches (§M.31; held to their ranges
            // with the rest of the settings).
            if let Some(v) = patch.get("feedback") {
                s.feedback = patched(&s.feedback, v)?;
            }
            // The recorder's track format and where new recordings go (§M.34).
            if let Some(v) = patch.get("record_format") {
                let f = v.as_str().unwrap_or("");
                if !crate::desk::RECORD_FORMATS.contains(&f) {
                    return Err("record_format: \"float32\" or \"pcm24\"".into());
                }
                s.record_format = f.to_owned();
            }
            if let Some(v) = patch.get("recordings_place") {
                let p = v.as_str().unwrap_or("");
                if !crate::desk::RECORDINGS_PLACES.contains(&p) {
                    return Err("recordings_place: \"library\" or \"folder\"".into());
                }
                s.recordings_place = p.to_owned();
            }
            // The steps an edit list's history keeps (§M.37), from the next list opened.
            if let Some(v) = patch.get("edit_history_max") {
                s.edit_history_max = v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (1..=crate::desk::EDIT_HISTORY_MAX).contains(n))
                    .ok_or_else(|| {
                        format!("edit_history_max: 1 to {}", crate::desk::EDIT_HISTORY_MAX)
                    })?;
            }
            // The fade an edit list's cut edge is played and exported with (§M.37).
            if let Some(v) = patch.get("edit_cut_fade_ms") {
                s.edit_cut_fade_ms = v
                    .as_u64()
                    .filter(|n| *n <= crate::desk::EDIT_CUT_FADE_MAX)
                    .ok_or_else(|| {
                        format!("edit_cut_fade_ms: 0 to {}", crate::desk::EDIT_CUT_FADE_MAX)
                    })?;
            }
            // How long the OSC port remembers a sender after its last message (§M.38).
            if let Some(v) = patch.get("osc_client_keep_s") {
                use crate::desk::{OSC_CLIENT_KEEP_MAX, OSC_CLIENT_KEEP_MIN};
                s.osc_client_keep_s = v
                    .as_u64()
                    .filter(|n| (OSC_CLIENT_KEEP_MIN..=OSC_CLIENT_KEEP_MAX).contains(n))
                    .ok_or_else(|| {
                        format!(
                            "osc_client_keep_s: {OSC_CLIENT_KEEP_MIN} to {OSC_CLIENT_KEEP_MAX} seconds"
                        )
                    })?;
            }
            // How late a block may start before the desk counts itself behind, ms.
            if let Some(v) = patch.get("behind_ms") {
                use crate::desk::{BEHIND_MS_MAX, BEHIND_MS_MIN};
                s.behind_ms = v
                    .as_f64()
                    .map(|ms| ms as f32)
                    .filter(|ms| (BEHIND_MS_MIN..=BEHIND_MS_MAX).contains(ms))
                    .ok_or_else(|| {
                        format!("behind_ms: {BEHIND_MS_MIN} to {BEHIND_MS_MAX} ms")
                    })?;
            }
            // How long a level takes to a new value, ms.
            if let Some(v) = patch.get("level_ramp_ms") {
                use crate::desk::{LEVEL_RAMP_MS_MAX, LEVEL_RAMP_MS_MIN};
                s.level_ramp_ms = v
                    .as_f64()
                    .map(|ms| ms as f32)
                    .filter(|ms| (LEVEL_RAMP_MS_MIN..=LEVEL_RAMP_MS_MAX).contains(ms))
                    .ok_or_else(|| {
                        format!("level_ramp_ms: {LEVEL_RAMP_MS_MIN} to {LEVEL_RAMP_MS_MAX} ms")
                    })?;
            }
            // How long a network source's sound is waited for: the mode and its figure, ms.
            if patch.get("net_wait").is_some() || patch.get("net_wait_ms").is_some() {
                let mode = match patch.get("net_wait") {
                    Some(v) => v.as_str().unwrap_or(""),
                    None => s.net_wait.as_str(),
                };
                // (What is no such number is past every limit.)
                let ms = patch.get("net_wait_ms").map_or(s.net_wait_ms, |v| {
                    v.as_u64()
                        .and_then(|ms| u32::try_from(ms).ok())
                        .unwrap_or(u32::MAX)
                });
                let mode = NetWait::of(mode, ms)?.name();
                (s.net_wait, s.net_wait_ms) = (mode.to_owned(), ms);
            }
            // How much of its own way's delay a network source is given on top.
            if let Some(v) = patch.get("net_safety_pct") {
                s.net_safety_pct = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n <= Safety::MOST_PCT)
                    .ok_or_else(|| format!("net_safety_pct: 0 to {} percent", Safety::MOST_PCT))?;
            }
            // Whether a source the site's list doesn't have is looked for on the local
            // network (null: as the desk was started).
            if let Some(v) = patch.get("mdns_fallback") {
                s.mdns_fallback = match v {
                    Value::Null => None,
                    v => Some(v.as_bool().ok_or("mdns_fallback: true, false or null")?),
                };
            }
            // For how many days a network source's delay is remembered (0: not at all).
            if let Some(v) = patch.get("net_kept_days") {
                use crate::desk::NET_KEPT_DAYS_MAX;
                s.net_kept_days = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n <= NET_KEPT_DAYS_MAX)
                    .ok_or_else(|| format!("net_kept_days: 0 to {NET_KEPT_DAYS_MAX} days"))?;
            }
            // How often a minute its clock may be woken late before that is a problem.
            if let Some(v) = patch.get("clock_held_max") {
                use crate::desk::CLOCK_HELD_LIMIT;
                s.clock_held_max = v
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|n| *n <= CLOCK_HELD_LIMIT)
                    .ok_or_else(|| format!("clock_held_max: 0 to {CLOCK_HELD_LIMIT} a minute"))?;
            }
            // How long its clock started again stays a problem.
            if let Some(v) = patch.get("clock_restarted_keep_s") {
                use crate::desk::{
                    CLOCK_RESTARTED_KEEP_MAX_S as MAX, CLOCK_RESTARTED_KEEP_MIN_S as MIN,
                };
                s.clock_restarted_keep_s = v
                    .as_u64()
                    .filter(|n| (MIN..=MAX).contains(n))
                    .ok_or_else(|| format!("clock_restarted_keep_s: {MIN} to {MAX} seconds"))?;
            }
            // How long a source's missing sound stays a problem.
            if let Some(v) = patch.get("sound_missing_clear_s") {
                use crate::desk::{
                    SOUND_MISSING_CLEAR_MAX_S as MAX, SOUND_MISSING_CLEAR_MIN_S as MIN,
                };
                s.sound_missing_clear_s = v
                    .as_u64()
                    .filter(|n| (MIN..=MAX).contains(n))
                    .ok_or_else(|| format!("sound_missing_clear_s: {MIN} to {MAX} seconds"))?;
            }
            // The most silence a recording has written for one gap, from the next one.
            if let Some(v) = patch.get("record_gap_max_s") {
                use crate::desk::RECORD_GAP_LIMIT_S;
                s.record_gap_max_s = v
                    .as_u64()
                    .filter(|n| (1..=RECORD_GAP_LIMIT_S).contains(n))
                    .ok_or_else(|| format!("record_gap_max_s: 1 to {RECORD_GAP_LIMIT_S} seconds"))?;
            }
            // How much of a recording can wait for its disk, from the next one.
            if let Some(v) = patch.get("record_buffer_s") {
                use crate::desk::RECORD_BUFFER_MAX_S as MAX;
                s.record_buffer_s = v
                    .as_u64()
                    .filter(|n| (1..=MAX).contains(n))
                    .ok_or_else(|| format!("record_buffer_s: 1 to {MAX} seconds"))?;
            }
            // The memory that may take at most.
            if let Some(v) = patch.get("record_buffer_mb") {
                use crate::desk::{RECORD_BUFFER_MAX_MB as MAX, RECORD_BUFFER_MIN_MB as MIN};
                s.record_buffer_mb = v
                    .as_u64()
                    .filter(|n| (MIN..=MAX).contains(n))
                    .ok_or_else(|| format!("record_buffer_mb: {MIN} to {MAX} MB"))?;
            }
            // How far a recording may be behind before that is a problem, and how long its
            // disk must keep up before it is over.
            if let Some(v) = patch.get("record_late_s") {
                use crate::desk::{RECORD_LATE_MAX_S as MAX, RECORD_LATE_MIN_S as MIN};
                s.record_late_s = v
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| (MIN..=MAX).contains(n))
                    .ok_or_else(|| format!("record_late_s: {MIN} to {MAX} seconds"))?;
            }
            if let Some(v) = patch.get("record_late_clear_s") {
                use crate::desk::{
                    RECORD_LATE_CLEAR_MAX_S as MAX, RECORD_LATE_CLEAR_MIN_S as MIN,
                };
                s.record_late_clear_s = v
                    .as_u64()
                    .filter(|n| (MIN..=MAX).contains(n))
                    .ok_or_else(|| format!("record_late_clear_s: {MIN} to {MAX} seconds"))?;
            }
            // Whether a strip plays without a plugin that can't be loaded.
            if let Some(v) = patch.get("plugins_run_without_failed") {
                s.plugins_run_without_failed = v
                    .as_bool()
                    .ok_or("plugins_run_without_failed: true or false")?;
            }
            // Whether silent strips' plugins sleep, and after how long.
            if let Some(v) = patch.get("plugins_sleep") {
                s.plugins_sleep = v.as_bool().ok_or("plugins_sleep: true or false")?;
            }
            if let Some(v) = patch.get("plugins_sleep_after_s") {
                use crate::desk::{PLUGINS_SLEEP_MAX_S, PLUGINS_SLEEP_MIN_S};
                s.plugins_sleep_after_s = v
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| (PLUGINS_SLEEP_MIN_S..=PLUGINS_SLEEP_MAX_S).contains(n))
                    .ok_or_else(|| {
                        format!(
                            "plugins_sleep_after_s: {PLUGINS_SLEEP_MIN_S} to {PLUGINS_SLEEP_MAX_S} seconds"
                        )
                    })?;
            }
            // The share of a block's time past which a block of one plugin is counted.
            if let Some(v) = patch.get("plugins_over_share") {
                use crate::desk::PLUGINS_OVER_SHARE_MIN;
                s.plugins_over_share = v
                    .as_f64()
                    .map(|n| n as f32)
                    .filter(|n| (PLUGINS_OVER_SHARE_MIN..=1.0).contains(n))
                    .ok_or_else(|| format!("plugins_over_share: {PLUGINS_OVER_SHARE_MIN} to 1"))?;
            }
            // The X32 whose preamps the desk controls (§M.23.1): "", "auto", an address.
            if let Some(a) = patch.get("x32").and_then(|x| x.get("address")) {
                let a = a.as_str().ok_or("x32 address: text")?.trim();
                if a.chars().any(|c| c.is_whitespace() || c == '/') {
                    return Err("x32 address: \"\", \"auto\", an IP address or a host name".into());
                }
                s.x32.address = a.to_owned();
            }
            Ok(())
        })?;
        // (The list open is heard with the new cut fade from the next blocks.)
        if patch.get("edit_cut_fade_ms").is_some() {
            self.edit_plays();
        }
        Ok(())
    }
}

/// The `desk` keys where null means nothing (the typed `desk` takes it as unchanged).
const DESK_NULL_UNCHANGED: &[&str] = &[
    "solo_afl",
    "auto_park",
    "automix",
    "duckers",
    "afv",
    "block",
    "output_delay",
    "last_stage",
    "x32",
    "iem_control",
    "iem_meter_hz",
    "iem_frame_ms",
    "feedback",
    "record_format",
    "recordings_place",
    "edit_history_max",
    "edit_cut_fade_ms",
    "osc_client_keep_s",
    "behind_ms",
    "level_ramp_ms",
    "net_wait",
    "net_wait_ms",
    "net_safety_pct",
    "net_kept_days",
    "clock_held_max",
    "clock_restarted_keep_s",
    "sound_missing_clear_s",
    "record_gap_max_s",
    "record_buffer_s",
    "record_buffer_mb",
    "record_late_s",
    "record_late_clear_s",
    "plugins_run_without_failed",
    "plugins_sleep",
    "plugins_sleep_after_s",
    "plugins_over_share",
];

/// A `desk` patch without those keys given as null.
fn desk_without_nulls(patch: &Value) -> Value {
    let mut p = patch.clone();
    if let Some(o) = p.as_object_mut() {
        o.retain(|k, v| !(v.is_null() && DESK_NULL_UNCHANGED.contains(&k.as_str())));
    }
    p
}
