//! What an AES67 stream sends, taken from the sound engine by number.
//!
//! A stream's packets are the simplest card there is: the media clock says which sample a
//! packet begins with, so nothing has to be fitted. What arrives goes into rings at its
//! place on this machine's timeline, which is the media clock's ([`TimedSend`], on the
//! thread that receives). The packet whose first sample is `n` carries the samples from
//! `n` less the stream's delay on ([`PacketOut`], on the thread that sends). A source on
//! the site clock at the stream's rate thus goes out to the bit, and two streams of
//! sources on that clock line up.
//!
//! The delay is the one set for the stream, exactly. What the path needs is worked out and
//! told, but not followed: sound that comes too late is missing, covered and counted.

use crate::channels::TakeOver;
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::routing::{DelayMode, RoutePlayout};
use idn_sound::convert::Position;
use idn_sound::counted::Counted;
use idn_sound::dead::DeadTold;
use idn_sound::delay::{Delay, LearnSettings, Part};
use idn_sound::ends::NetIn;
use idn_sound::fit::FitSettings;
use idn_sound::needs::Needs;
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::{Reader, ring};
use idn_sound::still::Still;
use idn_sound::take::TakeSettings;
use idn_sound::time::{Account, Clock, Ns, Trip, length_ns, samples_up, start_of};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// A ring's least length in samples: 2.7 s at 96 kHz.
const RING: i64 = 1 << 18;
/// The longest delay a stream can have, in ms (the rings must hold it).
const MOST_MS: u32 = 5_000;
/// Allowed on top of what the path is known and found to need, in nanoseconds.
const SAFETY_NS: i64 = 300_000;
/// A delay that is found off by more than this (the clock stepped, packets were skipped)
/// is set right at once, with a cross-fade, in nanoseconds.
const SET_OFF_NS: i64 = 1_000_000;
/// A source that has sent nothing for this long is away, in nanoseconds: what is missing
/// from then on is a source that stopped, not sound lost on the way.
const AWAY_NS: i64 = 200_000_000;
/// Another clock here whose time goes on within this of the one before is the site's by
/// another leader, in nanoseconds: the packets' numbers go on, and so do the rings. (Less
/// than what [`NetIn`] takes for another time altogether.)
const NEAR_NS: i64 = 200_000_000;

/// The media clock's time now and whose clock it is: what the packets are timed by.
pub(super) fn now() -> (Ns, Clock) {
    match idn_open_protocol::node::clock::sound_clock() {
        Some(c) => (c.mapping.site(idn_open_protocol::ptp::mono_ns()), c.clock),
        None => (super::tai_now().0, Clock::Unlocked),
    }
}

/// A block for the stream.
pub(super) struct Block<'a, C> {
    /// Its place on the sample timeline; `None`: it is counted here.
    pub account: Option<&'a Account>,
    /// The round trip of the connection it came over (`AudioIn::trip`).
    pub trip: Option<Trip>,
    /// Its source's stamp, for the count.
    pub stamp: Option<Ns>,
    pub rate: u32,
    pub channels: &'a [C],
}

/// The side sound arrives at, and what both sides share.
pub(super) struct TimedSend {
    rate: u32,
    channels: usize,
    delay_ms: u32,
    /// The samples a packet has.
    per: usize,
    /// The receiving thread's own.
    rx: Mutex<Rx>,
    /// A playing end for the sending thread to take, whether there is one, and one that it
    /// is done with: let go of where memory may be freed.
    fresh: Mutex<Option<Playing>>,
    waiting: AtomicBool,
    back: Mutex<Option<Playing>>,
    needs: Needs,
    /// The network's dead moments.
    dead: DeadTold,
    /// When the sending thread stood still: what arrived meanwhile was not late on its way.
    still: Arc<Still>,
    /// When the last block arrived.
    heard_ns: AtomicI64,
    /// From here on the sending thread writes, for the state. The delay played; less than
    /// 0: nothing has played yet.
    played_ns: AtomicI64,
    missing: AtomicU64,
    concealed: AtomicU64,
    faded: AtomicU64,
    rises: AtomicU64,
}

