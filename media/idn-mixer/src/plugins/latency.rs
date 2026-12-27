//! The chains' latency and tails: when they are asked for again, which chains don't
//! answer, and which may sleep.

use super::{Plugins, QUICK, SILENT_AGAIN, Silent, tails_of};
use idn_common::backoff::Backoff;
use idn_common::sync::LockOk as _;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long after a plugin, its settings or its window changed its latency is looked at
/// each round; else once in [`LATENCY_EVERY`].
pub(super) const LATENCY_SETTLES: Duration = Duration::from_secs(10);

/// How often the chains are asked for their latency while nothing changes. The question is
/// also what makes a chain's main thread in the host look at what its plugins ask of it (a
/// callback, a restart, a restart to try again): no longer than this.
pub(super) const LATENCY_EVERY: Duration = Duration::from_secs(1);

impl Plugins {
    /// Whether the chains are to be asked for their latency at `now`: each time for some
    /// seconds after a plugin or its settings changed and while a plugin's window is open,
    /// else once a second. (Asked four times a second for good, a desk at rest woke every
    /// chain's threads for an answer that never changed.)
    pub fn latency_due(&self, now: Instant) -> bool {
        let since = |t: &Mutex<Instant>| now.saturating_duration_since(*t.lock_ok());
        since(&self.moved) < LATENCY_SETTLES
            || !self.windows.lock_ok().is_empty()
            || since(&self.latency_asked) >= LATENCY_EVERY
    }

    /// Asks each chain for its latency again (a plugin may know it only once it runs);
    /// whether any changed.
    pub fn poll_latency(&self) -> bool {
        *self.latency_asked.lock_ok() = Instant::now();
        let ids: Vec<u32> = self.built.lock_ok().keys().copied().collect();
        if ids.is_empty() {
            return false;
        }
        let Ok(host) = self.running_host() else {
            return false;
        };
        let mut changed = false;
        for id in ids {
            if !self.ask_now(id) {
                continue;
            }
            let r = host.request(json!({"cmd": "latency", "chain": id}), QUICK);
            self.answered(id, r.is_ok());
            let Ok(r) = r else {
                continue;
            };
            let Some(l) = r["latency"].as_u64().map(|l| l as u32) else {
                continue;
            };
            if let Some(b) = self.built.lock_ok().get_mut(&id) {
                b.tails = tails_of(&r);
                if b.latency != l {
                    b.latency = l;
                    changed = true;
                    self.changed.lock_ok().insert(id);
                }
            }
        }
        if changed {
            *self.moved.lock_ok() = Instant::now();
        }
        changed
    }

    /// Chain `id` answered the desk, or didn't in time.
    pub(super) fn answered(&self, id: u32, yes: bool) {
        let mut all = self.silent.lock_ok();
        if yes {
            all.remove(&id);
            return;
        }
        let s = all.entry(id).or_insert_with(|| Silent {
            times: 0,
            waits: Backoff::new(SILENT_AGAIN.0, SILENT_AGAIN.1),
            next: Instant::now(),
        });
        s.times += 1;
        s.next = Instant::now() + s.waits.next();
    }

    /// Whether chain `id` is asked now: it answers, or it is its turn again.
    pub(super) fn ask_now(&self, id: u32) -> bool {
        let all = self.silent.lock_ok();
        all.get(&id).is_none_or(|s| s.next <= Instant::now())
    }

    /// The chains whose plugins may stop being run while their strip is silent, with how long
    /// they sound on after it (samples), and the chains whose plugins changed since last
    /// asked, to be run again first. Not one with a plugin's own window open: it shows what
    /// it hears, and its knobs are taken as it processes.
    pub fn sleepers(&self) -> (BTreeMap<u32, u32>, BTreeSet<u32>) {
        let changed = std::mem::take(&mut *self.changed.lock_ok());
        let open: BTreeSet<u32> = self.windows.lock_ok().iter().map(|w| w.0).collect();
        let built = self.built.lock_ok();
        let tails = built
            .iter()
            .filter(|(id, _)| !open.contains(*id))
            .filter_map(|(&id, b)| Some((id, b.tail()?)))
            .collect();
        (tails, changed)
    }

    /// The chains and their latency now.
    pub fn chains(&self) -> BTreeMap<u32, u32> {
        self.built
            .lock_ok()
            .iter()
            .map(|(&id, b)| (id, b.latency))
            .collect()
    }
}
