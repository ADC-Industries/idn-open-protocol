//! Transcripts of recorded sound, made on request (feature `transcribe`): what whoever
//! asks for one (IDN Voice for its recordings, the media library for its sound) and
//! whoever makes one (a host's [`Transcriber`]: whisper's, `idn_captions::Transcriber`)
//! share. The sound handed over ([`Pcm`]), the job ([`TranscribeJob`]) and where it is
//! ([`JobState`]), the result ([`Transcript`]), the search of its text ([`TextMatch`])
//! and the limits; and the asker's queue of jobs ([`queue::Queue`]).

pub mod queue;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;

/// Sound for a transcriber: mono samples at a rate of its own, read a piece at a time (a
/// decoder, a file, samples in memory).
pub trait Pcm {
    /// Its sample rate (48 kHz for a recording; 8 kHz to 192 kHz are all fine).
    fn rate(&self) -> u32;
    /// The next samples into `out`: how many, fewer than asked only at its end (0 there).
    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize>;
}

/// A file's sound from the media worker (any file FFmpeg reads, a video too) is a
/// transcriber's as it is. Its sample 0 is at the place in the file it was asked from: a
/// transcript of a part is put on the file's time with [`Transcript::later`].
impl Pcm for idn_common::media_worker::SoundReader {
    fn rate(&self) -> u32 {
        idn_common::media_worker::SoundReader::rate(self)
    }

    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
        self.read(out)
    }
}

/// How a job's sound is opened: by the transcriber, on its own thread, when the job's turn
/// comes (one in a bucket is fetched then, not while the caller waits).
pub type OpenPcm = Box<dyn FnOnce() -> io::Result<Box<dyn Pcm>> + Send>;

/// A model the host's transcriber has installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TranscriberModel {
    /// Its name (`base.en`, `small`…).
    pub name: String,
    /// It hears English only.
    pub english_only: bool,
}

/// Told how far a job is (0 to 1) and the text so far.
pub type Progress = Box<dyn Fn(f32, &str) + Send + Sync>;

/// What is asked of a transcriber: one sound's speech written out.
pub struct TranscribeJob {
    /// The language as [`Transcriber::resolve`] gave it (`en`, `es`, … or `auto`).
    pub language: String,
    /// The model as [`Transcriber::resolve`] gave it.
    pub model: String,
    /// Its name in the transcriber's lists (`voice:ID`, `library:ID`, `library:ID/mix`,
    /// `library:ID/track K`).
    pub label: String,
    /// The sound's length when known, ms, for the progress.
    pub duration_ms: Option<u64>,
    pub source: OpenPcm,
    /// Told while the job runs (first when it starts): how far through, 0 to 1, and the
    /// text so far (its end).
    pub progress: Progress,
    /// Told once when the job ends: the transcript, or why there is none ([`CANCELLED`]
    /// for a job cancelled). On the transcriber's thread: it may write to a store.
    pub done: Box<dyn FnOnce(Result<Transcript, String>) + Send>,
}

/// The transcriber a host program gives IDN Voice (`idn_voice::Voice::set_transcriber`)
/// and the media library (`idn_library::server::LibraryServer::set_transcriber`): IDN's
/// hosts give them whisper's (`idn_captions::Transcriber`, which runs whisper in a worker
/// process at the lowest priority, one job at a time by default). One may serve both. Each
/// call returns at once; jobs run on the transcriber's own threads.
pub trait Transcriber: Send + Sync + 'static {
    /// The models installed now.
    fn models(&self) -> Vec<TranscriberModel>;
    /// The language and model a request for `language` (a code, or `auto`) with `model`
    /// (none: the transcriber's default) would run with, or why it is refused (a language
    /// it doesn't know, a model not installed or that doesn't hear the language): a
    /// refusal says which models are installed.
    fn resolve(&self, language: &str, model: Option<&str>) -> Result<(String, String), String>;
    /// Queues `job`: its number in the transcriber, or why it is refused.
    fn submit(&self, job: TranscribeJob) -> Result<u64, String>;
    /// Stops job `id` (waiting or under way; its `done` is told [`CANCELLED`]). Whether
    /// there was such a job not yet ended.
    fn cancel(&self, id: u64) -> bool;
}

/// What a job cancelled ends with.
pub const CANCELLED: &str = "cancelled";

