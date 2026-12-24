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
use idn_common::code::Code;
use idn_site_manager::link::server::SiteManager;
use idn_site_manager::link::server::sidecar::PumpHandle;
use napi_derive::napi;
use std::sync::{Arc, OnceLock};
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
    /// `None`: the sidecar's default.
    pub window: Option<usize>,
}

/// The event stream (index.d.ts `EventStream` wraps it).
#[napi]
pub struct NativeStream {
    endpoint: Arc<Inner>,
    rx: Arc<tokio::sync::Mutex<mpsc::Receiver<serde_json::Value>>>,
    /// The pump's handle once the stream has started (acknowledgements and refusals).
    items: Arc<OnceLock<Arc<PumpHandle>>>,
    stop: tokio::sync::watch::Sender<bool>,
}

impl NativeStream {
    pub(crate) fn open(endpoint: Arc<Inner>, sm: SiteManager, o: StreamOptions) -> NativeStream {
        let (tx, rx) = mpsc::channel(AHEAD);
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let items = Arc::new(OnceLock::new());
        endpoint.spawn(run(sm, o, tx, items.clone(), stopped));
        NativeStream {
            endpoint,
            rx: Arc::new(tokio::sync::Mutex::new(rx)),
            items,
            stop,
        }
    }

    fn items(&self) -> napi::Result<Arc<PumpHandle>> {
        self.items.get().cloned().ok_or_else(|| {
            js_err(Code::NotRunning.why("the stream hasn't started: no items to answer yet"))
        })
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
            .map(|s| u64::try_from(s).map_err(|_| js_err(format!("{s}: not an item's seq"))))
            .collect::<napi::Result<_>>()?;
        let items = self.items()?;
        self.endpoint
            .on_runtime(async move { items.ack(seqs).await.map_err(js_err) })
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
        let seq = u64::try_from(seq).map_err(|_| js_err(format!("{seq}: not an item's seq")))?;
        let items = self.items()?;
        self.endpoint
            .on_runtime(async move {
                items
                    .reject(
                        seq,
                        code,
                        reason.unwrap_or_default(),
                        idn_site_manager::link::http::LINK_KEY_CALLER,
                    )
                    .await
                    .map(|n| n as i64)
                    .map_err(js_err)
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
    items: Arc<OnceLock<Arc<PumpHandle>>>,
    stopped: tokio::sync::watch::Receiver<bool>,
) {
    let mut stopped = stopped;
    let Some(mut replaced) = sm.stream_take_over() else {
        // The channel is new and empty: this fits.
        let _ = tx.try_send(serde_json::json!({ "msg": "closing",
            "reason": "the Site Manager is stopping" }));
        return;
    };
    if let Err(e) = pump(&sm, o, &tx, &items, &mut replaced, &mut stopped).await {
        idn_open_protocol::log::log(&format!("site manager: event stream: {e}"));
        let m = serde_json::json!({ "msg": "error", "error": e.to_string(),
            "code": idn_common::code::code_of(&e).as_str() });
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

/// Sends what the shared pump has due ([`idn_site_manager::link::server::sidecar::EventPump`],
/// the WebSocket's own) until the stream ends. `Ok` when it ended normally (closed, taken
/// over, the endpoint stopping, nobody pulling any more).
async fn pump(
    sm: &SiteManager,
    o: StreamOptions,
    tx: &mpsc::Sender<serde_json::Value>,
    items: &OnceLock<Arc<PumpHandle>>,
    replaced: &mut tokio::sync::oneshot::Receiver<()>,
    stopped: &mut tokio::sync::watch::Receiver<bool>,
) -> std::io::Result<()> {
    let (hello, mut pump) = sm
        .event_pump(o.stream.as_deref(), o.events_after, o.window)
        .await?;
    let handle = pump.handle();
    let _ = items.set(handle.clone());
    if !send(tx, hello, replaced, stopped).await {
        return Ok(());
    }
    let mut sweep = tokio::time::interval(SWEEP_EVERY);
    sweep.tick().await;
    loop {
        let (due, more) = pump.due().await?;
        for m in due {
            if !send(tx, m, replaced, stopped).await {
                return Ok(());
            }
        }
        if *stopped.borrow() {
            return Ok(());
        }
        if more {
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
            () = pump.changed() => {}
            _ = sweep.tick() => handle.sweep().await?,
        }
    }
}
