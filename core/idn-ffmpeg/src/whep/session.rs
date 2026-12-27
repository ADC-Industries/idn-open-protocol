//! A viewer's (or listener's) session: its place among the others, its offer answered, and
//! its WebRTC connection until it ends.

use super::feed::feed_for;
use super::udp::{sdp_pwd, sdp_ufrag, shared_udp};
use super::*;
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use str0m::change::SdpOffer;
use str0m::format::Codec as RtcCodec;
use str0m::media::{MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{
    Candidate, Event, IceConnectionState, Input as RtcInput, Output as RtcOutput, Rtc, RtcConfig,
};

/// The longest a session sleeps with nothing to send and nothing come in before it looks
/// whether it was ended (from its page, or its source let go).
const SESSION_LOOK: Duration = Duration::from_millis(100);
/// The least time between two playback reports taken for one session (a page sends one
/// every 5 s): each is a line in the log.
pub(super) const REPORT_EVERY: Duration = Duration::from_secs(4);

/// A viewer for `source`: the SDP answer, its session running on a thread.
pub(super) fn start_session(
    st: &Arc<State>,
    source: &str,
    offer: &str,
    peer: IpAddr,
) -> io::Result<(String, String)> {
    // Each viewer is a thread, each source watched a receiver and an encoder: only so
    // many, whoever asks (without a password, anyone on the network).
    let listening = !st.cfg.listen.is_empty();
    // Unguessable: the id is all it takes to end a viewer's session.
    let id = idn_open_protocol::random::token_hex(16);
    let stop = Arc::new(AtomicBool::new(false));
    let Some(connected) = take_place(&st.sessions, st.cfg.places(), &id, &stop, peer) else {
        return Err(io::Error::other(if listening {
            "too many listeners"
        } else {
            "too many viewers"
        }));
    };
    // Given back if the session doesn't start.
    let mut place = Place {
        st,
        id: Some(id.clone()),
    };
    {
        let feeds = st.feeds.lock_ok();
        let live = feeds
            .values()
            .filter(|f| !f.stop.load(Ordering::Relaxed))
            .count();
        if !feeds.contains_key(source) && live >= MAX_FEEDS {
            return Err(io::Error::other("too many sources watched at once"));
        }
    }
    let offer =
        SdpOffer::from_sdp_string(offer).map_err(|e| io::Error::other(format!("offer: {e}")))?;
    let mut rtc = RtcConfig::new()
        .set_ice_lite(true)
        .clear_codecs()
        .enable_h264(!listening)
        .enable_opus(true, false)
        .build(Instant::now());
    let mut ip = idn_common::net::local_addr_towards(peer)
        .ok_or_else(|| io::Error::other("no address of this machine's toward the viewer"))?;
    if ip.is_loopback() {
        // Firefox won't use 127.0.0.1 for WebRTC: the machine's own address instead.
        ip = idn_common::net::outgoing_ip().unwrap_or(ip);
    }
    // One of IDN's media ports (a firewall rule names the range; the system's pick was
    // outside it, and phones got the page but no sound or picture), the same one
    // for every session ([`SharedUdp`]).
    let udp = shared_udp(&st.udp, &st.stop, ip)?;
    let local = udp.socket.local_addr()?;
    rtc.add_local_candidate(
        Candidate::host(local, "udp").map_err(|e| io::Error::other(e.to_string()))?,
    );
    let answer = rtc
        .sdp_api()
        .accept_offer(offer)
        .map_err(|e| io::Error::other(format!("offer: {e}")))?
        .to_sdp_string();
    let ufrag = sdp_ufrag(&answer)
        .ok_or_else(|| io::Error::other("an answer without its ICE ufrag"))?
        .to_owned();
    // The viewer's STUN requests are signed with it (checked before they route).
    let pwd =
        sdp_pwd(&answer).ok_or_else(|| io::Error::other("an answer without its ICE password"))?;
    // One queue for the session: its source's packets, and (from the shared socket's
    // reader) what the viewer sends.
    let (tx, rx) = sync_channel::<Wake>(256);
    if !udp.routes.lock_ok().add(&ufrag, pwd, tx.clone()) {
        return Err(io::Error::other("a session with the same ICE ufrag runs"));
    }
    // Off the shared socket when the session ends, however it ends.
    let on_socket = OnSocket { udp, ufrag };
    let feed = feed_for(st, source, tx, peer)?;
    feed.keyframe.store(true, Ordering::Relaxed);
    let (st2, id2, name) = (st.clone(), id.clone(), source.to_owned());
    std::thread::Builder::new()
        .name("idn-whep".into())
        .spawn(move || {
            log(&format!("{peer} watching {name}"));
            let why = match run_session(rtc, &on_socket.udp, local, rx, &feed, &stop, &connected) {
                Ok(()) => "left".to_owned(),
                Err(e) => e.to_string(),
            };
            log(&format!("{peer} stopped watching {name}: {why}"));
            st2.sessions.lock_ok().remove(&id2);
            // A listener whose connection was lost (not ended from its page, not the
            // source let go): dropped (§N.41).
            if listening && !stop.load(Ordering::Relaxed) && !feed.stop.load(Ordering::Relaxed) {
                let channel = st2
                    .cfg
                    .listen
                    .iter()
                    .find(|c| c.source == name)
                    .map_or_else(|| name.clone(), |c| c.name.clone());
                let mut d = st2.drops.lock_ok();
                d.seq += 1;
                let s = d.seq;
                *d.per_channel.entry(channel.clone()).or_default() += 1;
                d.recent.push_back((
                    s,
                    ListenerDrop {
                        channel,
                        peer,
                        why: if why == "left" {
                            "disconnected".into()
                        } else {
                            why
                        },
                    },
                ));
                while d.recent.len() > 200 {
                    d.recent.pop_front();
                }
            }
        })?;
    place.id = None;
    Ok((id, answer))
}

/// Whether a playback report from `peer` is taken at `now`, and counted: one of its
/// sessions hasn't had one for [`REPORT_EVERY`]. `None`: no session of its runs.
pub(super) fn may_report(
    sessions: &mut HashMap<String, Session>,
    peer: IpAddr,
    now: Instant,
) -> Option<bool> {
    let mut any = None;
    for s in sessions
        .values_mut()
        .filter(|s| s.peer == peer && !s.stop.load(Ordering::Relaxed))
    {
        if s.reported
            .is_none_or(|t| now.saturating_duration_since(t) >= REPORT_EVERY)
        {
            s.reported = Some(now);
            return Some(true);
        }
        any = Some(false);
    }
    any
}

/// A session's place (`id`, ended by `stop`, asked for by `peer`) taken among `sessions` if
/// one of `places` is free (this machine's own count among all only: a proxy here brings
/// everyone's): the flag to set once it is connected. Counted and taken under one lock, so offers that come together
/// can't all pass the count (counted, then added later under another).
pub(super) fn take_place(
    sessions: &Mutex<HashMap<String, Session>>,
    places: Places,
    id: &str,
    stop: &Arc<AtomicBool>,
    peer: IpAddr,
) -> Option<Arc<AtomicBool>> {
    let mut s = sessions.lock_ok();
    if s.len() >= places.all {
        return None;
    }
    if !peer.to_canonical().is_loopback() {
        let key = address_key(peer);
        let (mut its, mut unconnected) = (0, 0);
        for x in s.values().filter(|x| address_key(x.peer) == key) {
            its += 1;
            unconnected += usize::from(!x.connected.load(Ordering::Relaxed));
        }
        if its >= places.each || unconnected >= places.unconnected {
            return None;
        }
    }
    let connected = Arc::new(AtomicBool::new(false));
    let session = Session {
        stop: stop.clone(),
        peer,
        connected: connected.clone(),
        reported: None,
    };
    s.insert(id.to_owned(), session);
    Some(connected)
}

/// A session's place taken ([`take_place`]), given back when dropped unless the session
/// started (`id` taken out).
struct Place<'a> {
    st: &'a Arc<State>,
    id: Option<String>,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        if let Some(id) = &self.id {
            self.st.sessions.lock_ok().remove(id);
        }
    }
}

