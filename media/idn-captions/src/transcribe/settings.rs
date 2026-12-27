//! The settings of a transcriber, their defaults and ranges.

use super::*;
use crate::{EngineConfig, Priority};
use idn_common::speech;
use std::time::Duration;

/// [`TranscribeConfig::jobs_at_once`]'s default, and its range.
pub const JOBS_AT_ONCE: usize = 1;
pub const JOBS_AT_ONCE_MAX: usize = 8;
/// [`TranscribeConfig::queue`]'s default, and its range.
pub const QUEUE: usize = 256;
pub const QUEUE_MAX: usize = 100_000;
/// [`TranscribeConfig::window`]'s default (whisper's most), and its least.
pub const WINDOW: Duration = Duration::from_secs(30);
pub const WINDOW_MIN: Duration = Duration::from_secs(5);
/// [`TranscribeConfig::keep_loaded`]'s default, and its most.
pub const KEEP_LOADED: Duration = Duration::from_secs(60);
pub const KEEP_LOADED_MAX: Duration = Duration::from_secs(3600);
/// [`TranscribeConfig::finished_kept`]'s default, and its most.
pub const FINISHED_KEPT: usize = 256;
pub const FINISHED_KEPT_MAX: usize = 10_000;
/// How long a window of whisper's may take by default ([`EngineConfig::worker_timeout`]
/// in [`TranscribeConfig::engine`]): 30 s of speech at the lowest priority on a busy CPU.
pub const PASS_TIMEOUT: Duration = Duration::from_secs(300);

/// The settings of a [`Transcriber`], each with its default ([`TranscribeConfig::new`])
/// and range ([`TranscribeConfig::check`]).
#[derive(Debug, Clone)]
pub struct TranscribeConfig {
    /// Where the models are (`ggml-NAME.bin`): the folder `idn captions --models-dir`
    /// downloads into, by default `models` in IDN's state folder.
    pub models_dir: PathBuf,
    /// The model taken when a request names none (when installed and it hears the
    /// language); none: the first installed of a fixed order (`small.en`, `base.en`, …).
    pub default_model: Option<String>,
    /// Jobs run at once, 1 to [`JOBS_AT_ONCE_MAX`] ([`JOBS_AT_ONCE`]): each its own
    /// whisper, its own worker process and the model's memory again.
    pub jobs_at_once: usize,
    /// Jobs waiting at most, 1 to [`QUEUE_MAX`] ([`QUEUE`]); past it a submit is refused.
    pub queue: usize,
    /// The sound whisper hears in one pass, [`WINDOW_MIN`] to [`WINDOW`] (30 s, whisper's
    /// most and the default).
    pub window: Duration,
    /// How long a job's model stays loaded after it, for the next job (none: let go at
    /// once), at most [`KEEP_LOADED_MAX`] ([`KEEP_LOADED`]).
    pub keep_loaded: Duration,
    /// Jobs ended kept for [`Transcriber::status`] and [`Transcriber::jobs`], 0 to
    /// [`FINISHED_KEPT_MAX`] ([`FINISHED_KEPT`]).
    pub finished_kept: usize,
    /// How whisper runs: its priority ([`Priority::Lowest`] by default: the worker at the
    /// idle priority class, nice 19), the worker program, the GPU, CPU threads, how long a
    /// pass may take ([`PASS_TIMEOUT`]) and the level below which sound is quiet (a window
    /// with nothing louder isn't passed to whisper). Its language, words and caption
    /// timings are not used: each request has its own.
    pub engine: EngineConfig,
}

impl TranscribeConfig {
    /// The defaults, the models in `models_dir`.
    pub fn new(models_dir: PathBuf) -> TranscribeConfig {
        TranscribeConfig {
            models_dir,
            default_model: None,
            jobs_at_once: JOBS_AT_ONCE,
            queue: QUEUE,
            window: WINDOW,
            keep_loaded: KEEP_LOADED,
            finished_kept: FINISHED_KEPT,
            engine: EngineConfig {
                priority: Priority::Lowest,
                worker_timeout: PASS_TIMEOUT,
                ..EngineConfig::default()
            },
        }
    }

    /// Each value within its range: why not, else.
    pub fn check(&self) -> Result<(), String> {
        if !(1..=JOBS_AT_ONCE_MAX).contains(&self.jobs_at_once) {
            return Err(format!("jobs_at_once: 1 to {JOBS_AT_ONCE_MAX}"));
        }
        if !(1..=QUEUE_MAX).contains(&self.queue) {
            return Err(format!("queue: 1 to {QUEUE_MAX}"));
        }
        if !(WINDOW_MIN..=WINDOW).contains(&self.window) {
            return Err(format!(
                "window: {} s to {} s",
                WINDOW_MIN.as_secs(),
                WINDOW.as_secs()
            ));
        }
        if self.keep_loaded > KEEP_LOADED_MAX {
            return Err(format!(
                "keep_loaded: at most {} s",
                KEEP_LOADED_MAX.as_secs()
            ));
        }
        if self.finished_kept > FINISHED_KEPT_MAX {
            return Err(format!("finished_kept: at most {FINISHED_KEPT_MAX}"));
        }
        if !(Duration::from_secs(10)..=Duration::from_secs(3600))
            .contains(&self.engine.worker_timeout)
        {
            return Err("engine.worker_timeout: 10 s to 3600 s".to_owned());
        }
        if let Some(m) = &self.default_model
            && model_file(m).is_none()
        {
            return Err(format!("default_model {m:?}: one of {}", speech::names()));
        }
        Ok(())
    }
}
