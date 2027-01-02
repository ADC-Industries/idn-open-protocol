//! Opening a receiver's transports (§6): QUIC, UDP, multi-TCP, multicast; and a routing
//! source's session (§1.8).

use super::*;
use crate::carrier::{Kind, pictures_limit};

/// Chooses the transport the way NDI 6.3 senders do (§6.1): QUIC, then multi-TCP (with
/// UDP also offered), then UDP unicast, else the control connection. A transport that
/// can't be opened (QUIC or UDP blocked by a firewall, say) is skipped: media on the
/// control connection always works, NDI receivers accept it whatever they offered
/// (§1.6). Gives the pictures' half of the path and the sound's.
pub(in crate::sender) fn open_path(
    ip: IpAddr,
    w: &Wants,
    client: &Arc<ClientShared>,
) -> io::Result<(Path, SoundWay)> {
    let skip = |what: &str, e: io::Error| {
        crate::log::log(&format!(
            "receiver {ip}: {what} unavailable ({e}); trying the next transport"
        ));
    };
    // A receiver QUIC didn't reach lately isn't tried again for 5 minutes: each session
    // waited the 5 s handshake out first, 5 s with no picture at every reconnect where
    // UDP is blocked.
    static QUIC_FAILED: Mutex<Vec<(IpAddr, std::time::Instant)>> = Mutex::new(Vec::new());
    const QUIC_RETRY: Duration = Duration::from_secs(300);
    let quic_failed_lately = {
        let mut f = QUIC_FAILED.lock_ok();
        f.retain(|(_, at)| at.elapsed() < QUIC_RETRY);
        f.iter().any(|(a, _)| *a == ip)
    };
    if let Some((port, vid, aid)) = w.quic.filter(|_| !quic_failed_lately) {
        match open_quic(ip, port, vid, aid, client.clone()) {
            Ok(p) => {
                QUIC_FAILED.lock_ok().retain(|(a, _)| *a != ip);
                return Ok(p);
            }
            Err(e) => {
                let mut f = QUIC_FAILED.lock_ok();
                if f.len() < 1024 {
                    f.push((ip, std::time::Instant::now()));
                }
                drop(f);
                skip("QUIC (not tried again for 5 minutes)", e);
            }
        }
    }
    if let (Some((vp, ap)), Some(_)) = (w.tcp, w.udp) {
        // Multi-TCP when TCP and unicast are offered without QUIC (§6.1).
        match tcp_pair(ip, vp).and_then(|v| Ok((v, tcp_pair(ip, ap)?))) {
            Ok((v, a)) => {
                return Ok((Path::Tcp { video: (v, 0) }, SoundWay::Tcp(a)));
            }
            Err(e) => skip("multi-TCP", e),
        }
    }
    if let Some((video, audio)) = w.udp {
        // (An IDN receiver answers every probe; what NDI receivers do isn't known.)
        let idn = !client.plain_ndi.load(Ordering::Relaxed);
        let form = if w.udp_short {
            udp::Form::short_over(idn_common::net::path_to(ip))
        } else {
            udp::Form::Ndi
        };
        match open_udp(ip, video, audio, idn, form) {
            Ok(p) => return Ok(p),
            Err(e) => skip("UDP", e),
        }
    }
    Ok((Path::Inline, SoundWay::Control))
}

