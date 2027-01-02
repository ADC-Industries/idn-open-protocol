//! The endpoints an input takes media on, in the clear and over secure QUIC, and what says
//! which session it belongs to.

use super::*;

/// The endpoints media comes in on, for as long as the input lives.
pub(super) struct Intake {
    /// Where the endpoints hand media over: to the worker's inbox, with the session it came
    /// in under.
    pub(super) sink: Sink,
    pub(super) endpoints: Vec<Endpoint>,
    pub(super) threads: Vec<JoinHandle<()>>,
    /// Bumped at each new control session: UDP streams start afresh.
    pub(super) udp_session: Option<Arc<std::sync::atomic::AtomicU64>>,
    /// Whether the session's source listed `udp-short/1` (§E.33): known from its `ndi_version`.
    pub(super) udp_short: Option<Arc<AtomicBool>>,
    /// The current session's sender: the only host multi-TCP media is taken from.
    pub(super) sender_ip: trx::Allowed,
    /// The session media now belongs to: moved on when a session ends and when one
    /// starts (media queued before is dropped; multi-TCP pairs of the last one close).
    pub(super) media_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// This input's endpoints for media in the clear; the UDP and QUIC identifiers are
    /// renewed for each session.
    pub(super) ports: streams::MediaPorts,
    /// Those identifiers, UDP's and QUIC's.
    pub(super) stream_ids: [Option<crate::quic::server::StreamIds>; 2],
    /// The secure QUIC media endpoint (secure/1, §E.8.4), when a site key is configured:
    /// started on the first encrypted session, with that session's credentials.
    pub(super) squic: Option<crate::squic::SquicServer>,
}

impl Intake {
    /// Opens the endpoints for media in the clear that `cfg` wants.
    pub(super) fn open(
        cfg: &InputConfig,
        queue: &Arc<Queue>,
        stop: &Arc<AtomicBool>,
        tx: &Inbox,
    ) -> io::Result<Self> {
        let media_epoch = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let sink: Sink = {
            let tx = tx.clone();
            let epoch = media_epoch.clone();
            Arc::new(move |k, via, f| {
                let e = epoch.load(Ordering::Acquire);
                let _ = tx.send(Incoming::Media(k, via, f, e));
            })
        };
        let mut intake = Intake {
            sink,
            endpoints: Vec::new(),
            threads: Vec::new(),
            udp_session: None,
            udp_short: None,
            sender_ip: trx::Allowed::default(),
            media_epoch,
            ports: streams::MediaPorts::default(),
            stream_ids: [None, None],
            squic: None,
        };
        let want = |t: Transport| cfg.transports.contains(&t);
        // For sound alone: the threads that read it ask for real-time priority, as the
        // input's own does (which doesn't pass it on).
        let sound_only = !cfg.receive_video;
        if want(Transport::Udp) {
            intake.open_udp(queue, sound_only)?;
        }
        if want(Transport::Tcp) {
            intake.open_tcp(queue, sound_only)?;
        }
        if want(Transport::Quic) {
            intake.open_quic(cfg.quic_port, queue, stop, tx, sound_only)?;
        }
        Ok(intake)
    }

    /// UDP unicast (§6.3).
    fn open_udp(&mut self, queue: &Queue, sound_only: bool) -> io::Result<()> {
        let u = trx::UdpUnicast::start(
            0,
            0,
            Limits::default(),
            self.sender_ip.clone(),
            self.sink.clone(),
            queue.media_lost.clone(),
            sound_only,
        )?;
        queue.push(InputEvent::Log(format!(
            "UDP unicast on ports {} / {} (ids {} / {})",
            u.video.0, u.audio.0, u.video.1, u.audio.1
        )));
        self.ports.udp = Some((u.video, u.audio));
        self.udp_session = Some(u.generation.clone());
        self.udp_short = Some(u.short.clone());
        self.stream_ids[0] = Some(u.ids.clone());
        self.endpoints.push(u.endpoint);
        Ok(())
    }

