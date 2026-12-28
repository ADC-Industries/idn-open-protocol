//! A desk's sound lined up with the picture (§S.28): what the desk's own processing (its
//! noise suppression, its plugins) makes a sound late is taken off the delay that sound is
//! held back by here, so that it meets the picture as it would without that processing.
//! What can't be taken off, the delay being shorter, is in the state, and the sound is
//! stamped that much earlier, as the switcher's own noise suppression has it.

use super::*;
use idn_open_protocol::node::routing::Route;

/// Channels read of what a sender says.
const CHANNELS_MOST: usize = 256;

/// How late each sender said its channels are, ms, by sender.
pub(super) type DeskLate = BTreeMap<String, Vec<f32>>;

/// How late a desk says its own processing makes each channel of this output, ms:
/// `<idn_late ms="0,20,5.33"/>`. `None`: another message.
pub fn parse_late(xml: &str) -> Option<Vec<f32>> {
    if !xml.contains("idn_late") {
        return None;
    }
    let e = idn_open_protocol::control::parse_element(xml)?;
    if e.name != "idn_late" {
        return None;
    }
    Some(
        e.attr("ms")?
            .split(',')
            .take(CHANNELS_MOST)
            .map(|v| {
                let ms = v.trim().parse::<f32>().ok().filter(|v| v.is_finite());
                ms.unwrap_or(0.0).clamp(0.0, SOUND_DELAY_MOST as f32)
            })
            .collect(),
    )
}

/// A sound lined up: how late its desk has it, how long it is held back here, and what of
/// the lateness the delay asked for was too short to take in, all ms.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(super) struct LinedUp {
    pub(super) late_ms: f32,
    pub(super) held_ms: f32,
    pub(super) short_ms: f32,
}

impl LinedUp {
    /// A sound to be held back `delay_ms` that comes `late_ms` late.
    pub(super) fn of(delay_ms: u32, late_ms: f32) -> LinedUp {
        let left = delay_ms as f32 - late_ms;
        LinedUp {
            late_ms,
            held_ms: left.max(0.0),
            short_ms: (-left).max(0.0),
        }
    }

    /// How much earlier than its picture the sound is stamped (100 ns).
    pub(super) fn stamp(&self) -> i64 {
        (self.short_ms * 10_000.0).round() as i64
    }

    /// `v` with its figures, to a hundredth of a ms.
    fn into_json(self, mut v: Value) -> Value {
        for (key, ms) in [
            ("late_ms", self.late_ms),
            ("held_ms", self.held_ms),
            ("short_ms", self.short_ms),
        ] {
            v[key] = json!(hundredths(ms));
        }
        v
    }
}

/// To a hundredth, for the state.
pub(super) fn hundredths(ms: f32) -> f64 {
    (f64::from(ms) * 100.0).round() / 100.0
}

/// How late the sound routed to pair `pair` of the switcher's receiver (0: the program's)
/// is, ms, by what its senders `said`: the latest of what is routed there.
pub(super) fn pair_late(routes: &[Route], said: &DeskLate, pair: usize) -> f32 {
    routes
        .iter()
        .filter(|r| usize::from(r.ch) / 2 == pair)
        .filter_map(|r| said.get(&r.tx)?.get(usize::from(r.tx_ch)).copied())
        .fold(0.0, f32::max)
}

/// The state's `audio.desk_sound`: each pair with sound routed to it that is taken (the
/// program's, a mix's), and how it is lined up.
pub(super) fn desk_sound_json(sh: &Shared, s: &State) -> Vec<Value> {
    let routes = sh
        .routing
        .receiver
        .lock_ok()
        .as_ref()
        .map(|rx| rx.routes())
        .unwrap_or_default();
    let said = sh.routing.desk_late.lock_ok().clone();
    let program = program_takes_routed(s, &routes).then(|| (0, json!("program")));
    let mixes = s
        .mixes
        .iter()
        .map(|(id, m)| (m.slot + 1, json!({"mix": id})));
    program
        .into_iter()
        .chain(mixes)
        .filter(|(pair, _)| routes.iter().any(|r| usize::from(r.ch) / 2 == *pair))
        .map(|(pair, to)| {
            LinedUp::of(s.delay_ms, pair_late(&routes, &said, pair)).into_json(json!({"to": to}))
        })
        .collect()
}

/// One channel held back by a time that may change while it plays: it crossfades to its new
/// place over 10 ms, with no gap (its last seconds are kept).
#[derive(Default)]
pub(super) struct HoldLine {
    /// The last samples, a ring (made with the first).
    ring: Vec<f32>,
    /// Where the next one goes.
    at: usize,
    /// Samples held back now; those before, while `fade` samples of the crossfade are left.
    hold: usize,
    from: usize,
    fade: usize,
}

