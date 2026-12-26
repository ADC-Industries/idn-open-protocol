use super::ops::{Lanes, RippleMode, Snap, StretchTo, To, apply, check};
use super::*;

const RATE: u32 = 48_000;
/// A recording of two tracks, 100 000 samples each.
const LEN: u64 = 100_000;

fn ground() -> Lengths {
    Lengths {
        tracks: BTreeMap::from([(1, LEN), (2, LEN)]),
        frames: None,
        growing: false,
    }
}

/// A new list: r1 the cut lane, r2 track 1, r3 track 2.
fn list() -> EditList {
    EditList::new("t", RATE, &ground())
}

fn done(l: &mut EditList, ops: &[Op]) -> Outcome {
    let mut w = l.clone();
    let out = apply(&mut w, ops, &ground()).expect("done");
    *l = w;
    out
}

fn refused(l: &EditList, ops: &[Op]) -> Refused {
    apply(&mut l.clone(), ops, &ground()).expect_err("refused")
}

/// A lane's regions as `(id, in, out, at)`.
fn lane(l: &EditList, lane: Lane) -> Vec<(String, u64, u64, u64)> {
    l.lane(lane)
        .into_iter()
        .map(|r| (r.id.clone(), r.start, r.out_now(LEN), r.at))
        .collect()
}

fn row(id: &str, start: u64, out: u64, at: u64) -> (String, u64, u64, u64) {
    (id.to_owned(), start, out, at)
}

fn split(at: u64, lanes: Lanes) -> Op {
    Op::Split {
        at,
        lanes,
        snap: None,
    }
}

fn t1() -> Lanes {
    Lanes::Tracks(vec![1])
}

fn op(v: Value) -> Op {
    Op::parse(&v, RATE).expect("an op")
}

#[test]
fn a_new_list_plays_as_the_recording() {
    let l = list();
    assert_eq!(lane(&l, Lane::All), [row("r1", 0, LEN, 0)]);
    assert_eq!(lane(&l, Lane::Track(1)), [row("r2", 0, LEN, 0)]);
    assert_eq!(lane(&l, Lane::Track(2)), [row("r3", 0, LEN, 0)]);
    assert_eq!(l.frames(&ground()), LEN);
    check(&l, &ground()).expect("keeps the rules");
    let g = Lengths {
        growing: true,
        ..ground()
    };
    let mut l = EditList::new("t", RATE, &g);
    assert!(l.regions.iter().all(|r| r.out.is_none()));
    assert_eq!(l.frames(&g), LEN);
    assert!(l.close(&ground()));
    assert!(l.regions.iter().all(|r| r.out == Some(LEN)));
}

#[test]
fn the_file_reads_back_as_written() {
    let mut l = list();
    done(
        &mut l,
        &[
            split(1000, Lanes::All),
            op(
                json!({"op": "set", "region": "r2", "gain_db": -3.0, "name": " Welcome ",
                "colour": "#3A7", "fade_in": {"len": 480, "curve": "linear"}}),
            ),
            op(json!({"op": "marker_add", "at_s": 0.5, "name": "Sermon"})),
            op(json!({"op": "region_marker_add", "region": "r2", "at": 100, "name": "breath"})),
        ],
    );
    let text = l.text();
    assert_eq!(EditList::parse(&text).expect("parses"), l);
    let v: Value = serde_json::from_str(&text).expect("json");
    let r2 = v["regions"]
        .as_array()
        .expect("regions")
        .iter()
        .find(|r| r["id"] == "r2");
    let r2 = r2.expect("r2");
    assert_eq!(r2["in"], 0);
    assert_eq!(r2["out"], 1000);
    assert_eq!(r2["lane"], 1);
    assert_eq!(r2["name"], "Welcome");
    assert_eq!(r2["fade_in"], json!({"len": 480, "curve": "linear"}));
    assert!(r2.get("speed").is_none() && r2.get("mute").is_none());
    assert_eq!(v["regions"][0]["lane"], "all");
    assert_eq!(v["markers"][0]["at"], 24_000);
}

#[test]
fn a_split_keeps_the_id_on_the_earlier_piece() {
    let mut l = list();
    done(&mut l, &[split(40_000, Lanes::All)]);
    assert_eq!(
        lane(&l, Lane::All),
        [row("r1", 0, 40_000, 0), row("r4", 40_000, LEN, 40_000)]
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 40_000, 0), row("r5", 40_000, LEN, 40_000)]
    );
    assert_eq!(
        lane(&l, Lane::Track(2)),
        [row("r3", 0, 40_000, 0), row("r6", 40_000, LEN, 40_000)]
    );
    let (a, b) = (l.region("r2").expect("r2"), l.region("r5").expect("r5"));
    assert!(a.joins(b, LEN), "a cut that is not heard");
    // (One track alone; a place where nothing lies changes nothing.)
    done(&mut l, &[split(10_000, t1()), split(40_000, t1())]);
    assert_eq!(l.lane(Lane::Track(1)).len(), 3);
    assert_eq!(l.lane(Lane::Track(2)).len(), 2);
}

#[test]
fn a_split_shares_out_fades_and_markers() {
    let mut l = list();
    done(
        &mut l,
        &[
            op(
                json!({"op": "set", "region": "r2", "fade_in": {"len": 100}, "fade_out": {"len": 200}}),
            ),
            op(json!({"op": "region_marker_add", "region": "r2", "at": 10})),
            op(json!({"op": "region_marker_add", "region": "r2", "at": 60_000})),
            split(50_000, t1()),
        ],
    );
    let (a, b) = (l.region("r2").expect("r2"), l.region("r6").expect("r6"));
    assert_eq!((a.fade_in.map(|f| f.len), a.fade_out), (Some(100), None));
    assert_eq!((b.fade_in, b.fade_out.map(|f| f.len)), (None, Some(200)));
    assert_eq!(a.markers.len(), 1);
    assert_eq!(b.markers[0].at, 60_000);
}

#[test]
fn a_trim_uncovers_no_more_than_is_recorded() {
    let mut l = list();
    done(
        &mut l,
        &[op(
            json!({"op": "trim", "region": "r2", "start": 1000, "end": 90_000}),
        )],
    );
    assert_eq!(lane(&l, Lane::Track(1)), [row("r2", 1000, 90_000, 1000)]);
    // (Back out again: the sound stays where it is.)
    done(
        &mut l,
        &[op(
            json!({"op": "trim", "region": "r2", "start": 0, "end": LEN}),
        )],
    );
    assert_eq!(lane(&l, Lane::Track(1)), [row("r2", 0, LEN, 0)]);
    let e = refused(
        &l,
        &[op(json!({"op": "trim", "region": "r2", "end": LEN + 1}))],
    );
    assert!(e.to_string().contains("no more of the recording"), "{e}");
    let e = refused(
        &l,
        &[op(json!({"op": "trim", "region": "r2", "start": LEN}))],
    );
    assert!(e.to_string().contains("under 1 sample"), "{e}");
    assert!(
        matches!(refused(&l, &[op(json!({"op": "trim", "region": "r9", "end": 5}))]), Refused::Other(e) if e == "no region r9")
    );
}