#[derive(Default)]
struct Rx {
    counted: Counted,
    net: Option<NetIn>,
    /// How many of the source's channels the rings are for, and the clock here at the last
    /// block.
    made_for: Option<(usize, Clock)>,
    /// Whether the sending thread has a playing end for these rings.
    handed: bool,
}

/// The playing end of one set of rings.
struct Playing {
    player: Player,
    /// A packet's samples of each of its channels.
    rows: Vec<Vec<f32>>,
    seen: Seen,
}

/// A player's counts as last seen.
#[derive(Clone, Copy, Default)]
struct Seen {
    missing: u64,
    concealed: u64,
    faded: u64,
    rises: u64,
}

/// The side the packets are filled from. It takes no memory, waits for nothing and lets go
/// of nothing.
pub(super) struct PacketOut {
    shared: Arc<TimedSend>,
    playing: Option<Playing>,
    /// The one before, until it is faded out and can be handed back, and how far that is.
    before: Option<Playing>,
    over: TakeOver,
}

/// Both sides of a stream of `channels` channels at `rate`, `per` samples a packet, whose
/// sound goes out `delay_ms` after it was taken (at most [`MOST_MS`]).
pub(super) fn ends(
    rate: u32,
    channels: usize,
    per: usize,
    delay_ms: u32,
) -> (Arc<TimedSend>, PacketOut) {
    let shared = Arc::new(TimedSend {
        rate,
        channels,
        delay_ms: delay_ms.min(MOST_MS),
        per: per.max(1),
        rx: Mutex::default(),
        fresh: Mutex::default(),
        waiting: AtomicBool::new(false),
        back: Mutex::default(),
        needs: Needs::default(),
        dead: DeadTold::default(),
        still: Arc::default(),
        heard_ns: AtomicI64::new(0),
        played_ns: AtomicI64::new(-1),
        missing: AtomicU64::new(0),
        concealed: AtomicU64::new(0),
        faded: AtomicU64::new(0),
        rises: AtomicU64::new(0),
    });
    let out = PacketOut {
        shared: shared.clone(),
        playing: None,
        before: None,
        over: TakeOver::default(),
    };
    (shared, out)
}

impl TimedSend {
    fn delay_ns(&self) -> i64 {
        i64::from(self.delay_ms) * 1_000_000
    }

    /// The source was connected to again: it may be another program by now, whose sound lies
    /// otherwise against its stamps ([`Counted::another_connection`]).
    pub fn another_connection(&self) {
        self.rx.lock_ok().counted.another_connection();
    }

