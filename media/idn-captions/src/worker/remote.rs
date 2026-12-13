//! The engine's side: its worker kept running ([`Remote`]), started again after it
//! ends, on a schedule.

use super::*;

/// How long to wait before starting a worker again after `deaths` ends in a row: 1 s,
/// 5 s, 30 s, then every 60 s (none before the first).
pub(crate) fn backoff(deaths: u32) -> Duration {
    Duration::from_secs(match deaths {
        0 => 0,
        1 => 1,
        2 => 5,
        3 => 30,
        _ => 60,
    })
}

/// Why [`Remote::open`] gave no worker.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// No worker program, or none that starts and says hello: whisper may run in-process.
    NoWorker(String),
    /// A worker started but the model couldn't be loaded in it (refused, ended twice, or
    /// too slow): an error, never whisper in-process.
    Model(String),
}

pub(super) enum State {
    Up {
        w: Worker,
        since: Instant,
    },
    /// Started, its hello awaited.
    Starting {
        w: Worker,
        since: Instant,
    },
    /// Its model being loaded (request `id`, asked at `since`).
    Loading {
        w: Worker,
        id: u64,
        since: Instant,
    },
    /// None; the next start at `at`.
    Down {
        at: Instant,
    },
}

/// An engine's worker: started, its model loaded, started again after it ends.
pub(crate) struct Remote {
    pub(super) state: State,
    pub(super) program: PathBuf,
    pub(super) level: Priority,
    /// The model's path (UTF-8: it goes as JSON).
    pub(super) model: String,
    /// On the GPU (off after a worker ended loading it there).
    pub(super) gpu: bool,
    /// Which GPU ([`crate::EngineConfig::gpu_device`]).
    pub(super) gpu_device: GpuDevice,
    pub(super) timeout: Duration,
    /// Ends in a row ([`backoff`]).
    pub(super) deaths: u32,
    /// Passes past the timeout in a row with nothing at all heard from the worker.
    pub(super) silent: u32,
    /// That many: the worker is hung (a stuck GPU driver), not slow; it is stopped and
    /// started again ([`crate::EngineConfig::worker_hung_after`]; 0: never).
    pub(crate) hung_after: u32,
    /// Why there is no worker up now (a step's error meanwhile).
    pub(super) why: String,
    /// What was logged last of its state (each change logged once).
    pub(super) said: String,
    /// What whisper runs on, and the priority it got (normal when it couldn't be set).
    pub device: String,
    pub priority: Priority,
}

/// A load request.
pub(super) fn load_header(model: &str, gpu: bool, gpu_device: &GpuDevice) -> Value {
    json!({"op": "load", "path": model, "gpu": gpu, "gpu_device": gpu_device_json(gpu_device)})
}

/// The device and priority from a load's answer.
pub(super) fn loaded(a: &Value) -> (String, PriorityGot) {
    let device = a["device"].as_str().unwrap_or_default().to_owned();
    let priority = match (a["priority"].as_str(), a["priority_error"].as_str()) {
        (Some(p), _) => Ok(p.to_owned()),
        (None, Some(e)) => Err(e.to_owned()),
        (None, None) => Err("not said".to_owned()),
    };
    (device, priority)
}

impl Remote {
    /// A worker among `programs` (the first that says hello) with the model at `model`
    /// loaded, waiting at most `timeout` for that. One that ends loading it on the GPU is
    /// started again on the CPU.
    pub fn open(
        programs: &[PathBuf],
        level: Priority,
        model: &Path,
        gpu: bool,
        gpu_device: GpuDevice,
        timeout: Duration,
    ) -> Result<Remote, OpenError> {
        let path = model
            .to_str()
            .ok_or_else(|| {
                OpenError::Model(format!(
                    "the model's path {} isn't UTF-8 (the captions worker takes it as text)",
                    model.display()
                ))
            })?
            .to_owned();
        let mut w = connect(programs, level).map_err(OpenError::NoWorker)?;
        let program = w.program.clone();
        let mut r = Remote {
            state: State::Down { at: Instant::now() },
            program,
            level,
            model: path,
            gpu,
            gpu_device,
            timeout,
            deaths: 0,
            silent: 0,
            hung_after: crate::WORKER_HUNG_AFTER,
            why: String::new(),
            said: String::new(),
            device: String::new(),
            priority: Priority::Normal,
        };
        loop {
            let id = w
                .send(load_header(&r.model, r.gpu, &r.gpu_device), &[])
                .map_err(|e| OpenError::Model(format!("the captions worker: {e}")))?;
            match w.wait(id, timeout, None) {
                Ok(a) => {
                    if let Some(e) = a["error"].as_str() {
                        return Err(OpenError::Model(e.to_owned()));
                    }
                    r.up(w, &a);
                    return Ok(r);
                }
                Err(Fail::Dead(why)) if r.gpu => {
                    r.gpu = false;
                    idn_open_protocol::log::log(&format!(
                        "captions: the worker ended loading the model on the GPU ({why}); trying the CPU"
                    ));
                    w = connect(std::slice::from_ref(&r.program), level)
                        .map_err(|e| OpenError::Model(format!("the captions worker: {e}")))?;
                }
                Err(Fail::Dead(why)) => {
                    return Err(OpenError::Model(format!(
                        "the captions worker ended loading the model: {why}"
                    )));
                }
                Err(_) => {
                    return Err(OpenError::Model(format!(
                        "the model didn't load in the captions worker within {} s",
                        timeout.as_secs()
                    )));
                }
            }
        }
    }

