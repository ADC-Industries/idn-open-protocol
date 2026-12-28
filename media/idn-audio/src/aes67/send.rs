//! Out: IDN sound as an AES67 stream (a sender, its SAP announcement).

use super::*;

/// An AES67 stream to send.
#[derive(Debug, Clone)]
pub struct SendConfig {
    pub name: String,
    /// The group; default 239.69.x.y from the name.
    pub group: Option<Ipv4Addr>,
    pub port: u16,
    pub channels: u16,
    /// The interface (its address); default the one the default route leaves by.
    pub interface: Option<Ipv4Addr>,
    /// 32 by default; 0 keeps the stream on this machine (tests).
    pub ttl: u32,
    /// The sound held before it goes out (the network's timing, the source's blocks).
    pub latency_ms: u32,
    /// Announced with SAP (default).
    pub announce: bool,
    /// The stream's sample rate: 48000 (AES67's own), 44100 or 96000 (§N.40).
    pub rate: u32,
}

impl SendConfig {
    pub fn new(name: &str) -> SendConfig {
        SendConfig {
            name: name.to_owned(),
            group: None,
            port: RTP_PORT,
            channels: 2,
            interface: None,
            ttl: 32,
            latency_ms: 20,
            announce: true,
            rate: 48_000,
        }
    }
}

/// The packet time for a rate: 48 frames a packet at every rate, the
/// AES67 packet size, within the MTU for 8 channels of 24 bits: 1 ms at 48 kHz, 1.088 ms
/// (`ptime:1.088`) at 44.1 kHz, 0.5 ms at 96 kHz (1 ms there was 2304 bytes at 8 channels,
/// fragmented).
pub fn ptime_us(rate: u32) -> u32 {
    match rate {
        44_100 => 1088,
        96_000 => 500,
        _ => 1000,
    }
}

/// A group in 239.69.0.0/16 (where AES67 equipment usually puts its streams) from a name.
pub fn group_for(name: &str) -> Ipv4Addr {
    let h = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    let (a, b) = ((h >> 8) as u8, h as u8);
    Ipv4Addr::new(239, 69, a.max(1), b.clamp(1, 254))
}

/// What a sender has done.
#[derive(Debug, Clone, Default)]
pub struct SendStats {
    pub packets: u64,
    /// Times the sender fell over 50 ms behind (the machine stalled) and skipped ahead.
    pub skips: u64,
    /// Timed by the site clock (PTP), as last looked at ([`PTP_STAT_EVERY`]).
    pub ptp: bool,
}

/// Sends what is pushed into it as an AES67 stream: 48-frame packets of L24 at the
/// machine's rate (1 ms at 48 kHz, 1.088 ms at 44.1, 0.5 ms at 96), each
/// stamped with the media clock (site time in samples) of its first sample, the sound
/// passing through a lane that holds `latency_ms` and corrects the source's drift
/// against the media clock.
pub struct Aes67Sender {
    sdp: Sdp,
    lane: Lane,
    _mixer: Arc<Mixer>,
    stats: Arc<Mutex<SendStats>>,
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
    _sap: Option<SapAnnouncer>,
    /// Since when no PTP clock has been followed while one is announced.
    ptp_lost: Option<Instant>,
}

/// How long a PTP clock may be lost before the stream is announced as on its own clock.
const PTP_LOST_GRACE: Duration = Duration::from_secs(10);

/// How often the sender looks whether the site clock times it, for its stats (not per
/// packet: the clock's lock and a copy of its grandmaster's name).
const PTP_STAT_EVERY: Duration = Duration::from_secs(1);

/// The first packet after site time `now`: its first sample, in media-clock samples (site
/// time × rate), at a multiple of the `per` samples a packet has.
fn packet_after(now: Ns, per: i64, rate: u32) -> i64 {
    let samples = (now * rate as Ns / 1_000_000_000) as i64;
    samples / per * per + per
}

/// The site time of media-clock sample `next`.
fn site_time_of(next: i64, rate: u32) -> Ns {
    next as Ns * 1_000_000_000 / rate as Ns
}

/// The RTP timestamp of a packet whose first sample is media-clock sample `next` (§A67.3:
/// the media clock plus the stream's offset, its low 32 bits).
fn rtp_timestamp(next: i64, offset: u32) -> u32 {
    (next as u32).wrapping_add(offset)
}

/// What the sender does about its next packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Send,
    /// Not due for this many nanoseconds.
    Wait(u64),
    /// Its time is no longer near now: on from now ([`packet_after`]), counted.
    Skip,
}

