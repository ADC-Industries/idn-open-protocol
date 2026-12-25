//! The engine: speech to caption lines, with whisper in a worker process or in this
//! one.

use crate::sound::{heard, levels, rms};
use crate::whisper::{Abort, Local, PassParams, Segment};
use crate::{
    Gpu, GpuDevice, MADE_UP, Music, RATE, REPEAT_WITHIN, STOPPED, device, device_name, gpus,
    kept_text, model_speaks, noise, plain, say_once, shown_device, to_16k, worker,
};
use idn_open_protocol::text::CaptionLine;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// The priority whisper's work runs at ([`EngineConfig::priority`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Priority {
    /// In this process, as its other threads (whisper's own threads at normal priority
    /// on Windows, whatever the calling thread's).
    Normal,
    /// In a worker process below normal priority (Windows: the below-normal priority
    /// class; Linux and other Unix systems: nice 10): frames first, captions with what is
    /// left (an integrator's a bug run).
    #[default]
    Low,
    /// In a worker process at the lowest priority (Windows: the idle priority class;
    /// Unix: nice 19): captions only when nothing else wants the CPU.
    Lowest,
}

impl Priority {
    /// Its name in logs: `normal`, `low`, `lowest`.
    pub fn name(self) -> &'static str {
        match self {
            Priority::Normal => "normal",
            Priority::Low => "low",
            Priority::Lowest => "lowest",
        }
    }
}

/// How long the engine waits for each answer of its worker (the model loaded, a pass)
/// by default ([`EngineConfig::worker_timeout`]): a large model's first pass on a GPU can
/// take a while.
pub const WORKER_TIMEOUT: Duration = Duration::from_secs(120);

/// Passes past [`EngineConfig::worker_timeout`] in a row, with nothing at all from the
/// worker meanwhile, after which it is taken as hung and started again, by default
/// ([`EngineConfig::worker_hung_after`]).
pub const WORKER_HUNG_AFTER: u32 = 3;

/// Settings of the engine.
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// `en`, `es`…
    pub lang: String,
    /// Names and words to spell right ("Pastor Okafor, Ephesians, Hillsong"): given to
    /// whisper as its prompt.
    pub words: String,
    /// CPU threads (0: all but two).
    pub threads: usize,
    /// A line is final after this much quiet…
    pub pause: Duration,
    /// …or once it is this long.
    pub longest: Duration,
    /// Below this level (RMS) is quiet.
    pub quiet: f32,
    /// A GPU allowed (the `gpu` feature), the one [`EngineConfig::gpu_device`] chooses;
    /// off: the CPU, whatever `gpu_device` says.
    pub gpu: bool,
    /// Which GPU, when [`EngineConfig::gpu`] is on: [`GpuDevice::Auto`] by default, a card
    /// of its own (the most memory first) if the machine has one, else the CPU; never a
    /// GPU built into the processor, which shares the screens' rendering (whisper there
    /// made frames late). [`GpuDevice::Integrated`] allows any GPU, a built-in one too
    /// (a card of its own still comes first); [`GpuDevice::Index`] and [`GpuDevice::Name`]
    /// name one (not found: logged once a process, and `Auto`'s choice).
    pub gpu_device: GpuDevice,
    /// Caption sung lines too: whisper over music makes things up, so lines are left
    /// out while [`Music`] hears music, unless this is set.
    pub keep_music: bool,
    /// The priority whisper's work runs at: [`Priority::Low`] by default, in a worker
    /// process ([`worker`]) so that captions never take CPU from the program's frames;
    /// [`Priority::Normal`] runs it in this process. Only when no worker program is found
    /// or none starts and says hello does whisper run in this process (logged once a
    /// process, with why).
    pub priority: Priority,
    /// The program to run as the worker: one that calls [`worker::serve_if_asked`] first
    /// thing in its `main` (an embedder sets its own, `std::env::current_exe()`). `None`:
    /// the switch `IDN_CAPTIONS_WORKER` (`off`: none), else `idn` (`idn.exe`) in IDN's
    /// programs folder (next to this program), else `idn` on `PATH`.
    pub worker: Option<PathBuf>,
    /// The longest the engine waits for each answer of its worker ([`WORKER_TIMEOUT`]):
    /// a pass past it is skipped (aborted; the worker kept), a model's load past it is
    /// [`Engine::new`]'s error.
    pub worker_timeout: Duration,
    /// Passes past `worker_timeout` in a row with nothing at all from the worker (not even
    /// a late answer) after which it is taken as hung (a stuck GPU driver), stopped and
    /// started again ([`WORKER_HUNG_AFTER`]; 0: never). A slow worker that still answers
    /// is kept.
    pub worker_hung_after: u32,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            lang: "en".into(),
            words: String::new(),
            threads: 0,
            pause: Duration::from_millis(700),
            longest: Duration::from_secs(10),
            quiet: 0.01,
            gpu: true,
            gpu_device: GpuDevice::Auto,
            keep_music: false,
            priority: Priority::default(),
            worker: None,
            worker_timeout: WORKER_TIMEOUT,
            worker_hung_after: WORKER_HUNG_AFTER,
        }
    }
}

