//! The event stream's one algorithm (sidecar §SC.3), for every transport: the HTTP
//! WebSocket (`GET /api/stream`) and the in-process stream of an embedding program
//! (`idn-site-manager-napi`). The hello (the application's cursor checked, the stream's
//! id, version and compatible machine versions), the journal's events in batches, the
//! inbox's items up to the window, items acknowledged another way leaving the window, and
//! acknowledgements and refusals. The transport only carries the messages.

use super::*;
use std::collections::BTreeSet;

/// Journal events read at once.
const JOURNAL_BATCH: usize = 256;
/// The window when none is asked for, and its bounds.
pub const DEFAULT_WINDOW: usize = 64;
pub const MAX_WINDOW: usize = 1000;

/// What a stream's pump and the calls that acknowledge or refuse its items share.
pub struct PumpHandle {
    /// Not kept running by the handle: an application may hold a stream it has closed
    /// for as long as it likes, and the Site Manager it was on still stops and lets its
    /// database go.
    sm: WeakSiteManager,
    /// Items sent and not yet acknowledged or refused.
    in_flight: std::sync::Mutex<BTreeSet<u64>>,
    /// Room in the window again.
    freed: tokio::sync::Notify,
}

/// One stream's position: its journal cursor, its inbox cursor and the items in flight
/// ([`PumpHandle`]).
pub struct EventPump {
    sm: SiteManager,
    handle: Arc<PumpHandle>,
    events_after: u64,
    cursor: u64,
    window: usize,
    stored: broadcast::Receiver<Event>,
    journal: tokio::sync::watch::Receiver<u64>,
    /// Voice's live notices from this stream's start ([`SiteManager::voice_notice`]).
    voice: broadcast::Receiver<Arc<serde_json::Value>>,
    /// A notice taken while waiting ([`EventPump::changed`]), sent with the next due.
    voice_held: Option<Arc<serde_json::Value>>,
    /// The last wait ended for Voice's notices alone: the next due reads nothing else
    /// (no journal or inbox read for each one).
    voice_only: bool,
}

impl SiteManager {
    /// A stream from the application's cursor (`stream`, `events_after`: from the start
    /// when it isn't this journal's, or is ahead of it, and the hello says so,
    /// `events_reset`), with up to `window` items in flight (`None`: the default; at most
    /// [`MAX_WINDOW`]): its hello message and its pump.
    pub async fn event_pump(
        &self,
        stream: Option<&str>,
        events_after: Option<u64>,
        window: Option<usize>,
    ) -> io::Result<(serde_json::Value, EventPump)> {
        let window = window.unwrap_or(DEFAULT_WINDOW).clamp(1, MAX_WINDOW);
        let stored = self.events();
        let journal = self.journal_watch();
        let voice = self.voice_notices();
        let (id, last) = blocking(self, |sm| Ok((sm.stream_id()?, sm.journal_last()?))).await?;
        // The application's cursor, if it belongs to this stream and isn't ahead of the
        // journal (a volume put back without a new stream id: the numbers went back, and
        // the events given them anew would be skipped). Otherwise from the start; repeats
        // are told apart by `id`.
        let after = match (stream, events_after) {
            (Some(s), Some(n)) if s == id && n <= last => n,
            _ => 0,
        };
        let events_reset = events_after.is_some_and(|n| n != after);
        if events_reset {
            self.log(&format!(
                "site manager: event stream: the application's cursor ({} of stream {}) isn't \
                 this journal's (stream {id}, newest {last}): sent from the start",
                events_after.unwrap_or(0),
                stream.unwrap_or("none"),
            ));
        }
        let hello = serde_json::to_value(Hello {
            msg: "hello",
            stream: id.to_string(),
            events_after: after,
            events_reset,
            window,
            version: env!("CARGO_PKG_VERSION"),
            // The machine versions it works with (§SC.3.5).
            compat: self.compat_range(),
            revocations_applied: self.revocations_applied(),
        })
        .unwrap_or_default();
        let handle = Arc::new(PumpHandle {
            sm: self.downgrade(),
            in_flight: std::sync::Mutex::new(BTreeSet::new()),
            freed: tokio::sync::Notify::new(),
        });
        Ok((
            hello,
            EventPump {
                sm: self.clone(),
                handle,
                events_after: after,
                cursor: 0,
                window,
                stored,
                journal,
                voice,
                voice_held: None,
                voice_only: false,
            },
        ))
    }
}

impl EventPump {
    /// The handle that acknowledges and refuses this stream's items (from other tasks too).
    pub fn handle(&self) -> Arc<PumpHandle> {
        self.handle.clone()
    }

    /// What is due now, in order: Voice's live notices, the journal's new events, then
    /// items up to the window (in flight from now). `true` with them: more is due at once
    /// (ask again before waiting, [`changed`](Self::changed)).
    pub async fn due(&mut self) -> io::Result<(Vec<serde_json::Value>, bool)> {
        let mut out = self.voice_due();
        if std::mem::take(&mut self.voice_only) {
            return Ok((out, false));
        }
        let after = self.events_after;
        let events = blocking(&self.sm, move |sm| sm.journal_after(after, JOURNAL_BATCH)).await?;
        let more_events = events.len() == JOURNAL_BATCH;
        for e in &events {
            self.events_after = e
                .get("n")
                .and_then(|n| n.as_u64())
                .unwrap_or(self.events_after);
        }
        out.extend(events);
        let room = self
            .window
            .saturating_sub(self.handle.in_flight.lock_ok().len());
        let mut more_items = false;
        if room > 0 {
            let after = self.cursor;
            let batch = blocking(&self.sm, move |sm| {
                Ok(sm
                    .inbox(after, room)?
                    .into_iter()
                    .map(|(seq, fp, at, it)| (seq, sm.stream_item(seq, &fp, at, &it)))
                    .collect::<Vec<_>>())
            })
            .await?;
            more_items = batch.len() == room;
            let mut f = self.handle.in_flight.lock_ok();
            for (seq, item) in batch {
                self.cursor = seq;
                f.insert(seq);
                out.push(item);
            }
        }
        let more =
            more_events || (more_items && self.handle.in_flight.lock_ok().len() < self.window);
        Ok((out, more))
    }

