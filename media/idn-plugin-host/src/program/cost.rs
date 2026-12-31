//! What each plugin costs: how long its processing takes, a block, measured on its chain's
//! audio thread and told to the desk a few times a second once it asks (`cost`).
//!
//! The audio thread writes atomics only: nothing is locked, allocated or sent there. One
//! thread of low priority reads them for every chain at once, so a chain's own threads are
//! never woken for it, and one busy in a plugin doesn't hold the figures up.

use crate::protocol::{COST_OVER_SHARE, ChainCost, Msg, PluginCost, cost_event, made};
use idn_common::rt as priority;
use idn_common::sync::LockOk as _;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The worst is kept over the running window of this long and the one before it, ns.
const WINDOW_NS: u64 = 10_000_000_000;
/// The mean follows a change over about this long, ns.
const SMOOTH_NS: f64 = 1e9;

/// The share of a block's time past which a plugin's block counts as over (an f64's bits),
/// as the desk last said.
static OVER_SHARE: AtomicU64 = AtomicU64::new(COST_OVER_SHARE.to_bits());

/// Each chain's plugins' costs, by place. Never taken by an audio thread.
static LISTED: Mutex<BTreeMap<u32, Costs>> = Mutex::new(BTreeMap::new());

type Costs = Arc<Vec<Arc<Cost>>>;