#[test]
fn a_region_moved_over_others_trims_what_is_underneath() {
    let mut l = list();
    // Track 1: r2 0..30k, r5 30k..60k, r6 60k..100k.
    done(&mut l, &[split(30_000, t1()), split(60_000, t1())]);
    assert_eq!(l.lane(Lane::Track(1)).len(), 3);
    // (r2 moved to 20k..50k: r5 loses its first 20k; nothing else moves.)
    done(
        &mut l,
        &[Op::Move {
            region: "r2".into(),
            to: To::At(20_000),
            ripple: RippleMode::Off,
        }],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [
            row("r2", 0, 30_000, 20_000),
            row("r4", 50_000, 60_000, 50_000),
            row("r5", 60_000, LEN, 60_000)
        ]
    );
    // (Covered whole: removed. r2 by +30k covers r5.)
    let mut m = l.clone();
    done(
        &mut m,
        &[Op::Move {
            region: "r2".into(),
            to: To::By(30_000),
            ripple: RippleMode::Off,
        }],
    );
    assert_eq!(
        lane(&m, Lane::Track(1)),
        [row("r2", 0, 30_000, 50_000), row("r5", 80_000, LEN, 80_000)]
    );
    // (Covered in the middle: split round it.)
    done(
        &mut l,
        &[op(
            json!({"op": "insert", "lane": 1, "in": 0, "out": 1000, "at": 70_000}),
        )],
    );
    let on = lane(&l, Lane::Track(1));
    assert_eq!(on[2], row("r5", 60_000, 70_000, 60_000));
    assert_eq!((on[3].1, on[3].2, on[3].3), (0, 1000, 70_000));
    assert_eq!((on[4].1, on[4].2, on[4].3), (71_000, LEN, 71_000));
    assert_eq!(
        lane(&l, Lane::Track(2)),
        [row("r3", 0, LEN, 0)],
        "the other track is as it was"
    );
}

