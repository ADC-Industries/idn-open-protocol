//! The event stream in process (sidecar §SC.3): the same messages as `GET /api/stream`
//! sends (hello, journal events, inbox items, closing), pulled by the application one at
//! a time; items acknowledged or refused by method calls, whose Promises are the answers
//! (the WebSocket's `acked`, `rejected` and `error`).
//!
//! Delivery is the sidecar's: up to `window` items in flight, in arrival order; every item
//! not yet acknowledged is sent again by the next stream, from the first; journal events
//! from the application's cursor, or from the journal's start when the cursor isn't this
//! journal's (`events_reset`).

use crate::endpoint::Inner;
use crate::js_err;
use idn_common::sync::LockOk as _;
use idn_site_manager::link::server::SiteManager;
use napi_derive::napi;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;

/// Messages waiting for the application to pull them: the stream reads ahead this far,
/// then waits.
const AHEAD: usize = 64;
/// How often items acknowledged another way (`POST /api/inbox/{seq}/done`) are looked for,
/// to leave the window (the sidecar's ping interval).
const SWEEP_EVERY: Duration = Duration::from_secs(30);
/// How long a stream taken over waits for room for its `closing` message.
const CLOSING_WAIT: Duration = Duration::from_secs(1);

pub(crate) struct StreamOptions {
    pub events_after: Option<u64>,
    pub stream: Option<String>,
    pub window: usize,
}

/// What the stream's task and the application's calls share.
struct Shared {
    /// Items sent and not yet acknowledged or refused.
    in_flight: Mutex<BTreeSet<u64>>,
    /// Room in the window again.
    freed: tokio::sync::Notify,
}

/// The event stream (index.d.ts `EventStream` wraps it).
#[napi]
pub struct NativeStream {
    endpoint: Arc<Inner>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<serde_json::Value>>>,
    shared: Arc<Shared>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl NativeStream {
    pub(crate) fn open(endpoint: Arc<Inner>, sm: SiteManager, o: StreamOptions) -> NativeStream {
        let (tx, rx) = mpsc::channel(AHEAD);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let shared = Arc::new(Shared {
            in_flight: Mutex::new(BTreeSet::new()),
            freed: tokio::sync::Notify::new(),
        });
        endpoint.spawn(run(sm, o, tx, shared.clone(), stopped));
        NativeStream {
            endpoint,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
            shared,
            stop,
        }
    }
}

impl Drop for NativeStream {
    /// Collected without `close()`: the stream ends (its slot freed for the next).
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

#[napi]
impl NativeStream {
    /// The next message; null once the stream has ended (closed, taken over, the
    /// endpoint closed). One call at a time.
    #[napi]
    pub async fn next(&self) -> napi::Result<serde_json::Value> {
        let rx = self.rx.clone();
        let mut rx = rx.lock().await;
        Ok(rx.recv().await.unwrap_or(serde_json::Value::Null))
    }

    /// Acknowledges items once the application's database has committed them: they leave
    /// the inbox in one commit (sidecar §SC.3.2).
    #[napi]
    pub async fn ack(&self, seqs: Vec<i64>) -> napi::Result<()> {
        let seqs: Vec<u64> = seqs
            .into_iter()
            .map(|s| u64::try_from(s).map_err(|_| js_err(format_args!("{s}: not an item's seq"))))
            .collect::<napi::Result<_>>()?;
        let sm = self.endpoint.sm()?;
        let shared = self.shared.clone();
        self.endpoint
            .on_runtime(async move {
                let s2 = seqs.clone();
                tokio::task::spawn_blocking(move || sm.stream_ack(&s2))
                    .await
                    .map_err(js_err)?
                    .map_err(js_err)?;
                {
                    let mut f = shared.in_flight.lock_ok();
                    for s in &seqs {
                        f.remove(s);
                    }
                }
                shared.freed.notify_one();
                Ok(())
            })
            .await
    }

    /// Refuses an item: it becomes a dead letter with `code` and `reason` (the codes of
    /// `answers-ind3.md`), leaves the inbox, and a `dead_letter` event follows. Resolves
    /// to the dead letter's number.
    #[napi]
    pub async fn reject(
        &self,
        seq: i64,
        code: Option<String>,
        reason: Option<String>,
    ) -> napi::Result<i64> {
        let seq = u64::try_from(seq).map_err(|_| js_err(format_args!("{seq}: not an item's seq")))?;
        let sm = self.endpoint.sm()?;
        let shared = self.shared.clone();
        self.endpoint
            .on_runtime(async move {
                let n = tokio::task::spawn_blocking(move || {
                    sm.reject_item(seq, code.as_deref(), reason.as_deref().unwrap_or(""), "api")
                })
                .await
                .map_err(js_err)?
                .map_err(js_err)?;
                shared.in_flight.lock_ok().remove(&seq);
                shared.freed.notify_one();
                Ok(n as i64)
            })
            .await
    }

