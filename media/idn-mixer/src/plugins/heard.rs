//! What the plugin host tells by itself (a knob turned, a window closed, a plugin that
//! stopped answering), taken by the thread that reads its events.

use super::Plugins;
use super::faults::Fault;
use idn_common::sync::LockOk as _;
use idn_plugin_host::protocol::{PluginCost, cost_read};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// What the host's events change of a desk's [`Plugins`] (its fields of these names),
/// for the thread that reads them.
pub(super) struct Heard {
    moved: Arc<Mutex<Instant>>,
    dirty: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    windows: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    errors: Arc<Mutex<BTreeMap<u32, Fault>>>,
    stuck_since: Arc<Mutex<BTreeMap<u32, Instant>>>,
    not_started: Arc<Mutex<BTreeMap<(u32, usize), String>>>,
    changed: Arc<Mutex<BTreeSet<u32>>>,
    costs: Arc<Mutex<BTreeMap<u32, Vec<PluginCost>>>>,
}

impl Heard {
    /// Takes one of the host's events (`idn_plugin_host::protocol`).
    pub(super) fn event(&self, e: &Value) {
        let at = (
            e["chain"].as_u64().unwrap_or(0) as u32,
            e["index"].as_u64().unwrap_or(0) as usize,
        );
        let why = |otherwise: &str| e["error"].as_str().unwrap_or(otherwise).to_owned();
        // Stuck since the first word of it.
        let stuck = |why: String| {
            self.stuck_since
                .lock_ok()
                .entry(at.0)
                .or_insert_with(Instant::now);
            self.errors.lock_ok().insert(at.0, why.into());
        };
        // (What it says of a chain's plugins may change the chain's latency.)
        if matches!(
            e["event"].as_str(),
            Some("param" | "running" | "plugin_failed" | "plugin_running")
        ) {
            *self.moved.lock_ok() = Instant::now();
            self.changed.lock_ok().insert(at.0);
        }
        match e["event"].as_str() {
            Some("param") => {
                self.dirty.lock_ok().insert(at);
            }
            Some("editor_closed") => {
                self.windows.lock_ok().remove(&at);
            }
            // A chain whose plugin stopped answering plays dry until it answers again:
            // shown with the strip's plugins.
            Some("stuck") => {
                stuck("a plugin stopped answering: this strip plays without its plugins".into());
            }
            // A chain whose audio thread ended in the host (a plugin crashed it): as a
            // stuck one, with why, set aside in turn.
            Some("failed") => stuck(why(
                "a plugin crashed: this strip plays without its plugins",
            )),
            Some("running") => {
                self.stuck_since.lock_ok().remove(&at.0);
                self.errors.lock_ok().remove(&at.0);
            }
            // One plugin that couldn't be started again: its chain plays on without it, so
            // it isn't stuck. (Taken for that, the whole host was let go of ten seconds
            // on, and the strip lost its other plugins.)
            Some("plugin_failed") => {
                let why = why("a plugin couldn't be started again: this strip plays without it");
                self.not_started.lock_ok().insert(at, why);
            }
            Some("plugin_running") => {
                self.not_started.lock_ok().remove(&at);
            }
            // What every chain's plugins cost, all at once.
            Some("cost") => {
                let all = cost_read(e).into_iter().map(|c| (c.chain, c.plugins));
                *self.costs.lock_ok() = all.collect();
            }
            _ => {}
        }
    }
}

impl Plugins {
    /// What the host's events change, for the thread that reads them.
    pub(super) fn heard(&self) -> Heard {
        Heard {
            moved: self.moved.clone(),
            dirty: self.dirty.clone(),
            windows: self.windows.clone(),
            errors: self.errors.clone(),
            stuck_since: self.stuck_since.clone(),
            not_started: self.not_started.clone(),
            changed: self.changed.clone(),
            costs: self.costs.clone(),
        }
    }
}
