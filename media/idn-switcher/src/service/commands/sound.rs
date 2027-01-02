//! The sound's commands: the program's sound (its source, trim, delay, noise removal, the
//! feed taken), the outputs' last stage and the monitor.

use super::*;
use crate::service::kept_program::Part;
use idn_sound::delay::NetWait;
use idn_sound::safety::Safety;

impl Service {
    /// The program's sound. Without `source` (§S.26): `take_feed`, `denoise` (true or false),
    /// `net_wait` with `net_wait_ms`, and `net_safety_pct`, each when given (anything else
    /// refused; null for the last three is not given), the source, gain and delay as they
    /// are. With it: the source, and the gain, delay and these as given.
    pub(super) fn cmd_audio(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let given = |k: &str| v.get(k).is_some();
        let alone = [
            "take_feed",
            "denoise",
            "net_wait",
            "net_wait_ms",
            "net_safety_pct",
        ];
        if !given("source") && alone.iter().any(|&k| given(k)) {
            self.audio_flags(c)
        } else {
            self.audio_source(c)
        }
    }

    /// `take_feed`, `denoise`, `net_wait`, `net_wait_ms` and `net_safety_pct` alone (no
    /// `source`).
    fn audio_flags(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let flag = |k: &str| match v.get(k) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(format!("{k}: true or false")),
        };
        let (take, denoise) = (flag("take_feed")?, flag("denoise")?);
        let (wait, safety) = (net_wait(sw, v)?, net_safety(v)?);
        if v.get("gain_db").is_some() || v.get("delay_ms").is_some() {
            return Err("gain_db and delay_ms need \"source\" in the same call (the present one is in the state)".into());
        }
        if let Some(on) = take {
            sw.take_feed(on)?;
        }
        if let Some(on) = denoise {
            sw.audio_denoise(on)?;
        }
        if let Some((mode, ms)) = wait {
            sw.audio_net_wait(mode, ms)?;
        }
        if let Some(pct) = safety {
            sw.audio_net_safety(pct)?;
        }
        Ok(json!({}))
    }

    /// The source, with its gain, delay, `denoise`, `take_feed`, `net_wait`, `net_wait_ms`
    /// and `net_safety_pct`.
    fn audio_source(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let source = match &v["source"] {
            Value::String(s) if s == "none" => AudioSource::None,
            Value::String(s) if s == "program" => AudioSource::FollowProgram,
            Value::String(s) if s == "routed" => AudioSource::Routed,
            // A sound card: {"card": DEVICE or null (the default), "first": 1…}.
            x if x.get("card").is_some() => AudioSource::Card {
                device: x["card"].as_str().filter(|d| !d.is_empty() && *d != "default").map(str::to_owned),
                // (Out of range is an error, not another channel or input.)
                first: u16::try_from(x["first"].as_u64().unwrap_or(1).max(1) - 1)
                    .map_err(|_| "first: a channel, from 1")?,
            },
            x => match x["input"].as_u64() {
                Some(i) => AudioSource::Input(u32::try_from(i).map_err(|_| "input: no such input")?),
                None => return Err("source: \"none\", \"program\", \"routed\", {\"input\": id} or {\"card\": device}".into()),
            },
        };
        let (wait, safety) = (net_wait(sw, v)?, net_safety(v)?);
        // A value not given stays as it is (cue actions send only the
        // source: the stream's trim and lip-sync delay were reset).
        let (gain_now, delay_now) = sw.audio_trim();
        done(
            self.set_program_part(Part::Sound, || {
                sw.audio(
                    source,
                    c.f("gain_db", f64::from(gain_now)),
                    v["delay_ms"]
                        .as_i64()
                        .map_or(delay_now, |d| d.clamp(0, 2000) as u32),
                )
            })
            .and_then(|()| match v["denoise"].as_bool() {
                Some(on) => sw.audio_denoise(on),
                None => Ok(()),
            })
            .and_then(|()| match v["take_feed"].as_bool() {
                Some(on) => sw.take_feed(on),
                None => Ok(()),
            })
            .and_then(|()| wait.map_or(Ok(()), |(mode, ms)| sw.audio_net_wait(mode, ms)))
            .and_then(|()| safety.map_or(Ok(()), |pct| sw.audio_net_safety(pct))),
        )
    }

    /// The last stage of the outputs with sound: {"on", "ceiling", "look_ahead_ms",
    /// "release"}, each optional (one not given stays).
    pub(super) fn cmd_last_stage(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let number = |k: &str| v[k].as_f64().map(|x| x as f32);
        done(c.sw.change_last_stage(|last| {
            last.on = v["on"].as_bool().unwrap_or(last.on);
            last.ceiling = number("ceiling").unwrap_or(last.ceiling);
            last.look_ahead_ms = number("look_ahead_ms").unwrap_or(last.look_ahead_ms);
            last.release = number("release").unwrap_or(last.release);
        }))
    }

    /// The monitor (§S.24): {"preview", "solo": [ids], "volume_db", "mute",
    /// "card": device ("" the default) or null (none)}, each optional.
    pub(super) fn cmd_monitor(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        let solo = match &v["solo"] {
            Value::Array(a) => Some(
                a.iter()
                    // (One out of range names no input: not another one, cut down.)
                    .filter_map(|i| u32::try_from(i.as_u64()?).ok())
                    .collect(),
            ),
            _ => None,
        };
        let card = v.get("card").map(|c| c.as_str().map(str::to_owned));
        // (Not while the saved one is tried again, which this one then replaces.)
        let sets_card = card.is_some();
        let _opening = sets_card.then(|| self.monitor_opening.lock_ok());
        c.sw.monitor(
            v["preview"].as_bool(),
            solo,
            v["volume_db"].as_f64().map(|v| v as f32),
            v["mute"].as_bool(),
            card,
        )?;
        if sets_card {
            *self.monitor_card.lock_ok() = None;
        }
        self.save_monitor();
        Ok(json!({}))
    }

    /// One input soloed on the monitor or not: {"input", "on"}.
    pub(super) fn cmd_monitor_solo(&self, c: &Call<'_>) -> Result<Value, String> {
        done(c.sw.monitor_solo(c.id("input")?, c.v["on"].as_bool().unwrap_or(true)))
    }
}