/// A pass's settings from `cfg` (`previous`: the line before, for context).
fn pass_params(cfg: &EngineConfig, previous: &str) -> PassParams {
    PassParams {
        threads: cfg.threads,
        // whisper knows its codes only exactly, in lower case; " EN " passes the model
        // check, so it must reach whisper as "en".
        lang: cfg.lang.trim().to_ascii_lowercase(),
        prompt: [cfg.words.trim(), previous.trim()]
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" "),
        max_tokens: None,
        temperature_inc: None,
        timestamps: false,
    }
}

/// Where whisper runs: in this process, or in a worker.
pub(crate) enum Whisper {
    Local(Box<Local>),
    Worker(Box<worker::Remote>),
}

impl Whisper {
    /// One pass; with `stop`, ended when it is set (the error [`STOPPED`]).
    pub(crate) fn pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: Option<&Arc<AtomicBool>>,
    ) -> Result<Vec<Segment>, String> {
        match self {
            Whisper::Local(l) => {
                let abort = stop.map(|s| {
                    let s = s.clone();
                    Arc::new(move || s.load(Ordering::Relaxed)) as Abort
                });
                l.pass(p, audio, abort)
            }
            Whisper::Worker(r) => r.pass(p, audio, stop.map(|s| &**s)),
        }
    }
}

/// Said once a process: whisper in-process for want of a worker.
static RUNS_HERE_SAID: AtomicBool = AtomicBool::new(false);

/// whisper opened ([`open_whisper`]).
pub(crate) struct Opened {
    pub whisper: Whisper,
    /// What it runs on, and the priority it got.
    pub device: String,
    pub priority: Priority,
    /// Why it isn't on the GPU asked for, for the log ([`say_once`]): of whisper in this
    /// process (a worker's is logged as it says it, at each start).
    pub note: Option<String>,
}

/// What [`open_whisper`] does when no worker program starts and says hello.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoWorker {
    /// whisper runs in this process: logged once a process, with why.
    RunHere,
    /// An error, saying why: background work never takes this process's CPU unasked.
    Fail,
}

/// whisper for the model at `path` with `cfg`: in a worker at `cfg.priority`, or in this
/// process with [`Priority::Normal`]; without a worker, as `otherwise` says. A model a
/// worker can't load is an error, never whisper in this process instead.
pub(crate) fn open_whisper(
    path: &Path,
    cfg: &EngineConfig,
    otherwise: NoWorker,
) -> Result<Opened, String> {
    let programs = (cfg.priority != Priority::Normal)
        .then(|| worker::find_programs_here(cfg.worker.as_deref()));
    open_whisper_with(path, cfg, otherwise, programs, &mut |p, c| {
        Local::load(p, c.gpu, &c.gpu_device)
    })
}

