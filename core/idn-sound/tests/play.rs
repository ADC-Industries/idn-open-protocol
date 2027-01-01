//! The playing end: the delay it says is the delay that is heard, and a change of delay
//! is never a step.
//!
//! In every test the ring holds only what a real path would have delivered by then:
//! the samples that are due at the wanted delay, and not one more. A player that reads
//! further ahead than it may finds them missing, and that is counted.

use idn_sound::convert::Position;
use idn_sound::play::{Edge, PlaySettings, Player};
use idn_sound::ring::{Writer, ring};
use idn_sound::time::{length_ns, samples_up};
use std::f64::consts::TAU;

const RATE: u32 = 48_000;
const BLOCK: usize = 64;
const MS: i64 = 1_000_000;

/// Noise in which every sample follows from its own number.
fn noise(n: i64) -> f32 {
    let mut z = (n as u64).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    (z >> 40) as f32 / (1u64 << 24) as f32 - 0.5
}

/// A 440 Hz tone at half height.
fn tone(n: i64) -> f32 {
    (0.5 * (TAU * 440.0 * n as f64 / f64::from(RATE)).sin()) as f32
}

/// The largest bend in the sound: how far a sample lies from the middle of its two
/// neighbours, doubled. A step of any size shows here at about its own size.
fn roughest(tape: &[f32]) -> f32 {
    tape.windows(3)
        .map(|w| (w[2] - 2.0 * w[1] + w[0]).abs())
        .fold(0.0, f32::max)
}

/// The most a 440 Hz tone at half height bends by itself, and with a cross-fade of a
/// few milliseconds over it.
const TONE_BEND: f32 = 0.004;

/// A path on the site clock: a source, a ring, a player, and the tape of what it played.
struct Path {
    writer: Writer,
    player: Player,
    sound: fn(i64) -> f32,
    /// The number at which the next block is heard.
    heard: i64,
    /// The numbers below this have arrived.
    arrived: i64,
    tape: Vec<f32>,
    /// The number at which the tape's first sample was heard.
    tape_from: i64,
}

impl Path {
    fn new(sound: fn(i64) -> f32) -> Self {
        let (writer, reader) = ring(1 << 16);
        let player = Player::new(
            Edge::Site,
            RATE,
            RATE,
            vec![reader],
            PlaySettings::default(),
        )
        .expect("a player");
        let heard = 1_000_000;
        Self {
            writer,
            player,
            sound,
            heard,
            arrived: heard - 40_000,
            tape: Vec::new(),
            tape_from: heard,
        }
    }

    /// Plays for `seconds` at `delay_ns`. Sound arrives just in time for that delay.
    fn run(&mut self, seconds: f64, delay_ns: i64) {
        let blocks = (seconds * f64::from(RATE) / BLOCK as f64).round() as usize;
        for _ in 0..blocks {
            self.block(delay_ns, |_| false);
        }
    }

    fn block(&mut self, delay_ns: i64, lost: impl Fn(i64) -> bool) {
        self.block_fed(delay_ns, delay_ns, lost);
    }

    /// A block played at `delay_ns`, while sound arrives just in time for `fed_ns`.
    fn block_fed(&mut self, fed_ns: i64, delay_ns: i64, lost: impl Fn(i64) -> bool) {
        let due = self.heard + BLOCK as i64 - samples_up(fed_ns, RATE);
        while self.arrived < due {
            if !lost(self.arrived) {
                self.writer
                    .write(self.arrived, &[(self.sound)(self.arrived)]);
            }
            self.arrived += 1;
        }
        let mut out = [0.0f32; BLOCK];
        self.player.play(
            Position::new(self.heard, 0.0),
            delay_ns,
            &mut [&mut out[..]],
        );
        self.tape.extend_from_slice(&out);
        self.heard += BLOCK as i64;
    }

    /// How many of the last `count` samples played are not the source's sample `delay`
    /// earlier, bit for bit.
    fn wrong_at_the_end(&self, count: usize, delay: i64) -> usize {
        let from = self.tape.len() - count;
        (from..self.tape.len())
            .filter(|&i| {
                let n = self.tape_from + i as i64 - delay;
                self.tape[i] != (self.sound)(n)
            })
            .count()
    }

