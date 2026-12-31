//! One program kept running ([`Keeper`]): started with [`spawn_owned`], started again
//! when it ends by the supervisor's rules, stopped when the keeper is.

use super::{
    BridgeState, NOT_STARTED_WAIT, RESTART_WINDOW, Runs, last_line, only_given_idn_env, read_lines,
    signal_of, spawn_owned, stop_many,
};
use crate::sync::LockOk as _;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often a running program is looked at.
const POLL: Duration = Duration::from_millis(100);
/// A program that ended: its last lines are waited for this long (the output's threads
/// finish reading).
const LINES_AFTER_END: Duration = Duration::from_millis(300);
/// How long a program that was killed has to be gone, before it is said that it isn't
/// ([`Keeper::wont_end`]).
const KILLED_WAIT: Duration = Duration::from_secs(3);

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
    talks: bool,
    silent_most: Option<Duration>,
    ready_within: Option<Duration>,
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
            talks: false,
            silent_most: None,
            ready_within: None,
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

    /// As [`stdin_goodbye`](Self::stdin_goodbye), and it is told things on that input while it
    /// runs, a line at a time ([`Kept::tell`], [`Keeper::tell`]).
    pub fn talks(mut self, wait: Duration) -> ChildSpec {
        self.talks = true;
        self.stdin_goodbye(wait)
    }

    /// A program that says something all the time, if only that it is alive: one from which no
    /// line came for `most`, counted from its first, hangs. It is killed, and started again
    /// like one that ended by itself.
    pub fn silent_most(mut self, most: Duration) -> ChildSpec {
        self.silent_most = Some(most);
        self
    }

    /// It has `most` from each start until its watch says that it is ready ([`Kept::ready`]):
    /// one that takes longer hangs, as [`silent_most`](Self::silent_most) has it. The watch can
    /// have it counted afresh ([`Kept::ready_anew`]).
    pub fn ready_within(mut self, most: Duration) -> ChildSpec {
        self.ready_within = Some(most);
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
    /// It said that it is ready, or what it waits for ([`Kept::ready`]).
    ready: AtomicBool,
    /// How long it has for that counts from now ([`Kept::ready_anew`]).
    anew: AtomicBool,
    /// It is to be ended, and started again ([`Kept::renew`]).
    renew: AtomicBool,
    /// It was killed and is still there.
    wont_end: AtomicBool,
    /// Lines for the run now ([`Kept::tell`]); gone, its input closes.
    lines: Mutex<Option<Sender<String>>>,
}

struct Now {
    up: bool,
    /// When it was started, or (not running) when it stopped.
    since: Instant,
    /// Its ends and restarts so far.
    runs: Runs,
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

    /// The run now is ready, or waits for something that has no limit: how long it had for
    /// that ([`ChildSpec::ready_within`]) counts no longer.
    pub fn ready(&self) {
        self.ready.store(true, Ordering::Relaxed);
    }

    /// The run now begins what [`ChildSpec::ready_within`] is for: it has all of that time from
    /// here on, whether it was ready before or not.
    pub fn ready_anew(&self) {
        self.anew.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
    }

    /// Kills the run now; its end is told like any other, and it is started again.
    pub fn renew(&self) {
        self.renew.store(true, Ordering::Relaxed);
    }

    /// Writes `line` to the input of a program that [talks](ChildSpec::talks), after those
    /// told before it: whether it runs to be told (one that ends just then may not have read
    /// it). Never waits for the program.
    pub fn tell(&self, line: String) -> bool {
        let lines = self.lines.lock_ok();
        lines.as_ref().is_some_and(|to| to.send(line).is_ok())
    }