    /// A block has arrived at `now`, read from the media clock, which is `here`. Not on a
    /// sound card's thread: a source's first sound takes memory, and so does a change of
    /// its channels. Those that stay go on in the rings they have.
    pub fn arrived_at<C: AsRef<[f32]>>(&self, block: &Block<'_, C>, now: Ns, here: Clock) {
        // (What the sending thread let go of is freed here.)
        let done = self.back.lock_ok().take();
        drop(done);
        let used = block.channels.len().min(self.channels);
        if used == 0 || block.rate == 0 {
            return;
        }
        let mut rx = self.rx.lock_ok();
        let rx = &mut *rx;
        let account = match block.account {
            Some(account) => *account,
            None => {
                let channels = block.channels.iter();
                let len = channels.map(|c| c.as_ref().len()).min().unwrap_or(0);
                rx.counted.account(block.stamp, block.rate, len, now)
            }
        };
        let (before, on) = rx.made_for.unwrap_or((0, here));
        // (Another leader of the site's clock: the source finds its place by it as it goes on,
        // with what was learned of its way. In new rings its sound was silent until then, a
        // tenth of a second for one without numbers of the site's.)
        let since = now - Ns::from(self.heard_ns.load(Ordering::Relaxed));
        let goes_on = on == here || since.abs() <= Ns::from(NEAR_NS);
        if let Some(net) = &mut rx.net
            && goes_on
        {
            if before != used {
                let from: Vec<_> = (0..used).map(|c| (c < before).then_some(c)).collect();
                net.change_channels(&from);
                rx.handed = false;
            }
        } else {
            // (Another time here: the packets are numbered anew, and so are the rings.)
            let len = RING.max(2 * samples_up(self.delay_ns(), self.rate)) as usize;
            let mut net = NetIn::new(
                self.rate,
                (0..used).map(|_| ring(len).0).collect(),
                LearnSettings::default(),
                FitSettings::default(),
                TakeSettings::default(),
            );
            net.excused_by(self.still.clone());
            rx.net = Some(net);
            rx.handed = false;
        }
        rx.made_for = Some((used, here));
        let Some(net) = &mut rx.net else {
            return;
        };
        net.follow_trip(block.trip, now);
        net.arrived(&account, &block.channels[..used], now, here);
        // (A packet leaves when its first sample is due: its last must be there by then.)
        let needs = net
            .needs(now)
            .with(Part::Safety, SAFETY_NS)
            .with(Part::Block, length_ns(self.per as i64, self.rate));
        self.needs.tell(&needs, net.taken_anew());
        self.dead.tell(net.dead_moments());
        self.heard_ns.store(on_the_line(now), Ordering::Relaxed);
        if rx.handed || !net.wrote() {
            return;
        }
        let mut readers: Vec<_> = (0..used).filter_map(|c| net.reader(c)).collect();
        // One channel goes to the stream's first two.
        if readers.len() == 1 && self.channels > 1 {
            readers.push(readers[0].clone());
        }
        if let Some(playing) = self.playing(readers) {
            let untaken = self.fresh.lock_ok().replace(playing);
            self.waiting.store(true, Ordering::Release);
            drop(untaken);
        }
        rx.handed = true;
    }

    fn playing(&self, readers: Vec<Reader>) -> Option<Playing> {
        let settings = PlaySettings {
            jump_ns: SET_OFF_NS,
            most_ease_ns: SET_OFF_NS,
            ..PlaySettings::default()
        };
        let player = Player::new(Edge::Site, self.rate, self.rate, readers, settings)?;
        Some(Playing {
            rows: vec![vec![0.0; self.per]; player.channels()],
            player,
            seen: Seen::default(),
        })
    }

    /// How the stream's sound is played, and what went wrong. `None` until it has played.
    pub fn playout(&self) -> Option<RoutePlayout> {
        let played = self.played_ns.load(Ordering::Relaxed);
        let missing = self.missing.load(Ordering::Relaxed);
        let faded = self.faded.load(Ordering::Relaxed);
        (played >= 0).then(|| RoutePlayout {
            mode: DelayMode::Set(self.delay_ms),
            delay_ms: played as f64 / 1e6,
            needs_ms: self.needs.now().total_ns() as f64 / 1e6,
            missing_samples: missing,
            concealed: self.concealed.load(Ordering::Relaxed) + faded,
            concealed_ms: missing as f64 * 1e3 / f64::from(self.rate),
            faded_out: faded,
            rises: self.rises.load(Ordering::Relaxed),
            card_errors: 0,
        })
    }

    /// [`TimedSend::playout`] as a part of the status line.
    pub fn line(&self) -> String {
        let Some(p) = self.playout() else {
            return "sound engine: nothing sent yet".into();
        };
        let needs: Delay = self.needs.now();
        let dead = self.dead.now();
        format!(
            "sound engine: delay {:.2} ms{}, the path needs {:.2} ms (network {:.2}), missing {} samples, {} gaps covered ({:.1} ms, {} to silence), dead moments {} (the longest {:.0} ms)",
            p.delay_ms,
            if p.too_short() { " (TOO SHORT)" } else { "" },
            p.needs_ms,
            needs.part(Part::Network) as f64 / 1e6,
            p.missing_samples,
            p.concealed,
            p.concealed_ms,
            p.faded_out,
            dead.count,
            dead.longest_ms(),
        )
    }
}

impl PacketOut {
    /// The sending thread is about to fill a packet, at `now` on the media clock.
    pub fn called(&self, now: Ns) {
        let shared = &*self.shared;
        let packet_ns = length_ns(shared.per as i64, shared.rate);
        shared.still.called(now, packet_ns);
    }

