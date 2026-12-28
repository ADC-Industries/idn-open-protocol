//! In: an AES67 stream as IDN sound (a receiver on the stream's media clock).

use super::*;
use std::net::IpAddr;

/// An AES67 stream to receive.
#[derive(Debug, Clone)]
pub struct RecvConfig {
    pub sdp: Sdp,
    pub interface: Option<Ipv4Addr>,
    /// Packets waited for out of order before a gap is silence (AES67's LAN link offset).
    pub jitter_ms: u32,
    /// The blocks handed on (20 ms; 2 in low-latency mode).
    pub block_ms: u32,
}

/// What a receiver has had.
#[derive(Debug, Clone, Default)]
pub struct RecvStats {
    pub packets: u64,
    /// Packets never arrived (played as silence).
    pub lost: u64,
    /// Packets arrived after their place had been played, or twice.
    pub late: u64,
    /// Packets of another payload type or size (another stream on the same group?), or from
    /// another sender than the one taken.
    pub foreign: u64,
    /// Times the stream's timestamps did not go on from the packet before (its sender's
    /// media clock was set, or it left time out): timed by the new ones from there.
    pub jumps: u64,
    /// Gaps passed over instead of played as silence: longer than a second, or more silence
    /// than the time that has gone by has room for. The stream goes on at the next packet's
    /// timestamp.
    pub passed_over: u64,
    /// Blocks handed on.
    pub blocks: u64,
    /// Timestamps from the media clock on this machine's grandmaster (else from the
    /// stream's own clock, started at its first packet).
    pub ptp: bool,
}

/// Receives an AES67 stream and hands on its sound in blocks with timestamps.
pub struct Aes67Receiver {
    /// The stream's clock (`ts-refclk`), as last announced.
    clock: Arc<Mutex<Option<(String, u8)>>>,
    stats: Arc<Mutex<RecvStats>>,
    /// Its thread, stopped and waited for with it.
    _worker: idn_common::worker::Worker,
    received: Arc<AtomicU64>,
}

