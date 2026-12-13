//! IDN as an ordinary microphone and speaker on Linux (spec/extensions/idn-node.md
//! §N.14.3): a virtual device made in the desktop's sound server, PipeWire or
//! PulseAudio, through its PulseAudio interface (`pactl`), so nothing extra is linked or
//! installed. Programs pick "IDN Microphone" as their microphone, or play into "IDN
//! Speaker"; this process plays into the one and records the other through ALSA's
//! `pipewire` (or `pulse`) device, aimed at it by the environment ([`aim_env`]). The
//! environment is set once, when the program starts and has one thread (`idn audio`'s
//! first step, from its arguments), and never changed after.
//!
//! The device lasts as long as the [`VirtualDevice`]; one left behind by a process that
//! was killed is replaced when the next one with its name is made.
//!
//! Also what the desktop plays (`DesktopSound`, a capture's `loopback`): the default
//! output's monitor, recorded by the sound server's own tool `parec` in a child process
//! and read from its output, so this process's environment is never changed; started
//! again when it ends while running.

use crate::capture::{State, Work};
use idn_common::cmd::RunWithin as _;
use idn_common::sync::LockOk as _;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead as _, Read as _};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Which way the device goes, as programs see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualKind {
    /// A microphone programs record from; this process plays into it.
    Microphone,
    /// A speaker programs play into; this process records it.
    Speaker,
}

/// A virtual device in the sound server; removed when dropped.
#[derive(Debug)]
pub struct VirtualDevice {
    modules: Mutex<Vec<u32>>,
    /// The node's name (`idn_microphone`).
    pub node: String,
    /// What programs show (`IDN Microphone`).
    pub description: String,
    /// The ALSA device this process opens to reach it (`pipewire` or `pulse`).
    pub alsa_device: &'static str,
    pipewire: bool,
}

/// The environment that aims this process's ALSA `pipewire` and `pulse` devices at the
/// virtual device `node` of `kind`. For both sound servers: it is set before it is known
/// which one runs (finding out takes `pactl`), and each server's ALSA device reads its
/// own variables only (`PIPEWIRE_…` or `PULSE_…`).
pub fn aim_env(kind: VirtualKind, node: &str) -> Vec<(&'static str, String)> {
    match kind {
        // PipeWire: the node itself. PulseAudio: the hidden sink whose monitor is the
        // microphone.
        VirtualKind::Microphone => vec![
            ("PIPEWIRE_NODE", node.to_owned()),
            ("PULSE_SINK", format!("{node}_in")),
        ],
        // Record what is played into the sink (its monitor).
        VirtualKind::Speaker => vec![
            ("PIPEWIRE_NODE", node.to_owned()),
            ("PIPEWIRE_PROPS", "{ stream.capture.sink=true }".to_owned()),
            ("PULSE_SOURCE", format!("{node}.monitor")),
        ],
    }
}

/// Every variable [`aim_env`] sets.
const AIM_VARS: [&str; 4] = [
    "PIPEWIRE_NODE",
    "PIPEWIRE_PROPS",
    "PULSE_SINK",
    "PULSE_SOURCE",
];

/// `cmd` without this process's aim ([`aim_env`]): the sound server's tools it runs
/// (`pactl`, `pw-dump`, `pw-link`, `parec`) act on what they are told, never on the
/// virtual device this process is aimed at.
pub(crate) fn without_aim(cmd: &mut Command) -> &mut Command {
    for k in AIM_VARS {
        cmd.env_remove(k);
    }
    cmd
}

/// What is wrong with this process's aim at the virtual device `node` of `kind`, `var`
/// reading its environment: a variable of [`aim_env`]'s unset or different. `None`: it is
/// aimed there.
pub(crate) fn aim_mismatch(
    kind: VirtualKind,
    node: &str,
    var: impl Fn(&str) -> Option<OsString>,
) -> Option<String> {
    aim_env(kind, node).into_iter().find_map(|(k, want)| {
        let have = var(k);
        (have.as_deref() != Some(OsStr::new(want.as_str()))).then(|| {
            format!(
                "this process's sound isn't aimed at {node:?}: {k} is {}, not {want:?} (it is set when the program starts, from its arguments)",
                have.map_or("unset".to_owned(), |h| format!("{:?}", h.to_string_lossy()))
            )
        })
    })
}

