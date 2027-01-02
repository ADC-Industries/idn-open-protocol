//! Link connections: made and accepted, their messages and media, bridged streams.

use super::*;

/// Connects a link to the sender at `addr` (its TCP port number, on UDP) within
/// `timeout`. Media arriving on the link goes to `sink` as `"link"`.
///
/// Errors: `PermissionDenied` when authentication failed in mode `s1` or `s2` (no
/// fallback for this session, §E.11.8); anything else may fall back to the baseline.
pub fn connect(
    addr: SocketAddr,
    link: &LinkConfig,
    secure: Option<&SecureConfig>,
    limits: Limits,
    sink: Sink,
    timeout: Duration,
) -> io::Result<LinkClient> {
    connect_from(
        Ipv4Addr::UNSPECIFIED,
        addr,
        link,
        secure,
        limits,
        sink,
        timeout,
    )
}

/// [`connect`] from the address `from` of this machine: over that interface's network,
/// where the system's routes would take another (a second road, [`crate::roads`]).
/// Unspecified: as the routes say.
pub(crate) fn connect_from(
    from: Ipv4Addr,
    addr: SocketAddr,
    link: &LinkConfig,
    secure: Option<&SecureConfig>,
    limits: Limits,
    sink: Sink,
    timeout: Duration,
) -> io::Result<LinkClient> {
    let local = Arc::new(Local::new(link, secure));
    if local.offers.is_empty() {
        return Err(io::Error::other("link: no mode to offer"));
    }
    let cfg = client_config(&local)?;
    crate::quic::runtime().block_on(async move {
        let sock = UdpSocket::bind((from, 0))?;
        crate::quic::room_for_bursts(&sock);
        let mut ep = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            None,
            sock,
            Arc::new(quinn::TokioRuntime),
        )?;
        ep.set_default_client_config(cfg);
        let connecting = ep.connect(addr, SERVER_NAME).map_err(io::Error::other)?;
        let conn = match tokio::time::timeout(timeout, connecting).await {
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("link: no answer from UDP {addr} within {timeout:?}"),
                ));
            }
            Ok(Err(e)) => return Err(connect_error(&e)),
            Ok(Ok(c)) => c,
        };
        let (kind, cert) = match negotiated(&conn, &local) {
            Ok(x) => x,
            Err(e) => {
                conn.close(code::REFUSED.into(), e.to_string().as_bytes());
                return Err(e);
            }
        };
        let (send, recv) = conn.open_bi().await.map_err(|e| connect_error(&e))?;
        crate::quic::window::trace(&conn, "(link, out)");
        let late = Arc::new(AtomicU64::new(0));
        tokio::spawn(receive_media(conn.clone(), limits, sink, late.clone()));
        // Keep the endpoint alive as long as the connection.
        let (ep2, c2) = (ep.clone(), conn.clone());
        let first_close: Arc<std::sync::OnceLock<quinn::ConnectionError>> = Arc::default();
        let fc = first_close.clone();
        tokio::spawn(async move {
            // The first reason, kept: `close_reason` later reports our own close of the
            // bridge instead of the sender's alert.
            let _ = fc.set(c2.closed().await);
            ep2.wait_idle().await;
        });
        let control = bridge(conn.clone(), send, recv).await?;
        Ok(LinkClient {
            control,
            mode: local.mode(kind, &cert),
            peer_fingerprint: fingerprint_of(&cert),
            peer_cert: cert,
            conn,
            late,
            first_close,
            ended: Default::default(),
            tap: Default::default(),
        })
    })
}

pub(super) async fn accept(
    incoming: quinn::Incoming,
    cfg: quinn::ServerConfig,
    local: &Local,
) -> io::Result<Accepted> {
    let peer = incoming.remote_address();
    let connecting = incoming
        .accept_with(Arc::new(cfg))
        .map_err(|e| io::Error::other(format!("{peer}: {e}")))?;
    let conn = match tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting).await {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => return Err(io::Error::other(format!("{peer}: {e}"))),
        Err(_) => return Err(io::Error::other(format!("{peer}: handshake took too long"))),
    };
    let (kind, cert) = match negotiated(&conn, local) {
        Ok(x) => x,
        Err(e) => {
            conn.close(code::REFUSED.into(), e.to_string().as_bytes());
            return Err(io::Error::other(format!("{peer}: {e}")));
        }
    };
    crate::quic::window::trace(&conn, "(link, in)");
    let (send, recv) = match tokio::time::timeout(CONTROL_TIMEOUT, conn.accept_bi()).await {
        Ok(Ok(s)) => s,
        _ => {
            conn.close(code::PROTOCOL.into(), b"no control stream");
            return Err(io::Error::other(format!("{peer}: no control stream")));
        }
    };
    let control = bridge(conn.clone(), send, recv).await?;
    Ok(Accepted {
        control,
        peer,
        mode: local.mode(kind, &cert),
        peer_fingerprint: fingerprint_of(&cert),
        peer_cert: cert,
        conn: LinkConn(conn),
    })
}

