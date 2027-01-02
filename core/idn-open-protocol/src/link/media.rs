//! Link sessions at work: a connection's media and repair streams, the sender's server,
//! the receiver's client, and the link announced in `x_idn_ext`.

use super::*;

impl LinkConn {
    /// Opens the video and audio streams (§E.11.5). With `per_frame`, each video message
    /// goes on a stream of its own with a deadline instead (`frames/1`, §E.13.2).
    pub fn media(&self, per_frame: bool) -> LinkMedia {
        let (queue, mut pictures, mut sound) = MediaQueue::new(SOUND_LIMIT);
        let deadline_us = Arc::new(AtomicU64::new(66_667));
        let on_the_way = per_frame.then(|| Arc::new(OnTheWay::default()));
        let _g = crate::quic::runtime().enter();
        if let Some(on_the_way) = on_the_way.clone() {
            let (conn, backlog, deadline_us) =
                (self.0.clone(), queue.backlog().clone(), deadline_us.clone());
            tokio::spawn(async move {
                // Newer frames get higher priority, so a backlog never delays the current
                // one (§E.13.2).
                // Always below the sound's.
                use crate::mux::priority::{FRAMES_FROM, next_frame};
                let mut priority: i32 = FRAMES_FROM;
                while let Some(m) = pictures.recv().await {
                    priority = next_frame(priority);
                    // Never under four round trips: each lost packet costs a round trip
                    // to repair, and two frame periods is less than that on a WAN (at
                    // 30 ms RTT nearly every frame was abandoned).
                    let set = Duration::from_micros(deadline_us.load(Ordering::Relaxed));
                    let deadline = on_the_way.deadline(set, Instant::now()).max(conn.rtt() * 4);
                    let end = tokio::time::Instant::now() + deadline;
                    let len = message_len(&m);
                    // Each frame's stream opened here, one after the other, so stream numbers
                    // follow frame order (§E.13.2): the receiver takes the higher number as
                    // the newer frame. Opened by each frame's own task, frames waiting for
                    // stream credit got their numbers in any order when it came back, and
                    // the receiver showed older frames after newer ones or dropped newer
                    // ones as late. Frames arriving meanwhile wait in the
                    // channel, or are skipped when it is full.
                    let s = match tokio::time::timeout_at(end, conn.open_uni()).await {
                        Ok(Ok(s)) => s,
                        _ => {
                            backlog.done(Media::Pictures, len);
                            on_the_way.gave_up(len, Instant::now());
                            continue;
                        }
                    };
                    let (backlog, on_the_way) = (backlog.clone(), on_the_way.clone());
                    tokio::spawn(async move {
                        if send_frame(s, priority, m, &backlog, end).await {
                            on_the_way.arrived(len);
                        } else {
                            on_the_way.gave_up(len, Instant::now());
                        }
                    });
                }
            });
        } else {
            queue.stream(
                &self.0,
                Media::Pictures,
                vec![STREAM_VIDEO, 0, 0, 0],
                move |cx| pictures.poll_recv(cx),
            );
        }
        queue.stream(
            &self.0,
            Media::Sound,
            vec![STREAM_AUDIO, 0, 0, 0],
            move |cx| sound.poll_recv(cx),
        );
        LinkMedia {
            queue,
            conn: self.0.clone(),
            skipping: Mutex::new(Skipping::new(Instant::now())),
            deadline_us,
            on_the_way,
        }
    }

    /// This side's address on the link, as the receiver reached it.
    pub fn local_ip(&self) -> Option<std::net::IpAddr> {
        self.0.local_ip()
    }

    /// The stream for re-sending lost multicast messages (§E.17.6).
    pub fn repairs(&self) -> LinkRepairs {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<bytes::Bytes>(256);
        let conn = self.0.clone();
        let _g = crate::quic::runtime().enter();
        tokio::spawn(async move {
            let Ok(mut s) = conn.open_uni().await else {
                return;
            };
            // Ahead of the media: a repair is only useful soon.
            let _ = s.set_priority(crate::mux::priority::REPAIR);
            if s.write_all(&[STREAM_REPAIR, 0, 0, 0]).await.is_err() {
                return;
            }
            while let Some(m) = rx.recv().await {
                if write_framed(&mut s, m).await.is_err() {
                    return;
                }
            }
            let _ = s.finish();
        });
        LinkRepairs { tx }
    }

    /// Closes the connection with an application code and reason (§E.11.6).
    pub fn close(&self, code: u32, reason: &str) {
        self.0.close(code.into(), reason.as_bytes());
    }

    /// Why the connection ended, once it has.
    pub fn closed(&self) -> Option<String> {
        self.0
            .close_reason()
            .map(|e| crate::quic::server::close_reason(&e))
    }
}

impl LinkRepairs {
    /// Queues a re-sent message: the multicast stream byte, then the message with its
    /// trailer. `false` if too many are waiting (they would be too late anyway).
    pub fn send(&self, stream: u8, message: &[u8]) -> bool {
        let mut m = Vec::with_capacity(1 + message.len());
        m.push(stream);
        m.extend_from_slice(message);
        self.tx.try_send(m.into()).is_ok()
    }
}