    fn missing(&self) -> u64 {
        self.player.missing(0).expect("a channel").missing_samples
    }
}

#[test]
fn on_the_site_clock_every_sample_is_copied_at_its_delay() {
    let mut path = Path::new(noise);
    // 4.3 ms: 207 samples, rounded up.
    path.run(10.0, 4_300_000);
    assert_eq!(path.player.delay_samples(), 207.0);
    assert_eq!(path.player.delay_ns(), 4_312_500);
    assert!(!path.player.converts());
    assert_eq!(path.player.look_ahead_ns(), 0);
    // All but the fade-in of the first few milliseconds.
    assert_eq!(path.wrong_at_the_end(10 * RATE as usize - 240, 207), 0);
    assert_eq!(path.missing(), 0);
    assert_eq!(path.player.stats(), Default::default());
}

#[test]
fn a_longer_delay_is_taken_at_once_and_without_a_step() {
    let mut path = Path::new(tone);
    path.run(1.0, 5 * MS);
    path.run(1.0, 12 * MS);
    let stats = path.player.stats();
    assert_eq!((stats.rises, stats.eases, stats.sheds), (1, 0, 0));
    assert_eq!(path.player.delay_samples(), 576.0);
    // From a few milliseconds after the change on, the sound of 12 ms ago, bit for bit.
    assert_eq!(path.wrong_at_the_end(RATE as usize - 480, 576), 0);
    // And in between the tone only bends as a tone does.
    let bend = roughest(&path.tape[480..]);
    assert!(bend < TONE_BEND, "{bend}");
    // Nothing was read that had not arrived.
    assert_eq!(path.missing(), 0);
}

/// A shorter delay that is to be there at once is, on either edge: the player moves on in
/// the sound with one cross-fade and no step.
#[test]
fn a_shorter_delay_is_taken_at_once_when_told_so() {
    for edge in [Edge::Site, Edge::Foreign] {
        let (writer, reader) = ring(1 << 16);
        let settings = PlaySettings::default();
        let player = Player::new(edge, RATE, RATE, vec![reader], settings).expect("a player");
        let mut path = Path {
            writer,
            player,
            ..Path::new(tone)
        };
        // (All that the shorter delay needs is here.)
        let mut play = |delay_ns: i64| {
            for _ in 0..RATE as usize / BLOCK {
                path.block_fed(10 * MS, delay_ns, |_| false);
            }
            path.player.at_once();
            let off = path.player.delay_ns() - delay_ns;
            assert!(off.abs() < 25_000, "{edge:?}: {off} ns from {delay_ns}");
        };
        play(60 * MS);
        play(20 * MS);
        let stats = path.player.stats();
        assert_eq!((stats.far_jumps, stats.eases, stats.sheds), (1, 0, 0));
        assert_eq!((stats.rises, path.missing()), (0, 0), "{edge:?}");
        let bend = roughest(&path.tape[480..]);
        // (The two sounds may be against each other here: twice the bend, and no step.)
        assert!(bend < 2.0 * TONE_BEND, "{edge:?}: {bend}");
    }
}

