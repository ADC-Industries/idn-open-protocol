//! One receiver's session: its control connection, the paths its media take (QUIC,
//! UDP, TCP, multicast, the link), and what is sent each frame.

use super::*;

mod reader;
use reader::Reader;

mod paths;
mod stages;
pub(super) use paths::*;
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
    pub(super) mc_demand: Arc<Mutex<(usize, usize)>>,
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
    let cx = Ctx {
        cfg: &cfg,
        client,
        cache,
        w: &w,
        peer,
        frames: &frames,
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

/// The frame loop: each frame of the output to this receiver, on the path and in the form
/// it asked for, until the output stops, the receiver leaves or trust moves on.
fn frame_loop<'a>(
    cx: &Ctx<'a>,
    fl: &mut FrameLoop<'a>,
    heard: &Heard,
    stop: &AtomicBool,
    receiver_ca: &Option<String>,
    mut upgrade_check: Instant,
    set_mc: &mut dyn FnMut(Option<bool>),
) -> io::Result<()> {
    // Sound bundled to 5 ms for a receiver this machine reaches over Wi-Fi or a tunnel (or
    // that asks, `x_idn_audio_ms`); each block as it comes otherwise.
    let slow_path = !cx.this_machine
        && matches!(
            idn_common::net::path_to(cx.peer.ip()),
            idn_common::net::Path::Wireless | idn_common::net::Path::Tunnel
        );
    let mut incoming = Incoming {
        bundle: super::bundle::Bundle::default(),
        ready: Default::default(),
        slow_path,
        sound: VecDeque::new(),
    };
    let mut alone = super::alone::SoundAlone::new();
    while !stop.load(Ordering::Relaxed) && !heard.closed.load(Ordering::Relaxed) {
        fl.send_group_keys(cx)?;
        if upgrade_check.elapsed() >= Duration::from_secs(1) {
            upgrade_check = Instant::now();
            if trust_moved_on(cx, receiver_ca) {
                return Ok(());
            }
        }
        let on_rings = takes_rings(cx, fl);
        let f = match incoming.next(cx, heard, on_rings) {
            Next::Frame(f) => f,
            Next::Again => continue,
            Next::Ended => return Ok(()),
        };
        let Some(wn) = wants_now(cx, heard) else {
            continue;
        };
        // (Real-time while this receiver gets sound alone; a picture is encoded here.)
        alone.frame(wn.video && has_picture(&f));
        fl.serve_frame(cx, f, wn, set_mc)?;
    }
    if let Some(Path::Quic { stop, .. }) = &fl.path {
        stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Whether `f` has a picture, in any form.
fn has_picture(f: &MediaFrame) -> bool {
    f.width > 0 || !f.planes.is_empty() || f.hx_video.is_some()
}

/// The frames coming from the output for this receiver: sound joined into bigger packets
/// for a slow path, and the frames ready to go.
struct Incoming {
    bundle: super::bundle::Bundle,
    ready: std::collections::VecDeque<Arc<MediaFrame>>,
    slow_path: bool,
    /// The sound blocks last taken ([`sound_sent_before`]).
    sound: VecDeque<std::sync::Weak<MediaFrame>>,
}

/// Whether `f` is a sound block taken already (the same block, not a copy), remembering
/// it if not: a shared encoder a receiver just joined passes on the blocks waiting in its
/// input, which came to the receiver straight too (heard twice, older
/// after newer).
pub(super) fn sound_sent_before(
    sent: &mut VecDeque<std::sync::Weak<MediaFrame>>,
    f: &Arc<MediaFrame>,
) -> bool {
    if !(f.planes.is_empty() && f.hx_video.is_none() && !f.audio.is_empty()) {
        return false;
    }
    if sent
        .iter()
        .any(|s| std::ptr::eq(s.as_ptr(), Arc::as_ptr(f)))
    {
        return true;
    }
    // (A block everyone let go of can't come again: only those still waiting somewhere
    // are kept, as many as a queue may hold.)
    sent.retain(|s| s.strong_count() > 0);
    if sent.len() >= FrameQueue::SOUND_BLOCKS {
        sent.pop_front();
    }
    sent.push_back(Arc::downgrade(f));
    false
}

/// The next step of the frame loop.
enum Next {
    Frame(Arc<MediaFrame>),
    /// Nothing to send yet: round the loop again.
    Again,
    /// The session ends.
    Ended,
}

/// Whether this receiver's sound goes unjoined for this machine's rings (§E.26): one that
/// can take them (on this machine, `machine/1`, not refused, off multicast), as
/// [`rings_unjoined`] decides it.
fn takes_rings(cx: &Ctx, fl: &mut FrameLoop) -> bool {
    let client = cx.client;
    let candidate = cx.this_machine
        && !matches!(fl.path, Some(Path::Multicast))
        && client.ext.lock_ok().has("machine")
        && !client.machine_refused.load(Ordering::Relaxed);
    let offered = fl.rings.offered.is_some();
    let answered = client.machine_ok.lock_ok().is_some();
    rings_unjoined(candidate, offered, answered, &mut fl.rings.waiting)
}

/// How long a receiver that can take this machine's rings has to answer their offer
/// (§E.26) before its sound is joined as it asked. Ours answer as soon as they read it;
/// this covers one that never does.
pub(super) const RINGS_ANSWER_WAIT: Duration = Duration::from_secs(2);

/// Whether a receiver's sound goes unjoined for this machine's rings (§E.26): while it can
/// take them (`candidate`), until they are `offered` and it answered, and on them once it
/// said yes (`answered`; a no makes it no candidate). The rings are offered with the first
/// block they number, and a joined block isn't one: joined from the start, a sound-only
/// output's blocks never reached them and they were never offered.
/// `waiting`: since when an offer is unanswered; past [`RINGS_ANSWER_WAIT`] its sound is
/// joined as asked (unjoined again if it says yes later).
pub(super) fn rings_unjoined(
    candidate: bool,
    offered: bool,
    answered: bool,
    waiting: &mut Option<Instant>,
) -> bool {
    if !candidate {
        *waiting = None;
        return false;
    }
    if answered || !offered {
        return true;
    }
    waiting.get_or_insert_with(Instant::now).elapsed() < RINGS_ANSWER_WAIT
}

/// The least a packet of sound to this receiver holds, ms (0: each block as it comes):
/// what it asked (`x_idn_audio_ms`), at least `SLOW_PATH_MS` on a slow path. 0 while its
/// sound goes unjoined for this machine's rings ([`rings_unjoined`]): a joined block isn't
/// one the rings numbered, so it counted as there already and was lost.
pub(super) fn bundle_ms(asked: u32, slow_path: bool, on_rings: bool) -> u32 {
    if on_rings {
        0
    } else if slow_path {
        asked.max(super::bundle::SLOW_PATH_MS)
    } else {
        asked
    }
}

impl Incoming {
    fn next(&mut self, cx: &Ctx, heard: &Heard, on_rings: bool) -> Next {
        if let Some(f) = self.ready.pop_front() {
            return Next::Frame(f);
        }
        let wait = self.bundle.wait().unwrap_or(Duration::from_millis(200));
        let Some(f) = cx.frames.0.recv_timeout(wait) else {
            // Nothing for a while: sound held for joining goes now.
            if let Some(f) = self.bundle.flush() {
                self.ready.push_back(f);
                return Next::Again;
            }
            // Its encoder stopped (closed from that side): ended, so the receiver
            // connects again to a new one.
            if cx.frames.0.is_closed() {
                crate::log::log(&format!(
                    "receiver {}: its compressed video stopped; ending the session",
                    cx.peer
                ));
                return Next::Ended;
            }
            return Next::Again;
        };
        if sound_sent_before(&mut self.sound, &f) {
            return Next::Again;
        }
        let asked = heard
            .wants
            .lock_ok()
            .as_ref()
            .and_then(|w| w.audio_ms)
            .unwrap_or(0);
        let min_ms = bundle_ms(asked, self.slow_path, on_rings);
        self.ready.extend(self.bundle.take(f, min_ms));
        match self.ready.pop_front() {
            Some(f) => Next::Frame(f),
            None => Next::Again,
        }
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
    current: Option<Wants>,
    path: Option<Path>,
    regions: Option<Regions>,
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
                offered: None,
                switched: (0, false, false),
                waiting: None,
                sound_sent: None,
            },
            offered: 0,
            hx_started: false,
            current: None,
            path: None,
            regions,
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

    /// One frame for the receiver: its media path opened again when the transports it asked
    /// for changed, its codec chosen, and the frame sent unless it is held back.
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
        let changed = self.current.as_ref().is_none_or(|c| {
            c.quic != wn.quic
                || c.udp != wn.udp
                || c.tcp != wn.tcp
                || c.multicast != wn.multicast
                || c.squic != wn.squic
        });
        if matches!(self.path, Some(Path::Multicast))
            && self.current.as_ref().is_some_and(|c| c.low != wn.low)
        {
            set_mc(Some(wn.low));
        }
        let (f, dropped_hx) = if changed {
            open_media(
                cx,
                &wn,
                f,
                &mut self.path,
                &mut self.mc_member,
                &mut self.mc_keys_sent,
                &mut *set_mc,
            )?
        } else {
            (f, false)
        };
        // HX frames dropped for the newest: the stream starts again on a keyframe, which
        // the shared encoder is asked for (the next P-frame went out after
        // the gap, a broken picture until the encoder's own keyframe).
        if dropped_hx && self.hx_started {
            self.hx_started = false;
            if let Some(slot) = client.slot.lock_ok().as_ref() {
                slot.keyframe.store(true, Ordering::Relaxed);
            }
        }
        self.current = Some(wn.clone());
        client.video.store(wn.video, Ordering::Relaxed);
        // Compressed video for this receiver (§E.18.2), except on multicast and with
        // per-frame streams (§E.18.3). Chosen on frames with a picture: the sound an
        // encoder passes on while it starts comes in a frame of 0 × 0, under the large
        // picture of the automatic choice, which dropped the encoder, took it again on the
        // next picture, and so on every picture (a 4K file at 3–9 pictures a second,
        // "receiver …: h264 video" logged each time).
        // A receiver on this machine that can take the ring gets its pictures from there,
        // never from an encoder: nothing is encoded for receivers on this machine alone
        // (§E.26). One that refused the ring is served as from afar.
        // (Only one the ring can serve: the full picture, not a smaller size or the proxy.)
        let ring_candidate = cx.this_machine
            && !wn.low
            && wn.size.is_none()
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
        // AAC only to a receiver getting compressed video (§E.19.2).
        wn.aac &= self.coding.coded.is_some();
        // An HX receiver starts on a keyframe (§7.1.3).
        let before_key = f
            .hx_video
            .as_ref()
            .is_some_and(|(_, key, _)| !self.hx_started && !key);
        if before_move || before_key {
            // The picture is held back, not its sound: it goes alone, as the frame queue
            // keeps it for a picture it drops (the whole frame went, and with it the sound
            // of every picture until the keyframe).
            return match audio_part(&f) {
                Some(sound) => {
                    cx.cache.machine.number_like(&f, &sound);
                    self.send_frame(cx, &sound, wn)
                }
                None => Ok(()),
            };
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
            .map_or(rc.quality(), |a| rc.quality().min(a.quality()));
        cx.client.quality.store(quality, Ordering::Relaxed);
        quality
    }

    /// The frame made into messages for this receiver (or through this machine's rings),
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
        // (Pictures only: sound comes in frames of its own.)
        if via_machine.is_none() && !f.planes.is_empty() {
            client.ring_pictures.store(false, Ordering::Relaxed);
        }
        // A picture on the GPU only goes through the rings or not at all: nothing to
        // encode here.
        let mut wants = via_machine.clone().unwrap_or_else(|| wn.clone());
        let gpu_only_ok = gpu_choice(cx, f, &wn, regions_ok, &self.coding, &via_machine);
        if f.samples_missing() && !gpu_only_ok {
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
        // On multicast the stream's one sender puts the frame on the wire (§6.4): nothing is
        // made for this receiver, which is credited with what the stream sent while it was
        // on it (a message was made for it, thrown away, and counted, and
        // drove its rate control).
        let multicast = matches!(self.path, Some(Path::Multicast));
        let msgs = if multicast {
            Vec::new()
        } else {
            media_frames_or_skip(
                f,
                &wants,
                quality,
                cache,
                self.regions.as_mut().filter(|_| regions_ok),
            )
        };
        let share = match cx.multicast_announcement.as_ref().filter(|_| multicast) {
            Some(ann) => Some(group_share(&ann.sent, &mut self.counters.mc_seen, &wn)),
            None => {
                self.counters.mc_seen = None;
                None
            }
        };
        // On the stream: the quality its pictures are encoded at (the stream's, not this
        // receiver's own `quality`, which it doesn't follow), told apart in the status and
        // the report.
        let group_quality = cx
            .multicast_announcement
            .as_ref()
            .filter(|_| multicast)
            .map(|ann| ann.quality);
        client
            .group_quality
            .store(group_quality.unwrap_or(0), Ordering::Relaxed);
        let pic_via_machine = via_machine.as_ref().is_some_and(|v| wn.video && !v.video);
        let mut video_sent = pic_via_machine || msgs.iter().any(|(v, _)| *v);
        count_sent(client, &msgs);
        if let Some(s) = &share {
            count_group_share(client, s);
            // (Encoded by the stream, not for it; not for its rate control either: the
            // stream is at the output's quality.)
            self.health.group_pictures(s.pictures, s.video_bytes);
        }
        // Health reporting (§E.5): per-frame accounting, a report about once a second.
        // Audio sent on its own isn't a video frame and doesn't count.
        let video_bytes: usize = msgs.iter().filter(|(v, _)| *v).map(|(_, m)| m.len()).sum();
        // (A picture through the ring counts as sent: §E.5's v_tx.)
        let has_video = pic_via_machine || msgs.iter().any(|(v, _)| *v);
        if has_video {
            // The encode time of pictures encoded for it: one through the ring was only
            // copied there, and isn't counted (the lab read its copy as an encode).
            self.health
                .picture((!pic_via_machine).then_some(t_enc), video_bytes);
        }
        self.health.report(cx, quality, group_quality);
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
        if msgs.iter().any(|(video, _)| !video) {
            // (A time left to the library names no block.)
            self.rings.sound_sent =
                Some(f.timecode).filter(|&t| t != crate::frame::TIMECODE_SYNTHESIZE);
        }
        video_sent &= send_on_path(
            cx,
            self.path.as_mut().unwrap(),
            f,
            msgs,
            has_video,
            regions_whole,
            &mut self.counters,
            &mut self.hx_started,
        )?;
        if let Some(r) = &mut self.regions {
            r.commit(video_sent);
        }
        Ok(())
    }
}

/// Whether this receiver's SpeedHQ comes from the GPU (told to the output through
/// `gpu_shq`), and so whether a picture only on the GPU can be encoded for it.
#[cfg_attr(not(feature = "gpu"), allow(unused_variables))]
fn gpu_choice(
    cx: &Ctx,
    f: &Arc<MediaFrame>,
    wn: &Wants,
    regions_ok: bool,
    coding: &Coding,
    via_machine: &Option<Wants>,
) -> bool {
    // This receiver's SpeedHQ from the GPU (the whole picture, new format, no regions):
    // then a picture only there is encoded there.
    // (Not one taking its pictures through the picture ring: it reads samples there.
    // Counted so, a switcher recording on the GPU stopped reading its program back
    // and such a receiver got pictures without samples.)
    // (A proxy or a smaller size too, where the GPU shrinks the picture first.)
    #[cfg(feature = "gpu")]
    let size_ok = frames::gpu_size_ok(f, wn);
    #[cfg(not(feature = "gpu"))]
    let size_ok = !wn.low && wn.size.is_none();
    let gpu_shq = wn.video
        && crate::node::video::shq_on_gpu_allowed()
        && size_ok
        && wn.new_format
        && !regions_ok
        && coding.coded.is_none()
        && via_machine.as_ref().is_none_or(|w| w.video);
    cx.client.gpu_shq.store(gpu_shq, Ordering::Relaxed);
    #[cfg(feature = "gpu")]
    let gpu_only_ok = gpu_shq && f.gpu.is_some() && !f.interlaced;
    #[cfg(not(feature = "gpu"))]
    let gpu_only_ok = false;
    gpu_only_ok
}

/// The receiver's totals: frames and bytes of video and of sound sent.
fn count_sent(client: &ClientShared, msgs: &[(bool, Vec<u8>)]) {
    for (is_video, m) in msgs {
        let t = &client.totals;
        let (n, b) = if *is_video {
            (&t.video_frames, &t.video_bytes)
        } else {
            (&t.audio_frames, &t.audio_bytes)
        };
        n.fetch_add(1, Ordering::Relaxed);
        b.fetch_add(m.len() as u64, Ordering::Relaxed);
    }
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
    frames: &'a FrameRx,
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