    /// Multi-TCP (§6.2).
    fn open_tcp(&mut self, queue: &Queue, sound_only: bool) -> io::Result<()> {
        let t = trx::MultiTcp::start(
            0,
            0,
            Limits::default(),
            self.sender_ip.clone(),
            self.sink.clone(),
            sound_only,
        )?;
        queue.push(InputEvent::Log(format!(
            "multi-TCP on ports {} / {}",
            t.video_port, t.audio_port
        )));
        self.ports.tcp = Some((t.video_port, t.audio_port));
        self.endpoints.push(t.endpoint);
        Ok(())
    }

    /// QUIC (chapter 2), on a thread of its own until `stop`.
    fn open_quic(
        &mut self,
        port: u16,
        queue: &Arc<Queue>,
        stop: &Arc<AtomicBool>,
        tx: &Inbox,
        sound_only: bool,
    ) -> io::Result<()> {
        let vid = u32::from_le_bytes(crate::random::secure_random::<4>());
        let aid = u32::from_le_bytes(crate::random::secure_random::<4>());
        let mut server = Server::bind(
            SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), port),
            vid,
            aid,
            Limits::default(),
        )?;
        let port = server.local_addr()?.port();
        queue.push(InputEvent::Log(format!(
            "QUIC media endpoint on UDP port {port} (video id {vid}, audio id {aid})"
        )));
        self.stream_ids[1] = Some(server.ids());
        let (tx, stop, epoch) = (tx.clone(), stop.clone(), self.media_epoch.clone());
        let events = queue.clone();
        self.threads.push(
            std::thread::Builder::new()
                .name("idn-quic-in".into())
                .spawn(move || {
                    if sound_only {
                        idn_common::rt::sound_thread(idn_common::rt::Ask::FromCallback);
                    }
                    let mut pause = idn_common::pause::Pause::new();
                    while !stop.load(Ordering::Relaxed) {
                        if sound_only {
                            pause.turn();
                        }
                        // The endpoint is gone and will never deliver again: end this thread
                        // (the input carries on over its other transports).
                        if server.ended() {
                            events.push(InputEvent::Log(
                                "QUIC media endpoint ended; no more QUIC media".into(),
                            ));
                            return;
                        }
                        for e in server.poll() {
                            // Media marked with the session they came in under.
                            let m = match e {
                                QEvent::Message(k, f) => {
                                    Incoming::Media(k, "quic", Ok(f), epoch.load(Ordering::Acquire))
                                }
                                e => Incoming::Quic(e),
                            };
                            if tx.send(m).is_err() {
                                return;
                            }
                        }
                    }
                    server.close_all();
                })?,
        );
        self.ports.quic = Some((port, vid, aid));
        Ok(())
    }

    /// For a session that starts: new identifiers, then the new generation (the UDP loops
    /// take the identifiers when they see it), and what is queued left to the last one.
    pub(super) fn new_session(&mut self) {
        if let Some(i) = &self.stream_ids[0] {
            let (v, a) = i.renew();
            if let Some(((vp, _), (ap, _))) = self.ports.udp {
                self.ports.udp = Some(((vp, v), (ap, a)));
            }
        }
        if let Some(i) = &self.stream_ids[1] {
            let (v, a) = i.renew();
            if let Some((port, _, _)) = self.ports.quic {
                self.ports.quic = Some((port, v, a));
            }
        }
        // (What the last source listed says nothing of this one.)
        self.source_sends_short(false);
        if let Some(g) = &self.udp_session {
            // Release: what was set above is seen with it (the UDP loops).
            g.fetch_add(1, Ordering::Release);
        }
        // Media queued until now was the last session's.
        self.media_epoch.fetch_add(1, Ordering::AcqRel);
    }

    /// Whether the session's source listed `udp-short/1`: only then are UDP packets read as of
    /// the short form (§E.33).
    pub(super) fn source_sends_short(&self, listed: bool) {
        if let Some(s) = &self.udp_short {
            s.store(listed, Ordering::Relaxed);
        }
    }
}
