//! One program kept running ([`Keeper`]): started with [`spawn_owned`], started again
//! when it ends by the supervisor's rules, stopped when the keeper is.

use super::{
    BridgeState, NOT_STARTED_WAIT, Runs, last_line, only_given_idn_env, read_lines, spawn_owned,
    stop_many,
};
use crate::sync::LockOk as _;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a running program is looked at.
const POLL: Duration = Duration::from_millis(100);
/// A program that ended: its last lines are waited for this long (the output's threads
/// finish reading).
const LINES_AFTER_END: Duration = Duration::from_millis(300);

/// What happened to a kept program, for its [`ChildSpec::watch`].
#[derive(Debug, Clone, Copy)]
pub enum Event<'a> {
    /// It was started (again).
    Started,
    /// A line of its output (`error_output`: its error output).
    Line { text: &'a str, error_output: bool },
    /// It ended, or couldn't be started: why, in words (`ended (exit status: 1): its
    /// last line`).
    Ended { why: &'a str },
}

/// Called with each [`Event`], on the keeper's threads (keep it short).
type Watch = Arc<dyn Fn(&Kept, Event<'_>) + Send + Sync>;

/// Takes the secrets out of a line of the program's output before it is logged or kept
/// as its last line.
type Mask = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// The program a [`Keeper`] runs, and how.
#[derive(Clone)]
pub struct ChildSpec {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    env_remove: Vec<String>,
    foreign: bool,
    goodbye: Option<Duration>,
    log_as: Option<String>,
    mask: Option<Mask>,
    watch: Option<Watch>,
}

impl ChildSpec {
    /// `program`, with no arguments yet.
    pub fn new(program: impl Into<PathBuf>) -> ChildSpec {
        ChildSpec {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            env_remove: Vec::new(),
            foreign: false,
            goodbye: None,
            log_as: None,
            mask: None,
            watch: None,
        }
    }

    pub fn args<S: Into<String>>(mut self, args: impl IntoIterator<Item = S>) -> ChildSpec {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    /// `key` set to `value` in its environment (a secret given here is handed on).
    pub fn env(mut self, key: &str, value: &str) -> ChildSpec {
        self.env.push((key.to_owned(), value.to_owned()));
        self
    }

    /// `key` taken out of its environment.
    pub fn env_remove(mut self, key: &str) -> ChildSpec {
        self.env_remove.push(key.to_owned());
        self
    }

    /// A program that isn't IDN's (`cloudflared`): no `IDN_*` variable but those given,
    /// and not told it is supervised (`IDN_SUPERVISED`).
    pub fn foreign(mut self) -> ChildSpec {
        self.foreign = true;
        self
    }

    /// Its input a pipe held open while it runs (when this process ends, however it ends,
    /// the pipe closes: `--parent-pipe`); to stop it, the pipe is closed first and it is
    /// given `wait` to say goodbye and end, before it is asked the usual way.
    pub fn stdin_goodbye(mut self, wait: Duration) -> ChildSpec {
        self.goodbye = Some(wait);
        self
    }

    /// Each line of its error output, and why it ended, to the log as `"{prefix}: …"`.
    pub fn log_as(mut self, prefix: &str) -> ChildSpec {
        self.log_as = Some(prefix.to_owned());
        self
    }

    /// `f` run over each line of its output, and over why it ended, before they reach the
    /// log or its last line ([`BridgeState`]'s `line`): for a program that repeats secrets
    /// it was given. ([`ChildSpec::watch`] still gets the line as it is.)
    pub fn mask(mut self, f: impl Fn(&str) -> String + Send + Sync + 'static) -> ChildSpec {
        self.mask = Some(Arc::new(f));
        self
    }

    /// `f` told what happens to it ([`Event`]), on the keeper's threads.
    pub fn watch(mut self, f: impl Fn(&Kept, Event<'_>) + Send + Sync + 'static) -> ChildSpec {
        self.watch = Some(Arc::new(f));
        self
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args)
            .stdin(if self.goodbye.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // (Taken out first: a variable both removed and given is the given value.)
        for k in &self.env_remove {
            cmd.env_remove(k);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        if self.foreign {
            only_given_idn_env(&mut cmd);
        } else {
            // It knows it is looked after: ending with AGAIN_NOW starts it again.
            cmd.env("IDN_SUPERVISED", "1");
        }
        cmd
    }
}

/// A kept program's state, shared by the keeper, its threads and its watch.
pub struct Kept {
    stop: Mutex<bool>,
    wake: Condvar,
    st: Mutex<Now>,
    /// The run now said it works ([`Kept::ran_well`]).
    well: AtomicBool,
}

struct Now {
    up: bool,
    /// When it was started, or (not running) when it stopped.
    since: Instant,
    restarts: u32,
    gave_up: bool,
    /// Its last line: of its error output once this run has written there (its output and
    /// error output are read on two threads, so "last" across them is a race; the error
    /// says why it ended).
    line: String,
    /// `line` is from this run's error output.
    line_err: bool,
    /// Not running: when it is started again.
    next: Option<Instant>,
}

impl Kept {
    /// The run now works (a stream input receiving): when it ends, it is started again
    /// after the first wait, however short it ran.
    pub fn ran_well(&self) {
        self.well.store(true, Ordering::Relaxed);
    }

    /// How it is doing.
    pub fn state(&self) -> BridgeState {
        let n = self.st.lock_ok();
        BridgeState {
            up: n.up,
            restarts: n.restarts,
            for_s: n.since.elapsed().as_secs(),
            line: n.line.clone(),
            gave_up: n.gave_up,
            again_in_s: n
                .next
                .filter(|_| !n.up)
                .map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
        }
    }

    fn stopping(&self) -> bool {
        *self.stop.lock_ok()
    }

    /// Waits `d`, or until stopped: whether it was stopped.
    fn wait_stopped(&self, d: Duration) -> bool {
        let g = self.stop.lock_ok();
        let (g, _) = self
            .wake
            .wait_timeout_while(g, d, |s| !*s)
            .unwrap_or_else(|e| e.into_inner());
        *g
    }
}

/// One program kept running (see the module). Dropping it stops the program without
/// waiting for its end; [`Keeper::stop`] waits.
pub struct Keeper {
    kept: Arc<Kept>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Keeper {
    /// Starts `spec`'s program now, and keeps it running.
    pub fn start(spec: ChildSpec) -> Keeper {
        let kept = Arc::new(Kept {
            stop: Mutex::new(false),
            wake: Condvar::new(),
            st: Mutex::new(Now {
                up: false,
                since: Instant::now(),
                restarts: 0,
                gave_up: false,
                line: String::new(),
                line_err: false,
                next: None,
            }),
            well: AtomicBool::new(false),
        });
        let thread = {
            let kept = kept.clone();
            std::thread::Builder::new()
                .name("idn-keeper".into())
                .spawn(move || keep(&spec, &kept))
        };
        let thread = match thread {
            Ok(t) => Some(t),
            Err(e) => {
                kept.st.lock_ok().line = format!("no thread to keep it running: {e}");
                None
            }
        };
        Keeper { kept, thread }
    }

    /// How it is doing.
    pub fn state(&self) -> BridgeState {
        self.kept.state()
    }

    /// See [`Kept::ran_well`].
    pub fn ran_well(&self) {
        self.kept.ran_well();
    }

    /// Stops it and waits for its end.
    pub fn stop(mut self) {
        self.signal();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    fn signal(&self) {
        *self.kept.stop.lock_ok() = true;
        self.kept.wake.notify_all();
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        // (Its thread stops the program and ends; not waited for here: a keeper may be
        // dropped in an async task.)
        self.signal();
    }
}

/// The keeper's thread: runs the program until stopped.
fn keep(spec: &ChildSpec, kept: &Arc<Kept>) {
    let mut runs = Runs::new();
    let tell = |e: Event<'_>| {
        if let Some(w) = &spec.watch {
            w(kept, e);
        }
    };
    let masked = |t: &str| spec.mask.as_ref().map_or_else(|| t.to_owned(), |m| m(t));
    let log = |what: &str| {
        if let Some(p) = &spec.log_as {
            let what = spec
                .mask
                .as_ref()
                .map_or_else(|| what.to_owned(), |m| m(what));
            crate::log::log(&format!("{p}: {what}"));
        }
    };
    while !kept.stopping() {
        runs.starting();
        kept.well.store(false, Ordering::Relaxed);
        let mut cmd = spec.command();
        let mut child = match spawn_owned(&mut cmd) {
            Ok(c) => c,
            Err(e) => {
                let why = format!("can't start {}: {e}", spec.program.display());
                {
                    let mut n = kept.st.lock_ok();
                    n.up = false;
                    n.since = Instant::now();
                    n.line = last_line(&masked(&why));
                    n.next = Some(Instant::now() + NOT_STARTED_WAIT);
                }
                log(&why);
                tell(Event::Ended { why: &why });
                if kept.wait_stopped(NOT_STARTED_WAIT) {
                    return;
                }
                continue;
            }
        };
        let started = Instant::now();
        {
            let mut n = kept.st.lock_ok();
            n.up = true;
            n.since = started;
            n.next = None;
            n.gave_up = false;
            n.line_err = false;
        }
        tell(Event::Started);
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        for (out, error_output) in [
            (
                child
                    .stdout
                    .take()
                    .map(|o| Box::new(o) as Box<dyn std::io::Read + Send>),
                false,
            ),
            (
                child
                    .stderr
                    .take()
                    .map(|o| Box::new(o) as Box<dyn std::io::Read + Send>),
                true,
            ),
        ] {
            let Some(out) = out else { continue };
            let (k, w, prefix, tx, mask) = (
                kept.clone(),
                spec.watch.clone(),
                spec.log_as.clone().filter(|_| error_output),
                done_tx.clone(),
                spec.mask.clone(),
            );
            read_lines(out, move |l| {
                let shown = mask.as_ref().map_or_else(|| l.to_owned(), |m| m(l));
                {
                    let mut n = k.st.lock_ok();
                    if error_output || !n.line_err {
                        n.line = last_line(&shown);
                        n.line_err |= error_output;
                    }
                }
                if let Some(p) = &prefix {
                    crate::log::log(&format!("{p}: {shown}"));
                }
                if let Some(w) = &w {
                    w(
                        &k,
                        Event::Line {
                            text: l,
                            error_output,
                        },
                    );
                }
                // (Held until the output ends: its drop says so.)
                let _held = &tx;
            });
        }
        drop(done_tx);
        let stdin = child.stdin.take();
        let status = loop {
            if kept.wait_stopped(POLL) {
                end(child, stdin, spec.goodbye);
                kept.st.lock_ok().up = false;
                return;
            }
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => {}
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        drop(stdin);
        // Its last words read: the output's threads end with its output, which drops
        // their senders (nothing is sent).
        let _ = done.recv_timeout(LINES_AFTER_END);
        let now = Instant::now();
        let code = status.and_then(|s| s.code());
        let wait = runs.ended(
            code,
            started.elapsed(),
            kept.well.load(Ordering::Relaxed),
            now,
        );
        let why = {
            let mut n = kept.st.lock_ok();
            n.up = false;
            n.since = now;
            n.restarts = runs.restarts;
            n.gave_up = runs.gave_up;
            n.next = Some(now + wait);
            let how = status.map_or_else(|| "its state unknown".to_owned(), |s| s.to_string());
            if n.line.is_empty() {
                format!("ended ({how})")
            } else {
                format!("ended ({how}): {}", n.line)
            }
        };
        log(&format!("{why}; starting again in {} s", wait.as_secs()));
        tell(Event::Ended { why: &why });
        if kept.wait_stopped(wait) {
            return;
        }
    }
}

/// Stops a running program: its input closed first and `goodbye` waited (one that says
/// goodbye), then asked and killed the usual way.
fn end(mut child: Child, stdin: Option<ChildStdin>, goodbye: Option<Duration>) {
    drop(stdin);
    if let Some(g) = goodbye {
        let until = Instant::now() + g;
        while Instant::now() < until {
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    stop_many(vec![child]);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// A program kept running: its lines watched, started again after it ends, stopped
    /// with the keeper.
    #[test]
    fn kept_running_and_stopped() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s = seen.clone();
        let k = Keeper::start(
            ChildSpec::new("/bin/sh")
                .args(["-c", "echo hello; echo oops >&2; exit 3"])
                .watch(move |_, e| {
                    s.lock_ok().push(match e {
                        Event::Started => "started".to_owned(),
                        Event::Line { text, error_output } => format!("{text}/{error_output}"),
                        Event::Ended { why } => format!("ended: {why}"),
                    })
                }),
        );
        // Ended once and waiting to start again (a loaded machine may take a while to run
        // the shell).
        let until = Instant::now() + Duration::from_secs(10);
        let mut st = k.state();
        while !(!st.up && st.restarts == 1) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
            st = k.state();
        }
        assert!(!st.up && st.restarts == 1, "{st:?}");
        assert!(st.again_in_s.is_some_and(|s| s <= 5), "{st:?}");
        let got = seen.lock_ok().clone();
        assert_eq!(got[0], "started");
        assert!(
            got.contains(&"hello/false".to_owned()) && got.contains(&"oops/true".to_owned()),
            "{got:?}"
        );
        assert!(
            got.last()
                .is_some_and(|l| l.starts_with("ended: ended (") && l.ends_with("oops")),
            "{got:?}"
        );
        let t = Instant::now();
        k.stop();
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "the wait cut short by the stop"
        );
    }

    /// Stopping closes its input first; a program that ends on that isn't killed.
    #[test]
    fn a_goodbye_on_closed_input() {
        let d = crate::testing::TempDir::new("keeper-goodbye");
        let mark = d.join("bye");
        let k = Keeper::start(
            ChildSpec::new("/bin/sh")
                .args([
                    "-c".to_owned(),
                    format!("cat >/dev/null; echo bye > {}", mark.display()),
                ])
                .stdin_goodbye(Duration::from_secs(2)),
        );
        std::thread::sleep(Duration::from_millis(300));
        assert!(k.state().up);
        k.stop();
        assert!(mark.exists(), "it said goodbye");
    }
}
