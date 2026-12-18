//! The engine's side: finding the worker program, and one worker process (started,
//! greeted, asked, ended).

use super::*;

/// Where the worker program may be, in order: `given` ([`crate::EngineConfig::worker`])
/// alone, else the switch `IDN_CAPTIONS_WORKER` (`switch`) alone (`off`: none, whisper in
/// this process), else `host` (the program that carries IDN's helpers,
/// `idn_common::paths::set_helper_program`: it is its own worker when its `main` calls
/// [`serve_if_asked`] first), then `idn` in `dir` (IDN's programs folder: next to this
/// program), then each `idn` on `path` (the `PATH` variable). The first that says hello
/// is used. Why there is none, else.
pub(crate) fn find_programs(
    given: Option<&Path>,
    switch: Option<String>,
    host: Option<PathBuf>,
    dir: Option<PathBuf>,
    path: Option<OsString>,
) -> Result<Vec<PathBuf>, String> {
    if let Some(p) = given {
        return Ok(vec![p.to_owned()]);
    }
    if let Some(v) = switch {
        if idn_common::switches::says_off(&v) {
            return Err("IDN_CAPTIONS_WORKER is off".to_owned());
        }
        return Ok(vec![PathBuf::from(v)]);
    }
    let name = idn_name();
    let mut found: Vec<PathBuf> = host.into_iter().collect();
    found.extend(dir.map(|d| d.join(&name)));
    if let Some(paths) = path {
        found.extend(std::env::split_paths(&paths).map(|d| d.join(&name)));
    }
    let mut out: Vec<PathBuf> = Vec::new();
    for p in found {
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    }
    if out.is_empty() {
        return Err(format!(
            "no worker program (the program that carries IDN's helpers, {name} next to this program or on PATH; IDN_CAPTIONS_WORKER, or the engine's `worker`, names one)"
        ));
    }
    Ok(out)
}

/// The program that carries IDN's helpers, when one is set.
fn host_program() -> Option<PathBuf> {
    let h = idn_common::paths::helper("idn");
    (!h.before.is_empty()).then_some(h.program)
}

/// [`find_programs`] with this process's own switch, host program, folder and `PATH`.
pub(crate) fn find_programs_here(given: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    find_programs(
        given,
        idn_common::switches::value("IDN_CAPTIONS_WORKER"),
        host_program(),
        idn_common::paths::programs_dir(),
        std::env::var_os("PATH"),
    )
}

/// What waiting for an answer came to, when not the answer.
#[derive(Debug, PartialEq)]
pub(crate) enum Fail {
    /// None within the time given: the request was aborted, the worker lives on.
    Slow,
    /// Stopped (measuring), and the pass didn't end within [`STOP_WITHIN`]: the worker was
    /// killed. Not a death: nothing went wrong with it.
    Stopped,
    /// It ended, sent a frame that can't be read, or its process is gone: stopped.
    Dead(String),
}

/// What one look at the worker's output found.
pub(super) enum Got {
    Frame(Value),
    Nothing,
    Dead(String),
}

/// A worker process, from the engine's side.
pub(crate) struct Worker {
    /// Its process, until it is stopped (then reaped on a thread of its own).
    pub(super) child: Option<Child>,
    /// To the thread writing its input (closed: the worker ends).
    pub(super) tx: Option<mpsc::Sender<Vec<u8>>>,
    /// From the thread reading its output (in a mutex only so the engine stays `Sync`, as
    /// it was with whisper in-process; only ever reached through `&mut self`).
    pub(super) rx: Mutex<mpsc::Receiver<io::Result<Frame>>>,
    /// When its output ended (set by the thread reading it): a worker killed ends it at
    /// once, so this is when it died, however late that is noticed.
    pub(super) ended_at: Arc<OnceLock<Instant>>,
    pub(super) next_id: u64,
    /// Frames it has sent (any: a late answer shows it is alive, only slow).
    pub(super) heard: u64,
    pub program: PathBuf,
}