    /// Ends the stream: `next()` then gives what was already read ahead, then null. Items
    /// not acknowledged stay in the inbox for the next stream.
    #[napi]
    pub fn close(&self) {
        let _ = self.stop.send(true);
    }
}

/// The stream's task, on the endpoint's runtime.
async fn run(
    sm: SiteManager,
    o: StreamOptions,
    tx: mpsc::Sender<serde_json::Value>,
    shared: Arc<Shared>,
    stopped: tokio::sync::watch::Receiver<bool>,
) {
    let mut stopped = stopped;
    let Some(mut replaced) = sm.stream_take_over() else {
        // The channel is new and empty: this fits.
        let _ = tx.try_send(serde_json::json!({ "msg": "closing",
            "reason": "the Site Manager is stopping" }));
        return;
    };
    if let Err(e) = pump(&sm, o, &tx, &shared, &mut replaced, &mut stopped).await {
        idn_open_protocol::log::log(&format!("site manager: event stream: {e}"));
        let m = serde_json::json!({ "msg": "error", "error": e.to_string() });
        send(&tx, m, &mut replaced, &mut stopped).await;
    }
    sm.stream_ended();
}

/// The `closing` message a stream taken over (or stopping with the engine) is sent.
fn closing() -> serde_json::Value {
    serde_json::json!({ "msg": "closing",
        "reason": "another stream took over, or the Site Manager is stopping" })
}

/// Sends one message, unless the stream ends while it waits for room (the application
/// not pulling): closed, taken over (`closing` then, if it fits), or nobody pulling any
/// more. `false` when it ended, the message not sent: the task ends, freeing the
/// endpoint's stream for the next.
async fn send(
    tx: &mpsc::Sender<serde_json::Value>,
    m: serde_json::Value,
    replaced: &mut tokio::sync::oneshot::Receiver<()>,
    stopped: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        r = tx.send(m) => r.is_ok(),
        _ = &mut *replaced => {
            let _ = tx.try_send(closing());
            false
        }
        _ = stopped.wait_for(|s| *s) => false,
    }
}

/// Sends what is due until the stream ends. `Ok` when it ended normally (closed, taken
/// over, the endpoint stopping, nobody pulling any more).
async fn pump(
    sm: &SiteManager,
    o: StreamOptions,
    tx: &mpsc::Sender<serde_json::Value>,
    shared: &Shared,
    replaced: &mut tokio::sync::oneshot::Receiver<()>,
    stopped: &mut tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut stored = sm.events();
    let mut journal = sm.journal_watch();
    let window = o.window;
    let (id, last, version) = blocking(sm, |sm| {
        Ok((sm.stream_id()?, sm.journal_last()?, sm.health()["version"].clone()))
    })
    .await?;
    // The application's cursor, if it is this journal's and not beyond its newest (the
    // sidecar's rule: a volume put back without a new id would skip events numbered anew).
    let mut events_after = match (o.stream.as_deref(), o.events_after) {
        (Some(s), Some(n)) if s == id && n <= last => n,
        _ => 0,
    };
    let events_reset = o.events_after.is_some_and(|n| n != events_after);
    let hello = serde_json::json!({
        "msg": "hello",
        "stream": id,
        "events_after": events_after,
        "events_reset": events_reset,
        "window": window,
        "version": version,
        "revocations_applied": sm.revocations_applied(),
    });
    if !send(tx, hello, replaced, stopped).await {
        return Ok(());
    }
    let mut cursor = 0u64;
    let mut sweep = tokio::time::interval(SWEEP_EVERY);
    sweep.tick().await;
    loop {
        // The journal's new events, then items up to the window.
        let evs = blocking(sm, move |sm| sm.journal_after(events_after, 256)).await?;
        let more_events = evs.len() == 256;
        for e in evs {
            events_after = e.get("n").and_then(|n| n.as_u64()).unwrap_or(events_after);
            if !send(tx, e, replaced, stopped).await {
                return Ok(());
            }
        }
        let room = window.saturating_sub(shared.in_flight.lock_ok().len());
        let mut more_items = false;
        if room > 0 {
            let after = cursor;
            let batch = blocking(sm, move |sm| {
                Ok(sm
                    .inbox(after, room)?
                    .into_iter()
                    .map(|(seq, fp, at, it)| (seq, sm.stream_item(seq, &fp, at, &it)))
                    .collect::<Vec<_>>())
            })
            .await?;
            more_items = batch.len() == room;
            for (seq, item) in batch {
                cursor = seq;
                shared.in_flight.lock_ok().insert(seq);
                if !send(tx, item, replaced, stopped).await {
                    return Ok(());
                }
            }
        }
        if *stopped.borrow() {
            return Ok(());
        }
        if more_events || (more_items && shared.in_flight.lock_ok().len() < window) {
            continue;
        }
        tokio::select! {
            _ = &mut *replaced => {
                // Waited for a little only: the application may have stopped pulling.
                tokio::select! {
                    _ = tokio::time::timeout(CLOSING_WAIT, tx.send(closing())) => {}
                    _ = stopped.wait_for(|s| *s) => {}
                }
                return Ok(());
            }
            _ = stopped.changed() => return Ok(()),
            () = tx.closed() => return Ok(()),
            _ = stored.recv() => {}
            _ = journal.changed() => {}
            () = shared.freed.notified() => {}
            _ = sweep.tick() => {
                // Items acknowledged another way leave the window.
                let seqs: Vec<u64> = shared.in_flight.lock_ok().iter().copied().collect();
                for s in blocking(sm, move |sm| sm.inbox_gone(&seqs)).await? {
                    shared.in_flight.lock_ok().remove(&s);
                }
            }
        }
    }
}

/// A database step off the runtime's worker threads.
async fn blocking<T: Send + 'static>(
    sm: &SiteManager,
    f: impl FnOnce(&SiteManager) -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    let sm = sm.clone();
    tokio::task::spawn_blocking(move || f(&sm))
        .await
        .map_err(std::io::Error::other)?
}
