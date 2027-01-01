//! Talkers on pretend time: packets are handed in at the moments a list says, and a card
//! asks for 10 ms every 10 ms. Nothing sleeps.

use super::out::{Speaker, SpeakerSettings};
use super::*;
use crate::opus::{Encoder, EncoderConfig};

/// Where pretend time begins.
const T0: Ns = 1_000_000_000_000;
const SECOND: i64 = 1_000_000_000;
/// What the card asks for at once.
const ASKED: usize = 480;
/// 20 ms.
const PACKET: usize = 960;
const AMP: f64 = 0.4;

/// 500 Hz: a packet holds ten whole periods.
fn tone(seconds: f64) -> f64 {
    AMP * (std::f64::consts::TAU * 500.0 * seconds).sin()
}

/// Plain samples as a codec. What it makes up is its last packet again, which for the
/// test's tone is just what was lost.
#[derive(Default)]
struct Plain {
    last: Vec<f32>,
}

impl Decode for Plain {
    fn samples(&self, packet: &[u8]) -> Option<usize> {
        (!packet.is_empty()).then_some(packet.len() / 4)
    }

    fn decode(
        &mut self,
        p: Option<&[u8]>,
        fec: bool,
        samples: usize,
        out: &mut [Vec<f32>],
    ) -> bool {
        if let Some(p) = p
            && !fec
        {
            let (words, _) = p.as_chunks::<4>();
            self.last = words.iter().map(|w| f32::from_le_bytes(*w)).collect();
        }
        self.last.resize(samples, 0.0);
        for o in out {
            o.clone_from(&self.last);
        }
        true
    }
}

/// A packet on its way: when it comes, whose it is.
struct Sent {
    at: Ns,
    key: u32,
    seq: u32,
    packet: Vec<u8>,
}

/// A talker's packets `seqs`, spoken from `from` seconds on by a clock that runs `ppm` fast,
/// each as late as `late` says (ns) and none before the one ahead of it.
fn talk_of(
    key: u32,
    seqs: std::ops::Range<u32>,
    from: f64,
    ppm: f64,
    late: impl Fn(u32) -> i64,
) -> Vec<Sent> {
    let mut before = 0;
    let first = seqs.start;
    seqs.map(|seq| {
        let sample = |i: usize| {
            let n = (seq - first) as usize * PACKET + i;
            from + n as f64 / 48_000.0 / (1.0 + ppm * 1e-6)
        };
        let packet = (0..PACKET)
            .flat_map(|i| (tone(sample(i)) as f32).to_le_bytes())
            .collect();
        let at = T0 + (sample(PACKET) * 1e9).round() as Ns + Ns::from(late(seq));
        before = at.max(before);
        Sent {
            at: before,
            key,
            seq,
            packet,
        }
    })
    .collect()
}

/// Talkers and a card.
struct Bench<D> {
    talks: Vec<(u32, TalkIn<D>)>,
    speaker: Speaker<u32>,
    sent: std::iter::Peekable<std::vec::IntoIter<Sent>>,
    /// How far time has come, and for how much of it nothing ran.
    at: Ns,
    stood: Ns,
    /// All that was heard: sample `i` at `i / 48000` seconds.
    heard: Vec<f32>,
}

impl<D: Decode> Bench<D> {
    fn new(talkers: Vec<(u32, D)>, settings: TalkSettings, mut sent: Vec<Sent>) -> Self {
        sent.sort_by_key(|s| s.at);
        let mut speaker = Speaker::new(1, 48_000, SpeakerSettings::default());
        let mut talks = Vec::new();
        for (key, decoder) in talkers {
            let (mut into, out) = talk(decoder, 1, 48_000, settings).expect("a talker");
            into.excused_by(speaker.still());
            assert!(speaker.add(key, out, 1.0).is_none());
            talks.push((key, into));
        }
        Self {
            talks,
            speaker,
            sent: sent.into_iter().peekable(),
            at: T0,
            stood: 0,
            heard: Vec::new(),
        }
    }