    /// `w` up with the model loaded (`a`: the load's answer); logged.
    pub(super) fn up(&mut self, w: Worker, a: &Value) {
        let (device, priority) = loaded(a);
        // (Logged once a process: a worker started again says it again.)
        if let Some(note) = a["device_note"].as_str() {
            crate::say_once(note);
        }
        let line = match &priority {
            Ok(p) => format!(
                "captions: whisper in a worker process ({}) at {} priority ({p}) on {device}",
                self.program.display(),
                self.level.name(),
            ),
            Err(e) => format!(
                "captions: whisper in a worker process ({}) on {device}, but its priority couldn't be set: {e}",
                self.program.display(),
            ),
        };
        self.priority = if priority.is_ok() {
            self.level
        } else {
            Priority::Normal
        };
        self.device = device;
        self.state = State::Up {
            w,
            since: Instant::now(),
        };
        self.why.clear();
        self.say("up", &line);
    }

    /// `line` logged when the state `key` differs from the last logged.
    pub(super) fn say(&mut self, key: &str, line: &str) {
        if self.said != key {
            self.said = key.to_owned();
            idn_open_protocol::log::log(line);
        }
    }

    /// The worker ended (or couldn't be started) now: [`died_at`](Self::died_at).
    pub(super) fn died(&mut self, why: &str, up_since: Option<Instant>) {
        self.died_at(why, up_since, Instant::now());
    }

    /// The worker ended (or couldn't be started) at `at`: the next start [`backoff`] after
    /// that, however late it was noticed; `up_since`: when the one that ended came up (up
    /// [`BACKOFF_RESET`] or longer: the count afresh).
    pub(super) fn died_at(&mut self, why: &str, up_since: Option<Instant>, at: Instant) {
        if up_since.is_some_and(|t| at.saturating_duration_since(t) >= BACKOFF_RESET) {
            self.deaths = 0;
        }
        self.deaths = self.deaths.saturating_add(1);
        let wait = backoff(self.deaths);
        self.state = State::Down { at: at + wait };
        self.why = format!(
            "captions: the worker isn't running ({why}); whisper waits for it (started again every {} s at most)",
            backoff(u32::MAX).as_secs()
        );
        self.say(
            &format!("down: {why}"),
            &format!(
                "captions: the worker {}: {why}; starting it again (in {} s, then backing off to every {} s); whisper isn't run meanwhile",
                self.program.display(),
                wait.as_secs(),
                backoff(u32::MAX).as_secs()
            ),
        );
    }

    /// The worker looked after without waiting ([`ready`](Self::ready)): one that ended is
    /// noticed, and started again when due, between passes too.
    pub fn tend(&mut self) {
        let _ = self.ready();
    }

