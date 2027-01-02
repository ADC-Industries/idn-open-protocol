//! Starting a sender: its listener on TCP and the IDN link on UDP at the same port, and
//! the threads that accept and serve receivers.

use super::*;
use crate::access::limits::{ConnSlot, ConnSlots, Full};

/// The full name and the encryption a sender goes on with, once given
/// ([`Sender::set_site`]).
pub(super) type LaterSite = Arc<Mutex<Option<(String, crate::secure::SecureConfig)>>>;

impl Sender {
    /// Listens on `port` (0: the next free port of IDN's media range whose UDP twin is
    /// free too, for the link; idn_common::ports).
    pub fn start(port: u16, cfg: SenderConfig) -> io::Result<Self> {
        Self::start_on(std::net::Ipv4Addr::UNSPECIFIED, port, cfg)
    }

    /// As [`Sender::start`], listening on the address `on` of this machine only. On the
    /// loopback address with `port` 0 the system picks the port (none of IDN's media
    /// range is taken) and there is no link.
    pub fn start_on(on: std::net::Ipv4Addr, port: u16, mut cfg: SenderConfig) -> io::Result<Self> {
        if on.is_loopback() {
            cfg.link = None;
        }
        let (l, twin) = listen(on, port, cfg.link.is_some())?;
        let port = l.local_addr()?.port();
        l.set_nonblocking(true)?;
        // The link listens on UDP at the same port number (§E.11.1). If that port is
        // taken, the sender doesn't announce `link/1` (§E.11.2).
        let (link_tx, link_rx) = std::sync::mpsc::channel::<crate::link::Accepted>();
        let site: LaterSite = Default::default();
        let link = link_server(&cfg, &site, on, port, twin, link_tx);
        if link.is_none() {
            cfg.link = None;
        }
        let color_info = cfg.color.ndi_color_info();
        let Output {
            shared,
            multicast,
            codec_hub,
        } = Output::start(cfg, site.clone())?;
        let (mc_demand, sound) = (shared.mc_demand.clone(), shared.sound.clone());
        let mc_group = shared.announcement.as_ref().and_then(|a| a.group.clone());
        // What the sender keeps of it: the door takes the rest with it.
        let (clients, stop) = (shared.clients.clone(), shared.stop.clone());
        let (totals, cache) = (shared.totals.clone(), shared.cache.clone());
        let (metadata, identify_in) = (shared.metadata.clone(), shared.identify_in.clone());
        let color = shared.color.clone();
        let door = Door {
            listener: l,
            links: link_rx,
            places: ConnSlots::new(MAX_SESSIONS, MAX_SESSIONS),
            output: shared,
        };
        let accepting = std::thread::spawn(move || door.run());
        let departing = Arc::new(AtomicBool::new(false));
        let on_signal = depart_on_shutdown(&clients, &stop, &departing);
        Ok(Sender {
            port,
            accepting: Mutex::new(Some(accepting)),
            totals,
            multicast,
            sound,
            mc_demand,
            mc_group,
            codec_hub,
            cache,
            taps: Mutex::default(),
            tap_wanted: Mutex::default(),
            taps_422: Mutex::default(),
            taps_later: Mutex::default(),
            #[cfg(feature = "gpu")]
            gpu_copies: Default::default(),
            #[cfg(feature = "gpu")]
            gpu_taps: Mutex::default(),
            needs_why: Mutex::default(),
            clients,
            stop,
            departing,
            color_info: Mutex::new(color_info),
            color,
            metadata,
            identify_in,
            identify_out: std::sync::OnceLock::new(),
            metadata_out: std::sync::OnceLock::new(),
            _on_signal: on_signal,
            link,
            site,
        })
    }

    /// Goes on under the full name `name` with the encryption `secure`: for every receiver
    /// that comes in from now on, those here as they are. (For a sender that refused every
    /// receiver so far, or sent unencrypted on this machine only.)
    pub(crate) fn set_site(&self, name: String, secure: crate::secure::SecureConfig) {
        *self.site.lock_ok() = Some((name, secure));
    }
}

/// The listener on `on`: at `port`, or with 0 on one the system picks (the loopback
/// address) or the next free one of IDN's media range, there with its UDP twin when the
/// link wants it (`with_link`).
fn listen(
    on: std::net::Ipv4Addr,
    port: u16,
    with_link: bool,
) -> io::Result<(TcpListener, Option<std::net::UdpSocket>)> {
    if port == 0 && !on.is_loopback() {
        media_listener(with_link)
    } else {
        Ok((TcpListener::bind((on, port))?, None))
    }
}