    /// The program stands still for `ms`: the card, which held nothing, plays nothing
    /// meanwhile, and says so.
    fn stand_still(&mut self, ms: i64) {
        self.stood += Ns::from(ms * MS);
        self.at = T0 + self.stood + Ns::from(length_ns(self.heard.len() as i64, 48_000));
        self.speaker.card_fault();
    }

    /// On to `seconds` of sound from the start.
    fn run(&mut self, seconds: f64) {
        while (self.heard.len() as f64) < seconds * 48_000.0 {
            let now = T0 + self.stood + Ns::from(length_ns(self.heard.len() as i64, 48_000));
            // Packets as they come, and each talker looked at when it asks for it.
            loop {
                let packet = self.sent.peek().map(|s| s.at);
                let look = self.talks.iter().filter_map(|(_, t)| t.next_look(self.at));
                let look = look.min().map(|ns| self.at + Ns::from(ns.max(20_834)));
                let Some(at) = packet.into_iter().chain(look).min().filter(|at| *at <= now) else {
                    break;
                };
                self.at = at;
                while let Some(s) = self.sent.next_if(|s| s.at <= at) {
                    for (key, talk) in &mut self.talks {
                        if *key == s.key {
                            talk.arrived(s.seq, s.packet.clone(), s.at);
                        }
                    }
                }
                for (_, talk) in &mut self.talks {
                    if talk.next_look(at) == Some(0) {
                        talk.tick(at);
                    }
                }
            }
            self.at = now;
            let mut block = [0.0f32; ASKED];
            self.speaker.pull(&mut [&mut block[..]], now, 0);
            self.heard.extend_from_slice(&block);
        }
    }

    /// The delay wanted and the delay played.
    fn delay(&self, key: u32) -> (Delay, i64) {
        let all = self
            .speaker
            .delays()
            .find(|d| d.0 == key)
            .expect("a talker");
        (all.1, all.2)
    }

    fn missing(&self, key: u32) -> u64 {
        let talker = self.speaker.talker(key).expect("a talker");
        talker
            .player()
            .missing(0)
            .expect("a channel")
            .missing_samples
    }

    /// What was heard between two moments.
    fn part(&self, from: f64, to: f64) -> &[f32] {
        &self.heard[(from * 48_000.0) as usize..(to * 48_000.0) as usize]
    }

    /// How far that is, at most, from the tone as it was spoken `delay_ns` before.
    fn off(&self, from: f64, to: f64, delay_ns: i64) -> f64 {
        let first = (from * 48_000.0) as usize;
        self.part(from, to)
            .iter()
            .enumerate()
            .map(|(i, x)| {
                let time = (first + i) as f64 / 48_000.0 - delay_ns as f64 * 1e-9;
                (f64::from(*x) - tone(time)).abs()
            })
            .fold(0.0, f64::max)
    }

    /// The largest change from one sample to the next.
    fn step(&self, from: f64, to: f64) -> f32 {
        self.part(from, to)
            .windows(2)
            .fold(0.0, |most, w| most.max((w[1] - w[0]).abs()))
    }

    /// The level of the quietest 10 ms.
    fn quietest(&self, from: f64, to: f64) -> f32 {
        self.part(from, to)
            .chunks(ASKED)
            .map(|c| (c.iter().map(|x| x * x).sum::<f32>() / c.len() as f32).sqrt())
            .fold(f32::MAX, f32::min)
    }
}

/// Nothing allowed for the network but what is learned.
fn nothing_ahead() -> TalkSettings {
    TalkSettings::handset((0, 2_000))
}

/// 30 ms allowed for the network all along.
fn thirty_ahead() -> TalkSettings {
    ahead(30)
}

/// `ms` allowed for the network all along.
fn ahead(ms: u32) -> TalkSettings {
    let s = TalkSettings::handset((ms, 2_000));
    TalkSettings {
        learn: LearnSettings {
            first_seconds: 1_000,
            ..s.learn
        },
        ..s
    }
}

fn plain(keys: &[u32]) -> Vec<(u32, Plain)> {
    keys.iter().map(|k| (*k, Plain::default())).collect()
}

