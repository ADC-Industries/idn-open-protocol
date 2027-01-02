//! An input's worker thread: how it starts, its loop, and what it does with each thing
//! that arrives.

use super::*;

/// What [`Worker::next_message`] leaves the loop to do.
pub(super) enum Next {
    /// A message to handle.
    Message(Incoming),
    /// Nothing: dealt with, or nothing came in time.
    Again,
    /// The input ends.
    End,
}

/// What an incoming item comes to ([`Worker::frame_in`]).
enum Arrived {
    /// A frame, the way it came, and its control connection if it came on one.
    Frame(Frame, &'static str, Option<u32>),
    /// Nothing to handle: dealt with, or not this session's.
    Nothing,
    /// The active source is lost, and why.
    Lost(String),
}

impl Worker {
    pub(super) fn new(
        cfg: InputConfig,
        queue: Arc<Queue>,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<(Instant, Incoming)>();
        let tx = Inbox {
            tx,
            video_waiting: Arc::default(),
            audio_waiting: Arc::default(),
            video_lost: Arc::default(),
            queue: queue.clone(),
        };
        let intake = Intake::open(&cfg, &queue, &stop, &tx)?;
        let sound = SoundState::new(cfg.wants_lossless());
        let linking = Linking::new(&cfg);
        let sync = cfg.sync.clone().map(crate::sync::Receiver::new);
        let site_seen_enrolled = cfg
            .secure
            .as_ref()
            .and_then(|s| s.site.as_ref())
            .is_some_and(|s| s.ca_id().is_some());
        let full_name = crate::discovery::full_name(&hostname(), &cfg.receiver_name);
        let report = Reporting::new(monitor::advertise(&cfg, &full_name, &queue));
        Ok(Worker {
            session: Session::new(cfg.picture_rate),
            intake,
            video: VideoState::new(cfg.low_bandwidth),
            sound,
            linking,
            finding: Finding::new(),
            router: Router::default(),
            sync,
            report,
            cfg,
            queue,
            stop,
            tx,
            rx: Lanes::new(rx),
            came: None,
            read: None,
            conns: BTreeMap::new(),
            next_conn: 0,
            active: 0,
            routing: None,
            pending_lost: None,
            tally: (false, false),
            full_name,
            require_checked: Instant::now(),
            site_seen_enrolled,
            machine_epoch: 0,
            mc_failed: None,
            mc_doubt: Default::default(),
        })
    }

    pub(super) fn emit(&self, e: InputEvent) {
        self.queue.push(e);
    }

    /// A session ended without a connection state saying so (yet): [`Input::identify`]
    /// says not connected from now on, not Ok for a request nobody would send (§E.29).
    pub(super) fn identify_down(&self) {
        let mut i = self.queue.identify.lock_ok();
        i.connected = false;
        i.supported = false;
        i.asked = None;
    }

    /// Hands a decoded picture or audio block over: at once, or with sync at its
    /// presentation time (§E.14.5).
    pub(super) fn present(
        &mut self,
        e: InputEvent,
        video: bool,
        timestamp: i64,
        rate: Option<(u32, u32)>,
        field: u32,
        received: Instant,
    ) {
        match &mut self.sync {
            None => self.emit(e),
            Some(s) => {
                if let Some(e) = s.schedule(e, video, timestamp, rate, field, received) {
                    for h in s.take_flushed() {
                        self.emit(h);
                    }
                    self.emit(e);
                }
            }
        }
    }

    pub(super) fn log(&self, m: impl Into<String>) {
        self.emit(InputEvent::Log(m.into()));
    }

    pub(super) fn stat(&self, f: impl FnOnce(&mut InputStats)) {
        f(&mut self.queue.stats.lock_ok());
    }

