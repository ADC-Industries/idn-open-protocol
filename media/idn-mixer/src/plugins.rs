//! The desk's plugins (spec/extensions/idn-mixer.md §M.6): the helper process
//! (`idn-plugin-host`), the chains built in it from the settings' inserts, and starting
//! it again when it stops. The host is started when the first plugin is wanted (or the
//! plugin list is asked for), not before.

use crate::desk::{
    BLOCK, BUS_STRIPS, Insert, Inserts, MAIN_CHAIN, PluginState, Settings, bus_strip,
    bus_strip_name, chain_strip, channel_chain, named_bus,
};
use faults::{Failures, Fault, Kind, Place, RETRY_FIRST, RETRY_MOST};
use idn_common::backoff::Backoff;
use idn_common::paths::Helper;
use idn_common::sync::LockOk as _;
use idn_plugin_host::protocol::{ChainAudio, Running};
use idn_plugin_host::{Host, Refused};
use serde_json::{Value, json};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub mod faults;

/// How long building a chain may take (a big plugin loads its samples).
const BUILD: Duration = Duration::from_secs(30);
/// Other requests.
const QUICK: Duration = Duration::from_secs(5);
/// How long after a plugin, its settings or its window changed its latency is looked at
/// each round; else once in [`LATENCY_EVERY`].
const LATENCY_SETTLES: Duration = Duration::from_secs(10);
/// How often the chains are asked for their latency while nothing changes. The question is
/// also what makes a chain's main thread in the host look at what its plugins ask of it (a
/// callback, a restart, a restart to try again): no longer than this.
const LATENCY_EVERY: Duration = Duration::from_secs(1);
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

/// Why a plugin host stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// It crashed in one plugin.
    Blamed,
    /// It crashed, not tied to one plugin.
    Crashed,
    /// It ended while no plugin was in use.
    Idle,
}

/// Why the plugins are off after repeated crashes (crashes not put down to one plugin).
const GIVEN_UP: &str = "the plugin host crashed 3 times within a minute: the plugins are off (the sound passes without them) until the desk's plugins change — remove or replace the one added last";

/// How far back crashes count toward giving up (and an earlier crash's suspects are
/// kept, to tell which plugin of several did it).
const CRASH_WINDOW: Duration = Duration::from_secs(60);

/// A plugin that crashed the plugin host while it processed sound: built
/// bypassed (loaded, not run) while it stays in its chain and the strip doesn't bypass it
/// itself; the strip's other plugins run.
#[derive(Clone, Debug, PartialEq)]
struct Blamed {
    /// Its plugin key, and which of the chain's plugins with that key it is (0: the
    /// first): it stays blamed when others are added or moved around it.
    key: String,
    nth: usize,
    /// For messages: its name (its key if it has none).
    name: String,
}

/// A plugin in a chain, as blame keeps it: (chain, key, which of that key).
type Who = (u32, String, usize);

/// Plugin `index` of chain `chain` as built, as blame keeps it, with its name.
fn who(built: &BTreeMap<u32, Built>, chain: u32, index: usize) -> Option<(Who, String)> {
    let ins = &built.get(&chain)?.inserts;
    let p = ins.get(index)?;
    let nth = ins[..index].iter().filter(|q| q.key == p.key).count();
    let name = if p.name.is_empty() {
        p.key.clone()
    } else {
        p.name.clone()
    };
    Some(((chain, p.key.clone(), nth), name))
}

/// What one of the host's threads was in, in words (for the log and the state).
fn ran(r: &Running, built: &BTreeMap<u32, Built>) -> String {
    let what = if r.main {
        "its window, loading or saving"
    } else {
        "processing sound"
    };
    match r.plugin.and_then(|i| Some((i, who(built, r.chain, i)?.1))) {
        Some((i, name)) => format!(
            "{}'s plugin {} ({name}), {what}",
            strip_name(r.chain),
            i + 1
        ),
        None => format!("{}'s plugins, {what}", strip_name(r.chain)),
    }
}

/// A chain's fault as the state lists it (chain 0: the host itself).
fn listed(id: u32, f: &Fault) -> Value {
    if id == 0 {
        f.listed("host")
    } else {
        f.listed(&strip_name(id))
    }
}

/// What a plugin set aside after a crash shows with its strip's errors.
fn blamed_note(name: &str) -> String {
    format!(
        "{name} crashed the plugin host while processing sound: bypassed (loaded, not run) until removed, replaced, or bypassed and back; the strip's other plugins run"
    )
}

/// The file (or bundle) a plugin's key names.
fn file_of(key: &str) -> Option<&str> {
    key.strip_prefix("clap:")
        .or_else(|| key.strip_prefix("vst3:"))
        .and_then(|k| k.rsplit_once('#'))
        .map(|(path, _)| path)
}

/// What crashes of the host are put down to: the plugins blamed, and the
/// suspects of the last crash that couldn't be put down to one plugin (several were
/// processing at once).
#[derive(Default)]
struct Blame {
    blamed: BTreeMap<u32, Vec<Blamed>>,
    suspects: Option<(std::time::Instant, Vec<Who>)>,
}

