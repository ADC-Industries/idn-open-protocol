//! Failure states as typed events (idn-mixer.md §M.27, idn-node.md §N.41): each second the
//! desk is looked at ([`look`]) and what changed for the worse (or back) is an event on
//! the push channel (`{"type": "event", "event", …}`) and, rate-limited, a line in the Site
//! Manager's log through the Node; what is wrong now is the state's `problems`.
//!
//! - Routed sources: `lost` (`reason`, `cause`), `recovered`.
//! - A backup input taking over (`failover`), and back (`over`).
//! - Plugins: `plugin_failed` (the plugin host stopped and started again; a strip's
//!   plugins failing, with the plugin's `index`, `name` and `key` where it is one, and
//!   whether it alone is out or the whole strip's: `scope`), `over` when that error clears.
//! - The multitrack recorder: `recorder_failed` (it stopped at an error, or a recording was
//!   refused as its folder's disk isn't there), `disk_low` (its disk, or while
//!   nothing records the next one's; `over` with room again).
//! - The virtual soundcheck: `soundcheck_late` (its files not read in time, so blocks of it
//!   were silent; `over`).
//! - The X32's control link: `x32_unreachable` (`over` once it answers).
//! - The desk's sound card (or network-audio device): `card_lost` (`over`).
//! - The DSP: `overloaded` (blocks skipped, or taking longer than their time; `over`).
//! - The desk's own files: `state_not_saved` (a problem only): one couldn't be written,
//!   until it is saved. `state_set_aside` (a problem only): one was damaged as the desk
//!   started, and kept beside the new one; until its next start. `state_unread` (an event
//!   only, beside `state_not_saved`): its settings or switcher inputs can't be read, until
//!   they are (`over`, with what was changed meanwhile and stays: `kept`).
//! - The clock: `behind` (blocks started past the desk's `behind_ms`; once a second at
//!   most, no `over`).
//! - The clock: `clock_held` (its thread woken more than a block late more often than the
//!   desk's `clock_held_max` a minute; `over` after a minute without). Each such wake is in
//!   the desk's own log, gathered ([`HELD_LOG_EVERY`]).
//! - The clock: `clock_device_missing` (the transmitter chosen as the desk's clock isn't
//!   followed: not received, or stopped, or the desk's clock itself not running; `over`
//!   once followed, or another clock or transmitter chosen).
//! - IEM phones: `iem_phone_dropped` (said by the sessions' thread, `iem_link`: its sweep,
//!   or a keepalive whose token no longer holds).

use super::*;
use idn_web::problems::{disk_level, loss_cause, problem};
use std::collections::{BTreeSet, VecDeque};

/// A source heard before and silent this long is lost (the router's own "fresh").
pub const LOST_AFTER: Duration = Duration::from_secs(2);
/// A source routed this long and never heard is lost (the router's "no source").
pub const NEVER_HEARD_AFTER: Duration = Duration::from_secs(5);
/// An X32 that hasn't answered this long since it was set (or lost) is unreachable.
pub const X32_GRACE: Duration = Duration::from_secs(3);
/// A sound card's error lasting this long is a lost card (a network device waits for its
/// rings a moment at the start); errors counted by the card count at once.
pub const CARD_GRACE: Duration = Duration::from_secs(3);
/// A lost card is back after this long without an error.
pub const CARD_CALM: Duration = Duration::from_secs(5);
/// The transmitter chosen as the desk's clock not followed this long is missing (the
/// clock looks at its source every 500 blocks: up to 2.9 s of 256-frame blocks at
/// 44.1 kHz).
pub const CLOCK_GRACE: Duration = Duration::from_secs(6);
/// Blocks a round (about 1 s) over their time that make the DSP overloaded.
pub const SLOW_PER_ROUND: u64 = 10;
/// While nothing records, the disk the next recording goes to is asked for its free space
/// this often (a recording's own every 2 s: it fills).
pub const NEXT_DISK_LOOK: Duration = Duration::from_secs(10);
/// Overloaded ends after this long without a late or slow block.
pub use idn_web::problems::CALM_AFTER;
/// The desk is on time again (`behind` told) after this long within its threshold.
pub const BEHIND_SETTLE: Duration = Duration::from_secs(1);

/// The clock's late wakes in the desk's log: a line at most this often, for all since the
/// one before.
pub const HELD_LOG_EVERY: Duration = Duration::from_secs(10);
/// The clock's late wakes are counted against `clock_held_max` over this long, and the
/// problem is over after this long without one.
pub const HELD_WINDOW: Duration = Duration::from_secs(60);

/// A soundcheck is read in time again after this long without a block that came late.
pub const SOUNDCHECK_CALM: Duration = Duration::from_secs(30);

/// One event: its name, level, text and fields.
pub type Ev = (&'static str, &'static str, String, Value);

/// A routed transmitter: the desk inputs it feeds (from 1), and how long ago its sound
/// last arrived (`None`: not yet).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceLook {
    pub inputs: Vec<usize>,
    pub heard_ago: Option<Duration>,
}

/// A channel on its backup input by failover.
#[derive(Debug, Clone, PartialEq)]
pub struct FailoverLook {
    pub name: String,
    pub input: usize,
    pub backup: usize,
}

/// The recording under way.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordLook {
    pub folder: String,
    pub path: String,
    pub error: Option<String>,
    /// The error's code ([`crate::record::Cause`]).
    pub code: Option<&'static str>,
    /// It ended at its error: else it goes on recording.
    pub ended: bool,
    /// Its disk's free space and size, bytes.
    pub free: Option<(u64, u64)>,
}