impl HoldLine {
    /// `x`, the next samples at `rate`, held back `ms` in place.
    pub(super) fn run<'a>(&mut self, x: impl Iterator<Item = &'a mut f32>, ms: f32, rate: u32) {
        self.run_within(x, ms, SOUND_DELAY_MOST as u32, rate);
    }

    /// As [`run`](Self::run), never held back more than `most_ms`: that much is kept.
    pub(super) fn run_within<'a>(
        &mut self,
        x: impl Iterator<Item = &'a mut f32>,
        ms: f32,
        most_ms: u32,
        rate: u32,
    ) {
        let most = most_ms as usize * rate as usize / 1000;
        let hold = ((ms * rate as f32 / 1000.0).round() as usize).min(most);
        let over = (rate as usize / 100).max(1);
        if self.ring.len() != most + 1 {
            *self = HoldLine {
                ring: vec![0.0; most + 1],
                hold,
                ..HoldLine::default()
            };
        } else if self.fade == 0 && hold != self.hold {
            // (One changed again in mid-fade: with the block after the fade's end.)
            (self.from, self.hold, self.fade) = (self.hold, hold, over);
        }
        let len = self.ring.len();
        for v in x {
            self.ring[self.at] = *v;
            let back = |n: usize| self.ring[(self.at + len - n) % len];
            *v = if self.fade > 0 {
                let was = self.fade as f32 / over as f32;
                back(self.hold) * (1.0 - was) + back(self.from) * was
            } else {
                back(self.hold)
            };
            self.fade = self.fade.saturating_sub(1);
            self.at = (self.at + 1) % len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    fn route(ch: u16, tx: &str, tx_ch: u16) -> Route {
        Route {
            ch,
            tx: tx.into(),
            tx_ch,
        }
    }

    /// `n` samples of a ramp from `from`, through `line` held back `ms`.
    fn ramp(line: &mut HoldLine, from: usize, n: usize, ms: f32) -> Vec<f32> {
        let mut x: Vec<f32> = (from..from + n).map(|i| i as f32).collect();
        line.run(x.iter_mut(), ms, RATE);
        x
    }

    #[test]
    fn what_a_desk_says_is_read() {
        assert_eq!(
            parse_late("<idn_late ms=\"0,20,5.33\"/>"),
            Some(vec![0.0, 20.0, 5.33])
        );
        // What isn't a delay is none, and none is longer than a sound may be held.
        assert_eq!(
            parse_late("<idn_late ms=\"x,-3,NaN,90000\"/>"),
            Some(vec![0.0, 0.0, 0.0, 2000.0])
        );
        assert_eq!(parse_late("<idn_late/>"), None);
        assert_eq!(parse_late("<idn_feeds feeds=\"idn_late=0,1\"/>"), None);
    }

    /// Each pair by the channels routed to it, whatever else its sender carries.
    #[test]
    fn each_pair_has_its_own_channels_lateness() {
        let said = DeskLate::from([
            ("A (Desk)".to_owned(), vec![0.0, 0.0, 20.0, 20.0]),
            ("B (Desk)".to_owned(), vec![5.33]),
        ]);
        let routes = [
            route(0, "A (Desk)", 0),
            route(1, "A (Desk)", 1),
            route(2, "A (Desk)", 2),
            route(3, "A (Desk)", 3),
            route(4, "B (Desk)", 0),
            // (Past what it said, and a sender that said nothing: not late.)
            route(5, "B (Desk)", 1),
            route(6, "C (Card)", 0),
        ];
        let late = |pair| pair_late(&routes, &said, pair);
        assert_eq!([late(0), late(1), late(2)], [0.0, 20.0, 5.33]);
        assert_eq!([late(3), late(4)], [0.0, 0.0]);
    }

    /// The lateness comes off the delay; what the delay is too short for is said, and is in
    /// the stamps, the sound never held a time below zero.
    #[test]
    fn the_lateness_comes_off_the_delay() {
        let of = |delay, late| {
            let l = LinedUp::of(delay, late);
            (l.held_ms, l.short_ms, l.stamp())
        };
        assert_eq!(of(80, 0.0), (80.0, 0.0, 0));
        assert_eq!(of(80, 20.0), (60.0, 0.0, 0));
        assert_eq!(of(20, 20.0), (0.0, 0.0, 0));
        assert_eq!(of(5, 20.0), (0.0, 15.0, 150_000));
        assert_eq!(of(0, 20.0), (0.0, 20.0, 200_000));
        let v = LinedUp::of(0, 5.33).into_json(json!({"to": "program"}));
        assert_eq!(
            v,
            json!({"to": "program", "late_ms": 5.33, "held_ms": 0.0, "short_ms": 5.33})
        );
    }

    /// Held back to the sample; changed while it plays, it moves to its new place in 10 ms
    /// without a step or a gap, shorter and longer, also from no delay at all.
    #[test]
    fn a_changed_delay_moves_without_a_step() {
        let mut line = HoldLine::default();
        let x = ramp(&mut line, 0, 9600, 80.0);
        assert_eq!((x[3839], x[3841], x[9599]), (0.0, 1.0, 5759.0));
        let mut at = 9600;
        let mut last = x[9599];
        for ms in [60.0, 80.0, 0.0, 20.0] {
            let was = at as f32 - last;
            let x = ramp(&mut line, at, 1600, ms);
            let hold = ms * 48.0;
            // (The most a sample of the ramp moves on: the way there over 480 samples, and
            // its own step.)
            let most = (was - hold).abs() / 480.0 + 1.1;
            for &v in &x {
                assert!((v - last).abs() <= most, "{ms} ms: {last} to {v}");
                last = v;
            }
            at += 1600;
            assert_eq!(last, (at - 1) as f32 - hold, "{ms} ms");
        }
    }
}
