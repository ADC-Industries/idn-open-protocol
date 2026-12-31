//! Talkback and the user buttons: changed, and pressed.

use super::*;

impl Console {
    /// Changes talkback by a merge patch (`{"on": true}`, `{"channel": 32}`, …).
    pub fn talkback(&self, patch: &Value) -> Result<(), String> {
        self.edit(false, |s| {
            let mut t = patched::<Talkback>(&s.talkback, patch)?;
            // (The mixes it reaches are given whole: a list is not merged into the one
            // before, element by element, so a shorter or an empty one takes its place.)
            match patch.get("iem_mixes") {
                Some(Value::Array(l)) => {
                    t.iem_mixes = l
                        .iter()
                        .filter_map(|m| m.as_str().map(str::to_owned))
                        .collect();
                }
                Some(_) => t.iem_mixes.clear(),
                None => {}
            }
            s.talkback = t;
            Ok(())
        })
    }

    /// Changes user button `k` (1–8): its `label` and `action`.
    pub fn button(&self, k: usize, patch: &Value) -> Result<(), String> {
        self.edit(false, |s| {
            let b = s
                .buttons
                .get_mut(k.wrapping_sub(1))
                .ok_or(format!("buttons are 1 to {BUTTONS}"))?;
            *b = patched::<Button>(b, patch)?;
            Ok(())
        })
    }

    /// Presses user button `k` (1–8): does its action (a mute, a mute group or a DCA's
    /// mute turned over, a snapshot recalled, talkback turned over, solos cleared).
    pub fn press(&self, k: usize) -> Result<(), String> {
        self.command("press", &json!({ "button": k }))
    }

    /// [`Self::press`]'s work.
    pub(in crate::engine) fn press_now(&self, k: usize) -> Result<(), String> {
        let action = self
            .settings()
            .buttons
            .get(k.wrapping_sub(1))
            .map(|b| b.action.clone())
            .ok_or(format!("buttons are 1 to {BUTTONS}"))?;
        let (what, arg) = action.split_once(':').unwrap_or((action.as_str(), ""));
        let num = || {
            arg.trim()
                .parse::<usize>()
                .map_err(|_| format!("button {k}: {action:?} needs a number"))
        };
        match what {
            "mute" => {
                let n = num()?;
                // (A linked pair's second: the pair's mute, its first's.)
                let s = self.settings();
                let on = (1..=s.channels.len())
                    .contains(&n)
                    .then(|| s.channels[s.lead_of(n - 1)].mute);
                self.channel(n, &json!({ "mute": !on.ok_or("no such channel")? }))
            }
            "mute_group" => {
                let g = num()?;
                let on = self
                    .settings()
                    .mute_groups
                    .get(g.wrapping_sub(1))
                    .map(|m| m.on);
                self.mute_group(g, &json!({ "on": !on.ok_or("no such mute group")? }))
            }
            "dca_mute" => {
                let g = num()?;
                let on = self.settings().dca.get(g.wrapping_sub(1)).map(|d| d.mute);
                self.dca(g, &json!({ "mute": !on.ok_or("no such DCA")? }))
            }
            "snapshot" => self.snapshot_recall(arg.trim()),
            "talkback" => {
                let on = self.settings().talkback.on;
                self.talkback(&json!({ "on": !on }))
            }
            "clear_solo" => self.clear_solo(),
            // Every FX return muted or unmuted together.
            "fx_mute" => {
                let on = !self.settings().fx.iter().all(|f| f.mute);
                self.edit(false, |s| {
                    s.fx.iter_mut().for_each(|f| f.mute = on);
                    Ok(())
                })
            }
            "" => Ok(()),
            other => Err(format!("button {k}: no action {other:?}")),
        }
    }
}