/// The recording playing in place of the inputs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SoundcheckLook {
    /// Its folder's name.
    pub recording: String,
    /// The blocks not read in time so far, silent.
    pub underruns: u64,
}

/// The X32 the settings name.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct X32Look {
    pub address: String,
    pub connected: bool,
    pub error: Option<String>,
}

/// One side of the desk's sound card (`input`, `output`) or its network-audio device
/// (`network`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CardLook {
    pub part: &'static str,
    pub device: String,
    pub error: Option<String>,
    /// Errors the card counted so far.
    pub errors: u64,
}

/// What one round looks at.
#[derive(Debug, Clone, Default)]
pub struct Look {
    pub sources: BTreeMap<String, SourceLook>,
    /// The sources on the network (`None`: not known, no Node).
    pub listed: Option<BTreeSet<String>>,
    /// By channel (from 1).
    pub failover: BTreeMap<usize, FailoverLook>,
    pub plugin_restarts: u64,
    /// What is wrong with a strip's plugins, by strip and plugin (its place, from 0;
    /// `None`: not one plugin, or not known): the state's `plugins.errors` entries.
    pub plugin_errors: BTreeMap<(String, Option<u64>), Value>,
    pub record: Option<RecordLook>,
    /// The folder a recording was refused in, its disk not there, and why.
    pub record_away: Option<(String, String)>,
    /// While nothing records, the folder the next recording goes in and its disk's free
    /// space and size, bytes.
    pub next_disk: Option<(String, Option<(u64, u64)>)>,
    pub soundcheck: Option<SoundcheckLook>,
    pub x32: Option<X32Look>,
    pub cards: Vec<CardLook>,
    /// The transmitter chosen as the desk's clock (`clock` "device"), and whether the
    /// clock follows it now.
    pub clock_device: Option<(String, bool)>,
    pub late_blocks: u64,
    pub slow_blocks: u64,
    pub block_ms: f64,
    pub period_ms: f64,
    /// How the desk fell behind real time, and its clock's frames run (§M.39).
    pub behind: BehindState,
    /// The latest block start behind since the round before, ms.
    pub behind_round_worst_ms: f64,
    pub samples_run: u64,
    /// How often the clock's thread was woken late, the latest since the round before, and
    /// how many a minute are no problem (the desk's `clock_held_max`).
    pub held: ClockHeldState,
    pub(in crate::engine) held_round_worst: HeldAt,
    pub held_max: u32,
}

/// The desk's time behind real time that was told, going on.
#[derive(Debug)]
struct BehindEpisode {
    since: Instant,
    /// The times behind counted before it began.
    count0: u64,
    /// The latest block start behind in it, ms.
    worst_ms: f64,
    /// Since when the desk has been within its threshold.
    quiet_since: Option<Instant>,
}

/// A soundcheck's files read too late, going on.
#[derive(Debug)]
struct SoundcheckLate {
    /// The silent blocks counted before it began.
    count0: u64,
    last_rise: Instant,
    problem: Value,
}

/// A card side as the watch keeps it.
#[derive(Debug, Default)]
struct CardSeen {
    errors: Option<u64>,
    bad_since: Option<Instant>,
    last_bad: Option<Instant>,
    down: Option<Value>,
}

/// What the watch keeps between rounds; its conditions are the state's `problems`.
#[derive(Debug, Default)]
pub struct Watcher {
    routed_since: BTreeMap<String, Instant>,
    lost: BTreeMap<String, Value>,
    failover: BTreeMap<usize, Value>,
    restarts: Option<u64>,
    plugin_errors: BTreeMap<(String, Option<u64>), Value>,
    record_error: Option<Value>,
    /// The recordings' disk: its level, the folder of recordings it was looked at for, and
    /// its problem.
    disk: &'static str,
    disk_root: String,
    disk_problem: Option<Value>,
    /// The soundcheck at the last look, and its files read too late.
    soundcheck: Option<SoundcheckLook>,
    soundcheck_late: Option<SoundcheckLate>,
    x32_since: Option<Instant>,
    x32_problem: Option<Value>,
    cards: BTreeMap<&'static str, CardSeen>,
    /// The transmitter chosen as the clock, not followed since.
    clock_since: Option<(String, Instant)>,
    /// The transmitter missing, and its problem.
    clock_problem: Option<(String, Value)>,
    late: Option<(u64, u64)>,
    overloaded: Option<(Instant, Value)>,
    calm_since: Option<Instant>,
    /// The times behind counted at the last look, and the time behind told as going on.
    behind_seen: Option<u64>,
    behind_episode: Option<BehindEpisode>,
    /// The clock's late wakes counted at the last look, those of the last minute by round,
    /// and the problem of too many.
    held_seen: u64,
    held_recent: VecDeque<(Instant, u64)>,
    held_problem: Option<Value>,
    /// Those not in the log yet, the latest of them, and the last line's time.
    held_unsaid: u64,
    held_unsaid_worst: HeldAt,
    held_said: Option<Instant>,
}

impl Watcher {
    /// One round: the events since the last.
    pub fn round(&mut self, l: &Look, now: Instant) -> Vec<Ev> {
        let mut out = Vec::new();
        self.sources(l, now, &mut out);
        self.failovers(l, &mut out);
        self.plugins(l, &mut out);
        self.recorder(l, &mut out);
        self.disk(l, &mut out);
        self.soundcheck(l, now, &mut out);
        self.x32(l, now, &mut out);
        self.cards(l, now, &mut out);
        self.clock(l, now, &mut out);
        // (Before the load: an overload found in the same round is the newer event.)
        self.behind(l, now, &mut out);
        self.held(l, now, &mut out);
        self.load(l, now, &mut out);
        out
    }