/// `language` meaning "whichever is spoken" (the transcriber's own guess).
pub const AUTO: &str = "auto";

/// The most of a job's text it shows while it runs (its end); the transcript has all.
pub const TEXT_SHOWN: usize = 4000;

/// The longest text searched for in the transcripts kept, in characters.
pub const SEARCH_TEXT_MAX: usize = 200;
/// What a search gives when no `limit` is asked.
pub const SEARCH_DEFAULT: usize = 50;

/// The last `max` characters of `s`.
pub fn tail(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_owned();
    }
    s.chars().skip(n - max).collect()
}

/// One part of a transcript: its words and where they are in the sound (ms from its
/// start).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// A recording's speech written out, as kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transcript {
    /// The language it was heard in: the one asked for, else (`auto`) the one heard;
    /// `auto` still when there was no speech to tell it by.
    pub language: String,
    /// The model that made it.
    pub model: String,
    /// When it was made (ms since 1970).
    pub made_ms: i64,
    /// The sound's length, ms.
    pub duration_ms: u64,
    /// The whole text, its segments one space apart.
    pub text: String,
    pub segments: Vec<TranscriptSegment>,
}

impl Transcript {
    /// Its segments' times `ms` later: one made of a part of a file, from `ms` on, with the
    /// file's own times. (`duration_ms` stays the part's.)
    #[must_use]
    pub fn later(mut self, ms: u64) -> Transcript {
        for s in &mut self.segments {
            s.start_ms = s.start_ms.saturating_add(ms);
            s.end_ms = s.end_ms.saturating_add(ms);
        }
        self
    }

    /// As JSON: `{language, model, made_ms, duration_ms, text, segments: [{start_ms,
    /// end_ms, text}]}`.
    pub fn to_json(&self) -> Value {
        json!({
            "language": self.language,
            "model": self.model,
            "made_ms": self.made_ms,
            "duration_ms": self.duration_ms,
            "text": self.text,
            "segments": self.segments,
        })
    }

    /// Read back from [`to_json`](Self::to_json)'s form: `None` when it isn't one. A
    /// language and segments are asked for; the rest may be missing.
    pub fn from_json(v: &Value) -> Option<Transcript> {
        Some(Transcript {
            language: v["language"].as_str()?.to_owned(),
            model: v["model"].as_str().unwrap_or("").to_owned(),
            made_ms: v["made_ms"].as_i64().unwrap_or(0),
            duration_ms: v["duration_ms"].as_u64().unwrap_or(0),
            text: v["text"].as_str().unwrap_or("").to_owned(),
            segments: v["segments"]
                .as_array()?
                .iter()
                .filter_map(|s| {
                    Some(TranscriptSegment {
                        start_ms: s["start_ms"].as_u64()?,
                        end_ms: s["end_ms"].as_u64()?,
                        text: s["text"].as_str()?.to_owned(),
                    })
                })
                .collect(),
        })
    }
}

/// Where a job is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum JobState {
    /// Waiting: in its asker's queue, or handed to the transcriber and waiting there.
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl JobState {
    /// Its name: `queued`, `running`, `done`, `failed`, `cancelled`.
    pub fn name(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }

    /// Whether it has ended (done, failed or cancelled).
    pub fn ended(self) -> bool {
        matches!(
            self,
            JobState::Done | JobState::Failed | JobState::Cancelled
        )
    }
}

/// What a search looks for: a text, any case, as a whole word or anywhere.
pub struct TextMatch {
    needle: String,
    whole_word: bool,
}

impl TextMatch {
    /// `text` (trimmed; none for an empty one).
    pub fn new(text: &str, whole_word: bool) -> Option<TextMatch> {
        let needle = text.trim().to_lowercase();
        (!needle.is_empty()).then_some(TextMatch { needle, whole_word })
    }

    /// Whether `text` has it: anywhere, or (whole word) with no letter or digit just
    /// before or after.
    pub fn hits(&self, text: &str) -> bool {
        let hay = text.to_lowercase();
        hay.match_indices(self.needle.as_str()).any(|(i, m)| {
            !self.whole_word
                || (hay[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_alphanumeric())
                    && hay[i + m.len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_alphanumeric()))
        })
    }