/// What is done about a packet of `per` samples due in `wait` nanoseconds.
fn next_step(wait: i64, per: i64, rate: u32) -> Step {
    if wait > 50_000_000 + 8 * per * 1_000_000_000 / rate as i64 {
        // Due far ahead: site time stepped back (the sender slept through it, and through
        // its stop).
        Step::Skip
    } else if wait > 0 {
        Step::Wait(wait as u64)
    } else if wait < -50_000_000 {
        // Far behind (a stall, or the clock stepped).
        Step::Skip
    } else {
        Step::Send
    }
}

/// The description brought up to the site clock's grandmaster `gm` at `now` (`None`: no
/// clock followed; `lost`: since when): whether it changed, with a new version, and is to
/// be announced again ([`Aes67Sender::follow_clock`]'s rule).
fn clock_followed(
    sdp: &mut Sdp,
    lost: &mut Option<Instant>,
    gm: Option<&str>,
    now: Instant,
) -> bool {
    let Some(gm) = gm else {
        if sdp.ptp.is_none() {
            return false;
        }
        let since = *lost.get_or_insert(now);
        if now.saturating_duration_since(since) < PTP_LOST_GRACE {
            return false;
        }
        sdp.ptp = None;
        sdp.version += 1;
        *lost = None;
        return true;
    };
    *lost = None;
    if sdp
        .ptp
        .as_ref()
        .is_some_and(|(g, _)| g.eq_ignore_ascii_case(gm))
    {
        return false;
    }
    // The site clock runs PTP's default domain (idn-clock.md).
    sdp.ptp = Some((gm.to_owned(), 0));
    sdp.version += 1;
    true
}

impl Aes67Sender {
    pub fn start(cfg: &SendConfig) -> io::Result<Aes67Sender> {
        let iface = local_address(cfg.interface);
        let group = cfg.group.unwrap_or_else(|| group_for(&cfg.name));
        let channels = cfg.channels.clamp(1, 8);
        let session_id = (tai_now().0 / 1_000_000_000) as u64 ^ (std::process::id() as u64) << 20;
        let gm = idn_open_protocol::node::clock::ptp_grandmaster();
        // The site clock runs PTP's default domain (idn-clock.md).
        let domain = 0;
        let sdp = Sdp {
            name: cfg.name.clone(),
            session_id,
            version: 1,
            origin: iface,
            group,
            ttl: cfg.ttl.min(255) as u8,
            port: cfg.port,
            payload: 98,
            encoding: Encoding::L24,
            rate: cfg.rate,
            channels,
            ptime_us: ptime_us(cfg.rate),
            ptp: gm.map(|g| (g, domain)),
            offset: 0,
            // (Without a network, or to one address, the system picks what it sends from.)
            source: (group.is_multicast() && !iface.is_loopback()).then_some(iface),
        };
        let sock = sender_socket(iface, cfg.ttl)?;
        let mixer = Mixer::new(cfg.rate, channels, "AES67");
        let lane = mixer.lane(&LaneConfig {
            latency_ms: cfg.latency_ms,
            max_correction_ppm: 1000.0,
            ..Default::default()
        });
        let stop = Arc::new(AtomicBool::new(false));
        let stats: Arc<Mutex<SendStats>> = Arc::default();
        let (m, s, st, d) = (mixer.clone(), stop.clone(), stats.clone(), sdp.clone());
        let ssrc = session_id as u32 ^ 0x5a5a_1234;
        let thread = std::thread::Builder::new()
            .name("idn-aes67-send".into())
            .spawn(move || {
                // A packet a millisecond: real-time, asked before its time is counted (the
                // ask can take a moment).
                idn_common::rt::audio_this_thread();
                idn_common::rt::flush_denormals();
                let mut pause = idn_common::pause::Pause::new();
                let to = SocketAddrV4::new(d.group, d.port);
                let per = d.frames_per_packet() as i64;
                let ch = d.channels as usize;
                let (mut buf, mut bytes) = (
                    vec![0f32; per as usize * ch],
                    Vec::with_capacity(d.payload_bytes()),
                );
                // The next packet's first sample, in media-clock samples.
                let mut next = packet_after(tai_now().0, per, d.rate);
                let mut seq: u16 = (session_id as u16).wrapping_mul(31);
                // When the stats' `ptp` was last looked at (none yet: at the first packet).
                let mut ptp_looked: Option<Instant> = None;
                while !s.load(Ordering::Relaxed) {
                    // (Packets behind their time go with no sleep between.)
                    pause.turn();
                    let due = mono_at(site_time_of(next, d.rate));
                    match next_step(due - idn_open_protocol::ptp::mono_ns(), per, d.rate) {
                        Step::Send => {}
                        Step::Wait(ns) => {
                            if !idn_open_protocol::audio::pace::sleep_unless_stopped(
                                Duration::from_nanos(ns),
                                &s,
                            ) {
                                break;
                            }
                        }
                        Step::Skip => {
                            next = packet_after(tai_now().0, per, d.rate);
                            st.lock_ok().skips += 1;
                            continue;
                        }
                    }
                    m.fill(&mut buf);
                    encode(&buf, d.encoding, &mut bytes);
                    let ts = rtp_timestamp(next, d.offset);
                    let _ = sock.send_to(&rtp_packet(d.payload, seq, ts, ssrc, &bytes), to);
                    seq = seq.wrapping_add(1);
                    next += per;
                    let ptp = match ptp_looked {
                        Some(t) if t.elapsed() < PTP_STAT_EVERY => None,
                        _ => {
                            ptp_looked = Some(Instant::now());
                            Some(idn_open_protocol::node::clock::ptp_grandmaster().is_some())
                        }
                    };
                    let mut x = st.lock_ok();
                    x.packets += 1;
                    if let Some(p) = ptp {
                        x.ptp = p;
                    }
                }
            })?;
        // Owned at once: an announcer that fails to start stops the stream with it (else
        // it went on multicasting with no one to stop it).
        let worker = idn_common::worker::Worker::from_parts(stop, thread);
        let sap = if cfg.announce {
            Some(SapAnnouncer::start(&sdp, iface, cfg.ttl)?)
        } else {
            None
        };
        Ok(Aes67Sender {
            sdp,
            lane,
            _mixer: mixer,
            stats,
            _worker: worker,
            _sap: sap,
            ptp_lost: None,
        })
    }

