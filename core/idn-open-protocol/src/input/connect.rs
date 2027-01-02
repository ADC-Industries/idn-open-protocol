//! An input's connection: finding the source, the link and its policy, sessions (opened,
//! retired, timed out, upgraded), the router, and the periodic tick that keeps them.

use super::*;

/// How often an idle decoder is polled for pictures: the run loop's longest wait.
const IDLE_DECODER_POLL: Duration = Duration::from_millis(50);

/// A control connection after its start ([`Worker::greet`]).
struct Greeted {
    /// The stream to go on with.
    sock: TcpStream,
    /// The session is encrypted, with these credentials unless on a link in mode `open`.
    secure: bool,
    creds: Option<crate::secure::Creds>,
    /// Frames read while the encryption was settled.
    pre: Vec<Frame>,
    /// The fingerprint of the source's key, if encrypted.
    peer_fp: Option<String>,
    /// [`Session::link_peer_key`].
    link_peer_key: Option<String>,
}

/// A control connection's options: no delay, and a source that is gone noticed.
pub(super) fn prepare_control(sock: &TcpStream) -> io::Result<()> {
    sock.set_nodelay(true)?;
    // Notice a source that vanishes without closing (power loss, cable pull, PoE
    // switch reboot) within about 6 s: nothing else is sent on this connection for
    // long periods, so it would otherwise stay open forever and the input would never
    // reconnect. A source that stops reading can't block this input either.
    crate::transport::keepalive(sock, Duration::from_secs(3));
    // The same while this input's own reports and pings wait for their ACKs (keepalive
    // is silent then): Linux only; elsewhere the write timeout, once the send buffer
    // fills.
    crate::transport::user_timeout(sock, CONTROL_USER_TIMEOUT);
    sock.set_write_timeout(Some(crate::transport::WRITE_TIMEOUT))
}

impl Worker {
    /// Hands over the held frames whose presentation time has come.
    pub(super) fn release_due(&mut self) {
        if let Some(s) = &mut self.sync {
            for e in s.due() {
                self.queue.push(e);
            }
        }
    }