/// Steady packets: the delay said is the sum of its parts, it is the delay played, and the
/// sound heard is the sound spoken that long before.
#[test]
fn a_steady_talker_is_heard_at_the_delay_that_is_said() {
    let sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(1.0);
    let missing = b.missing(1);
    b.run(3.0);
    let (said, played) = b.delay(1);
    assert_eq!(said.part(Part::Source), 20 * MS);
    assert_eq!(said.part(Part::Block), 10 * MS);
    assert!(said.part(Part::Network) < 1_000, "{said:?}");
    assert!((said.total_ns() - 32_633_333).abs() < 1_000, "{said:?}");
    assert!((played - said.total_ns()).abs() < 20_833, "{played}");
    let off = b.off(1.0, 3.0, said.total_ns());
    assert!(off < 0.01, "off by {off}");
    assert_eq!(b.missing(1), missing);
}

/// A talker whose clock runs 100 parts in a million fast for 20 s: 2 ms more sound than
/// time. It is followed: nothing missing, no jump, no step, and the delay stays as said.
#[test]
fn a_fast_talker_is_followed_without_a_step() {
    let sent = talk_of(1, 0..1_000, 0.0, 100.0, |_| 0);
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(0.5);
    let missing = b.missing(1);
    b.run(20.0);
    assert_eq!(b.missing(1), missing);
    let stats = b.speaker.talker(1).unwrap().player().stats();
    assert_eq!((stats.rises, stats.far_jumps), (0, 0));
    let step = b.step(0.5, 20.0);
    assert!(step < 0.028, "a step of {step}");
    let talk = &b.talks[0].1;
    assert!((talk.fit.ppm() + 100.0).abs() < 5.0, "{}", talk.fit.ppm());
    assert_eq!((talk.counters().stalls, talk.behind_ns()), (0, 0));
    let (said, played) = b.delay(1);
    assert!((played - said.total_ns()).abs() < 100_000, "{played}");
    let off = b.off(15.0, 20.0, said.total_ns());
    assert!(off < 0.05, "off by {off}");
}

/// One packet lost: the codec covers it in time, and it is counted.
#[test]
fn a_lost_packet_is_covered_and_counted() {
    let mut sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    sent.remove(75);
    let mut b = Bench::new(plain(&[1]), thirty_ahead(), sent);
    b.run(1.0);
    let missing = b.missing(1);
    b.run(3.0);
    assert_eq!(b.talks[0].1.counters().lost, 1);
    assert_eq!(b.missing(1), missing);
    let off = b.off(1.0, 3.0, b.delay(1).0.total_ns());
    assert!(off < 0.01, "off by {off}");
}

/// Three packets lost in a row with 20 ms allowed: each is made up by its own time, before
/// the card asks for it, so nothing is missing at the playing end and no moment is silent.
#[test]
fn three_lost_in_a_row_are_covered_at_their_time() {
    let mut sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    sent.drain(75..78);
    let mut b = Bench::new(plain(&[1]), ahead(20), sent);
    b.run(1.0);
    let missing = b.missing(1);
    b.run(3.0);
    let c = b.talks[0].1.counters();
    assert_eq!((c.lost, c.late, c.stalls), (3, 0, 0));
    assert_eq!(b.missing(1), missing);
    let off = b.off(1.0, 3.0, b.delay(1).0.total_ns());
    assert!(off < 0.01, "off by {off}");
}

/// A packet that comes after the one behind it, but before its own time: used, in order,
/// and not counted as lost.
#[test]
fn a_packet_out_of_order_is_played_if_it_is_in_time() {
    let mut sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    sent[75].at += Ns::from(25 * MS);
    // (What the codec makes up would be the packet before: this one is told apart.)
    let (words, _) = sent[75].packet.as_chunks::<4>();
    let half: Vec<u8> = words
        .iter()
        .flat_map(|w| (f32::from_le_bytes(*w) * 0.5).to_le_bytes())
        .collect();
    sent[75].packet = half;
    let mut b = Bench::new(plain(&[1]), thirty_ahead(), sent);
    b.run(1.0);
    let missing = b.missing(1);
    b.run(1.7);
    let c = b.talks[0].1.counters();
    assert_eq!((c.lost, c.late, c.duplicates), (0, 0, 0));
    assert_eq!(b.missing(1), missing);
    // Spoken from 1.5 s on, for 20 ms: five whole periods from its middle.
    let from = 1.505 + b.delay(1).0.total_ns() as f64 * 1e-9;
    let from = (from * 48_000.0) as usize;
    let own = &b.heard[from..from + ASKED];
    let level = (own.iter().map(|x| x * x).sum::<f32>() / ASKED as f32).sqrt();
    let half = (AMP / 2.0 / std::f64::consts::SQRT_2) as f32;
    assert!((level - half).abs() < 0.01, "not its own sound: {level}");
}

