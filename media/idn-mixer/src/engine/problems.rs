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
//! - A strip's plugins: `plugins_late` (not done with several blocks in time, which played
//!   without them, with the plugin of the strip that takes the most time; `over` after
//!   [`CALM_AFTER`] without). Only counted while nothing goes through the desk, as `behind`.
//! - The multitrack recorder: `recorder_failed` (it stopped at an error, or a recording was
//!   refused as its folder's disk isn't there), `disk_low` (its disk, or while
//!   nothing records the next one's; `over` with room again).
//!   `recorder_late` (its disk can't keep up: blocks of it were lost, or it is more than
//!   the desk's `record_late_s` behind; `over` after `record_late_clear_s` without).
//! - The virtual soundcheck: `soundcheck_late` (its files not read in time, so blocks of it
//!   were silent; `over`).
//! - The X32's control link: `x32_unreachable` (`over` once it answers).
//! - The desk's sound card (or network-audio device): `card_lost` (`over`).
//! - The DSP: `overloaded` (blocks skipped, or taking longer than their time; `over`), with
//!   the desk's own reason (`why`: [`LateBy`]) and, beside it, the plugins that take the most
//!   time ([`COSTLIEST`]): they run in a program of their own, which a block waits for no
//!   longer than a quarter of its time (0.5 ms at most). Nothing is switched off for it. Only counted while nothing goes
//!   through the desk, as `behind`.
//! - The desk's own files: `state_not_saved` (a problem only): one couldn't be written,
//!   until it is saved. `state_set_aside` (a problem only): one was damaged as the desk
//!   started, and kept beside the new one; until its next start. `state_unread` (an event
//!   only, beside `state_not_saved`): its settings or switcher inputs can't be read, until
//!   they are (`over`, with what was changed meanwhile and stays: `kept`).
//! - The clock: `behind` (blocks started past the desk's `behind_ms`; once a second at
//!   most, no `over`). Only counted while nothing goes through the desk
//!   ([`ThroughLook::nothing`]).
//! - The clock: `clock_held` (its thread woken more than a block late more often than the
//!   desk's `clock_held_max` a minute; `over` after a minute without). Each such wake is in
//!   the desk's own log, gathered ([`HELD_LOG_EVERY`]); no problem either while nothing
//!   goes through the desk.
//! - The sources' clocks: `source_clock_wrong` (a source says it is on this machine's
//!   clock and its numbers can't be right, so it is played by when its sound arrives;
//!   `over` once it is believed again) and, in place of those, `clock_here_wrong` (all of
//!   them are off by the same: it is this machine's clock; `over`).
//! - IEM phones: `iem_phone_dropped` (said by the sessions' thread, `iem_link`: its sweep,
//!   or a keepalive whose token no longer holds).
//! - The clock: `realtime_refused` (the system refused its thread real-time priority; the
//!   desk runs all the same; `over` once it is given). Not one given up by a desk that
//!   can't keep up.
//! - The clock: `clock_restarted` (its thread stopped on an error and was started again: an
//!   event each time, `times` since the look before; a problem until the desk's
//!   `clock_restarted_keep_s` after the last one, then `over`).
//! - A source's sound: `sound_missing` (samples not there when they were to play, while the
//!   source was sending; `over` after the desk's `sound_missing_clear_s` without). Where
//!   the desk's `net_wait` is set to less than the source needs, it says so, with both
//!   figures. Not a source that stops: that is `lost`.

use super::*;
use idn_audio::timed_desk::{NetState, here_is_off};
use idn_common::fine_wait::Timer;
use idn_sound::delay::NetWait;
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
/// Blocks a round (about 1 s) over their time that make the DSP overloaded.
pub const SLOW_PER_ROUND: u64 = 10;
/// Blocks a strip's plugins weren't done with in time, no [`CALM_AFTER`] without one between
/// them, that make them late: one alone is no problem yet.
pub const STRIP_LATE_BLOCKS: u64 = 3;
/// Plugins named with `overloaded` at most: those with the largest mean time a block.
const COSTLIEST: usize = 3;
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
    /// The blocks lost so far, the disk too slow for them.
    pub dropped: u64,
    /// How far its writer is behind the desk's clock, seconds, and how much can wait.
    pub lag_s: f64,
    pub buffer_s: f64,
}

/// A recording that ended, kept for the watch by whoever took it out ([`note_ended`]).
#[derive(Debug, Clone)]
pub(super) struct EndedRecording {
    folder: String,
    path: String,
    /// Its own count.
    dropped: Arc<AtomicU64>,
    buffer_s: f64,
}

/// So many of them are kept: more than end from one look to the next.
const ENDED_KEPT: usize = 4;

/// The recording `r`, just taken out, kept for the watch: it says at the next look with what
/// numbers it ended. (Those of its own last look were up to a second old, or as old as the
/// disk it waited for had hung.) To be called with the desk's recorder still held, so a look
/// finds it in one of the two.
pub(super) fn note_ended(sh: &Shared, r: &crate::record::Recorder) {
    let mut ended = sh.ended.lock_ok();
    if ended.len() >= ENDED_KEPT {
        ended.pop_front();
    }
    ended.push_back(EndedRecording {
        folder: folder_of(&r.dir),
        path: r.dir.to_string_lossy().into_owned(),
        dropped: r.dropped_count(),
        buffer_s: r.waits().shown().0,
    });
}

/// A recording's folder's name.
fn folder_of(dir: &std::path::Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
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

/// What goes through the desk.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ThroughLook {
    /// Every input exactly silent for 10 s ([`Desk::inputs_silent`]).
    pub silent_inputs: bool,
    /// All it puts out exactly silent for 10 s ([`Desk::outputs_silent`]).
    pub silent_outputs: bool,
    /// A recording is there, starts or is being finished.
    pub recording: bool,
    /// An export runs.
    pub export: bool,
}