/// [`open_whisper`] with the worker programs found (`None`: normal priority asked) and
/// in-process whisper's loader given.
fn open_whisper_with(
    path: &Path,
    cfg: &EngineConfig,
    otherwise: NoWorker,
    programs: Option<Result<Vec<PathBuf>, String>>,
    local: &mut dyn FnMut(&Path, &EngineConfig) -> Result<Local, String>,
) -> Result<Opened, String> {
    let why = match programs {
        None => None,
        Some(Err(why)) => Some(why),
        Some(Ok(programs)) => {
            match worker::Remote::open(
                &programs,
                cfg.priority,
                path,
                cfg.gpu,
                cfg.gpu_device.clone(),
                cfg.worker_timeout,
            ) {
                Ok(mut r) => {
                    r.hung_after = cfg.worker_hung_after;
                    return Ok(Opened {
                        device: r.device.clone(),
                        priority: r.priority,
                        note: None,
                        whisper: Whisper::Worker(Box::new(r)),
                    });
                }
                Err(worker::OpenError::Model(e)) => return Err(e),
                Err(worker::OpenError::NoWorker(why)) => Some(why),
            }
        }
    };
    if let Some(why) = why {
        if otherwise == NoWorker::Fail {
            return Err(format!(
                "no worker process to run whisper in at low priority: {why}"
            ));
        }
        if !RUNS_HERE_SAID.swap(true, Ordering::Relaxed) {
            idn_open_protocol::log::log(&format!(
                "captions: whisper runs in this process at normal priority: {why}"
            ));
        }
    }
    let l = local(path, cfg)?;
    Ok(Opened {
        device: l.device.clone(),
        priority: Priority::Normal,
        note: l.note.clone(),
        whisper: Whisper::Local(Box::new(l)),
    })
}

/// The device whisper would run on with `cfg` (the GPU, if one, and its name), asked of
/// the worker when there is one: only whisper in this process opens the GPU's driver here.
pub(crate) fn choose_device(cfg: &EngineConfig) -> Result<(Option<Gpu>, String), String> {
    if cfg.priority != Priority::Normal
        && let Ok(programs) = worker::find_programs_here(cfg.worker.as_deref())
        && let Some(d) = worker::probe_device(
            &programs,
            cfg.priority,
            cfg.gpu,
            &cfg.gpu_device,
            cfg.worker_timeout.min(worker::PROBE_TIMEOUT),
        )?
    {
        return Ok(d);
    }
    let (g, note) = device(cfg.gpu, &cfg.gpu_device);
    if let Some(note) = &note {
        say_once(note);
    }
    let name = device_name(g.as_ref());
    Ok((g, name))
}

/// The GPUs whisper can use where it would run with `cfg` ([`gpus`]: best first, each
/// with its [`Gpu::index`]), asked of the worker when `cfg` wants one and one starts (so
/// this process opens no GPU driver), else looked for in this process.
pub fn gpus_here(cfg: &EngineConfig) -> Result<Vec<Gpu>, String> {
    if cfg.priority != Priority::Normal
        && let Ok(programs) = worker::find_programs_here(cfg.worker.as_deref())
        && let Some(list) = worker::probe_gpus(
            &programs,
            cfg.priority,
            cfg.worker_timeout.min(worker::PROBE_TIMEOUT),
        )?
    {
        return Ok(list);
    }
    Ok(gpus())
}

/// Speech to caption lines.
pub struct Engine {
    whisper: Whisper,
    cfg: EngineConfig,
    /// The line being heard, at 16 kHz.
    audio: Vec<f32>,
    /// Samples at its start kept from the last line (its end may hold the next word, but
    /// alone they are no reason to listen).
    kept: usize,
    /// The line being said, its draft and the last final line.
    said: Said,
    /// The sound heard in all (samples at 16 kHz).
    heard: u64,
    /// Music or speech now.
    music: Music,
    /// `IDN_CAPTIONS_SCORES=1`: the lines sent logged too, with whisper's scores.
    log_sent: bool,
    /// Seconds of work for each second of audio, on average (below 1: it keeps up).
    pub load: f64,
    /// What whisper runs on: the GPU's name, or "CPU (N threads)" with the threads a pass
    /// uses (`EngineConfig::threads`, else all but two).
    pub device: String,
    /// whisper runs in a worker process ([`EngineConfig::priority`]), not in this one.
    pub in_worker: bool,
    /// The priority whisper runs at: [`EngineConfig::priority`] in a worker,
    /// [`Priority::Normal`] in this process (or in a worker whose priority couldn't be
    /// set).
    pub priority: Priority,
}