/// Media streams from the sender (§E.11.5): a 4-byte header, then §2.3.2 messages.
pub(super) async fn receive_media(
    conn: quinn::Connection,
    limits: Limits,
    sink: Sink,
    late: Arc<AtomicU64>,
) {
    // Per-frame streams (§E.13.2): the newest frame delivered, by stream number.
    let newest: Arc<Mutex<Option<u64>>> = Arc::default();
    while let Ok(mut rs) = conn.accept_uni().await {
        let (sink, newest, late) = (sink.clone(), newest.clone(), late.clone());
        tokio::spawn(async move {
            let mut head = [0u8; 4];
            if rs.read_exact(&mut head).await.is_err() {
                return;
            }
            if head[0] == STREAM_REPAIR {
                // Handed to the input unparsed: it checks and orders them (§E.17.6).
                loop {
                    let Some(n) = read_length(&mut rs).await else {
                        return;
                    };
                    let n = n as usize;
                    if n < 1 || n > limits.max_data_len as usize + 65_536 {
                        let _ = rs.stop(code::PROTOCOL.into());
                        return;
                    }
                    let Some(payload) = read_len(&mut rs, n).await else {
                        return;
                    };
                    let kind = if payload[0] == 2 {
                        MediaKind::Audio
                    } else {
                        MediaKind::Video
                    };
                    let f = Frame {
                        kind: crate::mcast::MESSAGE_KIND,
                        scrambled: false,
                        version: 0,
                        ext: Vec::new(),
                        payload,
                    };
                    sink(kind, "repair", Ok(f));
                }
            }
            let kind = match head[0] {
                STREAM_VIDEO | STREAM_FRAME => MediaKind::Video,
                STREAM_AUDIO => MediaKind::Audio,
                _ => {
                    let _ = rs.stop(code::PROTOCOL.into());
                    return;
                }
            };
            if head[0] == STREAM_FRAME {
                // One message, then the end; abandoned (reset) ones are simply dropped.
                let Some(f) = read_message(&mut rs, &limits).await else {
                    return;
                };
                let n = rs.id().index();
                // Given on with the newest held: two frames done at once were each found
                // newer in order, then given on in the other order (an older frame shown
                // after a newer one).
                let mut nw = newest.lock_ok();
                if nw.is_none_or(|x| n > x) {
                    *nw = Some(n);
                    sink(kind, "link", f);
                } else {
                    late.fetch_add(1, Ordering::Relaxed); // a newer frame was already shown
                }
                return;
            }
            while let Some(f) = read_message(&mut rs, &limits).await {
                let bad = f.is_err();
                sink(kind, "link", f);
                if bad {
                    return;
                }
            }
        });
    }
}

/// Sends one video message on `s`, a stream of its own (§E.13.2); returns false if its
/// deadline (`end`) passed first and the stream was reset (its data is no longer
/// retransmitted).
///
/// The message is taken off the `backlog` once the connection has all its bytes; what waits
/// inside the connection from then on is [`OnTheWay`]'s to say.
pub(super) async fn send_frame(
    mut s: quinn::SendStream,
    priority: i32,
    m: bytes::Bytes,
    backlog: &Backlog,
    end: tokio::time::Instant,
) -> bool {
    let _ = s.set_priority(priority);
    let len = message_len(&m);
    let written = tokio::time::timeout_at(end, async {
        s.write_all(&[STREAM_FRAME, 0, 0, 0]).await?;
        write_message(&mut s, Media::Pictures, m, backlog).await?;
        s.finish()?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })
    .await;
    backlog.done(Media::Pictures, len);
    // Sent once the receiver has it all.
    let sent =
        matches!(written, Ok(Ok(()))) && tokio::time::timeout_at(end, s.stopped()).await.is_ok();
    if !sent {
        let _ = s.reset(code::LATE.into());
    }
    sent
}