fn ns(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// The longest time over the running window and the one before it.
#[derive(Default)]
struct Worst {
    /// When the running window began.
    start: AtomicU64,
    running: AtomicU64,
    ended: AtomicU64,
}

impl Worst {
    /// A block that took `took`, at `now` (both ns).
    fn note(&self, took: u64, now: u64) {
        let age = now.saturating_sub(self.start.load(Ordering::Relaxed));
        if age < WINDOW_NS {
            self.running.fetch_max(took, Ordering::Relaxed);
            return;
        }
        // (A window with no block at all between them: the running one is too old to count.)
        let was = if age < 2 * WINDOW_NS {
            self.running.load(Ordering::Relaxed)
        } else {
            0
        };
        // (The ended one first: a reader in between sees the old worst twice, never none.)
        self.ended.store(was, Ordering::Release);
        self.running.store(took, Ordering::Release);
        self.start.store(now, Ordering::Release);
    }

    /// The worst over the last 10 to 20 s; none once there was no block for as long.
    fn worst(&self, now: u64) -> u64 {
        if now.saturating_sub(self.start.load(Ordering::Acquire)) >= 2 * WINDOW_NS {
            return 0;
        }
        let running = self.running.load(Ordering::Acquire);
        running.max(self.ended.load(Ordering::Acquire))
    }
}

/// One plugin's cost. Its chain's audio thread alone writes it, the reporting thread alone
/// reads it.
pub(super) struct Cost {
    /// Its times are counted from here.
    made: Instant,
    /// Blocks it processed, and as many when it was last told.
    runs: AtomicU64,
    told: AtomicU64,
    /// The last block's time, ns, and the smoothed mean's (an f64's bits).
    last: AtomicU64,
    mean: AtomicU64,
    worst: Worst,
    /// Blocks in which it alone took more than the share.
    over: AtomicU64,
}

impl Cost {
    pub(super) fn new() -> Cost {
        Cost {
            made: Instant::now(),
            runs: AtomicU64::new(0),
            told: AtomicU64::new(0),
            last: AtomicU64::new(0),
            mean: AtomicU64::new(0),
            worst: Worst::default(),
            over: AtomicU64::new(0),
        }
    }

    /// Its processing of a block that lasts `period`, from `began` to `ended`.
    pub(super) fn note(&self, began: Instant, ended: Instant, period: Duration) {
        let share = f64::from_bits(OVER_SHARE.load(Ordering::Relaxed));
        self.took(
            ns(ended.saturating_duration_since(began)),
            ns(period),
            share,
            ns(ended.saturating_duration_since(self.made)),
        );
    }

    /// A block of `period` that took it `took`, at `now` (all ns), over once it is more than
    /// `share` of the period.
    fn took(&self, took: u64, period: u64, share: f64, now: u64) {
        let runs = self.runs.load(Ordering::Relaxed);
        let (t, p) = (took as f64, period as f64);
        let mean = if runs == 0 {
            t
        } else {
            let mean = f64::from_bits(self.mean.load(Ordering::Relaxed));
            mean + (t - mean) * (p / SMOOTH_NS).min(1.0)
        };
        self.last.store(took, Ordering::Relaxed);
        self.mean.store(mean.to_bits(), Ordering::Relaxed);
        self.worst.note(took, now);
        if period > 0 && t > p * share {
            self.over.fetch_add(1, Ordering::Relaxed);
        }
        // (Last: who sees this block counted sees its figures.)
        self.runs.store(runs + 1, Ordering::Release);
    }

    /// Its figures at `now` (ns), to be told: no time while it isn't run (bypassed, its chain
    /// asleep), which is when it had no block since they were last told.
    fn tell(&self, now: u64) -> PluginCost {
        let us = |ns: f64| (ns / 100.0).round() / 10.0;
        let runs = self.runs.load(Ordering::Acquire);
        let ran = self.told.swap(runs, Ordering::Relaxed) != runs;
        let (last, mean) = if ran {
            (
                self.last.load(Ordering::Relaxed) as f64,
                f64::from_bits(self.mean.load(Ordering::Relaxed)),
            )
        } else {
            (0.0, 0.0)
        };
        PluginCost {
            last_us: us(last),
            mean_us: us(mean),
            worst_us: us(self.worst.worst(now) as f64),
            over: self.over.load(Ordering::Relaxed),
        }
    }
}

/// A chain's place among those told; off it once dropped.
pub(super) struct Listed {
    chain: u32,
    costs: Costs,
}

impl Listed {
    /// Chain `chain` with its plugins' costs, by place, in place of one before of its number.
    pub(super) fn new(chain: u32, costs: Vec<Arc<Cost>>) -> Listed {
        let costs: Costs = Arc::new(costs);
        LISTED.lock_ok().insert(chain, costs.clone());
        Listed { chain, costs }
    }
}

impl Drop for Listed {
    fn drop(&mut self) {
        let mut all = LISTED.lock_ok();
        // (Not the one made since under its number.)
        if all
            .get(&self.chain)
            .is_some_and(|c| Arc::ptr_eq(c, &self.costs))
        {
            all.remove(&self.chain);
        }
    }
}

/// Every chain's figures at `now`.
fn all(now: Instant) -> Vec<ChainCost> {
    let listed = LISTED.lock_ok();
    listed
        .iter()
        .map(|(&chain, costs)| ChainCost {
            chain,
            plugins: costs
                .iter()
                .map(|c| c.tell(ns(now.saturating_duration_since(c.made))))
                .collect(),
        })
        .collect()
}

/// The desk's `cost` request: the share taken, and the figures told on `out` from now on.
/// `every`: how often, ms, for the thread that tells them, once there is one.
pub(super) fn asked(v: &Value, every: &mut Option<Arc<AtomicU64>>, out: &Sender<Msg>) -> Value {
    if let Some(s) = v["over_share"].as_f64().filter(|s| *s > 0.0) {
        OVER_SHARE.store(s.to_bits(), Ordering::Relaxed);
    }
    let ms = v["every_ms"].as_u64().unwrap_or(250).clamp(50, 10_000);
    if let Some(e) = every {
        e.store(ms, Ordering::Relaxed);
        return json!({"ok": true});
    }
    let e = Arc::new(AtomicU64::new(ms));
    let (waits, out) = (e.clone(), out.clone());
    let started = std::thread::Builder::new()
        .name("costs".into())
        .spawn(move || {
            priority::background_this_thread();
            let mut last: Vec<ChainCost> = Vec::new();
            loop {
                std::thread::sleep(Duration::from_millis(waits.load(Ordering::Relaxed)));
                let now = all(Instant::now());
                // (Nothing runs: nothing to tell.)
                if now == last {
                    continue;
                }
                let event = cost_event(&now);
                // (Made into bytes here, not on the thread that writes the sound.)
                if out.send(made(&event).unwrap_or(Msg::Json(event))).is_err() {
                    break;
                }
                last = now;
            }
        });
    match started {
        Ok(_) => {
            *every = Some(e);
            json!({"ok": true})
        }
        Err(e) => json!({"error": format!("no thread to tell the plugins' cost: {e}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: u64 = 1_000_000_000;
    /// 96 samples at 48 kHz, ns.
    const BLOCK: u64 = 2_000_000;

    /// The worst is over the running 10 s and the 10 s before them, the one before that
    /// forgotten; with no block for 20 s there is none.
    #[test]
    fn the_worst_is_over_two_windows() {
        let w = Worst::default();
        assert_eq!(w.worst(0), 0);
        w.note(300, S);
        w.note(100, 2 * S);
        assert_eq!(w.worst(2 * S), 300);
        // A new 10 s: the 300 still counts, as the window just ended.
        w.note(50, 10 * S);
        assert_eq!(w.worst(11 * S), 300);
        w.note(80, 12 * S);
        // Another: the 300 is gone, the 80 is the ended window's.
        w.note(10, 20 * S);
        assert_eq!(w.worst(20 * S), 80);
        w.note(900, 21 * S);
        assert_eq!(w.worst(21 * S), 900);
        // Not run any more: gone after 20 s, and not brought back by the next block.
        assert_eq!(w.worst(39 * S), 900);
        assert_eq!(w.worst(40 * S), 0);
        w.note(7, 45 * S);
        assert_eq!(w.worst(45 * S), 7);
    }

    /// Only blocks that took more than the share of their own time count, by the share as it
    /// is then; a block without samples never does.
    #[test]
    fn blocks_over_the_share_are_counted() {
        let c = Cost::new();
        let over = |took: u64, period: u64, share: f64| {
            c.took(took, period, share, 0);
            c.over.load(Ordering::Relaxed)
        };
        assert_eq!(over(900_000, BLOCK, 0.5), 0);
        assert_eq!(over(1_000_000, BLOCK, 0.5), 0, "half is not over half");
        assert_eq!(over(1_000_001, BLOCK, 0.5), 1);
        assert_eq!(over(900_000, BLOCK, 0.25), 2, "a smaller share");
        assert_eq!(over(900_000, BLOCK / 2, 0.5), 3, "a shorter block");
        assert_eq!(over(900_000, 0, 0.5), 3);
    }

    /// The mean begins at the first block's time and follows a change over about a second;
    /// a plugin not run since the figures were last told takes no time, its count kept.
    #[test]
    fn the_mean_follows_and_a_plugin_not_run_takes_no_time() {
        let c = Cost::new();
        let mut now = 0;
        let mut run = |blocks: u64, took: u64| {
            for _ in 0..blocks {
                now += BLOCK;
                c.took(took, BLOCK, 0.5, now);
            }
            c.tell(now)
        };
        let first = run(1, 200_000);
        assert_eq!((first.last_us, first.mean_us), (200.0, 200.0));
        // One long block hardly moves it; the worst and the count show it.
        let one = run(1, 1_200_000);
        assert_eq!((one.last_us, one.mean_us), (1200.0, 202.0));
        assert_eq!((one.worst_us, one.over), (1200.0, 1));
        // Five seconds at another time: there.
        let there = run(2500, 400_000);
        assert!((there.mean_us - 400.0).abs() < 5.0, "{there:?}");
        let rest = run(0, 0);
        assert_eq!((rest.last_us, rest.mean_us), (0.0, 0.0));
        assert_eq!((rest.worst_us, rest.over), (1200.0, 1));
    }

    /// A chain is told until its place is dropped; one made again under its number stays when
    /// the old one's place goes after it.
    #[test]
    fn a_chain_made_again_keeps_its_place() {
        // (A number no other test's chain has.)
        const CHAIN: u32 = 40_001;
        let told = || all(Instant::now()).into_iter().find(|c| c.chain == CHAIN);
        let old = Listed::new(CHAIN, vec![Arc::new(Cost::new())]);
        assert_eq!(told().unwrap().plugins.len(), 1);
        let new = Listed::new(CHAIN, vec![Arc::new(Cost::new()), Arc::new(Cost::new())]);
        drop(old);
        assert_eq!(told().unwrap().plugins.len(), 2);
        drop(new);
        assert!(told().is_none());
    }
}