    /// The segments of `t` that have the text, by their places: each that has it, and
    /// where it runs over from one segment into the next, both.
    pub fn segments(&self, t: &Transcript) -> Vec<usize> {
        let mut out = Vec::new();
        for (i, s) in t.segments.iter().enumerate() {
            if self.hits(&s.text) {
                out.push(i);
            } else if let Some(n) = t.segments.get(i + 1)
                && !self.hits(&n.text)
                && self.hits(&format!("{} {}", s.text.trim(), n.text.trim()))
            {
                out.extend([i, i + 1]);
            }
        }
        out.dedup();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Any case; a whole word only when asked; a phrase across words.
    #[test]
    fn text_is_found_in_any_case_and_as_a_whole_word() {
        let m = TextMatch::new(" Gate ", false).unwrap();
        assert!(m.hits("the GATE is open"));
        assert!(m.hits("the gates are open"));
        let w = TextMatch::new("gate", true).unwrap();
        assert!(w.hits("Gate two, open."));
        assert!(w.hits("by the gate"));
        assert!(!w.hits("the gates are open"));
        assert!(!w.hits("tailgate"));
        // A later match counts when the first isn't a whole word.
        assert!(w.hits("tailgate at the gate"));
        let phrase = TextMatch::new("north gate", true).unwrap();
        assert!(phrase.hits("Truck at the North Gate."));
        assert!(TextMatch::new("  ", false).is_none());
        // Accented letters are letters.
        let es = TextMatch::new("camión", true).unwrap();
        assert!(es.hits("El CAMIÓN llegó"));
        assert!(!TextMatch::new("camión", true).unwrap().hits("camiónes"));
        assert_eq!(tail("abcdef", 3), "def");
        assert_eq!(tail("ab", 3), "ab");
    }

    fn transcript(parts: &[&str]) -> Transcript {
        Transcript {
            language: "en".into(),
            model: "small".into(),
            made_ms: 7,
            duration_ms: 900,
            text: parts.join(" "),
            segments: parts
                .iter()
                .enumerate()
                .map(|(i, p)| TranscriptSegment {
                    start_ms: i as u64 * 100,
                    end_ms: i as u64 * 100 + 100,
                    text: (*p).to_owned(),
                })
                .collect(),
        }
    }

    /// A part's transcript put on its file's time: every segment, nothing else.
    #[test]
    fn a_parts_times_are_moved_to_the_files() {
        let t = transcript(&["so", "it is"]);
        let moved = t.clone().later(60_000);
        let times = |t: &Transcript| -> Vec<(u64, u64)> {
            t.segments.iter().map(|s| (s.start_ms, s.end_ms)).collect()
        };
        assert_eq!(times(&moved), [(60_000, 60_100), (60_100, 60_200)]);
        assert_eq!((moved.duration_ms, &moved.text), (t.duration_ms, &t.text));
        assert_eq!(t.clone().later(0), t);
    }

    /// The segments that have a text, and both where it runs from one into the next.
    #[test]
    fn a_text_over_two_segments_is_in_both() {
        let t = transcript(&["at the north", "gate now", "a gate", "none"]);
        let of = |text: &str| TextMatch::new(text, false).unwrap().segments(&t);
        assert_eq!(of("gate"), [1, 2]);
        assert_eq!(of("north gate"), [0, 1]);
        assert!(of("south").is_empty());
    }

    /// The form transcripts are kept in and answered with, the same by `to_json` and by
    /// serde, and read back by both; a state's name the same by both.
    #[test]
    fn a_transcripts_json() {
        let t = transcript(&["so", "it is"]);
        assert_eq!(
            serde_json::to_string(&t).unwrap(),
            r#"{"language":"en","model":"small","made_ms":7,"duration_ms":900,"text":"so it is","segments":[{"start_ms":0,"end_ms":100,"text":"so"},{"start_ms":100,"end_ms":200,"text":"it is"}]}"#
        );
        assert_eq!(t.to_json(), serde_json::to_value(&t).unwrap());
        assert_eq!(Transcript::from_json(&t.to_json()), Some(t.clone()));
        assert_eq!(
            serde_json::from_value::<Transcript>(t.to_json()).unwrap(),
            t
        );
        assert!(Transcript::from_json(&json!({"language": "en"})).is_none());
        for s in [
            JobState::Queued,
            JobState::Running,
            JobState::Done,
            JobState::Failed,
            JobState::Cancelled,
        ] {
            assert_eq!(json!(s), s.name());
        }
    }
}