/// QUIC media (chapter 2): connects and opens the video and audio streams. The sound's is
/// fed by its own thread, past the pictures' driver.
pub(in crate::sender) fn open_quic(
    ip: IpAddr,
    port: u16,
    vid: u32,
    aid: u32,
    client: Arc<ClientShared>,
) -> io::Result<(Path, SoundWay)> {
    let mut c = QuicClient::connect(SocketAddr::new(ip, port), Duration::from_secs(5))?;
    let v = c.open_media_stream(0, vid);
    let a = c.open_media_stream(1, aid);
    let sound = c
        .sender(a)
        .ok_or_else(|| io::Error::other("no stream for the sound"))?;
    // A driver thread hands pictures to quinn (which runs on its own threads) and
    // watches for the connection ending.
    let (tx, rx) = QuicQueue::new();
    let waiting = tx.waiting.clone();
    let failed: Arc<Mutex<Option<String>>> = Default::default();
    let stop = Arc::new(AtomicBool::new(false));
    let broken = Arc::new(AtomicBool::new(false));
    {
        let (failed, stop, broken) = (failed.clone(), stop.clone(), broken.clone());
        std::thread::Builder::new()
            .name("idn-quic-out".into())
            .spawn(move || {
                use std::sync::mpsc::RecvTimeoutError;
                // After HX video was skipped, skip it until a keyframe (§7.1.4); likewise
                // region updates until a whole picture (§E.15.3).
                let mut need_key = false;
                while !stop.load(Ordering::Relaxed) {
                    match rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(frame) => {
                            waiting.fetch_sub(1, Ordering::Relaxed);
                            let video: u64 = frame.msgs.iter().map(|m| m.len() as u64).sum();
                            let was = need_key;
                            let key = frame.hx_key.or(frame.regions_whole);
                            let send_video =
                                video_goes(video, c.waiting(Kind::Pictures), key, &mut need_key);
                            if video > 0 && !send_video {
                                client.skipped.fetch_add(1, Ordering::Relaxed);
                                // The session had counted it as the receiver's picture: the
                                // next one is whole. An HX stream broken
                                // here asks the shared encoder for a keyframe, once.
                                if frame.regions_whole.is_some() {
                                    broken.store(true, Ordering::Relaxed);
                                } else if frame.hx_key.is_some()
                                    && !was
                                    && let Some(slot) = client.slot.lock_ok().as_ref()
                                {
                                    slot.keyframe.store(true, Ordering::Relaxed);
                                }
                            }
                            // (Each message's buffer handed on, not copied.)
                            for m in frame.msgs.into_iter().filter(|_| send_video) {
                                c.send_message_owned(v, m);
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                    if let Some(r) = c.closed() {
                        *failed.lock_ok() = Some(r);
                        return;
                    }
                }
                c.close();
            })?;
    }
    let pictures = Path::Quic {
        tx,
        failed,
        stop,
        broken,
    };
    Ok((pictures, SoundWay::Quic(sound)))
}

/// Whether the QUIC driver sends a frame's `video` bytes with `unacked` bytes of video still
/// waiting: the carriers' one rule ([`pictures_limit`]). A frame's video goes whole or not
/// at all. A picture based on the
/// one before (`key` `Some(false)`: HX, or a region update) is skipped too after one was
/// (`need_key`), until a whole one (`Some(true)`) goes.
pub(in crate::sender) fn video_goes(
    video: u64,
    unacked: u64,
    key: Option<bool>,
    need_key: &mut bool,
) -> bool {
    let mut send_video = video == 0 || unacked < pictures_limit(video);
    if let Some(key) = key {
        if key {
            *need_key = false;
        }
        send_video &= !*need_key;
        *need_key |= !send_video;
    }
    send_video
}

/// How long a probe's reply is waited for (§6.3.1).
const PROBE_WAIT: Duration = Duration::from_millis(300);

/// UDP unicast (§6.3): probes the receiver's ports, then sends from fresh sockets, one for
/// the pictures and one for the sound (a picture's packets fill the first for a while). With
/// `need_reply` (an IDN receiver, which answers every probe), a port that answered
/// neither probe is an `Err`: UDP doesn't get through (a firewall between), and the
/// control connection carries the media instead of nothing arriving. Messages are cut into
/// packets in `form`.
pub(in crate::sender) fn open_udp(
    ip: IpAddr,
    (vp, vid): (u16, u32),
    (ap, aid): (u16, u32),
    need_reply: bool,
    form: udp::Form,
) -> io::Result<(Path, SoundWay)> {
    // Probe each port twice from one socket (§6.3.1), then send media from another.
    let probe = UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
    for (port, id) in [(vp, vid), (ap, aid)] {
        let reply = udp::probe_reply(&udp::probe(id));
        let mut answered = false;
        for _ in 0..2 {
            probe.send_to(&udp::probe(id), SocketAddr::new(ip, port))?;
            answered |= probe_answered(&probe, &reply);
        }
        if need_reply && !answered {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("no reply to the probes of UDP port {port}"),
            ));
        }
    }
    let sock = UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
    let _ = socket2::SockRef::from(&sock).set_send_buffer_size(8 << 20);
    let sound = UdpSound::new(SocketAddr::new(ip, ap), aid, form)?;
    let pictures = Path::Udp {
        sock,
        video: (SocketAddr::new(ip, vp), vid),
        form,
    };
    Ok((pictures, SoundWay::Udp(Box::new(sound))))
}

