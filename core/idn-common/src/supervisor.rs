//! Running helper programs and keeping them running, one set of rules for every IDN
//! program that starts others:
//! - [`spawn_owned`]: how a child is started (IDN's secrets kept out of its environment
//!   unless given, no console window, ending with this process);
//! - [`Keeper`]: one program kept running, started again when it ends, with the rules
//!   below (the Site Manager's site media gateway and tunnel, Voice's feeds, the
//!   switcher's stream inputs);
//! - [`Supervisor`]: the Node's bridges (spec/extensions/idn-node.md §N.14, roadmap R.19),
//!   the commands the Node's settings ask for (`idn_node_support::bridges`), each
//!   an `idn` process of its own, kept running in the logged-in user's session by the
//!   session agent (`idn-session`, `idn session`). How they are doing goes to the Node with
//!   `idn_open_protocol::node::ReportServices`.
//!
//! The rules (exit statuses as IDN programs use them): status 3 ("not running": a program
//! it needs isn't up) is tried again after [`RESTART_FIRST`]; status 5 ("can't run here")
//! gives up for [`NOT_HERE_WAIT`]; [`AGAIN_NOW`] starts it again at once; any other end
//! waits, [`RESTART_FIRST`] doubling to [`RESTART_MOST`] while it keeps ending within
//! [`QUICK_FAILURE`] of its start. A program marked to come back at once
//! ([`Supervisor::at_once`]) is started again with no wait when it ends after running longer
//! than [`RAN_WELL`] ([`Supervisor::ran_well_after`]). Each program's output is read a line at a time (the
//! last line kept, its error output logged), and a program stopped is asked first
//! (its input closed, for one that says goodbye; then SIGTERM on Unix, on Windows the event
//! `idn_common::ask_stop` that the program listens for) and killed [`STOP_WAIT`] later
//! (`IDN_STOP_WAIT_MS`). Such an end is no restart: none is kept or told.
//!
//! A [`Supervisor`]'s program can tell a stop somebody asked for ([`stop_was_asked`]) from
//! any other end. Only the stop of one no longer wanted ([`Supervisor::supervise`]) is such:
//! not [`Supervisor::stop_all`] or the supervisor dropped (whoever runs it ends, perhaps to
//! start again), nor the end of a child whose parent died.
//!
//! Each program's last restarts are kept ([`Restart`]: when, how it ended, how long it had
//! run, whether it crashed or asked for it), so that how many there were lately can be said
//! ([`BridgeState`]), and a [`Supervisor`] hands each one out once for its owner to tell
//! ([`Supervisor::take_told`]).

mod keeper;
mod spawn;
mod word;

pub use keeper::{ChildSpec, Event, Keeper, Kept};
#[cfg(windows)]
pub use spawn::{CREATE_NO_WINDOW, in_job};
pub use spawn::{only_given_idn_env, scrub_secrets, spawn_owned};
pub use word::stop_was_asked;

use crate::backoff::Backoff;
use crate::sync::LockOk as _;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A program's exit status asking to be started again at once (a desk moved to a new
/// sample rate, §N.40). EX_TEMPFAIL: no IDN program ends with it otherwise (
/// 4 was idn-codec's "failed", which then restarted every 2 s).
pub const AGAIN_NOW: i32 = 75;
/// The exit status "can't run here" (no sound server): not started again for
/// [`NOT_HERE_WAIT`].
pub const NOT_HERE: i32 = 5;
/// The exit status "not running": something it needs isn't up yet; tried again after
/// [`RESTART_FIRST`], without the back-off growing.
pub const NOT_RUNNING: i32 = 3;
/// A program that ends within this of its start failed to start (the back-off grows);
/// one that ran longer ran (the back-off starts again).
pub const QUICK_FAILURE: Duration = Duration::from_secs(15);
/// A program marked [`Supervisor::at_once`] that ran longer than this is started again
/// with no wait, unless [`Supervisor::ran_well_after`] says otherwise.
pub const RAN_WELL: Duration = Duration::from_secs(60);
/// The first wait before a program is started again, doubling to [`RESTART_MOST`].
pub const RESTART_FIRST: Duration = Duration::from_secs(5);
pub const RESTART_MOST: Duration = Duration::from_secs(60);
/// After status 5 ("can't run here"), tried again this much later (a sound server not up
/// yet gave up a wanted bridge until it was set again).
pub const NOT_HERE_WAIT: Duration = Duration::from_secs(60);
/// A program that couldn't be started at all (not there) is tried again this often.
pub const NOT_STARTED_WAIT: Duration = Duration::from_secs(60);
/// A program asked to stop is killed if it hasn't ended within this, unless
/// `IDN_STOP_WAIT_MS` says otherwise.
pub const STOP_WAIT: Duration = Duration::from_secs(2);
/// The least and the most `IDN_STOP_WAIT_MS` can set.
const STOP_WAIT_LEAST: Duration = Duration::from_millis(100);
const STOP_WAIT_MOST: Duration = Duration::from_secs(60);
/// A program that can't be asked (on Windows: it doesn't listen, not being one of IDN's, or
/// not far enough into its start) is killed after this, or [`STOP_WAIT`] where that is less.
const LISTENS_WITHIN: Duration = Duration::from_millis(500);
/// The restarts kept of each program: an hour's of one that keeps crashing, each a
/// [`RESTART_MOST`] after the one before.
pub const RESTARTS_KEPT: usize = 64;
/// How far back a state counts restarts, unless [`Supervisor::set_window`] says otherwise.
pub const RESTART_WINDOW: Duration = Duration::from_secs(3600);
/// Restarts waiting to be told at most (an owner that never asks): the newest kept.
const UNTOLD_MOST: usize = 256;
/// The longest line of a program's output kept (the rest of a longer one dropped).
const LINE_MAX: usize = 4096;
/// The last line, as kept for the state, at most this many characters.
const LAST_LINE_CHARS: usize = 300;