impl LinkMedia {
    /// Queues one media message (frame bytes); returns false if it was skipped. As on the
    /// other QUIC paths, new video is skipped while about two frames are waiting (at
    /// least 512 kB), audio only far behind: drop frames, never stall. With a stream for
    /// each frame, also while about half a frame waits inside the connection.
    pub fn send(&self, is_video: bool, frame_bytes: impl Into<bytes::Bytes>) -> bool {
        let frame_bytes = frame_bytes.into();
        let kind = Media::of(is_video);
        let len = message_len(&frame_bytes);
        if !self.queue.backlog().takes(kind, len) {
            return false;
        }
        // A receiver behind on a saturated path shows as queueing delay: the round trip
        // grows by the time media waits in the connection's send window, in the network's
        // queues or in retransmission (seconds behind live, nothing
        // in the sender's own queue). Video is skipped in proportion as the delay grows
        // past its allowance (two frame periods, at least 150 ms), all of it at twice
        // that. Sound is never left out for the delay, only for its own backlog, as on the
        // other carriers: it is what makes room on the path that is skipped, the pictures
        // (left out past half a second of delay, the sound had gaps of seconds on a path
        // whose queue held more than that). Skipping every frame while the delay
        // is above a line halved the frame rate the link had room for and left gaps of
        // 1.5 s, since the audio alone kept the delay near the line.
        // (Looked at for a picture only: the sound's thread waits for no lock of theirs.)
        if !is_video {
            return self.queue.send(kind, frame_bytes);
        }
        let (stats, now) = (self.conn.stats(), Instant::now());
        let window = stats.path.cwnd;
        let out = self.on_the_way.as_ref();
        let waiting = self.queue.backlog().waiting(Media::Pictures) > 0
            || out.is_some_and(|o| o.waiting(window) > 0);
        let goes = self.skipping.lock_ok().takes(
            stats.path.rtt.as_micros() as u64,
            stats.frame_rx.acks,
            waiting,
            out.is_none_or(|o| o.takes(len, window, now)),
            self.deadline_us.load(Ordering::Relaxed).max(150_000),
            now,
        );
        if !goes {
            return false;
        }
        // (Counted first: its stream's task may be done with it at once.)
        if let Some(o) = out {
            o.add(len);
        }
        let queued = self.queue.send(kind, frame_bytes);
        if let (Some(o), false) = (out, queued) {
            o.not_sent(len);
        }
        queued
    }

    /// Why a media stream failed, once one has.
    pub fn failed(&self) -> Option<String> {
        self.queue.failed()
    }

    /// Bytes of sound queued and not yet handed to quinn.
    pub(crate) fn sound_waiting(&self) -> u64 {
        self.queue.backlog().waiting(Media::Sound)
    }

    /// Per-frame streams (§E.13.2): how long a frame may take before it is abandoned.
    pub fn set_deadline(&self, d: Duration) {
        self.deadline_us
            .store(d.as_micros().max(1) as u64, Ordering::Relaxed);
    }

    /// Per-frame streams: frames abandoned at their deadline so far.
    pub fn abandoned(&self) -> u64 {
        self.on_the_way.as_ref().map_or(0, |o| o.given_up())
    }
}

/// Handshakes in progress from unproven addresses at which a new one must first prove its
/// address (a QUIC Retry): half of [`MAX_HANDSHAKES`], so forged first packets can hold
/// no more than half the places.
pub(super) const PROVE_FROM: usize = MAX_HANDSHAKES / 2;

/// Handshakes in progress from one address: as many as the receivers one machine may have on a
/// sender, which all connect at once after a restart. (With fewer, those over the limit fell
/// back from QUIC.) One host may so hold every place with handshakes it never finishes: a
/// newcomer gets the oldest one's ([`PLACES`]).
pub(super) const HANDSHAKES_PER_ADDRESS: usize = crate::sender::MAX_SESSIONS;

/// A connection holds its place while it is being set up; what is open isn't counted. With
/// all places taken, a newcomer gets that of the oldest.
const PLACES: PlaceRules = PlaceRules {
    all: MAX_HANDSHAKES,
    per_address: HANDSHAKES_PER_ADDRESS,
    open_per_address: usize::MAX,
    unproven: PROVE_FROM,
    make_room: true,
};

impl LinkServer {
    /// Listens on UDP `port`. Each accepted session is handed to `on_accept` (on a
    /// runtime thread: it should only hand it over). Credentials are read again for
    /// every connection, so an enrolment completing later is used at once.
    pub fn bind(
        port: u16,
        link: LinkConfig,
        secure: Option<SecureConfig>,
        on_accept: impl Fn(Accepted) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
        Self::bind_socket(sock, link, move || secure.clone(), on_accept)
    }