/// A packet that comes after its time was made up for: not played, counted late, and the
/// sound goes on at the same delay. With no other behind it, and with one.
#[test]
fn a_packet_after_its_cover_is_dropped_and_counted() {
    for (late, in_order) in [(15, true), (45, false)] {
        let mut sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
        sent[75].at += Ns::from(late * MS);
        let s = TalkSettings {
            // (No more allowed for the network than the start, whatever it does.)
            limits: (10, 10),
            ..ahead(10)
        };
        let mut b = Bench::new(plain(&[1]), s, sent);
        b.run(1.0);
        let missing = b.missing(1);
        b.run(3.0);
        let c = b.talks[0].1.counters();
        assert_eq!(c.late, 1, "{late} ms");
        assert_eq!(c.lost, u64::from(!in_order), "{late} ms");
        assert_eq!(b.missing(1), missing, "{late} ms");
        assert_eq!(b.talks[0].1.behind_ns(), 0, "{late} ms");
        let off = b.off(1.0, 3.0, b.delay(1).0.total_ns());
        assert!(off < 0.01, "{late} ms: off by {off}");
    }
}

/// With nothing allowed for the network a loss is made up for from its first sample too.
#[test]
fn a_loss_without_any_delay_is_covered_from_its_time() {
    let mut sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    sent.drain(75..77);
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(1.0);
    let missing = b.missing(1);
    b.run(3.0);
    assert_eq!(b.talks[0].1.counters().lost, 2);
    assert_eq!(b.missing(1), missing);
    let off = b.off(1.0, 3.0, b.delay(1).0.total_ns());
    assert!(off < 0.01, "off by {off}");
}

/// Half a second lost: the codec covers its start, then the sound fades out, is silent, and fades in again at the same
/// delay, with no step anywhere.
#[test]
fn a_long_loss_fades_out_and_back() {
    let mut sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    sent.drain(75..100);
    let mut b = Bench::new(plain(&[1]), thirty_ahead(), sent);
    b.run(3.0);
    assert_eq!(b.talks[0].1.counters().lost, 25);
    assert!(b.part(1.70, 2.02).iter().all(|x| *x == 0.0));
    let step = b.step(1.0, 3.0);
    assert!(step < 0.04, "a step of {step}");
    let off = b.off(2.1, 3.0, b.delay(1).0.total_ns());
    assert!(off < 0.01, "off by {off}");
}

/// Two talkers, one of them on a way that is 30 ms late now and then: each is heard at its
/// own delay, and the steady one's sound is bit for bit what it is alone.
#[test]
fn each_talker_has_a_delay_of_its_own() {
    let late = |seq: u32| if seq % 5 == 3 { 30 * MS } else { 0 };
    let steady = || talk_of(1, 0..500, 0.0, 0.0, |_| 0);
    let silent = |mut sent: Vec<Sent>| {
        sent.iter_mut().for_each(|s| s.packet.fill(0));
        sent
    };
    let run = |sent: Vec<Sent>| {
        let mut b = Bench::new(plain(&[1, 2]), nothing_ahead(), sent);
        b.run(10.0);
        b
    };
    let alone = run(steady());
    let mut both = steady();
    both.extend(silent(talk_of(2, 0..500, 0.0, 0.0, late)));
    let both = run(both);
    assert_eq!(alone.heard, both.heard);
    let mut other = silent(steady());
    other.extend(talk_of(2, 0..500, 0.0, 0.0, late));
    let other = run(other);
    for b in [&both, &other] {
        let (one, two) = (b.delay(1), b.delay(2));
        assert!(one.0.part(Part::Network) < 1_000, "{:?}", one.0);
        let learned = two.0.part(Part::Network) - 30 * MS;
        assert!(learned.abs() < 1_000, "{:?}", two.0);
        for (said, played) in [one, two] {
            assert!((played - said.total_ns()).abs() < 20_833, "{played}");
        }
    }
    let off = both.off(7.0, 10.0, both.delay(1).0.total_ns());
    assert!(off < 0.01, "the steady one off by {off}");
    let off = other.off(7.0, 10.0, other.delay(2).0.total_ns());
    assert!(off < 0.01, "the late one off by {off}");
}