#[test]
fn a_ripple_moves_what_is_later_on_its_lanes() {
    let mut l = list();
    done(&mut l, &[split(30_000, t1()), split(60_000, t1())]);
    // (Delete r5 with ripple: r6 closes up; track 2 and the cut lane stay.)
    let out = done(
        &mut l,
        &[op(json!({"op": "delete", "region": "r4", "ripple": true}))],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 30_000, 0), row("r5", 60_000, LEN, 30_000)]
    );
    assert_eq!(lane(&l, Lane::Track(2)), [row("r3", 0, LEN, 0)]);
    assert_eq!(
        out.ripples,
        [Ripple {
            lanes: vec![Lane::Track(1)],
            from: 60_000,
            by: -30_000
        }]
    );
    // (Trim r2's end in by 10k with ripple: r6 follows.)
    done(
        &mut l,
        &[op(
            json!({"op": "trim", "region": "r2", "end": 20_000, "ripple": true}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 20_000, 0), row("r5", 60_000, LEN, 20_000)]
    );
    // (And out again by 5k.)
    done(
        &mut l,
        &[op(
            json!({"op": "trim", "region": "r2", "end": 25_000, "ripple": true}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 25_000, 0), row("r5", 60_000, LEN, 25_000)]
    );
    // (A start trimmed with ripple: the region stays where it starts.)
    done(
        &mut l,
        &[op(
            json!({"op": "trim", "region": "r5", "start": 26_000, "ripple": true}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 25_000, 0), row("r5", 61_000, LEN, 25_000)]
    );
    // (A move with ripple: r6 to the start, r2 after it.)
    done(
        &mut l,
        &[op(
            json!({"op": "move", "region": "r5", "at": 0, "ripple": true}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r5", 61_000, LEN, 0), row("r2", 0, 25_000, 39_000)]
    );
}

#[test]
fn ripple_all_moves_every_lane_and_the_markers() {
    let mut l = list();
    done(
        &mut l,
        &[
            op(json!({"op": "marker_add", "at": 15_000})),
            op(json!({"op": "marker_add", "at": 50_000})),
            op(
                json!({"op": "delete", "from": 10_000, "to": 20_000, "lanes": "all", "ripple": true}),
            ),
        ],
    );
    for x in [Lane::All, Lane::Track(1), Lane::Track(2)] {
        let on = lane(&l, x);
        assert_eq!((on[0].1, on[0].2, on[0].3), (0, 10_000, 0));
        assert_eq!((on[1].1, on[1].2, on[1].3), (20_000, LEN, 10_000));
    }
    let at: Vec<u64> = l.markers.iter().map(|m| m.at).collect();
    assert_eq!(
        at,
        [10_000, 40_000],
        "one in the part cut away waits at the cut"
    );
    assert_eq!(l.frames(&ground()), LEN - 10_000);
    // (One track's insert with "all": every lane opens.)
    done(
        &mut l,
        &[op(
            json!({"op": "insert", "lane": 1, "in": 10_000, "out": 20_000, "at": 10_000, "ripple": "all"}),
        )],
    );
    assert_eq!(lane(&l, Lane::Track(2))[1].3, 20_000);
    assert_eq!(lane(&l, Lane::Track(1))[1].1, 10_000);
    assert_eq!(l.markers[1].at, 50_000);
}

#[test]
fn a_cut_lane_region_means_its_span_on_every_lane() {
    let mut l = list();
    // (The cut lane alone is split; the tracks are whole.)
    done(
        &mut l,
        &[split(20_000, Lanes::All), split(40_000, Lanes::All)],
    );
    let cut = lane(&l, Lane::All)[1].0.clone();
    // (Moved to the end, with ripple: what was after it closes up.)
    done(
        &mut l,
        &[op(
            json!({"op": "move", "region": cut, "at": 80_000, "ripple": true}),
        )],
    );
    for x in [Lane::All, Lane::Track(1), Lane::Track(2)] {
        let on: Vec<(u64, u64, u64)> = lane(&l, x).into_iter().map(|r| (r.1, r.2, r.3)).collect();
        assert_eq!(
            on,
            [
                (0, 20_000, 0),
                (40_000, LEN, 20_000),
                (20_000, 40_000, 80_000)
            ],
            "{x:?}"
        );
    }
    // (Deleted without ripple: a hole on every lane.)
    done(&mut l, &[op(json!({"op": "delete", "region": cut}))]);
    for x in [Lane::All, Lane::Track(1), Lane::Track(2)] {
        assert_eq!(l.lane(x).len(), 2, "{x:?}");
    }
    assert_eq!(l.frames(&ground()), 80_000);
    // (A copy of the first part placed in the hole: on every lane, with new ids.)
    done(
        &mut l,
        &[op(json!({"op": "duplicate", "region": "r1", "at": 80_000}))],
    );
    for x in [Lane::All, Lane::Track(1), Lane::Track(2)] {
        let on: Vec<(u64, u64, u64)> = lane(&l, x).into_iter().map(|r| (r.1, r.2, r.3)).collect();
        assert_eq!(on[2], (0, 20_000, 80_000), "{x:?}");
    }
    let mut ids: Vec<&str> = l.regions.iter().map(|r| r.id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), l.regions.len());
    // (The cut lane's first region trimmed in: that part is gone on every lane.)
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": "r1", "start": 5000}))],
    );
    for x in [Lane::All, Lane::Track(1), Lane::Track(2)] {
        assert_eq!(lane(&l, x)[0].3, 5000, "{x:?}");
    }
    // (And out again: the regions at its edge uncover with it.)
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": "r1", "start": 1000}))],
    );
    for x in [Lane::All, Lane::Track(1), Lane::Track(2)] {
        let on = lane(&l, x);
        assert_eq!((on[0].1, on[0].3), (1000, 1000), "{x:?}");
    }
}

#[test]
fn the_timeline_maps_to_the_recording_and_back() {
    let mut l = list();
    done(
        &mut l,
        &[
            op(
                json!({"op": "delete", "from": 10_000, "to": 20_000, "lanes": "all", "ripple": true}),
            ),
            op(json!({"op": "duplicate", "region": "r1", "at": 90_000})),
        ],
    );
    let g = ground();
    let at = |t: u64| {
        l.under(Lane::All, t, &g)
            .first()
            .map(|(r, s)| (r.id.clone(), *s))
    };
    assert_eq!(at(5000), Some(("r1".into(), 5000)));
    assert_eq!(at(10_000).map(|x| x.1), Some(20_000));
    assert_eq!(at(95_000).map(|x| x.1), Some(5000));
    assert_eq!(at(100_000), None);
    // (A place cut away shows nowhere; one used twice shows twice.)
    assert!(l.places_of(Lane::All, 15_000, &g).is_empty());
    let twice: Vec<u64> = l
        .places_of(Lane::All, 5000, &g)
        .into_iter()
        .map(|p| p.1)
        .collect();
    assert_eq!(twice, [5000, 95_000]);
}

#[test]
fn a_crossfade_is_the_only_overlap() {
    let mut l = list();
    done(&mut l, &[split(50_000, t1())]);
    done(
        &mut l,
        &[op(
            json!({"op": "crossfade", "left": "r2", "right": "r4", "len": 1000, "curve": "linear"}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 50_500, 0), row("r4", 49_500, LEN, 49_500)]
    );
    let (a, b) = (l.region("r2").expect("r2"), l.region("r4").expect("r4"));
    assert_eq!(
        a.fade_out,
        Some(Fade {
            len: 1000,
            curve: Curve::Linear
        })
    );
    assert_eq!(b.fade_in, a.fade_out);
    assert_eq!(l.under(Lane::Track(1), 50_000, &ground()).len(), 2);
    // (Made again with another length: from its join.)
    done(
        &mut l,
        &[op(
            json!({"op": "crossfade", "left": "r2", "right": "r4", "len": 200}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 50_100, 0), row("r4", 49_900, LEN, 49_900)]
    );
    // (Untouched by an op elsewhere on the region.)
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": "r4", "end": 90_000}))],
    );
    assert_eq!(l.region("r2").expect("r2").out, Some(50_100));
    // (An op that cuts into it dissolves it: the earlier stops where the later starts.)
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": "r4", "start": 50_050}))],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 50_050, 0), row("r4", 50_050, 90_000, 50_050)]
    );
    // (No recording left to uncover: refused.)
    let mut l = list();
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": "r2", "end": 50_000}))],
    );
    done(
        &mut l,
        &[op(
            json!({"op": "insert", "lane": 1, "in": 0, "out": 1000, "at": 50_000}),
        )],
    );
    let e = refused(
        &l,
        &[op(
            json!({"op": "crossfade", "left": "r2", "right": "r4", "len": 100}),
        )],
    );
    assert!(
        e.to_string()
            .starts_with("crossfade: no more of the recording"),
        "{e}"
    );
}

#[test]
fn a_split_inside_a_crossfade_dissolves_it() {
    let mut l = list();
    done(&mut l, &[split(50_000, t1())]);
    done(
        &mut l,
        &[op(
            json!({"op": "crossfade", "left": "r2", "right": "r4", "len": 1000}),
        )],
    );
    done(&mut l, &[split(50_100, t1())]);
    check(&l, &ground()).expect("keeps the rules");
    let on = lane(&l, Lane::Track(1));
    assert_eq!(on[0], row("r2", 0, 49_500, 0));
    assert_eq!((on[1].0.as_str(), on[1].1, on[1].2), ("r4", 49_500, 50_100));
    assert_eq!((on[2].1, on[2].2, on[2].3), (50_100, LEN, 50_100));
    assert_eq!(on.len(), 3);
}

#[test]
fn slip_moves_the_sound_inside_the_region() {
    let mut l = list();
    done(
        &mut l,
        &[op(
            json!({"op": "trim", "region": "r2", "start": 10_000, "end": 20_000}),
        )],
    );
    done(
        &mut l,
        &[op(json!({"op": "slip", "region": "r2", "by": -4000}))],
    );
    assert_eq!(lane(&l, Lane::Track(1)), [row("r2", 6000, 16_000, 10_000)]);
    let e = refused(
        &l,
        &[op(json!({"op": "slip", "region": "r2", "by": -6001}))],
    );
    assert!(e.to_string().contains("no more of the recording"), "{e}");
    assert!(
        refused(&l, &[op(json!({"op": "slip", "region": "r1", "by": 1}))])
            .to_string()
            .contains("cut lane")
    );
}

#[test]
fn a_stretch_keeps_whole_samples() {
    let mut l = list();
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": "r2", "end": 48_000}))],
    );
    let out = done(
        &mut l,
        &[Op::Stretch {
            region: "r2".into(),
            to: StretchTo::Speed(0.8),
            ripple: RippleMode::Off,
        }],
    );
    let r = l.region("r2").expect("r2").clone();
    assert_eq!(
        (r.speed, r.len, r.out),
        (Some(0.8), Some(60_000), Some(48_000))
    );
    assert_eq!(out.places["alone"], true);
    assert_eq!(r.end(LEN), 60_000);
    // (A split keeps the speed on both pieces, and every sample of the timeline.)
    done(&mut l, &[split(10_001, t1())]);
    let on = l.lane(Lane::Track(1));
    assert_eq!((on[0].len, on[1].len), (Some(10_001), Some(49_999)));
    assert_eq!(
        (on[0].out, on[1].start, on[1].at),
        (Some(8001), 8001, 10_001)
    );
    assert_eq!((on[0].speed, on[1].speed), (Some(0.8), Some(0.8)));
    assert!(on[0].joins(on[1], LEN));
    // (A trim uncovers recording at the region's speed.)
    let later = on[1].id.clone();
    done(
        &mut l,
        &[op(json!({"op": "trim", "region": later, "end": 50_000}))],
    );
    let r = l.region(&later).expect("there").clone();
    assert_eq!((r.len, r.out), (Some(39_999), Some(40_000)));
    // (Back to 1: no stretch is kept.)
    done(
        &mut l,
        &[op(json!({"op": "stretch", "region": "r2", "speed": 1.0}))],
    );
    let r = l.region("r2").expect("r2");
    assert_eq!((r.speed, r.len), (None, None));
    // (By a length or an end place; outside 0.5 to 1.5 refused; with ripple.)
    let mut l = list();
    done(&mut l, &[split(40_000, t1())]);
    done(
        &mut l,
        &[op(
            json!({"op": "stretch", "region": "r2", "end": 50_000, "ripple": true}),
        )],
    );
    assert_eq!(
        lane(&l, Lane::Track(1)),
        [row("r2", 0, 40_000, 0), row("r4", 40_000, LEN, 50_000)]
    );
    assert_eq!(l.region("r2").expect("r2").speed, Some(0.8));
    done(
        &mut l,
        &[op(
            json!({"op": "stretch", "region": "r2", "length": 30_000, "ripple": true}),
        )],
    );
    assert_eq!(lane(&l, Lane::Track(1))[1].3, 30_000);
    let e = refused(
        &l,
        &[op(json!({"op": "stretch", "region": "r2", "speed": 1.6}))],
    );
    assert!(e.to_string().starts_with("speed:"), "{e}");
    let e = refused(
        &l,
        &[op(
            json!({"op": "stretch", "region": "r2", "length": 90_000}),
        )],
    );
    assert!(e.to_string().starts_with("speed:"), "{e}");
    // (A stretched region stays long enough for the stretcher.)
    let e = refused(
        &l,
        &[op(json!({"op": "trim", "region": "r2", "end": 1000}))],
    );
    assert!(e.to_string().contains("43 ms"), "{e}");
}

