//! The desk's plugins (spec/extensions/idn-mixer.md §M.6): the helper process
//! (`idn-plugin-host`), the chains built in it from the settings' inserts, and starting
//! it again when it stops. The host is started when the first plugin is wanted (or the
//! plugin list is asked for), not before.

use crate::desk::{
    BLOCK, BUS_STRIPS, Insert, Inserts, MAIN_CHAIN, Settings, bus_strip, bus_strip_name,
    chain_strip, channel_chain, named_bus,
};
use blame::{Blame, CRASH_WINDOW};
use faults::{Failures, Fault, RETRY_FIRST, RETRY_MOST};
use idn_common::backoff::Backoff;
use idn_common::paths::Helper;
use idn_common::sync::LockOk as _;
use idn_plugin_host::Host;
use idn_plugin_host::protocol::{ChainAudio, PluginCost};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

mod apply;
mod blame;
mod cost;
mod errors;
pub mod faults;
mod heard;
mod host;
mod latency;
mod panel;
mod states;

#[cfg(test)]
pub(crate) use cost::StripTime;
pub(crate) use cost::{PluginTime, costliest, listed as listed_times, share_pct};
pub(crate) use errors::Scope;
pub use states::{ReadState, Refreshed, StateOld, store_states};

/// How long building a chain may take (a big plugin loads its samples).
const BUILD: Duration = Duration::from_secs(30);
/// Other requests.
const QUICK: Duration = Duration::from_secs(5);
/// The wait before a chain whose plugins don't answer is asked again, as [`READ_AGAIN`].
const SILENT_AGAIN: (Duration, Duration) = (Duration::from_secs(5), Duration::from_secs(120));
/// The wait before a state that couldn't be read is asked for again; it doubles while it
/// goes on failing, up to the second.
const READ_AGAIN: (Duration, Duration) = (Duration::from_secs(2), Duration::from_secs(60));

/// The host as the desk sees it.
struct HostIo(Arc<Host>);

impl Inserts for HostIo {
    fn submit(&self, seq: u64, chains: &[ChainAudio]) {
        self.0.submit_ref(seq, chains);
    }

    fn submit_within(&self, seq: u64, chains: &[ChainAudio], within: Option<Duration>) {
        self.0.submit_within(seq, chains, within);
    }

    fn take(&self, seq: u64, wait: Duration) -> Option<Vec<ChainAudio>> {
        self.0.take_wait(seq, wait)
    }

    fn recycle(&self, results: Vec<ChainAudio>) {
        self.0.recycle(results);
    }
}

/// A chain as built in the host.
#[derive(Clone)]
struct Built {
    channels: u16,
    inserts: Vec<Insert>,
    latency: u32,
    /// Plugins whose state was read from them (a knob turned) and isn't in the settings
    /// yet: an edit meanwhile doesn't load the settings' older state into them (the knob
    /// went back).
    fresh: BTreeSet<usize>,
    /// The places without their plugin, which couldn't be loaded: the others play
    /// ([`Settings::plugins_run_without_failed`]). Why is in [`Plugins::left_out`].
    empty: BTreeSet<usize>,
    /// The tail each plugin reports, by place (samples; `u32::MAX`: for ever), as last told.
    tails: Vec<Option<u32>>,
}

impl Built {
    /// How long its plugins sound on after its input went silent, samples; `None` where one
    /// of them is always to be run: it reports no tail and isn't marked as safe to sleep, is
    /// marked never to, or sounds for ever. (One bypassed or left out isn't run anyway.)
    fn tail(&self) -> Option<u32> {
        let mut whole = 0u32;
        for (i, p) in self.inserts.iter().enumerate() {
            if p.bypass || self.empty.contains(&i) {
                continue;
            }
            let tail = self.tails.get(i).copied().flatten();
            let tail = match p.sleep_when_silent {
                None => tail?,
                Some(true) => tail.unwrap_or(0),
                Some(false) => return None,
            };
            if tail == u32::MAX {
                return None;
            }
            whole = whole.saturating_add(tail);
        }
        Some(whole)
    }
}

/// The `tails` of the host's answer.
fn tails_of(r: &Value) -> Vec<Option<u32>> {
    let all = r["tails"].as_array().into_iter().flatten();
    all.map(|t| t.as_u64().map(|n| u32::try_from(n).unwrap_or(u32::MAX)))
        .collect()
}

