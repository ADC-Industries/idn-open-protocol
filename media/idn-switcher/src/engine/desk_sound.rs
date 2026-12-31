//! A desk's sound lined up with the picture (§S.28): what the desk's own processing (its
//! noise suppression, its plugins) makes a sound late is taken off the delay that sound is
//! held back by here, so that it meets the picture as it would without that processing.
//! What can't be taken off, the delay being shorter, is in the state, and the sound is
//! placed that much earlier.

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

#[cfg(test)]
mod tests {
    use super::*;

    fn route(ch: u16, tx: &str, tx_ch: u16) -> Route {
        Route {
            ch,
            tx: tx.into(),
            tx_ch,
        }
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

    /// The lateness comes off the delay; what the delay is too short for is said, the sound
    /// never held a time below zero.
    #[test]
    fn the_lateness_comes_off_the_delay() {
        let of = |delay, late| {
            let l = LinedUp::of(delay, late);
            (l.held_ms, l.short_ms)
        };
        assert_eq!(of(80, 0.0), (80.0, 0.0));
        assert_eq!(of(80, 20.0), (60.0, 0.0));
        assert_eq!(of(20, 20.0), (0.0, 0.0));
        assert_eq!(of(5, 20.0), (0.0, 15.0));
        assert_eq!(of(0, 20.0), (0.0, 20.0));
        let v = LinedUp::of(0, 5.33).into_json(json!({"to": "program"}));
        assert_eq!(
            v,
            json!({"to": "program", "late_ms": 5.33, "held_ms": 0.0, "short_ms": 5.33})
        );
    }
}