impl Worker {
    /// Starts `program` as a worker at `level` (its hello not yet waited for).
    pub fn spawn(program: &Path, level: Priority) -> Result<Worker, String> {
        let mut cmd = Command::new(program);
        cmd.arg(FLAG)
            .arg(if level == Priority::Lowest {
                "lowest"
            } else {
                "low"
            })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        // No console window of its own (`idn.exe` is a console program; a host application
        // may not be); it ends with this process, a crash included.
        let mut child = idn_common::supervisor::spawn_owned(&mut cmd)
            .map_err(|e| format!("starting {}: {e}", program.display()))?;
        let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            reap(child, true);
            return Err("its pipes".to_owned());
        };
        let (tx, to_worker) = mpsc::channel::<Vec<u8>>();
        let (from_worker, rx) = mpsc::channel::<io::Result<Frame>>();
        let ended_at = Arc::new(OnceLock::new());
        let output_ended = ended_at.clone();
        let writer = std::thread::Builder::new()
            .name("captions-worker-in".into())
            .spawn(move || {
                for buf in to_worker {
                    if stdin.write_all(&buf).and_then(|()| stdin.flush()).is_err() {
                        break;
                    }
                }
            });
        let reader = match writer {
            Ok(_) => std::thread::Builder::new()
                .name("captions-worker-out".into())
                .spawn(move || {
                    loop {
                        match read_frame(&mut stdout, MAX_FRAME) {
                            Ok(Some(f)) => {
                                if from_worker.send(Ok(f)).is_err() {
                                    break;
                                }
                            }
                            Ok(None) => {
                                let _ = output_ended.set(Instant::now());
                                break;
                            }
                            Err(e) => {
                                let _ = output_ended.set(Instant::now());
                                let _ = from_worker.send(Err(e));
                                break;
                            }
                        }
                    }
                })
                .map(|_| ()),
            Err(e) => Err(e),
        };
        if let Err(e) = reader {
            drop(tx);
            reap(child, true);
            return Err(format!("its threads: {e}"));
        }
        Ok(Worker {
            child: Some(child),
            tx: Some(tx),
            rx: Mutex::new(rx),
            ended_at,
            next_id: 1,
            heard: 0,
            program: program.to_owned(),
        })
    }

    /// When it died: when its output ended, else now (its death noticed another way).
    pub(super) fn died_at(&self) -> Instant {
        self.ended_at.get().copied().unwrap_or_else(Instant::now)
    }

    /// Whether it has ended, without waiting: why, if so (it is stopped then). Frames
    /// waiting are discarded: called only with no request outstanding, they are answers
    /// given up on.
    pub(super) fn ended(&mut self) -> Option<String> {
        loop {
            match self.next_frame(Duration::ZERO) {
                Got::Frame(_) => {}
                Got::Nothing => return None,
                Got::Dead(why) => {
                    self.kill();
                    return Some(why);
                }
            }
        }
    }

    /// One look at its output, waiting at most `wait`.
    pub(super) fn next_frame(&mut self, wait: Duration) -> Got {
        let got = self
            .rx
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .recv_timeout(wait);
        match got {
            Ok(Ok((h, _))) => {
                self.heard += 1;
                Got::Frame(h)
            }
            Ok(Err(e)) => Got::Dead(format!("a frame it sent: {e}")),
            Err(mpsc::RecvTimeoutError::Disconnected) => Got::Dead("it ended".to_owned()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                match self.child.as_mut().map(|c| c.try_wait()) {
                    Some(Ok(Some(status))) => Got::Dead(format!("it ended ({status})")),
                    Some(Err(e)) => Got::Dead(format!("its process: {e}")),
                    _ => Got::Nothing,
                }
            }
        }
    }

    /// Waits at most `within` for its hello.
    pub fn greet(&mut self, within: Duration) -> Result<(), String> {
        let end = Instant::now() + within;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.next_frame(left.min(POLL)) {
                Got::Frame(h) => return check_hello(&h),
                Got::Dead(why) => return Err(why),
                Got::Nothing if left.is_zero() => {
                    return Err(format!(
                        "no hello within {} s (not IDN's captions worker)",
                        within.as_secs_f32()
                    ));
                }
                Got::Nothing => {}
            }
        }
    }

    /// Its hello, if it has come, without waiting (`since`: when it was started).
    pub(super) fn poll_hello(&mut self, since: Instant) -> Option<Result<(), String>> {
        match self.next_frame(Duration::ZERO) {
            Got::Frame(h) => Some(check_hello(&h)),
            Got::Dead(why) => Some(Err(why)),
            Got::Nothing if since.elapsed() >= HELLO_WITHIN => Some(Err(format!(
                "no hello within {} s (not IDN's captions worker)",
                HELLO_WITHIN.as_secs()
            ))),
            Got::Nothing => None,
        }
    }

    /// A frame to its input as it is.
    pub(super) fn push(&mut self, header: &Value, payload: &[u8]) -> Result<(), String> {
        let frame = encode(header, payload);
        if frame.len() - 4 > MAX_FRAME {
            return Err(format!(
                "a frame of {} bytes for the worker (at most {MAX_FRAME})",
                frame.len() - 4
            ));
        }
        if self.tx.as_ref().is_some_and(|t| t.send(frame).is_ok()) {
            Ok(())
        } else {
            Err("its input closed".to_owned())
        }
    }

    /// Sends a request, its `id` set: the id.
    pub fn send(&mut self, mut header: Value, payload: &[u8]) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        header["id"] = json!(id);
        self.push(&header, payload)?;
        Ok(id)
    }

    pub(super) fn abort(&mut self, id: u64) {
        let _ = self.push(&json!({"op": "abort", "id": id}), &[]);
    }

    /// The answer to request `id`, waiting at most `timeout` (answers to older requests,
    /// given up on, are discarded). Past it the request is aborted and the worker lives
    /// on ([`Fail::Slow`]). With `stop`: once it is set the request is aborted, and the
    /// worker killed if it hasn't answered [`STOP_WITHIN`] after ([`Fail::Stopped`]). A
    /// worker that ends is stopped ([`Fail::Dead`]). No single wait on the caller's thread
    /// is longer than [`POLL`] between these looks.
    pub fn wait(
        &mut self,
        id: u64,
        timeout: Duration,
        stop: Option<&AtomicBool>,
    ) -> Result<Value, Fail> {
        let end = Instant::now() + timeout;
        let mut aborted: Option<Instant> = None;
        loop {
            if aborted.is_none() && stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                self.abort(id);
                aborted = Some(Instant::now());
            }
            if aborted.is_some_and(|t| t.elapsed() >= STOP_WITHIN) {
                self.kill();
                return Err(Fail::Stopped);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                self.abort(id);
                return Err(Fail::Slow);
            }
            match self.next_frame(left.min(POLL)) {
                Got::Frame(h) if h["id"].as_u64() == Some(id) => return Ok(h),
                // (An older request's answer, given up on: discarded.)
                Got::Frame(_) | Got::Nothing => {}
                Got::Dead(why) => {
                    self.kill();
                    return Err(Fail::Dead(why));
                }
            }
        }
    }

    /// The answer to request `id` if it has come, without waiting (older ones discarded);
    /// an error when the worker ended (it is stopped then).
    pub(super) fn poll(&mut self, id: u64) -> Option<Result<Value, String>> {
        loop {
            match self.next_frame(Duration::ZERO) {
                Got::Frame(h) if h["id"].as_u64() == Some(id) => return Some(Ok(h)),
                Got::Frame(_) => {}
                Got::Nothing => return None,
                Got::Dead(why) => {
                    self.kill();
                    return Some(Err(why));
                }
            }
        }
    }

    /// Stopped now: killed, and reaped on a thread of its own (the caller waits for
    /// nothing).
    pub fn kill(&mut self) {
        self.tx = None;
        if let Some(c) = self.child.take() {
            reap(c, true);
        }
    }
}