#[test]
fn values_are_set_within_their_ranges() {
    let mut l = list();
    done(
        &mut l,
        &[op(
            json!({"op": "set", "region": "r2", "mute": true, "gain_db": 6, "name": "a", "colour": "#aabbcc"}),
        )],
    );
    done(
        &mut l,
        &[op(
            json!({"op": "set", "region": "r2", "name": null, "colour": ""}),
        )],
    );
    let r = l.region("r2").expect("r2");
    assert!(r.mute && r.gain_db == 6.0 && r.name.is_none() && r.colour.is_none());
    for bad in [
        json!({"op": "set", "region": "r2", "gain_db": 25}),
        json!({"op": "set", "region": "r2", "colour": "red"}),
        json!({"op": "set", "region": "r2", "name": "x".repeat(81)}),
        json!({"op": "set", "region": "r2", "fade_in": {"len": 10, "curve": "round"}}),
        json!({"op": "split", "at": 5}),
        json!({"op": "move", "region": "r2"}),
        json!({"op": "move", "region": "r2", "at": 1, "by": 1}),
        json!({"op": "wobble"}),
    ] {
        assert!(Op::parse(&bad, RATE).is_err(), "{bad}");
    }
    let e = refused(
        &l,
        &[op(
            json!({"op": "set", "region": "r2", "fade_out": {"len_s": 61}}),
        )],
    );
    assert!(e.to_string().starts_with("a fade"), "{e}");
    let e = refused(
        &l,
        &[op(json!({"op": "set", "region": "r1", "mute": true}))],
    );
    assert!(e.to_string().contains("name and a colour only"), "{e}");
    done(
        &mut l,
        &[op(json!({"op": "set", "region": "r1", "name": "Service"}))],
    );
    // (Places in seconds.)
    assert_eq!(
        op(json!({"op": "move", "region": "r2", "by_s": -0.5})),
        Op::Move {
            region: "r2".into(),
            to: To::By(-24_000),
            ripple: RippleMode::Off
        }
    );
}

#[test]
fn markers_are_added_changed_and_removed() {
    let mut l = list();
    let out = done(
        &mut l,
        &[op(
            json!({"op": "marker_add", "at": 100, "name": "A", "color": "#f00"}),
        )],
    );
    let id = out.places["marker"].as_str().expect("its id").to_owned();
    done(
        &mut l,
        &[op(
            json!({"op": "marker_set", "marker": id, "at": 200, "color": null}),
        )],
    );
    assert_eq!(
        l.markers,
        [Marker {
            id: id.clone(),
            at: 200,
            name: "A".into(),
            color: None
        }]
    );
    let out = done(
        &mut l,
        &[op(
            json!({"op": "region_marker_add", "region": "r3", "at": 7}),
        )],
    );
    let k = out.places["marker"].as_str().expect("its id").to_owned();
    done(
        &mut l,
        &[op(
            json!({"op": "region_marker_set", "region": "r3", "marker": k, "name": "b"}),
        )],
    );
    assert_eq!(l.region("r3").expect("r3").markers[0].name, "b");
    // (A copy's markers have ids of their own.)
    done(
        &mut l,
        &[
            op(json!({"op": "trim", "region": "r3", "end": 1000})),
            op(json!({"op": "duplicate", "region": "r3", "at": 5000})),
        ],
    );
    let copy = &l.lane(Lane::Track(2))[1].markers[0];
    assert_ne!(copy.id, k);
    assert_eq!((copy.at, copy.name.as_str()), (7, "b"));
    done(
        &mut l,
        &[
            op(json!({"op": "region_marker_delete", "region": "r3", "marker": k})),
            op(json!({"op": "marker_delete", "marker": id})),
        ],
    );
    assert!(l.markers.is_empty());
    assert!(
        refused(&l, &[op(json!({"op": "marker_delete", "marker": id}))])
            .to_string()
            .starts_with("no marker")
    );
    // (The limit.)
    let many: Vec<Op> = (0..MARKERS_MAX as u64)
        .map(|i| op(json!({"op": "marker_add", "at": i})))
        .collect();
    assert_eq!(refused(&l, &many), Refused::Limit("markers"));
}

struct Zeros(Lengths);

impl Ground for Zeros {
    fn tracks(&self) -> Vec<u32> {
        self.0.tracks()
    }
    fn len(&self, lane: Lane) -> Option<u64> {
        self.0.len(lane)
    }
    fn growing(&self) -> bool {
        false
    }
    /// Track 1 crosses zero at each whole thousand, track 2 nowhere.
    fn zero(&self, track: u32, at: u64, within: u64) -> Option<u64> {
        let z = (at + 500) / 1000 * 1000;
        (track == 1 && z.abs_diff(at) <= within).then_some(z)
    }
}

#[test]
fn a_snap_takes_the_nearest_zero_crossing() {
    let g = Zeros(ground());
    let snap = Some(Snap {
        within: 240,
        lane: None,
    });
    let mut l = list();
    let out = apply(
        &mut l,
        &[Op::Split {
            at: 30_100,
            lanes: Lanes::Tracks(vec![1, 2]),
            snap,
        }],
        &g,
    )
    .expect("done");
    assert_eq!(
        (out.places["1"].clone(), out.places["2"].clone()),
        (json!(30_000), json!(30_100))
    );
    assert_eq!(l.region("r2").expect("r2").out, Some(30_000));
    assert_eq!(l.region("r3").expect("r3").out, Some(30_100));
    // (Every lane to one track's crossing; the cut lane needs that.)
    let mut l = list();
    let e = apply(
        &mut l.clone(),
        &[Op::Split {
            at: 30_100,
            lanes: Lanes::All,
            snap,
        }],
        &g,
    )
    .expect_err("refused");
    assert!(e.to_string().contains("snap_lane"), "{e}");
    let snap = Some(Snap {
        within: 240,
        lane: Some(1),
    });
    apply(
        &mut l,
        &[Op::Split {
            at: 30_100,
            lanes: Lanes::All,
            snap,
        }],
        &g,
    )
    .expect("done");
    assert!(
        l.regions
            .iter()
            .filter(|r| r.at == 0)
            .all(|r| r.out == Some(30_000))
    );
    // (Too far away: the place asked. A trim's edge snaps too.)
    let snap = Some(Snap {
        within: 240,
        lane: None,
    });
    let out = apply(
        &mut l,
        &[Op::Trim {
            region: "r2".into(),
            start: None,
            end: Some(20_400),
            ripple: RippleMode::Off,
            snap,
        }],
        &g,
    )
    .expect("done");
    assert_eq!(out.places["end"], 20_400);
    let out = apply(
        &mut l,
        &[Op::Trim {
            region: "r2".into(),
            start: Some(900),
            end: None,
            ripple: RippleMode::Off,
            snap,
        }],
        &g,
    )
    .expect("done");
    assert_eq!(out.places["start"], 1000);
    assert_eq!(
        op(
            json!({"op": "split", "at": 1, "lanes": [1], "snap": "zero", "snap_ms": 10, "snap_lane": 2})
        ),
        Op::Split {
            at: 1,
            lanes: t1(),
            snap: Some(Snap {
                within: 480,
                lane: Some(2)
            })
        }
    );
}

