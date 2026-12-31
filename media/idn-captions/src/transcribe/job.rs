//! A job run: its model loaded, its sound passed to whisper a window at a time, its text
//! joined from the windows'.

use super::*;
use crate::engine::{NoWorker, Whisper, open_whisper};
use crate::sound::{heard, sound_from};
use crate::whisper::{PassParams, Segment};
use crate::{
    EngineConfig, RATE, STOPPED, already_checked, left_out, model_pin, noise, say_once, to_16k,
};
use idn_voice_audio::transcribe::{AUTO, tail};
use std::time::{Duration, Instant};

/// whisper as a job runs it: in a worker process or in this one (or, in tests, a fake).
pub(crate) trait Passes: Send {
    fn run_pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<Segment>, String>;
}

impl Passes for Whisper {
    fn run_pass(
        &mut self,
        p: &PassParams,
        audio: &[f32],
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<Segment>, String> {
        self.pass(p, audio, Some(stop))
    }
}

/// How a job's model is loaded: its name, its file, how whisper runs, and the job's stop.
pub(crate) type Loader = Arc<
    dyn Fn(&str, &Path, &EngineConfig, &AtomicBool) -> Result<Box<dyn Passes>, String>
        + Send
        + Sync,
>;

/// The model `name` at `path`, checked against its pinned hash (once; a marker beside it
/// after), loaded where `cfg` says: in a worker process at its priority, never in this
/// process instead unless [`Priority::Normal`] is asked.
pub(super) fn load_whisper(
    name: &str,
    path: &Path,
    cfg: &EngineConfig,
    stop: &AtomicBool,
) -> Result<Box<dyn Passes>, String> {
    let pin = model_pin(name).ok_or_else(|| format!("model {name:?}: no pinned hash"))?;
    match already_checked(path, pin, stop) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "{}: not the model as downloaded (its size or SHA-256 differs); download it again",
                path.display()
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(CANCELLED.to_owned()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    let o = open_whisper(path, cfg, NoWorker::Fail)?;
    if let Some(note) = &o.note {
        say_once(note);
    }
    Ok(Box::new(o.whisper))
}

/// A model loaded on a job thread, kept for the next job a while.
struct Loaded {
    model: String,
    passes: Box<dyn Passes>,
    /// Its last use.
    since: Instant,
    /// Loaded for the job under way (not kept from an earlier one).
    fresh: bool,
}

/// A job thread: takes the next job, runs it, tells its end; a model kept loaded is let
/// go once [`TranscribeConfig::keep_loaded`] passes without a job.
pub(super) fn work(sh: &Arc<Shared>) {
    let mut loaded: Option<Loaded> = None;
    loop {
        let (job, stop) = {
            let mut g = sh.st.lock_ok();
            loop {
                if g.stopped {
                    return;
                }
                if let Some(mut j) = g.queue.pop_front() {
                    for (i, w) in g.queue.iter_mut().enumerate() {
                        w.status.position = Some(i);
                    }
                    let stop = Arc::new(AtomicBool::new(false));
                    j.status.state = JobState::Running;
                    j.status.started_ms = Some(now_ms());
                    j.status.position = None;
                    g.running.insert(
                        j.status.id,
                        Active {
                            status: j.status.clone(),
                            stop: stop.clone(),
                        },
                    );
                    break (j, stop);
                }
                let wait = match &loaded {
                    Some(l) => sh.cfg.keep_loaded.saturating_sub(l.since.elapsed()),
                    None => Duration::from_secs(3600),
                };
                if loaded.is_some() && wait.is_zero() {
                    // (A worker is let go on a thread of its own: nothing waits here.)
                    loaded = None;
                    continue;
                }
                g = sh
                    .wake
                    .wait_timeout(g, wait)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        let Job {
            status,
            model_path,
            duration_ms,
            words,
            source,
            on_progress,
            on_done,
        } = job;
        let id = status.id;
        if let Some(f) = &on_progress {
            f(&status);
        }
        let mut told = |progress: f32, text: &str| {
            let now = {
                let mut g = sh.st.lock_ok();
                let Some(a) = g.running.get_mut(&id) else {
                    return;
                };
                a.status.progress = progress;
                a.status.text = tail(text, TEXT_SHOWN);
                a.status.clone()
            };
            if let Some(f) = &on_progress {
                f(&now);
            }
        };
        let job = Run {
            model: &status.model,
            model_path: &model_path,
            language: &status.language,
            duration_ms,
            words: &words,
            stop: &stop,
        };
        // (Stopped as its last pass ended: cancelled all the same, as its asker was told
        // it would be.)
        let r = match run(sh, &mut loaded, &job, source, &mut told) {
            Ok(_) if stop.load(Ordering::Relaxed) => Err(CANCELLED.to_owned()),
            Ok(t) => Ok(t),
            Err(e) if stop.load(Ordering::Relaxed) || e == STOPPED => Err(CANCELLED.to_owned()),
            Err(e) => Err(e),
        };
        let ended = {
            let mut g = sh.st.lock_ok();
            let mut s = g.running.remove(&id).map_or(status, |a| a.status);
            s.ended_ms = Some(now_ms());
            match &r {
                Ok(t) => {
                    s.state = JobState::Done;
                    s.progress = 1.0;
                    s.language = t.language.clone();
                    s.text = tail(&t.text, TEXT_SHOWN);
                }
                Err(e) if e == CANCELLED => {
                    s.state = JobState::Cancelled;
                    s.error = Some(e.clone());
                }
                Err(e) => {
                    s.state = JobState::Failed;
                    // (Told to the host's programs: no paths of this machine in it.)
                    s.error = Some(idn_common::text::without_paths(e));
                }
            }
            sh.finish(&mut g, s.clone());
            s
        };
        if let Some(f) = &on_progress {
            f(&ended);
        }
        on_done(r);
    }
}

/// What one job is: its model, language, length, prompt words and stop.
struct Run<'a> {
    model: &'a str,
    model_path: &'a Path,
    language: &'a str,
    duration_ms: Option<u64>,
    words: &'a str,
    stop: &'a Arc<AtomicBool>,
}

/// The previous text given to whisper with each window, at most this many characters (its
/// end): it carries names and the sentence under way across windows.
const PROMPT_CHARS: usize = 200;

/// A segment ending this close to its window's end (ms) may have been cut by it.
const EDGE_MS: i64 = 1000;

/// `out` filled from `src` as far as it goes: fewer only at its end.
fn fill_all(src: &mut dyn Pcm, out: &mut [f32]) -> io::Result<usize> {
    let mut n = 0;
    while n < out.len() {
        let k = src.fill(&mut out[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// One job: its sound read a window at a time (whisper hears 16 kHz) and passed to whisper
/// (the model kept in `loaded` from an earlier job, else loaded now), `told` its progress
/// after each window.
fn run(
    sh: &Shared,
    loaded: &mut Option<Loaded>,
    job: &Run<'_>,
    source: OpenPcm,
    told: &mut dyn FnMut(f32, &str),
) -> Result<Transcript, String> {
    let mut src = source().map_err(|e| format!("its sound: {e}"))?;
    let rate = src.rate();
    if !(1000..=768_000).contains(&rate) {
        return Err(format!("its sound's rate {rate} Hz isn't one taken"));
    }
    let r16 = RATE as usize;
    let window = ((sh.cfg.window.as_millis() as usize) * r16 / 1000).clamp(r16, 30 * r16);
    // whisper needs a second at least; a shorter window is padded with quiet.
    let least = r16 + r16 / 10;
    let quiet = sh.cfg.engine.quiet;
    let mut buf: Vec<f32> = Vec::with_capacity(window + r16);
    // One second of the source at a time (its rate's worth of samples: 16 000 at 16 kHz).
    let mut chunk = vec![0f32; rate as usize];
    // Samples at 16 kHz before `buf`'s first, and of the source read in all.
    let (mut at, mut read) = (0u64, 0u64);
    let mut done = false;
    let mut lang = job.language.to_owned();
    let mut text = String::new();
    let mut segments: Vec<TranscriptSegment> = Vec::new();
    let mut passes = 0u32;
    told(0.0, "");
    loop {
        while !done && buf.len() < window {
            if job.stop.load(Ordering::Relaxed) {
                return Err(CANCELLED.to_owned());
            }
            let n = fill_all(&mut *src, &mut chunk).map_err(|e| format!("its sound: {e}"))?;
            read += n as u64;
            if n > 0 {
                buf.extend(to_16k(&chunk[..n], rate));
            }
            if n < chunk.len() {
                done = true;
            }
        }
        if buf.is_empty() {
            break;
        }
        if job.stop.load(Ordering::Relaxed) {
            return Err(CANCELLED.to_owned());
        }
        let take = buf.len().min(window);
        let last = done && take == buf.len();
        let at_ms = (at * 1000 / RATE as u64) as i64;
        let take_ms = (take as u64 * 1000 / RATE as u64) as i64;
        let speech = heard(&buf[..take], quiet);
        let advance = if !speech {
            // Only quiet: not passed. Its last half second stays (a word may start there).
            if last {
                take
            } else {
                take.saturating_sub(r16 / 2).max(1)
            }
        } else {
            let mut padded;
            let audio: &[f32] = if take < least {
                padded = buf[..take].to_vec();
                padded.resize(least, 0.0);
                &padded
            } else {
                &buf[..take]
            };
            let previous = tail(&text, PROMPT_CHARS);
            let p = PassParams {
                threads: sh.cfg.engine.threads,
                lang: lang.clone(),
                prompt: [job.words.trim(), previous.trim()]
                    .iter()
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                max_tokens: None,
                temperature_inc: None,
                timestamps: true,
            };
            let mut segs = pass(sh, loaded, job, &p, audio, passes == 0)?;
            passes += 1;
            for s in &mut segs {
                s.start_ms = s.start_ms.clamp(0, take_ms);
                s.end_ms = s.end_ms.clamp(s.start_ms, take_ms);
            }
            // The window's last segment, ending at its end, may be cut there: unless the
            // sound ends here, the next window starts where it starts and hears it whole.
            let mut advance = take;
            if !last
                && segs.len() >= 2
                && let Some(cut) = segs.last()
                && cut.end_ms >= take_ms - EDGE_MS
            {
                let from = cut.start_ms as usize * r16 / 1000;
                if from >= r16 && from < take {
                    advance = from;
                    segs.pop();
                }
            }
            for s in segs {
                if lang == AUTO && !s.lang.is_empty() && !noise(&s.text) {
                    // Heard once: the rest is passed in that language.
                    lang = s.lang.clone();
                }
                if left_out(&s).0.is_some() || noise(&s.text) {
                    continue;
                }
                let words = s.text.split_whitespace().collect::<Vec<_>>().join(" ");
                if words.is_empty() {
                    continue;
                }
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(&words);
                // (From its first word, not from the quiet before it.)
                let from = sound_from(&buf[..take], s.start_ms, s.end_ms, quiet);
                segments.push(TranscriptSegment {
                    start_ms: (at_ms + from) as u64,
                    end_ms: (at_ms + s.end_ms) as u64,
                    text: words,
                });
            }
            advance
        };
        buf.drain(..advance);
        at += advance as u64;
        let progress = match job.duration_ms.filter(|d| *d > 0) {
            Some(d) => ((at * 1000 / RATE as u64) as f64 / d as f64).min(0.99) as f32,
            None => 0.0,
        };
        told(progress, &text);
    }
    Ok(Transcript {
        language: lang,
        model: job.model.to_owned(),
        made_ms: now_ms(),
        duration_ms: read * 1000 / u64::from(rate),
        text,
        segments,
    })
}

/// One window through whisper: the job's model loaded first when it isn't (kept for the
/// next). A model kept from an earlier job whose worker has ended since fails the job's
/// first pass: that one is tried once more with the model loaded afresh. Any other
/// failure fails the job, and the model is let go (the next job loads it afresh, in a
/// worker of its own).
fn pass(
    sh: &Shared,
    loaded: &mut Option<Loaded>,
    job: &Run<'_>,
    p: &PassParams,
    audio: &[f32],
    first: bool,
) -> Result<Vec<Segment>, String> {
    let mut tried_again = false;
    loop {
        if loaded.as_ref().is_none_or(|l| l.model != job.model) {
            *loaded = None;
            let stop: &AtomicBool = job.stop;
            let passes = (sh.loader)(job.model, job.model_path, &sh.cfg.engine, stop)?;
            *loaded = Some(Loaded {
                model: job.model.to_owned(),
                passes,
                since: Instant::now(),
                fresh: true,
            });
        }
        let Some(l) = loaded.as_mut() else {
            return Err("whisper: no model".to_owned());
        };
        let r = l.passes.run_pass(p, audio, job.stop);
        let fresh = std::mem::replace(&mut l.fresh, false);
        l.since = Instant::now();
        match r {
            Ok(segs) => return Ok(segs),
            Err(_) if job.stop.load(Ordering::Relaxed) => {
                *loaded = None;
                return Err(CANCELLED.to_owned());
            }
            Err(e) => {
                *loaded = None;
                if first && !fresh && !tried_again {
                    tried_again = true;
                    continue;
                }
                return Err(format!("whisper: {e}"));
            }
        }
    }
}
