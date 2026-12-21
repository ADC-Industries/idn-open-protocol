//! The transcriber IDN Voice takes (feature `voice`): a [`Transcriber`] as Voice's
//! [`idn_voice::Transcriber`], for its recordings' transcripts made on request. A host that
//! runs Voice starts one transcriber for the process and hands it over:
//!
//! ```no_run
//! # fn wire(voice: &idn_voice::Voice, models: std::path::PathBuf) -> Result<(), String> {
//! let t = idn_captions::Transcriber::start(idn_captions::TranscribeConfig::new(models))?;
//! voice.set_transcriber(Some(idn_captions::voice::for_voice(t)));
//! # Ok(())
//! # }
//! ```
//!
//! Voice keeps its own queue and hands jobs over a few at a time (its site's
//! `transcript_jobs`); the transcriber runs them as its own configuration says.

use crate::transcribe::{JobState, JobStatus, OpenSource, PcmSource, Request, Transcriber};
use std::sync::Arc;

/// A recording's sound as Voice opens it, read by the transcriber.
struct FromVoice(Box<dyn idn_voice::Pcm>);

impl PcmSource for FromVoice {
    fn rate(&self) -> u32 {
        self.0.rate()
    }

    fn fill(&mut self, out: &mut [f32]) -> std::io::Result<usize> {
        self.0.fill(out)
    }
}

/// `t` as Voice takes a transcriber ([`idn_voice::Voice::set_transcriber`]). Its clones
/// are the same queue: one may serve Voice and the host's other callers together.
pub fn for_voice(t: Transcriber) -> Arc<dyn idn_voice::Transcriber> {
    Arc::new(ForVoice(t))
}

/// A [`Transcriber`] as Voice's.
struct ForVoice(Transcriber);

impl idn_voice::Transcriber for ForVoice {
    fn models(&self) -> Vec<idn_voice::TranscriberModel> {
        self.0
            .models()
            .into_iter()
            .map(|m| idn_voice::TranscriberModel {
                name: m.name,
                english_only: m.english_only,
            })
            .collect()
    }

    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String> {
        self.0.resolve(language, model)
    }

    fn submit(&self, job: idn_voice::TranscribeJob) -> Result<u64, String> {
        let idn_voice::TranscribeJob {
            language,
            model,
            label,
            duration_ms,
            source,
            progress,
            done,
        } = job;
        let open: OpenSource =
            Box::new(move || source().map(|p| Box::new(FromVoice(p)) as Box<dyn PcmSource>));
        self.0.submit(
            Request {
                language,
                model: Some(model),
                label,
                duration_ms,
                words: String::new(),
            },
            open,
            // (Voice is told only while the job runs: its own state says the rest.)
            Some(Box::new(move |s: &JobStatus| {
                if s.state == JobState::Running {
                    progress(s.progress, &s.text);
                }
            })),
            Box::new(move |r| {
                done(r.map(|t| {
                    idn_voice::Transcript {
                        language: t.language,
                        model: t.model,
                        made_ms: t.made_ms,
                        duration_ms: t.duration_ms,
                        text: t.text,
                        segments: t
                            .segments
                            .into_iter()
                            .map(|s| idn_voice::TranscriptSegment {
                                start_ms: s.start_ms,
                                end_ms: s.end_ms,
                                text: s.text,
                            })
                            .collect(),
                    }
                }))
            }),
        )
    }

    fn cancel(&self, id: u64) -> bool {
        self.0.cancel(id)
    }
}
