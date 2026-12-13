//! Drivers (§V.13.3): the person the site's program (its dispatch system) puts on a
//! handset, with the channels they are in.

use super::handsets::handset_id;
use super::{Hub, now_ms};
use crate::model::{Access, Driver, Handset};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeSet;

impl Hub {
    /// The site's program assigns `driver` to handset `key` (its id or name), or clears it
    /// (`None`: off shift). A driver is on one handset at a time: assigned here, taken off
    /// any other, in one step under the records' lock. Audited, with the channels whose
    /// Password or Auth gate it passes.
    pub fn assign_driver(
        &self,
        key: &str,
        driver: Option<Driver>,
        by: &str,
    ) -> Result<Value, String> {
        let mut driver = driver;
        if let Some(d) = &mut driver {
            d.check()?;
            d.id = d.id.trim().to_owned();
            d.name = d.name.trim().to_owned();
            d.roles = d.roles.iter().map(|r| r.trim().to_owned()).collect();
            let mut seen = BTreeSet::new();
            d.channels = d
                .channels
                .iter()
                .map(|c| c.trim().to_owned())
                .filter(|c| seen.insert(c.to_lowercase()))
                .collect();
            d.since_ms = now_ms();
        }
        let (h, before, moved) = {
            let mut hs = self.hs.lock_ok();
            let id = handset_id(&hs, key).ok_or_else(|| format!("no handset {}", key.trim()))?;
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
            for o in &moved {
                self.store.put_handset(o).map_err(|e| e.to_string())?;
            }
            self.store.put_handset(&h).map_err(|e| e.to_string())?;
            for o in &moved {
                hs.insert(o.id.clone(), o.clone());
            }
            hs.insert(id, h.clone());
            (h, before, moved)
        };
        for o in &moved {
            self.host.audit(
                by,
                "voice.driver.clear",
                json!({"handset": o.name, "driver": driver.as_ref().map(|d| d.id.clone()), "why": format!("moved to {}", h.name)}),
            );
            self.handset_follow(&o.id);
        }
        let chans = self.channels();
        let (mut found, mut unknown, mut gated) = (Vec::new(), Vec::new(), Vec::new());
        for n in driver.iter().flat_map(|d| d.channels.iter()) {
            match chans.iter().find(|c| c.name.eq_ignore_ascii_case(n)) {
                Some(c) => {
                    found.push(c.name.clone());
                    if matches!(c.access, Access::Password { .. } | Access::Auth { .. }) {
                        gated.push(c.name.clone());
                    }
                }
                None => unknown.push(n.clone()),
            }
        }
        match &driver {
            Some(d) => self.host.audit(
                by,
                "voice.driver.assign",
                json!({
                    "handset": h.name, "driver": d.id, "name": d.name, "roles": d.roles,
                    "channels": found, "past_gates": gated, "unknown_channels": unknown,
                }),
            ),
            None => self.host.audit(
                by,
                "voice.driver.clear",
                json!({"handset": h.name, "driver": before.as_ref().map(|d| d.id.clone())}),
            ),
        }
        self.handset_follow(&h.id);
        Ok(json!({
            "handset": h.public(now_ms()),
            "channels": found,
            "past_gates": gated,
            "unknown_channels": unknown,
        }))
    }
}