impl Engine {
    /// Loads the model at `path`.
    /// An English-only model (`ggml-*.en.bin`) with another language is refused
    /// ([`model_speaks`]; it gave English, or nothing, without a word).
    pub fn new(path: &Path, cfg: EngineConfig) -> Result<Engine, String> {
        let english_only = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(".en.bin"));
        if english_only && !model_speaks("x.en", &cfg.lang) {
            return Err(format!(
                "{}: English only; for language {:?} take a model without .en",
                path.display(),
                cfg.lang
            ));
        }
        let Opened {
            whisper,
            device,
            priority,
            note,
        } = open_whisper(path, &cfg, NoWorker::RunHere)?;
        if let Some(note) = &note {
            say_once(note);
        }
        let device = shown_device(&device, &cfg);
        Ok(Engine {
            in_worker: matches!(whisper, Whisper::Worker(_)),
            whisper,
            cfg,
            audio: Vec::new(),
            kept: 0,
            said: Said {
                line: 1,
                ..Default::default()
            },
            heard: 0,
            music: Music::default(),
            log_sent: idn_open_protocol::switches::on("IDN_CAPTIONS_SCORES"),
            load: 0.0,
            device,
            priority,
        })
    }

    /// One pass where whisper runs; the device and priority said again after (a worker
    /// started again may run elsewhere: on the CPU after one ended loading the model on
    /// the GPU).
    fn pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: Option<&Arc<AtomicBool>>,
    ) -> Result<Vec<Segment>, String> {
        let r = self.whisper.pass(p, audio, stop);
        if let Whisper::Worker(w) = &self.whisper
            && !w.device.is_empty()
        {
            self.device = shown_device(&w.device, &self.cfg);
            self.priority = w.priority;
        }
        r
    }

    /// whisper's worker looked after without waiting: one that ended is noticed and started
    /// again on its schedule (1 s after it ended, then 5 s, 30 s, 60 s), quiet or not.
    /// [`step`](Self::step) does it each time; a caller with no sound to step with calls it
    /// meanwhile (a few times a second). Nothing with whisper in this process.
    pub fn tend(&mut self) {
        if let Whisper::Worker(r) = &mut self.whisper {
            r.tend();
            if !r.device.is_empty() {
                self.device = shown_device(&r.device, &self.cfg);
                self.priority = r.priority;
            }
        }
    }

    /// More sound (mono, at `rate`).
    pub fn push(&mut self, samples: &[f32], rate: u32) {
        let s = to_16k(samples, rate);
        let was = self.music.on;
        if self.music.hear(&s, self.cfg.quiet) != was && !self.cfg.keep_music {
            idn_open_protocol::log::log(if was {
                "captions: speech again"
            } else {
                "captions: music: lines left out until speech"
            });
        }
        self.heard += s.len() as u64;
        self.audio.extend(s);
        // Nothing heard for a long time: forget it (no line starts with minutes of quiet).
        // With a draft on screen, at most the last 30 s (whisper's most): sound whisper's
        // output is filtered from (applause, a murmur) was never drained, and each pass
        // ran over all of it.
        let keep = (RATE as usize) * 30;
        if self.audio.len() > keep {
            let cut = self.audio.len()
                - if self.said.draft.is_empty() {
                    RATE as usize
                } else {
                    keep
                };
            self.audio.drain(..cut);
            self.kept = self.kept.saturating_sub(cut);
        }
    }

    /// How long one pass takes on this machine: 5 s of faint noise (whisper's work is
    /// nearly all the same for any 30 s or less) read as up to 32 tokens, the second of
    /// two passes (the first prepares the GPU).
    pub fn measure(&mut self) -> Result<Duration, String> {
        self.measure_stop(&Arc::new(AtomicBool::new(false)))
    }

    /// [`measure`](Self::measure), ended when `stop` is set (whisper asked to abort as it
    /// works): the error [`STOPPED`].
    pub fn measure_stop(&mut self, stop: &Arc<AtomicBool>) -> Result<Duration, String> {
        let mut x: u32 = 1;
        let audio: Vec<f32> = (0..RATE as usize * 5)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 8) as f32 / (1u32 << 24) as f32 * 0.04 - 0.02
            })
            .collect();
        let mut took = Duration::ZERO;
        for _ in 0..2 {
            let started = Instant::now();
            let p = PassParams {
                // As much as a line of speech gives (about 30 tokens in 10 s), once: noise
                // alone would have whisper go on to its limit and try again hotter.
                max_tokens: Some(32),
                temperature_inc: Some(0.0),
                ..pass_params(&self.cfg, &self.said.previous)
            };
            if stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            let r = self.pass(&p, &audio, Some(stop));
            if stop.load(Ordering::Relaxed) {
                return Err(STOPPED.into());
            }
            r?;
            took = started.elapsed();
        }
        Ok(took)
    }

    /// Listens to what came since the last step: the draft of the line now and, at a pause
    /// or at its longest, the line made final (then the next line starts). The worker is
    /// looked after first ([`tend`](Self::tend)), whether or not there is speech to pass.
    pub fn step(&mut self) -> Result<Vec<CaptionLine>, String> {
        self.step_with(None)
    }

    /// [`step`](Self::step), a pass under way ended when `stop` is set (the error
    /// [`STOPPED`]; in a worker, killed if it doesn't end within a second).
    pub fn step_stop(&mut self, stop: &Arc<AtomicBool>) -> Result<Vec<CaptionLine>, String> {
        self.step_with(Some(stop))
    }

    fn step_with(&mut self, stop: Option<&Arc<AtomicBool>>) -> Result<Vec<CaptionLine>, String> {
        self.tend();
        let rate = RATE as usize;
        let len = self.audio.len();
        if len < rate / 2 {
            return Ok(Vec::new());
        }
        let pause = (self.cfg.pause.as_secs_f64() * rate as f64) as usize;
        let tail_quiet = len >= pause && rms(&self.audio[len - pause..]) < self.cfg.quiet;
        let any_speech = heard(&self.audio[self.kept.min(len)..], self.cfg.quiet);
        if !any_speech {
            // Only quiet: nothing to say; keep the last second (a word may start in it).
            if len > rate {
                self.audio.drain(..len - rate);
                self.kept = self.kept.saturating_sub(len - rate);
            }
            return Ok(Vec::new());
        }
        if self.music.on && !self.cfg.keep_music {
            return Ok(self.step_music());
        }
        let started = Instant::now();
        let p = pass_params(&self.cfg, &self.said.previous);
        // whisper needs a second at least; quiet pads it (taken out again after: the
        // sound is not copied for the pass).
        let mut audio = std::mem::take(&mut self.audio);
        if audio.len() < rate + rate / 10 {
            audio.resize(rate + rate / 10, 0.0);
        }
        let r = self.pass(&p, &audio, stop);
        audio.truncate(len);
        self.audio = audio;
        let text = kept_text(r?, self.log_sent);
        let took = started.elapsed().as_secs_f64();
        let seconds = len as f64 / rate as f64;
        // How much of a second's work a second of sound costs, smoothed.
        self.load = 0.8 * self.load + 0.2 * (took / seconds.max(1.0));
        let at_ms = idn_common::epoch::millis() as i64;
        // Its loudest tenth of a second: faint noise only, and a stock phrase from it, is
        // left out.
        let loudest = levels(&self.audio).fold(0.0f32, f32::max);
        let made_up = loudest < 0.05 && MADE_UP.contains(&text.to_lowercase().trim());
        let at_end = tail_quiet || len >= (self.cfg.longest.as_secs_f64() * rate as f64) as usize;
        let repeat = !text.is_empty()
            && self
                .said
                .previous_at
                .is_some_and(|t| t.elapsed() < REPEAT_WITHIN)
            && plain(&text) == plain(&self.said.previous);
        if repeat && at_end {
            idn_open_protocol::log::log(&format!(
                "captions: left out (the last line again): {:?}",
                text.trim()
            ));
        }
        let text = if noise(&text) || made_up || repeat {
            String::new()
        } else {
            text
        };
        let (out, afresh) = self
            .said
            .decide(text, at_end, self.heard, &self.cfg.lang, at_ms);
        if afresh {
            // What was heard is said (or was only noise). A line cut at its longest
            // (mid-speech) keeps its last fifth of a second, which may hold the next word;
            // one ended at a pause, nothing.
            let keep = if tail_quiet { 0 } else { rate / 5 };
            self.audio.drain(..len.saturating_sub(keep));
            self.kept = self.audio.len();
        }
        Ok(out)
    }

    /// A step while music plays: whisper isn't run (its lines would be left out; a
    /// service's songs kept the GPU busy for nothing), and the last 3 s are kept: speech
    /// that comes back is told from music over that span, its first words in it. A draft
    /// on screens when music starts was heard before it (it takes about 3 s of music to
    /// tell) and is made final: a sermon going straight into a song lost its last line.
    /// One changed in the last 2 s, or of a line with no sound before the music (a second
    /// short of the span told, as it can take 3.6 s), may be whisper on the music: taken
    /// down (an empty draft of its line). After a quiet pause, base.en's "Thank you." 1.8 s
    /// into a song went final.
    fn step_music(&mut self) -> Vec<CaptionLine> {
        let rate = RATE as usize;
        let len = self.audio.len();
        let mut out = Vec::new();
        if !self.said.draft.is_empty() {
            let text = std::mem::take(&mut self.said.draft);
            let before = len.saturating_sub(Music::SLICE * Music::SPAN + rate);
            let voiced = heard(&self.audio[self.kept.min(before)..before], self.cfg.quiet);
            let heard = voiced && self.heard - self.said.draft_at >= 2 * RATE as u64;
            out.push(CaptionLine {
                line: self.said.line,
                text: if heard { text.clone() } else { String::new() },
                is_final: heard,
                lang: self.cfg.lang.clone(),
                at_ms: idn_common::epoch::millis() as i64,
                ..Default::default()
            });
            if heard {
                self.said.previous = text;
                self.said.previous_at = Some(Instant::now());
                self.said.line += 1;
            } else {
                idn_open_protocol::log::log(&format!("captions: left out (music): {text:?}"));
            }
        }
        let span = Music::SLICE * Music::SPAN;
        if len > span {
            self.audio.drain(..len - span);
            self.kept = self.kept.saturating_sub(len - span);
        }
        out
    }
}

