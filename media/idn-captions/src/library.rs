//! The transcriber the media library takes (feature `library`): a [`Transcriber`] as the
//! library's [`idn_library::transcripts::Transcriber`], for transcripts of its sound items
//! and desk recordings made on request. A host that serves a library starts one
//! transcriber for the process (the same one Voice may take) and hands it over:
//!
//! ```no_run
//! # fn wire(
//! #     lib: &idn_library::server::LibraryServer,
//! #     models: std::path::PathBuf,
//! # ) -> Result<(), String> {
//! let t = idn_captions::Transcriber::start(idn_captions::TranscribeConfig::new(models))?;
//! lib.set_transcriber(Some(idn_captions::library::for_library(t)));
//! # Ok(())
//! # }
//! ```
//!
//! The library keeps its own queue and hands jobs over a few at a time (its
//! `jobs_at_once`); the transcriber runs them as its own configuration says.

use crate::transcribe::{JobState, JobStatus, OpenSource, PcmSource, Request, Transcriber};
use idn_library::transcripts as lib;
use std::sync::Arc;

/// The library's sound for a job, read by the transcriber.
struct FromLibrary(Box<dyn lib::Pcm>);

impl PcmSource for FromLibrary {
    fn rate(&self) -> u32 {
        self.0.rate()
    }

    fn fill(&mut self, out: &mut [f32]) -> std::io::Result<usize> {
        self.0.fill(out)
    }
}

/// `t` as the library takes a transcriber
/// ([`idn_library::server::LibraryServer::set_transcriber`]). Its clones are the same
/// queue: one may serve the library, Voice and the host's other callers together.
pub fn for_library(t: Transcriber) -> Arc<dyn lib::Transcriber> {
    Arc::new(ForLibrary(t))
}

/// A [`Transcriber`] as the library's.
struct ForLibrary(Transcriber);

impl lib::Transcriber for ForLibrary {
    fn models(&self) -> Vec<lib::TranscriberModel> {
        self.0
            .models()
            .into_iter()
            .map(|m| lib::TranscriberModel {
                name: m.name,
                english_only: m.english_only,
            })
            .collect()
    }

    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String> {
        self.0.resolve(language, model)
    }

    fn submit(&self, job: lib::TranscribeJob) -> Result<u64, String> {
        let lib::TranscribeJob {
            language,
            model,
            label,
            duration_ms,
            source,
            progress,
            done,
        } = job;
        let open: OpenSource =
            Box::new(move || source().map(|p| Box::new(FromLibrary(p)) as Box<dyn PcmSource>));
        self.0.submit(
            Request {
                language,
                model: Some(model),
                label,
                duration_ms,
                words: String::new(),
            },
            open,
            // (The library is told only while the job runs: its own state says the rest.)
            Some(Box::new(move |s: &JobStatus| {
                if s.state == JobState::Running {
                    progress(s.progress, &s.text);
                }
            })),
            Box::new(move |r| {
                done(r.map(|t| {
                    lib::Transcript {
                        language: t.language,
                        model: t.model,
                        made_ms: t.made_ms,
                        duration_ms: t.duration_ms,
                        text: t.text,
                        segments: t
                            .segments
                            .into_iter()
                            .map(|s| lib::TranscriptSegment {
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