/// Bridges a bidirectional stream to a loopback TCP pair and returns the application's
/// end. When the application closes it, the stream is finished and, once the peer has
/// it (or after 2 s), the connection is closed.
pub(super) async fn bridge(
    conn: quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
) -> io::Result<TcpStream> {
    let (app, pipe) = crate::secure::loopback_pair()?;
    let _ = app.set_nodelay(true);
    let _ = pipe.set_nodelay(true);
    pipe.set_nonblocking(true)?;
    let pipe = tokio::net::TcpStream::from_std(pipe)?;
    let (mut pr, mut pw) = pipe.into_split();
    // Control before audio before video (§E.11.5).
    let _ = send.set_priority(crate::mux::priority::CONTROL);
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut recv, &mut pw).await;
        let _ = pw.shutdown().await;
    });
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut pr, &mut send).await;
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
        conn.close(code::DONE.into(), b"");
    });
    Ok(app)
}

/// `xml` (an `ndi_version`) with `token` added to its `x_idn_ext` list.
pub fn announce_token(xml: &str, token: &str) -> String {
    match xml.find("x_idn_ext=\"") {
        Some(i) => {
            let at = i + "x_idn_ext=\"".len();
            let end = xml[at..].find('"').map_or(at, |e| at + e);
            if xml[at..end].split_whitespace().any(|t| t == token) {
                return xml.to_owned();
            }
            let sep = if end > at { " " } else { "" };
            format!("{}{sep}{token}{}", &xml[..end], &xml[end..])
        }
        None => xml.to_owned(),
    }
}

/// Whether the sender turned down this side's certificate after the handshake had
/// completed here (TLS 1.3: the client finishes before the server has checked it), and
/// what to say: e.g. a device revoked while it was offline.
pub(crate) fn refused_by_sender(
    closed: &std::sync::OnceLock<quinn::ConnectionError>,
) -> Option<String> {
    let why = closed.get()?.to_string();
    why.contains("cryptographic handshake failed").then(|| {
        format!(
            "the source refused this device's certificate on the IDN link: it may have been \
             revoked by the site authority, or belong to another site ({why})"
        )
    })
}

/// The path's queueing delay (µs): the smoothed round trip above the lowest seen. Media
/// waiting anywhere between the sender and the receiver (send window, network queues,
/// retransmission) adds to it; a change of route that lowers the base resets the floor.
pub(super) fn queueing(rtt_us: u64, min_rtt_us: u64) -> u64 {
    rtt_us.saturating_sub(min_rtt_us)
}

/// How long a round trip stays in the path's floor: the floor is the lowest of this
/// window and the last, so a path whose base delay rose (a migrated connection, another
/// route) isn't taken for queueing for good. A floor that would rise is looked into first
/// ([`RttFloor`]).
pub(super) const FLOOR_WINDOW: Duration = Duration::from_secs(10);

/// How long the round trip must stand still, with the pictures held back, before it is
/// taken for the path's own.
const HOLD_STILL: Duration = Duration::from_millis(500);

/// The longest the pictures are held back to measure the path. Where the sound keeps a slow
/// link nearly busy, a queue takes seconds to drain.
const HOLD_MOST: Duration = Duration::from_secs(5);

/// Acknowledgements that must have come while the round trip stood still: it is smoothed
/// over about as many, and with none it stands still whatever the path does.
const HOLD_ACKS: u64 = 8;

/// The pictures are held back only where the delay costs pictures: after one in this many was
/// skipped for it. A longer path that loses none needs no new floor.
const HOLD_FROM: u32 = 10;

/// Where the delay leaves out every picture for so long, they are held back at once, not only
/// at the window's end: it costs none, and a path that became that much slower showed nothing
/// until then.
const HOLD_ALL_SKIPPED: Duration = Duration::from_secs(1);

/// What [`RttFloor::update`] says about the next picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Floor {
    /// The floor (µs): the picture goes by the delay above it.
    At(u64),
    /// The path is being measured: no picture now.
    Hold,
    /// The path is being measured and too little else is sent to do it with: this one
    /// picture goes, whatever the delay.
    Probe,
}