    /// As [`Self::bind`], on a socket already bound (a sender's UDP twin of its TCP port,
    /// kept from when it was found free); `secure` is asked again for every connection.
    pub fn bind_socket(
        sock: UdpSocket,
        link: LinkConfig,
        secure: impl Fn() -> Option<SecureConfig> + Send + Sync + 'static,
        on_accept: impl Fn(Accepted) + Send + Sync + 'static,
    ) -> io::Result<Self> {
        // One socket serves every receiver.
        crate::quic::room_for_bursts(&sock);
        let port = sock.local_addr()?.port();
        let first = Arc::new(Local::new(&link, secure().as_ref()));
        let endpoint = {
            let _g = crate::quic::runtime().enter();
            quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(server_config(&first)?),
                sock,
                Arc::new(quinn::TokioRuntime),
            )?
        };
        let ep = endpoint.clone();
        let on_accept = Arc::new(on_accept);
        let places: Arc<Places> = Places::new(PLACES);
        crate::quic::runtime().spawn(async move {
            while let Some(incoming) = ep.accept().await {
                if SIMULATE_BLOCKED.load(Ordering::Relaxed) {
                    incoming.ignore();
                    continue;
                }
                // Under pressure an address is proven (a QUIC Retry answered) before it
                // takes a place: made-up first packets from forged addresses filled every
                // place for the 10 s of a handshake and real receivers were refused. The
                // receiver's quinn follows the Retry by itself; without pressure, no extra
                // round trip. The Retry key is the endpoint's, kept for its life.
                let Some((incoming, place)) = admit(incoming, &places) else {
                    continue;
                };
                let local = Arc::new(Local::new(&link, secure().as_ref()));
                let Ok(cfg) = server_config(&local) else {
                    incoming.refuse();
                    continue;
                };
                let on_accept = on_accept.clone();
                tokio::spawn(async move {
                    let slow = SIMULATE_SLOW_MS.load(Ordering::Relaxed);
                    if slow > 0 {
                        tokio::time::sleep(Duration::from_millis(slow)).await;
                    }
                    let replaced = place.replaced();
                    let r = tokio::select! {
                        r = accept(incoming, cfg, &local) => r,
                        // (Not logged: a flood would fill the log.)
                        () = replaced.notified() => return,
                    };
                    drop(place);
                    match r {
                        Ok(a) => on_accept(a),
                        Err(e) => crate::log::log(&format!("link: {e}")),
                    }
                });
            }
        });
        Ok(LinkServer { endpoint, port })
    }

    /// The UDP port listened on.
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for LinkServer {
    fn drop(&mut self) {
        self.endpoint.close(code::GOING_AWAY.into(), b"closed");
    }
}

impl LinkClient {
    /// A watch on how the connection ends, for [`refused_by_sender`] after the client
    /// was handed on.
    pub(crate) fn watch(&self) -> Arc<std::sync::OnceLock<quinn::ConnectionError>> {
        self.first_close.clone()
    }

    /// Why the link ended, once it has: the sender's close, or no answer from it for
    /// the idle time (a cable pull, power loss).
    pub fn close_reason(&self) -> Option<String> {
        use quinn::ConnectionError as C;
        let reason = self
            .first_close
            .get()
            .cloned()
            .or_else(|| self.conn.close_reason())?;
        Some(match reason {
            C::TimedOut => "no answer from the sender on the IDN link (idle timeout)".into(),
            C::ApplicationClosed(c) if u64::from(c.error_code) == u64::from(code::GOING_AWAY) => {
                "the sender is going away".into()
            }
            C::ApplicationClosed(_) => "sender closed the IDN link".into(),
            other => refused_by_sender(&self.first_close)
                .unwrap_or_else(|| format!("IDN link lost: {other}")),
        })
    }

    /// The datagrams received on the connection so far, keep-alives and acknowledgements
    /// included: one that doesn't move for well over [`KEEP_ALIVE`] has no sender behind it,
    /// or no way to it.
    pub(crate) fn heard(&self) -> u64 {
        self.conn.stats().udp_rx.datagrams
    }

    /// The connection's round trip, as QUIC measures it.
    pub(crate) fn round_trip(&self) -> Duration {
        self.conn.rtt()
    }

    /// Per-frame streams (§E.13.2): frames dropped because a newer one was delivered
    /// first.
    pub fn late_frames(&self) -> u64 {
        self.late.load(Ordering::Relaxed)
    }

    /// Closes the connection with an application code and reason (§E.11.6).
    pub fn close(&self, code: u32, reason: &str) {
        self.conn.close(code.into(), reason.as_bytes());
    }
}

/// Whether a peer's `x_idn_ext` list (or hint) offers the link.
pub fn offered(list: &str) -> bool {
    list.split_whitespace().any(|t| t == TOKEN)
}

/// `xml` (an `ndi_version`) with `link/1` added to its `x_idn_ext` list.
pub fn announce(xml: &str) -> String {
    announce_token(xml, TOKEN)
}
