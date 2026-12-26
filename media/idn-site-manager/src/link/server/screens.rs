//! Screen sessions (idn-site-manager.md §SM.10.3, idn-site-manager.md §SM.10.4): started and stopped, their viewers, the
//! machine's pictures relayed to them, their input and chat forwarded.
//!
//! A machine is reached whichever connection it is on (§SM.10.7): its link when it is
//! linked, else its trust connection on the LAN ([`SiteManager::remote_command`]). The
//! session table, the consent and unattended checks, the audit, chat and the relay are
//! the same both ways; the pictures come up a link stream (`OP_SCREEN`) or a dedicated
//! trust stream (`<idn_screen session="…"/>`, [`TrustTraffic`]), the same records.

use super::*;
use crate::machine_ops::machine_refusal;
use idn_common::code::{Code, Refusal};
use idn_open_protocol::trust::{MAX_REMOTE_PAYLOAD, check_remote_text, remote_payload_size};

/// The Site Manager's side of what Nodes send over their trust connections
/// (§SM.10.7): remote support's audit messages and the screen streams of machines with
/// no link.
struct TrustTraffic {
    sm: WeakSiteManager,
    rt: tokio::runtime::Handle,
}

impl idn_authority::NodeTraffic for TrustTraffic {
    fn message(&self, fingerprint: &str, kind: &str, payload: &str) {
        let Some(sm) = self.sm.upgrade() else {
            return;
        };
        // Only remote support's records come this way (the machine's session events and
        // the station's chat replies), to the site's audit as the link's `audit.*` do.
        let Some(rest) = kind
            .strip_prefix("audit.")
            .filter(|r| *r == "remote" || *r == "chat")
        else {
            return;
        };
        let detail: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
        let machine = sm.machine(fingerprint).map(|m| m.topic).unwrap_or_default();
        sm.machine_audit(fingerprint, &machine, rest, detail);
    }

    fn accept_stream(
        &self,
        fingerprint: &str,
        first: &idn_open_protocol::xml::Element,
    ) -> Result<(), Refusal> {
        let sm = self
            .sm
            .upgrade()
            .ok_or_else(|| Code::NotRunning.why("the Site Manager is stopping"))?;
        if first.name != "idn_screen" {
            return Err(Code::Unsupported.why(format!("no streams of kind {:?} here", first.name)));
        }
        let session = first.attr("session").unwrap_or("");
        let ours =
            sm.0.screens
                .lock_ok()
                .get(session)
                .is_some_and(|s| s.fp == fingerprint);
        if ours {
            Ok(())
        } else {
            Err(Code::NotFound.why("no such screen session for this machine"))
        }
    }

    fn stream(
        &self,
        fingerprint: &str,
        first: &idn_open_protocol::xml::Element,
        stream: std::net::TcpStream,
    ) {
        let Some(sm) = self.sm.upgrade() else {
            return;
        };
        let session = first.attr("session").unwrap_or("").to_owned();
        if !sm.takes_pictures(&session, fingerprint) {
            return;
        }
        let mut r = std::io::BufReader::new(stream);
        // The same records as a link stream's, until it ends or the session does.
        while let Some((head, data)) = read_picture(&mut r) {
            if !sm.relay_picture(&session, &head, &data) {
                break;
            }
        }
        // When the stream ends, so does the session (its viewers see it end).
        let still =
            sm.0.screens
                .lock_ok()
                .get(&session)
                .is_some_and(|s| s.fp == fingerprint);
        if still {
            self.rt.spawn(async move {
                sm.end_screen(&session, "the machine's stream ended").await;
            });
        }
    }
}

/// A machine's refusal of a remote support request, with the code it gave.
fn machine_said(body: &[u8]) -> io::Error {
    io::Error::other(machine_refusal(body))
}

/// A text over what a machine takes at once.
fn too_large(why: String) -> io::Error {
    Code::TooLarge.io_as(io::ErrorKind::InvalidInput, why)
}

/// The largest picture taken from a machine, either way: well over a 4K keyframe. (A session
/// holds a few of them while a viewer is slow: [`PICTURES_HELD`].)
const MAX_PICTURE: usize = 8 << 20;