/// The round trip's floor ([`queueing`]) over [`FLOOR_WINDOW`]s.
///
/// On a link too slow for the pictures, skipping them in proportion settles at a standing
/// queue, and after a window or two no round trip without it is left. Taken into the floor,
/// it stopped the skipping until the queue had grown by as much again, and so on without
/// end. So before the floor rises by more than half the allowance the pictures are held
/// back: a round trip that comes down was queueing, and the old floor stays; one that stands
/// still is the path's own, and becomes the floor. Where hardly a picture is skipped
/// ([`HOLD_FROM`]) the old floor stays without that; where all are, it is looked into at once
/// ([`HOLD_ALL_SKIPPED`]).
pub(super) struct RttFloor {
    this: u64,
    last: u64,
    since: Instant,
    /// The lowest round trip known to hold no queue of pictures: what a rise is measured
    /// from, so that many small ones don't add up unseen.
    sure: u64,
    hold: Option<Hold>,
    /// Since when the delay leaves out every picture, while it does.
    none_goes: Option<Instant>,
    /// The pictures of this window, and those skipped for their delay since the floor was
    /// last settled (a few in each window add up).
    offered: u32,
    skipped: u32,
}

/// The pictures held back to see whether the round trip comes down ([`RttFloor`]).
struct Hold {
    since: Instant,
    /// The floor before, and the round trip when the hold began.
    floor: u64,
    from: u64,
    /// The lowest round trip of the hold.
    low: u64,
    /// The round trip last seen to have moved, and since when it stands still. (Not before
    /// one round trip has passed: until then it is that of what was sent before.)
    mark: u64,
    still: Instant,
    /// The acknowledgements counted when it began to stand still.
    acks: Option<u64>,
}

impl RttFloor {
    pub(super) fn new(now: Instant) -> RttFloor {
        RttFloor {
            this: u64::MAX,
            last: u64::MAX,
            since: now,
            sure: u64::MAX,
            hold: None,
            none_goes: None,
            offered: 0,
            skipped: 0,
        }
    }

    /// Takes a smoothed round trip (µs) measured at `now`, when the connection had received
    /// `acks` acknowledgements; `waiting`: pictures sent before still wait for the
    /// connection to take them. `allowed_us` is the delay allowed above the floor.
    pub(super) fn update(
        &mut self,
        rtt_us: u64,
        acks: u64,
        waiting: bool,
        allowed_us: u64,
        now: Instant,
    ) -> Floor {
        self.sure = self.sure.min(rtt_us);
        if let Some(h) = self.hold.take() {
            return self.held(h, rtt_us, acks, waiting, allowed_us, now);
        }
        let gone = now.saturating_duration_since(self.since);
        if gone >= 2 * FLOOR_WINDOW {
            // No picture for a whole window: none of them waits anywhere.
            self.sure = rtt_us;
            return self.restart(u64::MAX, rtt_us, now);
        }
        if gone >= FLOOR_WINDOW {
            if self.this > self.sure.saturating_add(allowed_us / 2) {
                let skipped = self.skipped;
                if skipped == 0 || skipped.saturating_mul(HOLD_FROM) < self.offered {
                    let kept = self.restart(self.this.min(self.last), rtt_us, now);
                    self.skipped = skipped;
                    return kept;
                }
                return self.hold_back(rtt_us, acks, waiting, allowed_us, now);
            }
            return self.restart(self.this, rtt_us, now);
        }
        self.this = self.this.min(rtt_us);
        let floor = self.this.min(self.last);
        if skip_share(queueing(rtt_us, floor), allowed_us) < 1.0 {
            self.none_goes = None;
            return Floor::At(floor);
        }
        let from = *self.none_goes.get_or_insert(now);
        if now.saturating_duration_since(from) >= HOLD_ALL_SKIPPED {
            return self.hold_back(rtt_us, acks, waiting, allowed_us, now);
        }
        Floor::At(floor)
    }

    /// The pictures are held back from `now` on; the rest as for [`update`](Self::update).
    fn hold_back(
        &mut self,
        rtt_us: u64,
        acks: u64,
        waiting: bool,
        allowed_us: u64,
        now: Instant,
    ) -> Floor {
        self.none_goes = None;
        let h = Hold {
            since: now,
            floor: self.this.min(self.last),
            from: rtt_us,
            low: rtt_us,
            mark: rtt_us,
            still: now + Duration::from_micros(rtt_us),
            acks: None,
        };
        self.held(h, rtt_us, acks, waiting, allowed_us, now)
    }