/// A rise that is wanted before the sound comes later (what was learned of the way here
/// says more may be needed) is sound that is already here: it is played a little
/// slower until the delay is there, and the tone keeps its height all the way.
#[test]
fn a_little_longer_delay_is_moved_to_slowly_and_the_tone_keeps_its_height() {
    let mut path = Path::new(tone);
    path.run(1.0, 5 * MS);
    assert_eq!(path.player.delay_samples(), 240.0);
    // 0.27 ms more: 13 samples, a thousandth slower for 13,000 samples.
    let blocks = RATE as usize / BLOCK;
    for _ in 0..blocks {
        path.block_fed(5 * MS, 5 * MS + 270_000, |_| false);
    }
    let stats = path.player.stats();
    assert_eq!((stats.rises, stats.slow_rises), (0, 1));
    assert_eq!(path.player.delay_samples(), 253.0);
    assert_eq!(path.missing(), 0);
    // After the move the sound of 253 samples ago, bit for bit.
    assert_eq!(path.wrong_at_the_end(RATE as usize / 2, 253), 0);
    // During it: each sample is the tone at a delay between the two, so no step, and
    // over any 5 ms the height is the tone's.
    let moved = &path.tape[RATE as usize - 480..];
    let bend = roughest(moved);
    assert!(bend < TONE_BEND, "{bend}");
    for (i, piece) in moved.as_chunks::<240>().0.iter().enumerate() {
        let high = piece.iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!((0.497..0.501).contains(&high), "{high} in piece {i}");
    }
    // The delay said on the way is between the two.
    let mut path = Path::new(tone);
    path.run(1.0, 5 * MS);
    for _ in 0..blocks / 8 {
        path.block_fed(5 * MS, 5 * MS + 270_000, |_| false);
    }
    let on_the_way = path.player.delay_samples();
    assert!(on_the_way > 245.0 && on_the_way < 247.0, "{on_the_way}");
}

/// The same rise when the sound at the place played has not arrived: there is nothing
/// to play slower, and the delay is taken at once.
#[test]
fn a_little_longer_delay_is_taken_at_once_when_the_sound_is_late() {
    let mut path = Path::new(tone);
    path.run(1.0, 5 * MS);
    path.run(1.0, 5 * MS + 270_000);
    let stats = path.player.stats();
    assert_eq!((stats.rises, stats.slow_rises), (1, 0));
    assert_eq!(path.player.delay_samples(), 253.0);
    assert_eq!(path.wrong_at_the_end(RATE as usize - 480, 253), 0);
}

/// The tone, which fades out after 26 s, is silent for a fifth of a second and fades in
/// again.
fn tone_with_a_rest(n: i64) -> f32 {
    let at = (n - 1_000_000 - 26 * i64::from(RATE)) as f64;
    let fade = 2_400.0;
    let rest = 9_600.0;
    let down = (at / fade).clamp(0.0, 1.0);
    let up = ((at - fade - rest) / fade).clamp(0.0, 1.0);
    let height = 0.5 + 0.5 * (std::f64::consts::PI * down).cos();
    let back = 0.5 - 0.5 * (std::f64::consts::PI * up).cos();
    (f64::from(tone(n)) * (height + back)) as f32
}

#[test]
fn a_shorter_delay_is_moved_to_slowly_and_the_rest_is_taken_in_a_quiet_moment() {
    let mut path = Path::new(tone_with_a_rest);
    path.run(0.5, 25 * MS);
    assert_eq!(path.player.delay_samples(), 1_200.0);

    // 5 ms is wanted now. The player moves there through the converter, a millisecond
    // a second.
    path.run(10.0, 5 * MS);
    assert!(path.player.converts());
    let half_way = path.player.delay_ns();
    assert!(
        (14_900_000..15_100_000).contains(&half_way),
        "{half_way} ns after 10 s"
    );
    path.run(15.0, 5 * MS);
    // It has stopped one look-ahead (64 samples) above, on a whole sample, and copies.
    assert!(!path.player.converts());
    assert_eq!(path.player.delay_samples(), 240.0 + 64.0);
    assert_eq!(path.wrong_at_the_end(RATE as usize, 304), 0);
    let stats = path.player.stats();
    assert_eq!((stats.rises, stats.eases, stats.sheds), (0, 1, 0));

    // The sound rests: the remaining 64 samples go.
    path.run(1.0, 5 * MS);
    let stats = path.player.stats();
    assert_eq!((stats.rises, stats.eases, stats.sheds), (0, 1, 1));
    assert_eq!(path.player.delay_samples(), 240.0);
    assert_eq!(path.wrong_at_the_end(RATE as usize / 4, 240), 0);

    // In all of it no step, and nothing read that had not arrived.
    let bend = roughest(&path.tape[480..]);
    assert!(bend < TONE_BEND, "{bend}");
    assert_eq!(path.missing(), 0);
}