    /// How it is doing.
    pub fn state(&self) -> BridgeState {
        let n = self.st.lock_ok();
        let st = BridgeState {
            up: n.up,
            for_s: n.since.elapsed().as_secs(),
            line: n.line.clone(),
            gave_up: n.runs.gave_up,
            again_in_s: n
                .next
                .filter(|_| !n.up)
                .map(|t| t.saturating_duration_since(Instant::now()).as_secs()),
            ..Default::default()
        };
        st.with_runs(&n.runs, RESTART_WINDOW, Instant::now())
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
                runs: Runs::new(),
                line: String::new(),
                line_err: false,
                next: None,
            }),
            well: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            anew: AtomicBool::new(false),
            renew: AtomicBool::new(false),
            wont_end: AtomicBool::new(false),
            lines: Mutex::new(None),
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

    /// See [`Kept::renew`].
    pub fn renew(&self) {
        self.kept.renew();
    }

    /// Whether its program was killed and, some seconds later, is still there: the system can't
    /// end it (it is held in a disk's or a graphics driver's own code).
    pub fn wont_end(&self) -> bool {
        self.kept.wont_end.load(Ordering::Relaxed)
    }

    /// See [`Kept::tell`].
    pub fn tell(&self, line: String) -> bool {
        self.kept.tell(line)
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

/// The lines heard of one run.
#[derive(Default)]
struct Heard {
    lines: AtomicU64,
    /// Of them, those being looked at now: until that is done no more are read, however many
    /// the program says.
    now: AtomicU32,
}

/// How long a run has said nothing. Counted in looks at it, not by the clock: a machine that
/// stood still as a whole makes no program silent.
#[derive(Default)]
struct Silence {
    lines: u64,
    lasts: Duration,
}

impl Silence {
    /// One look, [`POLL`] after the last: whether nothing came for `most`.
    fn look(&mut self, heard: &Heard, most: Duration) -> bool {
        let lines = heard.lines.load(Ordering::Acquire);
        if lines == 0 || lines != self.lines || heard.now.load(Ordering::Acquire) > 0 {
            (self.lines, self.lasts) = (lines, Duration::ZERO);
            return false;
        }
        self.lasts += POLL;
        self.lasts >= most
    }
}

/// The keeper's thread: runs the program until stopped.
fn keep(spec: &ChildSpec, kept: &Arc<Kept>) {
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
        kept.st.lock_ok().runs.starting();
        for said in [
            &kept.well,
            &kept.ready,
            &kept.anew,
            &kept.renew,
            &kept.wont_end,
        ] {
            said.store(false, Ordering::Relaxed);
        }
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
            n.line_err = false;
        }
        let mut stdin = child.stdin.take();
        if spec.talks
            && let Some(input) = stdin.take()
        {
            *kept.lines.lock_ok() = told_on(input);
        }
        tell(Event::Started);
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        let heard = Arc::new(Heard::default());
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
            let (k, h, w, prefix, tx, mask) = (
                kept.clone(),
                heard.clone(),
                spec.watch.clone(),
                spec.log_as.clone().filter(|_| error_output),
                done_tx.clone(),
                spec.mask.clone(),
            );
            read_lines(out, move |l| {
                h.now.fetch_add(1, Ordering::AcqRel);
                h.lines.fetch_add(1, Ordering::AcqRel);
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
                h.now.fetch_sub(1, Ordering::AcqRel);
                // (Held until the output ends: its drop says so.)
                let _held = &tx;
            });
        }
        drop(done_tx);
        let mut silence = Silence::default();
        let mut unready = Duration::ZERO;
        // (Why it was killed, and how long ago.)
        let mut killed: Option<(String, Duration)> = None;
        let mut too_long = || {
            if kept.renew.load(Ordering::Relaxed) {
                return Some("was ended to begin anew".to_owned());
            }
            if let Some(most) = spec.silent_most
                && silence.look(&heard, most)
            {
                let most = most.as_secs_f32();
                return Some(format!("hung (silent for {most} s) and was ended"));
            }
            let most = spec.ready_within?;
            // (First whether it is ready: where that was taken back, it counts anew.)
            let ready = kept.ready.load(Ordering::Acquire);
            if kept.anew.swap(false, Ordering::AcqRel) {
                unready = Duration::ZERO;
            }
            unready += POLL;
            (!ready && unready >= most).then(|| {
                let most = most.as_secs_f32();
                format!("hung (not ready within {most} s) and was ended")
            })
        };
        let status = loop {
            if kept.wait_stopped(POLL) {
                kept.lines.lock_ok().take();
                end(child, stdin, spec.goodbye);
                kept.st.lock_ok().up = false;
                return;
            }
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => match &mut killed {
                    Some((_, ago)) => {
                        *ago += POLL;
                        let still = *ago >= KILLED_WAIT;
                        kept.wont_end.store(still, Ordering::Relaxed);
                    }
                    None => {
                        if let Some(why) = too_long() {
                            killed = Some((why, Duration::ZERO));
                            // (Its end is seen at the next look.)
                            let _ = child.kill();
                        }
                    }
                },
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        kept.wont_end.store(false, Ordering::Relaxed);
        drop(stdin);
        kept.lines.lock_ok().take();
        // Its last words read: the output's threads end with its output, which drops
        // their senders (nothing is sent).
        let _ = done.recv_timeout(LINES_AFTER_END);
        let now = Instant::now();
        let code = status.and_then(|s| s.code());
        let well = kept.well.load(Ordering::Relaxed);
        let (wait, why) = {
            let mut n = kept.st.lock_ok();
            let wait = n.runs.ended(code, started.elapsed(), well, now);
            n.runs.ended_by_signal(status.as_ref().and_then(signal_of));
            n.up = false;
            n.since = now;
            n.next = Some(now + wait);
            let how = status.map_or_else(|| "its state unknown".to_owned(), |s| s.to_string());
            let why = match killed {
                Some((why, _)) => why,
                None if n.line.is_empty() => format!("ended ({how})"),
                None => format!("ended ({how}): {}", n.line),
            };
            (wait, why)
        };
        log(&format!("{why}; starting again in {} s", wait.as_secs()));
        tell(Event::Ended { why: &why });
        if kept.wait_stopped(wait) {
            return;
        }
    }
}