impl Aes67Receiver {
    /// Starts receiving; `on_block(block, timestamp, on_site_clock)` gets the sound
    /// (`timestamp` in IDN's units: 100 ns since 1970, UTC, of the block's first sample;
    /// `on_site_clock`: it is the stream's media clock on this machine's grandmaster, so
    /// its samples are cut by the site clock, [`RecvStats::ptp`]). It is called on the
    /// receiving thread, real-time where the system allows it: it hands the block on, and
    /// does no long work.
    pub fn start(
        cfg: &RecvConfig,
        mut on_block: impl FnMut(AudioBlock, i64, bool) + Send + 'static,
    ) -> io::Result<Aes67Receiver> {
        let d = cfg.sdp.clone();
        let clock: Arc<Mutex<Option<(String, u8)>>> = Arc::new(Mutex::new(d.ptp.clone()));
        let th_clock = clock.clone();
        let iface = local_address(cfg.interface);
        let sock = receiver_socket(d.group, d.port, iface)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stats: Arc<Mutex<RecvStats>> = Arc::default();
        let received = Arc::new(AtomicU64::new(0));
        let (s, st, rx) = (stop.clone(), stats.clone(), received.clone());
        let (jitter_ms, block_ms) = (cfg.jitter_ms, cfg.block_ms.max(1));
        let thread = std::thread::Builder::new()
            .name("idn-aes67-recv".into())
            .spawn(move || {
                idn_common::rt::audio_this_thread_from_callback();
                idn_common::rt::flush_denormals();
                let mut pause = idn_common::pause::Pause::new();
                let ch = d.channels as usize;
                let block_frames = (d.rate as usize * block_ms as usize / 1000).max(1);
                let block_ns = block_frames as Ns * 1_000_000_000 / d.rate as Ns;
                let mut buf = vec![0u8; 65536];
                // Waiting packets by extended sequence number: (RTP timestamp, samples, arrival).
                let mut waiting: BTreeMap<u64, (u32, Vec<f32>, Instant)> = BTreeMap::new();
                let mut next_seq: Option<u64> = None;
                let mut last_ext: Option<u64> = None;
                // The block being filled, and the media time of its first sample.
                let mut block: Vec<f32> = Vec::with_capacity(block_frames * ch);
                let mut block_ts: Option<u32> = None;
                let mut frames_per_packet = d.frames_per_packet();
                // Media clock to IDN time without the site's clock: (media at the first packet,
                // site time then), the stream's own clock from there.
                let mut own: Option<(i64, Ns)> = None;
                let mut media_ext: Option<i64> = None;
                // The source it takes (RTP SSRC) and when it was last heard; packets far
                // behind in a row (a sender restarted on lower numbers).
                // (Its address too: the numbers are easily copied.)
                let mut source: Option<Held> = None;
                let mut far_behind = 0u32;
                // (Kept whoever sends: a new sender's gaps are no freer.)
                let mut silence = SilenceLeft::new(Instant::now());
                // The stream's clock as last announced ([`Aes67Receiver::set_clock`]).
                let on_site_clock = || {
                    th_clock
                        .lock_ok()
                        .as_ref()
                        .is_some_and(|(g, _)| idn_open_protocol::node::clock::is_ptp_grandmaster(g))
                };
                while !s.load(Ordering::Relaxed) {
                    // (Datagrams can come without a break.)
                    pause.turn();
                    let (n, from) = match idn_common::net::recv_or_wait(&sock, &mut buf) {
                        Some((n, from)) => (n, Some(from.ip())),
                        None => (0, None),
                    };
                    if let Some(from) = from.filter(|_| n > 0) {
                        rx.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = parse_rtp(&buf[..n]) else {
                            continue;
                        };
                        if p.payload_type != d.payload
                            || p.payload.is_empty()
                            || p.payload.len() % (ch * d.encoding.bytes()) != 0
                        {
                            st.lock_ok().foreign += 1;
                            continue;
                        }
                        // One source at a time (another on the same group and port was
                        // mixed in by its numbers); a new one is taken once the one held
                        // has been quiet a second (the sender restarted), from scratch —
                        // as are numbers far behind 20 times in a row (
                        // a restarted sender's packets all dropped as late).
                        macro_rules! start_over {
                            () => {
                                waiting.clear();
                                next_seq = None;
                                last_ext = None;
                                own = None;
                                media_ext = None;
                                block.clear();
                                block_ts = None;
                                far_behind = 0;
                            };
                        }
                        match hold(&mut source, d.source, from, p.ssrc, Instant::now()) {
                            Sender::Same => {}
                            Sender::New => {
                                start_over!();
                            }
                            Sender::Foreign => {
                                st.lock_ok().foreign += 1;
                                continue;
                            }
                        }
                        // (Within reason of what the SDP said: one oversized packet made
                        // a later gap hundreds of MB of silence.)
                        frames_per_packet = (p.payload.len() / (ch * d.encoding.bytes()))
                            .clamp(1, 4 * d.frames_per_packet().max(1));
                        let ext = extend_seq(last_ext, p.seq);
                        if next_seq.is_none() {
                            next_seq = Some(ext);
                        }
                        last_ext = Some(last_ext.map_or(ext, |l| l.max(ext)));
                        if ext < next_seq.unwrap() || waiting.contains_key(&ext) {
                            st.lock_ok().late += 1;
                            if next_seq.unwrap().saturating_sub(ext) > 1000 {
                                far_behind += 1;
                                if far_behind >= 20 {
                                    start_over!();
                                }
                            }
                            continue;
                        }
                        far_behind = 0;
                        let mut samples = Vec::with_capacity(frames_per_packet * ch);
                        decode(p.payload, d.encoding, &mut samples);
                        waiting.insert(ext, (p.timestamp, samples, Instant::now()));
                        st.lock_ok().packets += 1;
                    }
                    // In order: what is next goes on; a gap waits `jitter_ms` for the missing
                    // packets (counted from the arrival of the one after it), then is silence.
                    while let Some((&ext, (_, _, at))) = waiting.iter().next() {
                        let want = next_seq.unwrap_or(ext);
                        if ext != want {
                            if at.elapsed() < Duration::from_millis(jitter_ms as u64) {
                                break;
                            }
                            // At most a second of silence for a gap.
                            let second = (d.rate as usize / frames_per_packet.max(1)).max(1);
                            let missing = (ext - want).min(1000).min(second as u64);
                            st.lock_ok().lost += missing;
                            let frames = missing * frames_per_packet as u64;
                            if ext - want > missing || !silence.take(frames, d.rate, Instant::now())
                            {
                                // Longer than the silence, or no time has gone by for it:
                                // start the blocks over at this packet (its own timestamp),
                                // not stamped as if the second of silence covered the
                                // whole gap.
                                let mut x = st.lock_ok();
                                x.lost += (ext - want) - missing;
                                x.passed_over += 1;
                                drop(x);
                                block.clear();
                                block_ts = None;
                                next_seq = Some(ext);
                                continue;
                            }
                            if block_ts.is_none() {
                                block_ts =
                                    Some(waiting[&ext].0.wrapping_sub(
                                        (missing as usize * frames_per_packet) as u32,
                                    ));
                            }
                            block.resize(
                                block.len() + missing as usize * frames_per_packet * ch,
                                0.0,
                            );
                            next_seq = Some(ext);
                            continue;
                        }
                        let (ts, samples, _) = waiting.remove(&ext).unwrap();
                        match block_ts {
                            None => block_ts = Some(ts),
                            Some(first) => {
                                if let Some(anew) = jumped(first, block.len() / ch, ts) {
                                    block_ts = Some(anew);
                                    // (On its own clock: from now again.)
                                    own = None;
                                    st.lock_ok().jumps += 1;
                                }
                            }
                        }
                        block.extend_from_slice(&samples);
                        next_seq = Some(ext + 1);
                        // Whole blocks on, read in place and let go of together (a split
                        // per block copied the whole backlog each time).
                        let mut at = 0;
                        while block.len() - at >= block_frames * ch {
                            let whole = &block[at..at + block_frames * ch];
                            let first = block_ts.unwrap();
                            let on = on_site_clock();
                            let t = media_time(&d, first, &mut media_ext, &mut own, on, block_ns);
                            let mut chans = vec![Vec::with_capacity(block_frames); ch];
                            for (i, x) in whole.iter().enumerate() {
                                chans[i % ch].push(*x);
                            }
                            on_block(AudioBlock::new(d.rate, chans), idn_timestamp(t.0), t.1);
                            let mut x = st.lock_ok();
                            x.blocks += 1;
                            x.ptp = t.1;
                            drop(x);
                            at += block_frames * ch;
                            block_ts = Some(first.wrapping_add(block_frames as u32));
                        }
                        block.drain(..at);
                    }
                    // Nothing for a while (the sender stopped): start over when it comes back.
                    if n == 0 && waiting.is_empty() {
                        block.clear();
                        block_ts = None;
                        next_seq = None;
                    }
                }
            })?;
        Ok(Aes67Receiver {
            clock,
            stats,
            _worker: idn_common::worker::Worker::from_parts(stop, thread),
            received,
        })
    }

