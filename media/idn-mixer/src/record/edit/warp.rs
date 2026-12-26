//! A recording's mix moves (§M.35) read through an edit list (§M.37): the moves as they
//! fall on the list's timeline, so a recorded fader ride stays on the sound it was made
//! on, wherever that is moved.
//!
//! A channel's own controls (`channels.N…`) go with the regions of its track's lane;
//! every other control (main, buses, groups) goes with the cut lane's. Where a region
//! starts that does not go on exactly from the one before it, the lane's controls are
//! set as the recording had them at the region's first sample; in a gap they are held.

use super::{EditList, Ground, Lane};
use crate::record::moves::{self as mv, Keys, Log, Move, Player};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The lane a control goes with: its channel's track's, when the list has it; else the
/// cut lane.
pub fn lane_of(keys: &[String], lanes: &BTreeSet<Lane>) -> Lane {
    let track = match keys {
        [top, n, ..] if top == "channels" => n.parse::<u32>().ok().map(|n| Lane::Track(n + 1)),
        _ => None,
    };
    track.filter(|l| lanes.contains(l)).unwrap_or(Lane::All)
}

/// The value at `keys` in `v` (an array's elements by their index).
fn value_at<'a>(v: &'a Value, keys: &[String]) -> Option<&'a Value> {
    keys.iter().try_fold(v, |v, k| match v {
        Value::Object(m) => m.get(k),
        Value::Array(a) => a.get(k.parse::<usize>().ok()?),
        _ => None,
    })
}

/// `log`'s moves (in recording time, over the settings `base`) as they fall on `list`'s
/// timeline.
pub fn warp(base: &Value, log: Log, list: &EditList, g: &dyn Ground) -> Log {
    let lanes: BTreeSet<Lane> = list.regions.iter().map(|r| r.lane).collect();
    // The leaves the moves set, by the lane they go with.
    let mut leaves: BTreeMap<Lane, BTreeSet<Keys>> = BTreeMap::new();
    for m in &log.moves {
        for (k, _) in mv::leaves(&m.set) {
            leaves.entry(lane_of(&k, &lanes)).or_default().insert(k);
        }
    }
    let rate = log.rate;
    let base_file = log.base.clone();
    let player = Player::new(base.clone(), log);
    let mut out: Vec<Move> = Vec::new();
    for (lane, keys) in &leaves {
        let n = g.len(*lane).unwrap_or(0);
        let on = list.lane(*lane);
        for (i, r) in on.iter().enumerate() {
            let (from, to) = (r.start, r.out_now(n));
            if i == 0 || !on[i - 1].joins(r, n) {
                let state = player.at(from);
                let set = mv::from_leaves(
                    keys.iter()
                        .filter_map(|k| value_at(&state, k).map(|v| (k.clone(), v.clone()))),
                );
                if set.as_object().is_some_and(|o| !o.is_empty()) {
                    out.push(Move { at: r.at, set });
                }
            }
            if to <= from + 1 {
                continue;
            }
            for m in player.due(from, to - 1) {
                if let Some(set) = mv::filter(&m.set, |k| lane_of(k, &lanes) == *lane) {
                    out.push(Move {
                        at: r.at + r.timeline_of(m.at - from, n),
                        set,
                    });
                }
            }
        }
    }
    // (Stable: those at one sample stay in their order.)
    out.sort_by_key(|m| m.at);
    Log {
        rate,
        base: base_file,
        moves: out,
    }
}

#[cfg(test)]
mod tests {
    use super::super::Lengths;
    use super::super::ops::{Op, apply};
    use super::*;
    use serde_json::json;

    const LEN: u64 = 100_000;

    fn ground() -> Lengths {
        Lengths {
            tracks: BTreeMap::from([(1, LEN), (2, LEN)]),
            frames: None,
            growing: false,
        }
    }

    fn list(ops: &[Value]) -> EditList {
        let mut l = EditList::new("t", 48_000, &ground());
        let ops: Vec<Op> = ops
            .iter()
            .map(|o| Op::parse(o, 48_000).expect("an op"))
            .collect();
        apply(&mut l, &ops, &ground()).expect("done");
        l
    }