#[test]
fn a_small_change_waits_while_there_is_sound() {
    let mut path = Path::new(tone);
    path.run(1.0, 5 * MS);
    // A fifth of a millisecond less: not worth a move, and no quiet moment comes.
    path.run(5.0, 4_800_000);
    assert_eq!(path.player.delay_samples(), 240.0);
    assert_eq!(path.player.stats(), Default::default());
    assert_eq!(path.wrong_at_the_end(5 * RATE as usize, 240), 0);
}

#[test]
fn lost_sound_is_covered_and_counted() {
    let mut path = Path::new(tone);
    path.run(1.0, 5 * MS);
    // 3 ms never arrive.
    let gap = path.arrived + 1_000..path.arrived + 1_144;
    for _ in 0..RATE as usize / BLOCK {
        path.block(5 * MS, |n| gap.contains(&n));
    }
    let missing = path.player.missing(0).expect("a channel");
    assert_eq!((missing.missing_samples, missing.concealed), (144, 1));
    // The tone went on over the gap.
    let bend = roughest(&path.tape[480..]);
    assert!(bend < 2.0 * TONE_BEND, "{bend}");
    assert_eq!(path.wrong_at_the_end(RATE as usize / 2, 240), 0);
}

/// Two tones as a function of time, for outputs whose samples lie between the ring's.
fn chord(seconds: f64) -> f64 {
    0.4 * (TAU * 1_000.0 * seconds).sin() + 0.2 * (TAU * 7_310.0 * seconds + 1.0).sin()
}

/// Plays `seconds` through an output whose sample `m` is heard at the place
/// `start + m * pace` of a ring of `in_rate`, and gives the player and, for each output
/// sample of the last `tail` seconds, how far it is from the sound `delay_ns` before the
/// place it is heard.
fn foreign(
    edge: Edge,
    in_rate: u32,
    pace: f64,
    told_ppm: f64,
    seconds: f64,
    tail: f64,
) -> (Player, f64, i64) {
    let (mut writer, reader) = ring(1 << 16);
    let mut player =
        Player::new(edge, in_rate, RATE, vec![reader], PlaySettings::default()).expect("a player");
    player.set_drift(told_ppm);
    // 6 ms, a safety of 0.3 ms, and what the converter needs.
    let safety = 300_000;
    let arrives_ns = 6 * MS;
    let delay_ns = arrives_ns + safety + player.look_ahead_ns();
    let delay = delay_ns as f64 * 1e-9 * f64::from(in_rate);
    let start = 500_000.37;
    let total = (seconds * f64::from(RATE)) as usize / BLOCK * BLOCK;
    let from = total - (tail * f64::from(RATE)) as usize;
    let mut arrived = start as i64 - 40_000;
    let mut worst = 0.0f64;
    for first in (0..total).step_by(BLOCK) {
        let place = start + first as f64 * pace;
        // What has arrived: all that the last sample of this block needs at the delay
        // without the safety, the converter's look-ahead included.
        let last = place + (BLOCK - 1) as f64 * pace;
        let due = (last - arrives_ns as f64 * 1e-9 * f64::from(in_rate)).floor() as i64 + 1;
        while arrived < due {
            writer.write(
                arrived,
                &[chord(arrived as f64 / f64::from(in_rate)) as f32],
            );
            arrived += 1;
        }
        let mut out = [0.0f32; BLOCK];
        let heard = Position::new(place.floor() as i64, place.fract());
        player.play(heard, delay_ns, &mut [&mut out[..]]);
        if first >= from {
            for (i, x) in out.iter().enumerate() {
                let at = (place + i as f64 * pace - delay) / f64::from(in_rate);
                worst = worst.max((f64::from(*x) - chord(at)).abs());
            }
        }
    }
    (player, worst, delay_ns)
}