/// Why a program that is started again had ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// By itself, with a failure: a signal, or a status that isn't one of the others.
    Crashed,
    /// It asked to be started again ([`AGAIN_NOW`]).
    Asked,
    /// Something it needs isn't up ([`NOT_RUNNING`]).
    NotRunning,
    /// By itself, with no failure (status 0).
    Done,
}

/// One end of a program that is started again after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restart {
    /// When it ended.
    pub at: Instant,
    /// Its exit status, or the signal that ended it (Unix); neither: not known.
    pub code: Option<i32>,
    pub signal: Option<i32>,
    /// How long it had run.
    pub ran: Duration,
    pub why: Why,
}

impl Restart {
    /// How it ended, in words: `status 1`, `signal 11`.
    pub fn exit(&self) -> String {
        match (self.code, self.signal) {
            (_, Some(s)) => format!("signal {s}"),
            // (Windows gives a fault as a status: 0xc0000005.)
            (Some(c), None) if c < 0 => format!("status {c:#x}"),
            (Some(c), None) => format!("status {c}"),
            (None, None) => "a status not known".to_owned(),
        }
    }
}

/// The signal that ended a program, where there are signals.
fn signal_of(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        std::os::unix::process::ExitStatusExt::signal(status)
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

/// A program's starts and ends: the waits between them, by the rules above.
#[derive(Debug)]
struct Runs {
    backoff: Backoff,
    /// When it last asked to be started again at once ([`AGAIN_NOW`]).
    again_at: Option<Instant>,
    /// Marked to come back at once: after running longer than this, it does.
    at_once_after: Option<Duration>,
    /// Times it was started again.
    restarts: u32,
    /// Of those, the times it had crashed.
    crashes: u32,
    /// The last [`RESTARTS_KEPT`] of them, oldest first.
    recent: VecDeque<Restart>,
    /// The newest hasn't been told yet.
    untold: bool,
    /// It ended with status 5 and waits [`NOT_HERE_WAIT`].
    gave_up: bool,
}

impl Runs {
    fn new() -> Runs {
        Runs {
            backoff: Backoff::new(RESTART_FIRST, RESTART_MOST),
            again_at: None,
            at_once_after: None,
            restarts: 0,
            crashes: 0,
            recent: VecDeque::new(),
            untold: false,
            gave_up: false,
        }
    }

    /// Keeps a restart. Full, the oldest that waited for something else goes first: a
    /// program tried every few seconds while what it needs is away doesn't push out its
    /// crashes. Of such tries in a row only the first is one to tell.
    fn keep(&mut self, r: Restart) {
        self.restarts += 1;
        self.crashes += u32::from(r.why == Why::Crashed);
        self.untold =
            r.why != Why::NotRunning || self.recent.back().is_none_or(|b| b.why != Why::NotRunning);
        if self.recent.len() >= RESTARTS_KEPT {
            let waited = self.recent.iter().position(|x| x.why == Why::NotRunning);
            self.recent.remove(waited.unwrap_or(0));
        }
        self.recent.push_back(r);
    }

    /// The signal that ended it, for the end just given to [`Runs::ended`] (one by a signal
    /// has no status, and is always kept).
    fn ended_by_signal(&mut self, signal: Option<i32>) {
        if signal.is_some()
            && let Some(r) = self.recent.back_mut()
        {
            r.signal = signal;
        }
    }

    /// The restarts kept that are no older than `window` at `now`.
    fn within(&self, window: Duration, now: Instant) -> impl Iterator<Item = &Restart> {
        self.recent
            .iter()
            .filter(move |r| now.saturating_duration_since(r.at) <= window)
    }

    /// How many times it was started again within `window` ([`RESTARTS_KEPT`] at most).
    fn restarts_within(&self, window: Duration, now: Instant) -> u32 {
        u32::try_from(self.within(window, now).count()).unwrap_or(u32::MAX)
    }

    /// Of those, the crashes.
    fn crashes_within(&self, window: Duration, now: Instant) -> u32 {
        let crashed = |r: &&Restart| r.why == Why::Crashed;
        u32::try_from(self.within(window, now).filter(crashed).count()).unwrap_or(u32::MAX)
    }

    /// It ended with `code` after running `ran` (`ran_well`: it said it worked, whatever
    /// the time): the wait before it is started again.
    fn ended(
        &mut self,
        code: Option<i32>,
        ran: Duration,
        ran_well: bool,
        now: Instant,
    ) -> Duration {
        if code == Some(NOT_HERE) {
            self.gave_up = true;
            return NOT_HERE_WAIT;
        }
        self.keep(Restart {
            at: now,
            code,
            signal: None,
            ran,
            why: match code {
                Some(AGAIN_NOW) => Why::Asked,
                Some(NOT_RUNNING) => Why::NotRunning,
                Some(0) => Why::Done,
                _ => Why::Crashed,
            },
        });
        if ran_well || ran > QUICK_FAILURE {
            self.backoff.reset();
        }
        // "Start me again now" (§N.40): at once, not a failure; a second time within the
        // quick-failure time takes the usual back-off (no loop).
        if code == Some(AGAIN_NOW)
            && self
                .again_at
                .is_none_or(|t| now.duration_since(t) > QUICK_FAILURE)
        {
            self.again_at = Some(now);
            self.backoff.reset();
            return Duration::ZERO;
        }
        if code == Some(NOT_RUNNING) {
            return RESTART_FIRST;
        }
        // Marked, and it had run well: no wait. (Its back-off was just started again, so
        // one that ends soon after waits from [`RESTART_FIRST`].)
        if self.at_once_after.is_some_and(|t| ran > t) {
            self.backoff.reset();
            return Duration::ZERO;
        }
        self.backoff.next()
    }

    /// It is being started (again).
    fn starting(&mut self) {
        self.gave_up = false;
    }
}

/// How a kept program (a bridge, a [`Keeper`]'s) is doing, for a panel (§N.14.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BridgeState {
    /// Running now (else waiting to be started again).
    pub up: bool,
    /// Times it was started again.
    pub restarts: u32,
    /// For how long it has run, or since it stopped, in seconds.
    pub for_s: u64,
    /// The last line it printed.
    pub line: String,
    /// It said it can't run here (status 5) and waits [`NOT_HERE_WAIT`].
    pub gave_up: bool,
    /// Not running: in how many seconds it is started again.
    pub again_in_s: Option<u64>,
    /// Of `restarts`, the times it had crashed.
    pub crashes: u32,
    /// The restarts, and the crashes among them, of the last `window_s` seconds
    /// ([`RESTARTS_KEPT`] at most).
    pub restarts_in_window: u32,
    pub crashes_in_window: u32,
    pub window_s: u64,
    /// How it last ended (`status 1`, `signal 11`), and how long it had run then, seconds;
    /// `None`: it hasn't been started again yet.
    pub last_exit: Option<String>,
    pub last_ran_s: Option<u64>,
}