impl Blame {
    /// A crash, with what the host's threads were in when it stopped (`built`: the chains
    /// as they were built in it): the plugin it is put down to, now blamed, if it can be.
    /// That is one plugin processing sound alone, or the only one of several that was
    /// processing at the crash before too (within `window`). A thread in a plugin's
    /// window, loading it, or in a chain's other work (or nothing noted) leaves the crash
    /// not tied to a plugin: counted toward giving up, as before.
    fn crashed(
        &mut self,
        running: &[Running],
        built: &BTreeMap<u32, Built>,
        now: std::time::Instant,
        window: Duration,
    ) -> Option<(u32, Blamed)> {
        let main = running.iter().any(|r| r.main);
        let suspects: Vec<(Who, String)> = running
            .iter()
            .filter(|r| !r.main)
            .filter_map(|r| who(built, r.chain, r.plugin?))
            .collect();
        if main || suspects.is_empty() || suspects.len() != running.len() {
            return None;
        }
        let one = if suspects.len() == 1 {
            suspects.into_iter().next()
        } else {
            let before: Vec<Who> = self
                .suspects
                .take()
                .filter(|(at, _)| now.saturating_duration_since(*at) <= window)
                .map(|(_, w)| w)
                .unwrap_or_default();
            let both: Vec<(Who, String)> = suspects
                .iter()
                .filter(|(w, _)| before.contains(w))
                .cloned()
                .collect();
            if both.len() == 1 {
                both.into_iter().next()
            } else {
                // Not told apart yet: the next crash may (the narrower list kept).
                let keep = if both.is_empty() { suspects } else { both };
                self.suspects = Some((now, keep.into_iter().map(|(w, _)| w).collect()));
                None
            }
        };
        let ((chain, key, nth), name) = one?;
        self.suspects = None;
        let b = Blamed { key, nth, name };
        let list = self.blamed.entry(chain).or_default();
        if !list.contains(&b) {
            list.push(b.clone());
        }
        Some((chain, b))
    }

    /// Sets the blamed plugins bypassed in `want` (the chains the settings ask for), and
    /// lets go of those no longer blamed: gone from their chain (removed, replaced, the
    /// chain gone) or bypassed by the strip itself (so bypassing one and back tries it
    /// again). What to show, by chain and place.
    fn apply_to(
        &mut self,
        want: &mut BTreeMap<u32, (u16, Vec<Insert>)>,
    ) -> BTreeMap<(u32, usize), Fault> {
        let mut notes = BTreeMap::new();
        self.blamed.retain(|chain, list| {
            let Some((_, inserts)) = want.get_mut(chain) else {
                return false;
            };
            list.retain(|b| {
                let mut same = (0..inserts.len()).filter(|&i| inserts[i].key == b.key);
                let Some(index) = same.nth(b.nth) else {
                    return false;
                };
                if inserts[index].bypass {
                    return false;
                }
                inserts[index].bypass = true;
                let fault = Fault {
                    why: blamed_note(&b.name),
                    place: Some(Place::of(inserts, index)),
                };
                notes.insert((*chain, index), fault);
                true
            });
            !list.is_empty()
        });
        notes
    }
}

/// What the host's events change of a desk's [`Plugins`] (its fields of these names),
/// for the thread that reads them.
struct Heard {
    moved: Arc<Mutex<Instant>>,
    dirty: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    windows: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    errors: Arc<Mutex<BTreeMap<u32, Fault>>>,
    stuck_since: Arc<Mutex<BTreeMap<u32, Instant>>>,
    not_started: Arc<Mutex<BTreeMap<(u32, usize), String>>>,
}

impl Heard {
    /// Takes one of the host's events (`idn_plugin_host::protocol`).
    fn event(&self, e: &Value) {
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
            _ => {}
        }
    }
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
    /// The host's crashes in the last minute; three, and the plugins stay off until the
    /// desk's plugins change (`given_up`: what they were). A crashing plugin restarted the
    /// host for ever, every strip flipping between dry and processed.
    crashes: Mutex<std::collections::VecDeque<std::time::Instant>>,
    given_up: Mutex<Option<u64>>,
    /// What the last apply that went through whole was asked for, and the `epoch` it
    /// ended in: the same asked again needs nothing ([`Plugins::as_applied`]).
    applied: Mutex<Option<(u64, Wanted)>>,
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

