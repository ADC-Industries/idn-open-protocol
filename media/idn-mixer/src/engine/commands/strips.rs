//! The strips' commands: channels (a linked pair's two together), buses, mute groups and DCAs
//! changed by merge patches, and solos cleared.

use super::*;
use crate::desk::PAIR_OWN;
use serde_json::Map;

impl Console {
    /// Changes channel `n` (1-based) by a JSON merge patch of its settings
    /// (`{"fader": -6, "eq": …}`), all or nothing. `hpf_on` / `lpf_on` (true or false)
    /// switch a filter at its last frequency. The second channel of a linked pair keeps
    /// its own [`PAIR_OWN`]; the rest of its patch goes to the pair's first, whose
    /// settings the pair plays with (and the second is given). Only an odd-numbered
    /// channel starts a pair (`link`).
    pub fn channel(&self, n: usize, patch: &Value) -> Result<(), String> {
        self.channels(&[n], patch)
    }

    /// The same merge patch on channels `ns` (1-based), as [`Self::channel`], all or
    /// nothing.
    pub fn channels(&self, ns: &[usize], patch: &Value) -> Result<(), String> {
        self.edit(false, |s| {
            ns.iter().try_for_each(|&n| patch_channel(s, n, patch))
        })?;
        if patch.get("shown").is_some() {
            self.placed_by_hand(ns);
        }
        Ok(())
    }

    /// Changes a bus (`main`, `1`–`8` for the aux buses, `headphones`) by a merge patch.
    pub fn bus(&self, which: &str, patch: &Value) -> Result<(), String> {
        self.bus_strip(named_bus(&json!({ "bus": which }))?, patch)
    }

    /// Changes bus strip `k` (main, aux 1–8, groups, matrix mixes, headphones; as
    /// [`crate::desk::named_bus`] gives it) by a merge patch.
    pub fn bus_strip(&self, k: usize, patch: &Value) -> Result<(), String> {
        self.edit(false, |s| {
            let b = s.bus_mut(k).ok_or("no such bus")?;
            *b = patched::<Bus>(b, patch)?;
            Ok(())
        })
    }

    /// Changes mute group `k` (1–8) by a merge patch (`{"on": true}`, `{"name": …}`).
    pub fn mute_group(&self, k: usize, patch: &Value) -> Result<(), String> {
        self.edit(false, |s| {
            let g = s
                .mute_groups
                .get_mut(k.wrapping_sub(1))
                .ok_or(format!("mute groups are 1 to {MUTE_GROUPS}"))?;
            *g = patched::<MuteGroup>(g, patch)?;
            Ok(())
        })
    }

    /// Changes DCA group `k` (1–16) by a merge patch (`{"fader": -6}`, `{"mute": true}`).
    pub fn dca(&self, k: usize, patch: &Value) -> Result<(), String> {
        self.edit(false, |s| {
            let g = s
                .dca
                .get_mut(k.wrapping_sub(1))
                .ok_or(format!("DCA groups are 1 to {DCA}"))?;
            *g = patched::<Dca>(g, patch)?;
            Ok(())
        })
    }

    /// Clears every solo and listen.
    pub fn clear_solo(&self) -> Result<(), String> {
        self.edit(false, |s| {
            for c in &mut s.channels {
                c.solo = false;
            }
            for k in 0..BUS_STRIPS {
                if let Some(b) = s.bus_mut(k) {
                    b.listen = false;
                }
            }
            Ok(())
        })
    }
}

/// Patches channel `n` (from 1) of `s`: a linked pair's second keeps [`PAIR_OWN`], the
/// rest goes to its first. `link: true` on an even-numbered channel not in a pair is
/// refused: a pair starts on an odd-numbered channel.
fn patch_channel(s: &mut Settings, n: usize, patch: &Value) -> Result<(), String> {
    let count = s.channels.len();
    let i = n.wrapping_sub(1);
    if i >= count {
        return Err(format!("channels are 1 to {count}"));
    }
    let lead = s.lead_of(i);
    if i % 2 == 1 && lead == i && patch.get("link").and_then(Value::as_bool) == Some(true) {
        return Err(format!(
            "link: a stereo pair starts on an odd-numbered channel (link channel {i} to {n})"
        ));
    }
    let Some(all) = patch.as_object().filter(|_| lead != i) else {
        return patch_one(&mut s.channels[i], patch, patch);
    };
    let (own, rest): (Map<String, Value>, Map<String, Value>) = all
        .clone()
        .into_iter()
        .partition(|(k, _)| PAIR_OWN.contains(&k.as_str()));
    // An input patched to the second puts the pair on the desk (its first's `shown`).
    let mut rest = Value::Object(rest);
    if own
        .get("source")
        .and_then(Value::as_u64)
        .is_some_and(|k| k > 0)
        && rest.get("shown").is_none()
    {
        rest["shown"] = json!(true);
    }
    patch_one(&mut s.channels[i], &Value::Object(own), &Value::Null)?;
    patch_one(&mut s.channels[lead], &rest, &rest)
}

/// One channel patched (`hpf_on` / `lpf_on` taken out first); `source_of` the patch whose
/// `source` puts it on the desk.
fn patch_one(c: &mut Channel, patch: &Value, source_of: &Value) -> Result<(), String> {
    let mut patch = patch.clone();
    if let Some(o) = patch.as_object_mut() {
        for (key, f, f_last, last) in [
            ("hpf_on", "hpf", "hpf_last", c.hpf_last),
            ("lpf_on", "lpf", "lpf_last", c.lpf_last),
        ] {
            let Some(on) = o.remove(key) else { continue };
            let on = on.as_bool().ok_or(format!("{key}: true or false"))?;
            let now = if f == "hpf" { c.hpf } else { c.lpf };
            // A frequency given with it: a number (Hz; 0 or less: none given).
            let given = match o.get(f) {
                None | Some(Value::Null) => None,
                Some(v) => Some(v.as_f64().ok_or(format!("{f}: a frequency in Hz"))?),
            }
            .filter(|v| *v > 0.0 && v.is_finite());
            if !on {
                // Off: a frequency given is the one it comes back on at.
                if let Some(g) = given {
                    o.insert(f_last.into(), json!(g));
                }
                o.insert(f.into(), json!(0.0));
            } else if given.is_none() {
                // On at the frequency it has, else its last (not off with `"hpf": 0`).
                o.insert(f.into(), json!(if now > 0.0 { now } else { last }));
            }
        }
    }
    *c = patched::<Channel>(c, &patch)?;
    // An input patched to it puts it on the desk, to stay until parked, routed or not
    // (§M.17), unless the patch says otherwise.
    if source_of["source"].as_u64().is_some_and(|k| k > 0) && source_of.get("shown").is_none() {
        c.shown = Some(true);
    }
    Ok(())
}