impl BridgeState {
    /// With what `runs` says of its restarts within `window`.
    fn with_runs(mut self, runs: &Runs, window: Duration, now: Instant) -> BridgeState {
        self.restarts = runs.restarts;
        self.crashes = runs.crashes;
        self.restarts_in_window = runs.restarts_within(window, now);
        self.crashes_in_window = runs.crashes_within(window, now);
        self.window_s = window.as_secs();
        self.last_exit = runs.recent.back().map(Restart::exit);
        self.last_ran_s = runs.recent.back().map(|r| r.ran.as_secs());
        self
    }
}

/// A restart to tell ([`Supervisor::take_told`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    /// The program's arguments.
    pub args: Vec<String>,
    pub restart: Restart,
    /// How long after its end it is started again.
    pub again_in: Duration,
    /// Its restarts, and the crashes among them, within `window`, this one with them.
    pub restarts_in_window: u32,
    pub crashes_in_window: u32,
    pub window: Duration,
}

/// Reads a program's output to its end, a line at a time (bytes that aren't UTF-8
/// replaced, a line past [`LINE_MAX`] cut), each non-empty part handed to `line`. Status
/// lines that rewrite themselves with \r: each part a line. Never stops before the end, so
/// the program never blocks on a full pipe. The thread ends with the output.
fn read_lines(
    from: impl std::io::Read + Send + 'static,
    mut line: impl FnMut(&str) + Send + 'static,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("idn-child-output".into())
        .spawn(move || {
            use std::io::BufRead;
            let mut r = std::io::BufReader::new(from);
            // Cut at \n and \r alike as the bytes come, each part kept to LINE_MAX: \r
            // status lines with no \n are seen as they come and can't fill the memory
            let mut buf = Vec::new();
            let mut emit = |buf: &mut Vec<u8>| {
                {
                    let s = String::from_utf8_lossy(buf.as_slice());
                    let p = s.trim();
                    if !p.is_empty() {
                        line(p);
                    }
                }
                buf.clear();
            };
            loop {
                let chunk = match r.fill_buf() {
                    Ok([]) => break,
                    Ok(c) => c,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                for &b in chunk {
                    if b == b'\n' || b == b'\r' {
                        emit(&mut buf);
                    } else if buf.len() < LINE_MAX {
                        buf.push(b);
                    }
                }
                let n = chunk.len();
                r.consume(n);
            }
            emit(&mut buf);
        })
        .ok()
}

/// A line as kept for the state.
fn last_line(l: &str) -> String {
    l.chars().take(LAST_LINE_CHARS).collect()
}

struct Bridge {
    child: Option<Child>,
    /// What tells that child that its stop was asked for.
    word: Option<word::Word>,
    /// When to start it (again).
    next: Instant,
    /// When it was started, or (not running) when it stopped.
    started: Instant,
    runs: Runs,
    /// The last line it printed (either output).
    line: Arc<Mutex<String>>,
}

/// Takes the programs' error output, a line at a time, with the bridge's arguments.
type LogLine = Arc<dyn Fn(&[String], &str) + Send + Sync>;

/// The bridges running, by their arguments to `idn`.
pub struct Supervisor {
    program: PathBuf,
    /// The arguments before each bridge's own (a host program's, and `idn` as the
    /// helper's name: [`Supervisor::idn`]).
    before: Vec<String>,
    running: BTreeMap<Vec<String>, Bridge>,
    env: Vec<(String, String)>,
    /// The programs marked to come back at once, by their first argument.
    at_once: Vec<String>,
    /// How long one of them must have run for that.
    ran_well: Duration,
    /// Where the programs' error output goes, a line at a time (else nowhere).
    log: Option<LogLine>,
    /// How far back the states count restarts.
    window: Duration,
    /// The restarts not told yet, oldest first.
    told: VecDeque<Told>,
}

impl Supervisor {
    /// Runs bridges with `program` (`idn`, next to the caller usually).
    pub fn new(program: PathBuf) -> Supervisor {
        Supervisor {
            program,
            before: Vec::new(),
            running: BTreeMap::new(),
            env: Vec::new(),
            at_once: Vec::new(),
            ran_well: RAN_WELL,
            log: None,
            window: RESTART_WINDOW,
            told: VecDeque::new(),
        }
    }

    /// Runs bridges with `idn`: [`Supervisor::idn_next_to_me`], or the host program that
    /// carries the helpers in its own executable, started with `idn` as the helper's
    /// name ([`crate::paths::set_helper_program`]), which the bridges hand on.
    pub fn idn() -> Supervisor {
        let h = crate::paths::helper("idn");
        if h.before.is_empty() {
            return Supervisor::new(Supervisor::idn_next_to_me());
        }
        let mut s = Supervisor::new(h.program);
        s.before = h.before;
        s.env = h.env;
        s
    }

    /// The programs' error output to `log`, a line at a time with the bridge's arguments
    /// (a service's log).
    pub fn log_to(mut self, log: impl Fn(&[String], &str) + Send + Sync + 'static) -> Supervisor {
        self.log = Some(Arc::new(log));
        self
    }

    /// Sets `key` to `value` in the programs' environment (e.g. `IDN_NODE`: which Node
    /// they use). A secret given here is handed on ([`spawn_owned`]).
    pub fn env(mut self, key: &str, value: &str) -> Supervisor {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// Marks the programs whose first argument is `name` (`mixer`: the desk) to be
    /// started again with no wait when they end after running longer than
    /// [`RAN_WELL`]. (No wait: at the next look, [`Supervisor::tend`].)
    pub fn at_once(mut self, name: &str) -> Supervisor {
        self.at_once.push(name.to_owned());
        self
    }

    /// How long a program marked [`Supervisor::at_once`] must have run to be started
    /// again with no wait ([`RAN_WELL`] unless set). Before [`Supervisor::supervise`]:
    /// programs already wanted keep theirs.
    pub fn ran_well_after(mut self, t: Duration) -> Supervisor {
        self.ran_well = t;
        self
    }

    /// How far back [`BridgeState`] and [`Told`] count restarts ([`RESTART_WINDOW`] unless
    /// set).
    pub fn set_window(&mut self, window: Duration) {
        self.window = window;
    }

    /// The restarts since the last call, oldest first, each given once: every crash, every
    /// one asked for, and of a program waiting for something that isn't up only the first
    /// in a row (it is tried every few seconds). To be asked after each
    /// [`Supervisor::supervise`] and [`Supervisor::tend`].
    pub fn take_told(&mut self) -> Vec<Told> {
        self.told.drain(..).collect()
    }

    /// `idn` (`idn.exe`) in IDN's programs folder ([`crate::paths::programs_dir`]: next
    /// to this program unless an embedder set it).
    pub fn idn_next_to_me() -> PathBuf {
        let name = crate::paths::exe_name("idn");
        crate::paths::programs_dir().map_or_else(|| name.clone().into(), |d| d.join(&name))
    }

    /// Keeps exactly `want` running (each a list of arguments to `idn`): stops the others,
    /// starts the missing, starts again those that stopped (by the module's rules; one
    /// that can't run here, status 5, waits a minute, or until it is wanted anew). Those no
    /// longer wanted are stopped together, waited for before any is started: [`STOP_WAIT`]
    /// at most, however many. They are told that somebody asked for it ([`stop_was_asked`]).
    pub fn supervise(&mut self, want: &[Vec<String>]) {
        let (mut dropped, mut words) = (Vec::new(), Vec::new());
        self.running.retain(|args, b| {
            let keep = want.contains(args);
            if !keep && let Some(child) = b.child.take() {
                // (Said before any is asked to stop.)
                if let Some(mut word) = b.word.take() {
                    word.say();
                    words.push(word);
                }
                dropped.push(child);
            }
            keep
        });
        stop_many(dropped);
        // (There until they have ended.)
        drop(words);
        for args in want {
            let mut runs = Runs::new();
            runs.at_once_after = args
                .first()
                .is_some_and(|a| self.at_once.contains(a))
                .then_some(self.ran_well);
            self.running.entry(args.clone()).or_insert(Bridge {
                child: None,
                word: None,
                next: Instant::now(),
                started: Instant::now(),
                runs,
                line: Arc::default(),
            });
        }
        self.tend();
    }

    /// Starts again where something stopped, keeping what is wanted as it is.
    pub fn tend(&mut self) {
        let now = Instant::now();
        for (args, b) in self.running.iter_mut() {
            if let Some(c) = b.child.as_mut()
                && let Ok(Some(status)) = c.try_wait()
            {
                (b.child, b.word) = (None, None);
                let wait = b.runs.ended(status.code(), b.started.elapsed(), false, now);
                b.runs.ended_by_signal(signal_of(&status));
                b.next = now + wait;
                // From here: how long since it stopped.
                b.started = now;
                if std::mem::take(&mut b.runs.untold)
                    && let Some(r) = b.runs.recent.back()
                {
                    if self.told.len() >= UNTOLD_MOST {
                        self.told.pop_front();
                    }
                    self.told.push_back(Told {
                        args: args.clone(),
                        restart: r.clone(),
                        again_in: wait,
                        restarts_in_window: b.runs.restarts_within(self.window, now),
                        crashes_in_window: b.runs.crashes_within(self.window, now),
                        window: self.window,
                    });
                }
            }
            if b.child.is_none() && now >= b.next {
                b.runs.starting();
                let mut cmd = Command::new(&self.program);
                cmd.args(&self.before);
                cmd.args(args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                cmd.envs(self.env.iter().map(|(k, v)| (k, v)));
                // It knows it is looked after: ending with AGAIN_NOW starts it again.
                cmd.env("IDN_SUPERVISED", "1");
                let word = word::Word::new();
                cmd.env(word::VARIABLE, word.file());
                match spawn_owned(&mut cmd) {
                    Ok(mut c) => {
                        b.started = now;
                        // Both outputs kept as the last line; the error output also logged.
                        if let Some(out) = c.stdout.take() {
                            let last = b.line.clone();
                            read_lines(out, move |l| *last.lock_ok() = last_line(l));
                        }
                        if let Some(err) = c.stderr.take() {
                            let (last, log, args) =
                                (b.line.clone(), self.log.clone(), args.clone());
                            read_lines(err, move |l| {
                                *last.lock_ok() = last_line(l);
                                if let Some(log) = &log {
                                    log(&args, l);
                                }
                            });
                        }
                        (b.child, b.word) = (Some(c), Some(word));
                    }
                    Err(e) => {
                        *b.line.lock_ok() = format!("can't start {}: {e}", self.program.display());
                        b.started = now;
                        b.next = now + NOT_STARTED_WAIT;
                    }
                }
            }
        }
    }

    /// The bridges and whether each runs now.
    pub fn status(&self) -> Vec<(Vec<String>, bool)> {
        self.running
            .iter()
            .map(|(a, b)| (a.clone(), b.child.is_some()))
            .collect()
    }

    /// How the bridge run with `args` is doing, if it is wanted.
    pub fn state(&self, args: &[String]) -> Option<BridgeState> {
        let b = self.running.get(args)?;
        let now = Instant::now();
        let st = BridgeState {
            up: b.child.is_some(),
            for_s: b.started.elapsed().as_secs(),
            line: b.line.lock_ok().clone(),
            gave_up: b.runs.gave_up,
            again_in_s: b
                .child
                .is_none()
                .then(|| b.next.saturating_duration_since(now).as_secs()),
            ..Default::default()
        };
        Some(st.with_runs(&b.runs, self.window, now))
    }

    /// Stops them all, as this program ends (log-off, an update) or no longer runs them here:
    /// nobody asked for the stop of any one of them, and none is told so
    /// ([`stop_was_asked`]). For good: [`supervise`](Self::supervise) with none wanted.
    pub fn stop_all(&mut self) {
        let children = std::mem::take(&mut self.running)
            .into_values()
            .filter_map(|mut b| b.child.take())
            .collect();
        stop_many(children);
    }
}

/// Asks every child to end ([`ask_to_stop`], so it can remove what it made: a virtual sound
/// device, finish its recordings' files), then waits for them
/// together (up to [`STOP_WAIT`] in all), then ends any still running: one after another,
/// each could take [`STOP_WAIT`].
fn stop_many(children: Vec<Child>) {
    let mut left: Vec<(Child, bool)> = children
        .into_iter()
        .map(|c| {
            let asked = ask_to_stop(&c);
            (c, asked)
        })
        .collect();
    let (from, limit) = (Instant::now(), stop_wait());
    while !left.is_empty() {
        let waited = from.elapsed();
        left.retain_mut(|(c, asked)| {
            if matches!(c.try_wait(), Ok(Some(_))) {
                return false;
            }
            if waited_enough(*asked, waited, limit) {
                let _ = c.kill();
                let _ = c.wait();
                return false;
            }
            // (One just started may listen a moment later.)
            *asked = *asked || ask_to_stop(c);
            true
        });
        if !left.is_empty() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Asks the child `c`, which hasn't been waited for, to end; whether it could be asked.
fn ask_to_stop(c: &Child) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signals our own child, which hasn't been waited for (its id is live).
        unsafe {
            libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
        }
        true
    }
    #[cfg(windows)]
    {
        crate::ask_stop::ask(c.id())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = c;
        false
    }
}

/// Whether a program being stopped is ended now, `waited` after the stop began: one that was
/// `asked` gets the `limit`, one that couldn't be only [`LISTENS_WITHIN`] of it.
fn waited_enough(asked: bool, waited: Duration, limit: Duration) -> bool {
    waited
        >= if asked {
            limit
        } else {
            limit.min(LISTENS_WITHIN)
        }
}

/// How long a program asked to stop may take: [`STOP_WAIT`], or `IDN_STOP_WAIT_MS`.
fn stop_wait() -> Duration {
    stop_wait_of(crate::switches::value("IDN_STOP_WAIT_MS").as_deref())
}

/// [`stop_wait`] with `set` as the switch: within its bounds; not a number, as unset.
fn stop_wait_of(set: Option<&str>) -> Duration {
    set.and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(STOP_WAIT, |ms| {
            Duration::from_millis(ms).clamp(STOP_WAIT_LEAST, STOP_WAIT_MOST)
        })
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.stop_all();
    }
}

/// The right to run this session's bridges: one program at a time runs them (the session
/// agent, `idn-session` or `idn session`). Held while the returned file is
/// open; `None` while another program holds it.
#[cfg(unix)]
pub fn session_lock() -> Option<std::fs::File> {
    session_lock_in(&crate::paths::runtime_dir_or_temp())
}

/// [`session_lock`] with its file in `dir`.
#[cfg(unix)]
fn session_lock_in(dir: &std::path::Path) -> Option<std::fs::File> {
    user_lock_in(dir, "idn-session")
}

#[cfg(unix)]
fn user_lock_in(dir: &std::path::Path, name: &str) -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;
    // SAFETY: getuid has no preconditions.
    let uid = unsafe { libc::getuid() };
    // Not through a link, and only a file of this account's (in a shared temporary folder
    // another account could have put either there first).
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(dir.join(format!("{name}-{uid}.lock")))
        .ok()?;
    if f.metadata().ok()?.uid() != uid {
        return None;
    }
    // SAFETY: a valid descriptor; the lock goes with it.
    (unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(f)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// With `sh` standing in for `idn` (Unix): a wanted command runs, one that stops is
    /// started again after its wait, one no longer wanted is stopped.
    #[test]
    fn bridges_run_restart_and_stop() {
        let mut s = Supervisor::new("/bin/sh".into());
        let long = vec!["-c".to_owned(), "sleep 30".to_owned()];
        let quick = vec!["-c".to_owned(), "echo gone; exit 3".to_owned()];
        s.supervise(&[long.clone(), quick.clone()]);
        assert!(s.status().iter().all(|(_, up)| *up));
        std::thread::sleep(Duration::from_millis(300));
        s.tend();
        let st: BTreeMap<_, _> = s.status().into_iter().collect();
        assert!(st[&long], "still running");
        assert!(!st[&quick], "ended, waiting to start again");
        let q = s.state(&quick).unwrap();
        assert_eq!((q.up, q.restarts, q.line.as_str()), (false, 1, "gone"));
        s.supervise(std::slice::from_ref(&quick));
        assert_eq!(s.status().len(), 1, "the other stopped");
        // Status 5, "can't run here": said once, not started again while wanted.
        let unable = vec!["-c".to_owned(), "echo no sound server; exit 5".to_owned()];
        s.supervise(std::slice::from_ref(&unable));
        std::thread::sleep(Duration::from_millis(300));
        s.tend();
        let u = s.state(&unable).unwrap();
        assert!(u.gave_up && !u.up && u.restarts == 0, "{u:?}");
        assert_eq!(u.line, "no sound server");
    }

    /// The wait for a program asked to stop is the setting's, within its bounds; one that
    /// couldn't be asked isn't waited for as long.
    #[test]
    fn the_wait_for_a_stop_has_bounds() {
        let ms = Duration::from_millis;
        assert_eq!(stop_wait_of(None), STOP_WAIT);
        assert_eq!(stop_wait_of(Some("soon")), STOP_WAIT);
        assert_eq!(stop_wait_of(Some(" 7000 ")), ms(7000));
        assert_eq!(stop_wait_of(Some("0")), STOP_WAIT_LEAST);
        assert_eq!(stop_wait_of(Some("99999999")), STOP_WAIT_MOST);
        for (asked, waited, limit, ended) in [
            (true, 0, 2000, false),
            (true, 1999, 2000, false),
            (true, 2000, 2000, true),
            (false, 499, 2000, false),
            (false, 500, 2000, true),
            (false, 99, 100, false),
            (false, 100, 100, true),
        ] {
            let got = waited_enough(asked, ms(waited), ms(limit));
            assert_eq!(got, ended, "{asked} {waited} {limit}");
        }
    }

    /// A program stopped because it is no longer wanted ends the way it does when asked
    /// (here: it removes its file), and its end is no restart and no crash to tell; one that
    /// crashed before is told as that.
    #[test]
    fn a_stop_asked_for_is_no_crash() {
        let d = crate::testing::TempDir::new("supervisor-asked");
        let mark = d.join("running");
        let script = format!(
            "trap 'rm -f {0}; exit 1' TERM; echo > {0}; while :; do sleep 0.05; done",
            mark.display()
        );
        let wanted = vec!["-c".to_owned(), script];
        let crashes = vec!["-c".to_owned(), "exit 1".to_owned()];
        let mut s = Supervisor::new("/bin/sh".into());
        s.supervise(&[wanted.clone(), crashes.clone()]);
        let within = Duration::from_secs(10);
        assert!(crate::testing::wait_until(within, || mark.exists()));
        assert!(crate::testing::wait_until(within, || {
            s.tend();
            s.state(&crashes).is_some_and(|c| !c.up)
        }));
        assert_eq!(s.state(&wanted).unwrap().last_exit, None);
        s.supervise(std::slice::from_ref(&crashes));
        assert!(!mark.exists(), "asked, it cleaned up");
        assert!(s.state(&wanted).is_none());
        s.tend();
        let told = s.take_told();
        assert!(told.iter().all(|t| t.args == crashes), "{told:?}");
        assert_eq!(told[0].restart.why, Why::Crashed);
    }

    /// Only a program that is no longer wanted is told that its stop was asked for, before it
    /// is asked to stop; not one whose supervisor ends.
    #[test]
    fn only_the_stop_of_one_not_wanted_is_asked_for() {
        let d = crate::testing::TempDir::new("supervisor-word");
        let (ready, said) = (d.join("ready"), d.join("said"));
        let script = format!(
            "trap 'if [ -e \"$IDN_STOP_WORD\" ]; then echo asked; else echo ended; fi > {}; \
             exit 0' TERM; echo > {}; while :; do sleep 0.05; done",
            said.display(),
            ready.display()
        );
        let args = vec!["-c".to_owned(), script];
        for (wanted_no_more, says) in [(true, "asked"), (false, "ended")] {
            let mut s = Supervisor::new("/bin/sh".into());
            s.supervise(std::slice::from_ref(&args));
            crate::testing::wait_for("its start", Duration::from_secs(20), || ready.exists());
            let word = s.running[&args].word.as_ref().unwrap().file().to_owned();
            assert!(!word.exists());
            if wanted_no_more {
                s.supervise(&[]);
            } else {
                drop(s);
            }
            assert_eq!(std::fs::read_to_string(&said).unwrap().trim(), says);
            assert!(!word.exists(), "gone with the program");
            std::fs::remove_file(&ready).unwrap();
        }
    }

    /// The wait after each ending, by the module's rules.
    #[test]
    fn each_ending_has_its_wait() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let quick = Duration::from_secs(1);
        let long = QUICK_FAILURE + quick;
        // "Again now": at once, but not twice within the quick-failure time.
        let mut r = Runs::new();
        let again = Some(AGAIN_NOW);
        assert_eq!(r.ended(again, quick, false, at(0)), Duration::ZERO);
        assert_eq!(r.ended(again, quick, false, at(1)), RESTART_FIRST);
        assert_eq!(r.ended(again, quick, false, at(20)), Duration::ZERO);
        // Quick ends (a crash by a signal has no status): each wait longer, up to the most.
        for (code, wait) in [(Some(1), 5), (None, 10), (Some(0), 20), (Some(1), 40)] {
            let got = r.ended(code, quick, false, at(30));
            assert_eq!(got, Duration::from_secs(wait), "{code:?}");
        }
        assert_eq!(r.ended(Some(1), quick, false, at(30)), RESTART_MOST);
        assert_eq!(r.ended(Some(1), quick, false, at(30)), RESTART_MOST);
        // One that ran long, or said it worked: from the first wait again.
        assert_eq!(r.ended(Some(1), long, false, at(60)), RESTART_FIRST);
        assert_eq!(r.ended(Some(1), quick, false, at(60)), RESTART_FIRST * 2);
        assert_eq!(r.ended(Some(1), quick, true, at(60)), RESTART_FIRST);
        // "Not running": always the first wait, the others' growth left where it was.
        for _ in 0..3 {
            let got = r.ended(Some(NOT_RUNNING), quick, false, at(70));
            assert_eq!(got, RESTART_FIRST);
        }
        assert_eq!(r.ended(Some(1), quick, false, at(70)), RESTART_FIRST * 2);
        assert!(!r.gave_up);
        // "Can't run here": given up for a while, and no restart counted.
        let restarts = r.restarts;
        assert_eq!(r.ended(Some(NOT_HERE), quick, false, at(80)), NOT_HERE_WAIT);
        assert!(r.gave_up);
        assert_eq!(r.restarts, restarts);
        r.starting();
        assert!(!r.gave_up);
    }

    /// The restarts are kept with how each came about: a failure or a signal is a crash; one
    /// asked for, one waiting for something and one that was done are not. Counted by when
    /// they were.
    #[test]
    fn restarts_are_kept_with_when_and_why() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let ran = Duration::from_secs(90);
        let mut r = Runs::new();
        for (code, s) in [
            (Some(1), 0),
            (Some(AGAIN_NOW), 100),
            (Some(NOT_RUNNING), 200),
            (Some(0), 300),
            (None, 400),
        ] {
            r.ended(code, ran, false, at(s));
        }
        r.ended_by_signal(Some(11));
        let why: Vec<Why> = r.recent.iter().map(|x| x.why).collect();
        assert_eq!(
            why,
            [
                Why::Crashed,
                Why::Asked,
                Why::NotRunning,
                Why::Done,
                Why::Crashed
            ]
        );
        assert_eq!((r.restarts, r.crashes), (5, 2));
        let within = |s: u64, now: u64| {
            let w = Duration::from_secs(s);
            (r.restarts_within(w, at(now)), r.crashes_within(w, at(now)))
        };
        assert_eq!(within(3600, 400), (5, 2));
        assert_eq!(within(300, 400), (4, 1));
        assert_eq!(within(300, 700), (1, 1));
        assert_eq!(within(300, 701), (0, 0));
        let st = BridgeState::default().with_runs(&r, Duration::from_secs(300), at(401));
        assert_eq!((st.restarts, st.crashes), (5, 2));
        assert_eq!((st.restarts_in_window, st.crashes_in_window), (3, 1));
        assert_eq!(st.window_s, 300);
        assert_eq!(st.last_exit.as_deref(), Some("signal 11"));
        assert_eq!(st.last_ran_s, Some(90));
        assert_eq!(r.recent[0].exit(), "status 1");
        // "Can't run here" is no restart.
        r.ended(Some(NOT_HERE), ran, false, at(500));
        assert_eq!((r.restarts, r.recent.len()), (5, 5));
    }

    /// A program tried every few seconds while what it needs is away: its tries in a row
    /// are told once, and don't push its crashes out of those kept.
    #[test]
    fn waiting_for_something_hides_no_crash() {
        let start = Instant::now();
        let ran = Duration::from_secs(1);
        let mut r = Runs::new();
        r.ended(Some(1), ran, false, start);
        assert!(std::mem::take(&mut r.untold));
        let mut told = 0;
        for n in 1..=200u64 {
            let now = start + Duration::from_secs(5 * n);
            r.ended(Some(NOT_RUNNING), ran, false, now);
            told += u32::from(std::mem::take(&mut r.untold));
        }
        assert_eq!(told, 1);
        assert_eq!(r.recent.len(), RESTARTS_KEPT);
        let now = start + Duration::from_secs(1000);
        assert_eq!(r.crashes_within(RESTART_WINDOW, now), 1);
        r.ended(Some(1), ran, false, now);
        assert!(r.untold);
        // Crashes alone: the oldest goes.
        for _ in 0..RESTARTS_KEPT * 2 {
            r.ended(Some(1), ran, false, now);
        }
        assert_eq!(r.recent.len(), RESTARTS_KEPT);
        assert_eq!(r.crashes, 2 + 2 * RESTARTS_KEPT as u32);
    }

    /// A program that ended by a signal is handed out to be told once, with how it ended
    /// and how many times that was; one stopped as it is no longer wanted isn't.
    #[test]
    fn each_crash_is_told_once() {
        let mut s = Supervisor::new("/bin/sh".into());
        s.set_window(Duration::from_secs(120));
        let args = vec!["-c".to_owned(), "kill -9 $$".to_owned()];
        let long = vec!["-c".to_owned(), "exec sleep 30".to_owned()];
        s.supervise(&[args.clone(), long]);
        let mut told = Vec::new();
        crate::testing::wait_for("the crash told", Duration::from_secs(20), || {
            s.tend();
            told.extend(s.take_told());
            !told.is_empty()
        });
        let t = &told[0];
        assert_eq!((&t.args, t.restart.why), (&args, Why::Crashed));
        assert_eq!(t.restart.exit(), "signal 9");
        assert_eq!(t.again_in, RESTART_FIRST);
        assert_eq!((t.restarts_in_window, t.crashes_in_window), (1, 1));
        assert_eq!(t.window, Duration::from_secs(120));
        s.tend();
        s.supervise(&[]);
        assert!(s.take_told().is_empty());
    }

    /// One marked to come back at once, after it ran ten minutes: no wait; ending again
    /// within seconds, the first wait, doubling. An unmarked one waits as before, and
    /// "can't run here" is the same for both.
    #[test]
    fn a_marked_program_that_ran_well_comes_back_at_once() {
        let now = Instant::now();
        let long = Duration::from_secs(600);
        let quick = Duration::from_secs(2);
        let mut r = Runs::new();
        r.at_once_after = Some(RAN_WELL);
        assert_eq!(r.ended(None, long, false, now), Duration::ZERO);
        assert_eq!(r.ended(None, quick, false, now), RESTART_FIRST);
        assert_eq!(r.ended(Some(1), quick, false, now), RESTART_FIRST * 2);
        assert_eq!(r.ended(Some(1), long, false, now), Duration::ZERO);
        assert_eq!(r.ended(Some(1), quick, false, now), RESTART_FIRST);
        assert_eq!(r.restarts, 5);
        // Longer than a quick failure but not yet well: the usual first wait.
        assert_eq!(r.ended(Some(1), RAN_WELL, false, now), RESTART_FIRST);
        assert_eq!(r.ended(Some(NOT_RUNNING), long, false, now), RESTART_FIRST);
        assert_eq!(r.ended(Some(NOT_HERE), long, false, now), NOT_HERE_WAIT);
        assert!(r.gave_up);

        let mut r = Runs::new();
        assert_eq!(r.ended(None, long, false, now), RESTART_FIRST);
        assert_eq!(r.ended(None, quick, false, now), RESTART_FIRST * 2);
        assert_eq!(r.ended(Some(NOT_HERE), long, false, now), NOT_HERE_WAIT);
    }

    /// The mark goes by the program's first argument, with the time set.
    #[test]
    fn the_mark_is_by_the_programs_name() {
        let t = Duration::from_secs(7);
        let mut s = Supervisor::new("/nonexistent/idn".into())
            .at_once("mixer")
            .ran_well_after(t);
        let desk = vec!["mixer".to_owned(), "--name".to_owned()];
        let other = vec!["switcher".to_owned()];
        s.supervise(&[desk.clone(), other.clone()]);
        assert_eq!(s.running[&desk].runs.at_once_after, Some(t));
        assert_eq!(s.running[&other].runs.at_once_after, None);
    }

    /// A program that ended is really run again, not only counted as restarted.
    #[test]
    fn a_stopped_program_runs_a_second_time() {
        let d = crate::testing::TempDir::new("supervisor-again");
        let file = d.join("runs");
        // (Status 75: started again with no wait.)
        let script = format!("echo x >> \"$0\"; exit {AGAIN_NOW}");
        let args = vec!["-c".to_owned(), script, file.display().to_string()];
        let mut s = Supervisor::new("/bin/sh".into());
        s.supervise(std::slice::from_ref(&args));
        crate::testing::wait_for("the second run", Duration::from_secs(20), || {
            s.tend();
            std::fs::read_to_string(&file).is_ok_and(|t| t.lines().count() >= 2)
        });
        assert!(s.state(&args).unwrap().restarts >= 1);
    }

    /// A program that isn't there is said, and tried again a minute later, not at every
    /// look.
    #[test]
    fn a_missing_program_is_said_and_waits() {
        let args = vec!["mixer".to_owned()];
        let mut s = Supervisor::new("/nonexistent/idn".into());
        s.supervise(std::slice::from_ref(&args));
        let next = s.running[&args].next;
        let st = s.state(&args).unwrap();
        assert!(
            st.line.starts_with("can't start /nonexistent/idn"),
            "{st:?}"
        );
        assert!(!st.up && !st.gave_up, "{st:?}");
        assert!(st.again_in_s.is_some_and(|s| s > 50), "{st:?}");
        s.tend();
        assert_eq!(s.running[&args].next, next, "not tried again yet");
    }

    /// Bridges no longer wanted are stopped together: three that don't end when asked take
    /// one [`STOP_WAIT`], not one each; the one still wanted runs on.
    #[test]
    fn dropped_bridges_stop_together() {
        let mut s = Supervisor::new("/bin/sh".into());
        let deaf = |n: u32| {
            let run = format!("trap '' TERM; echo ready {n}; exec sleep 30");
            vec!["-c".to_owned(), run]
        };
        let kept = vec!["-c".to_owned(), "echo ready; exec sleep 30".to_owned()];
        let mut want = vec![deaf(1), deaf(2), deaf(3), kept.clone()];
        s.supervise(&want);
        // (Asked to end before its `trap`, one would just end.)
        let until = Instant::now() + Duration::from_secs(20);
        while !want
            .iter()
            .all(|w| s.state(w).unwrap().line.starts_with("ready"))
        {
            assert!(Instant::now() < until, "all four started");
            std::thread::sleep(Duration::from_millis(20));
        }
        want.drain(..3);
        let pid = s.running[&kept].child.as_ref().unwrap().id();
        let t = Instant::now();
        s.supervise(&want);
        let took = t.elapsed();
        assert!(took >= STOP_WAIT, "each given its time: {took:?}");
        assert!(took < STOP_WAIT * 3, "one after another: {took:?}");
        assert_eq!(s.status(), [(kept.clone(), true)]);
        assert_eq!(s.running[&kept].child.as_ref().unwrap().id(), pid);
    }

    /// \r status lines with no \n come out as they come, not when a \n (or the end) does.
    #[test]
    fn status_lines_without_a_newline_come_out_at_once() {
        struct Then(Option<Vec<u8>>, std::sync::mpsc::Receiver<()>);
        impl std::io::Read for Then {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                if let Some(b) = self.0.take() {
                    out[..b.len()].copy_from_slice(&b);
                    return Ok(b.len());
                }
                // The program still running, printing nothing more.
                let _ = self.1.recv();
                Ok(0)
            }
        }
        let (end_tx, end_rx) = std::sync::mpsc::channel();
        let (tx, rx) = std::sync::mpsc::channel();
        let from = Then(Some(b"progress 1%\rprogress 2%\r".to_vec()), end_rx);
        let t = read_lines(from, move |l| {
            let _ = tx.send(l.to_owned());
        })
        .unwrap();
        let wait = Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(wait).unwrap(), "progress 1%");
        assert_eq!(rx.recv_timeout(wait).unwrap(), "progress 2%");
        drop(end_tx);
        t.join().unwrap();
        // A line longer than LINE_MAX: cut, the rest read and dropped.
        let (tx, rx) = std::sync::mpsc::channel();
        let mut long = vec![b'x'; LINE_MAX * 3];
        long.extend_from_slice(b"\nnext\n");
        read_lines(std::io::Cursor::new(long), move |l| {
            let _ = tx.send(l.len());
        })
        .unwrap()
        .join()
        .unwrap();
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [LINE_MAX, 4]);
    }

    #[test]
    fn one_program_holds_the_session_lock() {
        // A folder of its own: the session's lock may be held by a test running a Node
        // beside this one (it failed when the whole suite ran at once).
        let dir = std::env::temp_dir().join(format!("idn-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let held = super::session_lock_in(&dir).expect("free");
        assert!(super::session_lock_in(&dir).is_none());
        drop(held);
        // A child another test is starting holds the lock's open file from its fork to its
        // exec (close-on-exec): the release can lag that long.
        let end = std::time::Instant::now() + Duration::from_secs(1);
        let mut again = super::session_lock_in(&dir);
        while again.is_none() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
            again = super::session_lock_in(&dir);
        }
        assert!(again.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