#[test]
fn a_place_outside_the_recording_is_refused() {
    let l = list();
    for bad in [
        json!({"op": "insert", "lane": 1, "in": 0, "out": LEN + 1, "at": 0}),
        json!({"op": "insert", "lane": 7, "in": 0, "out": 10, "at": 0}),
        json!({"op": "split", "at": 5, "lanes": [7]}),
        json!({"op": "move", "region": "r2", "by": -1}),
        json!({"op": "delete", "from": 9, "to": 9, "lanes": "all"}),
    ] {
        refused(&l, &[op(bad)]);
    }
}

#[test]
fn a_recording_being_made_grows_its_last_regions() {
    let mut g = Lengths {
        growing: true,
        ..ground()
    };
    let mut l = EditList::new("t", RATE, &g);
    apply(&mut l, &[split(40_000, Lanes::All)], &g).expect("done");
    let on = l.lane(Lane::Track(1));
    assert_eq!((on[0].out, on[1].out), (Some(40_000), None));
    for t in g.tracks.values_mut() {
        *t += 5000;
    }
    assert_eq!(l.frames(&g), LEN + 5000);
    // (Past what is there: refused. The growing end does not stretch or slip.)
    let late = on[1].id.clone();
    let e = apply(
        &mut l.clone(),
        &[op(json!({"op": "trim", "region": "r2", "end": LEN + 6000}))],
        &g,
    )
    .expect_err("refused");
    assert!(e.to_string().contains("no more of the recording"), "{e}");
    for bad in [
        json!({"op": "stretch", "region": late, "speed": 0.9}),
        json!({"op": "slip", "region": late, "by": 5}),
    ] {
        let e = apply(&mut l.clone(), &[op(bad)], &g).expect_err("refused");
        assert!(e.to_string().contains("split it first"), "{e}");
    }
    // (A copy of it is closed at what is there now.)
    apply(
        &mut l,
        &[op(
            json!({"op": "duplicate", "region": late, "at": 200_000}),
        )],
        &g,
    )
    .expect("done");
    assert_eq!(l.lane(Lane::Track(1))[2].out, Some(LEN + 5000));
}