/// A session's place on the shared socket, given up when dropped: however the session
/// ends (a panic too), nothing more goes to it.
struct OnSocket {
    udp: Arc<SharedUdp>,
    ufrag: String,
}

impl Drop for OnSocket {
    fn drop(&mut self) {
        self.udp.routes.lock_ok().remove(&self.ufrag);
    }
}

/// One viewer's (or listener's) WebRTC session, until it ends, its source is let go or
/// the browser goes. It sleeps until something wakes it: a packet of its source to send
/// (sent at once), a datagram from the viewer (from the shared socket's reader,
/// [`read_shared`]), or str0m's next timeout; and at least every [`SESSION_LOOK`], to see
/// whether it was ended. It sends from `udp`, whose address on this side is `local`, and
/// sets `is_connected` once the browser is.
fn run_session(
    mut rtc: Rtc,
    udp: &SharedUdp,
    local: SocketAddr,
    rx: Receiver<Wake>,
    feed: &Feed,
    stop: &AtomicBool,
    is_connected: &AtomicBool,
) -> io::Result<()> {
    let e = |x: str0m::RtcError| io::Error::other(x.to_string());
    type Track = Option<(Mid, str0m::format::PayloadParams)>;
    let (mut video, mut audio): (Track, Track) = (None, None);
    let mut mids: Vec<(Mid, MediaKind)> = Vec::new();
    let mut connected = false;
    let started = Instant::now();
    while !stop.load(Ordering::Relaxed) && !feed.stop.load(Ordering::Relaxed) {
        let timeout = match rtc.poll_output().map_err(e)? {
            RtcOutput::Timeout(t) => t,
            RtcOutput::Transmit(t) => {
                let _ = udp.socket.send_to(&t.contents, t.destination);
                continue;
            }
            RtcOutput::Event(ev) => {
                match ev {
                    Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                        return Ok(());
                    }
                    Event::Connected => {
                        connected = true;
                        is_connected.store(true, Ordering::Relaxed);
                    }
                    Event::MediaAdded(m) => mids.push((m.mid, m.kind)),
                    Event::KeyframeRequest(_) => feed.keyframe.store(true, Ordering::Relaxed),
                    _ => {}
                }
                continue;
            }
        };
        if !connected && started.elapsed() > Duration::from_secs(20) {
            return Err(io::Error::other(
                "the browser never connected (a firewall on UDP?)",
            ));
        }
        // The payload types once the media are known.
        for (mid, kind) in mids.drain(..) {
            let Some(w) = rtc.writer(mid) else { continue };
            let pick = |want: RtcCodec| {
                let mut ps: Vec<_> = w
                    .payload_params()
                    .filter(|p| p.spec().codec == want)
                    .cloned()
                    .collect();
                // H.264: packetization mode 1, the High profile first (the GPU's), then any.
                ps.sort_by_key(|p| {
                    let f = p.spec().format;
                    (
                        f.packetization_mode != Some(1),
                        f.profile_level_id.map(|x| x >> 16) != Some(0x64),
                    )
                });
                ps.into_iter().next()
            };
            match kind {
                MediaKind::Video => video = pick(RtcCodec::H264).map(|p| (mid, p)),
                MediaKind::Audio => audio = pick(RtcCodec::Opus).map(|p| (mid, p)),
            }
        }
        let wait = timeout
            .saturating_duration_since(Instant::now())
            .min(SESSION_LOOK);
        if wait.is_zero() {
            rtc.handle_input(RtcInput::Timeout(Instant::now()))
                .map_err(e)?;
            continue;
        }
        // Asleep until a packet to send, a datagram from the viewer, or the timeout.
        match rx.recv_timeout(wait) {
            // Media from the feed (dropped until the browser is connected).
            Ok(Wake::Media(m)) => {
                if !connected {
                    continue;
                }
                let (target, data, t, wall) = match &m {
                    Media::Video { data, t, wall } => (&video, data, *t, *wall),
                    Media::Audio { data, t, wall } => (&audio, data, *t, *wall),
                };
                if data.is_empty() {
                    continue;
                }
                if let Some((mid, p)) = target
                    && let Some(w) = rtc.writer(*mid)
                {
                    let _ = w.write(p.pt(), wall, t, data.clone());
                }
            }
            Ok(Wake::Datagram { source, data }) => {
                let Ok(contents) = data[..].try_into() else {
                    continue;
                };
                rtc.handle_input(RtcInput::Receive(
                    Instant::now(),
                    Receive {
                        proto: Protocol::Udp,
                        source,
                        destination: local,
                        contents,
                    },
                ))
                .map_err(e)?;
            }
            Ok(Wake::Failed(x)) => return Err(x),
            Err(RecvTimeoutError::Timeout) => {
                rtc.handle_input(RtcInput::Timeout(Instant::now()))
                    .map_err(e)?;
            }
            // (Not while it is on the shared socket, whose routes hold a sender.)
            Err(RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the session's socket reader ended"));
            }
        }
    }
    Ok(())
}