/// Says goodbye to the receivers when the process is told to end.
fn depart_on_shutdown(
    clients: &Arc<Mutex<Vec<ClientSlot>>>,
    stop: &Arc<AtomicBool>,
    departing: &Arc<AtomicBool>,
) -> crate::shutdown::Registration {
    let (clients, stop, departing) = (clients.clone(), stop.clone(), departing.clone());
    crate::shutdown::register(move || {
        depart_all(&clients, &stop, &departing, crate::ext::Departure::Shutdown)
    })
}

/// The link's server, on UDP at the listener's port number (§E.11.1): on `twin` when the
/// port was bound with the listener's. `None` without a link wanted, or when that port is
/// taken (said in the log).
fn link_server(
    cfg: &SenderConfig,
    site: &LaterSite,
    on: std::net::Ipv4Addr,
    port: u16,
    twin: Option<std::net::UdpSocket>,
    accepted: std::sync::mpsc::Sender<crate::link::Accepted>,
) -> Option<crate::link::LinkServer> {
    let lc = cfg.link.as_ref()?;
    let tx = Mutex::new(accepted);
    // (The UDP twin kept from the check, not bound again: another program took it in
    // between, and the sender ran without the link.)
    let sock = match twin {
        Some(s) => Ok(s),
        // (Tried again for a moment: a sender closed just before on this port may still
        // hold it.)
        None => crate::quic::bind_udp(on, port),
    };
    let (first, site) = (cfg.secure.clone(), site.clone());
    let secure = move || {
        let later = site.lock_ok().as_ref().map(|(_, s)| s.clone());
        later.or_else(|| first.clone())
    };
    sock.and_then(|sock| {
        crate::link::LinkServer::bind_socket(sock, lc.clone(), secure, move |a| {
            let _ = tx.lock_ok().send(a);
        })
    })
    .inspect_err(|e| {
        crate::log::log(&format!(
            "link: UDP port {port} unavailable ({e}); IDN receivers use TCP"
        ));
    })
    .ok()
}

/// Hardware encoders, if the machine has one (§E.18.1); the CPU's only for receivers that
/// take compressed video only.
fn codec_hub(cfg: &SenderConfig, cache: &EncodeCache) -> Option<Arc<CodecHub>> {
    let out = cfg.codec.clone()?;
    let offered = out.encoder.codecs();
    let cpu = out.encoder.cpu_codecs();
    if offered.is_empty() && cpu.is_empty() {
        crate::log::log("no video encoder: SpeedHQ only");
        return None;
    }
    Some(Arc::new(CodecHub {
        out,
        offered,
        cpu,
        scaled: cache.scaled.planes.clone(),
        slots: Mutex::default(),
        coded: Mutex::default(),
        plain: Default::default(),
        deep: Default::default(),
        passed: Default::default(),
        encoded: Default::default(),
        #[cfg(feature = "gpu")]
        gpu: Mutex::default(),
    }))
}

/// An output as it starts: what its sessions share with it, its multicast stream's queue
/// and its hardware encoders, if any.
struct Output {
    shared: Shared,
    multicast: Option<Arc<FrameQueue>>,
    codec_hub: Option<Arc<CodecHub>>,
}