fn folder(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("idn-edit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("a folder");
    d
}

#[test]
fn steps_are_undone_and_redone_through_a_restart() {
    let d = folder("undo");
    let g = ground();
    let mut e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    assert_eq!(e.list.rev, 0);
    assert_eq!(e.state(&g)["undo"], Value::Null);
    let first = e.list.clone();
    let a = e
        .apply(&[split(30_000, Lanes::All)], None, Some(0), None, &g)
        .expect("done");
    assert_eq!(
        (a.rev, a.description.as_str()),
        (1, "Split at 0:00:00 on all tracks")
    );
    assert_eq!(a.changed, ["r1", "r2", "r3"]);
    assert_eq!(a.added, ["r4", "r5", "r6"]);
    let b = e
        .apply(
            &[op(json!({"op": "delete", "region": "r4", "ripple": true}))],
            Some("Drop the end"),
            None,
            None,
            &g,
        )
        .expect("done");
    assert_eq!(b.removed.len(), 3);
    let second = e.list.clone();
    // (A stale rev is refused with the list's.)
    assert_eq!(
        e.apply(&[split(5, Lanes::All)], None, Some(1), None, &g),
        Err(Refused::Stale(2))
    );
    // (Nothing changed: no step, the same rev.)
    let none = e
        .apply(&[split(90_000, Lanes::All)], None, None, None, &g)
        .expect("done");
    assert!(!none.any() && none.rev == 2);
    assert_eq!(e.state(&g)["undo"], "Drop the end");
    let u = e.undo(1).expect("undone");
    assert_eq!(
        (u.rev, u.added.len(), u.description.as_str()),
        (3, 3, "Drop the end")
    );
    assert_eq!(e.state(&g)["redo"], "Drop the end");
    assert_eq!(e.state(&g)["undo"], "Split at 0:00:00 on all tracks");
    drop(e);
    // (After a restart: the same place in the history.)
    let mut e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    assert_eq!(e.history.json()["position"], 1);
    assert_eq!(e.history.json()["steps"].as_array().map(Vec::len), Some(2));
    e.undo(5).expect("undone");
    assert_eq!(e.list.regions, first.regions);
    assert!(e.list.next >= second.next, "ids are never used again");
    assert!(e.undo(1).is_err());
    e.redo(2).expect("redone");
    let mut r = e.list.regions.clone();
    let mut s = second.regions.clone();
    r.sort_by(|a, b| a.id.cmp(&b.id));
    s.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(r, s);
    assert_eq!(e.list.rev, 5);
    // (A new step after an undo drops what could be redone.)
    e.undo(1).expect("undone");
    e.apply(
        &[op(json!({"op": "marker_add", "at": 5}))],
        None,
        None,
        None,
        &g,
    )
    .expect("done");
    assert!(e.redo(1).is_err());
    assert_eq!(e.history.json()["steps"].as_array().map(Vec::len), Some(2));
    drop(e);
    let e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    assert_eq!(
        e.history.json()["steps"][1]["description"],
        "Add a marker at 0:00:00"
    );
    assert_eq!(e.list.markers.len(), 1);
    assert!(d.join("edit.cut.json.bak").is_file());
    let _ = std::fs::remove_dir_all(&d);
}

/// What a step's ripple took to the cut is kept with the step through a restart: an undo
/// turns it back with it, a redo keeps it again; kept only while the list is at the rev
/// it was told for.
#[test]
fn what_a_ripple_took_is_kept_with_its_step() {
    let d = folder("taken");
    let g = ground();
    let mut e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    let cut = op(
        json!({"op": "delete", "from": 10_000, "to": 20_000, "lanes": "all",
        "ripple": true}),
    );
    let a = e.apply(&[cut], None, None, None, &g).expect("done");
    let n = a.ripples.len();
    assert!(n > 0);
    let forth: Vec<Turn> = (0..n)
        .map(|ripple| Turn::Forth { step: 0, ripple })
        .collect();
    assert_eq!(a.turns, forth);
    let t = Taken {
        ripple: 0,
        version: "podcast".into(),
        lines: vec![json!({"at": 15_000, "set": {"channels": {"0": {"fader": -3.0}}}})],
    };
    // (Told for an older rev: left as it is.)
    e.keep_taken(0, BTreeMap::from([(0, vec![t.clone()])]))
        .expect("kept");
    assert!(e.history.last().expect("a step").taken.is_empty());
    e.keep_taken(a.rev, BTreeMap::from([(0, vec![t.clone()])]))
        .expect("kept");
    drop(e);
    let mut e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    assert_eq!(
        e.history.last().expect("a step").taken,
        std::slice::from_ref(&t)
    );
    let u = e.undo(1).expect("undone");
    assert_eq!(u.turns.len(), n);
    assert_eq!(u.turns.last(), Some(&Turn::Back(vec![t.clone()])));
    let r = e.redo(1).expect("redone");
    assert_eq!(r.turns, forth);
    // (Taken again by the redo: none this time.)
    e.keep_taken(r.rev, BTreeMap::from([(0, Vec::new())]))
        .expect("kept");
    drop(e);
    let e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    assert!(e.history.last().expect("a step").taken.is_empty());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_gesture_is_one_step() {
    let d = folder("gesture");
    let g = ground();
    let mut e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    e.apply(&[split(30_000, t1())], None, None, None, &g)
        .expect("done");
    let before = e.list.clone();
    for (i, at) in [31_000u64, 35_000, 42_000].into_iter().enumerate() {
        let a = e
            .apply(
                &[op(json!({"op": "move", "region": "r4", "at": at}))],
                None,
                None,
                Some("drag-1"),
                &g,
            )
            .expect("done");
        assert_eq!(a.rev, 2 + i as u64);
        assert_eq!(a.changed, ["r4"]);
    }
    assert_eq!(e.list.region("r4").map(|r| r.at), Some(42_000));
    assert_eq!(e.history.json()["steps"].as_array().map(Vec::len), Some(2));
    assert_eq!(e.state(&g)["undo"], "Move a region to 0:00:00");
    // (Another gesture is another step; an undo ends one.)
    e.apply(
        &[op(json!({"op": "move", "region": "r4", "at": 50_000}))],
        None,
        None,
        Some("drag-2"),
        &g,
    )
    .expect("done");
    assert_eq!(e.history.json()["steps"].as_array().map(Vec::len), Some(3));
    e.undo(2).expect("undone");
    assert_eq!(e.list.regions, before.regions);
    drop(e);
    let mut e = Edit::open(&d, "cut", RATE, &g, 500).expect("opens");
    e.redo(1).expect("redone");
    assert_eq!(e.list.region("r4").map(|r| r.at), Some(42_000));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn old_steps_fall_off() {
    let d = folder("falloff");
    let g = ground();
    let mut e = Edit::open(&d, "cut", RATE, &g, 3).expect("opens");
    for i in 0..10u64 {
        e.apply(
            &[op(json!({"op": "marker_add", "at": i}))],
            None,
            None,
            None,
            &g,
        )
        .expect("done");
    }
    assert_eq!(e.history.json()["steps"].as_array().map(Vec::len), Some(3));
    e.undo(9).expect("undone");
    assert_eq!(e.list.markers.len(), 7);
    drop(e);
    let e = Edit::open(&d, "cut", RATE, &g, 3).expect("opens");
    assert_eq!(e.history.json()["position"], 0);
    assert_eq!(e.history.json()["steps"].as_array().map(Vec::len), Some(3));
    let text = std::fs::read_to_string(d.join("edit.cut.undo.jsonl")).expect("the file");
    assert!(
        text.lines().count() <= 3 * 2 + 16,
        "written whole again in time"
    );
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn lists_are_copied_renamed_moved_and_removed() {
    let (d, local) = (folder("lists"), folder("lists-local"));
    let g = ground();
    let mut e = Edit::open(&local, "a", RATE, &g, 500).expect("opens");
    e.apply(&[split(30_000, Lanes::All)], None, None, None, &g)
        .expect("done");
    drop(e);
    copy_list(&local, "a", &local, "b").expect("copied");
    assert_eq!(
        copy_list(&local, "a", &local, "b").map_err(|e| e.kind()),
        Err(io::ErrorKind::AlreadyExists)
    );
    let b = EditList::load(&local, "b").expect("reads").expect("there");
    assert_eq!((b.edit.as_str(), b.regions.len()), ("b", 6));
    assert!(
        !local.join("edit.b.undo.jsonl").exists(),
        "a copy starts its own history"
    );
    rename_list(&local, "a", "c").expect("renamed");
    assert_eq!(NamedFiles::Edit.names(&local), ["b", "c"]);
    assert!(local.join("edit.c.undo.jsonl").is_file());
    assert_eq!(
        rename_list(&local, "c", "b").map_err(|e| e.kind()),
        Err(io::ErrorKind::AlreadyExists)
    );
    // (To the recording's folder and back, the history with it.)
    NamedFiles::Edit
        .move_to("c", &local, &d, false)
        .expect("moved");
    assert_eq!(
        NamedFiles::Edit.listing(&d, Some(&local)),
        [
            json!({"name": "b", "store": "local"}),
            json!({"name": "c", "store": "library"})
        ]
    );
    let mut e = Edit::open(&d, "c", RATE, &g, 500).expect("opens");
    e.undo(1).expect("its history came with it");
    drop(e);
    copy_list(&local, "b", &local, "c").expect("copied");
    assert_eq!(
        NamedFiles::Edit
            .move_to("c", &d, &local, false)
            .map_err(|e| e.kind()),
        Err(io::ErrorKind::AlreadyExists)
    );
    NamedFiles::Edit
        .move_to("c", &d, &local, true)
        .expect("replaced");
    assert!(NamedFiles::Edit.names(&d).is_empty() && local.join("edit.c.json.bak").is_file());
    assert_eq!(
        EditList::load(&local, "c")
            .expect("reads")
            .expect("there")
            .regions
            .len(),
        3
    );
    NamedFiles::Edit.remove(&local, "c").expect("removed");
    assert_eq!(NamedFiles::Edit.names(&local), ["b"]);
    assert!(!local.join("edit.c.undo.jsonl").exists());
    assert!(NamedFiles::Edit.file("no/pe").is_none());
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_dir_all(&local);
}

#[test]
fn many_regions_stay_within_the_limit() {
    let mut l = list();
    let g = ground();
    // (Each split of all three lanes adds three regions.)
    let ops: Vec<Op> = (1..=40u64).map(|i| split(i * 100, Lanes::All)).collect();
    apply(&mut l, &ops, &g).expect("done");
    assert_eq!(l.regions.len(), 3 + 120);
    let mut full = l.clone();
    while full.regions.len() < REGIONS_MAX {
        let id = full.id('r');
        let at = 200_000 + full.regions.len() as u64 * 10;
        full.regions
            .push(Region::plain(id, Lane::Track(1), 0, Some(5), at));
    }
    check(&full, &g).expect("at the limit");
    let e = apply(&mut full, &[split(50, t1())], &g).expect_err("refused");
    assert_eq!(e, Refused::Limit("regions"));
    assert_eq!(e.json()["limit"], "regions");
}

#[test]
fn a_cut_lane_stretch_places_every_lane_through_one_speed() {
    let mut l = list();
    // (Track 1 has a hole in the span; the span is 20k..60k.)
    done(
        &mut l,
        &[
            split(20_000, Lanes::All),
            split(60_000, Lanes::All),
            op(json!({"op": "delete", "from": 30_000, "to": 40_000, "lanes": [1]})),
            op(json!({"op": "marker_add", "at": 40_000})),
        ],
    );
    let cut = lane(&l, Lane::All)[1].0.clone();
    let out = done(
        &mut l,
        &[op(
            json!({"op": "stretch", "region": cut, "speed": 0.8, "ripple": true}),
        )],
    );
    assert_eq!(out.places["end"], 70_000);
    let at = |l: &EditList, x: Lane| -> Vec<(u64, u64)> {
        l.lane(x).into_iter().map(|r| (r.at, r.end(LEN))).collect()
    };
    assert_eq!(
        at(&l, Lane::All),
        [(0, 20_000), (20_000, 70_000), (70_000, 110_000)]
    );
    assert_eq!(at(&l, Lane::Track(2)), at(&l, Lane::All));
    assert_eq!(
        at(&l, Lane::Track(1)),
        [
            (0, 20_000),
            (20_000, 32_500),
            (45_000, 70_000),
            (70_000, 110_000)
        ]
    );
    assert_eq!(l.markers[0].at, 45_000, "a marker in it goes with it");
    assert!(l.lane(Lane::Track(1))[0].speed.is_none());
    assert_eq!(l.lane(Lane::Track(1))[1].speed, Some(0.8));
    // (Back to its length: no stretch is kept on any lane.)
    done(
        &mut l,
        &[op(
            json!({"op": "stretch", "region": cut, "length": 40_000, "ripple": true}),
        )],
    );
    assert!(
        l.regions
            .iter()
            .all(|r| r.speed.is_none() && r.len.is_none())
    );
    assert_eq!(
        at(&l, Lane::All),
        [(0, 20_000), (20_000, 60_000), (60_000, 100_000)]
    );
    let e = refused(
        &l,
        &[op(json!({"op": "stretch", "region": cut, "speed": 0.4}))],
    );
    assert!(e.to_string().starts_with("speed:"), "{e}");
}

/// A step, an undo or a redo whose history can't be written is not done at all: the list
/// and the place in its history are as they were, open and on the disk, and the next one
/// goes on from there.
#[test]
fn a_step_not_saved_is_not_done() {
    let dir = idn_common::testing::TempDir::new("mixer-edit-not-saved");
    let d = dir.path();
    let g = ground();
    let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
    let marker = |at: u64| [op(json!({"op": "marker_add", "at": at}))];
    e.apply(&marker(5), None, None, None, &g).expect("done");
    e.apply(&marker(6), None, None, None, &g).expect("done");
    let file = d.join(NamedFiles::Edit.file("cut").unwrap());
    let undo = d.join(NamedFiles::Edit.history("cut").unwrap());
    let (list, state) = (e.list.clone(), e.state(&g));
    let text = std::fs::read_to_string(&file).unwrap();
    // (A folder in the history's place: it can't be written.)
    std::fs::remove_file(&undo).unwrap();
    std::fs::create_dir(&undo).unwrap();
    std::fs::write(undo.join("x"), b"x").unwrap();
    for r in [
        e.apply(&marker(7), None, None, None, &g),
        e.undo(1),
        e.undo(2),
    ] {
        let e = r.expect_err("not saved").to_string();
        assert!(e.contains("could not be written"), "{e}");
    }
    assert_eq!((&e.list, e.state(&g)), (&list, state));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    std::fs::remove_dir_all(&undo).unwrap();
    // The step turned back is the last one done, now and after a restart.
    e.undo(1).expect("undone");
    assert_eq!(e.list.markers.len(), 1);
    drop(e);
    let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
    assert_eq!(e.history.json()["position"], 1);
    e.redo(1).expect("done again");
    assert_eq!(e.list.markers.len(), 2);
}

/// A history too long for where it is sent goes as its newest steps, a history of its
/// own: the place in it counted from the steps left.
#[test]
fn the_newest_of_a_history_fits_a_limit() {
    use super::history::{Delta, History, Step};
    let mut h = History::new(100);
    for i in 0..10 {
        h.push(Step::new(
            &format!("step {i}"),
            1,
            Delta::default(),
            Vec::new(),
        ));
    }
    h.undo();
    h.undo();
    let dir = idn_common::testing::TempDir::new("mixer-edit-history-newest");
    h.save(dir.path(), "cut").unwrap();
    let text =
        std::fs::read_to_string(dir.path().join(NamedFiles::Edit.history("cut").unwrap())).unwrap();
    // What fits goes as it is.
    assert_eq!(
        idn_library::recording::edit_history_newest(&text, text.len()),
        text
    );
    // Half of it: the newest steps, the two undone still to redo.
    let half = idn_library::recording::edit_history_newest(&text, text.len() / 2);
    assert!(half.len() <= text.len() / 2, "{} bytes", half.len());
    let got = History::parse(&half, 100).json();
    let steps = got["steps"].as_array().unwrap();
    assert!((3..10).contains(&steps.len()), "{got}");
    assert_eq!(steps.last().unwrap()["description"], "step 9");
    assert_eq!(got["position"], steps.len() - 2);
    // Room for none: an empty history.
    let none = History::parse(&idn_library::recording::edit_history_newest(&text, 20), 100).json();
    assert_eq!(none["steps"], serde_json::json!([]));
    assert_eq!(none["position"], 0);
}

/// A mix version and an edit list, saved with the recording and saved on this machine:
/// the files' places and names, and every byte in them (other machines, and the library,
/// read them as they are).
#[test]
fn kept_files_have_their_places_and_their_bytes() {
    use crate::record::moves::{LOCAL_FOLDER, Version, VersionLine, local_dir};
    let root = idn_common::testing::TempDir::new("mixer-kept-files");
    let rec = root.path().join("Sunday");
    let local = local_dir(&root.path().join("state").join(LOCAL_FOLDER), &rec);
    std::fs::create_dir_all(&rec).unwrap();
    assert_eq!(local, root.path().join("state/versions/Sunday"));

    let mut mix = Version::new("a", RATE);
    mix.edit = Some("cut".into());
    mix.add([VersionLine::Set {
        at: 5,
        set: json!({"main": {"fader": -1.0}}),
    }]);
    let mix_text = concat!(
        r#"{"at":0,"base":"moves.jsonl","edit":"cut","rate":48000,"version":"a"}"#,
        "\n",
        r#"{"at":5,"set":{"main":{"fader":-1.0}}}"#,
        "\n"
    );
    let g = Lengths {
        tracks: BTreeMap::from([(1, 100)]),
        frames: None,
        growing: false,
    };
    let mut list = EditList::new("cut", RATE, &g);
    apply(
        &mut list,
        &[
            op(json!({"op": "set", "region": "r2", "colour": "#aabbcc"})),
            op(json!({"op": "region_marker_add", "region": "r2", "at": 2, "name": "b"})),
            op(json!({"op": "marker_add", "at": 7, "name": "Verse", "color": "#ff0"})),
        ],
        &g,
    )
    .expect("done");
    let list_text = concat!(
        r#"{"edit":"cut","rate":48000,"rev":0,"next":5,"regions":["#,
        r#"{"id":"r1","lane":"all","in":0,"out":100,"at":0},"#,
        r##"{"id":"r2","lane":1,"in":0,"out":100,"at":0,"colour":"#aabbcc","##,
        r#""markers":[{"id":"k3","at":2,"name":"b"}]}],"#,
        r##""markers":[{"id":"m4","at":7,"name":"Verse","color":"#ff0"}]}"##,
        "\n"
    );
    for dir in [&rec, &local] {
        mix.save(dir).unwrap();
        list.save(dir).unwrap();
        // (Saved over: the one before beside it.)
        let mut next = list.clone();
        next.rev = 1;
        next.save(dir).unwrap();
        let read = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
        assert_eq!(read("mix.a.jsonl"), mix_text);
        assert_eq!(read("edit.cut.json.bak"), list_text);
        assert_eq!(
            read("edit.cut.json"),
            list_text.replace(r#""rev":0"#, r#""rev":1"#)
        );
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["edit.cut.json", "edit.cut.json.bak", "mix.a.jsonl"]);
    }
}

/// A marker of an edit list takes the name a recording's marker takes, and its colour by
/// the same key; a region's name stays shorter.
#[test]
fn a_recordings_marker_fits_an_edit_list() {
    use crate::record::markers::{MarkerFields, MarkerList, NAME_MAX as LONGEST};
    let mut recorded = MarkerList::new(RATE);
    let fields = MarkerFields {
        name: Some("x".repeat(LONGEST)),
        color: Some("#ff8800".into()),
        ..MarkerFields::default()
    };
    let m = serde_json::to_value(recorded.add(9, fields, None).expect("placed")).unwrap();
    let mut l = list();
    done(
        &mut l,
        &[op(
            json!({"op": "marker_add", "at": 9, "name": m["name"], "color": m["color"]}),
        )],
    );
    let kept = serde_json::to_value(&l.markers[0]).unwrap();
    assert_eq!((&kept["name"], &kept["color"]), (&m["name"], &m["color"]));
    let long = "x".repeat(LONGEST + 1);
    for bad in [
        json!({"op": "marker_add", "at": 9, "name": long}),
        json!({"op": "marker_set", "marker": "m4", "name": long}),
        json!({"op": "region_marker_add", "region": "r2", "at": 9, "name": long}),
        json!({"op": "marker_add", "at": 9, "color": "red"}),
        json!({"op": "set", "region": "r2", "name": "x".repeat(NAME_MAX + 1)}),
    ] {
        assert!(Op::parse(&bad, RATE).is_err(), "{bad}");
    }
}

/// A history that can't be read is empty, and is not written over: kept beside the new one.
#[test]
fn an_unread_history_is_kept_beside_the_new_one() {
    use super::history::{Delta, History, Step};
    let dir = idn_common::testing::TempDir::new("mixer-edit-history-unread");
    let undo = dir.path().join(NamedFiles::Edit.history("cut").unwrap());
    // (A folder in its place: it can't be read.)
    std::fs::create_dir(&undo).unwrap();
    std::fs::write(undo.join("steps"), b"as they were").unwrap();
    let mut h = History::load(dir.path(), "cut", 100);
    assert!(!h.can_undo());
    h.push(Step::new("one", 1, Delta::default(), Vec::new()));
    h.save(dir.path(), "cut").unwrap();
    let kept = undo.with_extension("jsonl.bak").join("steps");
    assert_eq!(std::fs::read(kept).unwrap(), b"as they were");
    h.push(Step::new("two", 1, Delta::default(), Vec::new()));
    h.save(dir.path(), "cut").unwrap();
    let again = History::load(dir.path(), "cut", 100);
    assert_eq!(again.position(), 2);
}

/// Three markers added, a step each, the list and its history kept in `d`: the list as it
/// was before them.
fn three_steps(d: &std::path::Path) -> EditList {
    let g = ground();
    let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
    let first = e.list.clone();
    for at in 5..8 {
        let add = [op(json!({"op": "marker_add", "at": at}))];
        e.apply(&add, None, None, None, &g).expect("done");
    }
    first
}

/// A step after a history whose last line is torn, or only without its end of line, is
/// kept: it was joined to that line, and lost at the next start.
#[test]
fn a_step_after_a_torn_line_is_kept() {
    let g = ground();
    for torn in [true, false] {
        let dir = idn_common::testing::TempDir::new("mixer-edit-torn");
        let d = dir.path();
        let first = three_steps(d);
        let undo = d.join(NamedFiles::Edit.history("cut").unwrap());
        let mut text = std::fs::read_to_string(&undo).unwrap();
        if torn {
            text.push_str(r#"{"step":{"descr"#);
        } else {
            assert_eq!(text.pop(), Some('\n'));
        }
        std::fs::write(&undo, text).unwrap();
        let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
        assert_eq!(e.history.position(), 3, "torn: {torn}");
        let add = [op(json!({"op": "marker_add", "at": 9}))];
        e.apply(&add, None, None, None, &g).expect("done");
        drop(e);
        let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
        assert_eq!(e.history.position(), 4, "torn: {torn}");
        e.undo(4).expect("undone");
        assert_eq!(e.list.markers, first.markers);
        assert_eq!(e.list.regions, first.regions);
    }
}

/// A history with a line that can't be read before its last one misses a step: it isn't
/// used, and is kept beside the new one.
#[test]
fn a_history_with_a_hole_is_set_aside() {
    let dir = idn_common::testing::TempDir::new("mixer-edit-hole");
    let d = dir.path();
    let g = ground();
    three_steps(d);
    let undo = d.join(NamedFiles::Edit.history("cut").unwrap());
    let text = std::fs::read_to_string(&undo).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    let n = lines.len();
    lines[n - 2] = r#"{"step":{"descr"#;
    let damaged = lines.join("\n") + "\n";
    std::fs::write(&undo, &damaged).unwrap();
    let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
    assert!(!e.history.can_undo());
    let add = [op(json!({"op": "marker_add", "at": 9}))];
    e.apply(&add, None, None, None, &g).expect("done");
    let kept = std::fs::read_to_string(undo.with_extension("jsonl.bak")).unwrap();
    assert_eq!(kept, damaged);
}

/// A power cut after a list's save and before its history's: the history is the one of the
/// list before, and isn't used on this one (a ripple was moved back a second time).
#[test]
fn a_history_of_another_list_is_not_undone() {
    let g = ground();
    for undoing in [false, true] {
        let dir = idn_common::testing::TempDir::new("mixer-edit-behind");
        let d = dir.path();
        let undo = d.join(NamedFiles::Edit.history("cut").unwrap());
        let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
        for s in [
            json!({"op": "split", "at": 40_000, "lanes": "all"}),
            json!({"op": "delete", "from": 10_000, "to": 20_000, "lanes": "all", "ripple": "all"}),
        ] {
            e.apply(&[op(s)], None, None, None, &g).expect("done");
        }
        let before = std::fs::read(&undo).unwrap();
        if undoing {
            e.undo(1).expect("undone");
        } else {
            let more = [op(json!({"op": "split", "at": 70_000, "lanes": "all"}))];
            e.apply(&more, None, None, None, &g).expect("done");
        }
        let list = e.list.clone();
        drop(e);
        std::fs::write(&undo, &before).unwrap();
        let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
        assert_eq!(e.list, list);
        assert!(e.undo(1).is_err(), "undoing: {undoing}");
        assert_eq!(e.list, list, "undoing: {undoing}");
        // The next step starts a history of its own, the other one kept.
        let add = [op(json!({"op": "marker_add", "at": 9}))];
        e.apply(&add, None, None, None, &g).expect("done");
        drop(e);
        let kept = std::fs::read(undo.with_extension("jsonl.bak")).unwrap();
        assert_eq!(kept, before);
        let mut e = Edit::open(d, "cut", RATE, &g, 500).expect("opens");
        e.undo(1).expect("undone");
        assert_eq!(e.list.regions, list.regions);
    }
}