/// `net_wait` and `net_wait_ms`, when either is given: the mode and its figure, the one that
/// is not given (or null) as it is now. Refused here where it is none, before anything is
/// changed.
fn net_wait(sw: &Switcher, v: &Value) -> Result<Option<(&'static str, u32)>, String> {
    let given = |k: &str| v.get(k).filter(|x| !x.is_null());
    let (mode, ms) = (given("net_wait"), given("net_wait_ms"));
    if mode.is_none() && ms.is_none() {
        return Ok(None);
    }
    let now = sw.net_wait();
    let mode = mode.map_or(now.0, |m| m.as_str().unwrap_or(""));
    // (What is no such number is past every limit.)
    let ms = ms.map_or(now.1, |ms| {
        let whole = ms.as_u64().and_then(|ms| u32::try_from(ms).ok());
        whole.unwrap_or(u32::MAX)
    });
    Ok(Some((NetWait::of(mode, ms)?.name(), ms)))
}

/// `net_safety_pct`, when it is given and not null. Refused here where it is no possible one,
/// before anything is changed.
fn net_safety(v: &Value) -> Result<Option<u32>, String> {
    let Some(given) = v.get("net_safety_pct").filter(|x| !x.is_null()) else {
        return Ok(None);
    };
    let pct = given.as_u64().and_then(|pct| u32::try_from(pct).ok());
    match pct.filter(|pct| *pct <= Safety::MOST_PCT) {
        Some(pct) => Ok(Some(pct)),
        None => Err(format!("net_safety_pct: 0 to {}", Safety::MOST_PCT)),
    }
}