/// Pictures held for a slow viewer at most; past it the oldest go, and it starts again at the
/// next keyframe.
const PICTURES_HELD: usize = 16;

impl ScreenSession {
    /// A session of `user`'s on machine `fp`, reached by `via`, with nobody watching yet.
    pub(super) fn new(fp: String, via: &'static str, control: bool, user: &str) -> ScreenSession {
        ScreenSession {
            fp,
            via,
            frames: broadcast::channel(PICTURES_HELD).0,
            last_keyframe: Mutex::new(None),
            control,
            user: user.to_owned(),
            started_ms: wire::now_ms(),
            viewers: std::sync::atomic::AtomicUsize::new(0),
            streamed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

/// One picture record from a blocking reader (a trust stream): its 13-byte head (keyframe
/// flag, timestamp, length) and its H.264; `None` at the end or on a bad record.
fn read_picture(r: &mut impl std::io::Read) -> Option<([u8; 13], Vec<u8>)> {
    let mut head = [0u8; 13];
    r.read_exact(&mut head).ok()?;
    let len = u32::from_le_bytes([head[9], head[10], head[11], head[12]]) as usize;
    if len > MAX_PICTURE {
        return None;
    }
    use std::io::Read as _;
    // (As it comes, not into a buffer of the size claimed.)
    let mut data = Vec::new();
    std::io::Read::take(&mut *r, len as u64)
        .read_to_end(&mut data)
        .ok()?;
    (data.len() == len).then_some((head, data))
}

impl SiteManager {
    /// Takes the Nodes' remote-support traffic over their trust connections (§SM.10.7):
    /// set on the site authority at the start.
    pub(super) fn take_node_traffic(&self) {
        self.0.authority.set_node_traffic(Arc::new(TrustTraffic {
            sm: self.downgrade(),
            rt: tokio::runtime::Handle::current(),
        }));
    }

    /// Which way machine `fp` is reached for remote support now (§SM.10.7): `link` when
    /// it is linked (preferred: the link reaches it beyond the LAN, and its screen stream
    /// follows the link's adaptation), else `lan` when its Node is on the trust
    /// connection; `None` when neither.
    pub fn remote_via(&self, fp: &str) -> Option<&'static str> {
        if self.0.online.lock_ok().contains_key(fp) {
            return Some("link");
        }
        self.0.authority.node_online(fp).then_some("lan")
    }

    /// A remote-support request (`remote.*`) to machine `fp` and its answer (status,
    /// payload) (§SM.10.7): over its link when it is linked, else over its trust
    /// connection (`<remote>` inside `idn_node_set`), the same requests and answers.
    pub async fn remote_command(
        &self,
        fp: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let via = self.remote_via(fp).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "the machine isn't connected")
        })?;
        self.remote_command_via(fp, via, kind, payload, timeout)
            .await
    }

    /// [`remote_command`](Self::remote_command) by way `via` only (`link` or `lan`): a
    /// session's requests go the way it started (§SM.10.7). `NotConnected` when that way
    /// is gone. A request over [`MAX_REMOTE_PAYLOAD`] as it travels is refused, either
    /// way (the trust connection can't carry one; the link refuses it alike).
    async fn remote_command_via(
        &self,
        fp: &str,
        via: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let text = String::from_utf8(payload).map_err(idn_common::err::invalid_data)?;
        let size = remote_payload_size(&text);
        if size > MAX_REMOTE_PAYLOAD {
            return Err(Code::TooLarge.io_as(
                io::ErrorKind::InvalidInput,
                format_args!(
                    "the request is too large for remote support ({} KiB; at most {} KiB)",
                    size.div_ceil(1024),
                    MAX_REMOTE_PAYLOAD >> 10
                ),
            ));
        }
        let gone = |what: &str| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                format!("the machine's {what} is gone"),
            )
        };
        match via {
            "link" => {
                if !self.0.online.lock_ok().contains_key(fp) {
                    return Err(gone("link"));
                }
                self.command(fp, kind, text.into_bytes(), timeout).await
            }
            _ => {
                if !self.0.authority.node_online(fp) {
                    return Err(gone("trust connection"));
                }
                let (a, fp, kind) = (self.0.authority.clone(), fp.to_owned(), kind.to_owned());
                tokio::task::spawn_blocking(move || a.remote_node(&fp, &kind, &text, timeout))
                    .await
                    .map_err(io::Error::other)?
                    .map(|(st, p)| (st, p.into_bytes()))
            }
        }
    }

    /// A session's request by the way it started (§SM.10.7). When that way is gone the
    /// session ends (its viewers see it end, the audit says why) rather than going
    /// another way.
    async fn session_command(
        &self,
        session: &str,
        fp: &str,
        via: &'static str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)> {
        let r = self
            .remote_command_via(fp, via, kind, payload, timeout)
            .await;
        if let Err(e) = &r
            && e.kind() == io::ErrorKind::NotConnected
        {
            self.end_session_gone(session, &e.to_string());
        }
        r
    }

    /// Ends `session` whose way to the machine is gone (nothing to tell the machine that
    /// way): off the table, its viewers' streams closed, audited with `reason`.
    fn end_session_gone(&self, session: &str, reason: &str) {
        let Some(sess) = self.0.screens.lock_ok().remove(session) else {
            return;
        };
        let machine = self.machine(&sess.fp).map(|m| m.topic).unwrap_or_default();
        self.audit(
            &sess.user,
            &machine,
            "session.end",
            serde_json::json!({ "session": session, "via": sess.via, "reason": reason }),
        );
    }

    /// Starts a screen session on a connected machine: registers it, asks the machine to
    /// capture, and returns (session id, width, height). Refused at the machine (the
    /// person there said no, nobody was there to ask, its remote support is off): an
    /// error of kind `PermissionDenied` with the machine's reason.
    ///
    /// The start runs to its end in a task of its own: the caller dropping this (a browser
    /// that left while the machine asks its person) doesn't leave a capture started at the
    /// machine with no session ending it.
    pub async fn start_screen(
        &self,
        fp: &str,
        params: serde_json::Value,
        user: &str,
    ) -> io::Result<(String, u64, u64)> {
        let (me, fp, user) = (self.clone(), fp.to_owned(), user.to_owned());
        tokio::spawn(async move { me.start_screen_whole(&fp, params, &user).await })
            .await
            .map_err(io::Error::other)?
    }

    async fn start_screen_whole(
        &self,
        fp: &str,
        params: serde_json::Value,
        user: &str,
    ) -> io::Result<(String, u64, u64)> {
        let session = idn_open_protocol::random::token_hex(16);
        let control = params
            .get("control")
            .and_then(|c| c.as_bool())
            .unwrap_or(false);
        let notify = params
            .get("notify")
            .and_then(|n| n.as_bool())
            .unwrap_or(true);
        let via = self.remote_via(fp).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "the machine isn't connected")
        })?;
        let sess = Arc::new(ScreenSession::new(fp.to_owned(), via, control, user));
        self.0.screens.lock_ok().insert(session.clone(), sess);
        let mut body = params;
        if let Some(o) = body.as_object_mut() {
            o.insert("session".into(), session.clone().into());
            o.insert("user".into(), user.into());
            o.insert("notify".into(), notify.into());
        }
        // Without the site's unattended support the machine asks the person there first
        // and waits up to 60 seconds for an answer (§SM.10.2).
        let unattended = self.remote_unattended_for(fp);
        let wait = if unattended {
            Duration::from_secs(15)
        } else {
            Duration::from_secs(80)
        };
        // The way recorded for the session: its start goes that way too.
        let r = self
            .remote_command_via(
                fp,
                via,
                "remote.screen.start",
                serde_json::to_vec(&body).unwrap_or_default(),
                wait,
            )
            .await;
        match r {
            Ok((wire::ST_OK, p)) => {
                let j: serde_json::Value = serde_json::from_slice(&p).unwrap_or_default();
                let w = j.get("width").and_then(|v| v.as_u64()).unwrap_or(0);
                let h = j.get("height").and_then(|v| v.as_u64()).unwrap_or(0);
                let machine = self.machine(fp).map(|m| m.topic).unwrap_or_default();
                self.audit(
                    user,
                    &machine,
                    "session.start",
                    serde_json::json!({
                        "session": session,
                        "control": control,
                        "notify": notify,
                        "unattended": unattended,
                        "via": via,
                    }),
                );
                // A session no browser opens (a blocked pop-up, an API client that only
                // starts) ends: the machine would capture and send for nobody.
                let (me, id) = (self.clone(), session.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    let unwatched =
                        me.0.screens.lock_ok().get(&id).is_some_and(|s| {
                            s.viewers.load(std::sync::atomic::Ordering::SeqCst) == 0
                        });
                    if unwatched {
                        me.end_screen(&id, "no viewer").await;
                    }
                });
                Ok((session, w, h))
            }
            Ok((status, p)) => {
                // Refused at the machine (the person there said no, nobody was there to
                // ask, its remote support is off) or failed there: its reason, audited.
                self.0.screens.lock_ok().remove(&session);
                let no = machine_refusal(&p);
                let machine = self.machine(fp).map(|m| m.topic).unwrap_or_default();
                self.audit(
                    user,
                    &machine,
                    "session.refused",
                    serde_json::json!({
                        "session": session,
                        "control": control,
                        "unattended": unattended,
                        "refused": status == wire::ST_REFUSED,
                        "reason": no.text,
                        "code": no.code,
                    }),
                );
                // A refusal (no, nobody to ask, remote support off) is the machine's
                // answer, not a failure: `PermissionDenied`, so the API says 403.
                Err(if status == wire::ST_REFUSED {
                    no.code.io_as(io::ErrorKind::PermissionDenied, no.text)
                } else {
                    no.code.io_as(io::ErrorKind::Other, no.text)
                })
            }
            Err(e) => {
                self.0.screens.lock_ok().remove(&session);
                // No answer in time (the request went, the machine may still start):
                // told to stop, so no capture runs unwatched. Nothing to tell when the
                // way to it is gone.
                if e.kind() != io::ErrorKind::NotConnected {
                    let _ = self
                        .remote_command_via(
                            fp,
                            via,
                            "remote.screen.stop",
                            serde_json::json!({ "session": session })
                                .to_string()
                                .into_bytes(),
                            Duration::from_secs(5),
                        )
                        .await;
                }
                Err(e)
            }
        }
    }

    /// Ends a screen session (and tells the machine).
    pub async fn stop_screen(&self, session: &str, user: &str) -> io::Result<()> {
        self.stop_screen_as(session, user, true).await
    }

    /// [`stop_screen`](Self::stop_screen) asked by `user`: another's session only when
    /// `others` (an operator; a viewer listed every session and ended an operator's control
    /// session mid-work).
    pub async fn stop_screen_as(&self, session: &str, user: &str, others: bool) -> io::Result<()> {
        let sess = {
            let mut screens = self.0.screens.lock_ok();
            match screens.get(session) {
                Some(s) if !others && s.user != user => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "another user's session: an operator ends it",
                    ));
                }
                _ => screens.remove(session),
            }
        };
        if let Some(sess) = sess {
            self.screen_stopped(session, &sess).await;
            let machine = self.machine(&sess.fp).map(|m| m.topic).unwrap_or_default();
            self.audit(
                user,
                &machine,
                "session.end",
                serde_json::json!({ "session": session }),
            );
        }
        Ok(())
    }

    /// Ends a screen session no person stopped (its last viewer left, none came, the
    /// machine's stream ended, its viewer's right to it is gone): audited under the session's own user, with `reason` (it
    /// was audited with the reason as the user, and who held the session lost).
    pub(in crate::link) async fn end_screen(&self, session: &str, reason: &str) {
        let sess = self.0.screens.lock_ok().remove(session);
        let Some(sess) = sess else {
            return;
        };
        self.screen_stopped(session, &sess).await;
        let machine = self.machine(&sess.fp).map(|m| m.topic).unwrap_or_default();
        self.audit(
            &sess.user,
            &machine,
            "session.end",
            serde_json::json!({ "session": session, "reason": reason }),
        );
    }

    /// The machine told a session taken off the table has ended, the way it started;
    /// nothing to tell when that way is gone.
    async fn screen_stopped(&self, session: &str, sess: &ScreenSession) {
        let _ = self
            .remote_command_via(
                &sess.fp,
                sess.via,
                "remote.screen.stop",
                serde_json::json!({ "session": session })
                    .to_string()
                    .into_bytes(),
                Duration::from_secs(5),
            )
            .await;
    }

    /// Whether a screen session is running here.
    pub fn has_screen(&self, session: &str) -> bool {
        self.0.screens.lock_ok().contains_key(session)
    }

    /// What a browser needs to watch a session: its frames, the latest keyframe, whether
    /// it allows control, and the machine's fingerprint.
    pub fn screen_watch(&self, session: &str) -> Option<ScreenWatch> {
        let s = self.0.screens.lock_ok();
        let sess = s.get(session)?;
        Some((
            sess.frames.subscribe(),
            sess.last_keyframe.lock_ok().clone(),
            sess.control,
            sess.fp.clone(),
        ))
    }

    /// A browser started watching `session`: count it so the session can end when the
    /// last viewer leaves.
    pub fn viewer_joined(&self, session: &str) {
        if let Some(s) = self.0.screens.lock_ok().get(session) {
            s.viewers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// A browser stopped watching `session`; if it was the last, the session ends and the
    /// machine stops capturing (idn-site-manager.md §SM.10.3).
    pub async fn viewer_left(&self, session: &str) {
        let last = {
            let screens = self.0.screens.lock_ok();
            match screens.get(session) {
                // fetch_sub returns the previous count; 1 means this was the last viewer.
                Some(s) => s.viewers.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1,
                None => false,
            }
        };
        if last {
            self.end_screen(session, "viewer left").await;
        }
    }

    /// The running sessions (`GET /api/screens`).
    pub fn screens(&self) -> Vec<serde_json::Value> {
        // Each machine's topic read once the lock is let go: every picture relayed waits
        // on it.
        let listed: Vec<(String, serde_json::Value)> = self
            .0
            .screens
            .lock_ok()
            .iter()
            .map(|(id, s)| {
                let v = serde_json::json!({
                    "session": id,
                    "fp": s.fp,
                    "machine": null,
                    "user": s.user,
                    "control": s.control,
                    "started_ms": s.started_ms,
                    "via": s.via,
                });
                (s.fp.clone(), v)
            })
            .collect();
        listed
            .into_iter()
            .map(|(fp, mut v)| {
                v["machine"] = serde_json::json!(self.machine(&fp).map(|m| m.topic));
                v
            })
            .collect()
    }

    /// Reads a machine's screen stream and fans the pictures out to the browsers watching
    /// the session (idn-site-manager.md §SM.10.3): only a session on machine `fp`. When the stream ends, so
    /// does the session (its viewers see it end instead of waiting).
    pub(super) async fn relay_screen(
        &self,
        fp: &str,
        session: String,
        r: idn_link::transport::Recv,
    ) {
        if !self.takes_pictures(&session, fp) {
            return;
        }
        self.relay_pictures(&session, r).await;
        if self.0.screens.lock_ok().contains_key(&session) {
            self.end_screen(&session, "the machine's stream ended")
                .await;
        }
    }

    /// Whether a stream of pictures of `session` that machine `fp` opened is taken: the
    /// session is on that machine, and this is the first. (Each held a picture of its own, and
    /// a machine could open any number.)
    fn takes_pictures(&self, session: &str, fp: &str) -> bool {
        use std::sync::atomic::Ordering;
        let screens = self.0.screens.lock_ok();
        screens
            .get(session)
            .is_some_and(|s| s.fp == fp && !s.streamed.swap(true, Ordering::Relaxed))
    }

    async fn relay_pictures(
        &self,
        session: &str,
        mut r: impl tokio::io::AsyncRead + Unpin + std::marker::Send,
    ) {
        use tokio::io::AsyncReadExt;
        loop {
            let mut head = [0u8; 13];
            if r.read_exact(&mut head).await.is_err() {
                break;
            }
            let len = u32::from_le_bytes([head[9], head[10], head[11], head[12]]) as usize;
            if len > MAX_PICTURE {
                break;
            }
            // (As it comes, not into a buffer of the size claimed.)
            let mut data = Vec::new();
            let read = (&mut r).take(len as u64).read_to_end(&mut data).await;
            if read.is_err() || data.len() != len {
                break;
            }
            if !self.relay_picture(session, &head, &data) {
                break;
            }
        }
    }

    /// One picture record from the machine (its 13-byte head and its H.264), whichever
    /// way it came, to the browsers watching `session` as the browser's record (keyframe
    /// flag, the machine's timestamp, the H.264); the latest keyframe kept. False once the
    /// session is gone.
    fn relay_picture(&self, session: &str, head: &[u8; 13], data: &[u8]) -> bool {
        let mut rec = Vec::with_capacity(9 + data.len());
        rec.push(head[0]);
        rec.extend_from_slice(&head[1..9]);
        rec.extend_from_slice(data);
        let rec = Arc::new(rec);
        let sessions = self.0.screens.lock_ok();
        let Some(sess) = sessions.get(session) else {
            return false;
        };
        if head[0] != 0 {
            *sess.last_keyframe.lock_ok() = Some(rec.clone());
        }
        let _ = sess.frames.send(rec);
        true
    }

    /// Forwards a viewer's input to the machine (idn-site-manager.md §SM.10.4); returns the clipboard text if
    /// one was asked for.
    pub async fn send_input(
        &self,
        session: &str,
        events: serde_json::Value,
    ) -> io::Result<serde_json::Value> {
        let (fp, via) = self
            .0
            .screens
            .lock_ok()
            .get(session)
            .map(|s| (s.fp.clone(), s.via))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no such session"))?;
        // A clipboard over the cap is refused here, whichever way the session goes.
        for e in events.as_array().into_iter().flatten() {
            if e.get("t").and_then(|t| t.as_str()) == Some("clipboardset") {
                let text = e.get("text").and_then(|t| t.as_str()).unwrap_or("");
                check_remote_text("the clipboard", text).map_err(too_large)?;
            }
        }
        let body = serde_json::json!({ "session": session, "events": events });
        let (st, p) = self
            .session_command(
                session,
                &fp,
                via,
                "remote.input",
                serde_json::to_vec(&body).unwrap_or_default(),
                Duration::from_secs(5),
            )
            .await?;
        if st == wire::ST_OK {
            Ok(serde_json::from_slice(&p).unwrap_or(serde_json::json!({})))
        } else {
            Err(machine_said(&p))
        }
    }

    /// Machine `fp`'s monitors, as it lists them (`remote.monitors`): each `{index, id,
    /// name, width, height, primary}`, `index` what a screen session's `monitor` takes.
    /// Asked the way the machine is reached now; a machine with remote support off
    /// refuses.
    pub async fn machine_monitors(&self, fp: &str) -> io::Result<Vec<serde_json::Value>> {
        let (st, p) = self
            .remote_command(
                fp,
                "remote.monitors",
                b"{}".to_vec(),
                Duration::from_secs(10),
            )
            .await?;
        if st != wire::ST_OK {
            return Err(machine_said(&p));
        }
        Ok(monitors_of(&p))
    }

    /// Sends a chat message to a machine's operator (idn-site-manager.md §SM.10.5): the
    /// way the machine's screen session started when one runs (§SM.10.7), else the way it
    /// is reached now. A message over
    /// [`MAX_REMOTE_TEXT`](idn_open_protocol::trust::MAX_REMOTE_TEXT) as it travels is
    /// refused.
    pub async fn send_chat(&self, fp: &str, from: &str, text: &str) -> io::Result<()> {
        check_remote_text("the chat message", text).map_err(too_large)?;
        let body = serde_json::json!({ "from": from, "text": text });
        let payload = serde_json::to_vec(&body).unwrap_or_default();
        let running = self
            .0
            .screens
            .lock_ok()
            .iter()
            .find(|(_, s)| s.fp == fp)
            .map(|(id, s)| (id.clone(), s.via));
        let wait = Duration::from_secs(10);
        let (st, p) = match running {
            Some((session, via)) => {
                self.session_command(&session, fp, via, "remote.chat", payload, wait)
                    .await?
            }
            None => {
                self.remote_command(fp, "remote.chat", payload, wait)
                    .await?
            }
        };
        let machine = self.machine(fp).map(|m| m.topic).unwrap_or_default();
        self.audit(
            from,
            &machine,
            "chat",
            serde_json::json!({ "text": text, "to_station": true }),
        );
        if st == wire::ST_OK {
            Ok(())
        } else {
            Err(machine_said(&p))
        }
    }
}

/// The monitors in a machine's answer to `remote.monitors` (`{"monitors": […]}`); none
/// when it isn't one.
fn monitors_of(answer: &[u8]) -> Vec<serde_json::Value> {
    serde_json::from_slice::<serde_json::Value>(answer)
        .ok()
        .and_then(|v| v.get("monitors").and_then(|m| m.as_array().cloned()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session no person stopped (its last viewer left) is audited under its own user,
    /// with the reason beside it (the reason stood in for the user).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_no_one_stopped_is_audited_under_its_user() {
        let d = idn_common::testing::TempDir::new("idn-sm-screen-end");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let sess = ScreenSession::new("ab".repeat(32), "link", true, "sam");
        sm.0.screens.lock_ok().insert("s1".into(), Arc::new(sess));
        // Listed with its machine's topic (none: no record of it here).
        let listed = sm.screens();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["session"], "s1");
        assert_eq!(listed[0]["user"], "sam");
        assert!(listed[0]["machine"].is_null(), "{}", listed[0]);
        sm.viewer_joined("s1");
        sm.viewer_left("s1").await;
        assert!(!sm.has_screen("s1"), "ended with its last viewer");
        let me = sm.clone();
        let log = tokio::task::spawn_blocking(move || me.audit_log(0, 50))
            .await
            .unwrap()
            .unwrap();
        let (_, end) = log
            .iter()
            .find(|(_, l)| l["action"] == "session.end")
            .expect("its end audited");
        assert_eq!(end["user"], "sam");
        assert_eq!(end["detail"]["reason"], "viewer left");
        sm.shutdown().await;
    }

    /// A machine has one stream of pictures a session, whichever way it opens another, and a
    /// picture over the largest ends it, both ways.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_sessions_pictures_are_bounded() {
        let d = idn_common::testing::TempDir::new("idn-sm-screen-bound");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let fp = "ab".repeat(32);
        let sess = ScreenSession::new(fp.clone(), "link", true, "sam");
        let mut seen = sess.frames.subscribe();
        sm.0.screens.lock_ok().insert("s1".into(), Arc::new(sess));
        assert!(!sm.takes_pictures("s1", &"cd".repeat(32)), "another's");
        assert!(sm.takes_pictures("s1", &fp));
        assert!(!sm.takes_pictures("s1", &fp), "a second stream");
        let picture = |claimed: usize, sent: usize| {
            let mut b = vec![1u8; 9];
            b.extend_from_slice(&(claimed as u32).to_le_bytes());
            b.resize(13 + sent, 7);
            b
        };
        // One whole, one over the largest, one after it: the first alone is taken.
        let mut all = picture(100, 100);
        all.extend(picture(MAX_PICTURE + 1, 0));
        all.extend(picture(100, 100));
        sm.relay_pictures("s1", &all[..]).await;
        assert_eq!(seen.try_recv().unwrap().len(), 109);
        assert!(seen.try_recv().is_err());
        let mut r = &all[..];
        assert_eq!(read_picture(&mut r).unwrap().1.len(), 100);
        assert!(read_picture(&mut r).is_none());
        // One cut short.
        assert!(read_picture(&mut &picture(100, 50)[..]).is_none());
        sm.shutdown().await;
    }

    /// A machine's answer to `remote.monitors` gives its monitors; anything else none.
    #[test]
    fn a_machines_monitors_are_read_from_its_answer() {
        let m = monitors_of(
            br#"{"monitors":[{"index":0,"id":"DP-1","name":"Left","width":1920,"height":1080,"primary":true},{"index":1}]}"#,
        );
        assert_eq!(m.len(), 2);
        assert!(m[0]["id"] == "DP-1" && m[1]["index"] == 1);
        assert!(monitors_of(b"{}").is_empty());
        assert!(monitors_of(b"not json").is_empty());
    }
}