    pub fn stats(&self) -> RecvStats {
        self.stats.lock_ok().clone()
    }

    /// Datagrams received (of any kind): none means nothing reaches this machine.
    pub fn datagrams(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    /// The stream's clock changed (announced again with a new grandmaster): its samples
    /// are timed by the site clock while that is this machine's grandmaster too.
    pub fn set_clock(&self, ptp: Option<(String, u8)>) {
        *self.clock.lock_ok() = ptp;
    }
}

/// The silence that may still be made for gaps: as much as time goes by, at most a second
/// saved up. (Each gap alone was held to a second: a sender that skipped as much with every
/// packet had many seconds of sound made each second, and sent to every receiver.)
struct SilenceLeft {
    left: Duration,
    at: Instant,
}

impl SilenceLeft {
    const MOST: Duration = Duration::from_secs(1);

    fn new(now: Instant) -> SilenceLeft {
        SilenceLeft {
            left: Self::MOST,
            at: now,
        }
    }

    /// Whether `frames` at `rate` may be made at `now`; they are then taken off.
    fn take(&mut self, frames: u64, rate: u32, now: Instant) -> bool {
        let gone_by = now.saturating_duration_since(self.at);
        self.left = (self.left + gone_by).min(Self::MOST);
        self.at = now;
        let wanted = Duration::from_nanos(frames * 1_000_000_000 / u64::from(rate));
        match self.left.checked_sub(wanted) {
            Some(left) => {
                self.left = left;
                true
            }
            None => false,
        }
    }
}

/// The sender a receiver takes, and when it was last heard.
struct Held {
    ssrc: u32,
    from: IpAddr,
    heard: Instant,
}

/// Whose a packet is.
#[derive(Debug, PartialEq, Eq)]
enum Sender {
    Same,
    /// The first, or another once the one held has been quiet a second.
    New,
    Foreign,
}

/// Whether a packet of source `ssrc` from the address `from` is taken at `now`: only from
/// the address the stream's description names (its `source-filter`), where it names one, and
/// only from the one sender held.
fn hold(
    held: &mut Option<Held>,
    named: Option<Ipv4Addr>,
    from: IpAddr,
    ssrc: u32,
    now: Instant,
) -> Sender {
    if named.is_some_and(|a| from.to_canonical() != IpAddr::V4(a)) {
        return Sender::Foreign;
    }
    let was = match held {
        Some(h) if h.ssrc == ssrc && h.from == from => Sender::Same,
        Some(h) if now.saturating_duration_since(h.heard) < Duration::from_secs(1) => {
            return Sender::Foreign;
        }
        _ => Sender::New,
    };
    *held = Some(Held {
        ssrc,
        from,
        heard: now,
    });
    was
}

/// A block that begins at `first` and holds `held` samples, and the next packet's timestamp:
/// where the block begins now, if that packet does not go on from it. What the block
/// holds is kept and ends where the packet begins. (A block's time was counted on from the
/// stream's first packet alone: when the sender's clock was set, every sample after it
/// stayed off by as much for as long as the stream ran.) Two samples are let pass: a
/// sender that rounds.
fn jumped(first: u32, held: usize, ts: u32) -> Option<u32> {
    let off = ts.wrapping_sub(first.wrapping_add(held as u32)) as i32;
    (off.unsigned_abs() > 2).then(|| ts.wrapping_sub(held as u32))
}

/// A block's first sample (an RTP timestamp) as site time, and whether that is the
/// media clock on this machine's grandmaster. On it: the full media time is the one
/// nearest now with these low 32 bits. Else the stream's own clock from its first block
/// (started over when it jumps over 2 s from now): its last sample came just now, so its
/// first was taken the block's length (`block_ns`) before. (Stamped with now itself, all
/// of the stream was a block late against its picture and against a stream by the media
/// clock.)
fn media_time(
    d: &Sdp,
    rtp: u32,
    ext: &mut Option<i64>,
    own: &mut Option<(i64, Ns)>,
    on_clock: bool,
    block_ns: Ns,
) -> (Ns, bool) {
    let media = rtp.wrapping_sub(d.offset);
    let rate = d.rate as Ns;
    let (now, _) = tai_now();
    if on_clock {
        let now_s = (now * rate / 1_000_000_000) as i64;
        let full = now_s - ((now_s as u32).wrapping_sub(media) as i32) as i64;
        *ext = Some(full);
        return (full as Ns * 1_000_000_000 / rate, true);
    }
    // The stream's own clock: media samples counted on from the first block.
    let m = match *ext {
        Some(prev) => prev + (media.wrapping_sub(prev as u32) as i32) as i64,
        None => media as i64,
    };
    *ext = Some(m);
    let first = now - block_ns;
    let t = match *own {
        Some((m0, t0)) => {
            let t = t0 + (m - m0) as Ns * 1_000_000_000 / rate;
            if (t - now).abs() < 2_000_000_000 {
                t
            } else {
                *own = Some((m, first));
                first
            }
        }
        None => {
            *own = Some((m, first));
            first
        }
    };
    (t, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Ns = 1_000_000_000;

    /// The sender held keeps the stream from one that copies its numbers, and from any but
    /// the address the description names; quiet for a second, another is taken.
    #[test]
    fn a_stream_is_one_senders() {
        let ip = |n: u8| IpAddr::from([10, 0, 0, n]);
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut held = None;
        assert_eq!(hold(&mut held, None, ip(1), 7, t), Sender::New);
        assert_eq!(hold(&mut held, None, ip(1), 7, t + ms(900)), Sender::Same);
        assert_eq!(
            hold(&mut held, None, ip(2), 7, t + ms(1000)),
            Sender::Foreign
        );
        assert_eq!(
            hold(&mut held, None, ip(1), 8, t + ms(1000)),
            Sender::Foreign
        );
        assert_eq!(hold(&mut held, None, ip(2), 7, t + ms(1900)), Sender::New);
        let named = Some(Ipv4Addr::new(10, 0, 0, 1));
        let mut held = None;
        assert_eq!(hold(&mut held, named, ip(2), 7, t), Sender::Foreign);
        assert_eq!(hold(&mut held, named, ip(1), 7, t), Sender::New);
        assert_eq!(
            hold(&mut held, named, ip(2), 7, t + ms(5000)),
            Sender::Foreign
        );
    }

    /// Gaps are silence for as long as time has gone by for them, and no longer: a packet
    /// every 10 ms that each claims a second has two seconds made in the first, then one a
    /// second. Real losses, even most of a stream, are all silence.
    #[test]
    fn silence_is_made_no_faster_than_time_goes_by() {
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut s = SilenceLeft::new(t);
        let made: u64 = (0..=1000)
            .filter(|n| s.take(47_952, 48_000, t + ms(n * 10)))
            .count() as u64;
        assert!((10..=11).contains(&made), "{made}");
        // Nine of ten packets lost, a gap every 10 ms; then a whole second.
        let mut s = SilenceLeft::new(t);
        for n in 1..500 {
            assert!(s.take(9 * 48, 48_000, t + ms(n * 10)), "{n}");
        }
        assert!(s.take(48_000, 48_000, t + ms(7000)));
        assert!(!s.take(48, 48_000, t + ms(7000)));
        assert!(s.take(48, 48_000, t + ms(7001)));
    }

    /// A packet that goes on from the block changes nothing, through the wrap too; one that
    /// doesn't moves the block's beginning so that what it holds ends there.
    #[test]
    fn a_jump_of_the_timestamps_moves_the_block() {
        assert_eq!(jumped(1000, 0, 1000), None);
        assert_eq!(jumped(1000, 96, 1096), None);
        assert_eq!(jumped(u32::MAX - 47, 96, 48), None);
        assert_eq!(jumped(1000, 96, 1098), None);
        assert_eq!(jumped(1000, 96, 1099), Some(1003));
        // 100 ms on, 50 ms back, and back through the wrap.
        assert_eq!(jumped(1000, 96, 1096 + 4800), Some(5800));
        assert_eq!(jumped(10_000, 96, 10_096 - 2400), Some(7600));
        assert_eq!(
            jumped(100, 0, 100u32.wrapping_sub(4800)),
            Some(u32::MAX - 4699)
        );
    }

    fn stream(offset: u32) -> Sdp {
        Sdp {
            name: "times".into(),
            session_id: 1,
            version: 1,
            origin: Ipv4Addr::LOCALHOST,
            group: Ipv4Addr::new(239, 69, 1, 1),
            ttl: 0,
            port: RTP_PORT,
            payload: 98,
            encoding: Encoding::L24,
            rate: 48_000,
            channels: 1,
            ptime_us: 1000,
            ptp: None,
            offset,
            source: None,
        }
    }

    /// On the site's own clock a timestamp is the media clock (§A67.3: PTP time in samples
    /// plus the offset) nearest now: just before now, just after it, and either side of
    /// where its 32 bits wrap.
    #[test]
    fn a_timestamp_on_the_site_clock() {
        let now = (tai_now().0 * 48_000 / SECOND) as i64;
        let wrap = 1i64 << 32;
        // The wrap nearest now (at most half of the 32 bits away: 12 hours).
        let near = (now + wrap / 2) / wrap * wrap;
        for media in [now - 240, now + 240, near - 1, near] {
            for offset in [0, 1000, u32::MAX - 5] {
                let rtp = (media as u32).wrapping_add(offset);
                let (mut ext, mut own) = (None, None);
                let (t, on_clock) =
                    media_time(&stream(offset), rtp, &mut ext, &mut own, true, 10_000_000);
                assert!(on_clock);
                assert_eq!(t, media as Ns * SECOND / 48_000, "{media} {offset}");
                assert_eq!((ext, own), (Some(media), None));
            }
        }
    }

    /// On its own clock a stream's first block began its length before now (its last sample
    /// has just come) and the ones after it follow by their timestamps, through the wrap;
    /// one that jumps over 2 s from now is taken as the first again.
    #[test]
    fn a_timestamp_on_the_streams_clock() {
        const BLOCK: Ns = 3 * SECOND / 2;
        let d = stream(16);
        let (mut ext, mut own) = (None, None);
        let mut at = |rtp: u32| {
            let (t, on_clock) = media_time(&d, rtp, &mut ext, &mut own, false, BLOCK);
            assert!(!on_clock);
            t
        };
        // (A block of 1.5 s, to tell it from the time the test takes.)
        let near_now = |t: Ns| {
            let age = tai_now().0 - t;
            (BLOCK..BLOCK + SECOND / 4).contains(&age)
        };
        // (The offset, 16, off: the media time is 0xFFFF_FFF0.)
        let first = at(0);
        assert!(near_now(first));
        // 48 and 96 samples later.
        assert_eq!(at(48), first + 1_000_000);
        assert_eq!(at(96), first + 2_000_000);
        // Four seconds of samples at once: started over, and on from there.
        let jumped = at(96 + 4 * 48_000);
        assert!(near_now(jumped) && jumped < first + 2 * SECOND);
        assert_eq!(at(144 + 4 * 48_000), jumped + 1_000_000);
    }
}
