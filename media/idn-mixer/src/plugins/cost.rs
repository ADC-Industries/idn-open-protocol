//! What each plugin costs, as the host tells it a few times a second (its event `cost`),
//! with its name and its strip: for the state, and for the desk's problem `overloaded`.

use super::faults::Place;
use super::{Plugins, strip_name};
use idn_common::sync::LockOk as _;
use idn_plugin_host::Host;
use idn_plugin_host::protocol::PluginCost;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;

/// How often the host is asked to tell what the plugins cost, ms.
const TOLD_EVERY_MS: u64 = 250;

/// One plugin of a strip and what it costs.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct PluginTime {
    pub strip: String,
    /// Its place on the strip, from 0, as `insert` counts.
    pub index: usize,
    pub name: String,
    pub key: String,
    /// `None`: the host hasn't told it (yet).
    pub cost: Option<PluginCost>,
}

/// A strip's plugins, those left out of it not among them.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct StripTime {
    pub chain: u32,
    pub plugins: Vec<PluginTime>,
}

impl StripTime {
    /// Its plugins' mean time a block, one after the other, µs; `None`: not told (yet).
    pub fn block_us(&self) -> Option<f64> {
        let told: Vec<f64> = self
            .plugins
            .iter()
            .filter_map(|p| Some(p.cost?.mean_us))
            .collect();
        (!told.is_empty()).then(|| told.iter().sum())
    }
}

/// `us` as a share of a block of `period_us`, in percent.
pub(crate) fn share_pct(us: f64, period_us: f64) -> f64 {
    if period_us > 0.0 {
        (us / period_us * 1000.0).round() / 10.0
    } else {
        0.0
    }
}

/// The up to `most` plugins of `strips` with the largest mean time, the largest first; those
/// that take none, or aren't told, are not among them.
pub(crate) fn costliest(strips: Vec<StripTime>, most: usize) -> Vec<PluginTime> {
    let mean = |p: &PluginTime| p.cost.map_or(0.0, |c| c.mean_us);
    let mut all: Vec<PluginTime> = strips
        .into_iter()
        .flat_map(|s| s.plugins)
        .filter(|p| mean(p) > 0.0)
        .collect();
    all.sort_by(|a, b| mean(b).total_cmp(&mean(a)));
    all.truncate(most);
    all
}

/// The state's `plugins.strips`, for blocks of `period_us`; `late`: a chain's blocks that
/// weren't done in time.
pub(crate) fn listed(
    strips: &[StripTime],
    period_us: f64,
    late: impl Fn(u32) -> u64,
) -> Vec<Value> {
    let r = |us: f64| (us * 10.0).round() / 10.0;
    strips
        .iter()
        .map(|s| {
            let plugins: Vec<Value> = s
                .plugins
                .iter()
                .map(|p| {
                    // (Elapsed times, not processor time: an interruption of the plugin's
                    // thread is in the worst and in the count.)
                    json!({
                        "index": p.index,
                        "name": p.name,
                        "key": p.key,
                        "block_us": p.cost.map(|c| c.mean_us),
                        "block_worst_us": p.cost.map(|c| c.worst_us),
                        "over_share": p.cost.map(|c| c.over),
                    })
                })
                .collect();
            let us = s.block_us();
            json!({
                "strip": strip_name(s.chain),
                "block_us": us.map(r),
                "load_pct": us.map(|us| share_pct(us, period_us)),
                "late_blocks": late(s.chain),
                "plugins": plugins,
            })
        })
        .collect()
}

impl Plugins {
    /// The share of a block's time past which one plugin's block counts as over
    /// ([`crate::desk::Settings::plugins_over_share`]): told to the host when it is another.
    /// Never waits.
    pub(crate) fn set_over_share(&self, share: f32) {
        if self.over_share.swap(share.to_bits(), Ordering::SeqCst) == share.to_bits() {
            return;
        }
        // (One being started is asked with the new share once it runs.)
        let host = self.current.lock_ok().upgrade();
        if let Some(h) = host {
            self.ask_costs(&h);
        }
    }

    /// Asks `h` to tell what its plugins cost from now on.
    pub(super) fn ask_costs(&self, h: &Host) {
        let share = f32::from_bits(self.over_share.load(Ordering::SeqCst));
        h.tell(json!({"cmd": "cost", "every_ms": TOLD_EVERY_MS, "over_share": share}));
    }

    /// Every strip's plugins that are loaded, and what each costs.
    pub(crate) fn times(&self) -> Vec<StripTime> {
        let costs = self.costs.lock_ok().clone();
        let built = self.built.lock_ok();
        built
            .iter()
            .map(|(&chain, b)| {
                // (Figures of the chain as it was before, with other plugins: not these'.)
                let told = costs.get(&chain).filter(|c| c.len() == b.inserts.len());
                let plugins = (0..b.inserts.len())
                    .filter(|i| !b.empty.contains(i))
                    .map(|index| {
                        let place = Place::of(&b.inserts, index);
                        PluginTime {
                            strip: strip_name(chain),
                            index,
                            name: place.called().to_owned(),
                            cost: told.map(|c| c[index]),
                            key: place.key,
                        }
                    })
                    .collect();
                StripTime { chain, plugins }
            })
            .collect()
    }
}
