//! One receiver's session: its control connection, the paths its media take (QUIC,
//! UDP, TCP, multicast, the link), and what is sent each frame.

use super::*;

mod reader;
use reader::Reader;

mod paths;
mod smaller;
mod stages;
pub(super) use paths::*;
use smaller::*;
use stages::*;

/// A session in the sync groups' registry (§E.14.4); it leaves when the session ends.
pub(super) struct SyncMember(pub(super) u64);

impl Drop for SyncMember {
    fn drop(&mut self) {
        crate::sync::leave(self.0);
    }
}

/// A receiver's session as the listener hands it over (`start`): the control connection,
/// the receiver's address, and what the session shares with the output.
pub(super) struct SessionStart {
    pub(super) sock: TcpStream,
    pub(super) peer: SocketAddr,
    pub(super) cfg: SenderConfig,
    /// The output's frames for this receiver.
    pub(super) frames: FrameRx,
    pub(super) stop: Arc<AtomicBool>,
    /// The receivers' metadata, as the reader keeps it: (kind, XML, how far it is
    /// trusted).
    pub(super) metadata: Arc<Mutex<Vec<(String, String, Trust)>>>,
    pub(super) multicast_announcement: Option<Arc<McOffer>>,
    /// Receivers on multicast: (full stream, proxy).
    pub(super) mc_demand: Arc<BoostMutex<(usize, usize)>>,
    /// The thread that sends the output's sound: this receiver's too.
    pub(super) sound: Arc<SoundOut>,
    pub(super) cache: Arc<EncodeCache>,
    pub(super) client: Arc<ClientShared>,
    /// The output's sessions without credentials, on one that has some to ask for.
    pub(super) unproven: Arc<std::sync::atomic::AtomicUsize>,
    /// The IDN link it came over, if it did (§E.11).
    pub(super) link: Option<LinkSession>,
}

/// One receiver's session, to its end; then its control connection is shut and its
/// share of multicast demand and tally released, even if the session panicked.
pub(super) fn serve(start: SessionStart) -> io::Result<()> {
    let (mc_demand, client) = (start.mc_demand.clone(), start.client.clone());
    // This receiver's share of multicast demand, released when the session ends.
    let mut my_mc: Option<bool> = None; // Some(low)
    let set_mc = |mine: &mut Option<bool>, new: Option<bool>| {
        let mut d = mc_demand.lock_ok();
        match *mine {
            Some(true) => d.1 -= 1,
            Some(false) => d.0 -= 1,
            None => {}
        }
        match new {
            Some(true) => d.1 += 1,
            Some(false) => d.0 += 1,
            None => {}
        }
        *mine = new;
    };
    // The cleanup below must run even if the session panics (a bug): otherwise the
    // receiver would never see the session end.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        serve_inner(start, &mut |low| set_mc(&mut my_mc, low))
    }))
    .unwrap_or_else(|_| Err(io::Error::other("session ended by an internal error")));
    set_mc(&mut my_mc, None);
    // Close the control connection for real: the reader thread holds a clone of the
    // socket, so without a shutdown the receiver would never see the session end. Taken
    // out first: the stream's lock may wait on a write (up to its timeout), and others
    // read the writer slot meanwhile.
    let writer = client.writer.lock_ok().take();
    if let Some(w) = writer {
        let _ = w.lock_ok().shutdown(std::net::Shutdown::Both);
    }
    // Its tally no longer counts: the others hear the combined tally without it.
    *client.tally.lock_ok() = (false, false);
    client.tally_hub.update();
    r
}