/// A link that was dead for three seconds brings what it held at once: all of it is heard,
/// from then on without a hole, and it is caught up on; the network's part of the delay
/// has learned nothing from it.
#[test]
fn what_a_dead_link_held_is_heard_and_caught_up_on() {
    // Packets 50 to 199 all come when the last of them was spoken.
    let late = |seq: u32| match seq {
        50..200 => i64::from(199 - seq) * 20 * MS,
        _ => 0,
    };
    let sent = talk_of(1, 0..1_200, 0.0, 0.0, late);
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(4.05);
    let talk = &b.talks[0].1;
    assert!(talk.behind_ns() > 2 * SECOND, "{}", talk.behind_ns());
    assert!(talk.waiting(), "not all decoded at once");
    // (A little past the last packet, which is spoken up to the 24th second.)
    b.run(24.1);
    let talk = &b.talks[0].1;
    let c = talk.counters();
    assert_eq!((c.packets, c.lost, c.dropped), (1_200, 0, 0));
    assert!(!talk.waiting());
    assert!(talk.behind_ns() <= 120 * MS, "{}", talk.behind_ns());
    let level = b.quietest(4.1, 24.0);
    assert!(level > 0.2, "a hole: {level}");
    assert!(b.delay(1).0.part(Part::Network) < MS);
}

/// How late packet `seq` is on a link that stands still for 100 ms every 400 ms, from 1.2 s
/// until 61.2 s: what it held comes at once.
fn held_again_and_again(seq: u32) -> i64 {
    match seq {
        60..3_060 if seq % 20 < 5 => i64::from(5 - seq % 20) * 20 * MS,
        _ => 0,
    }
}

/// A link that stands still for 100 ms every 400 ms, for a minute: after a few times the
/// delay covers it, and from there on each word is heard at the same delay with nothing
/// missing. When it is over the delay is let go of as any other that was learned.
#[test]
fn a_link_held_again_and_again_is_learned() {
    let sent = talk_of(1, 0..3_800, 0.0, 0.0, held_again_and_again);
    let mut s = nothing_ahead();
    s.learn.window_s = 10;
    let mut b = Bench::new(plain(&[1]), s, sent);
    b.run(5.0);
    let (missing, was) = (b.missing(1), *b.talks[0].1.counters());
    b.run(61.0);
    let (said, _) = b.delay(1);
    let learned = said.part(Part::Network) - 100 * MS;
    assert!(learned.abs() < 100_000, "{said:?}");
    let talk = &b.talks[0].1;
    let c = talk.counters();
    assert_eq!((c.stalls, c.lost, c.late), (was.stalls, was.lost, was.late));
    // What the link held is part of the delay that was learned, not on top of it.
    assert_eq!(talk.behind_ns(), 0);
    assert!(!talk.at_most());
    assert_eq!(b.missing(1), missing);
    let off = b.off(6.0, 61.0, said.total_ns());
    assert!(off < 0.06, "off by {off}");
    // Ten seconds are remembered here.
    b.run(75.0);
    let (said, _) = b.delay(1);
    assert!(said.part(Part::Network) < MS, "{said:?}");
    assert_eq!(b.missing(1), missing);
}

