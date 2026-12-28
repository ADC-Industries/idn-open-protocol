//! The sound's commands: the program's sound (its source, trim, delay, noise removal, the
//! feed taken) and the monitor.

use super::*;
use crate::service::kept_program::Part;

impl Service {
    /// The program's sound. Without `source` (§S.26): `take_feed` and `denoise`, each when
    /// given (true or false; anything else refused), the source, gain and delay as they
    /// are. With it: the source, and the gain, delay, `denoise` and `take_feed` given.
    pub(super) fn cmd_audio(&self, c: &Call<'_>) -> Result<Value, String> {
        let v = c.v;
        if v.get("source").is_none() && (v.get("take_feed").is_some() || v.get("denoise").is_some())
        {
            self.audio_flags(c)
        } else {
            self.audio_source(c)
        }
    }

    /// `take_feed` and `denoise` alone (no `source`).
    fn audio_flags(&self, c: &Call<'_>) -> Result<Value, String> {
        let (sw, v) = (c.sw, c.v);
        let flag = |k: &str| match v.get(k) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(format!("{k}: true or false")),
        };
        let (take, denoise) = (flag("take_feed")?, flag("denoise")?);
        if v.get("gain_db").is_some() || v.get("delay_ms").is_some() {
            return Err("gain_db and delay_ms need \"source\" in the same call (the present one is in the state)".into());
        }
        if let Some(on) = take {
            sw.take_feed(on)?;
        }
        if let Some(on) = denoise {
            sw.audio_denoise(on)?;
        }
        Ok(json!({}))
    }

    /// The source, with its gain, delay, `denoise` and `take_feed`.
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
            }),
        )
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
