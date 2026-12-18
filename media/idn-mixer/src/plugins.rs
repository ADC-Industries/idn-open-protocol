//! The desk's plugins (spec/extensions/idn-mixer.md §M.6): the helper process
//! (`idn-plugin-host`), the chains built in it from the settings' inserts, and starting
//! it again when it stops. The host is started when the first plugin is wanted (or the
//! plugin list is asked for), not before.

use crate::desk::{
    BLOCK, BUS_STRIPS, Insert, Inserts, MAIN_CHAIN, PluginState, Settings, bus_strip,
    bus_strip_name, chain_strip, channel_chain, named_bus,
};
use idn_common::paths::Helper;
use idn_common::sync::LockOk as _;
use idn_plugin_host::Host;
use idn_plugin_host::protocol::{ChainAudio, Running};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long building a chain may take (a big plugin loads its samples).
const BUILD: Duration = Duration::from_secs(30);
/// Other requests.
const QUICK: Duration = Duration::from_secs(5);

/// The host as the desk sees it.
struct HostIo(Arc<Host>);

impl Inserts for HostIo {
    fn submit(&self, seq: u64, chains: &[ChainAudio]) {
        self.0.submit_ref(seq, chains);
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
fn wanted(s: &Settings) -> BTreeMap<u32, (u16, Vec<Insert>)> {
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

/// A chain's strip, for messages.
pub fn strip_name(chain: u32) -> String {
    match chain_strip(chain) {
        _ if chain < MAIN_CHAIN => format!("channel {chain}"),
        Some(k) => bus_strip_name(k),
        None => format!("chain {chain}"),
    }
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

/// Errors by chain as the state lists them (chain 0: the host itself).
fn listed(errors: &BTreeMap<u32, String>) -> Vec<Value> {
    errors
        .iter()
        .map(|(&id, e)| json!({"strip": if id == 0 { "host".into() } else { strip_name(id) }, "error": e}))
        .collect()
}

/// What the plugins set aside in a chain show with its errors.
fn blamed_note(list: &[Blamed]) -> String {
    let names: Vec<&str> = list.iter().map(|b| b.name.as_str()).collect();
    format!(
        "{} crashed the plugin host while processing sound: bypassed (loaded, not run) until removed, replaced, or bypassed and back; the strip's other plugins run",
        names.join(", ")
    )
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
    /// again). What to show, by chain.
    fn apply_to(&mut self, want: &mut BTreeMap<u32, (u16, Vec<Insert>)>) -> BTreeMap<u32, String> {
        let mut notes = BTreeMap::new();
        self.blamed.retain(|chain, list| {
            let Some((_, inserts)) = want.get_mut(chain) else {
                return false;
            };
            list.retain(
                |b| match inserts.iter_mut().filter(|p| p.key == b.key).nth(b.nth) {
                    Some(p) if !p.bypass => {
                        p.bypass = true;
                        true
                    }
                    _ => false,
                },
            );
            if !list.is_empty() {
                notes.insert(*chain, blamed_note(list.as_slice()));
            }
            !list.is_empty()
        });
        notes
    }
}

/// The plugins of one desk.
pub struct Plugins {
    program: Helper,
    host: Mutex<Option<Arc<Host>>>,
    /// What is built in the host now. Locked only for a moment, never across a request
    /// to the host (see [`Plugins::apply`]).
    built: Mutex<BTreeMap<u32, Built>>,
    /// Applies take turns here (held across the host's requests, which `built` isn't).
    applying: Mutex<()>,
    /// Moved (with `built` locked) whenever everything built is dropped at once: the
    /// host set aside or started again. An apply's results from before are thrown away.
    epoch: AtomicU64,
    /// Chains that couldn't be built or are stuck, and why.
    errors: Arc<Mutex<BTreeMap<u32, String>>>,
    /// The last scan.
    list: Mutex<Option<Value>>,
    /// Plugins whose parameters changed since their state was last read.
    dirty: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    /// Plugins whose own window is open (§M.10).
    windows: Arc<Mutex<BTreeSet<(u32, usize)>>>,
    /// Samples a block, and the sample rate in Hz, as the desk runs (its chains are built
    /// for them).
    block: usize,
    rate: u32,
    pub(crate) restarts: Mutex<u64>,
    /// Chains that failed to build, with what they were (their signature) and why: not
    /// tried again until they change. Every desk edit loaded a refused or crashing plugin
    /// again.
    failed: Mutex<BTreeMap<u32, (u64, String)>>,
    /// The host's crashes in the last minute; three, and the plugins stay off until the
    /// desk's plugins change (`given_up`: what they were). A crashing plugin restarted the
    /// host for ever, every strip flipping between dry and processed.
    crashes: Mutex<std::collections::VecDeque<std::time::Instant>>,
    given_up: Mutex<Option<u64>>,
    /// Chains stuck (a plugin not answering), since when: ten seconds and the chain is
    /// set aside and the host started again without it (a hung plugin kept a real-time
    /// thread spinning for good).
    stuck_since: Arc<Mutex<BTreeMap<u32, std::time::Instant>>>,
    /// Crashes put down to plugins, and those plugins. A crash put down to
    /// one plugin sets that plugin aside (bypassed) and doesn't count toward `crashes`.
    blame: Mutex<Blame>,
    /// What strips show with their errors for plugins set aside after crashing the host
    /// (kept apart from `errors`: a plugin just added to such a strip isn't taken out).
    notes: Mutex<BTreeMap<u32, String>>,
    /// What the host was in when it last crashed, in words (the state's
    /// `plugins.last_crash`).
    last_crash: Mutex<Option<String>>,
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
            built: Mutex::new(BTreeMap::new()),
            applying: Mutex::new(()),
            epoch: AtomicU64::new(0),
            errors: Arc::default(),
            list: Mutex::new(None),
            dirty: Arc::default(),
            windows: Arc::default(),
            restarts: Mutex::new(0),
            block: BLOCK,
            rate: idn_open_protocol::node::rate::DEFAULT,
            failed: Mutex::new(BTreeMap::new()),
            crashes: Mutex::new(std::collections::VecDeque::new()),
            given_up: Mutex::new(None),
            stuck_since: Arc::default(),
            blame: Mutex::default(),
            notes: Mutex::default(),
            last_crash: Mutex::new(None),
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

    /// Drops everything built at once (the host it was built in is gone), and moves
    /// `epoch` with it.
    fn drop_built(&self) {
        let mut built = self.built.lock_ok();
        built.clear();
        self.epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// A host that stopped (crashed) let go of, its crash put down to a plugin if it can be
    /// (that plugin blamed: set aside at the next build) or else counted: three in a
    /// minute and the plugins stay off ([`GIVEN_UP`]). Done first in an apply, while what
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
        *self.restarts.lock_ok() += 1;
        if self.crash_blamed(&dead) {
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
            self.windows.lock_ok().clear();
            self.stuck_since.lock_ok().clear();
            return Err(GIVEN_UP.into());
        }
        Ok(())
    }

    /// Reads what the stopped host `dead` was in (its chains' notes in the shared memory)
    /// and puts the crash down to a plugin if it can; says what it found in the log and in
    /// `last_crash`. Whether a plugin was blamed.
    fn crash_blamed(&self, dead: &Host) -> bool {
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
        let text = match &blamed {
            Some((chain, b)) => format!(
                "the plugin host crashed while {}'s plugin {} processed sound: that plugin is bypassed (loaded, not run) until it is removed, replaced, or bypassed and back; the other plugins start again",
                strip_name(*chain),
                b.name
            ),
            None if said.is_empty() => {
                "the plugin host crashed with no plugin noted as running (not tied to a plugin)"
                    .to_owned()
            }
            None => format!("the plugin host crashed in: {said} (not tied to one plugin)"),
        };
        idn_open_protocol::log::log(&format!("mixer: {text}"));
        *self.last_crash.lock_ok() = Some(text);
        blamed.is_some()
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
        self.windows.lock_ok().clear();
        // A chain said stuck by the old host isn't stuck in the new one, which never says
        // it runs again: kept, it would be set aside (and the host ended) ten seconds on.
        self.stuck_since.lock_ok().clear();
        let host = Arc::new(
            Host::spawn(&self.program).map_err(|e| format!("the plugin host didn't start: {e}"))?,
        );
        // The host's events: a knob turned in a plugin's window (its state is read again,
        // as after a change from the panel), a window closed by the user.
        let events = host.events();
        let (dirty, windows, errors, stuck_since) = (
            self.dirty.clone(),
            self.windows.clone(),
            self.errors.clone(),
            self.stuck_since.clone(),
        );
        std::thread::Builder::new()
            .name("idn-plugins-events".into())
            .spawn(move || {
                while let Ok(e) = events.recv() {
                    let at = (
                        e["chain"].as_u64().unwrap_or(0) as u32,
                        e["index"].as_u64().unwrap_or(0) as usize,
                    );
                    match e["event"].as_str() {
                        Some("param") => {
                            dirty.lock_ok().insert(at);
                        }
                        Some("editor_closed") => {
                            windows.lock_ok().remove(&at);
                        }
                        // A chain whose plugin stopped answering plays dry until it
                        // answers again: shown with the strip's plugins.
                        Some("stuck") => {
                            stuck_since
                                .lock_ok()
                                .entry(at.0)
                                .or_insert_with(std::time::Instant::now);
                            errors.lock_ok().insert(
                                at.0,
                                "a plugin stopped answering: this strip plays without its plugins"
                                    .into(),
                            );
                        }
                        // A chain whose audio thread ended in the host (a plugin crashed
                        // it): as a stuck one, with why, set aside in turn.
                        Some("failed") => {
                            stuck_since
                                .lock_ok()
                                .entry(at.0)
                                .or_insert_with(std::time::Instant::now);
                            errors.lock_ok().insert(
                                at.0,
                                e["error"]
                                    .as_str()
                                    .unwrap_or(
                                        "a plugin crashed: this strip plays without its plugins",
                                    )
                                    .to_owned(),
                            );
                        }
                        Some("running") => {
                            stuck_since.lock_ok().remove(&at.0);
                            errors.lock_ok().remove(&at.0);
                        }
                        _ => {}
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        *h = Some(host.clone());
        Ok(host)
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
        {
            let mut built = self.built.lock_ok();
            if let Some(b) = built.get(&chain) {
                self.failed.lock_ok().insert(
                    chain,
                    (
                        chain_signature(b.channels, &b.inserts),
                        "a plugin stopped answering for 10 s: this strip plays without its plugins until they change".into(),
                    ),
                );
            }
            built.clear();
            self.epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.windows.lock_ok().clear();
        self.stuck_since.lock_ok().clear();
        // (Dropped here, by the desk and by an apply under way once it ends: the process
        // is ended.)
        self.host.lock_ok().take();
    }

    /// Whether the host was running and has stopped (crashed). (Also with nothing built
    /// in it: a crash while the first chains were being built leaves the others to be
    /// built in a new host.)
    pub fn stopped(&self) -> bool {
        self.host.lock_ok().as_ref().is_some_and(|h| !h.alive())
    }

    /// The host's process id, while it runs.
    pub fn host_pid(&self) -> Option<u32> {
        self.host
            .lock_ok()
            .as_ref()
            .filter(|h| h.alive())
            .map(|h| h.pid())
    }

    pub fn running(&self) -> bool {
        self.host.lock_ok().as_ref().is_some_and(|h| h.alive())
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
        *self.notes.lock_ok() = self.blame.lock_ok().apply_to(&mut want);
        let mut errors = BTreeMap::new();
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
                self.windows_gone(*id);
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
                        errors.insert(*id, e.clone());
                    }
                    None
                }
                Err(e) => {
                    errors.insert(0, e);
                    None
                }
            }
        };
        if let Some(h) = &host {
            // (Read after `host()`: a host started just now has already dropped what was
            // built in the old one.)
            let epoch = self.epoch.load(Ordering::SeqCst);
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
                self.windows_gone(id);
                let _ = h.request(json!({"cmd": "remove", "chain": id}), QUICK);
            }
            self.failed.lock_ok().retain(|id, _| want.contains_key(id));
            for (&id, (channels, inserts)) in &want {
                // Everything built was dropped meanwhile (a chain set aside): this host's
                // answers no longer count; the apply that follows builds in the new one.
                if self.epoch.load(Ordering::SeqCst) != epoch {
                    break;
                }
                let sig = chain_signature(*channels, inserts);
                let have = self.built.lock_ok().get(&id).cloned();
                // Failed as it is now: not tried again (said again).
                let refused = self
                    .failed
                    .lock_ok()
                    .get(&id)
                    .filter(|(f, _)| *f == sig && have.is_none())
                    .map(|(_, why)| why.clone());
                if let Some(why) = refused {
                    errors.insert(id, why);
                    continue;
                }
                let r = self.build(h, epoch, id, have, *channels, inserts, recall);
                let current = self.epoch.load(Ordering::SeqCst) == epoch;
                match r {
                    Ok(()) => {
                        if current {
                            self.failed.lock_ok().remove(&id);
                        }
                    }
                    // The host stopped: put down to this chain only if its own thread was
                    // in its plugins then (loading one; without shared memory, nothing
                    // noted: as before, this chain). A crash elsewhere (another chain's
                    // sound) is the next apply's to put down (`reap`), and this chain and
                    // those after it are built in the new host, not set aside with it
                    // (every chain after a crash while loading stayed off).
                    Err(e) if !h.alive() => {
                        let loading = !h.shared_memory()
                            || h.running_plugins().iter().any(|r| r.main && r.chain == id);
                        if loading {
                            let e = format!(
                                "{e} (the plugin host stopped while it was being loaded: one of its plugins crashed it)"
                            );
                            if current {
                                self.failed.lock_ok().insert(id, (sig, e.clone()));
                            }
                            errors.insert(id, e);
                        }
                        break;
                    }
                    Err(e) => {
                        // (A chain set aside meanwhile keeps the reason it was set aside.)
                        if current {
                            self.failed.lock_ok().insert(id, (sig, e.clone()));
                        }
                        errors.insert(id, e);
                    }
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
        drop(stuck);
        *self.errors.lock_ok() = errors;
        let chains = self.chains();
        let io = host
            .filter(|_| !chains.is_empty())
            .map(|h| Arc::new(HostIo(h)) as Arc<dyn Inserts>);
        (io, chains)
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
    ) -> Result<(), String> {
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
                    match h.request(
                        json!({"cmd": "load", "chain": id, "index": i, "state": want.state}),
                        QUICK,
                    ) {
                        Ok(r) => latency = r["latency"].as_u64().map(|l| l as u32).or(latency),
                        Err(e) => {
                            result = Err(e);
                            break;
                        }
                    }
                }
                if want.bypass != have.bypass {
                    match h.request(
                        json!({"cmd": "bypass", "chain": id, "index": i, "on": want.bypass}),
                        QUICK,
                    ) {
                        Ok(r) => latency = r["latency"].as_u64().map(|l| l as u32).or(latency),
                        Err(e) => {
                            result = Err(e);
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
        self.windows_gone(id);
        if let Some(p) = inserts.iter().find(|p| !self.allowed(&p.key)) {
            // The chain it had is no longer the desk's: removed in the host too (
            // it stayed loaded, its audio thread and window with it, until the
            // host ended), as after a failed request below.
            if had {
                h.tell(json!({"cmd": "remove", "chain": id}));
            }
            return Err(format!(
                "{}: not a plugin of this machine's plugin folders (look again for plugins)",
                if p.name.is_empty() { &p.key } else { &p.name }
            ));
        }
        let plugins: Vec<Value> = inserts
            .iter()
            .map(|p| json!({"key": p.key, "state": p.state, "bypass": p.bypass}))
            .collect();
        let r = h
            .request(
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

    /// Why chains couldn't be built (chain 0: the host itself), and the plugins set aside
    /// after crashing the host, by strip.
    pub fn errors(&self) -> Vec<Value> {
        let mut all = self.errors.lock_ok().clone();
        for (id, note) in self.notes.lock_ok().iter() {
            all.entry(*id)
                .and_modify(|e| {
                    e.push_str("; ");
                    e.push_str(note);
                })
                .or_insert_with(|| note.clone());
        }
        listed(&all)
    }

    /// Why chains couldn't be built, only (not plugins set aside after a crash): a plugin
    /// just added to a strip with one of these is taken out again.
    pub fn load_errors(&self) -> Vec<Value> {
        listed(&self.errors.lock_ok())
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
        let listed = self
            .list
            .lock_ok()
            .as_ref()
            .and_then(Value::as_array)
            .is_some_and(|l| l.iter().any(|p| p["key"] == key));
        listed
            || key
                .strip_prefix("clap:")
                .or_else(|| key.strip_prefix("vst3:"))
                .and_then(|k| k.rsplit_once('#'))
                .is_some_and(|(path, _)| idn_plugin_host::in_plugin_folders(path))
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

    /// Asks each chain for its latency again (a plugin may know it only once it runs);
    /// whether any changed.
    pub fn poll_latency(&self) -> bool {
        let ids: Vec<u32> = self.built.lock_ok().keys().copied().collect();
        if ids.is_empty() {
            return false;
        }
        let Ok(host) = self.running_host() else {
            return false;
        };
        let mut changed = false;
        for id in ids {
            let Ok(r) = host.request(json!({"cmd": "latency", "chain": id}), QUICK) else {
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
    /// word, and a toggle took them for open.
    fn windows_gone(&self, id: u32) {
        self.windows.lock_ok().retain(|&(c, _)| c != id);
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

    /// Reads the state of plugins whose parameters changed (all of them with `all`):
    /// those whose state is new.
    pub fn refresh(&self, all: bool) -> Vec<ReadState> {
        let todo: Vec<(u32, usize)> = if all {
            self.built
                .lock_ok()
                .iter()
                .flat_map(|(&id, b)| (0..b.inserts.len()).map(move |i| (id, i)))
                .collect()
        } else {
            std::mem::take(&mut *self.dirty.lock_ok())
                .into_iter()
                .collect()
        };
        let Ok(h) = self.running_host() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (chain, index) in todo {
            let Ok(r) = h.request(
                json!({"cmd": "state", "chain": chain, "index": index}),
                QUICK,
            ) else {
                continue;
            };
            let Some(state) = r["state"].as_str() else {
                continue;
            };
            let mut built = self.built.lock_ok();
            if let Some(c) = built.get_mut(&chain)
                && let Some(b) = c.inserts.get_mut(index)
                && b.state != state
            {
                let before = std::mem::replace(&mut b.state, PluginState::from(state));
                c.fresh.insert(index);
                out.push(ReadState {
                    chain,
                    index,
                    key: b.key.clone(),
                    state: b.state.clone(),
                    before,
                });
            }
        }
        out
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
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A stuck mark goes with its chain: once the chain isn't wanted, it no longer counts
    /// toward setting it aside (and ending the host).
    #[test]
    fn a_removed_chains_stuck_mark_goes() {
        let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
            "/nonexistent/idn-plugin-host",
        )));
        p.stuck_since.lock_ok().insert(
            1,
            std::time::Instant::now() - std::time::Duration::from_secs(20),
        );
        assert_eq!(p.stuck_too_long(), Some(1));
        let _ = p.apply(&Settings::new(2), false);
        assert_eq!(p.stuck_too_long(), None);
        assert!(p.errors().is_empty());
    }

    fn insert(key: &str, state: &str, bypass: bool) -> Insert {
        Insert {
            key: key.into(),
            name: key.into(),
            bypass,
            state: state.into(),
        }
    }

    fn chain(inserts: Vec<Insert>) -> Built {
        Built {
            channels: 2,
            inserts,
            latency: 0,
            fresh: BTreeSet::new(),
        }
    }

    /// The panel's calls don't wait for an apply under way (it holds its turn,
    /// not `built`, while the host loads a plugin).
    #[test]
    fn the_panel_does_not_wait_for_an_apply() {
        let p = Arc::new(Plugins::new(idn_plugin_host::host_program_at(
            PathBuf::from("/nonexistent/idn-plugin-host"),
        )));
        p.built
            .lock_ok()
            .insert(1, chain(vec![insert("clap:/a#x", "s0", false)]));
        // An apply under way, as far as the others can tell.
        let turn = p.applying.lock_ok();
        let (tx, rx) = std::sync::mpsc::channel();
        let q = p.clone();
        std::thread::spawn(move || {
            let r = (q.check(1, 0), q.check(1, 1).is_err(), q.chains());
            let _ = tx.send(r);
        });
        let (ok, past_end, chains) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the panel waited for the apply");
        drop(turn);
        assert_eq!(ok, Ok(()));
        assert!(past_end);
        assert_eq!(chains, BTreeMap::from([(1, 0)]));
    }

    /// A state read from a plugin while an apply talked to the host is kept, with its
    /// mark; the apply's other changes (bypass, latency) go in.
    #[test]
    fn a_state_read_meanwhile_is_not_lost() {
        let before = chain(vec![
            insert("clap:/a#x", "s0", false),
            insert("clap:/b#y", "t0", false),
        ]);
        let mut next = before.clone();
        next.inserts[0].bypass = true;
        next.inserts[1].state = "t1".into();
        // Meanwhile: plugin 0's knob turned and read.
        let mut live = before.clone();
        live.inserts[0].state = "s9".into();
        live.fresh.insert(0);
        merge_in_place(&mut live, &before, &next, 2, Some(64));
        assert_eq!(live.inserts[0].state, "s9");
        assert!(live.inserts[0].bypass);
        assert!(live.fresh.contains(&0));
        assert_eq!(live.inserts[1].state, "t1");
        assert_eq!(live.latency, 64);
    }

    /// A mark the apply took off goes; one taken off meanwhile isn't put back; plugins the
    /// apply didn't get to (an error) stay as they are.
    #[test]
    fn marks_and_unfinished_plugins_merge_as_they_should() {
        let mut before = chain(vec![
            insert("clap:/a#x", "s0", false),
            insert("clap:/b#y", "t0", false),
            insert("clap:/c#z", "u0", false),
        ]);
        before.fresh.extend([0, 1]);
        let mut next = before.clone();
        next.fresh.remove(&0);
        next.inserts[2].bypass = true;
        let mut live = before.clone();
        live.fresh.remove(&1);
        live.latency = 12;
        merge_in_place(&mut live, &before, &next, 2, None);
        assert!(live.fresh.is_empty());
        assert!(!live.inserts[2].bypass);
        assert_eq!(live.latency, 12);
    }

    /// Setting a chain aside drops everything built and moves the epoch, so an apply
    /// under way doesn't write back what it built in the old host.
    #[test]
    fn setting_aside_drops_all_and_moves_the_epoch() {
        let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
            "/nonexistent/idn-plugin-host",
        )));
        p.built
            .lock_ok()
            .insert(3, chain(vec![insert("clap:/a#x", "s0", false)]));
        let epoch = p.epoch.load(Ordering::SeqCst);
        p.set_aside(3);
        assert_ne!(p.epoch.load(Ordering::SeqCst), epoch);
        assert!(p.chains().is_empty());
        assert!(p.failed.lock_ok().contains_key(&3));
    }

    /// A plugin's state is saved as the plain string it was, and a copy of the
    /// settings shares the text instead of copying it.
    #[test]
    fn plugin_states_save_as_before_and_copies_share_them() {
        let i = insert("clap:/a#x", "c3RhdGU=", true);
        let text = serde_json::to_string(&i).unwrap();
        assert_eq!(
            text,
            r#"{"key":"clap:/a#x","name":"clap:/a#x","bypass":true,"state":"c3RhdGU="}"#
        );
        let back: Insert = serde_json::from_str(&text).unwrap();
        assert_eq!(back, i);
        let none: Insert = serde_json::from_str(r#"{"key":"k"}"#).unwrap();
        assert!(none.state.is_empty());
        assert_eq!(format!("{:?}", i.state), format!("{:?}", "c3RhdGU="));
        let copy = i.clone();
        assert!(
            std::ptr::eq(copy.state.as_str(), i.state.as_str()),
            "a copy shares the text"
        );
    }

    /// A thread's sound in plugin `plugin` of chain `chain`.
    fn audio(chain: u32, plugin: usize) -> Running {
        Running {
            chain,
            plugin: Some(plugin),
            main: false,
        }
    }

    /// Chains as built.
    fn built_with(chains: &[(u32, Vec<Insert>)]) -> BTreeMap<u32, Built> {
        chains
            .iter()
            .map(|(id, ins)| (*id, chain(ins.clone())))
            .collect()
    }

    /// The chains wanted, as built.
    fn want_of(built: &BTreeMap<u32, Built>) -> BTreeMap<u32, (u16, Vec<Insert>)> {
        built
            .iter()
            .map(|(&id, b)| (id, (b.channels, b.inserts.clone())))
            .collect()
    }

    /// A crash while one plugin processed sound sets that plugin aside
    /// (bypassed), not its chain's others nor other chains.
    #[test]
    fn a_crash_while_one_plugin_processed_sets_only_that_one_aside() {
        let built = built_with(&[
            (
                3,
                vec![
                    insert("clap:/eq#e", "", false),
                    insert("clap:/rev#r", "", false),
                ],
            ),
            (5, vec![insert("clap:/comp#c", "", false)]),
        ]);
        let mut blame = Blame::default();
        let now = std::time::Instant::now();
        let (chain, b) = blame
            .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
            .expect("blamed");
        assert_eq!((chain, b.key.as_str(), b.nth), (3, "clap:/rev#r", 0));
        let mut want = want_of(&built);
        let notes = blame.apply_to(&mut want);
        assert!(want[&3].1[1].bypass, "the one that crashed: bypassed");
        assert!(
            !want[&3].1[0].bypass && !want[&5].1[0].bypass,
            "the others run"
        );
        assert_eq!(notes.len(), 1);
        assert!(notes[&3].contains("clap:/rev#r"), "{notes:?}");
    }

    /// A crash that can't be tied to one plugin's sound blames none (it counts toward
    /// giving up, as before).
    #[test]
    fn a_crash_not_tied_to_one_plugin_blames_none() {
        let built = built_with(&[
            (3, vec![insert("clap:/a#x", "", false)]),
            (5, vec![insert("clap:/b#y", "", false)]),
        ]);
        let mut blame = Blame::default();
        let now = std::time::Instant::now();
        let w = CRASH_WINDOW;
        // Nothing noted (no shared memory, or between blocks).
        assert_eq!(blame.crashed(&[], &built, now, w), None);
        // A plugin's window, loading or saving: the chain's main thread.
        let main = Running {
            chain: 3,
            plugin: Some(0),
            main: true,
        };
        assert_eq!(blame.crashed(&[main], &built, now, w), None);
        // One chain's sound and another's window at once.
        assert_eq!(blame.crashed(&[audio(5, 0), main], &built, now, w), None);
        // A chain's processors being replaced (no one plugin), or a chain not built.
        let swap = Running {
            chain: 3,
            plugin: None,
            main: false,
        };
        assert_eq!(blame.crashed(&[swap], &built, now, w), None);
        assert_eq!(blame.crashed(&[audio(9, 0)], &built, now, w), None);
        assert!(blame.blamed.is_empty());
    }

    /// Several plugins processing at once: not told apart by one crash; the one that was
    /// processing at the crash before too (within the window) is blamed.
    #[test]
    fn several_processing_at_once_blame_the_one_in_both_crashes() {
        let built = built_with(&[
            (1, vec![insert("clap:/a#x", "", false)]),
            (2, vec![insert("clap:/b#y", "", false)]),
            (3, vec![insert("clap:/c#z", "", false)]),
        ]);
        let w = CRASH_WINDOW;
        let t0 = std::time::Instant::now();
        let mut blame = Blame::default();
        assert_eq!(
            blame.crashed(&[audio(1, 0), audio(2, 0)], &built, t0, w),
            None
        );
        let later = t0 + Duration::from_secs(5);
        let (chain, b) = blame
            .crashed(&[audio(2, 0), audio(3, 0)], &built, later, w)
            .expect("the one in both");
        assert_eq!((chain, b.key.as_str()), (2, "clap:/b#y"));
        // Suspects older than the window don't count.
        let mut blame = Blame::default();
        assert_eq!(
            blame.crashed(&[audio(1, 0), audio(2, 0)], &built, t0, w),
            None
        );
        let too_late = t0 + w + Duration::from_secs(1);
        assert_eq!(
            blame.crashed(&[audio(2, 0), audio(3, 0)], &built, too_late, w),
            None
        );
    }

    /// A blamed plugin stays set aside while others are added around it; bypassing it
    /// (and back) or removing it lets it go.
    #[test]
    fn a_blame_lasts_until_the_plugin_is_removed_or_bypassed_and_back() {
        let built = built_with(&[(
            3,
            vec![
                insert("clap:/a#x", "", false),
                insert("clap:/b#y", "", false),
            ],
        )]);
        let now = std::time::Instant::now();
        let mut blame = Blame::default();
        blame
            .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
            .expect("blamed");
        // Another plugin added before it: still the one set aside.
        let mut want = want_of(&built);
        want.get_mut(&3)
            .unwrap()
            .1
            .insert(0, insert("clap:/n#w", "", false));
        let notes = blame.apply_to(&mut want);
        assert!(want[&3].1[2].bypass);
        assert!(!want[&3].1[0].bypass && !want[&3].1[1].bypass);
        assert!(notes.contains_key(&3));
        // Bypassed by the strip itself: let go of; turned on again, it runs.
        let mut want = want_of(&built);
        want.get_mut(&3).unwrap().1[1].bypass = true;
        assert!(blame.apply_to(&mut want).is_empty());
        let mut want = want_of(&built);
        assert!(blame.apply_to(&mut want).is_empty());
        assert!(!want[&3].1[1].bypass);
        // Removed: let go of.
        blame
            .crashed(&[audio(3, 1)], &built, now, CRASH_WINDOW)
            .expect("blamed again");
        let mut want = want_of(&built);
        want.get_mut(&3).unwrap().1.remove(1);
        assert!(blame.apply_to(&mut want).is_empty());
        assert!(blame.blamed.is_empty());
    }

    /// A chain dropped takes its windows with it: a plugin's window toggled after isn't
    /// taken for open (the toggle closed a window that wasn't there).
    #[test]
    fn a_dropped_chains_windows_are_forgotten() {
        let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
            "/nonexistent/idn-plugin-host",
        )));
        p.built
            .lock_ok()
            .insert(3, chain(vec![insert("clap:/a#x", "s0", false)]));
        p.windows.lock_ok().insert((3, 1));
        assert!(p.editor_open(3, 1));
        let _ = p.apply(&Settings::new(2), false);
        assert!(!p.editor_open(3, 1));
    }

    /// A plugin set aside shows with the strip's errors, but isn't a failure to load: a
    /// plugin added to that strip isn't taken out for it.
    #[test]
    fn a_set_aside_plugin_shows_with_the_errors_but_does_not_refuse_new_ones() {
        let p = Plugins::new(idn_plugin_host::host_program_at(PathBuf::from(
            "/nonexistent/idn-plugin-host",
        )));
        p.notes
            .lock_ok()
            .insert(3, "clap:/b#y crashed the plugin host".into());
        p.errors
            .lock_ok()
            .insert(5, "clap:/c#z: not a plugin".into());
        let all = p.errors();
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|e| e["strip"] == strip_name(3)
            && e["error"].as_str().unwrap_or("").contains("crashed")));
        let load = p.load_errors();
        assert_eq!(load.len(), 1);
        assert_eq!(load[0]["strip"], strip_name(5));
    }
}
