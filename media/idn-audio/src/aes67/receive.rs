//! In: an AES67 stream as IDN sound (a receiver on the stream's media clock).

use super::*;
use idn_sound::time::{Account, Clock, SampleNo, length_ns};
use std::hash::{BuildHasher as _, RandomState};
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

/// A block of a stream's sound, as a receiver hands it on.
pub struct Received {
    pub block: AudioBlock,
    /// When its first sample was taken, in IDN's units: 100 ns since 1970, UTC.
    pub timestamp: i64,
    /// The timestamp is the stream's media clock on this machine's grandmaster, so its
    /// samples are cut by the site clock ([`RecvStats::ptp`]).
    pub on_site_clock: bool,
    /// Its place on the sample timeline: the site's while `on_site_clock`, else the
    /// stream's own, which has another name each time it is begun anew.
    pub account: Account,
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
    /// Starts receiving; `on_block` gets the sound, block by block ([`Received`]). It is
    /// called on the receiving thread, real-time where the system allows it: it hands the
    /// block on, and does no long work.
    pub fn start(
        cfg: &RecvConfig,
        mut on_block: impl FnMut(Received) + Send + 'static,
    ) -> io::Result<Aes67Receiver> {
        let d = cfg.sdp.clone();
        let clock: Arc<Mutex<Option<(String, u8)>>> = Arc::new(Mutex::new(d.ptp.clone()));
        let th_clock = clock.clone();
        let iface = local_address(cfg.interface);
        let mut sock = receiver_socket(d.group, d.port, iface)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stats: Arc<Mutex<RecvStats>> = Arc::default();
        let received = Arc::new(AtomicU64::new(0));
        let (s, st, rx) = (stop.clone(), stats.clone(), received.clone());
        let (jitter_ms, block_ms) = (cfg.jitter_ms, cfg.block_ms.max(1));
        let thread = std::thread::Builder::new()
            .name("idn-aes67-recv".into())
            .spawn(move || {
                idn_common::rt::sound_thread(idn_common::rt::Ask::FromCallback);
                let mut pause = idn_common::pause::Pause::new();
                let ch = d.channels as usize;
                let block_frames = (d.rate as usize * block_ms as usize / 1000).max(1);
                let mut buf = vec![0u8; 65536];
                // Waiting packets by extended sequence number: (RTP timestamp, samples, arrival).
                let mut waiting: BTreeMap<u64, (u32, Vec<f32>, Instant)> = BTreeMap::new();
                let mut next_seq: Option<u64> = None;
                let mut last_ext: Option<u64> = None;
                let mut filling = Filling::new(ch, block_frames);
                let mut frames_per_packet = d.frames_per_packet();
                let mut media = MediaClock::new();
                // The source it takes (RTP SSRC) and when it was last heard; packets far
                // behind in a row (a sender restarted on lower numbers).
                // (Its address too: the numbers are easily copied.)
                let mut source: Option<Held> = None;
                let mut far_behind = 0u32;
                // Nothing came at the last turn; the group is to be joined again.
                let (mut quiet, mut again) = (false, false);
                // (Kept whoever sends: a new sender's gaps are no freer.)
                let mut silence = SilenceLeft::new(Instant::now());
                // The site's clock, while the stream's as last announced
                // ([`Aes67Receiver::set_clock`]) is that.
                let site_clock = || {
                    th_clock
                        .lock_ok()
                        .as_ref()
                        .and_then(|(g, _)| idn_open_protocol::node::clock::site_clock_of(g))
                };
                let mut card = idn_open_protocol::discovery::ifaces::Returns::watch(&[iface]);
                while !s.load(Ordering::Relaxed) {
                    // (A card that went away and came back is in no group: joined again, once
                    // nothing comes.)
                    if quiet {
                        again |= card.came_back();
                        if again && let Ok(new) = receiver_socket(d.group, d.port, iface) {
                            (sock, again) = (new, false);
                        }
                    }
                    // (Datagrams can come without a break.)
                    pause.turn();
                    let (n, from) = match idn_common::net::recv_or_wait(&sock, &mut buf) {
                        Some((n, from)) => (n, Some(from.ip())),
                        None => (0, None),
                    };
                    quiet = n == 0;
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
                                media.start_over();
                                filling.clear();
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
                                filling.clear();
                                next_seq = Some(ext);
                                continue;
                            }
                            filling.gap(frames as usize, waiting[&ext].0);
                            next_seq = Some(ext);
                            continue;
                        }
                        let (ts, samples, _) = waiting.remove(&ext).unwrap();
                        if filling.packet(ts, &samples) {
                            media.jumped();
                            st.lock_ok().jumps += 1;
                        }
                        next_seq = Some(ext + 1);
                        // Whole blocks on, read in place and let go of together (a split
                        // per block copied the whole backlog each time).
                        let ssrc = source.as_ref().map_or(0, |h| h.ssrc);
                        let mut done = 0;
                        while let Some((first, whole)) = filling.whole(done, block_frames) {
                            let (t, account) =
                                media.time(&d, first, block_frames, ssrc, site_clock());
                            let on_site_clock = matches!(account.clock, Clock::Site(_));
                            let mut chans = vec![Vec::with_capacity(block_frames); ch];
                            for (i, x) in whole.iter().enumerate() {
                                chans[i % ch].push(*x);
                            }
                            on_block(Received {
                                block: AudioBlock::new(d.rate, chans),
                                timestamp: idn_timestamp(t),
                                on_site_clock,
                                account,
                            });
                            let mut x = st.lock_ok();
                            x.blocks += 1;
                            x.ptp = on_site_clock;
                            drop(x);
                            done += 1;
                        }
                        filling.let_go(done, block_frames);
                    }
                    // Nothing for a while (the sender stopped): start over when it comes back.
                    if n == 0 && waiting.is_empty() {
                        filling.clear();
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

/// The block being filled from the stream's packets.
struct Filling {
    channels: usize,
    /// Its samples, the channels side by side.
    samples: Vec<f32>,
    /// The RTP timestamp of its first sample; `None` until there is one.
    first: Option<u32>,
}

impl Filling {
    /// For blocks of `frames` samples of each of `channels` channels.
    fn new(channels: usize, frames: usize) -> Filling {
        Filling {
            channels,
            samples: Vec::with_capacity(frames * channels),
            first: None,
        }
    }

    /// What it holds is let go of: it begins with the next packet, by that one's timestamp.
    fn clear(&mut self) {
        self.samples.clear();
        self.first = None;
    }

    /// `frames` samples that never came, before the packet with the timestamp `next`:
    /// silence in their place.
    fn gap(&mut self, frames: usize, next: u32) {
        self.first.get_or_insert(next.wrapping_sub(frames as u32));
        self.samples
            .resize(self.samples.len() + frames * self.channels, 0.0);
    }

    /// The next packet's samples, the first of them at `ts`. True when they don't go on
    /// from what is held ([`jumped`]): the block is then timed by them.
    fn packet(&mut self, ts: u32, samples: &[f32]) -> bool {
        let held = self.samples.len() / self.channels;
        let anew = self.first.and_then(|first| jumped(first, held, ts));
        if let Some(first) = anew {
            self.first = Some(first);
        }
        self.first.get_or_insert(ts);
        self.samples.extend_from_slice(samples);
        anew.is_some()
    }

    /// The whole block of `frames` samples after `before` others, if it is there, and its
    /// first sample's timestamp. Read in place: [`Filling::let_go`] once all are read.
    fn whole(&self, before: usize, frames: usize) -> Option<(u32, &[f32])> {
        let len = frames * self.channels;
        let block = self.samples.get(before * len..(before + 1) * len)?;
        Some((self.first?.wrapping_add((before * frames) as u32), block))
    }

    /// The first `blocks` whole blocks of `frames` samples are done with.
    fn let_go(&mut self, blocks: usize, frames: usize) {
        self.samples.drain(..blocks * frames * self.channels);
        self.first = self
            .first
            .map(|first| first.wrapping_add((blocks * frames) as u32));
    }
}

/// The stream's media clock: its blocks' RTP timestamps as time and as sample numbers.
struct MediaClock {
    /// The full count of the last block's first sample.
    ext: Option<i64>,
    /// Media clock to IDN time without the site's clock: (media at the first block, site
    /// time then), the stream's own clock from there.
    own: Option<(i64, Ns)>,
    /// On the stream's own clock, the number after the last block's.
    next: SampleNo,
    /// How often its own clock was begun, and what makes a name of that: other names in
    /// every receiver, also in one started again.
    run: u64,
    names: RandomState,
}

impl MediaClock {
    fn new() -> MediaClock {
        MediaClock {
            ext: None,
            own: None,
            next: 0,
            run: 0,
            names: RandomState::new(),
        }
    }

    /// Another sender, or the same started again: nothing is known of its clock.
    fn start_over(&mut self) {
        self.ext = None;
        self.own = None;
    }

    /// The timestamps jumped: on its own clock the stream is timed from now again.
    fn jumped(&mut self) {
        self.own = None;
    }

    /// The time of a block of `frames` samples whose first is at the RTP timestamp `rtp`,
    /// and its account. `ssrc` is the stream's source; `site` is the site's clock while
    /// the media clock is on this machine's grandmaster.
    ///
    /// On the site's clock the full media time is the one nearest now with these low 32
    /// bits, and it is the sample's number as it stands. (Not worked out from the time:
    /// that is rounded down, and may give the sample before.) Else the stream's own clock
    /// from its first block (started over when it jumps over 2 s from now): its last
    /// sample came just now, so its first was taken the block's length before. (Stamped
    /// with now itself, all of the stream was a block late against its picture and against
    /// a stream by the media clock.)
    ///
    /// Each time its own clock is begun, or its numbers go back, that clock has another
    /// name in the account: who fits it to their own then begins anew too.
    fn time(
        &mut self,
        d: &Sdp,
        rtp: u32,
        frames: usize,
        ssrc: u32,
        site: Option<Clock>,
    ) -> (Ns, Account) {
        let media = rtp.wrapping_sub(d.offset);
        let rate = d.rate as Ns;
        // The block's first sample has waited for its last.
        let waited = u32::try_from(length_ns(frames as i64, d.rate)).unwrap_or(u32::MAX);
        let account = |first, clock| Account::taken(first, d.rate, clock).after(waited);
        let (now, _) = tai_now();
        if let Some(clock) = site {
            let now_s = (now * rate / 1_000_000_000) as i64;
            let full = now_s - ((now_s as u32).wrapping_sub(media) as i32) as i64;
            self.ext = Some(full);
            return (full as Ns * 1_000_000_000 / rate, account(full, clock));
        }
        // The stream's own clock: media samples counted on from the first block.
        let m = match self.ext {
            Some(prev) => prev + (media.wrapping_sub(prev as u32) as i32) as i64,
            None => media as i64,
        };
        self.ext = Some(m);
        let going_on = self
            .own
            .map(|(m0, t0)| t0 + (m - m0) as Ns * 1_000_000_000 / rate)
            .filter(|t| (t - now).abs() < 2_000_000_000);
        if going_on.is_none() || m < self.next {
            self.run += 1;
        }
        self.next = m + frames as i64;
        let t = going_on.unwrap_or_else(|| {
            let first = now - frames as Ns * 1_000_000_000 / rate;
            self.own = Some((m, first));
            first
        });
        let name = self.names.hash_one((ssrc, self.run));
        (t, account(m, Clock::Own(name)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Ns = 1_000_000_000;
    const SITE: Clock = Clock::Site(7);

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
                let mut clock = MediaClock::new();
                let (t, account) = clock.time(&stream(offset), rtp, 480, 9, Some(SITE));
                assert_eq!(account.clock, SITE);
                assert_eq!(t, media as Ns * SECOND / 48_000, "{media} {offset}");
                assert_eq!((clock.ext, clock.own), (Some(media), None));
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
        let mut clock = MediaClock::new();
        let mut at = |rtp: u32| {
            let (t, account) = clock.time(&d, rtp, 72_000, 9, None);
            assert!(matches!(account.clock, Clock::Own(_)));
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

    /// On the site's clock a block's number is the full count of its first sample at the
    /// stream's rate, the offset taken off: a block's length on from the one before, also
    /// where the timestamp or the media clock's low 32 bits wrap. Its first sample has
    /// waited for its last.
    #[test]
    fn a_block_on_the_site_clock_is_numbered_by_the_media_clock() {
        for (rate, frames, waited) in [
            (48_000, 480, 10_000_000),
            (44_100, 441, 10_000_000),
            (44_100, 88, 1_995_465),
            (96_000, 192, 2_000_000),
        ] {
            let now = (tai_now().0 * Ns::from(rate) / SECOND) as i64;
            let wrap = 1i64 << 32;
            let near = (now + wrap / 2) / wrap * wrap;
            for offset in [0u32, 1000] {
                let d = Sdp {
                    rate,
                    ..stream(offset)
                };
                for middle in [now, near, near - i64::from(offset)] {
                    let mut clock = MediaClock::new();
                    for k in -2..=2 {
                        let first = middle + k * frames as i64;
                        let rtp = (first as u32).wrapping_add(offset);
                        let (_, account) = clock.time(&d, rtp, frames, 9, Some(SITE));
                        let want = Account {
                            first,
                            rate,
                            clock: SITE,
                            added_ns: waited,
                        };
                        assert_eq!(account, want, "{rate} {offset} {k}");
                    }
                }
            }
        }
    }

    /// The site has another leader for a while, whom the stream doesn't name: it goes on by its
    /// own clock meanwhile. Whoever receives it has every sample at its place all the time, and
    /// as much is said to have been added to it.
    #[test]
    fn a_stream_is_heard_on_while_the_site_has_another_leader() {
        use idn_sound::ends::{Grade, NetIn};
        use idn_sound::time::start_of;
        const LEN: usize = 480;
        const OTHER: Clock = Clock::Site(8);
        let base = (tai_now().0 * 48_000 / SECOND) as i64;
        let (writer, reader) = idn_sound::ring::ring(1 << 17);
        let mut net = NetIn::new(
            48_000,
            vec![writer],
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let (mut clock, mut held) = (MediaClock::new(), crate::held::Held::default());
        for block in 0..180i64 {
            let first = base + block * LEN as i64;
            let (site, here) = match (60..120).contains(&block) {
                true => (None, OTHER),
                false => (Some(SITE), SITE),
            };
            let (_, account) = clock.time(&stream(0), first as u32, LEN, 9, site);
            assert_eq!(account.first, first, "block {block}");
            assert_eq!(account.clock.same_as(&here), site.is_some());
            // (15 ms in the stream's buffer.)
            let now = start_of(first + LEN as i64, 48_000) + 15_000_000;
            let account = held.on(account, now, here, 30_000_000);
            let added = i64::from(account.added_ns);
            assert!((added - 25_000_000).abs() < 100, "block {block}: {added}");
            let row = vec![0.1 + 0.1 * (block % 8) as f32; LEN];
            net.arrived(&account, &[&row], now, here);
            let mut got = vec![0f32; LEN];
            let whole = reader.read(first, &mut got).whole();
            assert!(whole && got == row, "block {block}");
        }
        assert_eq!(net.taken_anew(), 0);
        assert_eq!(net.grade(), Some(Grade::Measured));
    }

    /// The accounts of the whole blocks of 96 samples in `filling`, which are let go of.
    fn accounts(
        filling: &mut Filling,
        clock: &mut MediaClock,
        site: Option<Clock>,
    ) -> Vec<Account> {
        let mut got = Vec::new();
        while let Some((first, _)) = filling.whole(got.len(), 96) {
            got.push(clock.time(&stream(0), first, 96, 9, site).1);
        }
        filling.let_go(got.len(), 96);
        got
    }

    /// Lost packets are silence that takes up their numbers: the blocks after them carry the
    /// numbers their samples have, on the site's clock and on the stream's. A gap passed
    /// over leaves its numbers out.
    #[test]
    fn blocks_after_lost_packets_keep_their_numbers() {
        let base = (tai_now().0 * 48_000 / SECOND) as i64;
        for site in [Some(SITE), None] {
            let mut filling = Filling::new(1, 96);
            let mut clock = MediaClock::new();
            let ts = |packet: i64| (base + packet * 48) as u32;
            let sound = [0.5; 48];
            let mut got = Vec::new();
            // 3 lost, in the middle of a block; 6 and 7, a block's whole length.
            for packet in [0, 1, 2, 4, 5, 8, 9] {
                match packet {
                    4 => filling.gap(48, ts(4)),
                    8 => filling.gap(96, ts(8)),
                    _ => {}
                }
                assert!(!filling.packet(ts(packet), &sound), "{packet}");
                got.extend(accounts(&mut filling, &mut clock, site));
            }
            // 10 lost with nothing held before it.
            filling.clear();
            filling.gap(48, ts(11));
            assert!(!filling.packet(ts(11), &sound));
            got.extend(accounts(&mut filling, &mut clock, site));
            // Twenty passed over: on at the next packet's own number.
            filling.clear();
            for packet in [32, 33] {
                assert!(!filling.packet(ts(packet), &sound));
            }
            got.extend(accounts(&mut filling, &mut clock, site));
            let numbers: Vec<i64> = got.iter().map(|a| a.first - got[0].first).collect();
            assert_eq!(numbers, [0, 96, 192, 288, 384, 480, 32 * 48]);
            assert_eq!(got[0].first as u32, base as u32);
            assert!(got.iter().all(|a| a.clock == got[0].clock), "one clock");
        }
    }

    /// What a block's samples are after lost packets: silence in the place of those.
    #[test]
    fn a_gap_is_silence_in_its_place() {
        let mut filling = Filling::new(2, 3);
        assert!(!filling.packet(10, &[0.5; 4]));
        filling.gap(2, 14);
        assert!(!filling.packet(14, &[0.25; 4]));
        let first = [0.5, 0.5, 0.5, 0.5, 0.0, 0.0];
        let second = [0.0, 0.0, 0.25, 0.25, 0.25, 0.25];
        assert_eq!(filling.whole(0, 3), Some((10, &first[..])));
        assert_eq!(filling.whole(1, 3), Some((13, &second[..])));
        assert_eq!(filling.whole(2, 3), None);
        filling.let_go(1, 3);
        assert_eq!(filling.whole(0, 3), Some((13, &second[..])));
    }

    /// The stream's own clock keeps its name while its numbers go on, and has another each
    /// time it is begun anew: at a jump of the timestamps (on or back), at another sender,
    /// when it is far from now, and when its numbers go back after a quiet spell. No two
    /// blocks have the same numbers under one name.
    #[test]
    fn the_streams_clock_has_another_name_when_it_begins_anew() {
        let d = stream(0);
        let mut clock = MediaClock::new();
        let mut got: Vec<Account> = Vec::new();
        let mut run = |clock: &mut MediaClock, rtp: u32, ssrc: u32| {
            for k in 0..3 {
                got.push(clock.time(&d, rtp + k * 96, 96, ssrc, None).1);
            }
        };
        run(&mut clock, 100_000, 9);
        // 100 ms on, then 50 ms back.
        clock.jumped();
        run(&mut clock, 105_088, 9);
        clock.jumped();
        run(&mut clock, 102_976, 9);
        // Another sender, which counts from the same numbers.
        clock.start_over();
        run(&mut clock, 100_000, 10);
        // The same sender started again.
        clock.start_over();
        run(&mut clock, 100_000, 10);
        // Ten seconds on at once, with no block held to see the jump by.
        run(&mut clock, 580_000, 10);
        // A little back in the same way.
        run(&mut clock, 579_000, 10);
        let runs = got.as_chunks::<3>().0;
        assert_eq!(runs.len(), 7);
        for (n, run) in runs.iter().enumerate() {
            assert!(matches!(run[0].clock, Clock::Own(_)));
            for (k, a) in run.iter().enumerate() {
                assert_eq!(a.clock, run[0].clock, "{n} {k}");
                assert_eq!(a.first, run[0].first + 96 * k as i64, "{n} {k}");
                assert_eq!((a.rate, a.added_ns), (48_000, 2_000_000));
            }
            assert!(
                runs[..n].iter().all(|r| r[0].clock != run[0].clock),
                "{n}: a name used before"
            );
        }
        // Another receiver of the same stream has names of its own.
        let (_, other) = MediaClock::new().time(&d, 100_000, 96, 9, None);
        assert!(got.iter().all(|a| a.clock != other.clock));
    }

    /// A jump in the middle of a block: the block is numbered so that the sound after the
    /// jump has its own numbers, on a clock begun anew.
    #[test]
    fn a_jump_within_a_block_begins_the_streams_clock_anew() {
        let mut filling = Filling::new(1, 96);
        let mut clock = MediaClock::new();
        let sound = [0.5; 48];
        for packet in 0..3 {
            assert!(!filling.packet(1000 + packet * 48, &sound));
        }
        let before = accounts(&mut filling, &mut clock, None);
        // (48 samples held, from 1096.)
        assert!(filling.packet(6000, &sound));
        clock.jumped();
        let after = accounts(&mut filling, &mut clock, None);
        assert_eq!((before.len(), after.len()), (1, 1));
        assert_eq!((before[0].first, after[0].first), (1000, 6000 - 48));
        assert_ne!(before[0].clock, after[0].clock);
    }
}