    fn base() -> Value {
        json!({"channels": [{"fader": 0.0}, {"fader": 0.0}], "main": {"fader": 0.0}})
    }

    /// Channel 1's fader rides at 10k, 30k and 60k; channel 2's at 30k; the main at 50k.
    fn log() -> Log {
        let mut l = Log::new(48_000);
        l.moves = vec![
            Move {
                at: 10_000,
                set: json!({"channels": {"0": {"fader": -1.0}}}),
            },
            Move {
                at: 30_000,
                set: json!({"channels": {"0": {"fader": -3.0}, "1": {"fader": -30.0}}}),
            },
            Move {
                at: 50_000,
                set: json!({"main": {"fader": -5.0}}),
            },
            Move {
                at: 60_000,
                set: json!({"channels": {"0": {"fader": -6.0}}}),
            },
        ];
        l
    }

    fn fader(p: &Player, ch: usize, t: u64) -> f64 {
        p.at(t)["channels"][ch]["fader"].as_f64().expect("a fader")
    }

    #[test]
    fn a_new_list_keeps_the_moves_where_they_are() {
        let w = warp(&base(), log(), &list(&[]), &ground());
        let (a, b) = (Player::new(base(), log()), Player::new(base(), w));
        for t in [0, 9_999, 10_000, 29_999, 30_000, 50_000, 60_000, 99_999] {
            assert_eq!(a.at(t), b.at(t), "at {t}");
        }
    }

    #[test]
    fn a_ride_stays_on_the_sound_it_was_made_on() {
        // (Track 1's 20k..40k moved to 70k, over what was there. Track 2 stays.)
        let l = list(&[
            json!({"op": "split", "at": 20_000, "lanes": [1]}),
            json!({"op": "split", "at": 40_000, "lanes": [1]}),
            json!({"op": "move", "region": "r4", "at": 70_000}),
        ]);
        let p = Player::new(base(), warp(&base(), log(), &l, &ground()));
        assert_eq!(fader(&p, 0, 15_000), -1.0);
        // (In the gap it left: held from the region before.)
        assert_eq!(fader(&p, 0, 30_000), -1.0);
        // (After the gap: as the recording had it there, the ride at 30k included.)
        assert_eq!(fader(&p, 0, 40_000), -3.0);
        assert_eq!(fader(&p, 0, 60_000), -6.0);
        // (The part moved: as at its first sample, then its ride 10k in.)
        assert_eq!(fader(&p, 0, 70_000), -1.0);
        assert_eq!(fader(&p, 0, 79_999), -1.0);
        assert_eq!(fader(&p, 0, 80_000), -3.0);
        // (Another track's and the main's: where they were.)
        assert_eq!(fader(&p, 1, 29_999), 0.0);
        assert_eq!(fader(&p, 1, 30_000), -30.0);
        assert_eq!(p.at(50_000)["main"]["fader"], -5.0);
    }

    #[test]
    fn what_belongs_to_no_track_goes_with_the_cut_lane() {
        // (40k..55k cut away on every lane: the main's ride at 50k is gone with it, but
        // the main is as the recording had it after the cut.)
        let l = list(&[
            json!({"op": "delete", "from": 40_000, "to": 55_000, "lanes": "all", "ripple": true}),
        ]);
        let p = Player::new(base(), warp(&base(), log(), &l, &ground()));
        assert_eq!(p.at(39_999)["main"]["fader"], 0.0);
        assert_eq!(p.at(40_000)["main"]["fader"], -5.0);
        assert_eq!(fader(&p, 0, 44_999), -3.0);
        assert_eq!(fader(&p, 0, 45_000), -6.0, "60k is now at 45k");
        // (A track the list has no lane for goes with the cut lane.)
        let lanes = BTreeSet::from([Lane::All, Lane::Track(1)]);
        let k = |s: &str| s.split('.').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(lane_of(&k("channels.0.fader"), &lanes), Lane::Track(1));
        assert_eq!(lane_of(&k("channels.1.fader"), &lanes), Lane::All);
        assert_eq!(lane_of(&k("main.fader"), &lanes), Lane::All);
    }
}