/// The chains the settings ask for: chain number → (channels, inserts).
/// The chains wanted: each one's channels and plugins.
type Wanted = BTreeMap<u32, (u16, Vec<Insert>)>;

fn wanted(s: &Settings) -> Wanted {
    let n = s.channels.len();
    let mut w = BTreeMap::new();
    for (i, c) in s.channels.iter().enumerate() {
        if s.lead_of(i) != i || c.inserts.is_empty() {
            continue;
        }
        let pair = c.link && i % 2 == 0 && i + 1 < n;
        w.insert(
            channel_chain(i),
            (if pair { 2 } else { 1 }, c.inserts.clone()),
        );
    }
    for k in 0..BUS_STRIPS {
        if let Some(b) = s.bus(k).filter(|b| !b.inserts.is_empty()) {
            w.insert(bus_strip(k).0, (2, b.inserts.clone()));
        }
    }
    w
}

/// Whether the settings ask for any plugin.
pub(crate) fn any_wanted(s: &Settings) -> bool {
    !wanted(s).is_empty()
}

/// A chain's strip, for messages.
pub fn strip_name(chain: u32) -> String {
    match chain_strip(chain) {
        _ if chain < MAIN_CHAIN => format!("channel {chain}"),
        Some(k) => bus_strip_name(k),
        None => format!("chain {chain}"),
    }
}

/// The file (or bundle) a plugin's key names.
fn file_of(key: &str) -> Option<&str> {
    key.strip_prefix("clap:")
        .or_else(|| key.strip_prefix("vst3:"))
        .and_then(|k| k.rsplit_once('#'))
        .map(|(path, _)| path)
}

/// The plugins of one desk.
pub struct Plugins {
    program: Helper,
    host: Mutex<Option<Arc<Host>>>,
    /// The host in `host`, for the looks that mustn't wait: `host` is held while one
    /// starts (up to 10 s). Changed only with `host` held.
    current: Mutex<Weak<Host>>,
    /// What is built in the host now. Locked only for a moment, never across a request
    /// to the host (see [`Plugins::apply`]).
    built: Mutex<BTreeMap<u32, Built>>,
    /// Applies take turns here (held across the host's requests, which `built` isn't).
    applying: Mutex<()>,
    /// Moved (with `built` locked) whenever everything built is dropped at once: the
    /// host set aside or started again. An apply's results from before are thrown away.
    epoch: AtomicU64,
    /// Chains that couldn't be built or are stuck, and why.
    errors: Arc<Mutex<BTreeMap<u32, Fault>>>,
    /// The last scan.
    list: Mutex<Option<Value>>,
    /// Plugins whose parameters changed since their state was last read.
    dirty: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    /// Plugins whose own window is open (§M.10).
    windows: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    /// Plugins that asked to be restarted and couldn't be started again, and why: their
    /// strips play on without them. Shown with the strips' errors, but kept apart from
    /// `errors`: the chain is built and runs, and isn't set aside for it.
    not_started: Arc<Mutex<BTreeMap<(u32, usize), String>>>,
    /// Samples a block, and the sample rate in Hz, as the desk runs (its chains are built
    /// for them).
    block: usize,
    rate: u32,
    pub(crate) restarts: Mutex<u64>,
    /// Chains that failed to build, with what they were (their signature) and why: tried
    /// again when they change or when it is their turn ([`Failures`]), not with every
    /// edit of the desk.
    failed: Mutex<Failures>,
    /// The plugins that couldn't be loaded, by chain and place, of the chains that play
    /// without them ([`Built::empty`]); tried again in their turn, as `failed`.
    left_out: Mutex<Failures<(u32, usize)>>,
    /// Whether the last apply left out only the plugins that can't be loaded
    /// ([`Settings::plugins_run_without_failed`]).
    leaves_out: AtomicBool,
    /// The host's crashes in the last minute; three, and the plugins stay off until the
    /// desk's plugins change (`given_up`: what they were). A crashing plugin restarted the
    /// host for ever, every strip flipping between dry and processed.
    crashes: Mutex<std::collections::VecDeque<std::time::Instant>>,
    given_up: Mutex<Option<u64>>,
    /// What the last apply that went through whole (but for plugins left out) was asked
    /// for, with whether it leaves plugins out, and the `epoch` it ended in: the same asked
    /// again needs nothing ([`Plugins::as_applied`]).
    applied: Mutex<Option<(u64, bool, Wanted)>>,
    /// Chains stuck (a plugin not answering), since when: ten seconds and the chain is
    /// set aside and the host started again without it (a hung plugin kept a real-time
    /// thread spinning for good).
    stuck_since: Arc<Mutex<BTreeMap<u32, std::time::Instant>>>,
    /// Crashes put down to plugins, and those plugins. A crash put down to
    /// one plugin sets that plugin aside (bypassed) and doesn't count toward `crashes`.
    blame: Mutex<Blame>,
    /// What strips show with their errors for plugins set aside after crashing the host
    /// (kept apart from `errors`: a plugin just added to such a strip isn't taken out).
    notes: Mutex<BTreeMap<(u32, usize), Fault>>,
    /// What the host was in when it last crashed, in words (the state's
    /// `plugins.last_crash`).
    last_crash: Mutex<Option<String>>,
    /// Whether the last apply wanted any plugin: a host that stops while none is wanted
    /// is said as that, not as a crash.
    in_use: AtomicBool,
    /// Plugins whose state couldn't be read when it was last asked for.
    unread: Mutex<BTreeMap<(u32, usize), Unread>>,
    /// Chains whose plugins don't answer the desk (their sound goes on), and when they are
    /// asked again.
    silent: Mutex<BTreeMap<u32, Silent>>,
    /// How long the host waits for a plugin's block while an export runs
    /// ([`Plugins::patient`]); `None`: as the live desk needs it.
    patience: Mutex<Option<Duration>>,
    /// Hosts lost with plugins in use: crashed, or let go of for a hung plugin.
    lost: AtomicU64,
    /// When a plugin or its settings last changed, and when the chains were last asked for
    /// their latency ([`Plugins::latency_due`]).
    moved: Arc<Mutex<Instant>>,
    latency_asked: Mutex<Instant>,
    /// Chains whose plugins or settings changed since the desk was last told which may
    /// sleep: they are run again first ([`Plugins::sleepers`]).
    changed: Arc<Mutex<BTreeSet<u32>>>,
    /// What each chain's plugins cost, by place, as the host last told it.
    costs: Arc<Mutex<BTreeMap<u32, Vec<PluginCost>>>>,
    /// The share of a block's time past which one plugin's block counts as over (an f32's
    /// bits; [`Settings::plugins_over_share`]).
    over_share: AtomicU32,
}