    /// The sound of the packet whose first sample is media-clock sample `next`, its
    /// channels side by side.
    pub fn fill(&mut self, next: i64, packet: &mut [f32]) {
        packet.fill(0.0);
        let shared = &*self.shared;
        // (Only once the one before was handed back: there is room for one.)
        if self.before.is_none()
            && shared.waiting.load(Ordering::Acquire)
            // (Being put there this moment: taken at the next packet.)
            && let Some(mut fresh) = shared.fresh.try_lock_ok()
        {
            shared.waiting.store(false, Ordering::Release);
            if let Some(mut new) = fresh.take() {
                let old = self.playing.as_ref();
                let goes_on = old.is_some_and(|old| new.go_on_from(old));
                self.before = self.playing.replace(new);
                self.over = TakeOver::begin(goes_on, shared.rate);
            }
        }
        let channels = shared.channels.max(1);
        if let Some(playing) = &mut self.playing {
            if let Some(before) = &mut self.before
                && !self.over.is_over()
            {
                let hurry = shared.waiting.load(Ordering::Relaxed);
                self.over.look(&playing.player, &before.player, hurry);
                before.play(shared, next);
                playing.play(shared, next);
                let both = (&playing.player, &before.player);
                self.over.add_old(both, &before.rows, packet, channels);
                self.over.add_new(both, &playing.rows, packet, channels);
                self.over.played(packet.len() / channels);
            } else {
                playing.play(shared, next);
                playing.add(packet, channels);
            }
            playing.count(shared, next);
        }
        if self.before.is_some()
            && self.over.is_over()
            && let Some(mut back) = shared.back.try_lock_ok()
            && back.is_none()
        {
            *back = self.before.take();
        }
    }
}

impl Playing {
    /// Goes on where `old` is, if both play the same source: it then has another count of
    /// channels, and the first of them stays.
    fn go_on_from(&mut self, old: &Playing) -> bool {
        let goes_on = self.player.shares(0, &old.player, 0) && self.player.go_on_from(&old.player);
        if goes_on {
            self.seen = old.seen;
        }
        goes_on
    }

    /// Its sound for the packet whose first sample is `next`.
    fn play(&mut self, shared: &TimedSend, next: i64) {
        let heard = Position::new(next, 0.0);
        self.player.play(heard, shared.delay_ns(), &mut self.rows);
    }

    /// Adds that to the packet.
    fn add(&self, packet: &mut [f32], channels: usize) {
        for (c, row) in self.rows.iter().enumerate() {
            for (frame, x) in packet.chunks_exact_mut(channels).zip(row) {
                frame[c] += x;
            }
        }
    }

    /// Tells the state what has happened since the last packet.
    fn count(&mut self, shared: &TimedSend, next: i64) {
        let missing = self.player.missing(0).unwrap_or_default();
        let now = Seen {
            missing: missing.missing_samples,
            concealed: missing.concealed,
            faded: missing.faded_out,
            rises: self.player.stats().rises,
        };
        let seen = std::mem::replace(&mut self.seen, now);
        shared
            .played_ns
            .store(self.player.delay_ns().max(0), Ordering::Relaxed);
        let more = |to: &AtomicU64, now: u64, seen: u64| {
            if now > seen {
                to.fetch_add(now - seen, Ordering::Relaxed);
            }
        };
        more(&shared.concealed, now.concealed, seen.concealed);
        more(&shared.faded, now.faded, seen.faded);
        more(&shared.rises, now.rises, seen.rises);
        let silent = on_the_line(start_of(next, shared.rate))
            .saturating_sub(shared.heard_ns.load(Ordering::Relaxed));
        if silent < AWAY_NS {
            more(&shared.missing, now.missing, seen.missing);
        }
    }
}