    /// Asks the sender for a keyframe (§7.1.4), once per discarded or undecodable frame as
    /// an NDI 6.3 receiver does, logging why the wait began with the first request.
    pub(super) fn ask_keyframe(&mut self) {
        if let Some(why) = self.session.source.hx_wait.take() {
            self.log(format!(
                "<- video: waiting for a keyframe ({why}); asking the sender"
            ));
        }
        self.stat(|s| s.hx_key_requests += 1);
        self.send_both(kind::METADATA, r#"<ndi_video request_keyframe="true"/>"#);
    }

    pub(super) fn send_active(&mut self, k: u16, xml: &str) {
        if let Some(s) = self.conns.get_mut(&self.active) {
            let _ = send_text(s, k, xml);
        }
    }

    pub(super) fn run(mut self, cmds: Receiver<Command>) {
        self.emit(InputEvent::State(ConnectionState::Connecting));
        self.start_resolve(Duration::from_secs(5));
        let mut retry_at: Option<Instant> = None;
        while !self.stop.load(Ordering::Relaxed) {
            self.tick(&mut retry_at);
            // A session ended outside `handle` (a move to the link that failed half way).
            if let Some(lost) = self.pending_lost.take()
                && !self.session_lost(lost, &mut retry_at)
            {
                break;
            }
            if retry_at.is_some_and(|t| Instant::now() >= t) && self.conns.is_empty() {
                retry_at = None;
                self.start_resolve(Duration::from_secs(2));
            }
            while let Ok(c) = cmds.try_recv() {
                self.on_command(c, &mut retry_at);
            }
            self.look_for_router();
            self.release_due();
            self.release_ring_sound(false);
            self.expire_mc();
            self.look_after_groups();
            let msg = match self.next_message(&mut retry_at) {
                Next::Message(m) => m,
                Next::Again => continue,
                Next::End => break,
            };
            if let Some(lost) = self.handle(msg)
                && !self.session_lost(lost, &mut retry_at)
            {
                break;
            }
        }
        self.finish();
    }

    /// A command of the application: noted, and sent to the source where it is told.
    pub(super) fn on_command(&mut self, c: Command, retry_at: &mut Option<Instant>) {
        let is_metadata = matches!(c, Command::Metadata(_));
        // What the source does once goes over one road; what each of its sessions with this
        // input must know, over both.
        let on_both = !is_metadata && !matches!(c, Command::Identify(_));
        let Some((k, xml)) = self.message_for(c, retry_at) else {
            return;
        };
        match self.conns.get_mut(&self.active) {
            Some(s) => {
                let _ = send_text(s, k, &xml);
            }
            // Not queued for later (a stale PTZ move is worse than none), but the
            // application hears about it.
            None if is_metadata => self.emit(InputEvent::Error(
                "metadata not sent: not connected to the source".into(),
            )),
            None => {}
        }
        if on_both {
            self.send_second(k, &xml);
        }
    }

    /// Notes what a command sets, and gives the message that tells the source, if it is to
    /// be told.
    #[cfg_attr(not(feature = "gpu"), allow(unused_variables))]
    fn message_for(&mut self, c: Command, retry_at: &mut Option<Instant>) -> Option<(u16, String)> {
        Some(match c {
            Command::Tally(p, v) => {
                self.tally = (p, v);
                (kind::CONTROL, control::ndi_tally(p, v))
            }
            Command::Metadata(x) => (kind::METADATA, x),
            Command::LowBandwidth(low) => {
                self.video.quality = if low { "low" } else { "high" };
                // On multicast the receiver picks the group itself.
                if self.session.multicast.is_some()
                    && let Some(a) = self.session.mc_announcement.clone()
                {
                    self.join_multicast(&a);
                }
                (kind::CONTROL, control::ndi_video(self.video.quality))
            }
            Command::ParallelDecode(on) => {
                self.cfg.parallel_decode = Some(on);
                return None;
            }
            Command::SyncSound(sound) => {
                if let Some(s) = &mut self.sync {
                    s.set_sound(sound);
                }
                return None;
            }
            Command::Coefficients(on) => {
                self.cfg.coefficients = on;
                return None;
            }
            Command::SourceEnded => {
                if !self.conns.is_empty() {
                    self.end_session();
                    // (Lost like any other: the loop says so and looks for it again.)
                    self.pending_lost = Some("the program sending it ended".into());
                }
                return None;
            }
            #[cfg(feature = "gpu")]
            Command::GpuOff => {
                if self.cfg.gpu.take().is_some() {
                    self.log("the application's GPU is gone: pictures in memory from now on");
                    self.end_session();
                    // The next session at once, with pictures in memory.
                    self.emit(InputEvent::State(ConnectionState::Lost(
                        "the application's GPU is gone; reconnecting".into(),
                    )));
                    self.finding.fast_until = None;
                    *retry_at = Some(Instant::now());
                }
                return None;
            }
            Command::AudioChannels(list) => {
                self.cfg.audio_channels = list;
                // An extension message: IDN sources only (§E.21.1).
                if self.session.ext.names().is_empty() {
                    return None;
                }
                let list = crate::ext::channels_wanted(self.cfg.audio_channels.as_deref());
                self.session.channels_requested = self.cfg.audio_channels.clone();
                (kind::CONTROL, format!(r#"<x_idn_channels list="{list}"/>"#))
            }
            // An extension message: sources that took `identify/1` only (§E.29).
            Command::Identify(i) => {
                if !self.session.ext.has("identify") {
                    return None;
                }
                (kind::CONTROL, i.to_xml())
            }
            Command::MaxSize(size) => {
                self.cfg.max_size = size;
                // An extension message: IDN sources only (§E.3).
                if self.session.ext.names().is_empty() {
                    return None;
                }
                self.session.size_requested = size;
                let (w, h) = size.unwrap_or((0, 0));
                let xml = format!(r#"<x_idn_size width="{w}" height="{h}"/>"#);
                (kind::CONTROL, xml)
            }
            Command::PictureEvery(every) => {
                self.cfg.picture_every = every;
                // An extension message: IDN sources only (§E.3).
                if self.session.ext.names().is_empty() {
                    return None;
                }
                self.session.every_requested = every;
                (kind::CONTROL, every_xml(every))
            }
        })
    }

    /// How long to wait for the next thing to arrive, 50 ms at most; with sync, while a source
    /// is connected, [`LOOK_SOON`](crate::sync::LOOK_SOON).
    pub(super) fn longest_wait(&self) -> Duration {
        let most = if self.sync.is_some() && !self.conns.is_empty() {
            crate::sync::LOOK_SOON
        } else {
            Duration::from_millis(50)
        };
        // With sync, wake up when the next held frame is due (§E.14.5); likewise for
        // multicast messages waiting for a re-sent one (§E.17.6), and ring sound held at
        // the hand-over (§E.26).
        let ring_sound = self.session.machine.as_ref().and_then(|m| m.held.as_ref());
        self.sync
            .as_ref()
            .and_then(|s| s.next_due())
            .into_iter()
            .chain(self.session.mc_seq.iter().filter_map(|q| q.next_deadline()))
            .chain(ring_sound.map(|h| h.until))
            .min()
            .map_or(most, |at| {
                at.saturating_duration_since(Instant::now()).min(most)
            })
            // A pipelined decoder's pictures are collected as they finish: it wakes this
            // thread for each, or, one that can't, is looked at while access units given to
            // it within the last second still wait for their pictures. An idle decoder (or
            // one holding a stream's last pictures until more input comes) is not looked at
            // every 5 ms.
            .min(
                if !self.video.decoder_wakes
                    && self.session.source.decoder.is_some()
                    && self
                        .session
                        .source
                        .codec_meta
                        .back()
                        .is_some_and(|m| m.3.elapsed() < Duration::from_secs(1))
                {
                    Duration::from_millis(5)
                } else {
                    Duration::from_millis(50)
                },
            )
    }

    /// Waits for the next thing to arrive. What concerns the worker itself is dealt with
    /// here; a message is given to the loop, for [`Self::handle`].
    pub(super) fn next_message(&mut self, retry_at: &mut Option<Instant>) -> Next {
        let most = self.longest_wait();
        if let Some(s) = &self.sync {
            s.sleeps(Instant::now(), most);
        }
        let came = self.rx.recv_timeout(most);
        // (When it was handed in, however long it lay in its lane.)
        let at = came.as_ref().ok().map(|(at, _)| *at);
        (self.came, self.read) = (at, at);
        let came = came.map(|(_, m)| m);
        if let Some(s) = &self.sync {
            s.awake(Instant::now());
        }
        match came {
            Ok(Incoming::Resolved(r)) => {
                if !self.on_resolved(r, retry_at) {
                    return Next::End;
                }
                Next::Again
            }
            Ok(Incoming::Upgrade(addr, r)) => {
                self.on_upgrade(addr, *r);
                // A move that failed half way ended the session: lost, as in `handle`.
                if let Some(lost) = self.pending_lost.take()
                    && !self.session_lost(lost, retry_at)
                {
                    return Next::End;
                }
                Next::Again
            }
            Ok(Incoming::Road(id, r)) => {
                self.on_road(id, *r);
                Next::Again
            }
            Ok(Incoming::Decoded) => {
                self.collect_ahead(false);
                self.poll_decoder();
                Next::Again
            }
            Ok(Incoming::Announced(a)) => {
                self.on_announced(a);
                Next::Again
            }
            Ok(Incoming::Machine(epoch, sound, seq)) => {
                if !sound {
                    self.tx.video_waiting.fetch_sub(1, Ordering::Relaxed);
                }
                self.machine_item(epoch, sound, seq);
                Next::Again
            }
            Ok(Incoming::RouterLook(None)) => Next::Again,
            Ok(Incoming::RouterLook(Some(_))) => {
                // Through the routing source again: the normal reconnect, at once.
                if self.router.gone.is_some() {
                    self.router.followed_again = true;
                    self.log("the routing source is back; following it again".to_owned());
                    self.end_session();
                    self.emit(InputEvent::State(ConnectionState::Lost(
                        "following the routing source again".into(),
                    )));
                    *retry_at = Some(Instant::now());
                }
                Next::Again
            }
            Ok(m) => {
                if m.is_video() {
                    self.tx.video_waiting.fetch_sub(1, Ordering::Relaxed);
                }
                if m.is_audio() {
                    self.tx.audio_waiting.fetch_sub(1, Ordering::Relaxed);
                }
                Next::Message(m)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Next::Again,
            Err(_) => Next::End,
        }
    }

    /// The active session is lost: says so and schedules the reconnect. False when the
    /// input doesn't reconnect (the worker ends).
    fn session_lost(&mut self, lost: String, retry_at: &mut Option<Instant>) -> bool {
        self.emit(InputEvent::State(ConnectionState::Lost(lost)));
        if !self.cfg.reconnect {
            return false;
        }
        self.finding.lost_at = Some(Instant::now());
        self.watch_announcements();
        *retry_at = Some(Instant::now() + Duration::from_secs(1));
        // Closed before any media, several times running: the source is refusing
        // us (it holds a refused connection about 2 s first, §E.8.5). Back off
        // (2 s, doubling to 30 s) instead of retrying at once.
        if !self.session.media && self.session.started.elapsed() < REFUSAL_WINDOW {
            self.finding.quick_drops += 1;
        } else {
            self.finding.quick_drops = 0;
            self.finding.refused_backoff.reset();
        }
        if self.finding.quick_drops >= 3 {
            let wait = self.finding.refused_backoff.next();
            self.log(format!(
                "the source closes the connection at once (refused?); retrying in {} s",
                wait.as_secs()
            ));
            self.finding.fast_until = None;
            *retry_at = Some(Instant::now() + wait);
        } else if self.session.ext.has("resume") && self.router.routed_at.is_none() {
            // resume/1: retry the last address every 250 ms for 10 s, from
            // `retry_ms` after a planned restart; not after a shutdown (§E.4).
            // Not when the source is a routing source: the last address is its target's,
            // and a session made there directly would never hear a later route; the
            // normal reconnect starts again from the routing source (§1.8)
            let start = match self.session.bye {
                Some(crate::ext::Departure::Shutdown) => None,
                Some(
                    crate::ext::Departure::Restart { retry_ms }
                    | crate::ext::Departure::Config { retry_ms },
                ) => Some(Duration::from_millis(retry_ms as u64)),
                None => Some(Duration::ZERO),
            };
            if let Some(d) = start {
                let now = Instant::now();
                self.finding.next_fast = now + d;
                self.finding.fast_until = Some(now + d + Duration::from_secs(10));
            }
        }
        true
    }

    /// Processes one incoming item. Returns `Some(reason)` when the active source is lost.
    pub(super) fn handle(&mut self, msg: Incoming) -> Option<String> {
        let (f, via, from_conn) = match self.frame_in(msg) {
            Arrived::Frame(f, via, from_conn) => (f, via, from_conn),
            Arrived::Nothing => return None,
            Arrived::Lost(why) => return Some(why),
        };
        if from_conn.is_some_and(|c| Some(c) == self.routing)
            && matches!(f.kind, kind::VIDEO | kind::AUDIO)
        {
            return None; // the routing source's placeholder (§1.8)
        }
        if f.kind == crate::mcast::MESSAGE_KIND {
            self.on_mc_message(f, via);
            return None;
        }
        // Media transports carry pictures and sound only (§2.3, chapter 6). A control or
        // metadata frame on one (QUIC, UDP, multi-TCP, multicast) came from whoever knows
        // this input's ids, not the session: it could have re-routed or reset the input.
        if !matches!(f.kind, kind::VIDEO | kind::AUDIO)
            && !matches!(via, "control" | "link" | "squic")
        {
            return None;
        }
        let what = match f.kind {
            kind::VIDEO => "video",
            kind::AUDIO => "audio",
            _ => "control/metadata",
        };
        if matches!(f.kind, kind::VIDEO | kind::AUDIO) && !self.takes_media_by(via) {
            return None;
        }
        if via == "link" && self.linking.retiring.is_some() {
            self.retire_old_session(); // the link carries the media now
        }
        self.queue.via.add(what, via);
        if matches!(f.kind, kind::VIDEO | kind::AUDIO) {
            self.group_heard(via);
        }
        // A picture's time here counts from its arrival, the wait for this thread included.
        // (Sound's from now: its receivers judge by when they had it.)
        let came = self.came.take();
        match f.kind {
            kind::CONTROL | kind::METADATA => {
                self.on_text(&f, from_conn);
                if let Some(r) = self.pending_lost.take() {
                    return Some(r);
                }
            }
            kind::VIDEO => self.on_video(f, via, came.unwrap_or_else(Instant::now)),
            kind::AUDIO => self.on_audio(f, via, Instant::now()),
            k => self.log(format!(
                "<- unknown kind {k} ({} + {} bytes), ignored",
                f.ext.len(),
                f.payload.len()
            )),
        }
        None
    }

    /// The frame an incoming item carries, or what the item comes to otherwise.
    fn frame_in(&mut self, msg: Incoming) -> Arrived {
        match msg {
            // A connection already closed (session ended, routing switched) can still
            // deliver frames its reader had read: they belong to no session now.
            Incoming::Tcp(c, _) if !self.conns.contains_key(&c) => Arrived::Nothing,
            Incoming::Tcp(c, Ok(Some(f))) => Arrived::Frame(f, "control", Some(c)),
            Incoming::Tcp(c, r) => self
                .control_closed(c, r)
                .map_or(Arrived::Nothing, Arrived::Lost),
            Incoming::Quic(QEvent::Message(_, f)) => Arrived::Frame(f, "quic", None),
            // Queued for a session that has ended (a source moved, a loss): not this
            // one's, whatever its ids said then.
            Incoming::Media(.., e) if e != self.intake.media_epoch.load(Ordering::Relaxed) => {
                Arrived::Nothing
            }
            Incoming::Media(_, via, Ok(f), _) => Arrived::Frame(f, via, None),
            Incoming::Media(_, crate::squic::WRONG_TOKEN, Err(_), _) => {
                // Someone with the site's credentials but not this session's media token
                // (§E.8.4): turned away, and the session goes on.
                self.emit(InputEvent::Error(
                    "secure QUIC: media with a wrong session token (possible attack): turned away"
                        .into(),
                ));
                Arrived::Nothing
            }
            Incoming::Media(k, via, Err(e), _) => {
                self.queue.media_lost.add(k, 1);
                self.emit(InputEvent::Error(format!("{via}: bad {k:?} message: {e}")));
                Arrived::Nothing
            }
            Incoming::Quic(QEvent::Connected(a)) => {
                self.quic_connected(a);
                Arrived::Nothing
            }
            Incoming::Quic(QEvent::StreamError(k, e)) => {
                self.emit(InputEvent::Error(format!("quic {k:?} stream error: {e}")));
                Arrived::Nothing
            }
            Incoming::Quic(QEvent::Closed(a, r)) => self
                .quic_closed(a, &r)
                .map_or(Arrived::Nothing, Arrived::Lost),
            Incoming::AtPort(c, heard, said) => self
                .port_said(c, heard, said)
                .map_or(Arrived::Nothing, Arrived::Lost),
            // Dealt with where they arrive ([`Self::next_message`]).
            Incoming::Resolved(_)
            | Incoming::Upgrade(..)
            | Incoming::Road(..)
            | Incoming::Decoded
            | Incoming::Announced(_)
            | Incoming::RouterLook(_)
            | Incoming::Machine(..) => Arrived::Nothing,
        }
    }

    /// A control connection ended. Returns `Some(reason)` when it was the active source's.
    fn control_closed(&mut self, c: u32, r: io::Result<Option<Frame>>) -> Option<String> {
        self.conns.remove(&c);
        if self.session.roads.is_second(c) {
            self.second_closed();
            return None;
        }
        // Its other road goes on.
        if c == self.active {
            let closed = self.session.link.as_ref().and_then(|l| l.close_reason());
            if self.take_over(closed.as_deref().unwrap_or("closed by the source"), false) {
                return None;
            }
        }
        if c == self.active {
            // Also for a routed session: the routing source re-sends the route only when it
            // changes, so start again from it (§1.8).
            // On a link the control stream ends when the connection does, for
            // whatever reason: say which (a liveness timeout isn't to be
            // reported as a close).
            let link_reason = self.session.link.as_ref().and_then(|l| l.close_reason());
            self.end_session();
            return Some(match (r, link_reason) {
                (_, Some(why)) => why,
                (Ok(_), None) => "sender closed the connection".into(),
                (Err(e), None) => format!("control connection error: {e}"),
            });
        }
        if Some(c) == self.routing {
            // The routing source left; the target stays, and the source is looked
            // for again (a routing source that comes back is followed again).
            self.routing = None;
            let quick = self.router.followed_again
                && self
                    .router
                    .routed_at
                    .is_some_and(|t| t.elapsed() < ROUTER_STEADY);
            if quick {
                self.log(
                    "the routing source closes its connections: staying on its target".to_owned(),
                );
                self.router.gone = None;
            } else {
                self.router.followed_again = false;
                self.router.gone = Some(Instant::now() + ROUTER_LOOK);
            }
        }
        None
    }

    /// A sender's QUIC media connection.
    fn quic_connected(&mut self, a: SocketAddr) {
        // Only the session's sender is watched for going silent: any host can
        // open a QUIC connection here, and its idle timeout ended the real session.
        // Others are left alone (their streams need the session's ids, and they idle out).
        if !trx::is_allowed(&self.intake.sender_ip, a.ip()) {
            self.log(format!(
                "<- quic: connection from {a}, not the session's sender"
            ));
            return;
        }
        self.log(format!("<- quic: sender connected from {a}"));
        self.session.quic_peer = Some(a);
    }

    /// A QUIC connection ended (`r`: why). Returns `Some(reason)` when the active source is
    /// lost with it.
    fn quic_closed(&mut self, a: SocketAddr, r: &str) -> Option<String> {
        self.log(format!("<- quic: connection from {a} closed: {r}"));
        // The current session's media went silent for the idle timeout: the
        // source is gone even if its control connection hasn't noticed yet.
        // (Older connections closing after a reconnect are not the session's.)
        if self.session.quic_peer == Some(a) && r == "idle timeout" {
            // End the control connections too, so the reconnect can start (it
            // waits for no open connections); their readers' closing events then
            // no longer belong to the active session.
            self.end_session();
            return Some(format!("QUIC media from {a} stopped ({r})"));
        }
        None
    }

    /// Whether the session takes media that came by `via`: an encrypted one not from the
    /// plain endpoints. Says once when it falls back to the control connection.
    pub(super) fn takes_media_by(&mut self, via: &str) -> bool {
        if !self.session.secure {
            return true;
        }
        // Encrypted sessions take media only from secure QUIC or the TLS control
        // connection; the plain endpoints stay open for plain sessions (§E.8.4). A
        // link session takes it from the link, or from multicast if this input chose
        // it (§E.11.5).
        let expected = if self.session.link.is_some() {
            via == "link" || via == "multicast"
        } else {
            via == "squic" || via == "control"
        };
        if !expected {
            return false;
        }
        if via == "control" && self.session.squic_offered && !self.session.fallback_reported {
            self.session.fallback_reported = true;
            self.stat(|s| s.secure_fallback = true);
            self.emit(InputEvent::Error(
                "encrypted media on the control connection: secure QUIC unavailable (UDP blocked?)"
                    .into(),
            ));
        }
        true
    }
}

/// The live picture-rate request (`adapt/1`, §E.16.2): one picture in `n`, or every
/// picture again with `n="1"`.
pub(super) fn every_xml(every: Option<u32>) -> String {
    format!(r#"<x_idn_every n="{}"/>"#, every.unwrap_or(1))
}