/// Questions in a row a chain leaves unanswered before it is said: a plugin loading its
/// samples is slow, not hung.
const SILENT_SAID: u32 = 3;

/// A chain whose plugins don't answer: how many questions in a row, and when it is asked
/// again. (Asked each round, one hung window held up the desk's saves and its watch by five
/// seconds a round.)
struct Silent {
    times: u32,
    waits: Backoff,
    next: Instant,
}

/// A plugin's state that couldn't be read: why, and when it is asked for again.
struct Unread {
    why: String,
    waits: Backoff,
    next: Instant,
}

impl Plugins {
    /// The plugins of a desk whose host program is `program`
    /// (`idn_plugin_host::default_host_program`, `idn_plugin_host::host_program_at`).
    pub fn new(program: Helper) -> Plugins {
        Plugins {
            program,
            host: Mutex::new(None),
            current: Mutex::default(),
            built: Mutex::new(BTreeMap::new()),
            applying: Mutex::new(()),
            epoch: AtomicU64::new(0),
            errors: Arc::default(),
            list: Mutex::new(None),
            dirty: Arc::default(),
            windows: Arc::default(),
            not_started: Arc::default(),
            restarts: Mutex::new(0),
            block: BLOCK,
            rate: idn_open_protocol::node::rate::DEFAULT,
            failed: Mutex::new(Failures::new(RETRY_FIRST, RETRY_MOST, CRASH_WINDOW)),
            left_out: Mutex::new(Failures::new(RETRY_FIRST, RETRY_MOST, CRASH_WINDOW)),
            leaves_out: AtomicBool::new(false),
            crashes: Mutex::new(std::collections::VecDeque::new()),
            given_up: Mutex::new(None),
            applied: Mutex::new(None),
            stuck_since: Arc::default(),
            blame: Mutex::default(),
            notes: Mutex::default(),
            last_crash: Mutex::new(None),
            in_use: AtomicBool::new(false),
            unread: Mutex::default(),
            silent: Mutex::default(),
            patience: Mutex::default(),
            lost: AtomicU64::new(0),
            moved: Arc::new(Mutex::new(Instant::now())),
            latency_asked: Mutex::new(Instant::now()),
            changed: Arc::default(),
            costs: Arc::default(),
            over_share: AtomicU32::new(crate::desk::PLUGINS_OVER_SHARE.to_bits()),
        }
    }

