//! Transcripts of recordings, made on request only (§V.7): an administrator or the site's
//! program asks for one recording's (or a range's), Voice queues the job, hands it to the
//! transcriber the host program gave it ([`Transcriber`]: whisper in a low-priority worker
//! process, in IDN's hosts), and keeps the result with the recording, so the next ask is
//! answered at once. A transcript goes with its recording (removed, or past the retention)
//! and stays while it is protected.
//!
//! Voice keeps its own queue ([`idn_voice_audio::transcribe::queue`]; the media library has
//! another of the same kind), of [`crate::model::Settings::transcript_queue`] jobs at most,
//! and hands the transcriber [`crate::model::Settings::transcript_jobs`] of them at a time:
//! those asked one by one before those of a call for many, first come first served among
//! each. A call for many leaves some of the queue free ([`bulk_room`]). A job outlives the
//! request that asked for it. Its progress and end are published as `transcript` events
//! (`idn/site/voice/events`, an endpoint's stream).
//!
//! Without a transcriber (none given, or the host has none) nothing is made: the calls that
//! make one answer 501; transcripts kept before can still be read, searched and removed.

use crate::hub::Hub;
use crate::store::Transmission;
use idn_voice_audio::transcribe::queue::{Job, Keeper, Order, Queue, Sound};
use serde_json::{Value, json};
use std::io;
use std::sync::{Arc, OnceLock, Weak};

pub use idn_voice_audio::transcribe::{
    CANCELLED, JobState, OpenPcm, Pcm, Progress, TEXT_SHOWN, TextMatch, TranscribeJob, Transcriber,
    TranscriberModel, Transcript, TranscriptSegment,
};

/// Why nothing is transcribed: the host program gave Voice no transcriber.
pub const NO_TRANSCRIBER: &str = "this server has no transcriber: transcripts are made by a \
     host program that installs speech-to-text models and hands Voice its transcriber";

/// Of a queue of `queue` jobs, how many may wait or run for a call for many to add one
/// more: a tenth of the queue (at least one place) is left for recordings asked one by
/// one. A queue of one job leaves none.
pub fn bulk_room(queue: usize) -> usize {
    if queue <= 1 {
        return queue;
    }
    queue - (queue / 10).max(1)
}

/// A transcript job: of a recording, by its id.
pub(crate) type TranscriptJob = Job<u64>;

/// Voice's transcript jobs and the transcriber they go to (one a Voice, in its hub).
pub(crate) type Transcripts = Queue<OfRecordings>;

/// The recordings the jobs are of: the hub they and their transcripts are in, which the
/// jobs never keep alive.
#[derive(Default)]
pub(crate) struct OfRecordings(OnceLock<Weak<Hub>>);

impl OfRecordings {
    /// The hub (once).
    pub(crate) fn attach(&self, hub: Weak<Hub>) {
        let _ = self.0.set(hub);
    }

    fn hub(&self) -> Option<Arc<Hub>> {
        self.0.get().and_then(Weak::upgrade)
    }
}

impl Keeper for OfRecordings {
    type Subject = u64;
    const ORDER: Order = Order::Turns;
    const NO_TRANSCRIBER: &'static str = NO_TRANSCRIBER;

    fn at_once(&self) -> Option<usize> {
        self.hub().map(|h| h.settings().transcript_jobs as usize)
    }

    /// (It reads the store: on a thread that may wait.)
    fn sound(&self, clip: &u64) -> Result<Sound, String> {
        let hub = self.hub().ok_or(STOPPED)?;
        let rec = match hub.store.transmission(*clip) {
            Ok(Some(r)) => r,
            Ok(None) => return Err("the recording is gone".to_owned()),
            Err(e) => return Err(format!("the recording's entry: {e}")),
        };
        Ok(Sound {
            label: format!("voice:{clip}"),
            duration_ms: Some((rec.end_ms - rec.start_ms).max(0) as u64),
            source: source_of(Arc::downgrade(&hub), rec),
        })
    }

    fn keep(&self, clip: &u64, t: &Transcript) -> Result<(), String> {
        let hub = self.hub().ok_or(STOPPED)?;
        match hub.store.put_transcript(*clip, t) {
            Ok(true) => Ok(()),
            Ok(false) => Err("the recording was removed meanwhile".to_owned()),
            Err(e) => Err(format!("keeping it: {e}")),
        }
    }

    /// A job's state published as a `transcript` event (§V.10): `{"event": "transcript",
    /// "job", "id" (the recording), "language", "model", "state", "progress", "error",
    /// "by", "time_ms"}`.
    fn tell(&self, j: &TranscriptJob) {
        let Some(h) = self.hub() else { return };
        h.host.publish(
            "events",
            &json!({
                "event": "transcript",
                "job": j.job,
                "id": j.subject,
                "language": j.language,
                "model": j.model,
                "state": j.state,
                "progress": j.progress,
                "error": j.error,
                "by": j.by,
                "time_ms": crate::hub::now_ms(),
            }),
            false,
        );
    }

    fn failed(&self, clip: &u64, why: &str) {
        if let Some(h) = self.hub() {
            crate::log_as(
                h.log_name.as_deref(),
                &format!("voice: transcript of recording {clip}: {why}"),
            );
        }
    }
}

/// What a job ends with once Voice has.
const STOPPED: &str = "Voice has stopped";

/// A job as the API gives it: `{"job", "clip" (the recording), "language", "model",
/// "state", "progress", "text", "error", "by", "queued_ms", "started_ms", "ended_ms"}`.
pub(crate) fn job_json(j: &TranscriptJob) -> Value {
    let mut v = j.to_json();
    v["clip"] = json!(j.subject);
    v
}

#[cfg(feature = "opus")]
impl Pcm for crate::analyse::Decoded {
    fn rate(&self) -> u32 {
        crate::analyse::RATE
    }

    fn fill(&mut self, out: &mut [f32]) -> io::Result<usize> {
        crate::analyse::Decoded::fill(self, out)
    }
}

/// Recording `t`'s sound, decoded (48 kHz mono) when the transcriber opens it: from its file,
/// else from the site's bucket.
#[cfg(feature = "opus")]
fn source_of(hub: Weak<Hub>, t: Transmission) -> OpenPcm {
    Box::new(move || {
        let h = hub.upgrade().ok_or_else(|| io::Error::other(STOPPED))?;
        let d = crate::analyse::Decoded::open(&h, &t)?;
        Ok(Box::new(d) as Box<dyn Pcm>)
    })
}

/// Without Opus there is no sound to give (the calls that make transcripts answer 501).
#[cfg(not(feature = "opus"))]
fn source_of(_hub: Weak<Hub>, _t: Transmission) -> OpenPcm {
    Box::new(|| {
        Err(io::Error::other(
            "this server decodes no sound (built without Opus)",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tenth of the queue, at least one place, is kept from calls for many.
    #[test]
    fn a_call_for_many_leaves_room() {
        assert_eq!(bulk_room(200), 180);
        assert_eq!(bulk_room(10), 9);
        assert_eq!(bulk_room(2), 1);
        assert_eq!(bulk_room(1), 1);
    }
}