    /// A new window at `now`, after one whose lowest round trip was `last`.
    fn restart(&mut self, last: u64, rtt_us: u64, now: Instant) -> Floor {
        (self.last, self.this, self.since) = (last, rtt_us, now);
        (self.offered, self.skipped) = (0, 0);
        Floor::At(last.min(rtt_us))
    }

    /// A picture went by the floor: whether it was skipped for the delay above it.
    pub(super) fn went(&mut self, skipped: bool) {
        self.offered = self.offered.saturating_add(1);
        self.skipped = self.skipped.saturating_add(skipped.into());
    }

    /// [`update`](Self::update) during the hold `h`, which goes on unless it is decided.
    fn held(
        &mut self,
        mut h: Hold,
        rtt_us: u64,
        acks: u64,
        waiting: bool,
        allowed_us: u64,
        now: Instant,
    ) -> Floor {
        if rtt_us <= h.floor.saturating_add(allowed_us / 4) {
            return self.restart(h.floor, rtt_us, now); // it was queueing
        }
        h.low = h.low.min(rtt_us);
        let trip = Duration::from_micros(h.from);
        if waiting {
            h.still = h.still.max(now + trip);
        }
        // (A path may sway by some tens of ms of its own.)
        if rtt_us.abs_diff(h.mark) > allowed_us / 5 {
            h.mark = rtt_us;
            h.still = h.still.max(now);
        }
        if h.acks.is_none() && now >= h.still {
            h.acks = Some(acks);
        }
        let heard = h.acks.map_or(0, |from| acks.saturating_sub(from));
        let still = now.saturating_duration_since(h.still) >= HOLD_STILL;
        let over = now.saturating_duration_since(h.since) >= HOLD_MOST;
        // Hardly lower than at the start: the pictures weren't what it waited for.
        let stayed = h.low >= h.from - h.from.saturating_sub(h.floor) / 4;
        if (still && heard >= HOLD_ACKS) || (over && stayed && heard > 0) {
            self.sure = h.low;
            return self.restart(h.low, h.low, now);
        }
        if over && heard > 0 {
            return self.restart(h.floor, rtt_us, now); // still on its way down
        }
        // Nothing to measure with (no sound on this link), or nothing counted yet (a picture
        // comes only every few seconds, and the acknowledgements are looked at with each):
        // one picture, then its round trip is waited for.
        let probe = still || (over && now >= h.still);
        if probe {
            h.still = now + trip;
        }
        self.hold = Some(h);
        if probe { Floor::Probe } else { Floor::Hold }
    }
}

/// A picture goes this often at least while the delay is below twice the allowance, so a
/// receiver behind still sees the picture move.
const PICTURE_EVERY: Duration = Duration::from_millis(500);

/// Which pictures a connection's queueing delay leaves out.
pub(super) struct Skipping {
    floor: RttFloor,
    /// The accumulated share of pictures to skip.
    share: f64,
    /// When the last picture was taken.
    taken: Instant,
}

impl Skipping {
    pub(super) fn new(now: Instant) -> Skipping {
        Skipping {
            floor: RttFloor::new(now),
            share: 0.0,
            taken: now,
        }
    }

    /// Whether a picture offered at `now` goes; `room`: there is room for it otherwise
    /// ([`OnTheWay::takes`]); the rest as for [`RttFloor::update`].
    pub(super) fn takes(
        &mut self,
        rtt_us: u64,
        acks: u64,
        waiting: bool,
        room: bool,
        allowed_us: u64,
        now: Instant,
    ) -> bool {
        let share = match self.floor.update(rtt_us, acks, waiting, allowed_us, now) {
            Floor::At(floor) => skip_share(queueing(rtt_us, floor), allowed_us),
            Floor::Hold => return false,
            Floor::Probe => {
                if room {
                    self.taken = now;
                }
                return room;
            }
        };
        if !room {
            return false;
        }
        let overdue = now.saturating_duration_since(self.taken) >= PICTURE_EVERY && share < 1.0;
        self.share += share;
        let skip = self.share >= 1.0 && !overdue;
        self.floor.went(skip);
        if skip {
            self.share -= 1.0;
            return false;
        }
        self.share = self.share.min(1.0);
        self.taken = now;
        true
    }
}

/// For so long after a picture was given up at its deadline, a new one is taken only once none
/// waits inside the connection, and pictures get more time ([`LATE_TIMES`]). So it stays until
/// one has arrived.
const LATE_FOR: Duration = Duration::from_secs(1);