    /// For a desk running `block` samples a block.
    pub fn with_block(mut self, block: usize) -> Plugins {
        self.block = block;
        self
    }

    /// For a desk running at `hz` (48 kHz unless said).
    pub fn with_rate(mut self, hz: u32) -> Plugins {
        self.rate = hz;
        self
    }

    /// A plugin that couldn't be loaded is tried again after `first`, then twice as long
    /// each time up to `most` ([`RETRY_FIRST`] and [`RETRY_MOST`] unless said).
    pub fn with_retry(mut self, first: Duration, most: Duration) -> Plugins {
        self.failed = Mutex::new(Failures::new(first, most, CRASH_WINDOW));
        self.left_out = Mutex::new(Failures::new(first, most, CRASH_WINDOW));
        self
    }

    /// Drops everything built at once (the host it was built in is gone), and moves
    /// `epoch` with it.
    fn drop_built(&self) {
        let mut built = self.built.lock_ok();
        built.clear();
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// The plugins on this machine (the last scan, or a new one). Scanned by a host
    /// process of its own, never the one running the chains.
    pub fn list(&self, rescan: bool) -> Result<Value, String> {
        if !rescan && let Some(l) = self.list.lock_ok().clone() {
            return Ok(l);
        }
        let l = idn_plugin_host::scan(&self.program, &[])?;
        *self.list.lock_ok() = Some(l.clone());
        Ok(l)
    }

    /// A plugin the desk may load: one of the last scan's, or a file in the plugin
    /// folders (an insert's key comes from the panel, and a path
    /// loaded as given could be a library on the network).
    fn allowed(&self, key: &str) -> bool {
        self.in_list(key) || file_of(key).is_some_and(idn_plugin_host::in_plugin_folders)
    }

    /// One of the last scan's plugins.
    fn in_list(&self, key: &str) -> bool {
        self.list
            .lock_ok()
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|l| l.iter().any(|p| p["key"] == key))
    }

    /// A plugin the desk may load, its file there now.
    fn on_disk(&self, key: &str) -> bool {
        file_of(key).is_some_and(|path| {
            idn_plugin_host::in_plugin_folders(path)
                || self.in_list(key) && std::path::Path::new(path).exists()
        })
    }

    /// Chain `id` dropped or built afresh: the host closed its plugins' windows without a
    /// word, and a toggle took them for open. What was said of its plugins goes too.
    fn chain_gone(&self, id: u32) {
        self.windows.lock_ok().retain(|&(c, _)| c != id);
        self.not_started.lock_ok().retain(|&(c, _), _| c != id);
        self.unread.lock_ok().retain(|&(c, _), _| c != id);
        self.silent.lock_ok().remove(&id);
        self.costs.lock_ok().remove(&id);
    }

    /// The host is gone, and every chain's windows and restarts that failed with it.
    fn host_gone(&self) {
        self.windows.lock_ok().clear();
        self.not_started.lock_ok().clear();
        self.unread.lock_ok().clear();
        self.silent.lock_ok().clear();
        self.costs.lock_ok().clear();
    }
}

/// The insert list a command names (`{"channel": N}` or `{"bus": "main" | 1–8}`), and its
/// chain number.
pub fn strip<'a>(s: &'a mut Settings, v: &Value) -> Result<(&'a mut Vec<Insert>, u32), String> {
    if let Some(n) = v["channel"].as_u64() {
        let i = (n as usize).wrapping_sub(1);
        let count = s.channels.len();
        if i >= count {
            return Err(format!("channels are 1 to {count}"));
        }
        if s.lead_of(i) != i {
            return Err("a linked pair's plugins are on its first channel".into());
        }
        return Ok((&mut s.channels[i].inserts, channel_chain(i)));
    }
    let k = named_bus(v)?;
    let b = s.bus_mut(k).ok_or("no such bus")?;
    Ok((&mut b.inserts, bus_strip(k).0))
}

#[cfg(test)]
mod tests;