impl Drop for Worker {
    /// Its input closed (it ends of itself, a pass under way stopping); a thread of its
    /// own kills it if it hasn't after [`END_WITHIN`], and reaps it.
    fn drop(&mut self) {
        self.tx = None;
        if let Some(c) = self.child.take() {
            reap(c, false);
        }
    }
}

/// A worker's process reaped on a thread of its own, never holding the caller: killed
/// at once (`now`), else given [`END_WITHIN`] to end (its input closed) first. This
/// worker starts no processes of its own, so killing it is enough (on Windows its job
/// ends it with this process too).
pub(super) fn reap(mut child: Child, now: bool) {
    if now {
        let _ = child.kill();
    }
    // (A thread that can't be made: dropped unreaped; it ends of itself at its input's
    // end, or by the kill above.)
    let _ = std::thread::Builder::new()
        .name("captions-worker-end".into())
        .spawn(move || {
            let end = Instant::now() + END_WITHIN;
            while Instant::now() < end {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
}

/// The first of `programs` that starts and says hello, at `level`; else why each didn't.
pub(crate) fn connect(programs: &[PathBuf], level: Priority) -> Result<Worker, String> {
    let mut why = Vec::new();
    for p in programs {
        match Worker::spawn(p, level) {
            Ok(mut w) => match w.greet(HELLO_WITHIN) {
                Ok(()) => return Ok(w),
                Err(e) => {
                    w.kill();
                    why.push(format!("{}: {e}", p.display()));
                }
            },
            Err(e) => why.push(e),
        }
    }
    Err(why.join("; "))
}

/// The longest a `devices` or `gpus` probe waits for its answer (less when
/// [`crate::EngineConfig::worker_timeout`] is less): no model or pass, only the GPU's
/// driver opened, so a worker this slow is stuck and killed.
pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The device a worker among `programs` would run whisper on with `gpu` and `gpu_device`
/// (as [`crate::device`] in this process): the GPU, if one, and its name. `Ok(None)` when
/// no worker starts.
pub(crate) fn probe_device(
    programs: &[PathBuf],
    level: Priority,
    gpu: bool,
    gpu_device: &GpuDevice,
    timeout: Duration,
) -> Result<Option<(Option<Gpu>, String)>, String> {
    let Ok(mut w) = connect(programs, level) else {
        return Ok(None);
    };
    let id = w.send(
        json!({"op": "devices", "gpu": gpu, "gpu_device": gpu_device_json(gpu_device)}),
        &[],
    )?;
    match w.wait(id, timeout, None) {
        Ok(a) => {
            if let Some(note) = a["device_note"].as_str() {
                crate::say_once(note);
            }
            Ok(Some((
                gpu_of(&a["gpu"]),
                a["device"].as_str().unwrap_or_default().to_owned(),
            )))
        }
        Err(Fail::Dead(why)) => Err(format!("the captions worker: {why}")),
        Err(_) => {
            // (A worker stuck opening a GPU's driver is not left running.)
            w.kill();
            Err(format!(
                "the captions worker didn't say its device within {} s",
                timeout.as_secs()
            ))
        }
    }
}

/// The GPUs a worker among `programs` finds ([`crate::gpus`] there: best first, each with
/// its index). `Ok(None)` when no worker starts.
pub(crate) fn probe_gpus(
    programs: &[PathBuf],
    level: Priority,
    timeout: Duration,
) -> Result<Option<Vec<Gpu>>, String> {
    let Ok(mut w) = connect(programs, level) else {
        return Ok(None);
    };
    let id = w.send(json!({"op": "gpus"}), &[])?;
    match w.wait(id, timeout, None) {
        Ok(a) => gpus_of(&a).map(Some),
        Err(Fail::Dead(why)) => Err(format!("the captions worker: {why}")),
        Err(_) => {
            // (A worker stuck opening a GPU's driver is not left running.)
            w.kill();
            Err(format!(
                "the captions worker didn't list its GPUs within {} s",
                timeout.as_secs()
            ))
        }
    }
}

/// The GPUs in a `gpus` answer (any not understood left out); an answer without the list
/// is an error: the worker's `error`, else that the list is missing.
pub(super) fn gpus_of(a: &Value) -> Result<Vec<Gpu>, String> {
    match a["gpus"].as_array() {
        Some(l) => Ok(l.iter().filter_map(gpu_of).collect()),
        None => Err(match a["error"].as_str() {
            Some(why) => format!("the captions worker: {why}"),
            None => "the captions worker: no \"gpus\" in its answer".to_owned(),
        }),
    }
}