#[test]
fn a_card_on_its_own_clock_is_followed_and_the_delay_said_is_the_delay_heard() {
    for drift_ppm in [80.0, -80.0] {
        // Nobody tells the drift: the player finds it.
        let pace = 1.0 + drift_ppm * 1e-6;
        let (player, worst, delay_ns) = foreign(Edge::Foreign, RATE, pace, 0.0, 30.0, 10.0);
        assert!(player.converts());
        // What is heard is the sound of exactly that long ago: off by less than a
        // hundredth of a sample.
        assert!(worst < 2e-3, "{drift_ppm} ppm: off by {worst}");
        let off = player.delay_ns() - delay_ns;
        assert!(off.abs() < 200, "{drift_ppm} ppm: {off} ns");
        let stats = player.stats();
        assert_eq!((stats.rises, stats.far_jumps, stats.unmade), (0, 0, 0));
        // While it found the drift it never read what had not arrived.
        assert_eq!(player.missing(0).expect("a channel").missing_samples, 0);
    }
}

/// The delay falls while the card's own drift is being followed. The fall is no drift:
/// what was found of it stays right, the sound never runs past the delay wanted (it would
/// find sound missing that has not arrived), and at the end the delay heard is the delay
/// wanted. As the delay in force falls, slowly, and all at once.
#[test]
fn a_falling_delay_is_not_taken_for_drift() {
    let drift_ppm = -50.0;
    let pace = 1.0 + drift_ppm * 1e-6;
    let sample_ns = 1e9 / f64::from(RATE);
    for slowly in [true, false] {
        let (mut writer, reader) = ring(1 << 16);
        let settings = PlaySettings::default();
        let mut player =
            Player::new(Edge::Foreign, RATE, RATE, vec![reader], settings).expect("a player");
        let (long, short) = (40 * MS, 20 * MS);
        let start = 500_000.37;
        let mut arrived = start as i64 - 40_000;
        // 20 s to find the drift, 20 s of the fall, 30 s steady.
        for first in (0..70 * RATE as usize).step_by(BLOCK) {
            let place = start + first as f64 * pace;
            let seconds = first as f64 / f64::from(RATE);
            let fallen = if slowly {
                ((seconds - 20.0).clamp(0.0, 20.0) * MS as f64) as i64
            } else if seconds >= 20.0 {
                long - short
            } else {
                0
            };
            let delay_ns = long - fallen;
            // (All that the shorter delay needs is here.)
            let due = place as i64 + BLOCK as i64 - samples_up(short / 2, RATE);
            while arrived < due {
                writer.write(arrived, &[noise(arrived)]);
                arrived += 1;
            }
            let mut out = [0.0f32; BLOCK];
            let heard = Position::new(place.floor() as i64, place.fract());
            player.play(heard, delay_ns, &mut [&mut out[..]]);
            let off = (player.delay_ns() - delay_ns) as f64 / sample_ns;
            if seconds >= 19.0 {
                assert!(off > -1.0, "{seconds:.2} s: {off:.2} samples short");
                let found = player.found_ppm();
                assert!(
                    (found - drift_ppm).abs() < 5.0,
                    "{seconds:.2} s: {found} ppm"
                );
            }
            if seconds >= 45.0 {
                assert!(off.abs() < 1.0, "{seconds:.2} s: {off:.2} samples");
            }
        }
        let stats = player.stats();
        assert_eq!((stats.rises, stats.far_jumps, stats.unmade), (0, 0, 0));
        assert_eq!(player.missing(0).expect("a channel").missing_samples, 0);
    }
}