/// A signature of what is to be built (to tell when it changed).
fn signature<T: std::hash::Hash>(t: &T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

fn chain_signature(channels: u16, inserts: &[Insert]) -> u64 {
    let parts: Vec<(&str, &str, bool)> = inserts
        .iter()
        .map(|p| (p.key.as_str(), p.state.as_str(), p.bypass))
        .collect();
    signature(&(channels, parts))
}

/// Writes an in-place change into chain `live` as it is now: `before` is the chain as the
/// apply read it, `next` as the apply made it, its first `done` plugins changed; `latency`
/// the host's last answer, if any. What was changed in between by others is kept: a
/// state read from the plugin (`refresh`) stays with its mark (it is newer than the
/// apply's copy), and a mark taken off (`committed`) isn't put back; the apply only takes
/// marks off.
fn merge_in_place(
    live: &mut Built,
    before: &Built,
    next: &Built,
    done: usize,
    latency: Option<u32>,
) {
    let n = done.min(live.inserts.len()).min(next.inserts.len());
    for i in 0..n {
        let read_meanwhile = before
            .inserts
            .get(i)
            .is_none_or(|b| b.state != live.inserts[i].state);
        if read_meanwhile {
            let state = std::mem::take(&mut live.inserts[i].state);
            live.inserts[i] = next.inserts[i].clone();
            live.inserts[i].state = state;
        } else {
            live.inserts[i] = next.inserts[i].clone();
            if !next.fresh.contains(&i) {
                live.fresh.remove(&i);
            }
        }
    }
    if let Some(l) = latency {
        live.latency = l;
    }
}

/// Host crashes in a minute after which the plugins stay off.
const CRASHES_TO_GIVE_UP: usize = 3;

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
        self
    }

    /// Whether a chain that couldn't be built is to be tried again now: the next
    /// [`Plugins::apply`] does. While the failed plugin's file isn't there, it isn't.
    pub fn retry_due(&self) -> bool {
        self.failed
            .lock_ok()
            .due(Instant::now(), |key| self.on_disk(key))
    }

    /// Drops everything built at once (the host it was built in is gone), and moves
    /// `epoch` with it.
    fn drop_built(&self) {
        let mut built = self.built.lock_ok();
        built.clear();
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// A host that stopped let go of. With no plugin in use that is all: no failure, and no
    /// restart counted (nothing is started until the next plugin). Else it crashed: put down
    /// to a plugin if it can be (that plugin blamed: set aside at the next build) or else
    /// counted: three in a minute and the plugins stay off ([`GIVEN_UP`]). Done first in an apply, while what
    /// was built in it is still known.
    fn reap(&self) -> Result<(), String> {
        self.reap_locked(&mut self.host.lock_ok())
    }

    /// [`Self::reap`] with `host` held. (Locks: `host`, then `built`, `blame`.)
    fn reap_locked(&self, h: &mut Option<Arc<Host>>) -> Result<(), String> {
        if h.as_ref().is_none_or(|h| h.alive()) {
            return Ok(());
        }
        let Some(dead) = h.take() else {
            return Ok(());
        };
        // (Counted before it is let go of: an export never finds neither.)
        if self.in_use.load(Ordering::SeqCst) {
            self.lost.fetch_add(1, Ordering::SeqCst);
        }
        *self.current.lock_ok() = Weak::new();
        let why = self.why_stopped(&dead);
        if why == Stop::Idle {
            return Ok(());
        }
        *self.restarts.lock_ok() += 1;
        if why == Stop::Blamed {
            return Ok(());
        }
        let mut c = self.crashes.lock_ok();
        let now = std::time::Instant::now();
        c.push_back(now);
        while c
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > CRASH_WINDOW)
        {
            c.pop_front();
        }
        if c.len() >= CRASHES_TO_GIVE_UP {
            drop(c);
            self.drop_built();
            self.host_gone();
            self.stuck_since.lock_ok().clear();
            return Err(GIVEN_UP.into());
        }
        Ok(())
    }

    /// Reads what the stopped host `dead` was in (its chains' notes in the shared memory)
    /// and puts the crash down to a plugin if it can; says what it found in the log and in
    /// `last_crash`.
    fn why_stopped(&self, dead: &Host) -> Stop {
        let running = dead.running_plugins();
        let (said, blamed) = {
            let built = self.built.lock_ok();
            let said: Vec<String> = running.iter().map(|r| ran(r, &built)).collect();
            let blamed = self.blame.lock_ok().crashed(
                &running,
                &built,
                std::time::Instant::now(),
                CRASH_WINDOW,
            );
            (said.join("; "), blamed)
        };
        let (why, text) = match &blamed {
            Some((chain, b)) => (
                Stop::Blamed,
                format!(
                    "the plugin host crashed while {}'s plugin {} processed sound: that plugin is bypassed (loaded, not run) until it is removed, replaced, or bypassed and back; the other plugins start again",
                    strip_name(*chain),
                    b.name
                ),
            ),
            None if said.is_empty() && !self.in_use.load(Ordering::SeqCst) => (
                Stop::Idle,
                "the plugin host stopped with no plugin in use; it starts again with the next one"
                    .to_owned(),
            ),
            None if said.is_empty() => (
                Stop::Crashed,
                "the plugin host crashed with no plugin noted as running (not tied to a plugin)"
                    .to_owned(),
            ),
            None => (
                Stop::Crashed,
                format!("the plugin host crashed in: {said} (not tied to one plugin)"),
            ),
        };
        idn_open_protocol::log::log(&format!("mixer: {text}"));
        *self.last_crash.lock_ok() = Some(text);
        why
    }

    /// What the host was in when it last crashed, in words.
    pub fn last_crash(&self) -> Option<String> {
        self.last_crash.lock_ok().clone()
    }

    /// The host, started if it isn't running (what was built in a stopped one is gone).
    /// (Locks: `host`, then `built`; nothing takes `host` while holding `built`.)
    fn host(&self) -> Result<Arc<Host>, String> {
        let mut h = self.host.lock_ok();
        if let Some(host) = h.as_ref().filter(|h| h.alive()) {
            return Ok(host.clone());
        }
        // (Stopped since the apply's own `reap`: let go of and counted here.)
        self.reap_locked(&mut h)?;
        self.drop_built();
        self.host_gone();
        // A chain said stuck by the old host isn't stuck in the new one, which never says
        // it runs again: kept, it would be set aside (and the host ended) ten seconds on.
        self.stuck_since.lock_ok().clear();
        let host = Arc::new(
            Host::spawn(&self.program).map_err(|e| format!("the plugin host didn't start: {e}"))?,
        );
        // The host's events: a knob turned in a plugin's window (its state is read again,
        // as after a change from the panel), a window closed by the user.
        let events = host.events();
        let heard = self.heard();
        std::thread::Builder::new()
            .name("idn-plugins-events".into())
            .spawn(move || {
                while let Ok(e) = events.recv() {
                    heard.event(&e);
                }
            })
            .map_err(|e| e.to_string())?;
        // (Started for a mix move of the export under way.)
        if let Some(wait) = *self.patience.lock_ok() {
            tell_patience(&host, wait);
        }
        *h = Some(host.clone());
        *self.current.lock_ok() = Arc::downgrade(&host);
        Ok(host)
    }

    /// What the host's events change, for the thread that reads them.
    fn heard(&self) -> Heard {
        Heard {
            moved: self.moved.clone(),
            dirty: self.dirty.clone(),
            windows: self.windows.clone(),
            errors: self.errors.clone(),
            stuck_since: self.stuck_since.clone(),
            not_started: self.not_started.clone(),
        }
    }

    /// A chain stuck for over ten seconds, if any.
    pub fn stuck_too_long(&self) -> Option<u32> {
        self.stuck_since
            .lock_ok()
            .iter()
            .find(|(_, t)| t.elapsed() > std::time::Duration::from_secs(10))
            .map(|(c, _)| *c)
    }

    /// Sets chain `chain` aside (not built again until it changes) and lets the host go,
    /// to be started again without it. The desk must have let go of the host first.
    /// (It doesn't wait for an apply under way: that one's answers from the old host are
    /// thrown away, `epoch` having moved.)
    pub fn set_aside(&self, chain: u32) {
        self.lost.fetch_add(1, Ordering::SeqCst);
        {
            let mut built = self.built.lock_ok();
            if let Some(b) = built.get(&chain) {
                self.failed.lock_ok().failed(
                    chain,
                    chain_signature(b.channels, &b.inserts),
                    Kind::SetAside,
                    "a plugin stopped answering for 10 s: this strip plays without its plugins until they change".into(),
                    Instant::now(),
                );
            }
            built.clear();
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.host_gone();
        self.stuck_since.lock_ok().clear();
        // (Dropped here, by the desk and by an apply under way once it ends: the process
        // is ended.)
        let mut h = self.host.lock_ok();
        *self.current.lock_ok() = Weak::new();
        h.take();
    }

    /// The host waits up to `wait` for each block's plugins until the answer is dropped (an
    /// export has no clock to keep), instead of leaving a late one out.
    pub(crate) fn patient(&self, wait: Duration) -> Patient<'_> {
        *self.patience.lock_ok() = Some(wait);
        if let Ok(h) = self.running_host() {
            tell_patience(&h, wait);
        }
        Patient {
            plugins: self,
            lost: self.lost.load(Ordering::SeqCst),
        }
    }

    /// Whether the host was running and has stopped (crashed). (Also with nothing built
    /// in it: a crash while the first chains were being built leaves the others to be
    /// built in a new host.) Never waits for a host being started, which isn't one that
    /// stopped.
    pub fn stopped(&self) -> bool {
        self.current.lock_ok().upgrade().is_some_and(|h| !h.alive())
    }

    /// The host's process id, while it runs.
    pub fn host_pid(&self) -> Option<u32> {
        self.host
            .lock_ok()
            .as_ref()
            .filter(|h| h.alive())
            .map(|h| h.pid())
    }

    /// Whether the host runs. Never waits: one being started doesn't run yet.
    pub fn running(&self) -> bool {
        self.current.lock_ok().upgrade().is_some_and(|h| h.alive())
    }

    /// Builds, changes and removes chains in the host to match `s`; what the desk is to
    /// send to (`None` when there are no chains) and the chains built, with their latency.
    /// `recall`: a whole-desk load (snapshot, preset): its plugin states are loaded even over
    /// one just read from a plugin's window.
    ///
    /// How it shares `built`. Requests to the host take up to 30 s a chain (a
    /// big plugin loads its samples), and the panel's calls (`check`, `chains`, `levels`,
    /// `set`) and the desk's own (`refresh`, `poll_latency`, `set_aside`) read and change
    /// `built` meanwhile. So applies take turns on `applying` instead, and `built` is
    /// locked only for a moment: to read a chain before its requests and to write the
    /// result after them. Nothing changed in between is lost: the result is merged into
    /// the chain as it is by then (`merge_in_place`), not written over it from the older
    /// copy; and if everything built was dropped in between (`epoch` moved: the host was
    /// set aside or started again) the result is thrown away, as it was the old host's.
    pub fn apply(
        &self,
        s: &Settings,
        recall: bool,
    ) -> (Option<Arc<dyn Inserts>>, BTreeMap<u32, u32>) {
        let _turn = self.applying.lock_ok();
        // A host that crashed: its crash put down to a plugin (or counted) first, so that a
        // plugin blamed now is built bypassed already.
        let reaped = self.reap();
        let mut want = wanted(s);
        // (After `reap`: a host that stopped is described by what it had in use.)
        self.in_use.store(!want.is_empty(), Ordering::SeqCst);
        *self.applied.lock_ok() = None;
        let (asked, began) = (want.clone(), self.epoch.load(Ordering::SeqCst));
        *self.notes.lock_ok() = self.blame.lock_ok().apply_to(&mut want);
        let mut errors: BTreeMap<u32, Fault> = BTreeMap::new();
        // Given up after repeated crashes: off until the plugins change.
        let want_sig = signature(
            &want
                .iter()
                .map(|(id, (ch, ins))| (*id, chain_signature(*ch, ins)))
                .collect::<Vec<_>>(),
        );
        {
            let mut g = self.given_up.lock_ok();
            match *g {
                Some(sig) if sig == want_sig => {
                    for id in want.keys() {
                        errors.insert(*id, GIVEN_UP.into());
                    }
                    *self.errors.lock_ok() = errors;
                    return (None, BTreeMap::new());
                }
                Some(_) => {
                    *g = None;
                    self.crashes.lock_ok().clear();
                }
                None => {}
            }
        }
        let host = if want.is_empty() {
            // Nothing wanted: whatever is built goes (the host stays, idle).
            let gone = std::mem::take(&mut *self.built.lock_ok());
            for id in gone.keys() {
                self.chain_gone(*id);
            }
            let running = self.host.lock_ok().clone().filter(|h| h.alive());
            if let Some(h) = running {
                for id in gone.keys() {
                    let _ = h.request(json!({"cmd": "remove", "chain": id}), QUICK);
                }
            }
            None
        } else {
            match reaped.and_then(|()| self.host()) {
                Ok(h) => Some(h),
                Err(e) if e == GIVEN_UP => {
                    *self.given_up.lock_ok() = Some(want_sig);
                    for id in want.keys() {
                        errors.insert(*id, e.as_str().into());
                    }
                    None
                }
                Err(e) => {
                    errors.insert(0, e.into());
                    None
                }
            }
        };
        if let Some(h) = &host {
            // (Read after `host()`: a host started just now has already dropped what was
            // built in the old one.)
            let epoch = self.epoch.load(Ordering::SeqCst);
            // (A host started for this apply: what was built before went with the old one.)
            let new_host = epoch != began;
            let gone = {
                let mut built = self.built.lock_ok();
                let gone: Vec<u32> = built
                    .keys()
                    .filter(|id| !want.contains_key(id))
                    .copied()
                    .collect();
                built.retain(|id, _| want.contains_key(id));
                gone
            };
            for id in gone {
                self.chain_gone(id);
                let _ = h.request(json!({"cmd": "remove", "chain": id}), QUICK);
            }
            self.failed.lock_ok().keep(|id| want.contains_key(&id));
            for (&id, (channels, inserts)) in &want {
                // Everything built was dropped meanwhile (a chain set aside): this host's
                // answers no longer count; the apply that follows builds in the new one.
                if self.epoch.load(Ordering::SeqCst) != epoch {
                    break;
                }
                let sig = chain_signature(*channels, inserts);
                let have = self.built.lock_ok().get(&id).cloned();
                // Failed as it is now: not tried again before its turn (said again below).
                let now = Instant::now();
                if have.is_none() && !self.failed.lock_ok().may_try(id, sig, new_host, now) {
                    continue;
                }
                let r = self.build(h, epoch, id, have, *channels, inserts, recall);
                let current = self.epoch.load(Ordering::SeqCst) == epoch;
                let Err(e) = r else {
                    if current {
                        self.failed.lock_ok().built(id);
                    }
                    continue;
                };
                let died = !h.alive();
                // The plugin its main thread was in then, if the answer doesn't say.
                let loading = (died || e.late)
                    .then(|| h.running_plugins())
                    .into_iter()
                    .flatten()
                    .find(|r| r.main && r.chain == id);
                // The host stopped: put down to this chain only if its own thread was
                // in its plugins then (loading one; without shared memory, nothing
                // noted: as before, this chain). A crash elsewhere (another chain's
                // sound) is the next apply's to put down (`reap`), and this chain and
                // those after it are built in the new host, not set aside with it
                // (every chain after a crash while loading stayed off).
                if died && h.shared_memory() && loading.is_none() {
                    break;
                }
                let place = e
                    .index
                    .or(loading.and_then(|r| r.plugin))
                    .map(|i| Place::of(inserts, i));
                let why = if died {
                    let which = place.as_ref().map_or("one of its plugins", Place::called);
                    format!(
                        "{} (the plugin host stopped while it was being loaded: {which} crashed it)",
                        e.error
                    )
                } else {
                    e.error
                };
                let mut fault = Fault { why, place };
                // (A chain set aside meanwhile keeps the reason it was set aside.)
                if current {
                    let kind = if died {
                        Kind::TookDown
                    } else if self.built.lock_ok().contains_key(&id) {
                        Kind::Playing
                    } else if e.late {
                        Kind::TookDown
                    } else {
                        Kind::Refused
                    };
                    let now = Instant::now();
                    fault = self.failed.lock_ok().failed(id, sig, kind, fault, now);
                }
                errors.insert(id, fault);
                if died {
                    break;
                }
            }
        }
        // Those that failed before and weren't tried now, or not come to (the host didn't
        // start, or stopped): still failed.
        {
            let failed = self.failed.lock_ok();
            for (&id, (channels, inserts)) in &want {
                if let Some(f) = failed.why(id, || chain_signature(*channels, inserts)) {
                    errors.entry(id).or_insert_with(|| f.clone());
                }
            }
        }
        // A chain no longer wanted isn't stuck any more (it would end the host later).
        let mut stuck = self.stuck_since.lock_ok();
        stuck.retain(|id, _| want.contains_key(id));
        // (A chain still stuck stays said so: the next apply erased it.)
        for c in stuck.keys() {
            errors.entry(*c).or_insert_with(|| {
                "a plugin stopped answering: this strip plays without its plugins".into()
            });
        }
        let whole = errors.is_empty() && (host.is_some() || asked.is_empty());
        drop(stuck);
        *self.errors.lock_ok() = errors;
        if whole && self.epoch.load(Ordering::SeqCst) == began {
            *self.applied.lock_ok() = Some((began, asked));
        }
        // (Built just now, however long that took: their latencies settle.)
        *self.moved.lock_ok() = Instant::now();
        let chains = self.chains();
        let io = host
            .filter(|_| !chains.is_empty())
            .map(|h| Arc::new(HostIo(h)) as Arc<dyn Inserts>);
        (io, chains)
    }

    /// Whether `s` wants of the plugins exactly what the last apply was asked for and did
    /// whole, with the host it did it in still running: an apply would change nothing. A
    /// host that stopped with nothing in it is still an apply's to let go of.
    /// Cheap (a plugin's saved state is compared by its shared pointer first): a fader's
    /// step asked for an apply, which hashed every plugin's state, hundreds of kB each.
    pub fn as_applied(&self, s: &Settings) -> bool {
        let applied = self.applied.lock_ok();
        let Some((epoch, asked)) = applied.as_ref() else {
            return false;
        };
        *epoch == self.epoch.load(Ordering::SeqCst)
            && !self.stopped()
            && (asked.is_empty() || self.running_host().is_ok())
            && self.stuck_since.lock_ok().is_empty()
            && *asked == wanted(s)
    }

    /// One chain, `have` as it was built when the apply read it: changed in place where
    /// the same plugins are in the same order (bypass, a recalled state), built afresh
    /// otherwise. Holds no lock while it waits for the host (see [`Plugins::apply`]).
    #[allow(clippy::too_many_arguments)]
    fn build(
        &self,
        h: &Host,
        epoch: u64,
        id: u32,
        have: Option<Built>,
        channels: u16,
        inserts: &[Insert],
        recall: bool,
    ) -> Result<(), Refused> {
        let had = have.is_some();
        if let Some(before) = have.filter(|b| {
            b.channels == channels
                && b.inserts.len() == inserts.len()
                && b.inserts.iter().zip(inserts).all(|(a, b)| a.key == b.key)
        }) {
            let mut next = before.clone();
            let mut latency = None;
            // Plugins changed so far: on an error, those before it stay changed.
            let mut done = 0;
            let mut result = Ok(());
            for (i, (have, want)) in next.inserts.iter_mut().zip(inserts).enumerate() {
                if want.state == have.state {
                    next.fresh.remove(&i);
                }
                let keep = !recall && next.fresh.contains(&i) && want.state != have.state;
                if recall {
                    next.fresh.remove(&i);
                }
                if !keep && want.state != have.state && !want.state.is_empty() {
                    match h.request_told(
                        json!({"cmd": "load", "chain": id, "index": i, "state": want.state}),
                        QUICK,
                    ) {
                        Ok(r) => latency = r["latency"].as_u64().map(|l| l as u32).or(latency),
                        Err(e) => {
                            result = Err(Refused {
                                index: Some(i),
                                ..e
                            });
                            break;
                        }
                    }
                }
                if want.bypass != have.bypass {
                    match h.request_told(
                        json!({"cmd": "bypass", "chain": id, "index": i, "on": want.bypass}),
                        QUICK,
                    ) {
                        Ok(r) => latency = r["latency"].as_u64().map(|l| l as u32).or(latency),
                        Err(e) => {
                            result = Err(Refused {
                                index: Some(i),
                                ..e
                            });
                            break;
                        }
                    }
                }
                let state = keep.then(|| have.state.clone());
                *have = want.clone();
                if let Some(st) = state {
                    have.state = st;
                }
                done = i + 1;
            }
            let mut built = self.built.lock_ok();
            if self.epoch.load(Ordering::SeqCst) == epoch
                && let Some(live) = built.get_mut(&id)
            {
                merge_in_place(live, &before, &next, done, latency);
            }
            return result;
        }
        self.built.lock_ok().remove(&id);
        self.chain_gone(id);
        if let Some(i) = inserts.iter().position(|p| !self.allowed(&p.key)) {
            // The chain it had is no longer the desk's: removed in the host too (
            // it stayed loaded, its audio thread and window with it, until the
            // host ended), as after a failed request below.
            if had {
                h.tell(json!({"cmd": "remove", "chain": id}));
            }
            let error = format!(
                "{}: not a plugin of this machine's plugin folders (look again for plugins)",
                Place::of(inserts, i).called()
            );
            return Err(Refused {
                error,
                index: Some(i),
                late: false,
            });
        }
        let plugins: Vec<Value> = inserts
            .iter()
            .map(|p| json!({"key": p.key, "state": p.state, "bypass": p.bypass}))
            .collect();
        let r = h
            .request_told(
                json!({"cmd": "chain", "chain": id, "channels": channels, "rate": self.rate as f32, "block": self.block, "plugins": plugins}),
                BUILD,
            )
            .inspect_err(|_| {
                // Not built, as far as the desk knows; the host may still finish building
                // it (past the wait): removed there too once it has (left
                // loaded, its audio thread running, until the host ended).
                h.tell(json!({"cmd": "remove", "chain": id}));
            })?;
        let mut built = self.built.lock_ok();
        // (Built in a host since let go: not the desk's any more.)
        if self.epoch.load(Ordering::SeqCst) == epoch {
            built.insert(
                id,
                Built {
                    channels,
                    inserts: inserts.to_vec(),
                    fresh: BTreeSet::new(),
                    latency: r["latency"].as_u64().unwrap_or(0) as u32,
                },
            );
        }
        Ok(())
    }

    /// Why chains couldn't be built (chain 0: the host itself), the plugins set aside
    /// after crashing the host, and those that couldn't be started again: one entry a
    /// strip and plugin (`index`, `name`, `key`, where one plugin is known).
    pub fn errors(&self) -> Vec<Value> {
        let mut all: BTreeMap<(u32, Option<usize>), Fault> = BTreeMap::new();
        let mut add = |id: u32, f: Fault| match all.entry((id, f.place.as_ref().map(|p| p.index))) {
            Entry::Occupied(mut e) => {
                let why = &mut e.get_mut().why;
                why.push_str("; ");
                why.push_str(&f.why);
            }
            Entry::Vacant(e) => {
                e.insert(f);
            }
        };
        for (id, f) in self.errors.lock_ok().clone() {
            add(id, f);
        }
        for ((id, _), f) in self.notes.lock_ok().clone() {
            add(id, f);
        }
        let not_started = self.not_started.lock_ok().clone();
        let built = self.built.lock_ok();
        for ((id, index), why) in not_started {
            let inserts = built.get(&id).map_or(&[][..], |b| b.inserts.as_slice());
            let place = Some(Place::of(inserts, index));
            add(id, Fault { why, place });
        }
        for (&(id, index), u) in self.unread.lock_ok().iter() {
            let inserts = built.get(&id).map_or(&[][..], |b| b.inserts.as_slice());
            let place = Some(Place::of(inserts, index));
            let why = format!(
                "its settings couldn't be saved: the desk keeps those it last saved: {}",
                u.why
            );
            add(id, Fault { why, place });
        }
        drop(built);
        for (&id, _) in self
            .silent
            .lock_ok()
            .iter()
            .filter(|(_, s)| s.times >= SILENT_SAID)
        {
            let why = "a plugin doesn't answer the desk: its sound goes on, but its settings \
                       can't be read or changed";
            add(id, why.into());
        }
        all.iter().map(|((id, _), f)| listed(*id, f)).collect()
    }

    /// Why chains couldn't be built, only (not plugins set aside after a crash, nor those
    /// that couldn't be started again or saved): a plugin
    /// just added to a strip with one of these is taken out again.
    pub fn load_errors(&self) -> Vec<Value> {
        let errors = self.errors.lock_ok();
        errors.iter().map(|(&id, f)| listed(id, f)).collect()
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

    fn running_host(&self) -> Result<Arc<Host>, String> {
        self.host
            .lock_ok()
            .clone()
            .filter(|h| h.alive())
            .ok_or_else(|| "the plugin host isn't running".into())
    }

    fn check(&self, chain: u32, index: usize) -> Result<(), String> {
        match self.built.lock_ok().get(&chain) {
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
            if let Some(b) = self.built.lock_ok().get_mut(&id)
                && b.latency != l
            {
                b.latency = l;
                changed = true;
            }
        }
        if changed {
            *self.moved.lock_ok() = Instant::now();
        }
        changed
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

    /// Chain `id` dropped or built afresh: the host closed its plugins' windows without a
    /// word, and a toggle took them for open. What was said of its plugins goes too.
    fn chain_gone(&self, id: u32) {
        self.windows.lock_ok().retain(|&(c, _)| c != id);
        self.not_started.lock_ok().retain(|&(c, _), _| c != id);
        self.unread.lock_ok().retain(|&(c, _), _| c != id);
        self.silent.lock_ok().remove(&id);
    }

    /// The host is gone, and every chain's windows and restarts that failed with it.
    fn host_gone(&self) {
        self.windows.lock_ok().clear();
        self.not_started.lock_ok().clear();
        self.unread.lock_ok().clear();
        self.silent.lock_ok().clear();
    }

    /// Chain `id` answered the desk, or didn't in time.
    fn answered(&self, id: u32, yes: bool) {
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
    fn ask_now(&self, id: u32) -> bool {
        let all = self.silent.lock_ok();
        all.get(&id).is_none_or(|s| s.next <= Instant::now())
    }

    /// Whether plugins are wanted and there is no host for them: one couldn't be started.
    /// Not while an apply is under way (it may be starting one), nor when the plugins were
    /// given up.
    pub fn host_missing(&self) -> bool {
        let Ok(_turn) = self.applying.try_lock() else {
            return false;
        };
        self.in_use.load(Ordering::SeqCst)
            && self.given_up.lock_ok().is_none()
            && self.current.lock_ok().upgrade().is_none()
    }

    /// Whether a plugin's own window is open.
    pub fn editor_open(&self, chain: u32, index: usize) -> bool {
        self.windows.lock_ok().contains(&(chain, index))
    }

    /// The plugins whose own window is open: (chain, index).
    pub fn editors(&self) -> Vec<(u32, usize)> {
        self.windows.lock_ok().iter().copied().collect()
    }

    /// The chains and their latency now.
    pub fn chains(&self) -> BTreeMap<u32, u32> {
        self.built
            .lock_ok()
            .iter()
            .map(|(&id, b)| (id, b.latency))
            .collect()
    }

    /// Reads the state of plugins whose parameters changed (all of them with `all`): those
    /// whose state is new, and those whose state couldn't be read (the settings keep the
    /// one they have, and it is asked for again, ever more seldom). `within`: the longest
    /// it takes over all of them; those not answered by then are read later (`None`: each
    /// has its time to answer).
    pub fn refresh(&self, all: bool, within: Option<Duration>) -> Refreshed {
        let end = within.and_then(|w| Instant::now().checked_add(w));
        let mut read = Refreshed::default();
        let Ok(h) = self.running_host() else {
            // (What changed since went with the host: it starts again with the old states.)
            read.old = self.changed_since("the plugin host isn't running");
            self.dirty.lock_ok().clear();
            return read;
        };
        let todo: Vec<(u32, usize)> = if all {
            self.built
                .lock_ok()
                .iter()
                .flat_map(|(&id, b)| (0..b.inserts.len()).map(move |i| (id, i)))
                .collect()
        } else {
            let now = Instant::now();
            let changed = self.dirty.lock_ok().clone();
            let unread = self.unread.lock_ok();
            changed
                .into_iter()
                .filter(|at| unread.get(at).is_none_or(|u| u.next <= now) && self.ask_now(at.0))
                .collect()
        };
        for at in todo {
            // (Its mark taken first: a knob turned from here on marks it again.)
            self.dirty.lock_ok().remove(&at);
            let Some(place) = self.place(at) else {
                continue;
            };
            let left = end.map_or(QUICK, |e| {
                e.saturating_duration_since(Instant::now()).min(QUICK)
            });
            if left.is_zero() {
                self.dirty.lock_ok().insert(at);
                let why = "there was no time left to ask for it".to_owned();
                read.old.push(StateOld::new(at.0, place, why));
                continue;
            }
            let (chain, index) = at;
            let asked = h
                .request(
                    json!({"cmd": "state", "chain": chain, "index": index}),
                    left,
                )
                .and_then(|r| match r["state"].as_str() {
                    Some(s) => Ok(s.to_owned()),
                    None => Err("no state in its answer".to_owned()),
                });
            let state = match asked {
                Ok(s) => s,
                Err(why) => {
                    // (Kept marked: it was forgotten, and what the plugin was changed to
                    // was never saved.)
                    self.dirty.lock_ok().insert(at);
                    self.not_read(at, &why);
                    read.old.push(StateOld::new(chain, place, why));
                    continue;
                }
            };
            self.unread.lock_ok().remove(&at);
            let mut built = self.built.lock_ok();
            if let Some(c) = built.get_mut(&chain)
                && let Some(b) = c.inserts.get_mut(index)
                && b.state != state.as_str()
            {
                let before = std::mem::replace(&mut b.state, PluginState::from(state.as_str()));
                c.fresh.insert(index);
                read.new.push(ReadState {
                    chain,
                    index,
                    key: b.key.clone(),
                    state: b.state.clone(),
                    before,
                });
            }
        }
        read
    }

    /// Plugin `at`'s place in its chain as built now, if it is there.
    fn place(&self, (chain, index): (u32, usize)) -> Option<Place> {
        let built = self.built.lock_ok();
        let inserts = &built.get(&chain)?.inserts;
        (index < inserts.len()).then(|| Place::of(inserts, index))
    }

    /// The state of plugin `at` couldn't be read, `why`: asked for again after a while.
    fn not_read(&self, at: (u32, usize), why: &str) {
        let mut unread = self.unread.lock_ok();
        let u = unread.entry(at).or_insert_with(|| Unread {
            why: String::new(),
            waits: Backoff::new(READ_AGAIN.0, READ_AGAIN.1),
            next: Instant::now(),
        });
        why.clone_into(&mut u.why);
        u.next = Instant::now() + u.waits.next();
    }

    /// The plugins changed since their state was last read, not asked now, `why`.
    pub(crate) fn changed_since(&self, why: &str) -> Vec<StateOld> {
        let changed = self.dirty.lock_ok().clone();
        changed
            .into_iter()
            .filter_map(|at| Some(StateOld::new(at.0, self.place(at)?, why.to_owned())))
            .collect()
    }
}

/// What [`Plugins::refresh`] read.
#[derive(Debug, Default)]
pub struct Refreshed {
    /// The states that are new.
    pub new: Vec<ReadState>,
    /// The plugins whose state couldn't be read: the settings keep the one they have.
    pub old: Vec<StateOld>,
}

/// A plugin whose state in the settings may be older than what it plays, and why.
#[derive(Clone, Debug)]
pub struct StateOld {
    pub chain: u32,
    fault: Fault,
}

impl StateOld {
    fn new(chain: u32, place: Place, why: String) -> StateOld {
        let place = Some(place);
        StateOld {
            chain,
            fault: Fault { why, place },
        }
    }

    /// As the state's `plugins.errors` lists a plugin: `strip`, `index`, `name`, `key`,
    /// `error`.
    pub fn json(&self) -> Value {
        listed(self.chain, &self.fault)
    }
}

/// Tells `h` how long it waits for a block's plugins (nothing: as a live desk needs it).
fn tell_patience(h: &Host, wait: Duration) {
    let ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
    h.tell(json!({"cmd": "patient", "wait_ms": ms}));
}

/// A host waiting for its plugins ([`Plugins::patient`]), until dropped.
pub(crate) struct Patient<'a> {
    plugins: &'a Plugins,
    /// The hosts lost before.
    lost: u64,
}

impl Patient<'_> {
    /// Refused once a host was lost since, or has stopped: what was played since is without
    /// its plugins.
    pub(crate) fn check(&self) -> Result<(), String> {
        let p = self.plugins;
        let stopped = p.stopped() && p.in_use.load(Ordering::SeqCst);
        if stopped || p.lost.load(Ordering::SeqCst) != self.lost {
            return Err(
                "the plugin host stopped while the export was made (a plugin crashed or hung)"
                    .into(),
            );
        }
        Ok(())
    }
}

