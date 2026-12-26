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
//! [`QUICK_FAILURE`] of its start. Each program's output is read a line at a time (the
//! last line kept, its error output logged), and a program stopped is asked first
//! (SIGTERM on Unix; its input closed, for one that says goodbye) and killed
//! [`STOP_WAIT`] later.

mod keeper;
mod spawn;

pub use keeper::{ChildSpec, Event, Keeper, Kept};
#[cfg(windows)]
pub use spawn::{CREATE_NO_WINDOW, in_job};
pub use spawn::{only_given_idn_env, scrub_secrets, spawn_owned, spawn_owned_as_is};

use crate::backoff::Backoff;
use crate::sync::LockOk as _;
use std::collections::BTreeMap;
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
/// The first wait before a program is started again, doubling to [`RESTART_MOST`].
pub const RESTART_FIRST: Duration = Duration::from_secs(5);
pub const RESTART_MOST: Duration = Duration::from_secs(60);
/// After status 5 ("can't run here"), tried again this much later (a sound server not up
/// yet gave up a wanted bridge until it was set again).
pub const NOT_HERE_WAIT: Duration = Duration::from_secs(60);
/// A program that couldn't be started at all (not there) is tried again this often.
pub const NOT_STARTED_WAIT: Duration = Duration::from_secs(60);
/// A program asked to stop is killed if it hasn't ended within this.
pub const STOP_WAIT: Duration = Duration::from_secs(2);
/// The longest line of a program's output kept (the rest of a longer one dropped).
const LINE_MAX: usize = 4096;
/// The last line, as kept for the state, at most this many characters.
const LAST_LINE_CHARS: usize = 300;

/// A program's starts and ends: the waits between them, by the rules above.
#[derive(Debug)]
struct Runs {
    backoff: Backoff,
    /// When it last asked to be started again at once ([`AGAIN_NOW`]).
    again_at: Option<Instant>,
    /// Times it was started again.
    restarts: u32,
    /// It ended with status 5 and waits [`NOT_HERE_WAIT`].
    gave_up: bool,
}

impl Runs {
    fn new() -> Runs {
        Runs {
            backoff: Backoff::new(RESTART_FIRST, RESTART_MOST),
            again_at: None,
            restarts: 0,
            gave_up: false,
        }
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
        self.restarts += 1;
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
        self.backoff.next()
    }

    /// It is being started (again).
    fn starting(&mut self) {
        self.gave_up = false;
    }
}

/// How a kept program (a bridge, a [`Keeper`]'s) is doing, for a panel (§N.14.4).
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// Where the programs' error output goes, a line at a time (else nowhere).
    log: Option<LogLine>,
}

impl Supervisor {
    /// Runs bridges with `program` (`idn`, next to the caller usually).
    pub fn new(program: PathBuf) -> Supervisor {
        Supervisor {
            program,
            before: Vec::new(),
            running: BTreeMap::new(),
            env: Vec::new(),
            log: None,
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
    /// at most, however many.
    pub fn supervise(&mut self, want: &[Vec<String>]) {
        let mut dropped = Vec::new();
        self.running.retain(|args, b| {
            let keep = want.contains(args);
            if !keep {
                dropped.extend(b.child.take());
            }
            keep
        });
        stop_many(dropped);
        for args in want {
            self.running.entry(args.clone()).or_insert(Bridge {
                child: None,
                next: Instant::now(),
                started: Instant::now(),
                runs: Runs::new(),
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
                b.child = None;
                let wait = b.runs.ended(status.code(), b.started.elapsed(), false, now);
                b.next = now + wait;
                // From here: how long since it stopped.
                b.started = now;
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
                        b.child = Some(c);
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
        Some(BridgeState {
            up: b.child.is_some(),
            restarts: b.runs.restarts,
            for_s: b.started.elapsed().as_secs(),
            line: b.line.lock_ok().clone(),
            gave_up: b.runs.gave_up,
            again_in_s: b
                .child
                .is_none()
                .then(|| b.next.saturating_duration_since(Instant::now()).as_secs()),
        })
    }

    /// Stops them all (log-off, the end).
    pub fn stop_all(&mut self) {
        let children = std::mem::take(&mut self.running)
            .into_values()
            .filter_map(|mut b| b.child.take())
            .collect();
        stop_many(children);
    }
}

/// Asks every child to end (SIGTERM on Unix, so it can remove what it made: a virtual
/// sound device), then waits for them together (up to [`STOP_WAIT`] in all), then ends
/// any still running: one after another, each could take [`STOP_WAIT`].
#[cfg_attr(windows, allow(unused_mut))]
fn stop_many(mut children: Vec<Child>) {
    #[cfg(unix)]
    {
        for c in &children {
            // SAFETY: signals our own child, which hasn't been waited for (its id is live).
            unsafe {
                libc::kill(c.id() as libc::pid_t, libc::SIGTERM);
            }
        }
        let until = Instant::now() + STOP_WAIT;
        while Instant::now() < until && !children.is_empty() {
            children.retain_mut(|c| !matches!(c.try_wait(), Ok(Some(_))));
            if !children.is_empty() {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
    for mut c in children {
        let _ = c.kill();
        let _ = c.wait();
    }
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
