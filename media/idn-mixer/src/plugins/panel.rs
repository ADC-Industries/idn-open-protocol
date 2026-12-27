//! What a panel asks of a running plugin: its parameters, its levels and its own window.

use super::faults::Place;
use super::{Plugins, QUICK, strip_name};
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::time::Instant;

impl Plugins {
    pub(super) fn check(&self, chain: u32, index: usize) -> Result<(), String> {
        match self.built.lock_ok().get(&chain) {
            Some(b) if b.empty.contains(&index) => Err(format!(
                "{} isn't loaded: its strip plays without it",
                Place::of(&b.inserts, index).called()
            )),
            Some(b) if index < b.inserts.len() => Ok(()),
            Some(_) => Err("no such plugin".into()),
            None => Err(format!("{} has no plugins running", strip_name(chain))),
        }
    }

    /// A plugin's parameters, as the panel shows them.
    pub fn params(&self, chain: u32, index: usize) -> Result<Value, String> {
        self.check(chain, index)?;
        let mut r = self.running_host()?.request(
            json!({"cmd": "params", "chain": chain, "index": index}),
            QUICK,
        )?;
        r.as_object_mut().map(|o| o.remove("id"));
        Ok(r)
    }

    /// Sets a parameter; the chain's latency now, if it changed.
    pub fn set(
        &self,
        chain: u32,
        index: usize,
        param: u32,
        value: f64,
    ) -> Result<Option<u32>, String> {
        self.check(chain, index)?;
        let r = self.running_host()?.request(
            json!({"cmd": "set", "chain": chain, "index": index, "param": param, "value": value}),
            QUICK,
        )?;
        self.dirty.lock_ok().insert((chain, index));
        *self.moved.lock_ok() = Instant::now();
        self.changed.lock_ok().insert(chain);
        let latency = r["latency"].as_u64().map(|l| l as u32);
        let mut built = self.built.lock_ok();
        Ok(match (built.get_mut(&chain), latency) {
            (Some(b), Some(l)) if b.latency != l => {
                b.latency = l;
                Some(l)
            }
            _ => None,
        })
    }

    /// A chain's plugins' output peaks (dBFS, one per plugin in order) since last asked.
    pub fn levels(&self, chain: u32) -> Result<Value, String> {
        if !self.built.lock_ok().contains_key(&chain) {
            return Ok(json!({ "levels": [] }));
        }
        let mut r = self
            .running_host()?
            .request(json!({"cmd": "levels", "chain": chain}), QUICK)?;
        r.as_object_mut().map(|o| o.remove("id"));
        Ok(r)
    }

    /// Shows a plugin's own window (§M.10) on this machine's desktop, inside the
    /// application's window `parent` (`x11:ID`, `hwnd:ID`) or as a window of its own; or
    /// closes it (`open` false).
    pub fn editor(
        &self,
        chain: u32,
        index: usize,
        open: bool,
        parent: Option<&str>,
        title: &str,
    ) -> Result<Value, String> {
        self.check(chain, index)?;
        let h = self.running_host()?;
        if open {
            let mut req = json!({"cmd": "editor", "chain": chain, "index": index, "title": title});
            if let Some(p) = parent {
                req["parent"] = json!(p);
            }
            let mut r = h.request(req, QUICK)?;
            r.as_object_mut().map(|o| o.remove("id"));
            self.windows.lock_ok().insert((chain, index));
            Ok(r)
        } else {
            h.request(
                json!({"cmd": "editor_close", "chain": chain, "index": index}),
                QUICK,
            )?;
            self.windows.lock_ok().remove(&(chain, index));
            Ok(json!({"open": false}))
        }
    }

    /// Whether a plugin's own window is open.
    pub fn editor_open(&self, chain: u32, index: usize) -> bool {
        self.windows.lock_ok().contains(&(chain, index))
    }

    /// The plugins whose own window is open: (chain, index).
    pub fn editors(&self) -> Vec<(u32, usize)> {
        self.windows.lock_ok().iter().copied().collect()
    }
}