/// The same with a pause of 100 ms between words, in which what waits is caught up on: the
/// next time the link stands still finds nothing that waits. So only the delay can cover
/// it, and does. For a handset and for a desk's input.
#[test]
fn a_link_held_again_and_again_is_learned_between_words() {
    for s in [nothing_ahead(), TalkSettings::desk((0, 2_000))] {
        let mut sent = talk_of(1, 0..600, 0.0, 0.0, held_again_and_again);
        for s in sent.iter_mut().filter(|s| (12..17).contains(&(s.seq % 20))) {
            s.packet.fill(0);
        }
        let mut b = Bench::new(plain(&[1]), s, sent);
        b.run(5.0);
        let (missing, stalls) = (b.missing(1), b.talks[0].1.counters().stalls);
        b.run(11.9);
        let learned = b.delay(1).0.part(Part::Network) - 100 * MS;
        assert!(learned.abs() < 100_000, "{learned}");
        assert_eq!(b.talks[0].1.counters().stalls, stalls);
        assert_eq!(b.missing(1), missing);
    }
}

/// Where no more than 60 ms may be allowed for the network, the delay goes that far and no
/// further, and the talker says that it is not enough.
#[test]
fn a_link_held_for_longer_than_is_allowed_says_so() {
    let sent = talk_of(1, 0..600, 0.0, 0.0, held_again_and_again);
    let settings = TalkSettings::handset((0, 60));
    let mut b = Bench::new(plain(&[1]), settings, sent);
    b.run(1.1);
    assert!(!b.talks[0].1.at_most());
    b.run(11.9);
    assert_eq!(b.delay(1).0.part(Part::Network), 60 * MS);
    let talk = &b.talks[0].1;
    assert!(talk.at_most());
    assert!(talk.counters().stalls > 10, "{:?}", talk.counters());
}

/// How late a packet is that is spoken by `ms` after the start and comes at the end of one of
/// the `stands`, if it is spoken in one: they begin at 2, 4 and 6 s and last for `long` ms.
fn at_the_end(ms: i64, long: i64) -> i64 {
    let ends = [2_000, 4_000, 6_000].map(|from| (from, from + long));
    let inside = ends.iter().find(|(from, to)| (*from..*to).contains(&ms));
    inside.map_or(0, |(_, to)| (to - ms) * MS)
}

/// The app stands still three times, the card with it, a little or so long that the card is
/// fitted afresh. Half a second after each the talker is played at the delay wanted, and
/// nothing is learned of its network.
#[test]
fn an_app_that_stands_still_does_not_add_to_the_delay() {
    for long in [60, 300] {
        let late = |seq: u32| at_the_end(i64::from(seq + 1) * 20, long);
        let sent = talk_of(1, 0..450, 0.0, 0.0, late);
        let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
        for k in 0..3 {
            // (In seconds of sound: the card's, which gets none while all stands still.)
            let sound = (2_000 * (k + 1) - long * k) as f64 / 1e3;
            b.run(sound);
            b.stand_still(long);
            b.run(sound + 0.5);
            let (said, played) = b.delay(1);
            let off = played - said.total_ns();
            assert!(off.abs() < 2 * MS, "{long} ms: off by {off} ns, {said:?}");
            assert!(said.part(Part::Network) < 2 * MS, "{long} ms: {said:?}");
        }
    }
}

/// The same packets on a link that stood still while the app did not: learned as ever.
#[test]
fn a_link_that_stands_still_is_learned_with_a_card_that_goes_on() {
    let late = |seq: u32| at_the_end(i64::from(seq + 1) * 20, 60);
    let sent = talk_of(1, 0..450, 0.0, 0.0, late);
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(7.0);
    let network = b.delay(1).0.part(Part::Network);
    assert!(network > 30 * MS, "{network}");
}

/// The talker stops for three seconds and goes on, the packets numbered as if nothing had
/// been: a new talk at the same delay, not three seconds of lateness.
#[test]
fn a_pause_is_not_lateness() {
    let mut sent = talk_of(1, 0..50, 0.0, 0.0, |_| 0);
    sent.extend(talk_of(1, 50..150, 4.0, 0.0, |_| 0));
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(5.9);
    let c = b.talks[0].1.counters();
    assert_eq!((c.lost, c.stalls, c.late), (0, 0, 0));
    assert_eq!(b.talks[0].1.behind_ns(), 0);
    let (said, _) = b.delay(1);
    // (The new talk's place is found to the sample.)
    assert!((said.total_ns() - 32_633_333).abs() < 50_000, "{said:?}");
    let off = b.off(5.0, 5.9, said.total_ns());
    assert!(off < 0.06, "off by {off}");
}