/// A time on the timeline as an atomic holds it.
fn on_the_line(now: Ns) -> i64 {
    now.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aes67::{Encoding, decode, encode, parse_rtp, rtp_packet};

    const RATE: u32 = 48_000;
    /// A packet: 1 ms. A source's block: 10 ms.
    const PER: i64 = 48;
    const LEN: i64 = 480;
    /// The media clock's sample everything begins at.
    const BASE: i64 = 1_700_000_000 * 48_000;
    const SITE: Clock = Clock::Site(5);

    /// What a sample's value is, by its count from [`BASE`]: exact in 24 bits.
    fn value(n: i64) -> f32 {
        (n % 1_000_000 + 1) as f32 / 8_388_608.0
    }

    /// The packets of `packets` ms: each one's RTP timestamp and the samples of its first
    /// channel. `arrives` gives the ms after its last sample was taken at which block `b`
    /// comes, `put` hands it over.
    fn run(
        packets: i64,
        delay_ms: u32,
        arrives: impl Fn(i64) -> i64,
        put: impl Fn(&TimedSend, i64, Ns),
    ) -> (Arc<TimedSend>, Vec<(u32, Vec<f32>)>) {
        let (shared, mut out) = ends(RATE, 2, PER as usize, delay_ms);
        let mut sent = Vec::new();
        let (mut b, mut last) = (0i64, 0);
        for p in 0..packets {
            let next = BASE + p * PER;
            let now = start_of(next, RATE);
            loop {
                // (Those behind a late one wait for it.)
                let at = start_of(BASE + (b + 1) * LEN, RATE) + Ns::from(arrives(b)) * 1_000_000;
                let at = at.max(last);
                if at > now {
                    break;
                }
                last = at;
                put(&shared, b, at);
                b += 1;
            }
            let mut packet = vec![9.0f32; 2 * PER as usize];
            out.fill(next, &mut packet);
            let mut bytes = Vec::new();
            encode(&packet, Encoding::L24, &mut bytes);
            let rtp = rtp_packet(98, p as u16, next as u32, 1, &bytes);
            let rtp = parse_rtp(&rtp).expect("a packet");
            let mut got = Vec::new();
            decode(rtp.payload, Encoding::L24, &mut got);
            sent.push((rtp.timestamp, got.into_iter().step_by(2).collect()));
        }
        (shared, sent)
    }

    /// Hands over block `b` with its numbers on the site clock.
    fn numbered(shared: &TimedSend, b: i64, at: Ns) {
        let account = Account::taken(BASE + b * LEN, RATE, SITE);
        let row: Vec<f32> = (0..LEN).map(|i| value(b * LEN + i)).collect();
        let block = Block {
            account: Some(&account),
            trip: None,
            stamp: None,
            rate: RATE,
            channels: &[row],
        };
        shared.arrived_at(&block, at, SITE);
    }

    /// Whether packet `p` carries, to the bit, the samples that `delay_ms` before are the
    /// ones its timestamp names.
    fn exact(sent: &[(u32, Vec<f32>)], p: i64, delay_ms: i64) -> bool {
        let (timestamp, got) = &sent[p as usize];
        assert_eq!(*timestamp, (BASE + p * PER) as u32);
        let from = (p - delay_ms) * PER;
        got.iter()
            .enumerate()
            .all(|(i, x)| *x == value(from + i as i64))
    }

    /// Each packet carries the samples of its number less the delay, to the bit, also
    /// across a block that comes 8 ms later than the others but in time.
    #[test]
    fn packets_carry_the_samples_of_their_number_across_a_late_block() {
        let late = |b| if b == 100 { 9 } else { 1 };
        let (shared, sent) = run(2_000, 20, late, numbered);
        for p in 100..2_000 {
            assert!(exact(&sent, p, 20), "packet {p}");
        }
        let p = shared.playout().expect("it plays");
        assert_eq!((p.mode, p.delay_ms), (DelayMode::Set(20), 20.0));
        assert_eq!((p.missing_samples, p.concealed, p.rises), (0, 0, 0));
        assert!(p.needs_ms > 11.0, "{p:?}");
    }

    /// A block that comes 6 ms too late leaves a gap of that length, covered and counted.
    /// The packets after it carry the samples of their numbers as before.
    #[test]
    fn after_a_block_that_came_too_late_the_numbers_are_right_again() {
        let late = |b| if b == 100 { 16 } else { 1 };
        let (shared, sent) = run(2_000, 20, late, numbered);
        // (Block 100 is due from packet 1020 on and comes at packet 1026.)
        for p in (100..1_020).chain(1_060..2_000) {
            assert!(exact(&sent, p, 20), "packet {p}");
        }
        let p = shared.playout().expect("it plays");
        assert_eq!(p.missing_samples, 6 * PER as u64, "{p:?}");
        assert_eq!((p.concealed, p.rises), (1, 0), "{p:?}");
        assert!((p.concealed_ms - 6.0).abs() < 1e-9 && p.delay_ms == 20.0);
    }

    /// A sender without numbers is started again within a second, and its sound comes 25 ms
    /// later against its stamps than that of the program before. Told that it was connected
    /// to again, no more is needed than for one that has just begun; not told, all of it is
    /// taken for late.
    #[test]
    fn a_sender_started_again_is_not_late_against_the_one_before() {
        let network_ms = |told: bool| {
            let (shared, _out) = ends(RATE, 2, PER as usize, 40);
            for (began_ms, way_ms) in [(0, 12), (2_700, 37)] {
                if told && began_ms > 0 {
                    shared.another_connection();
                }
                for b in 0..200i64 {
                    let taken_ms = began_ms + b * 10;
                    let block = Block {
                        account: None,
                        trip: None,
                        stamp: Some(Ns::from(1_700_000_000_000 + taken_ms) * 1_000_000),
                        rate: RATE,
                        channels: &[vec![0.5f32; LEN as usize]],
                    };
                    let at = Ns::from(1_000_000 + taken_ms + way_ms) * 1_000_000;
                    shared.arrived_at(&block, at, SITE);
                }
            }
            shared.needs.now().part(Part::Network) as f64 / 1e6
        };
        let (told, not_told) = (network_ms(true), network_ms(false));
        assert!(told <= 10.0, "{told} ms");
        assert!(not_told > 20.0, "{not_told} ms");
    }

    /// A source without numbers goes out at the stream's delay, at even blocks, after a
    /// hole of 50 ms in its stamps and after they jumped by 2 s.
    #[test]
    fn a_source_without_numbers_is_counted_and_sent() {
        const RISE: f64 = 1.0 / 400_000.0;
        for (gap_ms, jump_ms, missing) in [
            (0, 0, 0..=0),
            (50, 0, 2_300..=2_900),
            (0, 2_000, 0..=9_000u64),
        ] {
            let what = format!("gap {gap_ms} ms, jump {jump_ms} ms");
            let of = |b: i64| if b >= 300 { (gap_ms, jump_ms) } else { (0, 0) };
            let put = |shared: &TimedSend, b: i64, at: Ns| {
                let (later, ahead) = of(b);
                let taken = b * LEN + later * PER;
                let row: Vec<f32> = (0..LEN)
                    .map(|i| ((taken + i) as f64 * RISE) as f32)
                    .collect();
                let block = Block {
                    account: None,
                    trip: None,
                    stamp: Some(Ns::from(b * 10 + later + ahead + 1) * 1_000_000),
                    rate: RATE,
                    channels: &[row],
                };
                shared.arrived_at(&block, at, SITE);
            };
            let (shared, sent) = run(6_000, 40, |b| 1 + of(b).0, put);
            for p in (2_000..2_900).chain(4_000..6_000) {
                let first = f64::from(sent[p as usize].1[0]) / RISE;
                let behind = p * PER - first.round() as i64;
                // 40 ms, and the 1 ms its blocks take to come, which nothing here can know.
                assert!(
                    (1_920..2_016).contains(&behind),
                    "{what}, packet {p}: {behind} behind"
                );
            }
            let p = shared.playout().expect("it plays");
            assert!(missing.contains(&p.missing_samples), "{what}: {p:?}");
        }
    }

    /// The site's clock gets another leader and later the first one back, whose time is the same
    /// or 1 ms on, as when the leading machine is started again. A source that is placed by its
    /// arrivals (one without numbers, one on a clock of its own) goes on: nothing is missing,
    /// its delay stays within that 1 ms, and what its way needs is not learned anew.
    #[test]
    fn another_leader_of_the_clock_is_not_heard() {
        const RISE: f64 = 1.0 / 800_000.0;
        const OTHER: Clock = Clock::Site(6);
        // (In blocks: the other one leads.)
        let other = 300..700;
        for own in [None, Some(Clock::Own(9))] {
            for on_ms in [0, 1] {
                let what = format!("{own:?}, {on_ms} ms on");
                // The least that was allowed for the way since the first change.
                let least = std::cell::Cell::new(i64::MAX);
                let put = |shared: &TimedSend, b: i64, at: Ns| {
                    let row: Vec<f32> = (0..LEN)
                        .map(|i| ((b * LEN + i) as f64 * RISE) as f32)
                        .collect();
                    let account = own.map(|clock| Account::taken(b * LEN, RATE, clock));
                    let block = Block {
                        account: account.as_ref(),
                        trip: None,
                        stamp: None,
                        rate: RATE,
                        channels: &[row],
                    };
                    let here = if other.contains(&b) { OTHER } else { SITE };
                    shared.arrived_at(&block, at, here);
                    if b >= other.start {
                        let way = shared.needs.now().part(Part::Network);
                        least.set(least.get().min(way));
                    }
                };
                // (Twice a block comes 15 ms late: that is what is learned.)
                let late = |b: i64| match b {
                    60 | 250 => 16,
                    b if other.contains(&b) => 1 + on_ms,
                    _ => 1,
                };
                let (shared, sent) = run(10_000, 40, late, put);
                for p in 1_000..10_000 {
                    let first = f64::from(sent[p as usize].1[0]) / RISE;
                    let behind = p * PER - first.round() as i64;
                    // 40 ms, and the 1 ms its blocks take to come.
                    assert!(
                        (1_900..2_100).contains(&behind),
                        "{what}, packet {p}: {behind} behind"
                    );
                }
                let p = shared.playout().expect("it plays");
                let gone = (p.missing_samples, p.concealed, p.rises);
                assert_eq!(gone, (0, 0, 0), "{what}: {p:?}");
                assert!(least.get() > 14_000_000, "{what}: {} ns", least.get());
            }
        }
    }

    /// The same with a source on the site's clock, whose numbers name the new leader from the
    /// same block on: each packet has its samples to the bit all the time.
    #[test]
    fn a_source_that_gets_another_leader_too_is_sent_to_the_bit() {
        let put = |shared: &TimedSend, b: i64, at: Ns| {
            let clock = Clock::Site(if (300..700).contains(&b) { 6 } else { 5 });
            let account = Account::taken(BASE + b * LEN, RATE, clock);
            let row: Vec<f32> = (0..LEN).map(|i| value(b * LEN + i)).collect();
            let block = Block {
                account: Some(&account),
                trip: None,
                stamp: None,
                rate: RATE,
                channels: &[row],
            };
            shared.arrived_at(&block, at, clock);
        };
        let (shared, sent) = run(10_000, 20, |_| 1, put);
        for p in 100..10_000 {
            assert!(exact(&sent, p, 20), "packet {p}");
        }
        let p = shared.playout().expect("it plays");
        assert_eq!((p.missing_samples, p.concealed, p.rises), (0, 0, 0));
    }

    /// Another clock whose time is another altogether: the source begins anew by it, and its
    /// sound is there again within a quarter of a second.
    #[test]
    fn a_clock_with_another_time_begins_the_source_anew() {
        let (shared, mut out) = ends(RATE, 2, PER as usize, 40);
        let mut packet = vec![0.0f32; 2 * PER as usize];
        for (clock, base) in [(Clock::Own(1), 100 * i64::from(RATE)), (SITE, BASE)] {
            for p in 0..1_000i64 {
                let next = base + p * PER;
                if p > 0 && p % 10 == 0 {
                    let block = Block {
                        account: None,
                        trip: None,
                        stamp: None,
                        rate: RATE,
                        channels: &[vec![0.25f32; LEN as usize]],
                    };
                    shared.arrived_at(&block, start_of(next, RATE), clock);
                }
                out.fill(next, &mut packet);
                assert!(
                    p < 250 || packet.iter().all(|x| (x - 0.25).abs() < 0.001),
                    "{clock:?}, packet {p}"
                );
            }
        }
    }

    /// A lone channel goes to the stream's first two. A source that gets a second channel and
    /// loses it again goes on in its first to the bit, packet by packet, and nothing is
    /// counted. The other fades from the one sound to the other once that has begun.
    #[test]
    fn a_change_of_channels_is_not_heard_in_the_one_that_stays() {
        let (shared, mut out) = ends(RATE, 2, PER as usize, 20);
        for p in 0..1_200i64 {
            let next = BASE + p * PER;
            if p > 0 && p % 10 == 0 {
                let b = p / 10 - 1;
                let account = Account::taken(BASE + b * LEN, RATE, SITE);
                let row: Vec<f32> = (0..LEN).map(|i| value(b * LEN + i)).collect();
                let halved = row.iter().map(|x| x / 2.0).collect();
                let two = [row, halved];
                let two_now = (50..80).contains(&b);
                let block = Block {
                    account: Some(&account),
                    trip: None,
                    stamp: None,
                    rate: RATE,
                    channels: if two_now { &two[..] } else { &two[..1] },
                };
                shared.arrived_at(&block, start_of(next, RATE), SITE);
            }
            let mut packet = vec![0.0f32; 2 * PER as usize];
            out.fill(next, &mut packet);
            if p < 100 {
                continue;
            }
            // (Block 50 is due from packet 520 on. That there is one channel again is known
            // with block 80, at packet 810.)
            let shares = match p {
                525..810 => 0.5..=0.5,
                520..525 | 810..815 => 0.499..=1.001,
                _ => 1.0..=1.0,
            };
            for (i, frame) in packet.as_chunks::<2>().0.iter().enumerate() {
                let x = value((p - 20) * PER + i as i64);
                assert_eq!(frame[0], x, "packet {p}");
                assert!(shares.contains(&(frame[1] / x)), "packet {p}: {frame:?}");
            }
        }
        assert!(out.before.is_none(), "handed back");
        let p = shared.playout().expect("it plays");
        assert_eq!((p.missing_samples, p.concealed, p.rises), (0, 0, 0));
        assert_eq!(p.delay_ms, 20.0);
    }

    /// Nothing comes in for 60 ms, three times, and then all of it. If the whole program stood
    /// still, its sending thread too, the path needs no more than before; if it was the network,
    /// that is learned.
    #[test]
    fn a_program_that_stands_still_is_no_slow_network() {
        for (program, learned_ms) in [(true, 11), (false, 70)] {
            let (shared, out) = ends(RATE, 2, PER as usize, 100);
            let mut b = 0i64;
            for ms in 0..20_000i64 {
                let stands = [6_000, 10_000, 14_000]
                    .iter()
                    .any(|s| (*s..*s + 60).contains(&ms));
                let now = start_of(BASE + ms * PER, RATE);
                if !(stands && program) {
                    out.called(now);
                }
                // (Each block of 10 ms comes 1 ms after its end.)
                while !stands && (b + 1) * 10 < ms {
                    numbered(&shared, b, now);
                    b += 1;
                }
            }
            let network = shared.needs.now().part(Part::Network);
            assert_eq!(network, learned_ms * 1_000_000, "the program: {program}");
        }
    }

    /// A source that stops is one gap, and what is missing long after is not counted.
    #[test]
    fn a_source_that_stops_is_one_gap() {
        let stop = |b| if b >= 100 { 1_000_000 } else { 1 };
        let (shared, sent) = run(3_000, 20, stop, numbered);
        let p = shared.playout().expect("it plays");
        assert_eq!((p.concealed, p.faded_out), (1, 1), "{p:?}");
        assert!(p.missing_samples < 10_000, "{p:?}");
        assert!(sent[2_900].1.iter().all(|x| *x == 0.0));
    }
}