    /// The clock's thread woken late: more than `held_max` times in [`HELD_WINDOW`] is a
    /// problem, its numbers brought up to date at every look, until that long without one.
    fn held(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "clock_held";
        let new = l.held.count.saturating_sub(self.held_seen);
        self.held_seen = l.held.count;
        if new > 0 {
            self.held_recent.push_back((now, new));
            self.held_unsaid += new;
            if l.held_round_worst.ms > self.held_unsaid_worst.ms {
                self.held_unsaid_worst = l.held_round_worst;
            }
        }
        while self
            .held_recent
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) >= HELD_WINDOW)
        {
            self.held_recent.pop_front();
        }
        let times: u64 = self.held_recent.iter().map(|(_, n)| n).sum();
        let first = self.held_problem.is_none();
        if times == 0 && !first {
            self.held_problem = None;
            let text = "the desk's clock has been run on time for a minute".to_owned();
            let f = json!({"count": l.held.count, "over": true});
            out.push((NAME, "ok", text, f));
            return;
        }
        if first && times <= u64::from(l.held_max) {
            return;
        }
        let at = HeldAt {
            ms: l.held.last_ms,
            cpu: l.held.last_cpu,
        };
        let often = match times {
            1 => "once".to_owned(),
            n => format!("{n} times"),
        };
        let text = format!(
            "the desk's clock was not run in time {often} in the last minute, the last {}: \
             {HELD_BY}",
            held_words(at)
        );
        let f = json!({"times": times, "last_ms": l.held.last_ms, "last_cpu": l.held.last_cpu,
                       "worst_ms": l.held.worst_ms, "worst_cpu": l.held.worst_cpu,
                       "count": l.held.count, "max_per_minute": l.held_max});
        self.held_problem = Some(problem(NAME, "warning", &text, f.clone()));
        if first {
            out.push((NAME, "warning", text, f));
        }
    }

    /// The clock's late wakes not in the log yet, as a line for it: at most one in
    /// [`HELD_LOG_EVERY`].
    pub fn held_line(&mut self, now: Instant) -> Option<String> {
        let soon = |t: Instant| now.duration_since(t) < HELD_LOG_EVERY;
        if self.held_unsaid == 0 || self.held_said.is_some_and(soon) {
            return None;
        }
        self.held_said = Some(now);
        let times = std::mem::take(&mut self.held_unsaid);
        let at = std::mem::take(&mut self.held_unsaid_worst);
        let often = match times {
            1 => String::new(),
            n => format!(" ({n} times since the last such line, this the latest)"),
        };
        Some(format!(
            "the desk's clock was not run in time: {}{often}: {HELD_BY}",
            held_words(at)
        ))
    }

    /// The desk's falling behind real time (§M.39), told on a change only: `behind` with
    /// `now` true when it starts (a block past the threshold after being on time), and
    /// with `now` false once it has stayed within the threshold for [`BEHIND_SETTLE`]
    /// (a return shorter than that, and a time behind again meanwhile, belong to the one
    /// going on). Nothing between. Not a problem: nothing to be over.
    fn behind(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        let b = &l.behind;
        // (The first look: only what is going on then.)
        let seen = self.behind_seen.replace(b.count).unwrap_or(b.count);
        let active = b.now || b.count > seen;
        let Some(ep) = &mut self.behind_episode else {
            if !active {
                return;
            }
            self.behind_episode = Some(BehindEpisode {
                since: now,
                count0: seen.min(b.count.saturating_sub(1)),
                worst_ms: l.behind_round_worst_ms.max(b.last_ms),
                quiet_since: None,
            });
            let text = format!(
                "the desk fell behind real time: a block started {:.1} ms late (more than {:.1} ms)",
                b.last_ms, b.threshold_ms
            );
            out.push((
                "behind",
                "warning",
                text,
                json!({"now": true, "count": b.count, "last_ms": b.last_ms,
                       "worst_ms": b.worst_ms, "total_ms": b.total_ms,
                       "threshold_ms": b.threshold_ms, "samples_run": l.samples_run}),
            ));
            return;
        };
        ep.worst_ms = ep.worst_ms.max(l.behind_round_worst_ms);
        if active {
            ep.quiet_since = None;
            return;
        }
        let quiet = *ep.quiet_since.get_or_insert(now);
        if now.duration_since(quiet) < BEHIND_SETTLE {
            return;
        }
        let lasted_ms = quiet.duration_since(ep.since).as_secs_f64() * 1000.0;
        let (times, worst) = (b.count - ep.count0, ep.worst_ms);
        self.behind_episode = None;
        let text = format!(
            "the desk is on time again: it was behind real time for {lasted_ms:.0} ms, up to {worst:.1} ms late"
        );
        out.push((
            "behind",
            "ok",
            text,
            json!({"now": false, "count": b.count, "times": times, "lasted_ms": lasted_ms,
                   "episode_worst_ms": worst, "worst_ms": b.worst_ms,
                   "total_ms": b.total_ms, "threshold_ms": b.threshold_ms,
                   "samples_run": l.samples_run}),
        ));
    }

    /// The transmitter chosen as the desk's clock: missing once not followed for
    /// [`CLOCK_GRACE`], over when followed (or no longer chosen: another clock, or another
    /// transmitter, which has its own grace).
    fn clock(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        let chosen = l.clock_device.as_ref().map(|(name, _)| name);
        // The one missing no longer chosen: over for it.
        if self
            .clock_problem
            .as_ref()
            .is_some_and(|(was, _)| chosen != Some(was))
            && let Some((was, _)) = self.clock_problem.take()
        {
            out.push((
                "clock_device_missing",
                "ok",
                format!("the desk's clock no longer waits for {was}: another clock chosen"),
                json!({"device": was, "over": true}),
            ));
        }
        if self
            .clock_since
            .as_ref()
            .is_some_and(|(n, _)| chosen != Some(n))
        {
            self.clock_since = None;
        }
        let Some((name, followed)) = &l.clock_device else {
            return;
        };
        if *followed {
            self.clock_since = None;
            if self.clock_problem.take().is_some() {
                out.push((
                    "clock_device_missing",
                    "ok",
                    format!("the desk's clock follows {name} again"),
                    json!({"device": name, "over": true}),
                ));
            }
            return;
        }
        let since = self
            .clock_since
            .get_or_insert_with(|| (name.clone(), now))
            .1;
        if self.clock_problem.is_some() || now.duration_since(since) < CLOCK_GRACE {
            return;
        }
        let text = format!(
            "the desk's clock can't follow {name}: the desk doesn't receive it (route it to \
             the desk) or it stopped; on its automatic choice meanwhile"
        );
        let f = json!({"device": name});
        self.clock_problem = Some((
            name.clone(),
            problem("clock_device_missing", "warning", &text, f.clone()),
        ));
        out.push(("clock_device_missing", "warning", text, f));
    }

    fn sources(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        self.routed_since.retain(|tx, _| l.sources.contains_key(tx));
        // A route taken away: not a recovery, only forgotten.
        self.lost.retain(|tx, _| l.sources.contains_key(tx));
        for (tx, s) in &l.sources {
            let since = *self.routed_since.entry(tx.clone()).or_insert(now);
            let down = match s.heard_ago {
                Some(a) => a >= LOST_AFTER,
                None => now.duration_since(since) >= NEVER_HEARD_AFTER,
            };
            let short = crate::switchers::short_name(tx);
            match (down, self.lost.contains_key(tx)) {
                (true, false) => {
                    // (Only a source by name is listed; one routed by address isn't.)
                    let unlisted = tx.contains('(')
                        && l.listed
                            .as_ref()
                            .is_some_and(|n| !n.iter().any(|x| x.eq_ignore_ascii_case(tx)));
                    let reason = if unlisted {
                        "not found on the network".to_owned()
                    } else {
                        match s.heard_ago {
                            Some(a) => format!("no answer for {} s", a.as_secs()),
                            None => "no answer since it was routed".to_owned(),
                        }
                    };
                    let cause = loss_cause(&reason);
                    let f = json!({"source": tx, "label": short, "inputs": s.inputs,
                                   "reason": reason, "cause": cause});
                    let text = format!("{short} lost: {reason}");
                    self.lost
                        .insert(tx.clone(), problem("lost", "warning", &text, f.clone()));
                    out.push(("lost", "warning", text, f));
                }
                (false, true) => {
                    self.lost.remove(tx);
                    out.push((
                        "recovered",
                        "ok",
                        format!("{short} is back"),
                        json!({"source": tx, "label": short, "inputs": s.inputs}),
                    ));
                }
                _ => {}
            }
        }
    }

    fn failovers(&mut self, l: &Look, out: &mut Vec<Ev>) {
        for (n, f) in &l.failover {
            if self.failover.contains_key(n) {
                continue;
            }
            let text = format!(
                "{}: its backup input {} took over (nothing on input {})",
                f.name, f.backup, f.input
            );
            let fields =
                json!({"channel": n, "name": f.name, "input": f.input, "backup": f.backup});
            self.failover
                .insert(*n, problem("failover", "warning", &text, fields.clone()));
            out.push(("failover", "warning", text, fields));
        }
        let back: Vec<usize> = self
            .failover
            .keys()
            .filter(|n| !l.failover.contains_key(n))
            .copied()
            .collect();
        for n in back {
            if let Some(p) = self.failover.remove(&n) {
                out.push((
                    "failover",
                    "ok",
                    format!("{}: back on input {}", s(&p, "name"), p["input"]),
                    json!({"channel": n, "name": p["name"], "input": p["input"],
                           "backup": p["backup"], "over": true}),
                ));
            }
        }
    }

    fn plugins(&mut self, l: &Look, out: &mut Vec<Ev>) {
        if let Some(r) = self.restarts
            && l.plugin_restarts > r
        {
            out.push((
                "plugin_failed",
                "error",
                format!(
                    "the plugin host stopped: started again (restart {})",
                    l.plugin_restarts
                ),
                json!({"strip": "host", "restarts": l.plugin_restarts,
                       "scope": plugins::Scope::Strip.as_str()}),
            ));
        }
        self.restarts = Some(l.plugin_restarts);
        for (at, e) in &l.plugin_errors {
            let before = self.plugin_errors.get(at);
            if before.is_none_or(|b| b["error"] != e["error"] || b["key"] != e["key"]) {
                let text = format!("{}: {}", at.0, s(e, "error"));
                out.push(("plugin_failed", "warning", text, e.clone()));
            }
        }
        for (at, e) in &self.plugin_errors {
            if l.plugin_errors.contains_key(at) {
                continue;
            }
            let strip = &at.0;
            let text = if l.plugin_errors.keys().any(|(other, _)| other == strip) {
                format!("{strip}: this is over: {}", s(e, "error"))
            } else {
                format!("{strip}: its plugins run again")
            };
            let mut f = e.clone();
            if let Some(o) = f.as_object_mut() {
                o.remove("error");
                o.insert("over".into(), json!(true));
            }
            out.push(("plugin_failed", "ok", text, f));
        }
        self.plugin_errors = l.plugin_errors.clone();
    }

    fn recorder(&mut self, l: &Look, out: &mut Vec<Ev>) {
        let Some(r) = &l.record else {
            // Stopped: what it had is over with it. Refused, its folder's disk not there:
            // until it is back.
            let Some((path, e)) = &l.record_away else {
                self.record_error = None;
                return;
            };
            let code = crate::record::Cause::DiskGone.as_str();
            let f = json!({"folder": "", "path": path, "error": e, "code": code});
            let text = format!("nothing can be recorded: {e}");
            let p = problem("recorder_failed", "error", &text, f.clone());
            if self
                .record_error
                .as_ref()
                .is_none_or(|o| o["error"] != *e || o["path"] != *path)
            {
                self.record_error = Some(p);
                out.push(("recorder_failed", "error", text, f));
            }
            return;
        };
        match &r.error {
            Some(e) => {
                // (One it goes on after isn't said to have stopped it: an operator told
                // so stopped a recording that was going on.)
                let (level, text) = if r.ended {
                    let text = format!("the recording {} stopped: {e}", r.folder);
                    ("error", text)
                } else {
                    let folder = &r.folder;
                    let text =
                        format!("part of the recording {folder} may not be on the disk: {e}");
                    ("warning", text)
                };
                if self
                    .record_error
                    .as_ref()
                    .is_none_or(|p| p["error"] != *e || p["level"] != level)
                {
                    let f = json!({"folder": r.folder, "path": r.path, "error": e,
                                   "code": r.code});
                    self.record_error = Some(problem("recorder_failed", level, &text, f.clone()));
                    out.push(("recorder_failed", level, text, f));
                }
            }
            None => self.record_error = None,
        }
    }

    /// The disk of the recording under way, or of the folder the next one goes in: an event
    /// at each change of its level, and while it is low a problem with what is free now.
    fn disk(&mut self, l: &Look, out: &mut Vec<Ev>) {
        let (folder, path, root, whose, seen) = match (&l.record, &l.next_disk) {
            (Some(r), _) => {
                let root = std::path::Path::new(&r.path).parent();
                let root = root.map(|p| p.to_string_lossy().into_owned());
                (
                    r.folder.as_str(),
                    &r.path,
                    root.unwrap_or_default(),
                    "the recording's",
                    r.free,
                )
            }
            (None, Some((dir, free))) => ("", dir, dir.clone(), "the recordings'", *free),
            (None, None) => {
                self.disk = "";
                self.disk_root.clear();
                self.disk_problem = None;
                return;
            }
        };
        // (A share may say 0 of 0: it doesn't say.)
        let Some((free, total)) = seen.filter(|(_, total)| *total > 0) else {
            return;
        };
        // (Another folder than at the last look may be another disk: its level its own.)
        let was = if self.disk_root == root {
            self.disk
        } else {
            ""
        };
        self.disk_root = root;
        let level = disk_level(free, total, was);
        let changed = std::mem::replace(&mut self.disk, level) != level;
        let gb = (free as f64 / 1e8).round() / 10.0;
        let mut f = json!({"folder": folder, "path": path, "free_gb": gb, "free_bytes": free});
        if level.is_empty() {
            self.disk_problem = None;
            if changed {
                f["over"] = json!(true);
                let text = format!("{whose} disk has room again ({gb} GB left)");
                out.push(("disk_low", "ok", text, f));
            }
            return;
        }
        let text = format!("{whose} disk is almost full ({gb} GB left)");
        // (At every look: it kept what was free when the level changed.)
        self.disk_problem = Some(problem("disk_low", level, &text, f.clone()));
        if changed {
            out.push(("disk_low", level, text, f));
        }
    }

    /// The soundcheck's blocks not read in time: a problem from the first, its numbers
    /// brought up to date at every look, until [`SOUNDCHECK_CALM`] without another or the
    /// soundcheck's stop. (They were only counted: holes were heard with no reason shown.)
    fn soundcheck(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "soundcheck_late";
        let was = std::mem::replace(&mut self.soundcheck, l.soundcheck.clone());
        // (A count gone down: the same recording loaded again.)
        let same = match (&was, &l.soundcheck) {
            (Some(a), Some(b)) => a.recording == b.recording && b.underruns >= a.underruns,
            _ => false,
        };
        if !same
            && let Some(late) = self.soundcheck_late.take()
            && let Some(w) = &was
        {
            let text = format!(
                "the playback of {} stopped: {} in all",
                w.recording,
                silent(w.underruns)
            );
            out.push((NAME, "ok", text, late_fields(w, late.count0, true)));
        }
        let Some(sc) = &l.soundcheck else {
            return;
        };
        let before = was.filter(|_| same).map_or(0, |w| w.underruns);
        let rose = sc.underruns > before;
        let (count0, last_rise) = match &self.soundcheck_late {
            Some(late) => (late.count0, if rose { now } else { late.last_rise }),
            None if rose => (before, now),
            None => return,
        };
        if now.duration_since(last_rise) >= SOUNDCHECK_CALM {
            self.soundcheck_late = None;
            let text = format!(
                "the files of {} are read in time again: {} in all",
                sc.recording,
                silent(sc.underruns)
            );
            out.push((NAME, "ok", text, late_fields(sc, count0, true)));
            return;
        }
        let f = late_fields(sc, count0, false);
        let text = format!(
            "the files of {} could not be read in time for its playback (a slow or busy disk, or a busy machine): {}",
            sc.recording,
            silent(sc.underruns - count0)
        );
        let first = self.soundcheck_late.is_none();
        self.soundcheck_late = Some(SoundcheckLate {
            count0,
            last_rise,
            problem: problem(NAME, "warning", &text, f.clone()),
        });
        if first {
            out.push((NAME, "warning", text, f));
        }
    }

    fn x32(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        let Some(x) = &l.x32 else {
            // No X32 set: nothing to reach.
            self.x32_since = None;
            self.x32_problem = None;
            return;
        };
        if x.connected {
            self.x32_since = None;
            if self.x32_problem.take().is_some() {
                out.push((
                    "x32_unreachable",
                    "ok",
                    format!("the X32 at {} answers again", x.address),
                    json!({"address": x.address, "over": true}),
                ));
            }
            return;
        }
        let since = *self.x32_since.get_or_insert(now);
        if self.x32_problem.is_some()
            || (x.error.is_none() && now.duration_since(since) < X32_GRACE)
        {
            return;
        }
        let text = match &x.error {
            Some(e) => format!("the X32 doesn't answer: {e}"),
            None => format!("the X32 at {} doesn't answer", x.address),
        };
        let f = json!({"address": x.address, "error": x.error});
        self.x32_problem = Some(problem("x32_unreachable", "warning", &text, f.clone()));
        out.push(("x32_unreachable", "warning", text, f));
    }

    fn cards(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        let parts: BTreeSet<&str> = l.cards.iter().map(|c| c.part).collect();
        self.cards.retain(|p, _| parts.contains(p));
        for c in &l.cards {
            let seen = self.cards.entry(c.part).or_default();
            let counted = seen.errors.is_some_and(|e| c.errors > e);
            seen.errors = Some(c.errors);
            let erred = match &c.error {
                Some(_) => {
                    let since = *seen.bad_since.get_or_insert(now);
                    now.duration_since(since) >= CARD_GRACE
                }
                None => {
                    seen.bad_since = None;
                    false
                }
            };
            let bad = counted || c.error.is_some();
            if bad {
                seen.last_bad = Some(now);
            }
            if (counted || erred) && seen.down.is_none() {
                let why = c
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("{} errors", c.errors));
                let text = format!("the sound card's {} ({}): {why}", c.part, c.device);
                let f = json!({"part": c.part, "device": c.device, "error": why,
                               "errors": c.errors});
                seen.down = Some(problem("card_lost", "error", &text, f.clone()));
                out.push(("card_lost", "error", text, f));
            } else if !bad
                && seen.down.is_some()
                && seen
                    .last_bad
                    .is_none_or(|t| now.duration_since(t) >= CARD_CALM)
            {
                seen.down = None;
                out.push((
                    "card_lost",
                    "ok",
                    format!("the sound card's {} ({}) works again", c.part, c.device),
                    json!({"part": c.part, "device": c.device, "over": true}),
                ));
            }
        }
    }

    /// Blocks skipped (the clock fell behind) or [`SLOW_PER_ROUND`] taking longer than
    /// their time start an overload; [`CALM_AFTER`] without either ends it.
    fn load(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        let grew = self.late.is_some_and(|(late, slow)| {
            l.late_blocks > late || l.slow_blocks.saturating_sub(slow) >= SLOW_PER_ROUND
        });
        self.late = Some((l.late_blocks, l.slow_blocks));
        let load_pct = if l.period_ms > 0.0 {
            (l.block_ms / l.period_ms * 100.0).round()
        } else {
            0.0
        };
        let f = json!({"part": "dsp", "block_ms": l.block_ms, "period_ms": l.period_ms,
                       "dsp_load_pct": load_pct, "late_blocks": l.late_blocks,
                       "slow_blocks": l.slow_blocks});
        match (grew, self.overloaded.is_some()) {
            (true, false) => {
                let text = format!(
                    "the desk can't keep up: blocks late (one takes {:.2} ms of its {:.2})",
                    l.block_ms, l.period_ms
                );
                self.overloaded = Some((now, problem("overloaded", "warning", &text, f.clone())));
                self.calm_since = None;
                out.push(("overloaded", "warning", text, f));
            }
            (true, true) => self.calm_since = None,
            (false, true) => {
                let calm = *self.calm_since.get_or_insert(now);
                if now.duration_since(calm) >= CALM_AFTER {
                    self.overloaded = None;
                    self.calm_since = None;
                    out.push((
                        "overloaded",
                        "ok",
                        "the desk keeps up again".to_owned(),
                        json!({"part": "dsp", "over": true}),
                    ));
                }
            }
            (false, false) => {}
        }
    }

    /// What is wrong now.
    pub fn problems(&self) -> Vec<Value> {
        let mut out: Vec<Value> = self.lost.values().cloned().collect();
        out.extend(self.failover.values().cloned());
        out.extend(self.plugin_errors.iter().map(|((strip, _), e)| {
            let text = format!("{strip}: {}", s(e, "error"));
            problem("plugin_failed", "warning", &text, e.clone())
        }));
        out.extend(self.record_error.iter().cloned());
        out.extend(self.disk_problem.iter().cloned());
        out.extend(self.soundcheck_late.iter().map(|s| s.problem.clone()));
        out.extend(self.x32_problem.iter().cloned());
        out.extend(self.cards.values().filter_map(|c| c.down.clone()));
        out.extend(self.clock_problem.iter().map(|(_, p)| p.clone()));
        out.extend(self.held_problem.iter().cloned());
        if let Some((since, p)) = &self.overloaded {
            let mut p = p.clone();
            p["for_s"] = json!(since.elapsed().as_secs());
            out.push(p);
        }
        out
    }
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// What holds a clock's CPU, for the person who looks for it.
const HELD_BY: &str = "another program's real-time thread, or the machine itself, had its CPU";