    /// Waits until something may be due: a new inbox item, a journal event, room in the
    /// window, one of Voice's notices. The other items stored meanwhile are taken with it:
    /// a burst of N wakes the next [`due`](Self::due) once, not N times.
    pub async fn changed(&mut self) {
        if self.voice_held.is_some() {
            return;
        }
        let mut voice = None;
        tokio::select! {
            _ = self.stored.recv() => {}
            _ = self.journal.changed() => {}
            () = self.handle.freed.notified() => {}
            r = self.voice.recv() => voice = Some(r),
        }
        // Woken by a notice with nothing stored or journaled meanwhile: the next due sends
        // the notices alone. (Room freed meanwhile stays pending: the next wait ends at
        // once for it.)
        self.voice_only = voice.is_some()
            && self.stored.is_empty()
            && !self.journal.has_changed().unwrap_or(true);
        match voice {
            Some(Ok(v)) => self.voice_held = Some(v),
            Some(Err(broadcast::error::RecvError::Lagged(n))) => self.sm.voice_notices_lost(n),
            // (The sender lives as long as the Site Manager, which this holds.)
            Some(Err(broadcast::error::RecvError::Closed)) | None => {}
        }
        while let Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) = self.stored.try_recv() {}
    }

    /// Voice's notices that came since the last due, oldest first; those a slow reader
    /// let fall past the queue's room are counted as lost.
    fn voice_due(&mut self) -> Vec<serde_json::Value> {
        let mut out: Vec<serde_json::Value> = self
            .voice_held
            .take()
            .map(|v| (*v).clone())
            .into_iter()
            .collect();
        loop {
            match self.voice.try_recv() {
                Ok(v) => out.push((*v).clone()),
                Err(broadcast::error::TryRecvError::Lagged(n)) => self.sm.voice_notices_lost(n),
                Err(_) => return out,
            }
        }
    }
}

impl PumpHandle {
    /// The Site Manager the stream is on, while it runs.
    fn sm(&self) -> io::Result<SiteManager> {
        self.sm.upgrade().ok_or_else(|| {
            idn_common::code::Code::NotRunning
                .io_as(io::ErrorKind::NotConnected, "the Site Manager has stopped")
        })
    }

    /// Items committed by the application: gone from the inbox in one commit (§SC.3.2),
    /// and out of the window.
    pub async fn ack(&self, seqs: Vec<u64>) -> io::Result<()> {
        let s2 = seqs.clone();
        blocking(&self.sm()?, move |sm| sm.stream_ack(&s2)).await?;
        {
            let mut f = self.in_flight.lock_ok();
            for s in &seqs {
                f.remove(s);
            }
        }
        self.freed.notify_one();
        Ok(())
    }

    /// An item refused: a dead letter with `code` and `reason` (by `by`), out of the
    /// inbox and the window; the dead letter's number.
    pub async fn reject(
        &self,
        seq: u64,
        code: Option<String>,
        reason: String,
        by: &str,
    ) -> io::Result<u64> {
        let by = by.to_owned();
        let n = blocking(&self.sm()?, move |sm| {
            sm.reject_item(seq, code.as_deref(), &reason, &by)
        })
        .await?;
        self.in_flight.lock_ok().remove(&seq);
        self.freed.notify_one();
        Ok(n)
    }

    /// Items acknowledged another way (`POST /api/inbox/{seq}/done`) leave the window.
    pub async fn sweep(&self) -> io::Result<()> {
        let seqs: Vec<u64> = self.in_flight.lock_ok().iter().copied().collect();
        let gone = blocking(&self.sm()?, move |sm| sm.inbox_gone(&seqs)).await?;
        {
            let mut f = self.in_flight.lock_ok();
            for s in gone {
                f.remove(&s);
            }
        }
        self.freed.notify_one();
        Ok(())
    }
}

/// A database step off the runtime's worker threads (the stream's, the sidecar API's,
/// an embedding program's).
pub async fn blocking<T: Send + 'static>(
    sm: &SiteManager,
    f: impl FnOnce(&SiteManager) -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let sm = sm.clone();
    tokio::task::spawn_blocking(move || f(&sm))
        .await
        .map_err(io::Error::other)?
}

/// The first message of every stream (the napi binding's `HelloMessage`, held to its
/// index.d.ts by `crate::dts`).
#[derive(serde::Serialize, schemars::JsonSchema)]
pub(crate) struct Hello {
    pub msg: &'static str,
    pub stream: String,
    pub events_after: u64,
    pub events_reset: bool,
    pub window: usize,
    pub version: &'static str,
    pub compat: serde_json::Value,
    pub revocations_applied: bool,
}