impl ThroughLook {
    /// Whether nothing goes through the desk, so that nothing heard or kept suffers when its
    /// clock is late. All of these:
    ///
    /// - every input (a card's, a routed source's, a host's, the track player's, a
    ///   soundcheck's) has been exactly silent for 10 s;
    /// - all the desk puts out has been exactly silent for 10 s: its outputs, and so its
    ///   endpoints, every bus, and the IEM flow's channels (a plugin that sounds by itself, a
    ///   tail or the round-trip test's click is sound);
    /// - no recording is there, starts or is being finished;
    /// - no export runs.
    ///
    /// Who listens doesn't matter: a card, a receiver or a tap gets silence.
    pub fn nothing(&self) -> bool {
        self.silent_inputs && self.silent_outputs && !self.recording && !self.export
    }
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
    /// The recordings that ended last, the newest last, with their final numbers.
    pub ended: Vec<RecordLook>,
    /// How far behind a recording may be before that is a problem, seconds, and how long its
    /// disk must keep up before that is over (the desk's `record_late_s`,
    /// `record_late_clear_s`).
    pub record_late_s: f64,
    pub record_late_clear: Duration,
    /// The folder a recording was refused in, its disk not there, and why.
    pub record_away: Option<(String, String)>,
    /// While nothing records, the folder the next recording goes in and its disk's free
    /// space and size, bytes.
    pub next_disk: Option<(String, Option<(u64, u64)>)>,
    pub soundcheck: Option<SoundcheckLook>,
    pub x32: Option<X32Look>,
    pub cards: Vec<CardLook>,
    /// The sources, and how their clocks are.
    pub by_time: Vec<NetState>,
    pub late_blocks: u64,
    pub slow_blocks: u64,
    /// Those over their time, by why.
    pub(in crate::engine) slow_by: SlowCounts,
    pub block_ms: f64,
    pub period_ms: f64,
    /// The plugins that take the most time a block, the largest first.
    pub(in crate::engine) costliest: Vec<plugins::PluginTime>,
    /// The strips with plugins, by name.
    pub(in crate::engine) strips: BTreeMap<String, StripLook>,
    /// How the desk fell behind real time, and its clock's frames run (§M.39).
    pub behind: BehindState,
    /// The latest block start behind since the round before, ms.
    pub behind_round_worst_ms: f64,
    /// The blocks behind since the round before, and by how much the desk fell behind, ms:
    /// the latest start of each time behind, added up, of one going on what it grew by.
    pub behind_round_fell: (u64, f64),
    pub samples_run: u64,
    pub through: ThroughLook,
    /// How often the clock's thread was woken late, the latest since the round before, and
    /// how many a minute are no problem (the desk's `clock_held_max`).
    pub held: ClockHeldState,
    pub(in crate::engine) held_round_worst: HeldAt,
    pub held_max: u32,
    /// How fine that thread's timed wait is (`None`: it hasn't run yet).
    pub timer: Option<Timer>,
    /// The system refuses the clock's thread real-time priority.
    pub realtime_refused: bool,
    /// How often the clock was started again after an error, and how long the last one
    /// stays a problem.
    pub clock_restarts: u32,
    pub clock_restarted_keep: Duration,
    /// Each source's sound that was missing, by source; and how long that stays a problem.
    pub missing: BTreeMap<String, MissingLook>,
    pub sound_missing_clear: Duration,
}

/// A strip's plugins.
#[derive(Debug, Clone, Default, PartialEq)]
pub(in crate::engine) struct StripLook {
    /// The blocks they weren't done with in time, since the desk started.
    pub late: u64,
    /// The one with the largest mean time (`None`: not told).
    pub costliest: Option<plugins::PluginTime>,
}

/// A strip's late plugins as the watch keeps them.
#[derive(Debug, Default)]
struct StripSeen {
    /// The late blocks counted at the last look.
    count: u64,
    /// Those one after another, no calm between them, and when the last came.
    new: u64,
    last_rise: Option<Instant>,
    /// The looks one after another at which the whole strip was out (`plugin_failed`).
    outs: u32,
    problem: Option<Value>,
}

/// Why the desk's own blocks were late: what most of them had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LateBy {
    /// The clock's thread used more processor time than a block has.
    Work,
    /// It wasn't given the processor, or waited for something else: up to a quarter of a
    /// block for the plugins' last results.
    NotRun,
    /// It waited for the desk's lock.
    Waited,
    /// No block took too long: they started too late, and were left out.
    Skipped,
}

impl LateBy {
    /// By the blocks over their time since the look before.
    fn of(slow: SlowCounts) -> LateBy {
        let all = [
            (slow.not_run + slow.plugins, LateBy::NotRun),
            (slow.waited, LateBy::Waited),
            (slow.work, LateBy::Work),
        ];
        // (Of as many the last: the desk's own work before the others.)
        match all.into_iter().max_by_key(|(n, _)| *n) {
            Some((n, by)) if n > 0 => by,
            _ => LateBy::Skipped,
        }
    }

    /// As the event gives it, the first three as the state's `slow_blocks_by`.
    fn as_str(self) -> &'static str {
        match self {
            LateBy::Work => "work",
            LateBy::NotRun => "not_run",
            LateBy::Waited => "waited",
            LateBy::Skipped => "skipped",
        }
    }

    fn words(self) -> &'static str {
        match self {
            LateBy::Work => "the desk's own work takes more processor time than a block has",
            LateBy::NotRun => {
                "its clock didn't run all through a block (something else had the processor, \
                 or it waited for plugins, which it does for a quarter of a block at most)"
            }
            LateBy::Waited => "its clock waited while another part of the program had the desk",
            LateBy::Skipped => "its clock was run too late, and blocks were left out",
        }
    }
}

/// The sound of one source that was missing so far.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MissingLook {
    /// How many samples, all counted since the source is here.
    pub count: u64,
    /// The source sends nothing now: what is counted meanwhile is its silence.
    pub away: bool,
    /// The desk's rate, Hz.
    pub rate: u32,
    /// Where the desk's `net_wait` is set to less than the source's network needs: what is
    /// waited and what it needs, ms.
    pub wait_too_short: Option<(f64, f64)>,
    /// That was set by the program the source is a feed of ([`Console::feed_room`]), and not
    /// by the desk's `net_wait`.
    pub own_room: bool,
}

/// A source's missing sound as the watch keeps it.
#[derive(Debug, Default)]
struct MissingSeen {
    /// As it was at the last look.
    last: MissingLook,
    /// Counted at the last look, told at this one if the source is still sending.
    pending: u64,
    /// While it is a problem: how much since that began, when it last grew, and the
    /// problem.
    now: Option<(u64, Instant, Value)>,
}

