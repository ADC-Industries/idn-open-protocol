//! How transcripts of Voice's recordings are made (§V.7), by whichever program runs Voice.

use std::path::{Path, PathBuf};
#[cfg(feature = "transcripts")]
use std::sync::Arc;

/// How transcripts of Voice's recordings are made on request (§V.7): by whisper on this
/// machine, when the program is built with it; nothing is downloaded for one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceTranscripts {
    /// The folder the models are read from (`ggml-NAME.bin`); `None`: `models` in the
    /// state folder.
    pub models_dir: Option<PathBuf>,
    /// The program whisper runs in at the lowest priority (one that serves as a captions
    /// worker); `None`: looked for beside this program and where helpers are.
    pub worker: Option<PathBuf>,
    /// whisper runs in this process, at normal priority, with no worker program.
    pub in_process: bool,
    /// The CPU threads one transcript job uses, in the worker or in this process; 0 (the
    /// default): all but two.
    pub threads: usize,
}

impl VoiceTranscripts {
    /// These settings from the environment: `IDN_VOICE_TRANSCRIPT_MODELS` (the models'
    /// folder), `IDN_VOICE_TRANSCRIPT_WORKER` (the worker program),
    /// `IDN_VOICE_TRANSCRIPT_IN_PROCESS` (`on`: no worker) and
    /// `IDN_VOICE_TRANSCRIPT_THREADS` (a job's CPU threads; not a number: the default).
    pub fn from_env() -> VoiceTranscripts {
        let var = idn_common::switches::value;
        let path = |name: &str| {
            var(name)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        };
        VoiceTranscripts {
            models_dir: path("IDN_VOICE_TRANSCRIPT_MODELS"),
            worker: path("IDN_VOICE_TRANSCRIPT_WORKER"),
            in_process: var("IDN_VOICE_TRANSCRIPT_IN_PROCESS")
                .is_some_and(|v| idn_common::text::parse_on_off(&v) == Some(true)),
            threads: var("IDN_VOICE_TRANSCRIPT_THREADS")
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0),
        }
    }

    /// The folder under the state folder the store's copy of it leaves out for the
    /// models: the default one ([`MODELS_FOLDER`](idn_common::speech::MODELS_FOLDER)), or
    /// the one set when it is inside `dir`. Models are large files put there by hand, never
    /// the store's to keep.
    pub fn folder_left_out(&self, dir: &Path) -> Option<String> {
        match &self.models_dir {
            None => Some(idn_common::speech::MODELS_FOLDER.to_owned()),
            Some(set) => {
                let rel = set.strip_prefix(dir).ok()?.to_str()?.replace('\\', "/");
                (!rel.is_empty()).then_some(rel)
            }
        }
    }
}

/// The transcriber Voice's transcripts are made with as `set` says: whisper at the lowest
/// priority in a worker program, or in this process when asked; the models read from
/// `set`'s folder or `models` under `dir`.
#[cfg(feature = "transcripts")]
pub fn transcriber(
    set: &VoiceTranscripts,
    dir: &Path,
) -> Result<Arc<dyn idn_voice::Transcriber>, String> {
    let models = set
        .models_dir
        .clone()
        .unwrap_or_else(|| idn_common::speech::models_dir(dir));
    let mut cfg = idn_captions::TranscribeConfig::new(models);
    cfg.engine.worker = set.worker.clone();
    cfg.engine.threads = set.threads;
    if set.in_process {
        cfg.engine.priority = idn_captions::Priority::Normal;
    }
    let t = idn_captions::Transcriber::start(cfg)?;
    Ok(Arc::new(t))
}