impl Output {
    /// Looks for the encoders, then starts the multicast stream where `cfg` has one, and the
    /// sound's thread.
    fn start(cfg: SenderConfig, site: LaterSite) -> io::Result<Self> {
        let color = Arc::new(Mutex::new(cfg.color.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let mc_demand: Arc<BoostMutex<(usize, usize)>> = Default::default();
        let cache: Arc<EncodeCache> = Default::default();
        let codec_hub = codec_hub(&cfg, &cache);
        if let Some(h) = &codec_hub {
            let _ = cache.codec.set(h.clone());
        }
        let (multicast, announcement, group) = if cfg.multicast {
            let (tx, offer, group) = start_multicast(
                cfg.quality,
                &cfg.mc,
                stop.clone(),
                mc_demand.clone(),
                cache.clone(),
            )?;
            (Some(tx), Some(Arc::new(offer)), Some(group))
        } else {
            (None, None, None)
        };
        let sound = Arc::new(SoundOut::default());
        // (A routing source sends its receivers on, and no sound.)
        if cfg.route.is_none()
            && let Err(e) = sound.start(&cfg.name, cache.clone(), group)
        {
            // (The multicast stream's thread goes too.)
            stop.store(true, Ordering::Relaxed);
            return Err(e);
        }
        Ok(Output {
            shared: Shared {
                cfg,
                site,
                clients: Default::default(),
                stop,
                metadata: Default::default(),
                announcement,
                mc_demand,
                sound,
                cache,
                totals: Default::default(),
                tally_hub: Default::default(),
                identify_in: Default::default(),
                unproven: Default::default(),
                color,
            },
            multicast,
            codec_hub,
        })
    }
}

/// What an output's sessions share with it: each session is made from this
/// ([`Shared::session`]) and what is its own.
struct Shared {
    cfg: SenderConfig,
    site: LaterSite,
    clients: Arc<Mutex<Vec<ClientSlot>>>,
    stop: Arc<AtomicBool>,
    metadata: Arc<Mutex<Vec<(String, String, Trust)>>>,
    announcement: Option<Arc<McOffer>>,
    mc_demand: Arc<BoostMutex<(usize, usize)>>,
    sound: Arc<SoundOut>,
    cache: Arc<EncodeCache>,
    totals: Arc<SendTotals>,
    tally_hub: Arc<TallyHub>,
    identify_in: IdentifyQueue,
    unproven: Arc<std::sync::atomic::AtomicUsize>,
    color: Arc<Mutex<crate::ext::ColorInfo>>,
}

impl Shared {
    /// A receiver's session, all of it new: its frame queue, its state, and its place among
    /// the output's receivers.
    fn session(
        &self,
        sock: TcpStream,
        peer: SocketAddr,
        link: Option<LinkSession>,
    ) -> SessionStart {
        let tx = Arc::new(FrameQueue::default());
        let frames = FrameRx(tx.clone());
        let client = Arc::new(ClientShared {
            totals: self.totals.clone(),
            link: Mutex::new(link.as_ref().map(|l| l.conn.clone())),
            tally_hub: self.tally_hub.clone(),
            identify_in: self.identify_in.clone(),
            color: self.color.clone(),
            ..Default::default()
        });
        self.tally_hub.join(&client);
        {
            // Ended sessions' slots go here too: only sending a frame took
            // them out, so a router or a paused output kept every one a
            // reconnecting display ever made.
            let mut held = self.clients.lock_ok();
            held.retain(|c| {
                let ended = c.tx.is_closed();
                if ended {
                    c.gone();
                }
                !ended
            });
            held.push(ClientSlot {
                tx,
                shared: client.clone(),
            });
        }
        let mut cfg = self.cfg.clone();
        if let Some((name, secure)) = self.site.lock_ok().clone() {
            (cfg.name, cfg.secure) = (name, Some(secure));
        }
        SessionStart {
            sock,
            peer,
            cfg,
            frames,
            stop: self.stop.clone(),
            metadata: self.metadata.clone(),
            multicast_announcement: self.announcement.clone(),
            mc_demand: self.mc_demand.clone(),
            sound: self.sound.clone(),
            cache: self.cache.clone(),
            client,
            unproven: self.unproven.clone(),
            link,
        }
    }
}

/// Where receivers come in, over TCP and the link (§E.11), and what they are served.
struct Door {
    listener: TcpListener,
    links: std::sync::mpsc::Receiver<crate::link::Accepted>,
    /// The sessions' places, in all and per address (as every server counts them).
    places: ConnSlots,
    output: Shared,
}

impl Door {
    fn run(self) {
        while !self.output.stop.load(Ordering::Relaxed) {
            match self.next() {
                Some((sock, peer, link)) => self.serve(sock, peer, link),
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    /// The next receiver waiting, if there is one: TCP connections and link sessions alike.
    fn next(&self) -> Option<(TcpStream, SocketAddr, Option<LinkSession>)> {
        if let Ok((s, peer)) = self.listener.accept() {
            return Some((s, peer, None));
        }
        let a = self.links.try_recv().ok()?;
        let keys = self.output.cfg.link.as_ref().map(|l| l.keys.clone());
        let session = keys.map(|keys| LinkSession {
            conn: a.conn,
            mode: a.mode,
            peer_fingerprint: a.peer_fingerprint,
            peer_cert: a.peer_cert,
            keys,
        });
        Some((a.control, a.peer, session))
    }

    /// A place for a session with `peer`, or why there is none. Bounded: sessions in all and
    /// per address (each costs two threads and, once media flows, an encode). One address is
    /// held to 16 so a single machine can't take a sender's every place; this machine's own
    /// programs (a multiview, displays, a recorder beside the sender) only to the total (20
    /// receivers on the sender's machine: the last 4 were refused).
    fn place(&self, peer: SocketAddr) -> Result<ConnSlot, String> {
        let ip = peer.ip();
        let take = |each| self.places.take_with(ip, MAX_SESSIONS, each);
        let mut place = take(MAX_SESSIONS_PER_ADDRESS);
        if place.as_ref().is_err_and(|full| *full == Full::Address)
            && idn_common::net::path_to(ip) == idn_common::net::Path::Local
        {
            place = take(MAX_SESSIONS);
        }
        place.map_err(|full| match full {
            Full::All => format!("too many connections ({} in all)", self.places.held()),
            Full::Address => {
                format!("too many connections from that address ({MAX_SESSIONS_PER_ADDRESS})")
            }
        })
    }

    /// Serves a receiver on a thread of its own, or refuses it.
    fn serve(&self, sock: TcpStream, peer: SocketAddr, link: Option<LinkSession>) {
        let place = match self.place(peer) {
            Ok(p) => p,
            Err(why) => {
                crate::log::log(&format!("receiver {peer}: refused, {why}"));
                // The receiver told why (it said only "the source closes the
                // connection at once (refused?)"): in the link's
                // close, or an IDN receiver's x_idn_refused (§E.8.5).
                match &link {
                    Some(ls) => ls.conn.close(crate::link::code::REFUSED, &why),
                    None => super::tell_refused_later(sock, why),
                }
                return;
            }
        };
        let _ = sock.set_nonblocking(false);
        let start = self.output.session(sock, peer, link);
        let spawned = std::thread::Builder::new()
            .name("idn-session".into())
            .spawn(move || {
                let _place = place;
                if let Err(e) = serve(start) {
                    if e.kind() == io::ErrorKind::PermissionDenied {
                        log_refusal(&format!("receiver {peer}: {e}"));
                    } else {
                        crate::log::log(&format!("receiver {peer}: {e}"));
                    }
                }
            });
        if let Err(e) = spawned {
            // Out of threads: refuse this one (its slot closes with its queue, its place
            // goes with the thread that wasn't) and keep accepting.
            crate::log::log(&format!("receiver {peer}: refused ({e})"));
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// A TCP listener on the next free port of IDN's media range, with the same UDP port
/// bound as well when the link wants it (§E.11.1; kept for it); else one the system picks.
fn media_listener(with_udp: bool) -> io::Result<(TcpListener, Option<std::net::UdpSocket>)> {
    let any = std::net::Ipv4Addr::UNSPECIFIED;
    for p in idn_common::ports::media_ports() {
        let Ok(l) = TcpListener::bind((any, p)) else {
            continue;
        };
        if !with_udp {
            return Ok((l, None));
        }
        if let Ok(u) = std::net::UdpSocket::bind((any, p)) {
            return Ok((l, Some(u)));
        }
    }
    Ok((TcpListener::bind((any, 0))?, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sessions_place_is_given_back_when_it_goes() {
        let (listener, _) = media_listener(false).unwrap();
        let (_tx, links) = std::sync::mpsc::channel();
        let door = Door {
            listener,
            links,
            places: ConnSlots::new(MAX_SESSIONS, MAX_SESSIONS),
            output: Shared {
                cfg: SenderConfig {
                    name: "HOST (DOOR)".into(),
                    quality: 90,
                    capabilities: Vec::new(),
                    multicast: false,
                    hx: false,
                    target_mbps: None,
                    color: Default::default(),
                    secure: None,
                    link: None,
                    frame_streams: false,
                    adapt_floor: None,
                    loss_pct: crate::sender::LOSS_PCT,
                    regions: false,
                    mc: Default::default(),
                    codec: None,
                    route: None,
                    identify: false,
                    networks: Default::default(),
                },
                site: Default::default(),
                clients: Default::default(),
                stop: Default::default(),
                metadata: Default::default(),
                announcement: None,
                mc_demand: Default::default(),
                sound: Default::default(),
                cache: Default::default(),
                totals: Default::default(),
                tally_hub: Default::default(),
                identify_in: Default::default(),
                unproven: Default::default(),
                color: Default::default(),
            },
        };
        let peer = SocketAddr::from(([192, 0, 2, 7], 5000));
        let mut held: Vec<ConnSlot> = (0..MAX_SESSIONS_PER_ADDRESS)
            .map(|_| door.place(peer).expect("room"))
            .collect();
        let why = |peer| door.place(peer).err();
        assert_eq!(
            why(peer).as_deref(),
            Some("too many connections from that address (16)")
        );
        held.pop();
        held.push(door.place(peer).expect("room again"));
        held.clear();
        assert_eq!(door.places.held(), 0);
        // This machine's own are held to the total alone.
        let own = SocketAddr::from(([127, 0, 0, 1], 5000));
        held.extend((0..MAX_SESSIONS).map(|_| door.place(own).expect("room for its own")));
        for full in [own, peer] {
            assert_eq!(
                why(full).as_deref(),
                Some("too many connections (64 in all)")
            );
        }
    }
}