/// Whether `reply` arrives on `sock` within [`PROBE_WAIT`]; other datagrams (a late reply
/// to an earlier probe) are passed over.
fn probe_answered(sock: &UdpSocket, reply: &[u8; 7]) -> bool {
    let end = std::time::Instant::now() + PROBE_WAIT;
    let mut b = [0u8; 16];
    loop {
        let left = end.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() || sock.set_read_timeout(Some(left)).is_err() {
            return false;
        }
        match sock.recv_from(&mut b) {
            Ok((n, _)) if b[..n] == reply[..] => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

/// Opens the two connections of one multi-TCP media type (§6.2.1): connect to the
/// receiver from a local port this side also listens on, then accept the receiver's
/// connection back to it.
pub(in crate::sender) fn tcp_pair(ip: IpAddr, port: u16) -> io::Result<[TcpStream; 2]> {
    use idn_common::sync::LockOk as _;
    use socket2::{Domain, Socket, Type};
    // Linux: SO_REUSEADDR alone, the connecting socket bound before the listener listens
    // (the two share the port; no other program's listener can then, which SO_REUSEPORT
    // allowed between programs: a receiver's connection back could reach another
    // program's pair). Elsewhere SO_REUSEPORT as before (the BSDs need
    // it for a second socket on the port).
    let mk = || -> io::Result<Socket> {
        let s = Socket::new(Domain::IPV4, Type::STREAM, None)?;
        s.set_reuse_address(true)?;
        #[cfg(all(unix, not(target_os = "linux")))]
        s.set_reuse_port(true)?;
        Ok(s)
    };
    let l = mk()?;
    // The receiver connects back to this port: one of IDN's media range (a firewall rule
    // names it). Checked free with a plain socket first: with SO_REUSEPORT two of ours
    // could share a port and take each other's connections back. In this process, the
    // check, the bind and the listen take turns, and a port is kept from other pairs while
    // its listener waits (two pairs at once passed the check for the same port, and one
    // took the other's connection back: another session's pictures).
    let any = std::net::Ipv4Addr::UNSPECIFIED;
    static PICKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static WAITING: std::sync::Mutex<std::collections::BTreeSet<u16>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    struct Waiting(u16);
    impl Drop for Waiting {
        fn drop(&mut self) {
            WAITING.lock_ok().remove(&self.0);
        }
    }
    let local = {
        let _turn = PICKING.lock_ok();
        let free = idn_common::ports::media_ports()
            .find(|p| {
                !WAITING.lock_ok().contains(p) && std::net::TcpListener::bind((any, *p)).is_ok()
            })
            .unwrap_or(0);
        if l.bind(&SocketAddr::new(any.into(), free).into()).is_err() {
            l.bind(&SocketAddr::new(any.into(), 0).into())?;
        }
        let local = l.local_addr()?.as_socket().unwrap();
        let c = mk()?;
        if cfg!(target_os = "linux") {
            c.bind(&local.into())?;
            l.listen(4)?;
        } else {
            l.listen(4)?;
            c.bind(&local.into())?;
        }
        (local, c)
    };
    let (local, c) = local;
    WAITING.lock_ok().insert(local.port());
    let _waiting = Waiting(local.port());
    c.connect_timeout(&SocketAddr::new(ip, port).into(), Duration::from_secs(5))?;
    let a: TcpStream = c.into();
    let l: TcpListener = l.into();
    l.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let b = loop {
        match l.accept() {
            // Only the receiver's own connection back is its second media connection.
            Ok((b, from)) if from.ip() == ip => break b,
            Ok(_) if std::time::Instant::now() < deadline => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "multi-TCP: the receiver did not connect back",
                ));
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(e),
        }
    };
    b.set_nonblocking(false)?;
    for s in [&a, &b] {
        s.set_nodelay(true)?;
        s.set_write_timeout(Some(crate::transport::WRITE_TIMEOUT))?;
    }
    Ok([a, b])
}

/// Starts the shared multicast stream (§6.4): random groups in 239.255.0.0/16, TTL 1,
/// unscrambled frames; in encrypted mode each message signed and each packet sealed
/// (§E.17). Returns the pictures' input, what the stream offers receivers, and its sound's
/// half, for the thread that sends the output's sound (which looks after the key too).
pub(in crate::sender) fn start_multicast(
    quality: u8,
    mc: &crate::mcast::McConfig,
    stop: Arc<AtomicBool>,
    demand: Arc<BoostMutex<(usize, usize)>>,
    cache: Arc<EncodeCache>,
) -> io::Result<(Arc<FrameQueue>, McOffer, GroupSound)> {
    let r = crate::random::secure_random::<18>();
    // A fixed port per kind (idn_common::ports, as Dante's and AES67's), each stream on a
    // random group address of its own: (proxy video, video, sound).
    let (proxy, video, audio) = idn_common::ports::multicast_ports();
    let kinds = [proxy, video, audio];
    let group = |i: usize| -> (SocketAddr, u32) {
        let ip = std::net::Ipv4Addr::new(239, 255, r[i].max(1), r[i + 1].max(1));
        let port = kinds[i / 6];
        (
            SocketAddr::new(ip.into(), port),
            u32::from_le_bytes([r[i + 2], r[i + 3], r[i + 4], r[i + 5]]),
        )
    };
    let (lq, hq, am) = (group(0), group(6), group(12));
    let group =
        (mc.mode == crate::mcast::Mode::Encrypted).then(|| crate::mcast::Group::new(mc.clone()));
    let xml = format!(
        "<ndi_multicast_v2{}><stream type=\"vmclq\" address=\"{}\" id=\"{}\"/><stream type=\"vmchq\" address=\"{}\" id=\"{}\"/><stream type=\"amc\" address=\"{}\" id=\"{}\"/></ndi_multicast_v2>",
        if group.is_some() {
            " x_idn_mc=\"1\""
        } else {
            ""
        },
        lq.0,
        lq.1,
        hq.0,
        hq.1,
        am.0,
        am.1
    );
    let sent = Arc::new(McSent::default());
    let offer = McOffer {
        xml,
        mode: mc.mode,
        group: group.clone(),
        sent: sent.clone(),
        quality,
    };
    let [sock, sound_sock] = group_sockets(mc.interface)?;
    // (The pictures' thread looks after both sockets: the sound's has no time for it.)
    let also = sound_sock.try_clone()?;
    let interface = mc.interface;
    // Multicast frames are not scrambled: bit 15 of `type` is clear (§6.4.2).
    let plain = Wants {
        new_format: true,
        plain: true,
        ..Default::default()
    };
    let sound = {
        sound_sock.set_nonblocking(true)?;
        let _ = socket2::SockRef::from(&sound_sock).set_send_buffer_size(1 << 20);
        GroupSound {
            sock: sound_sock,
            to: am.0,
            id: am.1,
            seq: 0,
            packets: Default::default(),
            group: group.clone(),
            sent: sent.clone(),
            demand: demand.clone(),
            wants: Wants {
                audio: true,
                ..plain.clone()
            },
        }
    };
    let tx = Arc::new(FrameQueue::default());
    let rx = FrameRx(tx.clone());
    std::thread::Builder::new()
        .name("idn-multicast-out".into())
        .spawn(move || {
            let mut seqs = [0u16; 2];
            // Unencrypted messages' packets, reused from message to message.
            let mut packets = udp::Packets::default();
            let mut card = crate::discovery::ifaces::Returns::watch(interface.as_slice());
            while !stop.load(Ordering::Relaxed) {
                // (The system keeps the card, not the address: one that came back, or only
                // now came up, is set again.)
                if card.came_back()
                    && let Some(a) = interface
                {
                    send_through(&sock, a);
                    send_through(&also, a);
                }
                let Some(f) = rx.0.recv_timeout(Duration::from_millis(200)) else {
                    // (With every picture sent the old ones go; with none they would stay.)
                    if let Some(g) = &group {
                        g.forget_pictures(Instant::now());
                    }
                    continue;
                };
                // Send each group only while some receiver on multicast needs it.
                let (high, low) = *demand.lock_ok();
                if high + low == 0 {
                    continue;
                }
                let mut all: Vec<(usize, Vec<u8>)> = Vec::new();
                for (i, _) in [high, low].iter().enumerate().filter(|(_, n)| **n > 0) {
                    let wants = Wants {
                        video: true,
                        low: i == 1,
                        ..plain.clone()
                    };
                    let msgs = picture_messages_or_skip(&f, &wants, quality, &cache, None);
                    all.extend(msgs.into_iter().map(|m| (i, m)));
                }
                // (Each stream that carried any of this frame.)
                let mut carried = [false; 3];
                for (i, m) in all {
                    let (to, id) = [hq, lq][i];
                    // In batches, as unicast's (a datagram a system call was about 800 calls
                    // a 1080p picture).
                    let ok = match &group {
                        // Each data packet sent from its header and its slice of the message.
                        // (Any receiver may be on it, so in the form they all take.)
                        None => packets
                            .send_message(&sock, to, &m, id, &mut seqs[i], udp::Form::Ndi)
                            .map(|()| m.len()),
                        // Signed, packetised a little smaller, then sealed (§E.17.3, §E.17.4):
                        // sealing needs each packet whole. In the short form, which every
                        // receiver on it takes (§E.33).
                        Some(g) => {
                            let stream = i as u8;
                            let m = g.sign_message(stream, &m);
                            if g.test_drop(&m) {
                                continue;
                            }
                            let size = udp::NDI_DATA_PACKET - crate::mcast::OVERHEAD;
                            let sealed: Vec<Vec<u8>> =
                                udp::packetize_short(&m, id, &mut seqs[i], size)
                                    .iter()
                                    .map(|p| g.seal(stream, p))
                                    .collect();
                            crate::transport::send_batch(&sock, to, &sealed).map(|()| m.len())
                        }
                    };
                    // Counted for the receivers on the stream as it went out (
                    // each had a message made for it alone, thrown away, and counted).
                    if let Ok(bytes) = ok {
                        sent.message(i, bytes);
                        carried[i] = true;
                    }
                }
                sent.frame(carried);
            }
        })?;
    Ok((tx, offer, sound))
}

/// The multicast stream's sockets, the pictures' and the sound's: TTL 1, sent through
/// `interface` (`None`: as the system chooses).
fn group_sockets(interface: Option<std::net::Ipv4Addr>) -> io::Result<[UdpSocket; 2]> {
    let one = || {
        let sock = UdpSocket::bind((std::net::Ipv4Addr::UNSPECIFIED, 0))?;
        sock.set_multicast_ttl_v4(1)?;
        if let Some(a) = interface {
            send_through(&sock, a);
        }
        io::Result::Ok(sock)
    };
    Ok([one()?, one()?])
}

/// Sends what goes to a group from `sock` through the interface with the address `a`. While
/// there is none, it goes as it did.
fn send_through(sock: &UdpSocket, a: std::net::Ipv4Addr) {
    if let Err(e) = socket2::SockRef::from(sock).set_multicast_if_v4(&a) {
        crate::log::log(&format!(
            "multicast can't be sent on the network of {a} ({e}): as the system chooses until it is there"
        ));
    }
}

impl McSent {
    /// A message of stream `i` put on the wire, of `bytes`.
    pub(in crate::sender) fn message(&self, i: usize, bytes: usize) {
        let s = &self.0[i];
        s.messages.fetch_add(1, Ordering::Relaxed);
        s.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    /// A frame sent: each stream that carried any of it (`carried`) counts it.
    pub(in crate::sender) fn frame(&self, carried: [bool; 3]) {
        for (s, carried) in self.0.iter().zip(carried) {
            if carried {
                s.frames.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Stream `i`'s messages, frames and bytes so far.
    pub(in crate::sender) fn so_far(&self, i: usize) -> [u64; 3] {
        let s = &self.0[i];
        [
            s.messages.load(Ordering::Relaxed),
            s.frames.load(Ordering::Relaxed),
            s.bytes.load(Ordering::Relaxed),
        ]
    }
}

/// A receiver's share of what the multicast stream put on the wire (§6.4).
#[derive(Debug, Default, PartialEq, Eq)]
pub(in crate::sender) struct GroupShare {
    pub(in crate::sender) video_messages: u64,
    /// Frames with a picture.
    pub(in crate::sender) pictures: u64,
    pub(in crate::sender) video_bytes: u64,
    pub(in crate::sender) audio_messages: u64,
    pub(in crate::sender) audio_bytes: u64,
}

/// What the multicast stream sent since a receiver on it last looked (`seen`: each
/// stream's messages, frames and bytes then), on the streams it takes: the full picture,
/// or the proxy (`low`), if it wants video, and the sound if it wants sound. Its first look
/// only notes where the streams are.
pub(in crate::sender) fn group_share(
    sent: &McSent,
    seen: &mut Option<[[u64; 3]; 3]>,
    wn: &Wants,
) -> GroupShare {
    let now = [sent.so_far(0), sent.so_far(1), sent.so_far(2)];
    let Some(before) = seen.replace(now) else {
        return GroupShare::default();
    };
    let since = |i: usize, k: usize| now[i][k].saturating_sub(before[i][k]);
    let mut share = GroupShare::default();
    if wn.video {
        let i = usize::from(wn.low);
        (share.video_messages, share.pictures, share.video_bytes) =
            (since(i, 0), since(i, 1), since(i, 2));
    }
    if wn.audio {
        (share.audio_messages, share.audio_bytes) = (since(2, 0), since(2, 2));
    }
    share
}

/// A routing source's session (§1.8): `ndi_routing` naming the target (kind 1, then kind
/// 3 on each change) and a small placeholder picture; the receiver keeps the connection
/// open and sends no media request on it. Ends when the receiver leaves or the output
/// stops.
pub(in crate::sender) fn serve_routing(
    w: &Arc<Mutex<TcpStream>>,
    sock: TcpStream,
    route: &Route,
    here: Option<IpAddr>,
    stop: &AtomicBool,
) -> io::Result<()> {
    let gone = Arc::new(AtomicBool::new(false));
    {
        let gone = gone.clone();
        let mut r = sock;
        r.set_read_timeout(None)?;
        std::thread::Builder::new()
            .name("idn-route-rx".into())
            .spawn(move || {
                // What the receiver says here (its enabled streams, tally) needs no answer.
                while let Ok(Some(_)) = read_frame(&mut r, &CONTROL_LIMITS) {}
                gone.store(true, Ordering::Relaxed);
            })?;
    }
    let (mut seen, mut first) = (u64::MAX, true);
    while !stop.load(Ordering::Relaxed) && !gone.load(Ordering::Relaxed) {
        let (target, n) = route.wait(seen, Duration::from_millis(250));
        if n == seen {
            continue;
        }
        seen = n;
        let Some((name, mut addr)) = target else {
            continue;
        };
        // A target on the router's own machine is found at 127.0.0.1, which a receiver
        // elsewhere can't reach (an NDI receiver on another machine got nothing): the
        // address the receiver reached the router at instead.
        if (addr.ip().is_loopback() || addr.ip().is_unspecified())
            && let Some(ip) = here.filter(|ip| !ip.is_loopback())
        {
            addr.set_ip(ip);
        }
        let xml = format!(
            r#"<ndi_routing name="{}" ip="{addr}" version="embedded_v4"/>"#,
            control::escape_attr(&name)
        );
        send_text(w, if first { kind::CONTROL } else { kind::METADATA }, &xml)?;
        if std::mem::take(&mut first) {
            w.lock_ok().write_all(&routing_placeholder())?;
        }
    }
    Ok(())
}

/// The placeholder picture a routing source sends after its first `ndi_routing` (§1.8):
/// 16 × 8 black SpeedHQ 4:2:2.
pub(in crate::sender) fn routing_placeholder() -> Vec<u8> {
    let (w, h) = (16usize, 8usize);
    let planes = [
        Plane {
            width: w,
            height: h,
            data: vec![16; w * h],
        },
        Plane {
            width: w / 2,
            height: h,
            data: vec![128; w / 2 * h],
        },
        Plane {
            width: w / 2,
            height: h,
            data: vec![128; w / 2 * h],
        },
    ];
    let payload = encode(
        &EncodeInput {
            fourcc: Fourcc::Shq2,
            width: w,
            height: h,
            planes: &planes,
            precise: None,
        },
        &EncodeOptions {
            quality: 50,
            new_format: true,
            ..Default::default()
        },
    );
    let vh = VideoHeader {
        fourcc: Fourcc::Shq2.bytes(),
        width: w as u32,
        height: h as u32,
        frame_rate_n: 30000,
        frame_rate_d: 1001,
        aspect_ratio: w as f32 / h as f32,
        field_id: 0,
        stream: 1,
        timecode: crate::frame::TIMECODE_SYNTHESIZE,
        timestamp: 0,
        metadata: None,
    };
    Frame::encode_parts(kind::VIDEO, 0, true, &vh.encode(), &payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// Pictures and sound for a group go out on the interface set, else on the system's.
    #[test]
    fn multicast_is_sent_through_the_interface_set() {
        for (set, through) in [
            (Some(Ipv4Addr::LOCALHOST), Ipv4Addr::LOCALHOST),
            (None, Ipv4Addr::UNSPECIFIED),
            // Not one of this machine's (TEST-NET-1): the system's choice, and no failure.
            (Some(Ipv4Addr::new(192, 0, 2, 1)), Ipv4Addr::UNSPECIFIED),
        ] {
            for sock in group_sockets(set).unwrap() {
                let sock = socket2::SockRef::from(&sock);
                assert_eq!(sock.multicast_if_v4().unwrap(), through);
            }
        }
    }
}