/// Sound that was never to come (the silence before a source's first sample) is not
/// missing. What is due after it is, once more has come: also while nothing at all was heard
/// yet.
#[test]
fn only_sound_due_since_the_first_sample_is_missing() {
    for edge in [Edge::Site, Edge::Foreign] {
        let (mut writer, reader) = ring(1 << 12);
        let settings = PlaySettings::default();
        let mut player = Player::new(edge, RATE, RATE, vec![reader], settings).expect("a player");
        let mut heard = 1_000_000i64;
        let play = |heard: &mut i64, blocks: i64, player: &mut Player| {
            for _ in 0..blocks {
                let mut out = [0.0f32; BLOCK];
                player.play(Position::new(*heard, 0.0), 0, &mut [&mut out[..]]);
                *heard += BLOCK as i64;
            }
        };
        let missing = |p: &Player| p.missing(0).expect("a channel");
        // Nothing has arrived.
        play(&mut heard, 100, &mut player);
        assert_eq!(missing(&player), Default::default(), "{edge:?}");
        // The first sound arrives, and it lies well ahead of the place played.
        let first = heard + 1_000;
        let sound: Vec<f32> = (0..2_000).map(|i| tone(first + i)).collect();
        writer.write(first, &sound);
        play(&mut heard, 25, &mut player);
        assert_eq!(missing(&player), Default::default(), "{edge:?}");
        // It ends, and nothing follows: a gap. That it was no pause is known with the sound
        // after it.
        play(&mut heard, 100, &mut player);
        let told = missing(&player);
        assert_eq!((told.missing_samples, told.faded_out), (0, 1), "{edge:?}");
        writer.write(heard + 10_000, &[0.5; 64]);
        play(&mut heard, 1, &mut player);
        let told = missing(&player);
        let most = (heard - (first + 2_000)) as u64;
        assert!(
            told.missing_samples.abs_diff(most) < 100,
            "{edge:?}: {told:?}, {most} due"
        );
        assert_eq!(told.faded_out, 1);
    }
}

/// A moment after a sound began the player goes to a longer delay than all that has come of
/// it, and so back to before its beginning: nothing is missing, and no gap is counted. Nor is
/// it where the ring is begun again and the sound begins anew, by other numbers.
#[test]
fn a_beginning_counts_nothing_however_long_the_delay_becomes() {
    for edge in [Edge::Site, Edge::Foreign] {
        let (mut writer, reader) = ring(1 << 16);
        let settings = PlaySettings::default();
        let mut player = Player::new(edge, RATE, RATE, vec![reader], settings).expect("a player");
        let play = |player: &mut Player, heard: &mut i64, blocks: i64, delay_ns: i64| {
            let mut loudest = 0.0f32;
            for _ in 0..blocks {
                let mut out = [0.0f32; BLOCK];
                player.play(Position::new(*heard, 0.0), delay_ns, &mut [&mut out[..]]);
                *heard += BLOCK as i64;
                loudest = out.iter().fold(loudest, |most, x| most.max(x.abs()));
            }
            loudest
        };
        for (time, first) in [(1u64, 1_000_000i64), (2, 9_000_000)] {
            let sound: Vec<f32> = (0..40_000).map(|i| tone(first + i)).collect();
            writer.write(first, &sound);
            player.begin_anew();
            let mut heard = first + 480;
            let what = format!("{edge:?}, beginning {time}");
            // 67 ms at 10 ms, then 300 ms.
            assert!(
                play(&mut player, &mut heard, 50, 10 * MS) > 0.4,
                "{what}: heard"
            );
            assert!(
                play(&mut player, &mut heard, 300, 300 * MS) > 0.4,
                "{what}: heard again"
            );
            assert_eq!(player.stats().rises, time, "{what}");
            let told = player.missing(0).expect("a channel");
            assert_eq!(told, Default::default(), "{what}");
            // (What is played while the ring is empty was never to come either.)
            writer.begin_again();
            play(&mut player, &mut heard, 2, 300 * MS);
        }
        assert_eq!(player.missing(0).expect("a channel").missing_samples, 0);
    }
}