/// Numbers seen already, too old, or counted from 0 again.
#[test]
fn packets_that_come_again_are_not_played_again() {
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), Vec::new());
    let talk = &mut b.talks[0].1;
    let mut again = 0;
    for s in talk_of(1, 0..50, 0.0, 0.0, |_| 0) {
        if s.seq == 40 {
            continue;
        }
        talk.arrived(s.seq, s.packet.clone(), s.at);
        if s.seq % 10 == 5 {
            talk.arrived(s.seq, s.packet, s.at);
            again += 1;
        }
    }
    let c = *talk.counters();
    assert_eq!((c.packets, c.duplicates, c.lost), (49, again, 1));
    // One that was given up on.
    let packet = vec![0; PACKET * 4];
    talk.arrived(40, packet.clone(), T0 + Ns::from(SECOND));
    assert_eq!(talk.counters().late, 1);
    // A replay that ended, and one that begins.
    talk.end();
    talk.arrived(0, packet, T0 + Ns::from(SECOND) + Ns::from(20 * MS));
    let c = *talk.counters();
    assert_eq!((c.packets, c.lost, c.late), (50, 1, 1));
}

/// Packets of 10 ms are heard 10 ms sooner than those of 20 ms, and as well.
#[test]
fn packets_of_10_ms_are_heard_sooner() {
    let mut sent = Vec::new();
    for s in talk_of(1, 0..100, 0.0, 0.0, |_| 0) {
        let (first, second) = s.packet.split_at(s.packet.len() / 2);
        for (i, half) in [first, second].into_iter().enumerate() {
            sent.push(Sent {
                at: s.at - Ns::from(if i == 0 { 10 * MS } else { 0 }),
                key: s.key,
                seq: s.seq * 2 + i as u32,
                packet: half.to_vec(),
            });
        }
    }
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(1.9);
    let (said, _) = b.delay(1);
    assert_eq!(said.part(Part::Source), 10 * MS);
    assert!((said.total_ns() - 22_633_333).abs() < 1_000, "{said:?}");
    let off = b.off(1.0, 1.9, said.total_ns());
    assert!(off < 0.01, "off by {off}");
    assert_eq!(b.talks[0].1.counters().lost, 0);
}

/// A talk of 100 ms where 200 are allowed for the network: heard, all of it, at its delay.
#[test]
fn a_talk_shorter_than_its_delay_is_heard() {
    let sent = talk_of(1, 0..5, 0.0, 0.0, |_| 0);
    let mut b = Bench::new(plain(&[1]), ahead(200), sent);
    b.run(0.5);
    let (said, _) = b.delay(1);
    assert_eq!(said.part(Part::Network), 200 * MS);
    // (Without the ends, where it fades.)
    let begins = said.total_ns() as f64 * 1e-9;
    let off = b.off(begins + 0.02, begins + 0.09, said.total_ns());
    assert!(off < 0.06, "off by {off}");
}

/// The packets' numbers go past the most there is and on from 0: nothing is lost or late.
#[test]
fn numbers_that_wrap_play_in_order() {
    let mut sent = talk_of(1, 0..100, 0.0, 0.0, |_| 0);
    for s in &mut sent {
        s.seq = s.seq.wrapping_sub(60);
    }
    let mut b = Bench::new(plain(&[1]), nothing_ahead(), sent);
    b.run(1.9);
    let c = b.talks[0].1.counters();
    assert_eq!((c.lost, c.late, c.duplicates, c.dropped), (0, 0, 0, 0));
    let off = b.off(1.0, 1.9, b.delay(1).0.total_ns());
    assert!(off < 0.01, "off by {off}");
}