impl Drop for Patient<'_> {
    fn drop(&mut self) {
        *self.plugins.patience.lock_ok() = None;
        if let Ok(h) = self.plugins.running_host() {
            tell_patience(&h, Duration::ZERO);
        }
    }
}

/// A plugin's state read by [`Plugins::refresh`].
#[derive(Clone, Debug)]
pub struct ReadState {
    pub chain: u32,
    pub index: usize,
    pub key: String,
    pub state: PluginState,
    /// The state the plugin had (as the settings had it) before.
    pub before: PluginState,
}

impl Plugins {
    /// The settings have these states now: no longer kept over a change (left
    /// marked, the next snapshot recall kept the plugin's own state instead of the snapshot's).
    pub fn committed(&self, states: &[ReadState]) {
        let mut built = self.built.lock_ok();
        for r in states {
            if let Some(c) = built.get_mut(&r.chain)
                && c.inserts.get(r.index).is_some_and(|b| b.state == r.state)
            {
                c.fresh.remove(&r.index);
            }
        }
    }

    /// The settings couldn't take these states, `why`: read again later (they were taken
    /// for stored, and never came into the settings). Those plugins.
    pub(crate) fn not_stored(&self, states: &[ReadState], why: &str) -> Vec<StateOld> {
        let mut old = Vec::new();
        for r in states {
            if let Some(c) = self.built.lock_ok().get_mut(&r.chain)
                && let Some(b) = c.inserts.get_mut(r.index).filter(|b| b.state == r.state)
            {
                b.state = r.before.clone();
                c.fresh.remove(&r.index);
            }
            let at = (r.chain, r.index);
            if let Some(place) = self.place(at) {
                self.dirty.lock_ok().insert(at);
                old.push(StateOld::new(r.chain, place, why.to_owned()));
            }
        }
        old
    }
}

/// Writes states read by [`Plugins::refresh`] into the settings (where the same plugin is
/// still in that place, and the settings still have the state it had before: one
/// recalled since then is not written over). Those written.
pub fn store_states(s: &mut Settings, states: &[ReadState]) -> Vec<ReadState> {
    let mut stored = Vec::new();
    for r in states {
        let (chain, index, key, state) = (&r.chain, &r.index, &r.key, &r.state);
        let list = match *chain {
            c if c < MAIN_CHAIN => s.channels.get_mut(c as usize - 1).map(|c| &mut c.inserts),
            c => chain_strip(c)
                .and_then(|k| s.bus_mut(k))
                .map(|b| &mut b.inserts),
        };
        if let Some(ins) = list
            .and_then(|l| l.get_mut(*index))
            .filter(|i| &i.key == key && i.state == r.before)
        {
            ins.state = state.clone();
            stored.push(r.clone());
        }
    }
    stored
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