/// The line being said: its number, the draft on the screens, and the last final line.
#[derive(Debug, Default)]
struct Said {
    line: u64,
    draft: String,
    /// `Engine::heard` when the draft last changed.
    draft_at: u64,
    /// The last final line (context for the next), and when.
    previous: String,
    previous_at: Option<Instant>,
}

impl Said {
    /// What a pass's text (filtered; empty: only noise) does to the line, `at_end` at a
    /// pause or at the line's longest: made final, a new draft, or at the end with only
    /// noise said, the line started afresh (the next draft takes its place) and a draft on
    /// the screens taken down (an empty draft of its line; it stayed up until somebody
    /// spoke again). The lines to send, and whether what was heard is done with.
    fn decide(
        &mut self,
        text: String,
        at_end: bool,
        heard: u64,
        lang: &str,
        at_ms: i64,
    ) -> (Vec<CaptionLine>, bool) {
        let line = |line: u64, text: String, is_final: bool| CaptionLine {
            line,
            text,
            is_final,
            lang: lang.to_owned(),
            at_ms,
            ..Default::default()
        };
        if at_end && !text.is_empty() {
            let out = vec![line(self.line, text.clone(), true)];
            self.previous = text;
            self.previous_at = Some(Instant::now());
            self.line += 1;
            self.draft.clear();
            (out, true)
        } else if text != self.draft && !text.is_empty() {
            self.draft = text.clone();
            self.draft_at = heard;
            (vec![line(self.line, text, false)], false)
        } else if text.is_empty() && at_end {
            let out = if self.draft.is_empty() {
                Vec::new()
            } else {
                vec![line(self.line, String::new(), false)]
            };
            self.draft.clear();
            (out, true)
        } else {
            (Vec::new(), false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// whisper runs in this process only when normal priority is asked for, no worker
    /// program is found, or none found starts and says IDN's hello (an integrator's bug
    /// run); by default a worker at low priority is wanted.
    #[test]
    fn whisper_runs_here_when_no_worker_starts() {
        // (Hosts keep the engine on their own threads, as with whisper in-process.)
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Engine>();
        let cfg = EngineConfig::default();
        assert_eq!((cfg.priority, cfg.worker.as_ref()), (Priority::Low, None));
        let model = Path::new("/nowhere/ggml-base.en.bin");
        let mut tried = 0;
        let mut local = |_: &Path, _: &EngineConfig| -> Result<Local, String> {
            tried += 1;
            Err("loaded here".into())
        };
        let mut programs = vec![
            None,
            Some(Err("no worker program".to_owned())),
            Some(Ok(vec![PathBuf::from(
                "/nowhere/idn-captions-worker-missing",
            )])),
        ];
        // (One that ends at once without IDN's hello: GNU libidn's `idn` would be like it.)
        #[cfg(unix)]
        programs.extend(
            ["/bin/true", "/usr/bin/true"]
                .iter()
                .map(PathBuf::from)
                .find(|p| p.exists())
                .map(|p| Some(Ok(vec![p]))),
        );
        let n = programs.len();
        for program in programs {
            let e = open_whisper_with(model, &cfg, NoWorker::RunHere, program, &mut local)
                .err()
                .unwrap();
            assert_eq!(e, "loaded here");
        }
        assert_eq!(tried, n);
        // Where that isn't wanted (transcripts), it fails with why; normal priority asked
        // is whisper here all the same.
        let mut tried = 0;
        let mut local = |_: &Path, _: &EngineConfig| -> Result<Local, String> {
            tried += 1;
            Err("loaded here".into())
        };
        let none = Some(Err("no worker program".to_owned()));
        let e = open_whisper_with(model, &cfg, NoWorker::Fail, none, &mut local)
            .err()
            .unwrap();
        assert_eq!(
            e,
            "no worker process to run whisper in at low priority: no worker program"
        );
        let e = open_whisper_with(model, &cfg, NoWorker::Fail, None, &mut local)
            .err()
            .unwrap();
        assert_eq!((e.as_str(), tried), ("loaded here", 1));
    }

    /// A language typed in upper case or with spaces reaches whisper as its lower-case
    /// code; the model check takes it, so whisper must too.
    #[test]
    fn a_pass_gets_the_language_code_in_lower_case() {
        let cfg = EngineConfig {
            lang: " EN ".into(),
            ..Default::default()
        };
        assert_eq!(pass_params(&cfg, "").lang, "en");
    }

    /// A pass at a pause that gives only noise takes the draft on the screens down (an
    /// empty draft of its line), as music does; it stayed up until somebody spoke again.
    #[test]
    fn a_draft_dropped_at_a_pause_is_taken_down() {
        let mut said = Said {
            line: 4,
            ..Default::default()
        };
        let (out, afresh) = said.decide("Thank you for".into(), false, 100, "en", 1);
        assert_eq!((out.len(), afresh), (1, false));
        assert_eq!((out[0].line, out[0].is_final), (4, false));
        // Only noise at the pause: the line starts afresh and its draft goes.
        let (out, afresh) = said.decide(String::new(), true, 200, "en", 2);
        assert!(afresh);
        assert_eq!(out.len(), 1);
        assert_eq!(
            (out[0].line, out[0].text.as_str(), out[0].is_final),
            (4, "", false)
        );
        assert!(said.draft.is_empty());
        // Nothing on the screens: nothing to take down.
        let (out, afresh) = said.decide(String::new(), true, 300, "en", 3);
        assert!(afresh && out.is_empty());
        // A line said at a pause: final, the next line after it.
        said.decide("Welcome".into(), false, 400, "en", 4);
        let (out, _) = said.decide("Welcome, everyone.".into(), true, 500, "en", 5);
        assert!(out[0].is_final && out[0].line == 4 && said.line == 5);
    }
}