/// The desk's time behind real time that was told, going on.
#[derive(Debug)]
struct BehindEpisode {
    /// The times behind counted before it began.
    count0: u64,
    /// The latest block start behind in it, ms.
    worst_ms: f64,
    /// Its blocks behind, and the latest start of each time behind in it, ms, added up.
    blocks: u64,
    fell_ms: f64,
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

/// A recording's disk that can't keep up, going on.
#[derive(Debug)]
struct RecorderLate {
    /// The blocks lost before it began.
    count0: u64,
    /// When a block was last lost, or too much last waited.
    last_bad: Instant,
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
    /// Each strip's late plugins.
    late_strips: BTreeMap<String, StripSeen>,
    record_error: Option<Value>,
    /// The recording at the last look, and its disk that can't keep up.
    record: Option<RecordLook>,
    recorder_late: Option<RecorderLate>,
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
    /// The sources whose clock is wrong, and this machine's clock wrong.
    source_clocks: BTreeMap<String, Value>,
    clock_here: Option<Value>,
    late: Option<(u64, u64, SlowCounts)>,
    overloaded: Option<(Instant, Value)>,
    calm_since: Option<Instant>,
    /// Nothing went through the desk at the last look.
    nothing_before: bool,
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
    /// How fine the clock's timed wait was at the last look.
    held_timer: Option<Timer>,
    held_said: Option<Instant>,
    /// The problem of real-time priority refused.
    refused_problem: Option<Value>,
    /// The clock's restarts at the last look; while they are a problem: how many since that
    /// began, the last one's time, and the problem.
    restarts_seen: u32,
    clock_restarted: Option<(u32, Instant, Value)>,
    /// Each source's missing sound.
    missing: BTreeMap<String, MissingSeen>,
}

impl Watcher {
    /// One round: the events since the last.
    pub fn round(&mut self, l: &Look, now: Instant) -> Vec<Ev> {
        let mut out = Vec::new();
        // (At this look and the one before: between them something may have.)
        let nothing = l.through.nothing();
        let idle = std::mem::replace(&mut self.nothing_before, nothing) && nothing;
        self.sources(l, now, &mut out);
        self.failovers(l, &mut out);
        self.plugins(l, &mut out);
        self.recorder(l, &mut out);
        self.recorder_late(l, now, &mut out);
        self.disk(l, &mut out);
        self.soundcheck(l, now, &mut out);
        self.x32(l, now, &mut out);
        self.cards(l, now, &mut out);
        self.source_clocks(l, &mut out);
        // (Before the load: an overload found in the same round is the newer event.)
        self.behind(l, idle, now, &mut out);
        self.held(l, idle, now, &mut out);
        self.load(l, idle, now, &mut out);
        self.late_plugins(l, idle, now, &mut out);
        self.realtime(l, &mut out);
        self.clock_restarts(l, now, &mut out);
        self.missing(l, now, &mut out);
        out
    }

    /// Real-time priority refused to the clock's thread: a problem for as long as it is.
    fn realtime(&mut self, l: &Look, out: &mut Vec<Ev>) {
        const NAME: &str = "realtime_refused";
        if l.realtime_refused == self.refused_problem.is_some() {
            return;
        }
        if !l.realtime_refused {
            self.refused_problem = None;
            let text = "the desk's clock has real-time priority now".to_owned();
            out.push((NAME, "ok", text, json!({"over": true})));
            return;
        }
        let text = format!(
            "the system refused the desk's clock real-time priority: the desk runs, but its \
             sound can break up while this computer is busy. {REFUSED_REMEDY}"
        );
        self.refused_problem = Some(problem(NAME, "warning", &text, json!({})));
        out.push((NAME, "warning", text, json!({})));
    }

    /// The clock started again after an error: told each time, and a problem until
    /// `clock_restarted_keep` after the last.
    fn clock_restarts(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "clock_restarted";
        let times = l.clock_restarts.saturating_sub(self.restarts_seen);
        self.restarts_seen = l.clock_restarts;
        if times > 0 {
            let recent = self.clock_restarted.as_ref().map_or(0, |c| c.0) + times;
            let often = match recent {
                1 => String::new(),
                n => format!(", {n} times lately"),
            };
            let text = format!(
                "the desk's clock stopped on an error and was started again{often}: there was \
                 no sound for a moment (the crash report says why)"
            );
            let f = json!({"times": times, "recent": recent, "count": l.clock_restarts});
            let p = problem(NAME, "error", &text, f.clone());
            self.clock_restarted = Some((recent, now, p));
            out.push((NAME, "error", text, f));
            return;
        }
        let calm = |c: &(u32, Instant, Value)| now.duration_since(c.1) >= l.clock_restarted_keep;
        if self.clock_restarted.as_ref().is_some_and(calm) {
            self.clock_restarted = None;
            let text = "the desk's clock has run on since it was last started again".to_owned();
            let f = json!({"count": l.clock_restarts, "over": true});
            out.push((NAME, "ok", text, f));
        }
    }

    /// Sources' sound missing: a problem from the first, its numbers following with no
    /// event, until `sound_missing_clear` without more.
    ///
    /// What was missing in the first look at a source is its start. What is counted next to
    /// a time the source sends nothing is that silence, so growth counts only between two
    /// looks at which it sends, and is told one look later, if it still does.
    fn missing(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "sound_missing";
        for (source, m) in &l.missing {
            let seen = self
                .missing
                .entry(source.clone())
                .or_insert_with(|| MissingSeen {
                    last: m.clone(),
                    ..Default::default()
                });
            // (Fewer than before: the source is here anew, counted from 0.)
            let grew = m.count.saturating_sub(seen.last.count);
            let sends = !m.away;
            let new = if sends { seen.pending } else { 0 };
            seen.pending = if sends && !seen.last.away { grew } else { 0 };
            seen.last = m.clone();
            if new == 0 {
                continue;
            }
            let first = seen.now.is_none();
            let all = seen.now.as_ref().map_or(0, |n| n.0) + new;
            let (text, f) = missing_words(source, m, all, false);
            seen.now = Some((all, now, problem(NAME, "warning", &text, f.clone())));
            if first {
                out.push((NAME, "warning", text, f));
            }
        }
        for (source, seen) in &mut self.missing {
            if !l.missing.contains_key(source) {
                seen.pending = 0;
            }
            let calm = |n: &(u64, Instant, Value)| {
                now.duration_since(n.1) >= l.sound_missing_clear && seen.pending == 0
            };
            if seen.now.as_ref().is_some_and(calm)
                && let Some((all, ..)) = seen.now.take()
            {
                let (_, f) = missing_words(source, &seen.last, all, true);
                let text = format!("no more of the sound from {source} is missing");
                out.push((NAME, "ok", text, f));
            }
        }
        self.missing
            .retain(|source, seen| seen.now.is_some() || l.missing.contains_key(source));
    }