/// A late wake, in words.
fn held_words(at: HeldAt) -> String {
    match at.cpu {
        Some(cpu) => format!("{:.1} ms late, on CPU {cpu}", at.ms),
        None => format!("{:.1} ms late", at.ms),
    }
}

/// So many blocks silent, in words.
fn silent(blocks: u64) -> String {
    match blocks {
        1 => "1 block was silent".to_owned(),
        n => format!("{n} blocks were silent"),
    }
}

/// The fields of `soundcheck_late`: `count0` blocks were silent before it began.
fn late_fields(sc: &SoundcheckLook, count0: u64, over: bool) -> Value {
    let mut f = json!({"recording": sc.recording, "underruns": sc.underruns,
                       "new": sc.underruns - count0});
    if over {
        f["over"] = json!(true);
    }
    f
}

/// The free space and size of the disk the recordings' folder `dir` is on, or, while there
/// is no such folder yet, would be made on. Asked on a thread of its own, never waited for.
fn space_for(dir: &std::path::Path) -> Option<(u64, u64)> {
    dir.ancestors()
        .filter(|p| !p.as_os_str().is_empty())
        .find_map(|p| idn_open_protocol::diag::free_space_seen(p, NEXT_DISK_LOOK))
}

/// The desk as one round looks at it.
pub(super) fn look(sh: &Shared) -> Look {
    let mut l = Look::default();
    // Routed transmitters, and when each was last heard.
    if let Some(rx) = sh.receiver.lock_ok().clone() {
        let routes = rx.routes();
        for (r, heard) in routes.iter().zip(heard_at(sh, &routes)) {
            let e = l.sources.entry(r.tx.clone()).or_default();
            e.inputs.push(r.ch as usize + 1);
            e.heard_ago = heard.map(|t| t.elapsed());
        }
    }
    l.listed = sh.listed.lock_ok().clone();
    let x32_address = {
        // (Only which inputs play is asked of the desk, into a list made before; the rest
        // with it let go.)
        let n = sh.said.shape().0;
        let mut on_b: Vec<bool> = Vec::with_capacity(n);
        let s = {
            let d = sh.desk.lock_ok();
            on_b.extend((0..n).map(|i| d.uses_b(i)));
            d.settings_arc()
        };
        for (i, c) in s.channels.iter().enumerate() {
            if on_b[i] && !c.use_b {
                l.failover.insert(
                    i + 1,
                    FailoverLook {
                        name: if c.name.is_empty() {
                            format!("Ch {}", i + 1)
                        } else {
                            c.name.clone()
                        },
                        input: c.source.unwrap_or(i + 1),
                        backup: c.input_b,
                    },
                );
            }
        }
        s.x32.address.trim().to_owned()
    };
    // (The X32's slot with the desk let go.)
    if !x32_address.is_empty() {
        let slot = sh.x32.lock_ok();
        l.x32 = Some(X32Look {
            address: x32_address,
            connected: slot.client.as_ref().is_some_and(|x| x.connected()),
            error: slot.error(),
        });
    }
    l.plugin_restarts = *sh.plugins.restarts.lock_ok();
    for e in sh.plugins.errors() {
        l.plugin_errors
            .insert((s(&e, "strip").to_owned(), e["index"].as_u64()), e);
    }
    // (Its two names and its error alone: its whole status copies every marker with the
    // recorder held, which the clock takes every block.)
    l.record = sh.recorder.lock_ok().as_ref().map(|r| {
        // (Before the error: ended is never said of an error not read yet.)
        let ended = !r.writing();
        let failure = r.failure();
        RecordLook {
            folder: r
                .dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: r.dir.to_string_lossy().into_owned(),
            ended,
            code: failure.as_ref().map(|f| f.code.as_str()),
            error: failure.map(|f| f.text),
            free: None,
        }
    });
    // (The disk asked with the recorder let go.)
    if let Some(r) = &mut l.record {
        r.free = idn_open_protocol::diag::free_space_seen(
            std::path::Path::new(&r.path),
            std::time::Duration::from_secs(2),
        );
    }
    if l.record.is_none() {
        l.record_away = sh
            .places
            .away(&recording::recordings_dir(sh))
            .map(|(dir, e)| (dir.to_string_lossy().into_owned(), e));
        // (Not a disk that isn't there; an offline desk records nothing.)
        if l.record_away.is_none() && !sh.cfg.offline {
            let dir = recording::recordings_dir(sh);
            l.next_disk = Some((dir.to_string_lossy().into_owned(), space_for(&dir)));
        }
    }
    // (Its name and one number: the clock takes it every block.)
    l.soundcheck = sh.soundcheck.lock_ok().as_ref().map(|sc| SoundcheckLook {
        recording: sc.name.clone(),
        underruns: sc.underruns(),
    });
    let cards = sh.cards_status.lock_ok().clone();
    if let Some(st) = cards.map(|c| c.lock_ok().clone()) {
        for (part, count) in [("input", "errors"), ("output", "device_errors")] {
            let c = &st[part];
            if c.is_object() {
                l.cards.push(CardLook {
                    part,
                    device: c["device"].as_str().unwrap_or("default").to_owned(),
                    error: c["error"].as_str().map(str::to_owned),
                    errors: c[count].as_u64().unwrap_or(0),
                });
            }
        }
    }
    if let (Some(cfg), Some(n)) = (&sh.cfg.network_audio, *sh.net_audio.lock_ok()) {
        let j = n.json(cfg);
        let state = s(&j, "state");
        l.cards.push(CardLook {
            part: "network",
            device: s(&j, "device").to_owned(),
            error: (state != "running").then(|| state.to_owned()),
            errors: 0,
        });
    }
    // The transmitter chosen as the clock, and whether the clock follows it.
    let st = sh.said.settings();
    l.held_max = st.clock_held_max;
    if st.clock == "device" && !st.clock_device.is_empty() {
        // A clock that isn't running (stuck, or waiting to be started again after a
        // panic) follows nothing, whatever it said last.
        let followed =
            sh.clock_source.lock_ok().0 == "device" && sh.clock_beat.alive(Duration::from_secs(1));
        l.clock_device = Some((st.clock_device.clone(), followed));
    }
    l.late_blocks = sh.late.load(Ordering::Relaxed);
    l.slow_blocks = sh.slow_blocks.load(Ordering::Relaxed);
    l.block_ms = sh.block_us.load(Ordering::Relaxed) as f64 / 1000.0;
    l.period_ms = sh.said.block() as f64 * 1000.0 / f64::from(sh.rate);
    l.behind = sh.behind.state(sh.rate);
    l.behind_round_worst_ms = sh.behind.take_round_worst_ms();
    l.samples_run = sh.behind.samples_run();
    l.held = sh.held.state();
    l.held_round_worst = sh.held.take_round_worst();
    l
}