/// How many times its deadline a picture gets while others were given up lately
/// ([`LATE_FOR`]), and twice as many with each that is given up even so, until one has
/// arrived. On a path where each takes longer than its time, none came through at all.
const LATE_TIMES: u32 = 4;

/// The most time a picture gets that way.
const LATE_MOST: Duration = Duration::from_secs(2);

/// The pictures on streams of their own (§E.13.2) that the receiver doesn't have yet.
///
/// The connection takes up to [`SEND_WINDOW`] of them at once and sends the newest first. On
/// a path slower than the pictures with a short queue the round trip says nothing of it, and
/// when each new picture cut off the one being sent, all were given up at their deadlines and
/// none arrived. What is over the congestion window waits inside the connection: a new
/// picture is taken only while that is less than half a picture (none of it: a link that just
/// fits the pictures would get every second one).
#[derive(Default)]
pub(super) struct OnTheWay {
    /// Their bytes, from being queued to being acknowledged or given up.
    bytes: AtomicU64,
    /// Those given up at their deadline so far.
    given_up: AtomicU64,
    late: Mutex<Late>,
}

/// How the last pictures of [`OnTheWay`] fared.
#[derive(Default)]
struct Late {
    /// When the last was given up.
    at: Option<Instant>,
    /// How many were since one arrived. (The first within [`LATE_FOR`] of another counts as
    /// the second: it had more time already.)
    row: u32,
}

impl Late {
    /// Whether a picture was given up a short while before `now`, or none arrived since.
    fn lately(&self, now: Instant) -> bool {
        let short = |at: Instant| now.saturating_duration_since(at) < LATE_FOR;
        self.row > 0 || self.at.is_some_and(short)
    }
}

impl OnTheWay {
    /// The bytes that wait inside the connection, with a congestion window of `window`.
    pub(super) fn waiting(&self, window: u64) -> u64 {
        let sent = window.min(SEND_WINDOW);
        self.bytes.load(Ordering::Acquire).saturating_sub(sent)
    }

    /// Whether a picture of `len` bytes is taken at `now`.
    pub(super) fn takes(&self, len: u64, window: u64, now: Instant) -> bool {
        let waiting = self.waiting(window);
        waiting == 0 || (waiting < len / 2 && !self.late.lock_ok().lately(now))
    }

    /// The time a picture gets at `now`, where the deadline set is `set`.
    pub(super) fn deadline(&self, set: Duration, now: Instant) -> Duration {
        let late = self.late.lock_ok();
        if !late.lately(now) {
            return set;
        }
        let doubled = 2u32.saturating_pow(late.row.saturating_sub(1));
        let longer = set.saturating_mul(LATE_TIMES.saturating_mul(doubled));
        longer.min(LATE_MOST).max(set)
    }

    /// A picture of `len` bytes is queued.
    pub(super) fn add(&self, len: u64) {
        self.bytes.fetch_add(len, Ordering::AcqRel);
    }

    /// One counted with [`add`](Self::add) never went.
    pub(super) fn not_sent(&self, len: u64) {
        self.bytes.fetch_sub(len, Ordering::AcqRel);
    }

    /// One counted with [`add`](Self::add) has arrived.
    pub(super) fn arrived(&self, len: u64) {
        self.late.lock_ok().row = 0;
        self.bytes.fetch_sub(len, Ordering::AcqRel);
    }

    /// One counted with [`add`](Self::add) was given up at its deadline, at `now`.
    pub(super) fn gave_up(&self, len: u64, now: Instant) {
        let mut late = self.late.lock_ok();
        late.row = if late.lately(now) {
            late.row.max(1).saturating_add(1)
        } else {
            1
        };
        late.at = Some(now);
        drop(late);
        self.given_up.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_sub(len, Ordering::AcqRel);
    }

    /// The pictures given up so far.
    pub(super) fn given_up(&self) -> u64 {
        self.given_up.load(Ordering::Relaxed)
    }
}

/// The share of video frames to skip for a queueing delay: none up to the allowance,
/// all at twice the allowance, in proportion between.
pub(super) fn skip_share(delay_us: u64, allowed_us: u64) -> f64 {
    (delay_us.saturating_sub(allowed_us) as f64 / allowed_us.max(1) as f64).clamp(0.0, 1.0)
}