    /// The stream's description (to give a receiver that doesn't read SAP).
    pub fn sdp(&self) -> &Sdp {
        &self.sdp
    }

    /// Follows the site clock's grandmaster: when it isn't the one announced (it changed
    /// while the stream ran), the description gets it and a new version and is announced
    /// again, so receivers keep timing the stream by the site clock (it used to keep the
    /// first). Returns the new grandmaster when it changed. Call it now and then (once a
    /// second). A clock lost for a moment leaves the announcement as it is; lost for
    /// [`PTP_LOST_GRACE`] (or the machine on its own clock), the stream is announced as
    /// timed locally (`ts-refclk:local`), so receivers don't trust a grandmaster it no
    /// longer follows.
    pub fn follow_clock(&mut self) -> Option<String> {
        let gm = idn_open_protocol::node::clock::ptp_grandmaster();
        let now = Instant::now();
        if !clock_followed(&mut self.sdp, &mut self.ptp_lost, gm.as_deref(), now) {
            return None;
        }
        if let Some(sap) = &self._sap {
            sap.update(&self.sdp);
        }
        gm
    }

    /// Sound to send: an IDN block, with its site time when it has one
    /// ([`idn_open_protocol::audio::site_time`]): then it goes out at that time plus the
    /// latency, so streams from sources on the same clock line up.
    pub fn push(&self, block: &AudioBlock, site: Option<Ns>) {
        self.lane
            .push_timed(block.sample_rate, &block.channels, None, site);
    }

    pub fn stats(&self) -> SendStats {
        self.stats.lock_ok().clone()
    }