/// One round of the watch: the desk looked at, each change an event (to the push
/// channels and the site's log); the outputs' origin brought up to date.
pub(super) fn watch(sh: &Shared) {
    let l = look(sh);
    let now = Instant::now();
    let (evs, held) = {
        let mut w = sh.watcher.lock_ok();
        (w.round(&l, now), w.held_line(now))
    };
    // (From here, not from the clock: it only counts.)
    if let Some(line) = held {
        idn_open_protocol::log::log(&format!("mixer: {line}"));
    }
    // (No `desk` field: it would be every event's subject in the log's deduplication;
    // the Node says which program.)
    for (name, level, text, f) in evs {
        // (In the desk's own log too: holes in a playback are looked into there. The clock,
        // which counts them, says nothing.)
        if name == "soundcheck_late" {
            idn_open_protocol::log::log(&format!("mixer: {text}"));
        }
        sh.events.emit(name, level, &text, f);
    }
    tell_origin(sh);
    super::endpoints::reconcile(sh);
}

/// The desk's outputs' origin (idn-routing.md §A.16): a desk, its name, each output's
/// bus or channel; said again when a name changes.
pub(super) fn tell_origin(sh: &Shared) {
    let (s, outputs) = (sh.said.settings(), sh.said.io().1);
    let labels: Vec<String> = (0..outputs).map(|o| s.output_label(o)).collect();
    let mut sent = sh.origin.lock_ok();
    if *sent == labels {
        return;
    }
    sh.out
        .set_audio_origin(&idn_open_protocol::node::routing::AudioOrigin {
            kind: "desk".into(),
            device: sh.cfg.name.clone(),
            channels: labels.clone(),
        });
    *sent = labels;
}