/// A source is played 40 ms later than is wanted by now, sends nothing for a while, and goes
/// on by the time. After 0.3 s that was lost sound, and the delay is moved to as slowly as
/// before. After 2 s it was a pause: nothing was missing, and the sound is at the delay wanted
/// from its first sample on.
#[test]
fn after_a_pause_the_sound_begins_at_the_delay_wanted() {
    for edge in [Edge::Site, Edge::Foreign] {
        for (rest_ms, pauses) in [(300, false), (2_000, true)] {
            let (writer, reader) = ring(1 << 16);
            let settings = PlaySettings::default();
            let player = Player::new(edge, RATE, RATE, vec![reader], settings).expect("a player");
            let mut path = Path {
                writer,
                player,
                ..Path::new(tone)
            };
            let blocks = |ms: usize| ms * RATE as usize / 1_000 / BLOCK;
            for _ in 0..blocks(1_000) {
                path.block_fed(10 * MS, 60 * MS, |_| false);
            }
            for _ in 0..blocks(rest_ms) {
                path.block_fed(10 * MS, 20 * MS, |_| true);
            }
            for _ in 0..blocks(200) {
                path.block_fed(10 * MS, 20 * MS, |_| false);
            }
            let what = format!("{edge:?}, {rest_ms} ms");
            let off = path.player.delay_ns() - 20 * MS;
            let gone = (blocks(rest_ms) * BLOCK) as u64;
            if pauses {
                assert!(off.abs() < 25_000, "{what}: off by {off} ns");
                assert_eq!(path.missing(), 0, "{what}");
            } else {
                assert!(off > 38 * MS, "{what}: off by {off} ns");
                assert!(
                    path.missing().abs_diff(gone) < 64,
                    "{what}: {}",
                    path.missing()
                );
            }
            assert_eq!(path.player.stats().far_jumps, 0, "{what}");
            assert!(!path.player.paused(), "{what}");
        }
    }
}

/// An output on the site clock that leaves 60 ms out, three times: the sound of that time is
/// over, and the delay is the one wanted at the next block. Nothing adds up.
#[test]
fn samples_the_output_left_out_are_not_played_later() {
    let mut path = Path::new(tone);
    path.run(1.0, 12 * MS);
    for k in 1..=3 {
        path.heard += 45 * BLOCK as i64;
        path.block(12 * MS, |_| false);
        assert_eq!(path.player.delay_ns(), 12 * MS, "time {k}");
        path.run(1.0, 12 * MS);
        assert_eq!(path.player.stats().far_jumps, k, "time {k}");
    }
    assert_eq!(path.missing(), 0);
}

/// The same for sound of another rate, which goes through the converter all the time.
#[test]
fn samples_the_output_left_out_are_not_played_later_at_another_rate() {
    const IN: u32 = 44_100;
    let (mut writer, reader) = ring(1 << 18);
    writer.write(0, &vec![0.25; 5 * IN as usize]);
    let mut player =
        Player::new(Edge::Site, IN, RATE, vec![reader], PlaySettings::default()).expect("a player");
    let block_ns = length_ns(BLOCK as i64, RATE);
    let mut heard_ns = 1_000 * MS;
    for k in 0..4 {
        for b in 0..500 {
            let mut out = [0.0f32; BLOCK];
            let heard = Position::at_time(i128::from(heard_ns), IN);
            player.play(heard, 12 * MS, &mut [&mut out[..]]);
            let off = player.delay_ns() - 12 * MS;
            assert!(off.abs() < 50_000, "time {k}, block {b}: {off} ns");
            heard_ns += block_ns;
        }
        heard_ns += 60 * MS;
    }
    assert_eq!(player.stats().far_jumps, 3);
    assert_eq!(player.missing(0).expect("a channel").missing_samples, 0);
}

/// A delay so short that no sample is ever there in time: nothing is heard, and all of
/// it is counted from the first sample that arrived.
#[test]
fn sound_that_always_comes_too_late_is_all_missing() {
    let mut path = Path::new(tone);
    path.arrived = path.heard - samples_up(20 * MS, RATE);
    for _ in 0..1_000 {
        path.block_fed(20 * MS, 5 * MS, |_| false);
    }
    assert!(path.tape.iter().all(|x| *x == 0.0));
    assert_eq!(path.missing(), 1_000 * BLOCK as u64);
}

#[test]
fn a_card_whose_drift_is_told_is_right_from_the_first_second() {
    let (player, worst, delay_ns) = foreign(Edge::Foreign, RATE, 1.0 + 80e-6, 80.0, 3.0, 2.0);
    assert!(worst < 2e-3, "off by {worst}");
    assert!((player.delay_ns() - delay_ns).abs() < 200);
    assert_eq!(player.missing(0).expect("a channel").missing_samples, 0);
}

