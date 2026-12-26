//! Drivers (§V.13.3): the person the site's program (its dispatch system) puts on a
//! handset, with the channels they are in.

use super::handsets::{handset_id, no_handset};
use super::{Hub, now_ms, unkept};
use crate::model::{Driver, Handset, Switches, SwitchesGiven};
use idn_common::code::Refusal;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};

impl Hub {
    /// The site's program assigns `driver` to handset `key` (its id or name), or clears it
    /// (`None`: off shift). A driver is on one handset at a time: assigned here, taken off
    /// any other, in one step under the records' lock. Audited, with the channels whose
    /// Password or Auth gate it passes. Switches given with the driver are theirs once the
    /// assignment is stored; `Err` too when those alone can't be kept (the driver is on the
    /// handset all the same).
    pub fn assign_driver(
        &self,
        key: &str,
        driver: Option<Driver>,
        by: &str,
    ) -> Result<Value, Refusal> {
        let mut driver = driver;
        let mut switches = SwitchesGiven::default();
        if let Some(d) = &mut driver {
            d.check(self.settings().max_channels)?;
            d.tidy(now_ms());
            switches = d.take_switches();
        }
        let (h, before, moved) = {
            let _records = self.records.lock_ok();
            // (Written with `hs` let go: signing in never waits for the store. `records`
            // keeps other changes out.)
            let hs = self.hs.lock_ok().clone();
            let id = handset_id(&hs, key).ok_or_else(|| no_handset(key))?;
            let mut moved: Vec<Handset> = Vec::new();
            if let Some(d) = &driver {
                for h in hs.values() {
                    if h.id != id && h.driver.as_ref().is_some_and(|x| x.id == d.id) {
                        let mut o = h.clone();
                        o.driver = None;
                        moved.push(o);
                    }
                }
            }
            let mut h = hs[&id].clone();
            let before = h.driver.clone();
            h.driver = driver.clone();
            // (In one write: with one each, the driver was on no handset after a restart when
            // the second failed.)
            let records = moved.iter().chain(std::iter::once(&h));
            self.store.put_handsets(records).map_err(unkept)?;
            let mut hs = self.hs.lock_ok();
            for o in &moved {
                hs.insert(o.id.clone(), o.clone());
            }
            hs.insert(id, h.clone());
            (h, before, moved)
        };
        // (Stored, and before any session follows it: a refused assignment changes no switch.
        // Not kept, the assignment is followed first, then said.)
        let switched = match &driver {
            Some(d) if !switches.is_empty() => {
                self.set_switches(&format!("driver:{}", d.id), switches, by)
            }
            _ => Ok(Switches::default()),
        };
        for o in &moved {
            self.host.audit(
                by,
                "voice.driver.clear",
                json!({"handset": o.name, "driver": driver.as_ref().map(|d| d.id.clone()), "why": format!("moved to {}", h.name)}),
            );
            self.handset_follow(&o.id);
        }
        let (found, gated, unknown) = self.channels_named(
            driver
                .as_ref()
                .map(|d| d.channels.as_slice())
                .unwrap_or_default(),
        );
        match &driver {
            Some(d) => self.host.audit(
                by,
                "voice.driver.assign",
                json!({
                    "handset": h.name, "driver": d.id, "name": d.name, "roles": d.roles,
                    "channels": found, "past_gates": gated, "unknown_channels": unknown,
                    "talk_default": d.talk_default, "direct": d.direct,
                }),
            ),
            None => self.host.audit(
                by,
                "voice.driver.clear",
                json!({"handset": h.name, "driver": before.as_ref().map(|d| d.id.clone())}),
            ),
        }
        self.handset_follow(&h.id);
        switched.map_err(|e| {
            e.said(|e| format!("the driver is assigned, their switches aren't kept: {e}"))
        })?;
        Ok(json!({
            "handset": h.public(now_ms()),
            "channels": found,
            "past_gates": gated,
            "unknown_channels": unknown,
        }))
    }
}