impl Console {
    /// The desk's typed events (§M.27): for a host's own push channel or log.
    pub fn failure_events(&self) -> &Arc<idn_web::problems::Events> {
        &self.shared.events
    }

    /// What is wrong now (§M.27): the state's `problems`.
    pub fn problems(&self) -> Vec<Value> {
        let mut out = self.shared.watcher.lock_ok().problems();
        // (One that couldn't be read isn't saved over: the same problem, told as that.)
        let unread = self.shared.unread.lock_ok().clone();
        let mut files = unread.clone();
        files.extend(self.shared.unsaved.lock_ok().clone());
        out.extend(files.iter().map(|(file, e)| {
            // (`e` of an unread one says when it comes back.)
            let text = match unread.get(file) {
                Some(why) => format!("{file} couldn't be read, so it isn't written: {why}"),
                None => format!("{file} couldn't be saved: {e}"),
            };
            let f = json!({"file": file, "error": e});
            problem("state_not_saved", "error", &text, f)
        }));
        out.extend(self.shared.files.aside().iter().map(|(file, kept)| {
            let text = format!(
                "{file} was damaged, or has a part this version can't read: that was left out \
                 as the desk started, and the file kept as {kept}"
            );
            problem(
                "state_set_aside",
                "warning",
                &text,
                json!({"file": file, "kept": kept}),
            )
        }));
        out.extend(moves::unwritten(&self.shared).into_iter().map(|(name, e)| {
            let text = format!("the mix moves made by hand on {name} aren't written yet: {e}");
            let f = json!({"recording": name, "error": e});
            problem("moves_failed", "warning", &text, f)
        }));
        out
    }

    /// One round of the failure watch now (it runs each second by itself).
    pub fn watch_problems(&self) {
        watch(&self.shared);
    }
}

#[cfg(test)]
mod tests;