    /// The clock's thread woken late: more than `held_max` times in [`HELD_WINDOW`] is a
    /// problem, its numbers brought up to date at every look, until that long without one.
    /// `idle`: nothing goes through the desk. They are counted and logged then, but are no
    /// problem, nor part of one later; one there is over.
    fn held(&mut self, l: &Look, idle: bool, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "clock_held";
        let new = l.held.count.saturating_sub(self.held_seen);
        self.held_seen = l.held.count;
        self.held_timer = l.timer;
        if new > 0 {
            self.held_recent.push_back((now, new));
            self.held_unsaid += new;
            if l.held_round_worst.ms > self.held_unsaid_worst.ms {
                self.held_unsaid_worst = l.held_round_worst;
            }
        }
        if idle {
            self.held_recent.clear();
            if self.held_problem.take().is_some() {
                let text = format!(
                    "{NOTHING_ANY_MORE}: how often its clock is not run in time is only counted"
                );
                out.push((
                    NAME,
                    "ok",
                    text,
                    json!({"count": l.held.count, "over": true}),
                ));
            }
            return;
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
            "this machine did not run the desk's clock in time {often} in the last minute, \
             the last {}: {}",
            held_words(at),
            held_by(l.timer)
        );
        let f = json!({"times": times, "last_ms": l.held.last_ms, "last_cpu": l.held.last_cpu,
                       "worst_ms": l.held.worst_ms, "worst_cpu": l.held.worst_cpu,
                       "count": l.held.count, "max_per_minute": l.held_max,
                       "timer": l.timer.map(Timer::name)});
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
            "this machine did not run the desk's clock in time: {}{often}: {}",
            held_words(at),
            held_by(self.held_timer)
        ))
    }

    /// The desk's falling behind real time (§M.39), told on a change only: `behind` with
    /// `now` true when it starts (a block past the threshold after being on time), and
    /// with `now` false once it has stayed within the threshold for [`BEHIND_SETTLE`]
    /// (a return shorter than that, and a time behind again meanwhile, belong to the one
    /// going on). Nothing between. Not a problem: nothing to be over.
    ///
    /// `idle`: nothing goes through the desk. No start is told then, and one told before is
    /// ended at once, however late the desk still is; what still is once something goes
    /// through it again is a new start.
    fn behind(&mut self, l: &Look, idle: bool, now: Instant, out: &mut Vec<Ev>) {
        let b = &l.behind;
        // (The first look: only what is going on then.)
        let seen = self.behind_seen.replace(b.count).unwrap_or(b.count);
        let active = b.now || b.count > seen;
        let (blocks, fell_ms) = l.behind_round_fell;
        let Some(ep) = &mut self.behind_episode else {
            if !active || idle {
                return;
            }
            self.behind_episode = Some(BehindEpisode {
                count0: seen.min(b.count.saturating_sub(1)),
                worst_ms: l.behind_round_worst_ms.max(b.last_ms),
                blocks,
                // (One going on from before is as far behind as it got, not as it grew.)
                fell_ms: if b.count > seen { fell_ms } else { b.last_ms },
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
        ep.blocks += blocks;
        ep.fell_ms += fell_ms;
        if !idle {
            if active {
                ep.quiet_since = None;
                return;
            }
            let quiet = *ep.quiet_since.get_or_insert(now);
            if now.duration_since(quiet) < BEHIND_SETTLE {
                return;
            }
        }
        let (times, worst, lasted_ms) = (b.count - ep.count0, ep.worst_ms, ep.fell_ms);
        let blocks = ep.blocks;
        self.behind_episode = None;
        let why = if idle {
            NOTHING_ANY_MORE
        } else {
            "the desk is on time again"
        };
        let mut late = match blocks {
            1 => format!("1 block late in the last episode, by {worst:.1} ms"),
            n => format!("{n} blocks late in the last episode, the worst {worst:.1} ms"),
        };
        if times > 1 {
            late += &format!(", {lasted_ms:.1} ms behind in all");
        }
        out.push((
            "behind",
            "ok",
            format!("{why}: {late}"),
            json!({"now": false, "count": b.count, "times": times, "blocks": blocks,
                   "lasted_ms": lasted_ms, "episode_worst_ms": worst,
                   "worst_ms": b.worst_ms, "total_ms": b.total_ms,
                   "threshold_ms": b.threshold_ms, "samples_run": l.samples_run}),
        ));
    }

    /// The clocks of the sources that say they are on this machine's: each that isn't
    /// believed is a problem until it is again; or, while all that are heard are off by the
    /// same, this machine's clock alone is one. Their numbers are brought up to date once
    /// they have moved by enough to matter ([`told_off`]).
    fn source_clocks(&mut self, l: &Look, out: &mut Vec<Ev>) {
        const SOURCE: &str = "source_clock_wrong";
        const HERE: &str = "clock_here_wrong";
        let here = here_is_off(&l.by_time);
        if here {
            // (Those heard: what one that is gone was off by says nothing of now.)
            let mut off: Vec<f64> = l
                .by_time
                .iter()
                .filter(|s| !s.away)
                .filter_map(|s| s.clock_off_ms)
                .collect();
            off.sort_by(f64::total_cmp);
            // (Their numbers old: it is this machine's clock that is ahead.)
            let ahead = off.get(off.len() / 2).copied().unwrap_or(0.0);
            let (off_ms, way) = off_by(told_off(ahead, self.clock_here.as_ref()));
            let than = than(way);
            let mut f = json!({"off_ms": off_ms, "way": way, "sources": off.len()});
            let mut told = l
                .by_time
                .iter()
                .filter(|s| !s.away && s.clock_off_ms.is_some());
            let text = if told.all(|s| s.clock_looks_right) {
                f["looks_right"] = json!(true);
                format!(
                    "this machine's clock looks right again to all {} sources that say they \
                     share it; it is watched for a while before they are believed, and they \
                     are played by when their sound arrives until then",
                    off.len()
                )
            } else {
                format!(
                    "this machine's clock is wrong: {off_ms:.0} ms {than} all {} sources that \
                     say they share it; they are played by when their sound arrives",
                    off.len()
                )
            };
            let p = problem(HERE, "warning", &text, f.clone());
            if self.clock_here.replace(p).is_none() {
                out.push((HERE, "warning", text, f));
            }
        } else if self.clock_here.take().is_some() {
            out.push((
                HERE,
                "ok",
                "this machine's clock no longer differs from all its sources'".to_owned(),
                json!({"over": true}),
            ));
        }
        // A source no longer routed: not right again, only forgotten.
        self.source_clocks
            .retain(|tx, _| l.by_time.iter().any(|s| s.source == *tx));
        for s in &l.by_time {
            let short = crate::switchers::short_name(&s.source);
            let Some(off) = s.clock_off_ms.filter(|_| !here) else {
                if self.source_clocks.remove(&s.source).is_some() {
                    let text = if here {
                        format!("{short}: it is this machine's clock that is wrong, not its own")
                    } else {
                        format!("{short}: its clock is right again")
                    };
                    let f = json!({"source": s.source, "label": short, "over": true});
                    out.push((SOURCE, "ok", text, f));
                }
                continue;
            };
            let was = self.source_clocks.get(&s.source);
            let (off_ms, way) = off_by(told_off(-off, was));
            let than = than(way);
            let mut f = json!({"source": s.source, "label": short, "off_ms": off_ms, "way": way});
            let text = match s.way_or_clock_ms.filter(|_| off > 0.0) {
                _ if s.clock_looks_right => {
                    f["looks_right"] = json!(true);
                    format!(
                        "{short}: its clock looks right again; it is watched for a while before \
                         it is believed, and played by when its sound arrives until then"
                    )
                }
                // (Not known how long the way here takes: it may be that.)
                Some(allowed_ms) => {
                    f["allowed_ms"] = json!(allowed_ms);
                    format!(
                        "{short}: its sound arrives {off_ms:.0} ms after its time: its clock is \
                         wrong, or its way here takes too long for the {allowed_ms:.0} ms allowed \
                         for; it is played by when it arrives"
                    )
                }
                None => format!(
                    "{short}: its clock is wrong, {off_ms:.0} ms {than} this machine's; it is \
                     played by when its sound arrives"
                ),
            };
            let p = problem(SOURCE, "warning", &text, f.clone());
            if self.source_clocks.insert(s.source.clone(), p).is_none() {
                out.push((SOURCE, "warning", text, f));
            }
        }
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

    /// The recording's disk too slow for it: a problem from the first block lost, or once it
    /// is more than [`Look::record_late_s`] behind, its numbers brought up to date at every
    /// look, until [`Look::record_late_clear`] without either or the recording's end. (The
    /// blocks were only counted: a recording with holes in it showed no problem.)
    fn recorder_late(&mut self, l: &Look, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "recorder_late";
        let was = std::mem::replace(&mut self.record, l.record.clone());
        let same = match (&was, &l.record) {
            (Some(a), Some(b)) => a.path == b.path && b.dropped >= a.dropped,
            _ => false,
        };
        // (One that ended at an error is over too: that is `recorder_failed`.)
        let going_on = l.record.as_ref().filter(|r| !r.ended);
        if (!same || going_on.is_none())
            && let Some(late) = self.recorder_late.take()
            && let Some(was) = was.as_ref()
        {
            // (Its numbers at its end, not those of the last look at it.)
            let last = l.ended.iter().rfind(|e| e.path == was.path);
            let w = l.record.as_ref().filter(|_| same).or(last).unwrap_or(was);
            let text = format!(
                "the recording {} ended: {} in all",
                w.folder,
                lost_blocks(w.dropped)
            );
            out.push((NAME, "ok", text, recorder_fields(w, late.count0, true)));
        }
        let Some(r) = going_on else {
            return;
        };
        let before = was.filter(|_| same).map_or(0, |w| w.dropped);
        let behind = r.lag_s > l.record_late_s;
        let bad = behind || r.dropped > before;
        let (count0, last_bad) = match &self.recorder_late {
            Some(late) => (late.count0, if bad { now } else { late.last_bad }),
            None if bad => (before, now),
            None => return,
        };
        if now.duration_since(last_bad) >= l.record_late_clear {
            self.recorder_late = None;
            let text = format!(
                "the disk keeps up with the recording {} again: {} in all",
                r.folder,
                lost_blocks(r.dropped)
            );
            out.push((NAME, "ok", text, recorder_fields(r, count0, true)));
            return;
        }
        let f = recorder_fields(r, count0, false);
        let mut text = format!("the disk can't keep up with the recording {}", r.folder);
        let new = r.dropped - count0;
        if new > 0 {
            text.push_str(&format!(": {}, silence in their place", lost_blocks(new)));
        }
        if behind {
            text.push_str(&format!("; it is {:.1} s behind", r.lag_s));
        }
        if new == 0 {
            text.push_str(&format!(
                "; sound is lost once more than {} s wait for it",
                r.buffer_s
            ));
        }
        let first = self.recorder_late.is_none();
        self.recorder_late = Some(RecorderLate {
            count0,
            last_bad,
            problem: problem(NAME, "warning", &text, f.clone()),
        });
        if first {
            out.push((NAME, "warning", text, f));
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
    /// their time start an overload; [`CALM_AFTER`] without either ends it. `idle`: nothing
    /// goes through the desk. None starts then, and one there is over.
    fn load(&mut self, l: &Look, idle: bool, now: Instant, out: &mut Vec<Ev>) {
        let before = (self.late).replace((l.late_blocks, l.slow_blocks, l.slow_by));
        let grew = before.is_some_and(|(late, slow, _)| {
            l.late_blocks > late || l.slow_blocks.saturating_sub(slow) >= SLOW_PER_ROUND
        });
        let by = LateBy::of(before.map_or(l.slow_by, |(_, _, by)| l.slow_by.since(&by)));
        if idle {
            self.calm_since = None;
            if self.overloaded.take().is_some() {
                let text = format!("{NOTHING_ANY_MORE}: its late blocks are only counted");
                out.push((
                    "overloaded",
                    "ok",
                    text,
                    json!({"part": "dsp", "over": true}),
                ));
            }
            return;
        }
        match (grew, &mut self.overloaded) {
            (true, None) => {
                let (text, f) = overloaded(l, by);
                self.overloaded = Some((now, problem("overloaded", "warning", &text, f.clone())));
                self.calm_since = None;
                out.push(("overloaded", "warning", text, f));
            }
            // (The problem's reason and numbers, and its plugins, follow.)
            (true, Some((_, p))) => {
                let (text, f) = overloaded(l, by);
                *p = problem("overloaded", "warning", &text, f);
                self.calm_since = None;
            }
            (false, Some(_)) => {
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
            (false, None) => {}
        }
    }

    /// A strip whose plugins weren't done in time for [`STRIP_LATE_BLOCKS`]: a problem, with
    /// the one that takes the most time, until [`CALM_AFTER`] without another such block.
    /// `idle`: nothing goes through the desk. None starts then, and one there is over. The
    /// blocks of a strip that is out whole are not told here: `plugin_failed` says it.
    fn late_plugins(&mut self, l: &Look, idle: bool, now: Instant, out: &mut Vec<Ev>) {
        const NAME: &str = "plugins_late";
        let over = |strip: &str, late: u64, why: &str| -> Ev {
            let f = json!({"strip": strip, "late_blocks": late, "over": true});
            (NAME, "ok", format!("{strip}: {why}"), f)
        };
        self.late_strips.retain(|strip, seen| {
            let there = l.strips.contains_key(strip);
            if !there && seen.problem.is_some() {
                out.push(over(strip, seen.count, "it has no plugins any more"));
            }
            there
        });
        for (strip, at) in &l.strips {
            let Some(seen) = self.late_strips.get_mut(strip) else {
                // (What was late before the first look is none of now's.)
                let seen = StripSeen {
                    count: at.late,
                    ..Default::default()
                };
                self.late_strips.insert(strip.clone(), seen);
                continue;
            };
            let is_out = l
                .plugin_errors
                .iter()
                .any(|((s, _), e)| (s == strip || s == "host") && e["scope"] == "strip");
            if is_out {
                seen.outs += 1;
                // (One that is only late is out for a moment too: known at the next look.)
                if seen.outs == 1 {
                    continue;
                }
            }
            // (The look it is back at too: until then it was out.)
            let whole = seen.outs > 1;
            if !is_out {
                seen.outs = 0;
            }
            let more = at.late.saturating_sub(seen.count);
            seen.count = at.late;
            if idle || whole {
                seen.new = 0;
                seen.last_rise = None;
                if seen.problem.take().is_some() {
                    let why = if whole {
                        "all its plugins are out now"
                    } else {
                        "nothing goes through the desk any more: its late blocks are only counted"
                    };
                    out.push(over(strip, at.late, why));
                }
                continue;
            }
            if more == 0 {
                let calm = |t: Instant| now.duration_since(t) >= CALM_AFTER;
                if seen.last_rise.is_some_and(calm) {
                    seen.new = 0;
                    seen.last_rise = None;
                    if seen.problem.take().is_some() {
                        out.push(over(strip, at.late, "its plugins are done in time again"));
                    }
                }
                continue;
            }
            seen.new += more;
            seen.last_rise = Some(now);
            if seen.new < STRIP_LATE_BLOCKS {
                continue;
            }
            let (text, f) = late_words(strip, at, seen.new, l.period_ms);
            let first = seen.problem.is_none();
            seen.problem = Some(problem(NAME, "warning", &text, f.clone()));
            if first {
                out.push((NAME, "warning", text, f));
            }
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
        out.extend(self.late_strips.values().filter_map(|s| s.problem.clone()));
        out.extend(self.record_error.iter().cloned());
        out.extend(self.recorder_late.iter().map(|r| r.problem.clone()));
        out.extend(self.disk_problem.iter().cloned());
        out.extend(self.soundcheck_late.iter().map(|s| s.problem.clone()));
        out.extend(self.x32_problem.iter().cloned());
        out.extend(self.cards.values().filter_map(|c| c.down.clone()));
        out.extend(self.clock_here.iter().cloned());
        out.extend(self.source_clocks.values().cloned());
        out.extend(self.held_problem.iter().cloned());
        if let Some((since, p)) = &self.overloaded {
            let mut p = p.clone();
            p["for_s"] = json!(since.elapsed().as_secs());
            out.push(p);
        }
        out.extend(self.refused_problem.iter().cloned());
        out.extend(self.clock_restarted.iter().map(|(_, _, p)| p.clone()));
        let missing = self.missing.values().filter_map(|m| m.now.as_ref());
        out.extend(missing.map(|(_, _, p)| p.clone()));
        out
    }
}

/// A plugin's mean time a block, µs, and that as a share of a block of `period_ms`, percent.
fn cost_of(p: &plugins::PluginTime, period_ms: f64) -> (f64, f64) {
    let us = p.cost.map_or(0.0, |c| c.mean_us);
    (us, plugins::share_pct(us, period_ms * 1000.0))
}

/// The text and the fields of `plugins_late`: `new` blocks of `strip` that its plugins
/// weren't done with, since the problem began.
fn late_words(strip: &str, at: &StripLook, new: u64, period_ms: f64) -> (String, Value) {
    let mut text = format!(
        "{strip}: its plugins were not done in time for {new} blocks, which played without them"
    );
    let mut f = json!({"strip": strip, "new": new, "late_blocks": at.late, "plugin": null});
    if let Some(p) = &at.costliest {
        let (us, pct) = cost_of(p, period_ms);
        text.push_str(&format!(
            "; the one that takes the most time: {} {us:.0} µs ({pct:.0}% of a block)",
            p.name
        ));
        f["plugin"] = json!({"index": p.index, "name": p.name, "key": p.key,
                             "block_us": us, "load_pct": pct});
    }
    (text, f)
}

/// The text and the fields of `overloaded`: the desk's own reason, `by`, and beside it the
/// plugins that take the most time.
fn overloaded(l: &Look, by: LateBy) -> (String, Value) {
    let load_pct = if l.period_ms > 0.0 {
        (l.block_ms / l.period_ms * 100.0).round()
    } else {
        0.0
    };
    let mut text = format!(
        "the desk can't keep up: blocks late (one takes {:.2} ms of its {:.2}); {}",
        l.block_ms,
        l.period_ms,
        by.words()
    );
    let mut listed = Vec::new();
    for (i, p) in l.costliest.iter().enumerate() {
        let (us, pct) = cost_of(p, l.period_ms);
        text.push_str(if i == 0 {
            "; plugins also use processor time: "
        } else {
            ", "
        });
        text.push_str(&format!(
            "{} on {} {us:.0} µs ({pct:.0}% of a block)",
            p.name, p.strip
        ));
        listed.push(
            json!({"strip": p.strip, "index": p.index, "name": p.name, "key": p.key,
                           "block_us": us, "load_pct": pct}),
        );
    }
    let f = json!({"part": "dsp", "why": by.as_str(), "block_ms": l.block_ms, "period_ms": l.period_ms,
                   "dsp_load_pct": load_pct, "late_blocks": l.late_blocks,
                   "slow_blocks": l.slow_blocks, "slow_blocks_by": l.slow_by.json(),
                   "plugins": listed});
    (text, f)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

/// How far a clock is ahead of another by `ahead_ms` (less than 0: behind), as a whole
/// number of ms, and which way.
fn off_by(ahead_ms: f64) -> (f64, &'static str) {
    let way = if ahead_ms < 0.0 { "behind" } else { "ahead" };
    (ahead_ms.abs().round(), way)
}

/// Which way a clock is off ([`off_by`]), as it stands before the other's name.
fn than(way: &str) -> &'static str {
    if way == "behind" {
        "behind"
    } else {
        "ahead of"
    }
}

/// How far a clock is ahead (less than 0: behind), in ms, as it is told: a round figure (to
/// 10 ms above 100, to 1 below), and the same as in the problem that stands (`was`) until it
/// has moved by more than a tenth of itself, and by more than 5 ms. A network's jitter is in
/// it, and a text that changes at each look can't be read.
fn told_off(ahead_ms: f64, was: Option<&Value>) -> f64 {
    let told = was.and_then(|p| {
        let ms = p["off_ms"].as_f64()?;
        Some(if s(p, "way") == "behind" { -ms } else { ms })
    });
    if let Some(told) = told
        && (ahead_ms - told).abs() <= (told.abs() / 10.0).max(5.0)
    {
        return told;
    }
    let step = if ahead_ms.abs() > 100.0 { 10.0 } else { 1.0 };
    (ahead_ms / step).round() * step
}

/// Why what was told of the clock or the load is over, on a desk that became idle.
const NOTHING_ANY_MORE: &str = "nothing goes through the desk any more";

/// Why a clock's thread is run late, for the person who looks for it.
fn held_by(timer: Option<Timer>) -> &'static str {
    match timer {
        Some(t) if t.is_coarse() => "the system gives it no finer timer",
        _ => {
            "something else may have had its CPU (a driver, another program's real-time \
             thread, the machine itself)"
        }
    }
}

/// A late wake, in words.
fn held_words(at: HeldAt) -> String {
    match at.cpu {
        Some(cpu) => format!("{:.1} ms late, on CPU {cpu}", at.ms),
        None => format!("{:.1} ms late", at.ms),
    }
}

/// What to do where real-time priority is refused.
#[cfg(target_os = "linux")]
const REFUSED_REMEDY: &str = "Give the account it runs as an rtprio limit of 61 or more \
     (/etc/security/limits.d, or LimitRTPRIO= in its service), or install RealtimeKit \
     (rtkit), then start the desk again";
#[cfg(not(target_os = "linux"))]
const REFUSED_REMEDY: &str = "Let the account it runs as raise a program's priority (on \
     Windows, start the service \"Multimedia Class Scheduler\"), then start the desk again";

/// The text and the fields of `sound_missing`: `all` of `source`'s sound missing since the
/// problem began, in what `m` counts.
fn missing_words(source: &str, m: &MissingLook, all: u64, over: bool) -> (String, Value) {
    let ms = all as f64 * 1000.0 / f64::from(m.rate.max(1));
    let ms = (ms * 10.0).round() / 10.0;
    let mut f = json!({"source": source, "count": m.count, "new": all, "counts": "samples",
                       "missing_ms": ms});
    if over {
        f["over"] = json!(true);
    }
    let mut text = format!("sound from {source} was missing: {all} samples ({ms:.1} ms)");
    // (Why, where that is known.)
    if let Some((set, needs)) = m.wait_too_short.filter(|_| !over) {
        let what = if m.own_room {
            "The room its program gives this feed"
        } else {
            "The wait for the network (net_wait)"
        };
        text.push_str(&format!(
            ". {what} is set to {set} ms, this source needs {needs} ms"
        ));
        f["wait_set_ms"] = json!(set);
        f["wait_needs_ms"] = json!(needs);
    }
    (text, f)
}

/// The sound of each of `sources` that was missing so far, at the desk's `rate` (a program's
/// own feed as `feed NAME`), the network waited for as `wait` says.
fn missing_in(sources: &[NetState], rate: u32, wait: NetWait) -> BTreeMap<String, MissingLook> {
    let one = |s: &NetState| {
        let look = MissingLook {
            count: s.missing_samples,
            away: s.away,
            rate,
            wait_too_short: s.wait_too_short(wait),
            own_room: matches!(s.room, FeedRoom::Fixed(_)),
        };
        (s.source.clone(), look)
    };
    sources.iter().map(one).collect()
}

/// So many blocks silent, in words.
fn silent(blocks: u64) -> String {
    match blocks {
        1 => "1 block was silent".to_owned(),
        n => format!("{n} blocks were silent"),
    }
}

fn lost_blocks(n: u64) -> String {
    match n {
        1 => "1 block was lost".to_owned(),
        n => format!("{n} blocks were lost"),
    }
}

/// The fields of `recorder_late`: `count0` blocks were lost before it began.
fn recorder_fields(r: &RecordLook, count0: u64, over: bool) -> Value {
    let mut f = json!({"folder": r.folder, "path": r.path, "dropped_blocks": r.dropped,
                       "new": r.dropped - count0, "lag_s": (r.lag_s * 10.0).round() / 10.0});
    if over {
        f["over"] = json!(true);
    }
    f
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
        // (Which inputs play and what is silent: as the desk last showed it.)
        let seen = asks::seen(sh);
        l.through.silent_inputs = seen.inputs_silent;
        l.through.silent_outputs = seen.outputs_silent;
        let on_b = seen.on_b;
        let s = sh.said.settings();
        for (i, c) in s.channels.iter().enumerate() {
            if on_b.get(i) == Some(&true) && !c.use_b {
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
    // (Its two names, its error and three numbers alone: its whole status copies every marker
    // with the recorder held, which the clock takes every block.)
    l.record = sh.recorder.lock_ok().as_ref().map(|r| {
        // (Before the error: ended is never said of an error not read yet.)
        let ended = !r.writing();
        let failure = r.failure();
        RecordLook {
            folder: folder_of(&r.dir),
            path: r.dir.to_string_lossy().into_owned(),
            ended,
            code: failure.as_ref().map(|f| f.code.as_str()),
            error: failure.map(|f| f.text),
            free: None,
            dropped: r.dropped_blocks(),
            lag_s: r.lag_s(),
            buffer_s: r.waits().shown().0,
        }
    });
    // (After it: one that ended since is among these.)
    l.ended = (sh.ended.lock_ok().iter())
        .map(|e| RecordLook {
            folder: e.folder.clone(),
            path: e.path.clone(),
            ended: true,
            dropped: e.dropped.load(Ordering::Relaxed),
            buffer_s: e.buffer_s,
            ..Default::default()
        })
        .collect();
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
    let st = sh.said.settings();
    l.held_max = st.clock_held_max;
    l.timer = sh.card_engine.timer();
    l.by_time = sh.card_engine.net_state();
    l.late_blocks = sh.late.load(Ordering::Relaxed);
    l.slow_blocks = sh.slow_blocks.load(Ordering::Relaxed);
    l.slow_by = sh.slow_by.counts();
    l.block_ms = sh.block_us.load(Ordering::Relaxed) as f64 / 1000.0;
    l.period_ms = sh.said.block() as f64 * 1000.0 / f64::from(sh.rate);
    let times = sh.plugins.times();
    if !times.is_empty() {
        let m = sh.said.meters();
        for t in &times {
            let at = StripLook {
                late: state::chain_late(&m, t.chain),
                costliest: plugins::costliest(vec![t.clone()], 1).pop(),
            };
            l.strips.insert(plugins::strip_name(t.chain), at);
        }
    }
    l.costliest = plugins::costliest(times, COSTLIEST);
    // (Before the count: a time behind these are of is in it.)
    l.behind_round_fell = sh.behind.take_round_fell();
    l.behind = sh.behind.state(sh.rate);
    l.behind_round_worst_ms = sh.behind.take_round_worst_ms();
    l.samples_run = sh.behind.samples_run();
    l.held = sh.held.state();
    l.held_round_worst = sh.held.take_round_worst();
    l.through.recording = l.record.is_some() || sh.recording_busy.load(Ordering::SeqCst) > 0;
    l.through.export = sh.render.running();
    // (Given since: one given up later, by a desk that can't keep up, isn't refused. An
    // offline desk plays to nobody.)
    if sh.realtime.load(Ordering::Relaxed) {
        sh.realtime_refused.store(false, Ordering::Relaxed);
    }
    l.realtime_refused = sh.realtime_refused.load(Ordering::Relaxed) && !sh.cfg.offline;
    l.record_late_s = f64::from(st.record_late_s);
    l.record_late_clear = Duration::from_secs(st.record_late_clear_s);
    l.clock_restarts = sh.clock_beat.restarts();
    l.clock_restarted_keep = Duration::from_secs(st.clock_restarted_keep_s);
    l.missing = missing_in(&l.by_time, sh.rate, st.network_wait());
    l.sound_missing_clear = Duration::from_secs(st.sound_missing_clear_s);
    l
}

/// The failure watch (§M.27), each second until the desk stops, on a thread of its own that
/// waits for no disk: what a disk that hangs does is what it has to tell. (It ran on the
/// thread that saves the desk's files, and stood still for as long as that disk did.)
pub(super) fn keep_watching(sh: &Shared) {
    let mut tick = 0u64;
    while !sh.stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        tick += 1;
        if tick.is_multiple_of(4) {
            watch(sh);
        }
    }
}

/// One round of the watch: the desk looked at, each change an event (to the push
/// channels and the site's log).
fn watch(sh: &Shared) {
    // (Said here, each second: nothing to do while it is as it was.)
    sh.plugins
        .set_over_share(sh.said.settings().plugins_over_share);
    let l = look(sh);
    let now = Instant::now();
    let (evs, held) = {
        let mut w = sh.watcher.lock_ok();
        (w.round(&l, now), w.held_line(now))
    };
    // (From here, not from the clock: it only counts.)
    if let Some(line) = held {
        crate::said::say(crate::said::Said::Text(format!("mixer: {line}")));
    }
    // (No `desk` field: it would be every event's subject in the log's deduplication;
    // the Node says which program.)
    for (name, level, text, f) in evs {
        // (In the desk's own log too: holes in a playback or a recording are looked into
        // there. The clock, which counts them, says nothing.)
        if matches!(name, "soundcheck_late" | "recorder_late") {
            crate::said::say(crate::said::Said::Text(format!("mixer: {text}")));
        }
        sh.events.emit(name, level, &text, f);
    }
    // (To the machine's one list, at its Node.)
    let program = if sh.cfg.offline {
        "offline_desk"
    } else {
        "desk"
    };
    sh.events.log.problems_now(program, &problems_now(sh));
}

/// The outputs' origin and ends brought up to date.
pub(super) fn tell_outputs(sh: &Shared) {
    tell_origin(sh);
    super::endpoints::reconcile(sh);
}

/// The files that couldn't be read; as last seen while one is being read again (its disk may
/// hang).
fn unread_now(sh: &Shared) -> UnreadFiles {
    use std::sync::TryLockError;
    let now = match sh.unread.try_lock() {
        Ok(now) => now.clone(),
        Err(TryLockError::Poisoned(e)) => e.into_inner().clone(),
        Err(TryLockError::WouldBlock) => return sh.unread_seen.lock_ok().clone(),
    };
    sh.unread_seen.lock_ok().clone_from(&now);
    now
}

/// What is wrong with the desk now (§M.27).
fn problems_now(sh: &Shared) -> Vec<Value> {
    let mut out = sh.watcher.lock_ok().problems();
    // (One that couldn't be read isn't saved over: the same problem, told as that.)
    let unread = unread_now(sh);
    let mut files = unread.clone();
    files.extend(sh.unsaved.lock_ok().clone());
    out.extend(files.iter().map(|(file, e)| {
        // (`e` of an unread one says when it comes back.)
        let text = match unread.get(file) {
            Some(why) => format!("{file} couldn't be read, so it isn't written: {why}"),
            None => format!("{file} couldn't be saved: {e}"),
        };
        let f = json!({"file": file, "error": e});
        problem("state_not_saved", "error", &text, f)
    }));
    out.extend(sh.files.aside().iter().map(|(file, kept)| {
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
    out.extend(moves::unwritten(sh).into_iter().map(|(name, e)| {
        let text = format!("the mix moves made by hand on {name} aren't written yet: {e}");
        let f = json!({"recording": name, "error": e});
        problem("moves_failed", "warning", &text, f)
    }));
    out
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
        problems_now(&self.shared)
    }

    /// One round of the failure watch now (it runs each second by itself).
    pub fn watch_problems(&self) {
        watch(&self.shared);
        tell_outputs(&self.shared);
    }
}

#[cfg(test)]
mod tests;