fn pactl(args: &[&str]) -> io::Result<String> {
    let out = without_aim(Command::new("pactl").args(args)).output_within(std::time::Duration::from_secs(5)).map_err(|e| {
        io::Error::new(e.kind(), format!("pactl: {e} (the desktop's sound server, PipeWire or PulseAudio, and pactl are needed)"))
    })?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "pactl {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// How long a starting `parec` is given to send its first sound or end (one the sound
/// server refuses ends at once); past it the capture runs on, its health saying whether
/// sound comes.
const START_WAIT: Duration = Duration::from_secs(2);
/// The first lines of the tool's errors kept for its error message.
const ERR_LINES: usize = 4;
/// The wait before a `parec` that ended while running is started again; doubled at each
/// end that follows, up to [`REOPEN_MOST`].
const REOPEN_FIRST: Duration = Duration::from_secs(1);
/// The longest wait between starts while it keeps ending.
const REOPEN_MOST: Duration = Duration::from_secs(10);
/// A run that brought sound for this long ended by chance, not by a fault that repeats:
/// the wait after it is [`REOPEN_FIRST`] again.
const RAN_WELL: Duration = Duration::from_secs(30);
/// How long a tool that closed its output is given to exit before it is stopped.
const REAP_WAIT: Duration = Duration::from_secs(1);
/// At most one line this often for starts that end again without sound (the sound server
/// gone for a while); an end after sound is said at once.
const RETRY_LINES: Duration = Duration::from_secs(60);

/// `parec`'s arguments: the default output's monitor (`@DEFAULT_MONITOR@`, both sound
/// servers' name for it), raw 32-bit float little-endian samples at `rate` with
/// `channels`, and a latency of `frames` (the device period a sound card would get).
pub(crate) fn parec_args(rate: u32, channels: u16, frames: u32) -> Vec<String> {
    let frame_bytes = 4 * u64::from(channels.max(1));
    vec![
        "--device=@DEFAULT_MONITOR@".into(),
        "--raw".into(),
        "--format=float32le".into(),
        format!("--rate={rate}"),
        format!("--channels={}", channels.max(1)),
        format!("--latency={}", u64::from(frames.max(1)) * frame_bytes),
        // How it shows in the desktop's sound settings.
        "--client-name=IDN".into(),
        "--stream-name=IDN desktop sound".into(),
    ]
}

/// Of the `filled` bytes at the start of `buf` (32-bit float little-endian samples,
/// `frame` bytes a frame), the whole frames' samples into `out` (cleared first). The bytes
/// of a frame the read cut short are moved to the start of `buf`, for the next read to
/// complete; how many there are.
pub(crate) fn whole_frames(
    buf: &mut [u8],
    filled: usize,
    frame: usize,
    out: &mut Vec<f32>,
) -> usize {
    out.clear();
    let frame = frame.max(4);
    let filled = filled.min(buf.len());
    let whole = filled / frame * frame;
    out.extend(
        buf[..whole]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
    );
    buf.copy_within(whole..filled, 0);
    filled - whole
}

/// The waits before a `parec` that ended is started again: 1 s, doubling, at most 10 s.
fn reopen_waits() -> idn_common::backoff::Backoff {
    idn_common::backoff::Backoff::new(REOPEN_FIRST, REOPEN_MOST)
}

/// The wait before the next start, after a run that lasted `ran` and brought sound
/// (`sound`) or not: one that ran well starts the waits again from the first.
fn reopen_wait(
    waits: &mut idn_common::backoff::Backoff,
    ran: Duration,
    sound: bool,
) -> Duration {
    if sound && ran >= RAN_WELL {
        waits.reset();
    }
    waits.next()
}

/// What the desktop plays on Linux: the default output's monitor, followed when the
/// default changes, recorded by `parec` (the PulseAudio utilities', which PipeWire's
/// PulseAudio interface serves too) in a child process. A thread reads its output and
/// hands the frames to the capture's work, as a sound card's callback does. A `parec`
/// that ends while running (killed, the sound server restarted) is collected and started
/// again after a pause ([`reopen_waits`]); the end is reported as a device's error, so the
/// status goes Lost until sound comes again. Stopped when dropped: the child by its
/// process id, then the thread joined.
pub(crate) struct DesktopSound {
    /// The running tool, `None` between runs. Started under this lock only while not
    /// stopping, so a stop finds every child there is to stop.
    child: Arc<Mutex<Option<Child>>>,
    stop: Arc<AtomicBool>,
    /// Dropped to end the pause between runs at once.
    wake: Option<mpsc::Sender<()>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

/// The start's answer, while it waits: `Ok` sound came, `Err` the tool ended (why, with
/// its first lines of errors). Taken by whichever of the start and the reader is first,
/// so that an end is told once.
type Answer = Arc<Mutex<Option<mpsc::Sender<Result<(), String>>>>>;

/// One run of the tool: its output, and its first lines of errors, kept by a thread of
/// their own that says on `errors_done` when its error output has closed.
struct Run {
    out: ChildStdout,
    lines: Arc<Mutex<Vec<String>>>,
    errors_done: mpsc::Receiver<()>,
    errors: std::thread::JoinHandle<()>,
}

/// Starts the tool (`cmd`, named `tool`) into `slot`, unless the capture is stopping
/// (`None`: checked under the slot's lock, so a stop either finds the child or none is
/// started). An error when it can't start.
fn spawn_run(
    cmd: &mut Command,
    tool: &str,
    slot: &Mutex<Option<Child>>,
    stop: &AtomicBool,
) -> io::Result<Option<Run>> {
    let mut s = slot.lock_ok();
    if stop.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let mut child = cmd.spawn().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "{tool}: {e} (the desktop's sound server, PipeWire or PulseAudio, and {tool} from the PulseAudio utilities are needed)"
            ),
        )
    })?;
    let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) else {
        stop_child(&mut child);
        return Err(io::Error::other(format!("{tool}: no pipes")));
    };
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let (done_tx, errors_done) = mpsc::channel::<()>();
    let l = lines.clone();
    let errors = match std::thread::Builder::new()
        .name("idn-desktop-sound-err".into())
        .spawn(move || read_errors(err, &l, done_tx))
    {
        Ok(t) => t,
        Err(e) => {
            stop_child(&mut child);
            return Err(e);
        }
    };
    *s = Some(child);
    Ok(Some(Run {
        out,
        lines,
        errors_done,
        errors,
    }))
}