    /// What `rx` gives by `end`, as its `recv_timeout`; the held frames that come due until then
    /// are handed over.
    fn recv_meanwhile<T>(
        &mut self,
        rx: &mpsc::Receiver<T>,
        end: Instant,
    ) -> Result<T, mpsc::RecvTimeoutError> {
        loop {
            self.release_due();
            let due = self.sync.as_ref().and_then(|s| s.next_due());
            let until = due.map_or(end, |at| at.min(end));
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < end => {}
                r => return r,
            }
        }
    }

    /// Does `work`, which may wait for the network: on a thread of its own while frames are held
    /// for their moments, which go out meanwhile. (Nothing else would hand them over: a source
    /// lost and tried again froze the picture that was still to be shown.)
    pub(super) fn meanwhile<T: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        if self.sync.as_ref().is_none_or(|s| s.next_due().is_none()) {
            return work();
        }
        let (working, done) = mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            // (Dropped as it ends, however it does: `done` hears that.)
            let _working = working;
            work()
        });
        while let Err(mpsc::RecvTimeoutError::Timeout) =
            self.recv_meanwhile(&done, Instant::now() + MEANWHILE)
        {}
        worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    /// Opens a control connection and performs the receiver's side of §1.4.
    pub(super) fn open_session(&mut self, addr: SocketAddr) -> io::Result<()> {
        self.open_session_timeout(addr, Duration::from_secs(5))
    }

    /// The policy checks of a link session (§E.11.4): sticky secure and the key memory in
    /// mode `open`, sticky records in the other modes, and the session tracked in modes
    /// `s2` and `pair` (a revocation or an unlink ends it). Gives the source's key in mode
    /// `open`, to check by the name the source announces (`ndi_identify`), not by the
    /// address it was reached at.
    pub(super) fn link_policy(
        &self,
        l: &crate::link::LinkClient,
        sock: &TcpStream,
    ) -> io::Result<Option<String>> {
        let source = self.cfg.source.clone();
        match l.mode.creds() {
            None => {
                if self
                    .cfg
                    .secure
                    .as_ref()
                    .is_some_and(|sc| sc.sticky_refuses(&source))
                {
                    l.close(crate::link::code::REFUSED, "sticky");
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "this source used encryption before; refusing an unauthenticated link (reset in settings if it changed)",
                    ));
                }
                self.stat(|s| s.key_changed = false);
                Ok(Some(l.peer_fingerprint.clone()))
            }
            Some(c) => {
                if let Some(sc) = &self.cfg.secure {
                    crate::secure::remember_peer(sc, c, &source);
                }
                match c {
                    // A revocation ends it (§E.10.6).
                    crate::secure::Creds::Device(_, e) => {
                        e.track_session(&l.peer_cert, sock, true)?;
                    }
                    // Removing the link ends it (§E.28).
                    crate::secure::Creds::Pair(_, _, Some(lease)) => lease.track(sock),
                    _ => {}
                }
                self.stat(|s| s.key_changed = false);
                Ok(None)
            }
        }
    }

    /// A sink for one link's media, and the flag that ends it. The input's shared sink
    /// stamps what arrives with the session number of that moment; a link's reader that
    /// handed over one more picture just after its session was replaced (a router
    /// switched to another source) got the new session's number, and the picture was
    /// shown after the new source's first: 1 switch in 30, 10 in 30 on a busy machine
    ///. Here the number is taken first and the flag looked at after: the
    /// flag is set before the number moves on ([`Self::replace_session`]), so what a reader
    /// hands over late either has the old number (dropped where it is taken) or finds the
    /// flag set (dropped here).
    ///
    /// The third is where the reader looks whether its link is one of two roads to the source
    /// ([`roads`]): then only the first copy of each message goes on.
    pub(super) fn link_sink(&self) -> (Sink, Arc<AtomicBool>, RoadTap) {
        let ended = Arc::new(AtomicBool::new(false));
        let tap = RoadTap::default();
        let (tx, epoch, flag, road) = (
            self.tx.clone(),
            self.intake.media_epoch.clone(),
            ended.clone(),
            tap.clone(),
        );
        let sink: Sink = Arc::new(move |k, via, f| {
            let e = epoch.load(Ordering::Acquire);
            if flag.load(Ordering::Acquire) {
                return;
            }
            let mut on = |f: Result<Frame, FrameError>, broken: bool| {
                if broken {
                    tx.video_lost.store(true, Ordering::Relaxed);
                }
                let _ = tx.send(Incoming::Media(k, via, f, e));
            };
            match road.get() {
                None => on(f, false),
                Some((merge, road)) => merge.pass(road, k, f, Instant::now(), &mut on),
            }
        });
        (sink, ended, tap)
    }

    /// The encryption offered to the source: none to one the site doesn't know
    /// ([`Finding::stranger`]), which is still refused what the settings refuse.
    fn offered(&self) -> Option<&crate::secure::SecureConfig> {
        (self.cfg.secure.as_ref()).filter(|_| !self.finding.stranger)
    }

    /// The link's settings, where it may be tried. Not with a source the site doesn't know,
    /// with encryption set up: every way the link authenticates is the site's (or the
    /// passphrase's), and what refuses a stranger is asked in the plain start.
    fn link_cfg(&self) -> Option<&crate::link::LinkConfig> {
        let stranger = self.finding.stranger && self.cfg.secure.is_some();
        self.linking.cfg.as_ref().filter(|_| !stranger)
    }

    /// In a TCP session with a sender that offers the link, tries the link in the
    /// background (§E.11.3), at most every [`UPGRADE_INTERVAL`] and not towards a sender
    /// whose UDP looks blocked.
    pub(super) fn try_upgrade(&mut self) {
        let Some(addr) = self.finding.last_addr else {
            return;
        };
        // A remembered link failure doesn't stop this: it only spares reconnects the
        // QUIC head start. The background try every UPGRADE_INTERVAL is how a source
        // wrongly taken as blocked (a reconnect racing a cable plugged back in) comes
        // back to the link.
        if self.session.link.is_some()
            || self.routing.is_some()
            || self
                .linking
                .last_upgrade
                .is_some_and(|t| t.elapsed() < UPGRADE_INTERVAL)
        {
            return;
        }
        let Some(lc) = self.link_cfg().cloned() else {
            return;
        };
        self.linking.last_upgrade = Some(Instant::now());
        let (tx, secure) = (self.tx.clone(), self.cfg.secure.clone());
        let (sink, ended, tap) = self.link_sink();
        std::thread::spawn(move || {
            let r = crate::link::connect(
                addr,
                &lc,
                secure.as_ref(),
                Limits::default(),
                sink,
                Duration::from_secs(2),
            )
            .map(|mut l| {
                (l.ended, l.tap) = (ended, tap);
                l
            });
            let _ = tx.send(Incoming::Upgrade(addr, Box::new(r)));
        });
    }

    /// A background link attempt finished. If the TCP session with that sender is still
    /// the current one, the session moves to the link; the TCP session is closed once
    /// media arrives on the link, or after a second.
    pub(super) fn on_upgrade(&mut self, addr: SocketAddr, r: io::Result<crate::link::LinkClient>) {
        // Not while a route is being followed: the active connection is then the routing
        // source's own (or already closed for the next target), and moving it to the link
        // left the routing connection closed a second later, so later routes were never
        // heard. A routed target's session may move.
        let still = self.session.link.is_none()
            && self.conns.contains_key(&self.active)
            && self.routing != Some(self.active)
            && self.finding.last_addr == Some(addr);
        match r {
            Ok(l) if still => {
                let old = self.active;
                let control = match l.control.try_clone() {
                    Ok(c) => c,
                    Err(_) => return,
                };
                match self.start_session_as(addr, control, Some(l), true) {
                    Ok(()) => {
                        self.log(format!("moved the session with {addr} to the IDN link"));
                        self.linking.retiring =
                            Some((old, Instant::now() + Duration::from_secs(1)));
                    }
                    // The session was half moved by then (its ids renewed, multicast
                    // left, QUIC stopped): ended, and the reconnect starts a whole one
                    // (a bug round; "the TCP session goes on" kept a broken one).
                    Err(e) => {
                        self.active = old;
                        self.log(format!("could not move to the IDN link: {e}; reconnecting"));
                        self.end_session();
                        self.pending_lost = Some(format!("moving to the IDN link failed: {e}"));
                    }
                }
            }
            Ok(_) => {} // the session changed meanwhile: the spare link closes when dropped
            Err(e) => {
                if still {
                    self.link_unreachable(addr, &e);
                } else {
                    self.log(format!("link not used: {e}"));
                }
            }
        }
    }

    /// Closes the TCP session left behind by a move to the link.
    pub(super) fn retire_old_session(&mut self) {
        if let Some((id, _)) = self.linking.retiring.take()
            && let Some(c) = self.conns.remove(&id)
        {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Connects to the sender: over the IDN link if it may offer one, else TCP. QUIC gets
    /// a head start, then TCP is tried too; whichever completes first carries the session
    /// (§E.11.3).
    pub(super) fn connect_control(
        &mut self,
        addr: SocketAddr,
        timeout: Duration,
    ) -> io::Result<(TcpStream, Option<crate::link::LinkClient>)> {
        self.check_link_probe();
        let recently_failed = self
            .linking
            .failed
            .get(&addr)
            .is_some_and(|t| t.elapsed() < LINK_FAILURE_MEMORY);
        let Some(lc) = self
            .link_cfg()
            .filter(|_| self.linking.hint != Some(false) && !recently_failed)
            .cloned()
        else {
            let sock = self.meanwhile(move || TcpStream::connect_timeout(&addr, timeout))?;
            return Ok((sock, None));
        };
        let (tx, rx) = mpsc::channel();
        let decided = Arc::new(AtomicBool::new(false));
        {
            let (tx, secure) = (tx.clone(), self.cfg.secure.clone());
            let (sink, ended, tap) = self.link_sink();
            std::thread::spawn(move || {
                let r = crate::link::connect(
                    addr,
                    &lc,
                    secure.as_ref(),
                    Limits::default(),
                    sink,
                    timeout,
                )
                .map(|mut l| {
                    (l.ended, l.tap) = (ended, tap);
                    l
                });
                let _ = tx.send(Attempt::Link(r));
            });
        }
        {
            let decided = decided.clone();
            std::thread::spawn(move || {
                std::thread::sleep(crate::link::QUIC_HEAD_START);
                if !decided.load(Ordering::Relaxed) {
                    let _ = tx.send(Attempt::Tcp(TcpStream::connect_timeout(&addr, timeout)));
                }
            });
        }
        let end =
            Instant::now() + timeout + crate::link::QUIC_HEAD_START + Duration::from_millis(500);
        let (mut link_err, mut tcp_err) = (None::<io::Error>, None);
        while link_err.is_none() || tcp_err.is_none() {
            match self.recv_meanwhile(&rx, end) {
                Ok(Attempt::Link(Ok(l))) => {
                    decided.store(true, Ordering::Relaxed);
                    self.linking.failed.remove(&addr);
                    return Ok((l.control.try_clone()?, Some(l)));
                }
                Ok(Attempt::Tcp(Ok(t))) => {
                    decided.store(true, Ordering::Relaxed);
                    match link_err {
                        Some(e) => self.link_unreachable(addr, &e),
                        // Still trying: its outcome is checked later.
                        None => self.linking.probe = Some((addr, rx)),
                    }
                    return Ok((t, None));
                }
                Ok(Attempt::Link(Err(e))) => {
                    // Authentication failed in mode s1/s2: a possible attack, no
                    // fallback for this session (§E.11.8).
                    if e.kind() == io::ErrorKind::PermissionDenied {
                        decided.store(true, Ordering::Relaxed);
                        return Err(e);
                    }
                    link_err = Some(e);
                }
                Ok(Attempt::Tcp(Err(e))) => tcp_err = Some(e),
                Err(_) => break,
            }
        }
        decided.store(true, Ordering::Relaxed);
        Err(tcp_err
            .or(link_err)
            .unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "connecting timed out")))
    }

    /// The outcome of a link attempt that lost the race to TCP: if it failed, UDP is
    /// blocked towards that sender; if it succeeded, the session moves to it (§E.11.3).
    pub(super) fn check_link_probe(&mut self) {
        let Some((addr, rx)) = &self.linking.probe else {
            return;
        };
        let addr = *addr;
        match rx.try_recv() {
            Ok(Attempt::Link(r)) => {
                self.linking.probe = None;
                self.linking.last_upgrade = Some(Instant::now());
                self.on_upgrade(addr, r);
            }
            Err(mpsc::TryRecvError::Disconnected) => self.linking.probe = None,
            Ok(Attempt::Tcp(_)) | Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    /// The link failed where TCP works. Only no answer at all means UDP is blocked on
    /// the way (remembered, §E.11.8); a sender that answered and then turned the link
    /// down (no common mode, a refusal, an authentication failure) is reachable over
    /// UDP, so that is not remembered and the next attempt tries the link again (a wrong
    /// passphrase was read as blocked UDP for 10 min).
    ///
    /// One unanswered attempt is not yet "blocked": a reconnect racing a cable plugged
    /// back in timed out once and pinned the source to TCP for 10 min. The
    /// second unanswered attempt within the memory period is remembered.
    pub(super) fn link_unreachable(&mut self, addr: SocketAddr, e: &io::Error) {
        if e.kind() != io::ErrorKind::TimedOut {
            // TLS alert 120 (no_application_protocol): none of the link modes offered is
            // one the source takes; a source in a site takes no unauthenticated link
            // (§E.11.4), and says why on the TCP session that follows.
            let why = if e.to_string().contains("error 120") {
                " (the source takes none of the link modes this input offers: it may be in a site this input is not a member of)"
            } else {
                ""
            };
            self.log(format!("{e}{why}; using TCP for this session"));
            return;
        }
        let suspect = self
            .linking
            .suspect
            .insert(addr, Instant::now())
            .is_some_and(|t| t.elapsed() < LINK_FAILURE_MEMORY);
        if suspect {
            self.log(format!(
                "{e}; TCP works: UDP to {addr} looks blocked, using TCP for this source for {} min",
                LINK_FAILURE_MEMORY.as_secs() / 60
            ));
            self.linking.failed.insert(addr, Instant::now());
        } else {
            self.log(format!(
                "{e}; TCP works: using TCP for this session, trying the link again next time"
            ));
        }
    }

    pub(super) fn open_session_timeout(
        &mut self,
        addr: SocketAddr,
        timeout: Duration,
    ) -> io::Result<()> {
        let (sock, link) = self.connect_control(addr, timeout)?;
        let watch = link.as_ref().map(|l| l.watch());
        self.start_session(addr, sock, link).map_err(|e| {
            // The sender's own reason, rather than the broken pipe it left behind.
            // Its close may still be on the way (the task recording it runs separately).
            let refused = watch.and_then(|w| {
                let end = Instant::now() + Duration::from_millis(500);
                while w.get().is_none() && Instant::now() < end {
                    self.release_due();
                    std::thread::sleep(Duration::from_millis(10));
                }
                crate::link::refused_by_sender(&w)
            });
            match refused {
                Some(why) => io::Error::new(io::ErrorKind::PermissionDenied, why),
                None => e,
            }
        })
    }

    /// Starts the session on a connected control connection: TCP, or a link's control
    /// stream.
    pub(super) fn start_session(
        &mut self,
        addr: SocketAddr,
        sock: TcpStream,
        link: Option<crate::link::LinkClient>,
    ) -> io::Result<()> {
        self.start_session_as(addr, sock, link, false)
    }

    /// As [`start_session`](Self::start_session); `same_source`: the session under way only
    /// moves to the link, and what is kept of its source goes on.
    fn start_session_as(
        &mut self,
        addr: SocketAddr,
        sock: TcpStream,
        link: Option<crate::link::LinkClient>,
        same_source: bool,
    ) -> io::Result<()> {
        let started = Instant::now();
        let r = self.start_session_inner(addr, sock, link, same_source, started);
        if r.is_err() {
            // A start that failed part way leaves no session behind, neither its own nor the
            // one before: its link and flags made the next loss read a stale link's reason,
            // and a plain session look like a link's for a second or two.
            let mut left = self.session.ended(self.cfg.picture_rate);
            (left.started, left.media) = (started, false);
            self.replace_session(left, false);
        }
        r
    }

    fn start_session_inner(
        &mut self,
        addr: SocketAddr,
        sock: TcpStream,
        link: Option<crate::link::LinkClient>,
        same_source: bool,
        started: Instant,
    ) -> io::Result<()> {
        prepare_control(&sock)?;
        *self.intake.sender_ip.lock_ok() =
            Some((addr.ip(), self.intake.media_epoch.load(Ordering::Relaxed)));
        let version = self.version_said();
        let Greeted {
            mut sock,
            secure,
            creds,
            pre,
            peer_fp,
            link_peer_key,
        } = self.greet(sock, link.as_ref(), &version)?;
        self.log(format!("-> kind 1: {version}"));
        let link_mode = link.as_ref().map(|l| l.mode.name());
        if let Some(m) = link_mode {
            self.log(format!("session over the IDN link (mode {m})"));
        }
        // The session before it goes here, whole: its link, of a source a router switched
        // away from, that source's rings and their watcher (which went on handing over its
        // pictures after the new source's first, on one machine), its groups, and what it
        // still held.
        let next = Session {
            started,
            link,
            link_peer_key,
            secure,
            // What this session's request asks for.
            channels_requested: self.cfg.audio_channels.clone(),
            size_requested: self.cfg.max_size,
            every_requested: self.cfg.picture_every,
            ..Session::new(self.cfg.picture_rate)
        };
        self.replace_session(next, same_source);
        if let Some(c) = creds.as_ref().filter(|_| link_mode.is_none()) {
            self.log(format!("session is encrypted ({})", c.mode()));
            self.start_secure_quic(c);
        }
        self.note_start(secure, creds.as_ref(), link_mode, peer_fp);
        self.intake.new_session();
        // No `identify/1` until the sender's ndi_version arrives: a session moved to the link
        // (no state change) kept the last one's say (§E.29).
        self.queue.identify.lock_ok().supported = false;
        self.finding.last_addr = Some(addr);
        let streams = self.streams_asked(addr, secure, link_mode.is_some());
        for xml in [
            control::ndi_identify(&self.full_name),
            control::ndi_video(self.video.quality),
            streams,
            control::ndi_tally(self.tally.0, self.tally.1),
        ] {
            self.log(format!("-> kind 1: {}", redact_token(&xml)));
            send_text(&mut sock, kind::CONTROL, &xml)?;
        }
        let id = self.read_control(&sock, pre)?;
        self.conns.insert(id, sock);
        self.active = id;
        Ok(())
    }

    /// The receiver's side of the start on a control connection (§1.4), with encryption
    /// where it is set up: `version` said, and what is known of the source by then.
    fn greet(
        &mut self,
        sock: TcpStream,
        link: Option<&crate::link::LinkClient>,
        version: &str,
    ) -> io::Result<Greeted> {
        Ok(match (link, &self.cfg.secure) {
            // Inside TLS already: no plain-text start (§E.11.5).
            (Some(l), _) => {
                let link_peer_key = self.link_policy(l, &sock)?;
                let mut sock = sock;
                send_text(&mut sock, kind::CONTROL, version)?;
                let peer_fp = Some(l.peer_fingerprint.clone()).filter(|f| !f.is_empty());
                Greeted {
                    sock,
                    secure: true,
                    creds: l.mode.creds().cloned(),
                    pre: Vec::new(),
                    peer_fp,
                    link_peer_key,
                }
            }
            (None, Some(sc)) => {
                let negotiate = if self.finding.stranger {
                    crate::secure::negotiate_stranger
                } else {
                    crate::secure::negotiate_receiver
                };
                let (sc, version) = (sc.clone(), version.to_owned());
                let source = self.cfg.source.clone();
                let n = self.meanwhile(move || negotiate(sock, &sc, &version, &source))?;
                Greeted {
                    sock: n.stream,
                    secure: n.secure,
                    creds: n.creds,
                    pre: n.pre,
                    peer_fp: n.peer_fp,
                    link_peer_key: None,
                }
            }
            (None, None) => {
                let mut sock = sock;
                send_text(&mut sock, kind::CONTROL, version)?;
                Greeted {
                    sock,
                    secure: false,
                    creds: None,
                    pre: Vec::new(),
                    peer_fp: None,
                    link_peer_key: None,
                }
            }
        })
    }

    /// The secure QUIC endpoint (§E.8.4) takes media with these credentials: started if this
    /// is the first encrypted session.
    fn start_secure_quic(&mut self, c: &crate::secure::Creds) {
        match &self.intake.squic {
            Some(sq) => {
                if let Err(e) = sq.set_creds(c) {
                    self.log(format!("secure QUIC: {e}"));
                }
            }
            None => match crate::squic::SquicServer::start(
                c,
                0,
                Limits::default(),
                self.intake.sink.clone(),
            ) {
                Ok(sq) => {
                    self.log(format!(
                        "secure QUIC media endpoint on UDP port {}",
                        sq.port()
                    ));
                    self.intake.squic = Some(sq);
                }
                Err(e) => self.log(format!(
                    "secure QUIC unavailable ({e}); encrypted media will use the control connection"
                )),
            },
        }
    }

    /// The statistics as a session starts: how it is secured, and what its reports to the
    /// source count from.
    fn note_start(
        &mut self,
        secure: bool,
        creds: Option<&crate::secure::Creds>,
        link_mode: Option<&'static str>,
        peer_fp: Option<String>,
    ) {
        let site_trust = creds.is_some_and(|c| c.mode() == "secure/2");
        let linked = creds.is_some_and(|c| c.mode() == "pair/1");
        self.stat(|s| {
            s.encrypted = secure;
            s.site_trust = site_trust;
            s.linked = linked;
            s.link_mode = link_mode;
            s.peer_fp = peer_fp;
        });
        let st = self.queue.stats_now();
        self.session.report_base = [
            (st.video + st.late + self.video.more_fields) as u64,
            (st.hx_discarded + st.video_lost) as u64,
            (st.video_dropped + st.late) as u64,
            st.video_errors as u64,
            st.audio as u64,
            st.audio_lost as u64,
            st.hx_discarded as u64,
            st.ring.gone as u64,
        ];
    }

    /// The streams asked for (`ndi_enabled_streams`), and the way they are to come: with
    /// secure QUIC, a fresh media token is made for them. `linked`: the session is on a link.
    pub(super) fn streams_asked(&mut self, addr: SocketAddr, secure: bool, linked: bool) -> String {
        // Encrypted sessions advertise no baseline transports; secure QUIC is offered with
        // a fresh media token (§E.8.4). The offer travels only inside TLS.
        let offer = if secure && !linked {
            self.intake.squic.as_ref().map(|s| s.new_session())
        } else {
            None
        };
        self.session.squic_offered = offer.is_some();
        self.stat(|s| s.secure_fallback = false);
        // Multicast that could not be joined lately: unicast instead, for a while (no
        // session after session sent to groups this input can't take).
        let mc_paused = self
            .mc_failed
            .is_some_and(|t| t.elapsed() < MULTICAST_FAILED_PAUSE);
        let multicast = !mc_paused && self.cfg.transports.contains(&Transport::Multicast);
        // (Lossless sound as asked when the input was opened; beside secure QUIC, as it is
        // asked now.)
        let (lossless, way) = match offer {
            Some(o) => (
                self.cfg.wants_lossless(),
                streams::Way::SecureQuic(o.attrs()),
            ),
            None if linked => (self.sound.lossless, streams::Way::Link { multicast }),
            None if secure => (self.sound.lossless, streams::Way::Inline),
            None => (
                self.sound.lossless,
                streams::Way::Plain {
                    ports: self.intake.ports,
                    multicast,
                },
            ),
        };
        let streams = streams::wanted(&self.cfg, lossless, way).to_xml();
        let mut extra = self.streams_extra(addr);
        // Which sessions are this receiver's, where it comes over two networks (`roads/1`).
        if linked && self.cfg.two_networks {
            let (road, id) = (crate::roads::ROAD, self.session.roads.id);
            extra.push_str(&format!(r#" {road}="{id:016x}""#));
        }
        match streams.strip_suffix("/>") {
            Some(head) if !extra.is_empty() => format!("{head}{extra}/>"),
            _ => streams,
        }
    }

    /// Reads the control connection on a thread of its own, into the inbox, as the
    /// connection of the number given back; `pre` was read from it already.
    pub(super) fn read_control(&mut self, sock: &TcpStream, pre: Vec<Frame>) -> io::Result<u32> {
        let mut reader = io::BufReader::with_capacity(1 << 20, sock.try_clone()?);
        self.next_conn += 1;
        let id = self.next_conn;
        let tx = self.tx.clone();
        // Frames read during negotiation (the sender's ndi_version) are processed first.
        for f in pre {
            let _ = tx.send(Incoming::Tcp(id, Ok(Some(f))));
        }
        // (For sound alone: real-time as the input's own thread, which doesn't pass it on.)
        let sound_only = !self.cfg.receive_video;
        std::thread::Builder::new()
            .name("idn-control-in".into())
            .spawn(move || {
                if sound_only {
                    idn_common::rt::audio_this_thread_quick();
                }
                let mut pause = idn_common::pause::Pause::new();
                loop {
                    if sound_only {
                        pause.turn();
                    }
                    let r = read_frame(&mut reader, &Limits::default());
                    let end = !matches!(r, Ok(Some(_)));
                    if tx.send(Incoming::Tcp(id, r)).is_err() || end {
                        return;
                    }
                }
            })?;
        Ok(id)
    }

    /// The `ndi_version` this input says first, with what it takes part in (§E.2).
    pub(super) fn version_said(&self) -> String {
        // secure/1 and secure/2 (§E.8.3, §E.10.7): the plain-text start decides whether
        // the session is encrypted, and how.
        let version = match self.offered() {
            Some(sc) => sc.version(false),
            None if self.cfg.secure.is_none() && crate::ext::test_plain_ndi() => {
                crate::control::ndi_version()
            }
            None => crate::ext::ndi_version_with(false, None),
        };
        let version = if self.link_cfg().is_some() {
            crate::link::announce(&version)
        } else {
            version
        };
        // The test switch's plain NDI receiver announces nothing of IDN's.
        let version = if self.sync.is_some() && !crate::ext::test_plain_ndi() {
            crate::link::announce_token(&version, crate::sync::TOKEN)
        } else {
            version
        };
        let version = if self.link_cfg().is_some() && self.cfg.frame_streams {
            crate::link::announce_token(&version, crate::link::FRAMES_TOKEN)
        } else {
            version
        };
        // The source may offer a second network (`roads/1`).
        let version = if self.link_cfg().is_some() && self.cfg.two_networks {
            crate::link::announce_token(&version, crate::roads::TOKEN)
        } else {
            version
        };
        // Only where the application handles the requests (§E.29).
        if self.cfg.identify {
            crate::link::announce_token(&version, crate::ext::IDENTIFY)
        } else {
            version
        }
    }

    /// What this input asks for with its streams, beyond how they come: attributes NDI
    /// senders ignore.
    fn streams_extra(&self, addr: SocketAddr) -> String {
        // The size this input needs (`adapt/1`, §E.16.2) and changed regions (§E.15.1);
        // NDI senders ignore them.
        [
            self.cfg
                .max_size
                .map(|(w, h)| format!(r#" x_idn_size="{w}x{h}""#)),
            self.cfg.regions.then(|| r#" x_idn_regions="1""#.to_owned()),
            // 4:2:0 pictures taken as they are (§E.16.4): a 4:2:0 source need not make
            // 4:2:2 for this input. (Not from the test switch's plain NDI receiver.)
            (self.cfg.accept_420 && !crate::ext::test_plain_ndi())
                .then(|| r#" x_idn_420="1""#.to_owned()),
            // Pictures above 8 bits wanted (§E.7): from a source on this machine, its
            // 16-bit planes through shared memory; not said, their 8-bit rounding.
            (self.cfg.wants_precise() && !crate::ext::test_plain_ndi())
                .then(|| r#" x_idn_precise="1""#.to_owned()),
            self.cfg
                .picture_every
                .filter(|n| crate::input::PICTURE_EVERY.contains(n))
                .map(|n| format!(r#" x_idn_every="{n}""#)),
            // On Wi-Fi or through a tunnel: sound in packets of 5 ms at least (§E.6; the
            // sender joins small blocks), not a packet every 0.67 ms over the air.
            matches!(
                idn_common::net::path_to(addr.ip()),
                idn_common::net::Path::Wireless | idn_common::net::Path::Tunnel
            )
            .then(|| r#" x_idn_audio_ms="5""#.to_owned()),
            // The audio channels this input wants (§E.21.1).
            self.cfg.audio_channels.as_deref().map(|l| {
                format!(
                    r#" x_idn_channels="{}""#,
                    crate::ext::channels_wanted(Some(l))
                )
            }),
            // Compressed video, if this input takes it (§E.18.2), in 10 bits too if it
            // decodes them (not said: 8), and AAC sound with it (§E.19.2).
            self.cfg
                .codec
                .as_ref()
                .filter(|_| !crate::ext::test_plain_ndi())
                .and_then(|c| {
                    let (wanted, use_) = (c.wanted(), c.use_.name()?);
                    let aac = if c.decoder.decodes_aac() {
                        r#" x_idn_acodec="aac""#
                    } else {
                        ""
                    };
                    let bits = match self.cfg.codec_depth() {
                        crate::picture::Depth::Sixteen => r#" x_idn_codec_bits="10""#,
                        crate::picture::Depth::Eight => "",
                    };
                    (!wanted.is_empty()).then(|| {
                        format!(
                            r#" x_idn_codec="{}" x_idn_codec_use="{use_}"{bits}{aac}"#,
                            crate::codec::names(&wanted)
                        )
                    })
                }),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// While a routing source is gone (§1.8): every [`ROUTER_LOOK`], resolves the source's
    /// name in the background and tries a connection; one that answers comes back as
    /// `Incoming::RouterLook`.
    pub(super) fn look_for_router(&mut self) {
        let Some(at) = self.router.gone else {
            return;
        };
        if Instant::now() < at {
            return;
        }
        // A look takes at most ROUTER_LOOK and a second: the next one starts after it.
        self.router.gone = Some(Instant::now() + ROUTER_LOOK * 2);
        let (look, tx) = (self.look(), self.tx.clone());
        std::thread::spawn(move || {
            // (Not its last address while the list doesn't answer: only a session shows who
            // is there, and the target plays.)
            let at = look.now(ROUTER_LOOK).ok().map(|f| f.addr).filter(|a| {
                std::net::TcpStream::connect_timeout(a, Duration::from_secs(1)).is_ok()
            });
            let _ = tx.send(Incoming::RouterLook(at));
        });
    }

    /// A look-up of the source, as the settings are now.
    pub(super) fn look(&self) -> Look {
        Look {
            source: self.cfg.source.clone(),
            iface: self.cfg.interface,
            list: self.cfg.list_now(),
            fallback: self.cfg.mdns_fallback.is_on(),
            stranger: self.finding.stranger,
        }
    }

    /// Starts resolving the source name in the background; the result arrives as
    /// `Incoming::Resolved`, so the worker keeps running (fast retries, media) meanwhile.
    pub(super) fn start_resolve(&mut self, timeout: Duration) {
        if self.finding.resolving {
            return;
        }
        self.finding.resolving = true;
        let (look, tx) = (self.look(), self.tx.clone());
        std::thread::spawn(move || {
            let r = look.or_last(timeout).map_err(|e| e.to_string());
            let _ = tx.send(Incoming::Resolved(r));
        });
    }

    /// Handles a resolution result. Returns `false` if the input should stop (initial
    /// failure without reconnect).
    pub(super) fn on_resolved(
        &mut self,
        r: Result<Found, String>,
        retry_at: &mut Option<Instant>,
    ) -> bool {
        self.finding.resolving = false;
        if !self.conns.is_empty() {
            return true; // a fast reconnect already won
        }
        self.connect_found(r, retry_at)
    }

    /// Connects to the source where it was found, or schedules the next look. Returns `false`
    /// if the input should stop, as [`on_resolved`](Self::on_resolved) does.
    fn connect_found(&mut self, r: Result<Found, String>, retry_at: &mut Option<Instant>) -> bool {
        let r = r.and_then(|f| {
            if !f.how.is_empty() {
                self.log(f.how.as_str());
            }
            self.linking.hint = f.link;
            let before = self.note_found(&f);
            self.open_session_timeout(f.addr, Duration::from_secs(1))
                .map_err(|e| {
                    // What is tried next without a look-up is the last address, as it was
                    // found.
                    if self.finding.last_addr != Some(f.addr) {
                        self.finding.stranger = before;
                    }
                    match &f.expect {
                        Some(_) => format!("{}: {e}", f.how),
                        None => e.to_string(),
                    }
                })?;
            self.finding.listed = f.list.map(|list| (list, f.addr));
            // At its last address, unconfirmed: it must say it is the same source, also after
            // a fast reconnect from here.
            self.finding.expect_name = f.expect.map(|name| {
                self.finding.peer_name = Some(name.clone());
                Expected {
                    name,
                    until: Instant::now() + Duration::from_secs(5),
                    must: true,
                }
            });
            Ok(f.addr)
        });
        match r {
            Ok(a) => {
                *retry_at = None;
                self.finding.last_failure = None;
                self.connected_ok(a);
                true
            }
            Err(e) => {
                self.stat(|s| s.retries += 1);
                if !self.finding.ever_connected {
                    // In the log too (once a reason): hosts that only log (OBS) showed
                    // nothing while the Node held the program for approval.
                    if self.finding.last_failure.as_deref() != Some(e.as_str()) {
                        self.log(format!("not connected: {e}"));
                        self.finding.last_failure = Some(e.clone());
                    }
                    self.emit(InputEvent::State(ConnectionState::Lost(e)));
                } else {
                    self.log(format!("source not back yet ({e})"));
                }
                if !self.cfg.reconnect {
                    return false;
                }
                // Every second for 30 s after a loss (a restarted sender is back within
                // a second, not two), then every 2 s.
                let soon = self
                    .finding
                    .lost_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(30));
                *retry_at = Some(Instant::now() + Duration::from_secs(if soon { 1 } else { 2 }));
                self.watch_announcements();
                true
            }
        }
    }

    /// Notes where the source was found, for the session to come, the statistics and (once)
    /// the log. Returns whether it was a stranger to the site before.
    pub(super) fn note_found(&mut self, f: &Found) -> bool {
        self.stat(|s| s.found_by = f.by);
        if f.stranger && !self.finding.stranger_said {
            self.log(format!(
                "the site's list has no \"{}\": taken from the local network (mDNS), without the site's encryption",
                self.cfg.source
            ));
        }
        self.finding.stranger_said = f.stranger;
        std::mem::replace(&mut self.finding.stranger, f.stranger)
    }

    /// Listens for the source being announced, until it is heard or connected again.
    pub(super) fn watch_announcements(&mut self) {
        if self.finding.watch.is_none() && self.cfg.reconnect && !by_address(&self.cfg.source) {
            self.finding.watch = Some(announced::Watch::start(&self.cfg, self.tx.clone()));
        }
    }

    fn stop_watching(&mut self) {
        (self.finding.watch, self.finding.news) = (None, None);
    }

    /// Notes how the source is announced now; [`tick`](Self::tick) acts on it.
    pub(super) fn on_announced(&mut self, a: announced::Announced) {
        // (One still on its way as the listening ended is of no use.)
        if self.finding.watch.is_some() {
            self.finding.news = Some(a);
        }
    }

    /// Whether another run of the source's program than the one this session is with has
    /// just announced it. One that was announced all along proves nothing: two senders may
    /// have one name. (A routed session's source isn't the one announced.)
    fn restarted(&self) -> bool {
        let news = self.finding.news.as_ref().filter(|a| a.new);
        let run = news.and_then(|a| a.run.as_deref());
        let with = self.session.peer_instance.as_deref();
        self.router.routed_at.is_none()
            && run
                .zip(with)
                .is_some_and(|(run, with)| crate::ext::another_run(run, with))
    }

    /// With the source lost and announced again: connects at once, with none of the waits
    /// left from the source that is gone. With a list, only what the list announces: one heard
    /// by mDNS may be a stranger to the site, or have taken the name of one of its sources, which
    /// the usual looks tell ([`Look::after_the_list`]).
    fn follow_announcement(&mut self, retry_at: &mut Option<Instant>) {
        if !self.conns.is_empty() {
            return;
        }
        let Some(a) = self.finding.news.take() else {
            return;
        };
        let list = self.cfg.list_now();
        if list.is_some() && !a.listed {
            return;
        }
        let moved = Some(a.addr) != self.finding.last_addr;
        // (The last session's source said its instance, kept for the resume.)
        let other = match (a.run.as_deref(), self.finding.resume_from.as_deref()) {
            (Some(run), Some(last)) => moved || crate::ext::another_run(run, last),
            _ => moved,
        };
        // Left over from a run before that one: its program is long gone.
        let older = a.run.as_deref().is_some_and(|run| {
            let is = |i: &String| !crate::ext::another_run(run, i);
            !self.finding.resume_from.as_ref().is_some_and(is) && self.finding.runs.iter().any(is)
        });
        let at = (a.addr, a.run);
        if other && !older && self.finding.followed.as_ref() != Some(&at) {
            self.finding.quick_drops = 0;
            self.finding.refused_backoff.reset();
        } else if !a.fresh || self.finding.quick_drops > 0 {
            // Left over from the one lost, or it closes our connections: the usual looks.
            return;
        }
        // (Not reached there, the tries at the last address go on.)
        self.finding.followed = Some(at);
        let by = match a.listed {
            true => FoundBy::Site,
            false => FoundBy::LocalNetwork,
        };
        let found = Found {
            addr: a.addr,
            how: format!("\"{}\" is announced at {}", self.cfg.source, a.addr),
            link: Some(a.link),
            list,
            expect: None,
            by: Some(by),
            stranger: false,
        };
        self.connect_found(Ok(found), retry_at);
    }

    pub(super) fn connected_ok(&mut self, a: SocketAddr) {
        self.finding.lost_at = None;
        self.stop_watching();
        self.stat(|s| s.retries = 0);
        if self.finding.ever_connected {
            self.stat(|s| s.reconnects += 1);
        }
        self.finding.ever_connected = true;
        self.finding.fast_until = None;
        self.emit(InputEvent::State(ConnectionState::Connected(a)));
    }

    /// On a link gone silent, does what [`Quiet`] says: speaks to the source, asks its port,
    /// or ends the session (`pending_lost`).
    ///
    /// [`Quiet`]: super::session::Quiet
    fn mind_a_silent_source(&mut self, now: Instant) {
        use super::session::Turn;
        let restarted = self.restarted();
        let Some(l) = &self.session.link else {
            return;
        };
        let heard = || (l.heard(), l.round_trip());
        let lost = match self.session.quiet.turn(now, restarted, heard) {
            Turn::Wait => return self.check_its_port(),
            Turn::Heard => return self.stop_watching(),
            Turn::Say => {
                if self.session.ext.has("stats") {
                    self.report.next_ping = now; // sent below, in this same tick
                } else {
                    let xml = control::ndi_tally(self.tally.0, self.tally.1);
                    self.send_active(kind::CONTROL, &xml);
                }
                return;
            }
            // Over the other network it is heard: the session goes on there.
            Turn::Ask if self.take_over("silent", true) => return,
            Turn::Restarted | Turn::Gone if self.take_over("no answer over it", false) => return,
            Turn::Ask => {
                self.watch_announcements();
                return self.ask_at_its_port();
            }
            Turn::Restarted => "the source's program has started again (it announced itself)",
            Turn::Gone => "no answer from the sender on the IDN link",
        };
        self.end_session();
        self.pending_lost = Some(lost.into());
    }

    /// Once in a link session, asks the source's port while the source lives, unless it is
    /// known to answer ([`Finding::answers`]).
    fn check_its_port(&mut self) {
        if !self.session.quiet.checked
            && self.finding.answers != self.finding.last_addr
            && self.session.peer_instance.is_some()
            && self.session.started.elapsed() >= LINK_PORT_CHECK
        {
            self.ask_at_its_port();
        }
    }

    /// What the source's port said. Returns `Some(reason)` when the source is gone: nothing
    /// was heard on the link since it was asked, and the port has answered for it before.
    pub(super) fn port_said(
        &mut self,
        c: u32,
        heard: u64,
        said: super::session::AtPort,
    ) -> Option<String> {
        use super::session::AtPort;
        if c != self.active {
            return None;
        }
        let silent = self.session.link.as_ref().map(|l| l.heard()) == Some(heard);
        let why = match said {
            AtPort::Same => {
                self.finding.answers = self.finding.last_addr;
                if silent {
                    self.session.quiet.answered();
                }
                return None;
            }
            AtPort::Another => "the source's program has started again (it answers at its port)",
            AtPort::Refused => "the source's program is gone (nothing listens on its port)",
        };
        let trusted = self
            .finding
            .answers
            .is_some_and(|a| Some(a) == self.finding.last_addr);
        if !silent || !trusted {
            return None;
        }
        self.end_session();
        Some(why.into())
    }

    /// Asks the source's port in the background which run of its program answers there; the
    /// answer, or a refusal, comes back as `Incoming::AtPort`. Anything else proves nothing.
    fn ask_at_its_port(&mut self) {
        use super::session::AtPort;
        let Some(addr) = self.finding.last_addr else {
            return;
        };
        self.session.quiet.checked = true;
        let quiet = &self.session.quiet;
        let (conn, heard, tx) = (self.active, quiet.heard, self.tx.clone());
        let with = self.session.peer_instance.clone();
        quiet.asking.store(true, Ordering::Release);
        let asking = quiet.asking.clone();
        let asked = std::thread::Builder::new()
            .name("idn-source-ask".into())
            .spawn(move || {
                let said = match crate::secure::instance_at(addr, LINK_ASK_TIMEOUT) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => Some(AtPort::Refused),
                    Ok(Some(there)) => with.map(|w| {
                        if w == there {
                            AtPort::Same
                        } else {
                            AtPort::Another
                        }
                    }),
                    _ => None,
                };
                asking.store(false, Ordering::Release);
                if let Some(said) = said {
                    let _ = tx.send(Incoming::AtPort(conn, heard, said));
                }
            });
        if asked.is_err() {
            self.session.quiet.asking.store(false, Ordering::Release);
        }
    }

    /// Periodic extension work: fast reconnect attempts (§E.4), health reports and pings
    /// (§E.5).
    pub(super) fn tick(&mut self, retry_at: &mut Option<Instant>) {
        self.follow_announcement(retry_at);
        self.check_link_probe();
        // This runs for every message (each audio block too): the decoder is looked at as
        // the run loop's wait does, at once while access units given to it within the last
        // second wait for their pictures, else every [`IDLE_DECODER_POLL`]
        let busy = self.session.source.decoder.is_some()
            && self
                .session
                .source
                .codec_meta
                .back()
                .is_some_and(|m| m.3.elapsed() < Duration::from_secs(1));
        if busy || self.video.decoder_polled.elapsed() >= IDLE_DECODER_POLL {
            self.video.decoder_polled = Instant::now();
            self.poll_decoder();
        }
        // Per-frame streams (§E.13.2): stragglers dropped because a newer frame came
        // first count as late.
        if let Some(n) = self.session.link.as_ref().map(|l| l.late_frames())
            && n > self.session.link_late_seen
        {
            let d = (n - self.session.link_late_seen) as usize;
            self.session.link_late_seen = n;
            // (With two roads, one's late frame has come over the other.)
            if !self.session.roads.two() {
                self.stat(|s| s.late += d);
            }
        }
        if self
            .linking
            .retiring
            .is_some_and(|(_, at)| Instant::now() >= at)
        {
            self.retire_old_session();
        }
        let now = Instant::now();
        self.mind_a_silent_source(now);
        self.mind_the_roads(now);
        if self.report.monitor.is_some()
            && now.duration_since(self.report.monitor_at) >= Duration::from_secs(1)
        {
            self.report_monitor(now);
        }
        let silent = |x: &Expected| x.must && now >= x.until;
        if !self.conns.is_empty() && self.finding.expect_name.as_ref().is_some_and(silent) {
            self.leave_last_address("what is at the last address doesn't say its name".into());
        }
        if let (Some(until), Some(addr)) = (self.finding.fast_until, self.finding.last_addr) {
            if now >= until {
                self.finding.fast_until = None;
            } else if now >= self.finding.next_fast {
                self.finding.next_fast = now + Duration::from_millis(250);
                let must = self.finding.expect_name.as_ref().is_some_and(|x| x.must);
                self.finding.expect_name = self.finding.peer_name.clone().map(|name| Expected {
                    name,
                    until: now + Duration::from_secs(5),
                    must,
                });
                if self
                    .open_session_timeout(addr, Duration::from_millis(200))
                    .is_ok()
                {
                    self.log(format!("fast reconnect to {addr}"));
                    *retry_at = None;
                    self.connected_ok(addr);
                }
            }
        }
        // Enrolled just now: a session that isn't using site trust is re-opened so that it
        // can (§E.10.7). The fast reconnect brings it back within about a second.
        // (Looked at in place: no copy of the site's handle or of its CA id each time.)
        let enrolled = self
            .cfg
            .secure
            .as_ref()
            .and_then(|s| s.site.as_ref())
            .map(|site| site.creds().is_some());
        if let Some(enrolled) = enrolled {
            if enrolled
                && !self.site_seen_enrolled
                && !self.conns.is_empty()
                && !self.finding.stranger
                && !self.queue.stats.lock_ok().site_trust
            {
                self.log("site trust is now available: reconnecting to use it");
                if let Some(c) = self.conns.get(&self.active) {
                    let _ = c.shutdown(std::net::Shutdown::Both);
                }
            }
            self.site_seen_enrolled = enrolled;
        }
        // "Require encryption" switched on (locally or by the site): an
        // unencrypted session ends; reconnecting then refuses the source.
        if !self.conns.is_empty()
            && !self.session.secure
            && now.duration_since(self.require_checked) >= Duration::from_secs(1)
        {
            self.require_checked = now;
            if self.cfg.secure.as_ref().is_some_and(|s| s.requires()) {
                self.log("\"require encryption\" is now on: closing the unencrypted session");
                if let Some(c) = self.conns.get(&self.active) {
                    let _ = c.shutdown(std::net::Shutdown::Both);
                }
            }
        }
        if self.conns.is_empty() {
            return;
        }
        if self.session.ext.has("stats")
            && now.duration_since(self.report.last_report) >= Duration::from_secs(1)
        {
            self.report.last_report = now;
            let st = self.queue.stats_now();
            let q_depth = self
                .queue
                .q
                .lock_ok()
                .iter()
                .filter(|e| e.is_media())
                .count() as u64;
            let b = self.session.report_base;
            let r = crate::ext::ReceiverReport {
                // Pictures received (shown or skipped as late), and those that came too
                // late to show: skipped, or dropped from the application's queue (§E.5).
                v_rx: ((st.video + st.late + self.video.more_fields) as u64).saturating_sub(b[0]),
                // Lost on the way, and HX pictures held back because of it.
                v_lost: ((st.hx_discarded + st.video_lost) as u64).saturating_sub(b[1]),
                v_held: (st.hx_discarded as u64).saturating_sub(b[6]),
                v_late: ((st.video_dropped + st.late) as u64).saturating_sub(b[2]),
                v_gone: (st.ring.gone as u64).saturating_sub(b[7]),
                v_dec_err: (st.video_errors as u64).saturating_sub(b[3]),
                a_rx: (st.audio as u64).saturating_sub(b[4]),
                a_lost: (st.audio_lost as u64).saturating_sub(b[5]),
                q_depth,
                dec_ms: if self.session.source.dec_n > 0 {
                    self.session.source.dec_time * 1000.0 / self.session.source.dec_n as f64
                } else {
                    0.0
                },
                transport: if self.session.source.last_via == "control" {
                    "inline".into()
                } else {
                    self.session.source.last_via.into()
                },
                kind: self.cfg.kind.map(|k| k.name().into()).unwrap_or_default(),
            };
            (self.session.source.dec_time, self.session.source.dec_n) = (0.0, 0);
            self.send_both(kind::CONTROL, &r.to_xml());
        }
        // Every second while synced: the clock offset needs samples (§E.14.3). Sooner once the
        // source's stamps have jumped, until it is known what its clock is now.
        let every = Duration::from_secs(if self.sync.is_some() { 1 } else { 2 });
        let soon = self.sync.as_ref().is_some_and(|s| s.ping_soon());
        let wait = if soon { crate::sync::PING_SOON } else { every };
        if self.session.ext.has("stats") && now + every >= self.report.next_ping + wait {
            self.report.next_ping = now + every;
            self.report.ping_id += 1;
            let t = self.report.started.elapsed().as_micros() as u64;
            if let Some(s) = &mut self.sync {
                s.ping_sent(self.report.ping_id);
            }
            self.send_active(kind::CONTROL, &crate::ext::ping(self.report.ping_id, t));
        }
        // Sync: the report to the sender (§E.14.4), and the statistics.
        if let Some(s) = &mut self.sync {
            let (report, figures) = (s.report(now), s.stats_due(now));
            if let Some(r) = report {
                self.send_active(kind::CONTROL, &r);
            }
            if let Some(st) = figures {
                self.stat(|s| s.sync = Some(st));
            }
        }
    }

    /// Ends the current session: closes every control connection (the routing source's
    /// too), so the normal reconnect starts afresh, and leaves its multicast groups.
    pub(super) fn end_session(&mut self) {
        for (_, c) in std::mem::take(&mut self.conns) {
            let _ = c.shutdown(std::net::Shutdown::Both);
        }
        self.active = 0;
        self.routing = None;
        self.router.gone = None;
        // Its link, groups, rings and decoder go with it, and what it still held; the next
        // session is a new one (a source left behind went on adding its pictures to the next
        // one's).
        let left = self.session.ended(self.cfg.picture_rate);
        self.replace_session(left, false);
        *self.intake.sender_ip.lock_ok() = None;
        // Its media from now on, and what is queued, belongs to no session: the
        // epoch moves on, and its stream ids too (the UDP loops and QUIC drop the old).
        self.intake.media_epoch.fetch_add(1, Ordering::AcqRel);
        if let Some(i) = &self.intake.stream_ids[0] {
            i.renew();
        }
        if let Some(i) = &self.intake.stream_ids[1] {
            i.renew();
        }
        if let Some(g) = &self.intake.udp_session {
            g.fetch_add(1, Ordering::Release);
        }
    }

    pub(super) fn finish(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Close the control connections for real: their reader threads hold clones, so
        // without a shutdown the source would keep a session (and our tally) open.
        self.end_session();
        self.intake.endpoints.clear();
        for t in self.intake.threads.drain(..) {
            let _ = t.join();
        }
    }
}