    /// The lane's counters (its buffer, drift correction, underruns).
    pub fn lane_stats(&self) -> idn_open_protocol::audio::LaneStats {
        self.lane.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Ns = 1_000_000_000;

    /// Each packet is stamped with the media clock of its first sample: the PTP time in
    /// samples plus the stream's offset, one packet's samples on from the last
    /// (spec/extensions/idn-aes67.md §A67.3).
    #[test]
    fn packets_are_stamped_with_the_media_clock() {
        // Half a millisecond past a whole second, at 48 kHz: the packet of the next
        // millisecond.
        let now = 1_700_000_000 * SECOND + 500_000;
        let next = packet_after(now, 48, 48_000);
        assert_eq!(next, 1_700_000_000 * 48_000 + 48);
        assert_eq!(
            site_time_of(next, 48_000),
            1_700_000_000 * SECOND + 1_000_000
        );
        // 81 600 000 000 048 in 32 bits.
        assert_eq!(rtp_timestamp(next, 0), 0xFB03_8030);
        assert_eq!(rtp_timestamp(next, 1000), rtp_timestamp(next, 0) + 1000);
        // Across the 32 bits' end.
        assert_eq!(rtp_timestamp((1 << 32) - 48, 0), 0xFFFF_FFD0);
        assert_eq!(rtp_timestamp(1 << 32, 0), 0);
        assert_eq!(rtp_timestamp((1 << 32) - 48, 50), 2);
        // On a packet's own time: the one after it.
        let on = 10 * SECOND;
        assert_eq!(packet_after(on, 48, 48_000), 480_048);
        // 44.1 and 96 kHz: 48 samples a packet too, at other times.
        assert_eq!(packet_after(on, 48, 44_100), 441_024);
        assert_eq!(site_time_of(441_024, 44_100), 10_000_544_217);
        assert_eq!(packet_after(on, 48, 96_000), 960_048);
        assert_eq!(site_time_of(960_048, 96_000), 10_000_500_000);
    }

    /// When a packet goes: at its time, up to 50 ms late; later than that (a stall), or due
    /// further ahead than a sender ever waits (site time stepped back), on from now.
    #[test]
    fn when_a_packet_goes() {
        let at = |wait| next_step(wait, 48, 48_000);
        assert_eq!(at(1), Step::Wait(1));
        assert_eq!(at(1_000_000), Step::Wait(1_000_000));
        assert_eq!(at(0), Step::Send);
        assert_eq!(at(-50_000_000), Step::Send);
        assert_eq!(at(-50_000_001), Step::Skip);
        // 50 ms and eight packets of 1 ms.
        assert_eq!(at(58_000_000), Step::Wait(58_000_000));
        assert_eq!(at(58_000_001), Step::Skip);
        // Eight packets are 4 ms at 96 kHz.
        assert_eq!(next_step(54_000_001, 48, 96_000), Step::Skip);
        assert_eq!(next_step(54_000_000, 48, 96_000), Step::Wait(54_000_000));
    }

    /// The grandmaster announced follows the site clock's; one lost for a moment stays
    /// announced, one lost for ten seconds is not.
    #[test]
    fn the_announced_clock_follows() {
        let mut sdp = Sdp {
            name: "clock".into(),
            session_id: 1,
            version: 1,
            origin: Ipv4Addr::LOCALHOST,
            group: Ipv4Addr::new(239, 69, 1, 1),
            ttl: 0,
            port: RTP_PORT,
            payload: 98,
            encoding: Encoding::L24,
            rate: 48_000,
            channels: 2,
            ptime_us: 1000,
            ptp: None,
            offset: 0,
            source: None,
        };
        let (a, b) = ("00-1d-c1-ff-fe-00-00-01", "00-1d-c1-ff-fe-00-00-02");
        let start = Instant::now();
        let mut lost = None;
        let mut look = |sdp: &mut Sdp, gm: Option<&str>, s| {
            clock_followed(sdp, &mut lost, gm, start + Duration::from_secs(s))
        };
        // On its own clock and none followed: nothing to say.
        assert!(!look(&mut sdp, None, 0));
        assert!(!look(&mut sdp, None, 60));
        assert_eq!((sdp.version, &sdp.ptp), (1, &None));
        assert!(look(&mut sdp, Some(a), 61));
        assert_eq!((sdp.version, &sdp.ptp), (2, &Some((a.into(), 0))));
        // The same one, however it is written.
        assert!(!look(&mut sdp, Some(a.to_uppercase().as_str()), 62));
        assert_eq!(sdp.version, 2);
        // Another.
        assert!(look(&mut sdp, Some(b), 63));
        assert_eq!((sdp.version, &sdp.ptp), (3, &Some((b.into(), 0))));
        // Lost for 9 s, back, and lost again: the ten seconds start over.
        assert!(!look(&mut sdp, None, 70));
        assert!(!look(&mut sdp, None, 79));
        assert!(!look(&mut sdp, Some(b), 80));
        assert!(!look(&mut sdp, None, 81));
        assert!(!look(&mut sdp, None, 90));
        assert_eq!((sdp.version, &sdp.ptp), (3, &Some((b.into(), 0))));
        assert!(look(&mut sdp, None, 91));
        assert_eq!((sdp.version, &sdp.ptp), (4, &None));
        assert!(!look(&mut sdp, None, 200));
        // Back: announced again.
        assert!(look(&mut sdp, Some(b), 201));
        assert_eq!((sdp.version, &sdp.ptp), (5, &Some((b.into(), 0))));
    }
}
