//! A screen session from its start to its end: allowed, captured, its pictures sent up.

use super::*;
use crate::link::screen::ScreenParams;

#[derive(Deserialize, Default)]
struct StartBody {
    session: String,
    monitor: Option<u32>,
    fps: Option<u32>,
    bitrate: Option<u64>,
    pointer: Option<bool>,
    #[serde(default)]
    notify: bool,
    #[serde(default)]
    control: bool,
    #[serde(default)]
    user: String,
}

impl Remote {
    pub(super) async fn start(
        self: &Arc<Self>,
        payload: &[u8],
        via: Uplink,
    ) -> io::Result<serde_json::Value> {
        let b: StartBody = serde_json::from_slice(payload).map_err(bad_request)?;
        if b.session.is_empty() {
            return Err(bad_request("no session id"));
        }
        let session = b.session.clone();
        // One start a session: a start sent again (a held command resent after the link
        // dropped) while the first is asking or running would replace its question or
        // run a second capture under the same id.
        {
            let running = self.sessions.lock_ok().contains_key(&session);
            if running || !self.starting.lock_ok().insert(session.clone()) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    Code::Busy.why("this session is starting or running already"),
                ));
            }
        }
        struct Starting<'a>(&'a Remote, String);
        impl Drop for Starting<'_> {
            fn drop(&mut self) {
                let mut starting = self.0.starting.lock_ok();
                starting.remove(&self.1);
                self.0.cancelled.lock_ok().remove(&self.1);
            }
        }
        let _starting = Starting(self, session.clone());
        // Stopped meanwhile.
        let stopped_early = || self.cancelled.lock_ok().contains(&session);
        let early = "stopped before it started";
        let stopped =
            || io::Error::new(io::ErrorKind::ConnectionRefused, Code::Conflict.why(early));
        let user = if b.user.is_empty() {
            "someone".to_owned()
        } else {
            b.user.clone()
        };
        // The Node's own switch first (refused, and audited, when off).
        if let Err(e) = self.check_enabled() {
            self.refused(&via, &session, &user, b.control, &e.to_string());
            return Err(e);
        }
        // Unattended support off: the person at the machine allows it first, and then
        // always sees the notice.
        let mut notify = b.notify;
        let asked = !via.unattended(self);
        if asked {
            if let Err(why) = self.ask(&session, &user, b.control).await {
                self.refused(&via, &session, &user, b.control, &why.text);
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, why));
            }
            // (Turned off meanwhile: refused all the same.)
            if let Err(e) = self.check_enabled() {
                self.refused(&via, &session, &user, b.control, &e.to_string());
                return Err(e);
            }
            notify = true;
        }
        if stopped_early() {
            self.refused(&via, &session, &user, b.control, early);
            return Err(stopped());
        }
        let fps = b.fps.unwrap_or(15).clamp(1, 60);
        let bitrate = b.bitrate.unwrap_or(4_000_000);
        let pointer = b.pointer.unwrap_or(true);
        let stop = Arc::new(AtomicBool::new(false));
        let want_key = Arc::new(AtomicBool::new(false));
        // The pictures reach the pump through this channel, from the helper (the worker)
        // or from a local capture thread. A bounded channel drops old pictures on a slow
        // link rather than piling them up.
        let (tx, rx) = tokio::sync::mpsc::channel::<crate::link::worker::ScreenFrame>(4);
        // For a worker session, the pump's end of the channel is kept so the helper's
        // pictures (routed through feed_frame) reach it, and the params so the capture can
        // resume on reconnect. A local capture hands `tx` to its thread instead.
        let (mut frame_tx, mut params) = (None, None);
        let notice = crate::link::worker::SessionNotice {
            user: user.clone(),
            control: b.control,
            notify,
        };
        let (w, h) = match self.worker() {
            Some(worker) => {
                let p = crate::link::worker::CaptureParams {
                    monitor: b.monitor,
                    fps,
                    bitrate,
                    pointer,
                };
                let size = worker.start_capture(&session, p, &notice).await?;
                frame_tx = Some(Pictures::new(tx));
                params = Some(p);
                size
            }
            None => {
                let sp = ScreenParams {
                    monitor: b.monitor,
                    fps,
                    bitrate,
                    pointer,
                };
                let size = self
                    .start_local_capture(sp, stop.clone(), want_key.clone(), tx)
                    .await?;
                // Captured here, in the person's session: the notice shown from here too.
                if notify && self.interactive() {
                    self.banners.lock_ok().insert(
                        session.clone(),
                        crate::link::notice::Banner::show(&user, b.control),
                    );
                }
                size
            }
        };
        let controlling = b.control;
        // Stopped, or remote support turned off (unattended support, when nobody was asked),
        // while the capture opened: it is closed again. Looked at under the sessions' lock,
        // which turning it off takes to end the sessions there: this one is either refused
        // here or among those it ends.
        let refused = {
            let mut sessions = self.sessions.lock_ok();
            let refused = self
                .check_enabled()
                .err()
                .or_else(|| stopped_early().then(stopped))
                .or_else(|| {
                    (!asked && !via.unattended(self)).then(|| {
                        io::Error::new(
                            io::ErrorKind::ConnectionRefused,
                            Code::NotAllowed.why("the site's unattended support was turned off"),
                        )
                    })
                });
            if refused.is_none() {
                sessions.insert(
                    session.clone(),
                    SessionHandle {
                        stop: stop.clone(),
                        want_key,
                        user: user.clone(),
                        controlling,
                        notify,
                        unasked: (!asked).then(|| via.clone()),
                        frame_tx: frame_tx.take(),
                        params: params.take(),
                    },
                );
            }
            refused
        };
        if let Some(e) = refused {
            stop.store(true, Ordering::Relaxed);
            if let Some(w) = self.worker() {
                w.stop_capture(&session);
            }
            self.banners.lock_ok().remove(&session);
            self.refused(&via, &session, &user, controlling, &e.to_string());
            return Err(e);
        }
        let me = self.clone();
        let writer_stop = stop;
        self.station
            .session(&session, &user, controlling, notify, true);
        self.audit(&via, "start", &session, &user, controlling, notify);
        // The pump last: one that ends at once (the link just dropped) then finds the
        // session to remove and the banner to turn off.
        let (session2, user2) = (session.clone(), user.clone());
        crate::link::client::runtime().spawn(async move {
            me.pump(via, session2, user2, controlling, notify, rx, writer_stop)
                .await;
        });
        Ok(serde_json::json!({ "width": w, "height": h }))
    }

    /// Captures on a local thread (no helper): the pictures go to `tx` as [`crate::link::worker::ScreenFrame`].
    /// The screen's size once it is open, waited for [`CAPTURE_WAIT`] at most without
    /// holding the runtime's thread (the link's other work stood still with it).
    async fn start_local_capture(
        &self,
        params: ScreenParams,
        stop: Arc<AtomicBool>,
        want_key: Arc<AtomicBool>,
        tx: tokio::sync::mpsc::Sender<crate::link::worker::ScreenFrame>,
    ) -> io::Result<(u32, u32)> {
        let (size_tx, size_rx) = tokio::sync::oneshot::channel::<(u32, u32)>();
        std::thread::Builder::new()
            .name("idn-remote-capture".into())
            .spawn(move || {
                let mut cap = screen::open(&params);
                // (Opened too late: nobody waits for it, closed again.)
                if size_tx.send(cap.size()).is_err() {
                    return;
                }
                while !stop.load(Ordering::Relaxed) {
                    if want_key.swap(false, Ordering::Relaxed) {
                        cap.want_keyframe();
                    }
                    match cap.next() {
                        Ok(pic) => {
                            let f = crate::link::worker::ScreenFrame {
                                keyframe: pic.keyframe,
                                pts_ms: pic.pts_ms,
                                data: pic.data,
                            };
                            if tx.blocking_send(f).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            idn_open_protocol::log::log(&format!("remote: capture ended: {e}"));
                            break;
                        }
                    }
                }
            })?;
        capture_size(size_rx, CAPTURE_WAIT).await
    }

    /// Opens the session's stream (by `via`, the way its start came) and writes each
    /// picture up it until the session ends (idn-site-manager.md §SM.10.3), then cleans up
    /// (banner off, audit, and the worker's capture).
    #[allow(clippy::too_many_arguments)]
    async fn pump(
        self: Arc<Self>,
        via: Uplink,
        session: String,
        user: String,
        controlling: bool,
        notify: bool,
        mut rx: tokio::sync::mpsc::Receiver<crate::link::worker::ScreenFrame>,
        writer_stop: Arc<AtomicBool>,
    ) {
        let opened = match via.open_screen(&session).await {
            Ok(x) => Some(x),
            Err(e) => {
                idn_open_protocol::log::log(&format!("remote: opening the screen stream: {e}"));
                None
            }
        };
        if let Some(mut s) = opened {
            while let Some(f) = rx.recv().await {
                if writer_stop.load(Ordering::Relaxed) {
                    break;
                }
                let buf = picture_record(f.keyframe, f.pts_ms, &f.data);
                if s.write(&buf).await.is_err() {
                    break;
                }
            }
            s.finish().await;
        }
        writer_stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker() {
            w.stop_capture(&session);
        }
        self.sessions.lock_ok().remove(&session);
        self.release_held(&session);
        self.banners.lock_ok().remove(&session);
        self.station
            .session(&session, &user, controlling, notify, false);
        self.audit(&via, "end", &session, &user, controlling, notify);
    }
}

/// How long a local capture may take to open.
const CAPTURE_WAIT: Duration = Duration::from_secs(5);

/// The size a capture's thread says as it opened, waited for `limit` at most.
pub(super) async fn capture_size(
    size: tokio::sync::oneshot::Receiver<(u32, u32)>,
    limit: Duration,
) -> io::Result<(u32, u32)> {
    match tokio::time::timeout(limit, size).await {
        Ok(Ok(size)) => Ok(size),
        _ => Err(io::Error::other(
            Code::Timeout.why("the screen capture didn't open in time"),
        )),
    }
}