#[test]
fn another_rate_on_the_site_clock_is_converted_at_the_exact_delay() {
    // Sound at 44.1 kHz, an output at 48 kHz, both on the site clock.
    let (player, worst, delay_ns) = foreign(Edge::Site, 44_100, 44_100.0 / 48_000.0, 0.0, 3.0, 2.9);
    assert!(player.converts());
    assert!(worst < 1e-4, "off by {worst}");
    assert!((player.delay_ns() - delay_ns).abs() < 50);
    assert_eq!(player.missing(0).expect("a channel").missing_samples, 0);
}

/// The channel that stays when a player with others takes over is played on to the sample:
/// on the site clock while its samples are copied, on the way to a longer delay and through
/// the converter, and at a foreign edge. The new channel has no sound yet, and holds nothing
/// up; when it comes it is faded in.
#[test]
fn another_player_goes_on_to_the_sample() {
    let long = 12 * MS;
    // The delay wanted before the block it is taken over at, and after.
    for (edge, before, after) in [
        (Edge::Site, long, long),
        (Edge::Site, long - MS, long),
        (Edge::Site, long, long - 5 * MS),
        (Edge::Foreign, long, long),
        (Edge::Foreign, long - MS, long),
    ] {
        let run = |change: bool| {
            let (mut stays, a) = ring(1 << 16);
            let (_goes, b) = ring(1 << 16);
            let (mut comes, c) = ring(1 << 16);
            let make = |readers| {
                let settings = PlaySettings::default();
                Player::new(edge, RATE, RATE, readers, settings).expect("a player")
            };
            let mut player = make(vec![b, a.clone()]);
            let base = 1_000_000;
            for n in base - 4_000..base + 40_000 {
                stays.write(n, &[tone(n)]);
            }
            for n in base + 30_000..base + 40_000 {
                comes.write(n, &[tone(n)]);
            }
            let (mut kept, mut new) = (Vec::new(), Vec::new());
            for k in 0..600i64 {
                if change && k == 210 {
                    let mut next = make(vec![a.clone(), c.clone()]);
                    assert!(next.go_on_from(&player));
                    assert!(next.shares(0, &player, 1) && !next.shares(1, &player, 0));
                    player = next;
                }
                let mut out = [[0.0f32; BLOCK]; 2];
                let heard = Position::new(base + k * BLOCK as i64, 0.0);
                player.play(heard, if k < 200 { before } else { after }, &mut out);
                let gone_on = change && k >= 210;
                kept.extend(out[usize::from(!gone_on)]);
                new.extend(if gone_on { out[1] } else { [0.0; BLOCK] });
            }
            let missing = player.missing(usize::from(!change)).expect("a channel");
            (kept, new, missing, player.stats(), player.delay_ns())
        };
        let what = format!("{edge:?}, {before} to {after}");
        let (kept, new, missing, stats, delay) = run(true);
        let (always, _, usual, all, held) = run(false);
        let other = kept.iter().zip(&always).position(|(a, b)| a != b);
        assert_eq!(other, None, "{what}: the first sample that is another");
        assert_eq!((missing, stats, delay), (usual, all, held), "{what}");
        assert_eq!(missing.missing_samples, 0, "{what}");
        assert!(
            roughest(&new) < 2.0 * TONE_BEND,
            "{what}: {}",
            roughest(&new)
        );
        assert!(
            new[new.len() - 200..].iter().any(|x| x.abs() > 0.4),
            "{what}"
        );
    }
}

/// A delay of years is said as what it is, not cut to what a product of it leaves.
#[test]
fn a_huge_delay_is_said_whole() {
    let (_writer, reader) = ring(1 << 12);
    let settings = PlaySettings::default();
    let mut player = Player::new(Edge::Site, RATE, RATE, vec![reader], settings).expect("a player");
    let delay_ns = 1_798_245_272_441_330_000;
    let heard = Position::at_time(i128::from(delay_ns) + 5_000_000_000, RATE);
    let mut block = [0.0f32; 64];
    player.play(heard, delay_ns, &mut [&mut block[..]]);
    let off = player.delay_ns() - delay_ns;
    assert!(off.abs() < 50_000, "{off} ns off");
}