/// Where a program's `input` is told lines: written on a thread of its own, so a program that
/// doesn't read holds up nobody. The input closes once the sender is gone and what was told is
/// written.
fn told_on(mut input: ChildStdin) -> Option<Sender<String>> {
    use std::io::Write as _;
    let (to, lines) = std::sync::mpsc::channel::<String>();
    let started = std::thread::Builder::new()
        .name("idn-child-input".into())
        .spawn(move || {
            for mut line in lines {
                line.push('\n');
                if input.write_all(line.as_bytes()).is_err() {
                    return;
                }
            }
        });
    started.is_ok().then_some(to)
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

    /// A program that talks is told lines in their order, from its start on, and no more once
    /// it ended; its input closes as it is stopped.
    #[test]
    fn told_on_its_input() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let s = seen.clone();
        let script = "while read l; do echo \"got $l\"; [ \"$l\" = end ] && exit 3; done; echo bye";
        let k = Keeper::start(
            ChildSpec::new("/bin/sh")
                .args(["-c", script])
                .talks(Duration::from_secs(2))
                .watch(move |kept, e| match e {
                    Event::Started => assert!(kept.tell("first".into())),
                    Event::Line { text, .. } => s.lock_ok().push(text.to_owned()),
                    Event::Ended { .. } => assert!(!kept.tell("late".into())),
                }),
        );
        let within = Duration::from_secs(10);
        let has = |n: usize| crate::testing::wait_until(within, || seen.lock_ok().len() >= n);
        assert!(has(1), "{:?}", seen.lock_ok());
        assert!(k.tell("second".into()) && k.tell("end".into()));
        assert!(has(3), "{:?}", seen.lock_ok());
        assert!(crate::testing::wait_until(within, || !k.state().up));
        assert_eq!(seen.lock_ok()[..3], ["got first", "got second", "got end"]);
        k.stop();
    }

    /// Silence counts from the first line, afresh with each one, and not while a line is still
    /// being looked at.
    #[test]
    fn silence_is_counted_between_lines() {
        let (heard, mut s) = (Heard::default(), Silence::default());
        let most = POLL * 3;
        let mut looks = |heard: &Heard, n: u32| (0..n).fold(false, |_, _| s.look(heard, most));
        assert!(!looks(&heard, 50), "nothing said yet: it starts");
        heard.lines.store(1, Ordering::Release);
        assert!(!looks(&heard, 3));
        heard.lines.store(2, Ordering::Release);
        assert!(!looks(&heard, 3));
        heard.now.store(1, Ordering::Release);
        assert!(!looks(&heard, 50), "held up on this side");
        heard.now.store(0, Ordering::Release);
        assert!(!looks(&heard, 2));
        assert!(looks(&heard, 1));
    }

    /// A program that stops where it is, without ending, is ended once it was silent for so
    /// long, and its watch is told why.
    #[test]
    fn a_program_that_hangs_is_ended() {
        let ends = Arc::new(Mutex::new(Vec::<String>::new()));
        let e = ends.clone();
        let k = Keeper::start(
            ChildSpec::new("/bin/sh")
                .args(["-c", "echo here; kill -STOP $$"])
                .silent_most(Duration::from_millis(500))
                .watch(move |kept, what| {
                    if let Event::Ended { why } = what {
                        let exit = kept.state().last_exit.unwrap_or_default();
                        e.lock_ok().push(format!("{why}; {exit}"));
                    }
                }),
        );
        let within = Duration::from_secs(10);
        assert!(crate::testing::wait_until(within, || !ends
            .lock_ok()
            .is_empty()));
        k.stop();
        let ends = ends.lock_ok();
        assert_eq!(ends[0], "hung (silent for 0.5 s) and was ended; signal 9");
    }

    /// A program that never says it is ready is ended after its time, one that is ready isn't;
    /// one that is to begin anew is ended and started again.
    #[test]
    fn one_never_ready_is_ended() {
        let run = |ready: bool| {
            let ends = Arc::new(Mutex::new(Vec::<String>::new()));
            let e = ends.clone();
            let k = Keeper::start(
                ChildSpec::new("/bin/sh")
                    .args(["-c", "echo here; exec sleep 60"])
                    .ready_within(Duration::from_millis(500))
                    .watch(move |kept, what| match what {
                        Event::Line { .. } if ready => kept.ready(),
                        Event::Ended { why } => e.lock_ok().push(why.to_owned()),
                        _ => {}
                    }),
            );
            (k, ends)
        };
        let within = Duration::from_secs(10);
        let (k, ends) = run(false);
        assert!(crate::testing::wait_until(within, || !ends
            .lock_ok()
            .is_empty()));
        assert_eq!(
            ends.lock_ok()[0],
            "hung (not ready within 0.5 s) and was ended"
        );
        k.stop();
        let (k, ends) = run(true);
        std::thread::sleep(Duration::from_millis(1500));
        assert!(ends.lock_ok().is_empty() && !k.wont_end());
        k.renew();
        assert!(crate::testing::wait_until(within, || !ends
            .lock_ok()
            .is_empty()));
        assert_eq!(ends.lock_ok()[0], "was ended to begin anew");
        k.stop();
    }

    /// The time to be ready counts afresh from where the watch says so, also for one that was
    /// ready before.
    #[test]
    fn the_time_to_be_ready_counts_anew() {
        let ends = Arc::new(Mutex::new(Vec::<String>::new()));
        let begun = Arc::new(Mutex::new(None::<Instant>));
        let (e, b) = (ends.clone(), begun.clone());
        let k = Keeper::start(
            ChildSpec::new("/bin/sh")
                .args(["-c", "echo waits; sleep 2; echo begins; exec sleep 60"])
                .ready_within(Duration::from_secs(1))
                .watch(move |kept, what| match what {
                    Event::Line { text: "waits", .. } => kept.ready(),
                    Event::Line { .. } => {
                        b.lock_ok().get_or_insert_with(Instant::now);
                        kept.ready_anew();
                    }
                    Event::Ended { why } => e
                        .lock_ok()
                        .push(format!("{:?} {why}", b.lock_ok().map(|b| b.elapsed()))),
                    Event::Started => {}
                }),
        );
        let within = Duration::from_secs(20);
        assert!(crate::testing::wait_until(within, || !ends
            .lock_ok()
            .is_empty()));
        let lasted = begun.lock_ok().expect("it began").elapsed();
        let ended = ends.lock_ok()[0].clone();
        assert!(ended.contains("not ready within 1 s"), "{ended}");
        assert!(lasted >= Duration::from_millis(900), "{ended}");
        k.stop();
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
        // (A busy machine may take a while to start it.)
        let began = Instant::now();
        while !k.state().up && began.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(k.state().up);
        std::thread::sleep(Duration::from_millis(300));
        k.stop();
        assert!(mark.exists(), "it said goodbye");
    }
}