/// A desk's input whose link was dead for a second and a half gets what it held at once: it
/// is back near live at once, and what still waits is caught up on with sound all along.
#[test]
fn a_burst_after_a_drop_comes_back_down() {
    // Packets 50 to 124 all come when the last of them was spoken.
    let late = |seq: u32| match seq {
        50..125 => i64::from(124 - seq) * 20 * MS,
        _ => 0,
    };
    let sent = talk_of(1, 0..250, 0.0, 0.0, late);
    let mut b = Bench::new(plain(&[1]), TalkSettings::desk((40, 300)), sent);
    b.run(2.6);
    let hard = i64::from(DESK_HARD_EXCESS_MS) * MS;
    let behind = b.talks[0].1.behind_ns();
    assert!(behind < hard, "{behind}");
    b.run(4.9);
    let behind = b.talks[0].1.behind_ns();
    assert!(behind <= i64::from(DESK_SPLICE_EXCESS_MS) * MS, "{behind}");
    assert_eq!(b.talks[0].1.counters().lost, 0);
    let level = b.quietest(3.0, 4.9);
    assert!(level > 0.2, "a hole: {level}");
}

/// One packet comes 30 ms late in the talker's first second and none after it: once that is
/// known not to be needed, a desk's input is played at once at the delay wanted, and a handset
/// catches up on it by a hundredth, for nothing said is left out there. Neither has a hole.
#[test]
fn what_was_late_at_the_start_only_is_let_go_of() {
    let desk = TalkSettings::desk((0, 2_000));
    for (s, at_once) in [(desk, true), (nothing_ahead(), false)] {
        let late = |seq: u32| if seq == 25 { 30 * MS } else { 0 };
        let mut b = Bench::new(plain(&[1]), s, talk_of(1, 0..400, 0.0, 0.0, late));
        let over = |b: &Bench<Plain>| {
            let (said, played) = b.delay(1);
            played - said.total_ns()
        };
        b.run(1.9);
        let (missing, before) = (b.missing(1), over(&b));
        assert!((25 * MS..35 * MS).contains(&before), "{before} ns too long");
        b.run(2.4);
        let after = over(&b);
        if at_once {
            assert!(after.abs() < MS, "{after} ns too long");
        } else {
            assert!((15 * MS..before - MS).contains(&after), "{after} ns");
        }
        b.run(7.0);
        let after = over(&b);
        assert!(after.abs() < MS, "{after} ns too long");
        assert_eq!(b.missing(1), missing);
        let level = b.quietest(1.9, 7.0);
        assert!(level > 0.2, "a hole: {level}");
    }
}

/// Less allowed for the network while a talker is heard: a desk's input is there at once.
#[test]
fn lower_limits_are_gone_to_at_once_on_a_desk() {
    let sent = talk_of(1, 0..150, 0.0, 0.0, |_| 0);
    let mut b = Bench::new(plain(&[1]), TalkSettings::desk((60, 2_000)), sent);
    b.run(1.0);
    let (missing, longer) = (b.missing(1), b.delay(1).1);
    let now = b.at;
    b.talks[0].1.set_limits((10, 2_000), now);
    b.run(1.2);
    let (said, played) = b.delay(1);
    assert_eq!(said.part(Part::Network), 10 * MS);
    assert!((played - said.total_ns()).abs() < MS, "{played} ns");
    assert!((longer - played - 50 * MS).abs() < MS, "{longer}, {played}");
    b.run(2.9);
    assert_eq!(b.missing(1), missing);
}

/// Real Opus packets, one lost: heard at their level all along.
#[test]
fn opus_packets_are_heard_and_a_lost_one_covered() {
    let mut coder = Encoder::new(EncoderConfig::handset(48_000, 10)).unwrap();
    let mut sent = talk_of(1, 0..100, 0.0, 0.0, |_| 0);
    for s in &mut sent {
        let (words, _) = s.packet.as_chunks::<4>();
        let pcm: Vec<f32> = words.iter().map(|w| f32::from_le_bytes(*w)).collect();
        s.packet = coder.encode(&pcm).unwrap().to_vec();
    }
    sent.remove(60);
    let decoder = Decoder::new(false).unwrap();
    let mut b = Bench::new(vec![(1, decoder)], thirty_ahead(), sent);
    b.run(2.0);
    assert_eq!(b.talks[0].1.counters().lost, 1);
    let level = b.quietest(0.5, 1.9);
    assert!(level > 0.1, "a hole: {level}");
}