    /// Its worker, once up: the state moved on without waiting (an end looked for, started
    /// when due, its hello and its model's load looked for); why not, else.
    pub(super) fn ready(&mut self) -> Result<&mut Worker, String> {
        let now = Instant::now();
        match std::mem::replace(&mut self.state, State::Down { at: now }) {
            State::Up { mut w, since } => match w.ended() {
                None => self.state = State::Up { w, since },
                Some(why) => {
                    let at = w.died_at();
                    self.died_at(&why, Some(since), at);
                }
            },
            State::Down { at } if now < at => self.state = State::Down { at },
            State::Down { .. } => match Worker::spawn(&self.program, self.level) {
                Ok(w) => {
                    self.say(
                        "starting",
                        &format!(
                            "captions: the worker {} is starting again",
                            self.program.display()
                        ),
                    );
                    self.state = State::Starting { w, since: now }
                }
                Err(why) => self.died(&why, None),
            },
            State::Starting { mut w, since } => match w.poll_hello(since) {
                None => self.state = State::Starting { w, since },
                Some(Err(why)) => {
                    let at = w.died_at();
                    w.kill();
                    self.died_at(&why, None, at);
                }
                Some(Ok(())) => {
                    match w.send(load_header(&self.model, self.gpu, &self.gpu_device), &[]) {
                        Ok(id) => self.state = State::Loading { w, id, since: now },
                        Err(why) => {
                            w.kill();
                            self.died(&why, None);
                        }
                    }
                }
            },
            State::Loading { mut w, id, since } => match w.poll(id) {
                // The load given the worker's timeout, as the first load in `open`: one
                // stuck in it (a GPU driver, a stalled disk) is stopped and started again
                // as one that ended (bug run 2026-12: it was waited for forever).
                None if now.saturating_duration_since(since) >= self.timeout => {
                    w.kill();
                    self.died(
                        &format!(
                            "it didn't load the model within {} s",
                            self.timeout.as_secs()
                        ),
                        None,
                    );
                }
                None => self.state = State::Loading { w, id, since },
                Some(Ok(a)) => match a["error"].as_str() {
                    None => self.up(w, &a),
                    Some(e) if self.gpu => {
                        w.kill();
                        self.gpu = false;
                        self.say(
                            "cpu",
                            &format!(
                                "captions: the worker couldn't load the model on the GPU ({e}); starting it on the CPU"
                            ),
                        );
                    }
                    Some(e) => {
                        w.kill();
                        self.died(&format!("it can't load the model: {e}"), None);
                    }
                },
                Some(Err(why)) if self.gpu => {
                    self.gpu = false;
                    self.say(
                        "cpu",
                        &format!(
                            "captions: the worker ended loading the model on the GPU ({why}); starting it on the CPU"
                        ),
                    );
                }
                Some(Err(why)) => {
                    let at = w.died_at();
                    self.died_at(&why, None, at);
                }
            },
        }
        match &mut self.state {
            State::Up { w, .. } => Ok(w),
            State::Down { .. } if !self.why.is_empty() => Err(self.why.clone()),
            _ => Err("captions: the worker is starting (whisper isn't running yet)".to_owned()),
        }
    }

    /// One pass in the worker (as [`Local::pass`]); with `stop`, ended when it is set (the
    /// error [`STOPPED`]). A pass past the timeout is skipped (an error) and the worker
    /// kept; one that ended is started again (meanwhile each pass is an error).
    pub fn pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: Option<&AtomicBool>,
    ) -> Result<Vec<Segment>, String> {
        let payload = audio_bytes(audio);
        if payload.len() + 4096 > MAX_FRAME {
            return Err(format!(
                "captions: {:.1} s of sound for one pass (at most 30 s)",
                audio.len() as f64 / crate::RATE as f64
            ));
        }
        let timeout = self.timeout;
        let (got, heard) = {
            let w = self.ready()?;
            let before = w.heard;
            let got = match w.send(pass_header(p), &payload) {
                Ok(id) => w.wait(id, timeout, stop),
                Err(why) => {
                    w.kill();
                    Err(Fail::Dead(why))
                }
            };
            (got, w.heard != before)
        };
        self.passed(got, heard, timeout)
    }

    /// A pass's outcome (`heard`: the worker sent anything at all meanwhile). Slow passes
    /// keep the worker; [`hung_after`](Self::hung_after) of them in a row with nothing
    /// heard stop it, and it is started again as one that ended.
    pub(super) fn passed(
        &mut self,
        got: Result<Value, Fail>,
        heard: bool,
        timeout: Duration,
    ) -> Result<Vec<Segment>, String> {
        if heard || !matches!(got, Err(Fail::Slow)) {
            self.silent = 0;
        }
        match got {
            Ok(a) => {
                if let Some(e) = a["error"].as_str() {
                    return Err(e.to_owned());
                }
                a["segments"]
                    .as_array()
                    .ok_or("captions: the worker's answer has no segments")?
                    .iter()
                    .map(segment_of)
                    .collect()
            }
            Err(Fail::Slow) if !heard => {
                self.silent += 1;
                if self.hung_after == 0 || self.silent < self.hung_after {
                    return Err(format!(
                        "captions: a pass took over {} s and the worker said nothing; skipped",
                        timeout.as_secs()
                    ));
                }
                let n = std::mem::take(&mut self.silent);
                let since = match &mut self.state {
                    State::Up { w, since } => {
                        w.kill();
                        Some(*since)
                    }
                    _ => None,
                };
                self.died(
                    &format!("it said nothing for {n} passes in a row (hung)"),
                    since,
                );
                Err(self.why.clone())
            }
            Err(Fail::Slow) => Err(format!(
                "captions: a pass took over {} s; skipped",
                timeout.as_secs()
            )),
            Err(Fail::Stopped) => {
                // (Killed for the stop, not ended: started again at once if wanted.)
                self.state = State::Down { at: Instant::now() };
                Err(STOPPED.to_owned())
            }
            Err(Fail::Dead(why)) => {
                let (since, at) = match &self.state {
                    State::Up { w, since } => (Some(*since), w.died_at()),
                    _ => (None, Instant::now()),
                };
                self.died_at(&why, since, at);
                Err(self.why.clone())
            }
        }
    }
}