/// The session: the control connection's start, then (unless this output is a routing
/// source) the reader thread and the frame loop.
fn serve_inner(start: SessionStart, set_mc: &mut dyn FnMut(Option<bool>)) -> io::Result<()> {
    let SessionStart {
        sock,
        peer,
        cfg,
        frames,
        stop,
        metadata,
        multicast_announcement,
        mc_demand: _,
        sound,
        cache,
        client,
        unproven,
        link,
    } = start;
    let cache: &EncodeCache = &cache;
    let client = &client;
    sock.set_nodelay(true)?;
    // The address the receiver reached us at, before encryption replaces `sock` with a
    // local pipe (a link session's comes from the link).
    let reached = sock.local_addr().ok().map(|a| a.ip());
    // A receiver that vanishes or stops reading is noticed, and can't block the threads
    // writing to it (or the locks they hold) for the kernel's ~15 min retry time.
    crate::transport::keepalive(&sock, Duration::from_secs(3));
    // The same while what this side sent waits for its ACKs (keepalive is silent then, and
    // with the media on UDP the few reports here never fill the send buffer, so the write
    // timeout doesn't fire either). Linux only. (A link has its own idle timeout.)
    if link.is_none() {
        crate::transport::user_timeout(&sock, crate::transport::CONTROL_USER_TIMEOUT);
    }
    sock.set_write_timeout(Some(crate::transport::WRITE_TIMEOUT))?;
    // Both sides send ndi_version immediately (§1.4).
    let version = announcement(&cfg, cache, link.is_some());
    let (sock, secure, session_creds, peer_version, pre) =
        start_control(sock, &link, &cfg, &version, peer)?;
    // Those that prove nothing leave some places to those that do.
    let _unproven = match Unproven::take(
        &unproven,
        cfg.secure.is_some()
            && session_creds.is_none()
            && !crate::machine::is_this_machine(peer.ip()),
    ) {
        Ok(u) => u,
        Err(why) => {
            match &link {
                Some(l) => l.conn.close(crate::link::code::REFUSED, why),
                None if peer_version
                    .as_ref()
                    .is_some_and(|v| v.attr("x_idn_ext").is_some()) =>
                {
                    crate::secure::tell_refused(&sock, why)
                }
                None => {}
            }
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
    };
    let link_conn = link.as_ref().map(|l| l.conn.clone());
    // The receiving device, for slowing file transfers with it (§E.12.5): known on a
    // link (an enrolled device's link key is its site-trust identity).
    let trouble_fp = link.as_ref().map(|l| l.peer_fingerprint.clone());
    // This session in the sync groups' registry (§E.14.4).
    let sync_member = Arc::new(SyncMember(crate::sync::member_id()));
    // Mode open: the receiver's key, checked against the one seen before (§E.11.4).
    let link_open = link
        .as_ref()
        .filter(|l| matches!(l.mode, crate::link::Mode::Open))
        .map(|l| (l.keys.clone(), l.peer_fingerprint.clone()));
    // A receiver of our site that connected before we were enrolled: once we are, end
    // the session so that it reconnects with site trust (§E.10.7).
    let receiver_ca = peer_version
        .as_ref()
        .filter(|v| crate::ext::lists(v, "secure/2"))
        .and_then(|v| v.attr("x_idn_ca").map(str::to_owned));
    let upgrade_check = Instant::now();
    // (For encrypted sessions `sock` is now the plaintext pipe to the TLS threads.)
    sock.set_write_timeout(Some(crate::transport::WRITE_TIMEOUT))?;
    let w = Arc::new(Mutex::new(sock.try_clone()?));
    client.encrypted.store(secure, Ordering::Relaxed);
    *client.writer.lock_ok() = Some(w.clone());
    // A routing source sends the receiver on and carries nothing itself (§1.8).
    if let Some(route) = &cfg.route {
        let here = link_conn.as_ref().and_then(|l| l.local_ip()).or(reached);
        return serve_routing(&w, sock, route, here, &stop);
    }
    let heard = Heard::default();
    let regions = cfg.regions.then(Regions::default);
    let refresh = regions.as_ref().map(|r| r.refresh.clone());
    // A receiver on this machine (§E.26): its pictures may go through the ring.
    let this_machine = crate::machine::is_this_machine(peer.ip());
    // Its sound is sent by the output's own thread for that, from here until the session ends.
    // Bundled to 5 ms for a receiver this machine reaches over Wi-Fi or a tunnel (or that
    // asks, `x_idn_audio_ms`); each block as it comes otherwise.
    let at = Whereabouts {
        slow_path: !this_machine
            && matches!(
                idn_common::net::path_to(peer.ip()),
                idn_common::net::Path::Wireless | idn_common::net::Path::Tunnel
            ),
        this_machine,
    };
    let control = w.clone();
    let sink: Sink = Box::new(move |m: &[u8]| {
        let mut s = control.lock_ok();
        let written = s.write_all(m);
        if written.is_err() {
            // (Part of a message may be out: nothing after it could be read.)
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        written
    });
    let side = SoundSide::new(
        client.clone(),
        heard.wants.clone(),
        frames.0.clone(),
        sink,
        at,
    );
    let side = sound.join(Arc::new(side));
    let cx = Ctx {
        cfg: &cfg,
        client,
        cache,
        w: &w,
        peer,
        frames: &frames,
        side: &side,
        link_conn: &link_conn,
        multicast_announcement: &multicast_announcement,
        session_creds: &session_creds,
        keyframe_requests: &heard.keyframe_requests,
        secure,
        this_machine,
        sync_member: &sync_member,
        trouble_fp: &trouble_fp,
    };
    // Reader: receiver's control and metadata messages.
    Reader::new(sock, pre, &cx, &heard, &metadata, refresh, link_open).spawn();
    // Wait for ndi_enabled_streams, then set up the media path.
    let mut fl = FrameLoop::new(&cfg, regions);
    frame_loop(
        &cx,
        &mut fl,
        &heard,
        &stop,
        &receiver_ca,
        upgrade_check,
        set_mc,
    )
}

/// A session without credentials counted, until dropped.
pub(super) struct Unproven(Arc<std::sync::atomic::AtomicUsize>);

impl Unproven {
    /// Counts one where `counts`; refused past [`MAX_UNPROVEN`](super::MAX_UNPROVEN).
    pub(super) fn take(
        held: &Arc<std::sync::atomic::AtomicUsize>,
        counts: bool,
    ) -> Result<Option<Unproven>, &'static str> {
        if !counts {
            return Ok(None);
        }
        let u = Unproven(held.clone());
        if held.fetch_add(1, Ordering::Relaxed) >= super::MAX_UNPROVEN {
            return Err("the places left are for receivers with the site's credentials");
        }
        Ok(Some(u))
    }
}

impl Drop for Unproven {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The control connection's start: on a link, `ndi_version` inside the link's TLS; with a
/// site key, the plain-text start that decides on encryption (§E.8.3); else `ndi_version`
/// in the clear (§1.4). Gives the stream to go on with, whether the session is encrypted,
/// its credentials, the receiver's `ndi_version` when it came during the start, and the
/// frames already read.
#[allow(clippy::type_complexity)]
fn start_control(
    sock: TcpStream,
    link: &Option<LinkSession>,
    cfg: &SenderConfig,
    version: &str,
    peer: SocketAddr,
) -> io::Result<(
    TcpStream,
    bool,
    Option<crate::secure::Creds>,
    Option<crate::control::Element>,
    Vec<crate::frame::Frame>,
)> {
    Ok(match (link, &cfg.secure) {
        // A link session is inside TLS already: no plain-text start (§E.11.5).
        (Some(ls), _) => {
            let mut sock = sock;
            sock.write_all(&Frame::text(kind::CONTROL, 0, version).encode())?;
            match ls.mode.creds() {
                // A revocation ends it (§E.10.6).
                Some(crate::secure::Creds::Device(_, e)) => {
                    e.track_session(&ls.peer_cert, &sock, true)?;
                }
                // Removing the link ends it (§E.28).
                Some(crate::secure::Creds::Pair(_, _, Some(lease))) => lease.track(&sock),
                _ => {}
            }
            crate::log::log(&format!(
                "receiver {peer}: session over the IDN link (mode {})",
                ls.mode.name()
            ));
            (sock, true, ls.mode.creds().cloned(), None, Vec::new())
        }
        (None, Some(sc)) => {
            let n = crate::secure::negotiate_sender(sock, sc, version)?;
            (n.stream, n.secure, n.creds, n.peer_version, n.pre)
        }
        (None, None) => {
            let mut sock = sock;
            sock.write_all(&Frame::text(kind::CONTROL, 0, version).encode())?;
            (sock, false, None, None, Vec::new())
        }
    })
}

/// What the reader thread hears from the receiver, for the frame loop.
#[derive(Default)]
struct Heard {
    wants: Arc<Mutex<Option<Wants>>>,
    keyframe_requests: Arc<std::sync::atomic::AtomicUsize>,
    low: Arc<AtomicBool>,
    /// A size the receiver asked for later (`adapt/1`, §E.16.2): Some(None) = full again.
    size_req: Arc<Mutex<Option<SizeRequest>>>,
    /// A picture rate the receiver asked for later (`<x_idn_every/>`, §E.16.2):
    /// Some(None) = every picture again.
    every_req: Arc<Mutex<Option<EveryRequest>>>,
    closed: Arc<AtomicBool>,
}

/// The receivers' metadata as the reader keeps it: (kind, XML, how far it is trusted).
type HeardMetadata = Arc<Mutex<Vec<(String, String, Trust)>>>;

/// The frame loop: each picture of the output to this receiver, on the path and in the form
/// it asked for, and the path kept for its sound too, until the output stops, the receiver
/// leaves or trust moves on.
fn frame_loop<'a>(
    cx: &Ctx<'a>,
    fl: &mut FrameLoop<'a>,
    heard: &Heard,
    stop: &AtomicBool,
    receiver_ca: &Option<String>,
    mut upgrade_check: Instant,
    set_mc: &mut dyn FnMut(Option<bool>),
) -> io::Result<()> {
    let mut roads = RoadsOffer::new(cx);
    while !stop.load(Ordering::Relaxed) && !heard.closed.load(Ordering::Relaxed) {
        fl.send_group_keys(cx)?;
        if let Some(roads) = &mut roads {
            roads.say(cx)?;
        }
        if upgrade_check.elapsed() >= Duration::from_secs(1) {
            upgrade_check = Instant::now();
            if trust_moved_on(cx, receiver_ca) {
                return Ok(());
            }
        }
        if let Some(wn) = wants_now(cx, heard) {
            fl.between(cx, &wn, set_mc)?;
        }
        // (Sooner than that when the sound or the reader wants something of this thread.)
        let Some(f) = cx.frames.0.recv_timeout(Duration::from_millis(200)) else {
            // Its encoder stopped (closed from that side): ended, so the receiver
            // connects again to a new one.
            if cx.frames.0.is_closed() {
                crate::log::log(&format!(
                    "receiver {}: its compressed video stopped; ending the session",
                    cx.peer
                ));
                return Ok(());
            }
            continue;
        };
        let Some(wn) = wants_now(cx, heard) else {
            continue;
        };
        fl.serve_frame(cx, f, wn, set_mc)?;
    }
    if let Some(Path::Quic { stop, .. }) = &fl.path {
        stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Where else this output can be reached, said to a receiver that can take it over two
/// networks at once (`roads/1`), and again when that changes.
struct RoadsOffer {
    next: Instant,
    said: Option<crate::roads::Offer>,
}

impl RoadsOffer {
    /// `None` where there is nothing to say: one network is asked for, the session isn't on
    /// a link, or the receiver is on this machine.
    fn new(cx: &Ctx) -> Option<Self> {
        let elsewhere = !cx.this_machine || crate::roads::SIMULATE_ROADS.load(Ordering::Relaxed);
        (cx.cfg.networks.mode != crate::roads::NetworksMode::One
            && cx.link_conn.is_some()
            && elsewhere)
            .then(|| RoadsOffer {
                next: Instant::now(),
                said: None,
            })
    }

    fn say(&mut self, cx: &Ctx) -> io::Result<()> {
        let now = Instant::now();
        if now < self.next || !cx.client.takes_roads.load(Ordering::Relaxed) {
            return Ok(());
        }
        let Some(links) = crate::roads::links_lately(now) else {
            // (They are being looked at.)
            self.next = now + Duration::from_millis(100);
            return Ok(());
        };
        self.next = now + crate::roads::LINKS_LOOK;
        if let Some(offer) = cx.cfg.networks.offer(&links)
            && self.said.as_ref() != Some(&offer)
        {
            send_text(cx.w, kind::CONTROL, &offer.to_xml())?;
            self.said = Some(offer);
        }
        Ok(())
    }
}

/// What the receiver wants for this frame (none before its ndi_enabled_streams): its
/// choice, with the low stream and a size and picture rate it asked for later, and only
/// the transports and sound formats this session can give.
fn wants_now(cx: &Ctx, heard: &Heard) -> Option<Wants> {
    let mut wn = heard.wants.lock_ok().clone()?;
    wn.low = heard.low.load(Ordering::Relaxed);
    if let Some(s) = *heard.size_req.lock_ok() {
        wn.size = s;
    }
    if let Some(n) = *heard.every_req.lock_ok() {
        wn.every = n;
    }
    if cx.secure {
        // On a link, multicast stays the receiver's choice (§E.11.5).
        let mc = wn.multicast && cx.link_conn.is_some();
        (wn.quic, wn.udp, wn.tcp, wn.multicast) = (None, None, None, mc);
    }
    {
        let ext = cx.client.ext.lock_ok();
        wn.audio_f32 &= ext.has("audio-f32");
        wn.account = ext.has("audio-account");
        wn.udp_short = ext.has("udp-short");
    }
    Some(wn)
}

/// The frame loop's state for one receiver.
/// (Fields drop in this order, as they did as locals: the rings before the path.)
struct FrameLoop<'a> {
    coding: Coding,
    mc_keys_sent: u64,
    /// On encrypted multicast: this receiver's membership, and the key version it has.
    mc_member: Option<crate::mcast::Member>,
    health: Health,
    rc: RateControl,
    counters: PathCounters,
    adapt: Option<Adapt>,
    /// A receiver on this machine (§E.26): the ring last offered to it.
    rings: Rings<'a>,
    /// Pictures this session was offered, for `every` (a preview's one in N).
    offered: u64,
    hx_started: bool,
    /// What it wanted as its path was opened.
    current: Option<Wants>,
    /// The path's half for the pictures; the sound's side has the other.
    path: Option<Path>,
    /// The path took long to open: the newest picture is the next.
    late: bool,
    /// The last picture to be read from the GPU's memory took longer than a frame to be had
    /// ([`reads_slowly`]): of those waiting the newest is the next.
    slow_read: bool,
    regions: Option<Regions>,
    for_gpu: ForGpu,
}

impl<'a> FrameLoop<'a> {
    fn new(cfg: &SenderConfig, regions: Option<Regions>) -> Self {
        FrameLoop {
            coding: Coding {
                coded: None,
                since: Instant::now(),
                keyframes_seen: 0,
                told_hx: cfg.hx,
                source: (0, 0),
            },
            mc_keys_sent: 0,
            mc_member: None,
            health: Health::new(),
            rc: RateControl {
                q: cfg.quality as f64,
                max: cfg.quality as f64,
            },
            counters: PathCounters::default(),
            adapt: cfg.adapt_floor.map(|floor| Adapt::new(cfg.quality, floor)),
            rings: Rings {
                take: None,
                ring_use: None,
                reads_pictures: true,
                small: SmallRings::default(),
                left_out: false,
                offered: None,
                switched: (0, false),
            },
            offered: 0,
            hx_started: false,
            current: None,
            path: None,
            late: false,
            slow_read: false,
            regions,
            for_gpu: ForGpu::default(),
        }
    }

    /// New group keys go to the receiver before they are used (§E.17.5).
    fn send_group_keys(&mut self, cx: &Ctx) -> io::Result<()> {
        if let Some(g) = cx
            .multicast_announcement
            .as_ref()
            .and_then(|a| a.group.as_ref())
            && self.mc_member.is_some()
            && g.version() != self.mc_keys_sent
        {
            self.mc_keys_sent = g.version();
            for m in g.key_messages() {
                send_text(cx.w, kind::CONTROL, &m)?;
            }
        }
        Ok(())
    }

    /// What there is to do between two pictures, and while none come: the path for its sound,
    /// this machine's rings, what the multicast stream sent it, its report.
    fn between(
        &mut self,
        cx: &Ctx<'a>,
        wn: &Wants,
        set_mc: &mut dyn FnMut(Option<bool>),
    ) -> io::Result<()> {
        // (A receiver may close its old ports as it asks for others: a path it has left ends
        // nothing, the next is opened below. The control connection's fault always does.)
        if !self.moves(wn) {
            if let Some(e) = self.counters.fault.take() {
                return Err(e);
            }
            if let Some(why) = self.path_failed(cx) {
                return Err(io::Error::other(why));
            }
        }
        if let Some(why) = cx.side.failed() {
            return Err(io::Error::other(why));
        }
        let asked = cx.side.needs_path();
        self.keep_path(cx, wn, asked, set_mc)?;
        if self.path.is_none() {
            return Ok(());
        }
        self.rings.keep(cx, wn, &self.path)?;
        let quality = self.quality(cx);
        let group_quality = self.look_at_group(cx, wn);
        self.health.report(cx, quality, group_quality);
        Ok(())
    }

    /// Whether the receiver asks for other transports than the path there is was opened for.
    fn moves(&self, wn: &Wants) -> bool {
        self.current.as_ref().is_none_or(|c| {
            c.quic != wn.quic
                || c.udp != wn.udp
                || c.tcp != wn.tcp
                || c.multicast != wn.multicast
                || c.squic != wn.squic
        })
    }

    /// Why nothing more goes on the path, by its connection or by the sound's half, once that
    /// is so. (A picture's failed write is the counters' [`fault`](PathCounters::fault).)
    fn path_failed(&self, cx: &Ctx) -> Option<String> {
        let connection = self.path.as_ref().and_then(Path::failed);
        connection.or_else(|| cx.side.path_failed())
    }

    /// The receiver's media path: opened when there is something to send (`wanted`), and
    /// again when the transports it asked for changed.
    fn keep_path(
        &mut self,
        cx: &Ctx,
        wn: &Wants,
        wanted: bool,
        set_mc: &mut dyn FnMut(Option<bool>),
    ) -> io::Result<()> {
        let open = match &self.path {
            Some(_) => self.moves(wn),
            None => wanted,
        };
        if open {
            // Connecting may take seconds (a handshake or probes not answered): the sound goes
            // on over the path there is meanwhile, if that still carries it. One that opens at
            // once takes over with the old one closed.
            let goes_on =
                self.path.is_some() && opening_waits(cx, wn) && self.path_failed(cx).is_none();
            let mut change = cx.side.change(goes_on, Instant::now());
            if !goes_on {
                self.close_path(cx);
            }
            let (path, sound) =
                open_media(cx, wn, &mut self.mc_member, &mut self.mc_keys_sent, set_mc)?;
            // (After one that took long the newest picture is the next, whatever the path.)
            self.late |= change.opened(Instant::now());
            self.close_path(cx);
            // (What was written last on the old path may be lost without a fault: a receiver
            // that closed its port leaves it in this side's buffers.)
            from_a_keyframe(cx.client, &mut self.hx_started);
            if !matches!(path, Path::Multicast) {
                set_mc(None);
                self.mc_member = None;
            }
            change.give(sound)?;
            self.path = Some(path);
            self.current = Some(wn.clone());
        } else if let Some(c) = &mut self.current
            && c.low != wn.low
        {
            c.low = wn.low;
            if matches!(self.path, Some(Path::Multicast)) {
                set_mc(Some(wn.low));
            }
        }
        if self.path.is_some() {
            cx.client.video.store(wn.video, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Lets go of the pictures' half of the path, if there is one.
    fn close_path(&mut self, cx: &Ctx) {
        if matches!(self.path, Some(Path::Multicast))
            && let Some(c) = self.current.clone()
        {
            // (What the stream brought until now is still credited.)
            self.look_at_group(cx, &c);
        }
        self.path = None;
        // (What failed on it says nothing of the next.)
        (self.counters.fault, self.counters.udp_failing_since) = (None, None);
    }

    /// On multicast, credits the receiver with what the stream sent since the last look
    /// (nothing is made for it alone). Gives the quality the stream's pictures are encoded at
    /// (the stream's, not this receiver's own, which it doesn't follow), told apart in the
    /// status and the report.
    fn look_at_group(&mut self, cx: &Ctx, wn: &Wants) -> Option<u8> {
        let on = matches!(self.path, Some(Path::Multicast));
        let ann = cx.multicast_announcement.as_ref().filter(|_| on);
        match ann {
            Some(ann) => {
                let s = group_share(&ann.sent, &mut self.counters.mc_seen, wn);
                count_group_share(cx.client, &s);
                // (Encoded by the stream, not for it; not for its rate control either: the
                // stream is at the output's quality.)
                self.health.group(&s);
            }
            None => self.counters.mc_seen = None,
        }
        let quality = ann.map(|ann| ann.quality);
        cx.client
            .group_quality
            .store(quality.unwrap_or(0), Ordering::Relaxed);
        quality
    }

    /// One picture for the receiver: its media path opened or opened again where that is due,
    /// its codec chosen, and the picture sent unless it is held back.
    fn serve_frame(
        &mut self,
        cx: &Ctx<'a>,
        f: Arc<MediaFrame>,
        mut wn: Wants,
        set_mc: &mut dyn FnMut(Option<bool>),
    ) -> io::Result<()> {
        let client = cx.client;
        // A smaller size, of the few this output makes (judged on the source's own size, as
        // the encoder is chosen).
        let from = match self.coding.source {
            s if f.hx_video.is_some() && s != (0, 0) => s,
            _ => (f.width, f.height),
        };
        if let Some(asked) = wn.size
            && f.width > 0
            && fit_size(from, &wn) != from
        {
            wn.size = Some(cx.cache.sizes.given(asked));
        }
        self.keep_path(cx, &wn, true, set_mc)?;
        let (f, dropped_hx) = if std::mem::take(&mut self.late) {
            cx.frames.0.newest(f)
        } else if self.slow_read {
            let (f, passed) = cx.frames.0.newest_picture(f);
            client.passed_over(passed);
            (f, false)
        } else {
            (f, false)
        };
        // HX frames dropped for the newest: the stream starts again on a keyframe, which
        // the shared encoder is asked for (the next P-frame went out after
        // the gap, a broken picture until the encoder's own keyframe). (Also when it waits for
        // one already: that may be among those dropped.)
        if dropped_hx {
            self.hx_started = false;
            ask_keyframe(client);
        }
        // Compressed video for this receiver (§E.18.2), except on multicast and with
        // per-frame streams (§E.18.3). Chosen on frames with a picture.
        // A receiver on this machine that can take the ring gets its pictures from there,
        // never from an encoder: nothing is encoded for receivers on this machine alone
        // (§E.26). One that refused the ring is served as from afar.
        // (Only one the rings can serve: a smaller size or the proxy has rings of its own.)
        let smaller = fit_size(from, &wn) != from;
        let ring_candidate = cx.this_machine
            && !(smaller && small_over_connection(client, &wn, &f))
            && client.ext.lock_ok().has("machine")
            && !client.machine_refused.load(Ordering::Relaxed);
        choose_codec(
            cx,
            &wn,
            &f,
            &self.path,
            ring_candidate,
            &mut self.coding,
            &mut self.hx_started,
        );
        // A picture queued before the receiver moved to the shared encoder: its video comes
        // from there now, not as SpeedHQ in between. Only just after the move: later, a
        // picture comes from the encoder itself, as SpeedHQ while it can't encode (it
        // won't open, or fails), and must go out (they were all dropped: no picture).
        let before_move = self.coding.coded.is_some()
            && f.hx_video.is_none()
            && !f.planes.is_empty()
            && self.coding.since.elapsed() < Duration::from_millis(100);
        // An HX receiver starts on a keyframe (§7.1.3).
        let before_key = f
            .hx_video
            .as_ref()
            .is_some_and(|(_, key, _)| !self.hx_started && !key);
        if before_move || before_key {
            return Ok(());
        }
        if f.hx_video.is_some() {
            self.hx_started = true;
        }
        self.send_frame(cx, &f, wn)
    }

    /// This frame's quality: the rate control's, and lower if `adapt/1` says so.
    fn quality(&mut self, cx: &Ctx) -> u8 {
        // Quality follows this receiver (`adapt/1`, §E.16.1), with IDN receivers only.
        if let Some(a) = &mut self.adapt
            && cx.client.ext.lock_ok().has("stats")
        {
            a.update(cx.client);
        }
        let rc = &self.rc;
        let quality = self
            .adapt
            .as_ref()
            .map_or(rc.quality(), |a| rc.quality().min(a.shared()));
        cx.client.quality.store(quality, Ordering::Relaxed);
        quality
    }

    /// The picture made into messages for this receiver (or through this machine's rings),
    /// counted, and sent on its path.
    fn send_frame(&mut self, cx: &Ctx<'a>, f: &Arc<MediaFrame>, wn: Wants) -> io::Result<()> {
        let (cfg, client, cache) = (cx.cfg, cx.client, cx.cache);
        let t_enc = Instant::now();
        let quality = self.quality(cx);
        // Changed regions only on paths that deliver every frame sent, in order, or skip
        // it whole (§E.15.1); elsewhere the receiver starts again from a whole frame.
        let regions_ok = wn.regions
            && match &self.path {
                Some(Path::Inline | Path::Squic(_) | Path::Quic { .. } | Path::Tcp { .. }) => true,
                Some(Path::Link(_)) => !(cfg.frame_streams && wn.frames),
                _ => false,
            };
        if let Some(r) = self.regions.as_mut().filter(|_| !regions_ok) {
            r.sent = None;
        }
        // QUIC's driver skipped a picture this receiver was counted as having: the next is
        // whole, not an update against a picture it never got (§E.15.3).
        if let Some(Path::Quic { broken, .. }) = &self.path
            && broken.swap(false, Ordering::Relaxed)
            && let Some(r) = self.regions.as_mut()
        {
            r.sent = None;
        }
        let via_machine =
            through_rings(cx, &wn, f, &self.path, &mut self.rings, &mut self.regions)?;
        // (Not for a message on its own.)
        if via_machine.is_none() && !f.planes.is_empty() {
            client.ring_pictures.store(false, Ordering::Relaxed);
        }
        // A picture on the GPU only goes through the rings or not at all: nothing to
        // encode here.
        let mut wants = via_machine.clone().unwrap_or_else(|| wn.clone());
        self.for_gpu.look(f, &wn, cache);
        let whole = self.for_gpu.whole(regions_ok);
        let gpu_only_ok = gpu_choice(cx, f, &wn, whole, &self.coding, &via_machine);
        // (One whose samples were to be read from the GPU's memory and were taken back for a
        // newer picture first: passed over. On multicast the stream counts its own.)
        let multicast = matches!(self.path, Some(Path::Multicast));
        let passed = |wants: &Wants| wants.video && !multicast && f.planes.taken_back();
        if f.samples_missing() && !gpu_only_ok {
            if passed(&wants) {
                client.passed_over(1);
            }
            wants.video = false;
        }
        // A preview's one picture in N (`x_idn_every`): the others not scaled or encoded
        // for it (one IDN Remote preview of a 1080p30 screen was 13%
        // of a core in the capture, for a picture every 2 s). Not for a receiver of a
        // shared encoder: its encoder drops them before encoding (§E.18.3), and what
        // comes from there (SpeedHQ while it can't encode included) is all to go.
        if wants.video && !f.planes.is_empty() && self.coding.coded.is_none() {
            self.offered += 1;
            if let Some(n) = wn.every
                && !(self.offered - 1).is_multiple_of(u64::from(n))
            {
                wants.video = false;
            }
        }
        // On multicast the stream's one sender puts the picture on the wire (§6.4): nothing is
        // made for this receiver, which is credited with what the stream sent while it was
        // on it ([`look_at_group`](Self::look_at_group)).
        let msgs = if matches!(self.path, Some(Path::Multicast)) {
            Vec::new()
        } else {
            picture_messages_or_skip(
                f,
                &wants,
                quality,
                cache,
                self.regions.as_mut().filter(|_| regions_ok),
            )
        };
        // (Its samples were had by now, or waited for while another receiver's thread read them.)
        if !f.planes.is_empty() {
            self.slow_read = f.planes.is_later()
                && reads_slowly(
                    self.slow_read,
                    t_enc.elapsed(),
                    f.frame_rate,
                    f.planes.taken_back(),
                );
        }
        if msgs.is_empty() && passed(&wants) {
            client.passed_over(1);
        }
        // (Not one left out for a receiver of one in N: nothing was sent.)
        let pic_via_machine =
            via_machine.as_ref().is_some_and(|v| wn.video && !v.video) && !self.rings.left_out;
        count_sent(client, &msgs);
        // Health reporting (§E.5): per-picture accounting (one through the ring counts as
        // sent: §E.5's v_tx).
        let video_bytes: usize = msgs.iter().map(Vec::len).sum();
        let has_video = pic_via_machine || !msgs.is_empty();
        if has_video {
            // The encode time of pictures encoded for it: one through the ring was only
            // copied there, and isn't counted (the lab read its copy as an encode).
            self.health
                .picture((!pic_via_machine).then_some(t_enc), video_bytes);
        }
        if let (Some(mbps), true) = (cfg.target_mbps, has_video && !pic_via_machine) {
            let fps = f.frame_rate.0 as f64 / f.frame_rate.1.max(1) as f64;
            if f.hx_video.is_none() && fps > 0.0 {
                self.rc.update(video_bytes, mbps * 1e6 / 8.0 / fps);
            }
        }
        // (Under changed regions: whether this picture is whole or an update.)
        let regions_whole = self
            .regions
            .as_ref()
            .filter(|_| regions_ok)
            .and_then(|r| r.pending.as_ref())
            .map(|p| p.whole);
        let through = match &mut self.path {
            Some(path) => send_on_path(
                cx,
                path,
                f,
                msgs,
                regions_whole,
                &mut self.counters,
                &mut self.hx_started,
            )?,
            None => false,
        };
        if let Some(r) = &mut self.regions {
            r.commit(has_video && through);
        }
        Ok(())
    }
}

/// Whether a receiver reads its pictures slower than they come (`rate`: pictures a second, as a
/// fraction), by its last one, which took `took`. One that was `taken_back` before it was read
/// says nothing of that: as it `was`.
pub(super) fn reads_slowly(was: bool, took: Duration, rate: (u32, u32), taken_back: bool) -> bool {
    let (n, d) = (u64::from(rate.0), u64::from(rate.1));
    let slow = n > 0 && took > Duration::from_micros(1_000_000 * d / n);
    slow || (was && taken_back)
}

/// What the last picture says of encoding this receiver's SpeedHQ on the GPU. Kept over
/// frames without one, which say nothing of it: judged by those too, the answer went back and
/// forth and the application read pictures back in between.
#[derive(Debug, Clone, Copy)]
pub(super) struct ForGpu {
    /// The GPU's encoder takes it, at the receiver's size.
    takes: bool,
    /// It is there in 16 bits a sample: never sent as changed regions (§E.15.3).
    deep: bool,
}

/// Before the first picture: as an 8-bit one the GPU takes.
impl Default for ForGpu {
    fn default() -> Self {
        ForGpu {
            takes: true,
            deep: false,
        }
    }
}

impl ForGpu {
    /// Looks at `f`, if it has a picture.
    #[cfg_attr(not(feature = "gpu"), allow(unused_variables))]
    pub(super) fn look(&mut self, f: &MediaFrame, wn: &Wants, cache: &EncodeCache) {
        if f.planes.is_empty() {
            return;
        }
        // (A proxy or a smaller size too, where the GPU shrinks the picture first.)
        #[cfg(feature = "gpu")]
        let takes = frames::gpu_size_ok(f, wn, &cache.gpu);
        #[cfg(not(feature = "gpu"))]
        let takes = !wn.low && wn.size.is_none();
        *self = ForGpu {
            takes,
            deep: frames::sixteen_on_gpu(f),
        };
    }

    /// Whether the GPU encodes it whole for a receiver that takes changed regions or not
    /// (`regions_ok`): regions are made from samples, of 8-bit pictures only.
    pub(super) fn whole(self, regions_ok: bool) -> bool {
        self.takes && (self.deep || !regions_ok)
    }
}

/// Whether this receiver's SpeedHQ comes from the GPU (told to the output through
/// `gpu_shq`), and so whether a picture only on the GPU can be encoded for it. `whole`: by
/// the pictures ([`ForGpu::whole`]).
#[cfg_attr(not(feature = "gpu"), allow(unused_variables))]
fn gpu_choice(
    cx: &Ctx,
    f: &Arc<MediaFrame>,
    wn: &Wants,
    whole: bool,
    coding: &Coding,
    via_machine: &Option<Wants>,
) -> bool {
    // This receiver's SpeedHQ from the GPU (the whole picture, new format, no regions):
    // then a picture only there is encoded there.
    // (Not one taking its pictures through the picture ring: it reads samples there.
    // Counted so, a switcher recording on the GPU stopped reading its program back
    // and such a receiver got pictures without samples.)
    let gpu_shq = wn.video
        && crate::node::video::shq_on_gpu_allowed()
        && whole
        && wn.new_format
        && coding.coded.is_none()
        && via_machine.as_ref().is_none_or(|w| w.video);
    cx.client.gpu_shq.store(gpu_shq, Ordering::Relaxed);
    #[cfg(feature = "gpu")]
    let gpu_only_ok = gpu_shq && f.gpu.is_some() && !f.interlaced;
    #[cfg(not(feature = "gpu"))]
    let gpu_only_ok = false;
    gpu_only_ok
}

/// The receiver's totals: a picture's messages sent, and their bytes. (Its sound's are counted
/// where it is sent.)
fn count_sent(client: &ClientShared, msgs: &[Vec<u8>]) {
    let t = &client.totals;
    let bytes: usize = msgs.iter().map(Vec::len).sum();
    t.video_frames
        .fetch_add(msgs.len() as u64, Ordering::Relaxed);
    t.video_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
}

/// The receiver's totals on multicast: its share of what the stream sent (§6.4), counted
/// for each receiver on it as for each receiver of its own (§8.3.6.1).
fn count_group_share(client: &ClientShared, s: &GroupShare) {
    let t = &client.totals;
    t.video_frames
        .fetch_add(s.video_messages, Ordering::Relaxed);
    t.video_bytes.fetch_add(s.video_bytes, Ordering::Relaxed);
    t.audio_frames
        .fetch_add(s.audio_messages, Ordering::Relaxed);
    t.audio_bytes.fetch_add(s.audio_bytes, Ordering::Relaxed);
}

/// The `ndi_version` both sides send at once (§1.4), with the IDN announcement (§E.2): with
/// a site key, the plain-text start that decides on encryption first (§E.8.3); the link's
/// announcement on TCP sessions too, so that receivers can move to it (§E.11.3); and the
/// extensions this output takes part in.
fn announcement(cfg: &SenderConfig, cache: &EncodeCache, on_link: bool) -> String {
    let version = match &cfg.secure {
        Some(sc) => sc.version(true),
        None => crate::ext::ndi_version_with(true, None),
    };
    // Announced on TCP sessions too, so that receivers can move to the link (§E.11.3).
    let version = if cfg.link.is_some() {
        crate::link::announce(&version)
    } else {
        version
    };
    // Every sender answers clock pings and agrees sync groups' delays (§E.14).
    let version = crate::link::announce_token(&version, crate::sync::TOKEN);
    // Only where the program handles the requests (§E.29).
    let version = if cfg.identify {
        crate::link::announce_token(&version, crate::ext::IDENTIFY)
    } else {
        version
    };
    let version = if cfg.link.is_some() && cfg.frame_streams {
        crate::link::announce_token(&version, crate::link::FRAMES_TOKEN)
    } else {
        version
    };
    let version = if cfg.regions {
        crate::link::announce_token(&version, crate::regions::TOKEN)
    } else {
        version
    };
    let mc_encrypting = cfg.multicast && cfg.mc.mode == crate::mcast::Mode::Encrypted;
    let version = if mc_encrypting && on_link {
        crate::link::announce_token(&version, crate::mcast::TOKEN)
    } else {
        version
    };
    // The codecs this output encodes (§E.18.2).

    match cache.codec.get() {
        Some(hub) => {
            let v = crate::link::announce_token(&version, crate::codec::TOKEN);
            match v.strip_suffix("/>") {
                Some(head) => format!(
                    r#"{head} x_idn_codecs="{}"/>"#,
                    crate::codec::names(&hub.offered)
                ),
                None => v,
            }
        }
        None => version,
    }
}

/// What every stage of a session's frame loop reads: the output's settings, the receiver's
/// shared state, the output's encodes, the control connection, and the session's facts.
#[derive(Clone, Copy)]
struct Ctx<'a> {
    cfg: &'a SenderConfig,
    client: &'a Arc<ClientShared>,
    cache: &'a EncodeCache,
    w: &'a Arc<Mutex<TcpStream>>,
    peer: SocketAddr,
    /// The output's pictures for this receiver.
    frames: &'a FrameRx,
    /// Its sound's side: given the sound's half of each path.
    side: &'a SoundMember,
    link_conn: &'a Option<crate::link::LinkConn>,
    multicast_announcement: &'a Option<Arc<McOffer>>,
    session_creds: &'a Option<crate::secure::Creds>,
    /// The receiver's keyframe requests, counted by the reader.
    keyframe_requests: &'a std::sync::atomic::AtomicUsize,
    /// Encrypted (inside TLS, or on the link).
    secure: bool,
    /// The receiver is on this machine (§E.26).
    this_machine: bool,
    /// This session in the sync groups' registry (§E.14.4); the reader holds it too.
    sync_member: &'a Arc<SyncMember>,
    /// The receiving device, for slowing file transfers with it (§E.12.5).
    trouble_fp: &'a Option<String>,
}

#[cfg(test)]
mod tests;