/// The ended tool's exit, collected so that no finished process is left behind: it has
/// closed its output, so it is ending; one still running after [`REAP_WAIT`] is stopped
/// (`None`, as when there is none).
fn reap(slot: &Mutex<Option<Child>>) -> Option<ExitStatus> {
    let end = Instant::now() + REAP_WAIT;
    loop {
        {
            let mut s = slot.lock_ok();
            let c = s.as_mut()?;
            match c.try_wait() {
                Ok(Some(st)) => {
                    *s = None;
                    return Some(st);
                }
                Ok(None) if Instant::now() < end => {}
                _ => {
                    stop_child(c);
                    *s = None;
                    return None;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl DesktopSound {
    /// Starts `parec` at `rate` with `channels`, `frames` a read (the device period), into
    /// `work`. An error when it can't start or ends at once (no sound server, the tool
    /// missing), with its first lines of errors.
    pub(crate) fn start(
        rate: u32,
        channels: u16,
        frames: u32,
        work: Work,
        state: Arc<State>,
    ) -> io::Result<DesktopSound> {
        let mut cmd = Command::new("parec");
        cmd.args(parec_args(rate, channels, frames));
        Self::start_with(cmd, channels, frames, work, state)
    }

    /// [`start`](Self::start) with the tool's command given (the tests' stand-ins).
    fn start_with(
        mut cmd: Command,
        channels: u16,
        frames: u32,
        work: Work,
        state: Arc<State>,
    ) -> io::Result<DesktopSound> {
        let tool = cmd.get_program().to_string_lossy().into_owned();
        // Set on the child alone: its messages in English (a device's health is told
        // from their words), and no aim of this process's (an IDN Speaker's
        // `PULSE_SOURCE` among them, [`aim_env`]) reaching it.
        without_aim(&mut cmd)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = Arc::new(Mutex::new(None::<Child>));
        let stop = Arc::new(AtomicBool::new(false));
        let first = spawn_run(&mut cmd, &tool, &child, &stop)?
            .ok_or_else(|| io::Error::other(format!("{tool}: stopped")))?;
        let (wake, woken) = mpsc::channel::<()>();
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let answer: Answer = Arc::new(Mutex::new(Some(tx)));
        let reader = {
            let (stop, answer, child, tool) =
                (stop.clone(), answer.clone(), child.clone(), tool.clone());
            std::thread::Builder::new()
                .name("idn-desktop-sound".into())
                .spawn(move || {
                    let r = Reader {
                        tool,
                        channels,
                        frames,
                        stop,
                        answer,
                        child,
                        woken,
                        state,
                    };
                    r.run(cmd, first, work)
                })
        };
        let reader = match reader {
            Ok(t) => t,
            Err(e) => {
                // (Its output and its error thread went with the closure.)
                if let Some(c) = child.lock_ok().as_mut() {
                    stop_child(c);
                }
                return Err(e);
            }
        };
        let answered = match rx.recv_timeout(START_WAIT) {
            Ok(a) => Some(a),
            Err(_) => {
                // No longer waiting: an end the reader sees from now on, it reports. One
                // it sent before this is in the channel.
                answer.lock_ok().take();
                rx.try_recv().ok()
            }
        };
        match answered {
            Some(Err(text)) => {
                // Ended at start: its exit and its first lines of errors (the reader has
                // collected it and stopped).
                stop.store(true, Ordering::Relaxed);
                let _ = reader.join();
                if let Some(c) = child.lock_ok().as_mut() {
                    stop_child(c);
                }
                return Err(io::Error::other(text));
            }
            None => idn_open_protocol::log::log(&format!(
                "audio capture: no sound from {tool} within {} s; going on",
                START_WAIT.as_secs()
            )),
            Some(Ok(())) => {}
        }
        Ok(DesktopSound {
            child,
            stop,
            wake: Some(wake),
            reader: Some(reader),
        })
    }

    /// The running tool's process id (`None` between runs).
    #[cfg(test)]
    fn child_id(&self) -> Option<u32> {
        self.child.lock_ok().as_ref().map(Child::id)
    }
}

impl Drop for DesktopSound {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // A pause between runs ends at once.
        drop(self.wake.take());
        // Its output closes with it: the reader's read ends, the reader sees `stop` and
        // collects its exit. (No new one is started once `stop` is set.)
        if let Some(c) = self.child.lock_ok().as_mut() {
            let _ = c.kill();
        }
        if let Some(t) = self.reader.take() {
            let _ = t.join();
        }
        // Whatever the reader left (it panicked): stopped and collected.
        if let Some(c) = self.child.lock_ok().as_mut() {
            stop_child(c);
        }
    }
}

/// The reader thread's part.
struct Reader {
    tool: String,
    channels: u16,
    frames: u32,
    stop: Arc<AtomicBool>,
    answer: Answer,
    child: Arc<Mutex<Option<Child>>>,
    /// Disconnected when the capture stops (the pause between runs ends).
    woken: mpsc::Receiver<()>,
    state: Arc<State>,
}

impl Reader {
    /// Runs the tool until the capture stops: each run's sound into `work`; a run that
    /// ends not asked for (`stop`) is collected, reported as a device's error is, so the
    /// capture's health says it lost its sound, and `cmd` started again after a pause
    /// ([`reopen_wait`]). One that ends while the start still waits is the start's to
    /// report, and not started again.
    fn run(self, mut cmd: Command, first: Run, mut work: Work) {
        idn_common::rt::audio_this_thread_quick();
        let mut waits = reopen_waits();
        let mut retries = idn_open_protocol::log::Throttle::new(RETRY_LINES);
        let (mut next, mut reopened) = (Ok(first), false);
        loop {
            let began = Instant::now();
            let (text, sound) = match next {
                Ok(r) => {
                    let (sound, failed) = self.read(r.out, &mut work, reopened);
                    let status = reap(&self.child);
                    // (Its error thread, not waited for, ends when its error output
                    // closes: one a process it started still holds doesn't hold the stop.)
                    if self.stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // Its last words, once its error output closes too.
                    let closed = r.errors_done.recv_timeout(Duration::from_millis(500));
                    let how = match (failed, status) {
                        (Some(e), _) => format!("failed: {e}"),
                        (None, Some(s)) => format!("ended ({s})"),
                        (None, None) => "ended".to_owned(),
                    };
                    let text = ended_text(&self.tool, &how, &r.lines.lock_ok());
                    if closed.is_ok() {
                        let _ = r.errors.join();
                    }
                    (text, sound)
                }
                Err(e) => (format!("desktop sound: {e}"), false),
            };
            if let Some(tx) = self.answer.lock_ok().take() {
                // Still starting: the start says why.
                let _ = tx.send(Err(text));
                return;
            }
            let wait = reopen_wait(&mut waits, began.elapsed(), sound);
            // (Its words before its count: whoever sees the count finds them.)
            self.state.health.error(text.clone());
            self.state.error();
            let line = format!(
                "audio capture: {text}; starting it again in {} s",
                wait.as_secs()
            );
            // An end after sound at once; starts that end again without sound at most
            // once a minute.
            if sound {
                idn_open_protocol::log::log(&line);
            } else {
                retries.log(&line, "ends without sound");
            }
            // The pause; the capture's stop ends it at once.
            if !matches!(
                self.woken.recv_timeout(wait),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                return;
            }
            next = match spawn_run(&mut cmd, &self.tool, &self.child, &self.stop) {
                Ok(Some(r)) => Ok(r),
                Ok(None) => return,
                Err(e) => Err(e),
            };
            reopened = true;
        }
    }

    /// Reads whole frames from one run's output `out` into `work` until it ends: whether
    /// sound came, and the read's error if one ended it. Its first sound answers a start
    /// that still waits, or (`reopened`) is said as the sound back.
    fn read(
        &self,
        mut out: ChildStdout,
        work: &mut Work,
        reopened: bool,
    ) -> (bool, Option<String>) {
        let frame = 4 * usize::from(self.channels.max(1));
        // A device period's frames a read at most, as a sound card's callback brings.
        let mut buf = vec![0u8; self.frames.max(1) as usize * frame];
        let mut samples: Vec<f32> = Vec::with_capacity(buf.len() / 4);
        let (mut have, mut sound) = (0usize, false);
        let failed = loop {
            match out.read(&mut buf[have..]) {
                Ok(0) => break None,
                Ok(n) => {
                    have = whole_frames(&mut buf, have + n, frame, &mut samples);
                    if samples.is_empty() {
                        continue;
                    }
                    if !sound {
                        sound = true;
                        if let Some(tx) = self.answer.lock_ok().take() {
                            let _ = tx.send(Ok(()));
                        } else if reopened {
                            idn_open_protocol::log::log(&format!(
                                "audio capture: desktop sound: {} started again, sound coming",
                                self.tool
                            ));
                        }
                    }
                    work.feed(&samples[..]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => break Some(e.to_string()),
            }
        };
        (sound, failed)
    }
}

/// Keeps the tool's first [`ERR_LINES`] lines of errors in `lines`, reading on until its
/// error output closes (a full pipe would stop it), then says so on `done`.
fn read_errors(err: ChildStderr, lines: &Mutex<Vec<String>>, done: mpsc::Sender<()>) {
    let mut r = io::BufReader::new(err);
    let mut line = Vec::new();
    loop {
        line.clear();
        match r.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let t = String::from_utf8_lossy(&line).trim().to_owned();
                let mut l = lines.lock_ok();
                if !t.is_empty() && l.len() < ERR_LINES {
                    l.push(t);
                }
            }
        }
    }
    let _ = done.send(());
}

/// Why the desktop's sound stopped, for people: `how` it stopped and the tool's first
/// lines of errors.
fn ended_text(tool: &str, how: &str, lines: &[String]) -> String {
    let mut t = format!("desktop sound: {tool} {how}");
    if !lines.is_empty() {
        t.push_str(": ");
        t.push_str(&lines.join("; "));
    }
    t
}

/// Stops the child by its process id (`kill`: this process alone, not a group) and
/// collects its exit.
fn stop_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// `IDN Microphone` → `idn_microphone`.
pub fn node_name(description: &str) -> String {
    let mut n: String = description
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    while n.contains("__") {
        n = n.replace("__", "_");
    }
    n.trim_matches('_').to_owned()
}

/// The PulseAudio interface's channel map for `n` channels.
fn channel_map(n: u16) -> String {
    match n {
        1 => "mono".into(),
        2 => "front-left,front-right".into(),
        _ => (0..n)
            .map(|i| format!("aux{i}"))
            .collect::<Vec<_>>()
            .join(","),
    }
}

/// A device's properties as one module argument, `key` (`sink_properties` or
/// `source_properties`): its description, as programs show it. The whole value is in
/// single quotes and the description in double quotes within it, which both sound
/// servers read alike: each reads a module's arguments as `key=value` pairs split at
/// spaces, a value quoted with `'` or `"` kept whole (PulseAudio's module arguments, and
/// `pipewire-pulse`'s reading of them), then this value again as `key=value` pairs, the
/// description quoted. Unquoted, `pipewire-pulse` cut it at the description's first
/// space: a sink described as "IDN", the rest a stray property, and the microphone's
/// media class lost with it (lab item 718). The description has no quote or backslash
/// ([`VirtualDevice::create`] refuses them).
fn props_arg(key: &str, description: &str) -> String {
    format!("{key}='device.description=\"{description}\"'")
}

/// The modules that make the device, in order: each its module and arguments for
/// `pactl load-module` (which joins them with spaces into the one string the sound server
/// reads). On PipeWire one null sink, of media class `Audio/Source/Virtual` for a
/// microphone (programs list it as one; a module argument PipeWire's null sink takes and
/// PulseAudio's refuses); on PulseAudio a speaker's null sink, or for a microphone a
/// hidden null sink and its monitor remapped as a source.
fn module_args(
    kind: VirtualKind,
    pipewire: bool,
    node: &str,
    description: &str,
    channels: u16,
) -> Vec<Vec<String>> {
    let map = format!("channel_map={}", channel_map(channels.clamp(1, 32)));
    let null_sink = |name: &str, description: &str| {
        vec![
            "module-null-sink".to_owned(),
            format!("sink_name={name}"),
            props_arg("sink_properties", description),
        ]
    };
    match (kind, pipewire) {
        (VirtualKind::Microphone, true) => {
            let mut m = null_sink(node, description);
            m.push("media.class=Audio/Source/Virtual".to_owned());
            m.push(map);
            vec![m]
        }
        (VirtualKind::Microphone, false) => {
            let mut hidden =
                null_sink(&format!("{node}_in"), &format!("{description} (input)"));
            hidden.push(map.clone());
            let source = vec![
                "module-remap-source".to_owned(),
                format!("master={node}_in.monitor"),
                format!("source_name={node}"),
                props_arg("source_properties", description),
                map,
            ];
            vec![hidden, source]
        }
        (VirtualKind::Speaker, _) => {
            let mut m = null_sink(node, description);
            m.push(map);
            vec![m]
        }
    }
}

impl VirtualDevice {
    /// Makes the device: `description` as programs show it, `channels` of them. This
    /// process must be aimed at it already ([`aim_env`], set when `idn audio` starts): an
    /// error otherwise, before anything is made, rather than sound sent to another device.
    pub fn create(kind: VirtualKind, description: &str, channels: u16) -> io::Result<Self> {
        if description.is_empty() || description.contains(['"', '\'', '\\', '\n']) {
            return Err(io::Error::other(format!(
                "{description:?}: not a name for a sound device"
            )));
        }
        let node = node_name(description);
        if node.is_empty() {
            return Err(io::Error::other(format!(
                "{description:?}: not a name for a sound device"
            )));
        }
        if let Some(e) = aim_mismatch(kind, &node, |k| std::env::var_os(k)) {
            return Err(io::Error::other(e));
        }
        let info = pactl(&["info"])?;
        let pipewire = info.contains("PipeWire");
        remove_stale(&node);
        let mut modules = Vec::new();
        for args in module_args(kind, pipewire, &node, description, channels) {
            let mut a = vec!["load-module"];
            a.extend(args.iter().map(String::as_str));
            let loaded = pactl(&a).and_then(|out| {
                out.trim()
                    .parse::<u32>()
                    .map_err(|_| io::Error::other("pactl load-module: no module number"))
            });
            match loaded {
                Ok(m) => modules.push(m),
                Err(e) => {
                    // (What was loaded before it taken out again.)
                    for m in modules.iter().rev() {
                        let _ = pactl(&["unload-module", &m.to_string()]);
                    }
                    return Err(e);
                }
            }
        }
        Ok(VirtualDevice {
            modules: Mutex::new(modules),
            node,
            description: description.to_owned(),
            alsa_device: if pipewire { "pipewire" } else { "pulse" },
            pipewire,
        })
    }

    /// The sound server is PipeWire (else PulseAudio).
    pub fn pipewire(&self) -> bool {
        self.pipewire
    }
}

/// Removes devices of this name a killed process left behind.
fn remove_stale(node: &str) {
    let Ok(list) = pactl(&["list", "short", "modules"]) else {
        return;
    };
    let names = [
        format!("sink_name={node} "),
        format!("sink_name={node}_in "),
        format!("source_name={node} "),
    ];
    for line in list.lines() {
        let mut f = line.split('\t');
        let (Some(id), Some(_), Some(args)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let args = format!("{args} ");
        if names.iter().any(|n| args.contains(n.as_str())) {
            let _ = pactl(&["unload-module", id]);
        }
    }
}

impl VirtualDevice {
    /// Removes the device now (also when dropped; for a process about to exit).
    pub fn remove(&self) {
        let mut ms = self.modules.lock_ok();
        for m in ms.drain(..).rev() {
            let _ = pactl(&["unload-module", &m.to_string()]);
        }
    }
}

impl Drop for VirtualDevice {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_channel_maps() {
        assert_eq!(node_name("IDN Microphone"), "idn_microphone");
        assert_eq!(node_name("  Booth mic #2 "), "booth_mic_2");
        assert_eq!(channel_map(1), "mono");
        assert_eq!(channel_map(4), "aux0,aux1,aux2,aux3");
    }

    /// Each sound server's modules and their arguments, as `pactl load-module` is given
    /// them.
    #[test]
    fn module_arguments() {
        let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            module_args(VirtualKind::Microphone, true, "idn_microphone", "IDN Microphone", 2),
            [s(&[
                "module-null-sink",
                "sink_name=idn_microphone",
                "sink_properties='device.description=\"IDN Microphone\"'",
                "media.class=Audio/Source/Virtual",
                "channel_map=front-left,front-right",
            ])]
        );
        assert_eq!(
            module_args(VirtualKind::Microphone, false, "idn_microphone", "IDN Microphone", 1),
            [
                s(&[
                    "module-null-sink",
                    "sink_name=idn_microphone_in",
                    "sink_properties='device.description=\"IDN Microphone (input)\"'",
                    "channel_map=mono",
                ]),
                s(&[
                    "module-remap-source",
                    "master=idn_microphone_in.monitor",
                    "source_name=idn_microphone",
                    "source_properties='device.description=\"IDN Microphone\"'",
                    "channel_map=mono",
                ]),
            ]
        );
        for pipewire in [true, false] {
            assert_eq!(
                module_args(VirtualKind::Speaker, pipewire, "idn_speaker", "IDN Speaker", 2),
                [s(&[
                    "module-null-sink",
                    "sink_name=idn_speaker",
                    "sink_properties='device.description=\"IDN Speaker\"'",
                    "channel_map=front-left,front-right",
                ])]
            );
        }
    }

    /// A module's argument string read as the sound servers read it: `key=value` pairs
    /// split at spaces, a value in `'` or `"` up to the matching quote (to the end when
    /// there is none), else up to the next space; a key runs to the next `=`, spaces and
    /// all (`pipewire-pulse`'s reading; PulseAudio refuses such a key).
    fn read_args(s: &str) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut rest = s;
        loop {
            rest = rest.trim_start();
            let Some(eq) = rest.find('=') else {
                break;
            };
            let key = rest[..eq].to_owned();
            let v = &rest[eq + 1..];
            let (value, after) = match v.chars().next() {
                Some(q @ ('\'' | '"')) => {
                    let v = &v[1..];
                    v.find(q).map_or((v, ""), |e| (&v[..e], &v[e + 1..]))
                }
                _ => v
                    .find(char::is_whitespace)
                    .map_or((v, ""), |e| (&v[..e], &v[e..])),
            };
            out.push((key, value.to_owned()));
            rest = after;
        }
        out
    }

    fn arg(pairs: &[(String, String)], key: &str) -> Option<String> {
        pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    /// A description with spaces comes through both readings whole (the module's
    /// arguments, then its properties), every key a plain name, and the PipeWire
    /// microphone keeps its media class. The form before is cut at the space, as the lab
    /// saw on PipeWire 1.6.2 (lab item 718).
    #[test]
    fn descriptions_with_spaces_come_through_whole() {
        for (kind, pipewire) in [
            (VirtualKind::Microphone, true),
            (VirtualKind::Microphone, false),
            (VirtualKind::Speaker, true),
            (VirtualKind::Speaker, false),
        ] {
            for m in module_args(kind, pipewire, "idn_capture_my_app", "IDN capture: My App", 2) {
                // (As `pactl` joins them.)
                let line = m[1..].join(" ");
                let args = read_args(&line);
                assert_eq!(args.len(), m.len() - 1, "{line}");
                for (k, _) in &args {
                    assert!(!k.contains([' ', '"', '\'']), "{k:?} in {line}");
                }
                let props = arg(&args, "sink_properties")
                    .or_else(|| arg(&args, "source_properties"))
                    .expect("properties");
                let d = arg(&read_args(&props), "device.description").expect("description");
                assert!(
                    d == "IDN capture: My App" || d == "IDN capture: My App (input)",
                    "{d:?} from {line}"
                );
                assert_eq!(
                    arg(&args, "media.class").as_deref(),
                    (kind == VirtualKind::Microphone && pipewire).then_some("Audio/Source/Virtual"),
                    "{line}"
                );
            }
        }
        let before = read_args(
            "sink_name=idn_microphone sink_properties=device.description=\"IDN Microphone\" media.class=Audio/Source/Virtual",
        );
        let props = arg(&before, "sink_properties").expect("properties");
        assert_eq!(
            arg(&read_args(&props), "device.description").as_deref(),
            Some("IDN")
        );
        assert_eq!(arg(&before, "media.class"), None);
    }

    fn vars(p: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        p.iter().map(|(k, v)| (*k, (*v).to_owned())).collect()
    }

    /// The aim for each kind, both sound servers' variables, as `aim()` set them one
    /// server at a time before.
    #[test]
    fn the_aim_for_each_kind() {
        assert_eq!(
            aim_env(VirtualKind::Microphone, "idn_microphone"),
            vars(&[
                ("PIPEWIRE_NODE", "idn_microphone"),
                ("PULSE_SINK", "idn_microphone_in"),
            ])
        );
        assert_eq!(
            aim_env(VirtualKind::Speaker, "idn_speaker"),
            vars(&[
                ("PIPEWIRE_NODE", "idn_speaker"),
                ("PIPEWIRE_PROPS", "{ stream.capture.sink=true }"),
                ("PULSE_SOURCE", "idn_speaker.monitor"),
            ])
        );
        // Every variable set is one the tools' commands are kept from.
        for kind in [VirtualKind::Microphone, VirtualKind::Speaker] {
            for (k, _) in aim_env(kind, "x") {
                assert!(AIM_VARS.contains(&k), "{k}");
            }
        }
    }

    /// A tool's command has every variable of the aim taken out (its own alone).
    #[test]
    fn tools_run_without_the_aim() {
        let mut c = Command::new("pactl");
        without_aim(&mut c);
        let removed: Vec<String> = c
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        for k in AIM_VARS {
            assert!(removed.iter().any(|r| r == k), "{k}: {removed:?}");
        }
    }

    /// A device is made only where the process is aimed: every variable as the aim has
    /// it; one unset or for another device is said.
    #[test]
    fn a_device_needs_the_aim_at_it() {
        let env = |set: Vec<(&'static str, String)>| {
            move |k: &str| {
                set.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let mic = aim_env(VirtualKind::Microphone, "idn_microphone");
        assert_eq!(
            aim_mismatch(VirtualKind::Microphone, "idn_microphone", env(mic.clone())),
            None
        );
        let e = aim_mismatch(VirtualKind::Microphone, "booth_mic", env(mic)).expect("said");
        assert!(
            e.contains("PIPEWIRE_NODE") && e.contains("booth_mic"),
            "{e}"
        );
        let e = aim_mismatch(VirtualKind::Speaker, "idn_speaker", env(Vec::new())).expect("said");
        assert!(e.contains("unset"), "{e}");
        // A speaker's aim is not a microphone's.
        let spk = aim_env(VirtualKind::Speaker, "idn_speaker");
        assert!(aim_mismatch(VirtualKind::Microphone, "idn_speaker", env(spk)).is_some());
    }

    /// Frames cut by a read are carried over and completed by the next: 3-channel float
    /// frames fed in pieces of odd sizes come out whole, every sample in order.
    #[test]
    fn frames_cut_by_a_read_are_carried_to_the_next() {
        let samples: Vec<f32> = (0..300).map(|i| i as f32 - 150.5).collect();
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let frame = 12;
        let mut buf = vec![0u8; 8 * frame];
        let (mut have, mut at) = (0usize, 0usize);
        let (mut out, mut got) = (Vec::new(), Vec::new());
        for &n in [1usize, 7, 13, 5, 11, 64, 3, 1, 29, 2, 23].iter().cycle() {
            if at >= bytes.len() {
                break;
            }
            let n = n.min(bytes.len() - at).min(buf.len() - have);
            buf[have..have + n].copy_from_slice(&bytes[at..at + n]);
            at += n;
            have = whole_frames(&mut buf, have + n, frame, &mut out);
            assert!(have < frame, "{have} bytes carried");
            assert_eq!(out.len() % 3, 0, "whole frames only");
            got.extend_from_slice(&out);
        }
        assert_eq!(have, 0);
        assert_eq!(got, samples);
        // Less than a frame: nothing yet, all of it kept.
        buf[..5].copy_from_slice(&bytes[..5]);
        assert_eq!(whole_frames(&mut buf, 5, frame, &mut out), 5);
        assert!(out.is_empty());
        assert_eq!(&buf[..5], &bytes[..5]);
    }

    #[test]
    fn parecs_command_line() {
        assert_eq!(
            parec_args(48000, 2, 128),
            [
                "--device=@DEFAULT_MONITOR@",
                "--raw",
                "--format=float32le",
                "--rate=48000",
                "--channels=2",
                "--latency=1024",
                "--client-name=IDN",
                "--stream-name=IDN desktop sound",
            ]
        );
        assert!(parec_args(44100, 1, 512).contains(&"--latency=2048".to_owned()));
    }

    /// A capture's work with nothing correcting (no clock in a test), its state.
    fn work(channels: usize) -> (Work, Arc<State>) {
        use idn_open_protocol::audio::{resample::Rate, servo::Servo};
        let state = Arc::new(State {
            health: Default::default(),
            live: Default::default(),
            stats: Mutex::new(crate::CaptureStats::default()),
        });
        let mut rate = Rate::new(48000, 48000, channels, 128, 0.002).unwrap();
        rate.allow_through(true);
        rate.set_through(true);
        let w = Work::new(
            rate,
            Servo::new(0.0),
            channels,
            channels,
            48000,
            Box::new(|_: &mut idn_open_protocol::api::AudioBlock, _: i64, _| {}),
            state.clone(),
        );
        (w, state)
    }

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.args(["-c", script]);
        c
    }

    /// The tool missing: said, with what is needed.
    #[test]
    fn a_missing_tool_is_said() {
        let (w, st) = work(2);
        let cmd = Command::new("idn-no-such-tool-7f3a");
        let e = DesktopSound::start_with(cmd, 2, 128, w, st)
            .err()
            .expect("an error");
        assert!(e.to_string().contains("PulseAudio utilities"), "{e}");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }

    /// A tool that ends at once (the sound server refusing it): an error at start, with
    /// its exit and its words.
    #[test]
    fn an_end_at_start_is_an_error_with_its_words() {
        let (w, st) = work(2);
        let cmd = sh("echo 'Connection failure: Connection refused' >&2; exit 1");
        let e = DesktopSound::start_with(cmd, 2, 128, w, st)
            .err()
            .expect("an error");
        let t = e.to_string();
        assert!(t.contains("Connection refused"), "{t}");
        assert!(t.contains("exit status: 1"), "{t}");
    }

    /// Sound that comes and then stops by itself: every frame reaches the work, and the
    /// end is reported as a device's error.
    #[test]
    fn sound_then_an_end_is_reported() {
        let (w, st) = work(1);
        // 1000 mono frames of silence, then the tool ends.
        let cmd = sh("head -c 4000 /dev/zero; sleep 0.2; echo 'Stream died' >&2");
        let d = DesktopSound::start_with(cmd, 1, 128, w, st.clone()).expect("started");
        let end = Instant::now() + Duration::from_secs(5);
        while st.stats().errors == 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let s = st.stats();
        assert_eq!((s.frames_in, s.errors), (1000, 1));
        let last = st.health.status(s.frames_in, s.errors, None).last_error;
        let last = last.unwrap_or_default();
        assert!(
            last.contains("ended") && last.contains("Stream died"),
            "{last}"
        );
        // Collected (no finished process left behind) while it waits to start it again.
        assert_eq!(d.child_id(), None);
        // Started again after the first wait: its sound comes once more, and its next end
        // is reported too.
        let end = Instant::now() + Duration::from_secs(5);
        while st.stats().errors < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        let s = st.stats();
        assert_eq!((s.frames_in, s.errors), (2000, 2));
        // Stopped in the pause: at once, nothing started after.
        let t = Instant::now();
        drop(d);
        assert!(t.elapsed() < Duration::from_millis(500), "{:?}", t.elapsed());
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(st.stats().frames_in, 2000);
    }

    /// The tool killed by hand while it runs (lab item 717): the end is reported once,
    /// the child collected, and a new one started that brings sound again.
    #[test]
    fn a_killed_tool_is_started_again() {
        let (w, st) = work(2);
        let d = DesktopSound::start_with(sh("exec cat /dev/zero"), 2, 128, w, st.clone())
            .expect("started");
        let first = d.child_id().expect("running");
        let killed = Command::new("kill")
            .args(["-TERM", &first.to_string()])
            .status()
            .expect("kill runs");
        assert!(killed.success());
        let end = Instant::now() + Duration::from_secs(5);
        let again = loop {
            if let Some(id) = d.child_id().filter(|id| *id != first) {
                break id;
            }
            assert!(Instant::now() < end, "not started again");
            std::thread::sleep(Duration::from_millis(20));
        };
        // The killed one is gone, not left as a finished process waiting to be collected.
        assert!(
            !std::path::Path::new(&format!("/proc/{first}")).exists(),
            "{first} left behind"
        );
        let before = st.stats().frames_in;
        std::thread::sleep(Duration::from_millis(100));
        let s = st.stats();
        assert!(s.frames_in > before, "no sound after the start again");
        assert_eq!(s.errors, 1);
        let last = st.health.status(s.frames_in, s.errors, None).last_error;
        assert!(last.unwrap_or_default().contains("SIGTERM"));
        drop(d);
        assert!(!std::path::Path::new(&format!("/proc/{again}")).exists());
    }

    /// The waits between starts: 1 s, doubling to 10 s while it keeps ending; from 1 s
    /// again after a run that brought sound for long enough, not after a short one or one
    /// without sound.
    #[test]
    fn starts_again_back_off() {
        let mut w = reopen_waits();
        let short = Duration::from_secs(2);
        let secs: Vec<u64> = (0..6)
            .map(|_| reopen_wait(&mut w, short, true).as_secs())
            .collect();
        assert_eq!(secs, [1, 2, 4, 8, 10, 10]);
        assert_eq!(reopen_wait(&mut w, RAN_WELL * 2, false), REOPEN_MOST);
        assert_eq!(reopen_wait(&mut w, RAN_WELL, true), REOPEN_FIRST);
        assert_eq!(reopen_wait(&mut w, short, true), REOPEN_FIRST * 2);
    }

    /// Stopping: the child stopped by its id, the reader joined at once, no error said.
    #[test]
    fn dropping_stops_the_child_without_an_error() {
        let (w, st) = work(2);
        let d = DesktopSound::start_with(sh("exec cat /dev/zero"), 2, 128, w, st.clone())
            .expect("started");
        std::thread::sleep(Duration::from_millis(50));
        let t = Instant::now();
        drop(d);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        let s = st.stats();
        assert!(s.frames_in > 0);
        assert_eq!(s.errors, 0);
    }
}
