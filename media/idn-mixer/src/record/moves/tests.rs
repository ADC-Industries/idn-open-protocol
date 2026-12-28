use super::*;
use idn_common::testing::TempDir;

fn keys(k: &[&str]) -> Keys {
    k.iter().map(|s| (*s).to_owned()).collect()
}

/// A fader move of channel `ch` (from 0) at `at`.
fn fader(at: u64, ch: usize, db: f64) -> Move {
    Move {
        at,
        set: json!({"channels": {ch.to_string(): {"fader": db}}}),
    }
}

/// The patch from `a` to `b`, applied to `a`, gives `b`; a fader move is one tiny leaf.
#[test]
fn a_change_patched_back_is_the_settings_after_it() {
    let a = Settings::new(8);
    type Change = fn(&mut Settings);
    let changes: [(&str, Change); 5] = [
        ("fader", |s| s.channels[3].fader = -6.0),
        ("mute", |s| s.channels[0].mute = true),
        ("eq band", |s| s.channels[1].eq[2].gain = 3.5),
        ("send", |s| {
            s.channels[2].sends[1].level = -12.0;
            s.channels[2].sends[1].on = true;
        }),
        ("rename", |s| s.channels[4].name = "Pastor".into()),
    ];
    for (what, f) in changes {
        let mut b = a.clone();
        f(&mut b);
        let p = change(&a, &b).unwrap_or_else(|| panic!("{what}: no patch"));
        let mut v = serde_json::to_value(&a).unwrap();
        apply(&mut v, &p);
        let back: Settings = serde_json::from_value(v).unwrap();
        assert_eq!(back, b, "{what}: {p}");
    }
    let mut b = a.clone();
    b.channels[3].fader = -6.0;
    assert_eq!(
        change(&a, &b).unwrap(),
        json!({"channels": {"3": {"fader": -6.0}}})
    );
    // Several at once: one patch.
    b.channels[1].eq[2].gain = 3.5;
    let mut v = serde_json::to_value(&a).unwrap();
    apply(&mut v, &change(&a, &b).unwrap());
    assert_eq!(serde_json::from_value::<Settings>(v).unwrap(), b);
    assert_eq!(change(&a, &a), None);
}

/// A change of channels and of a bus at once is one patch with both, and patches applied
/// to settings give the same whether they set channels alone (those channels alone go
/// through JSON) or more (the whole desk does).
#[test]
fn channels_and_the_rest_change_and_apply_alike() {
    let a = Settings::new(8);
    let mut b = a.clone();
    b.channels[5].fader = -3.0;
    b.channels[6].mute = true;
    b.main.fader = -1.5;
    let p = change(&a, &b).unwrap();
    assert_eq!(p["channels"]["5"]["fader"], -3.0);
    assert_eq!(p["channels"]["6"]["mute"], true);
    assert_eq!(p["main"]["fader"], -1.5);
    assert!(p["channels"].get("0").is_none());
    let whole = |patches: &[Value]| {
        let mut v = serde_json::to_value(&a).unwrap();
        patches.iter().for_each(|p| apply(&mut v, p));
        serde_json::from_value::<Settings>(v).unwrap()
    };
    let cases: [Vec<Value>; 4] = [
        vec![
            fader(0, 2, -9.0).set,
            fader(1, 2, -8.0).set,
            fader(2, 7, 1.0).set,
        ],
        vec![json!({"channels": {"1": {"mute": true}, "3": {"pan": 0.25}}})],
        vec![fader(0, 2, -9.0).set, json!({"main": {"fader": -4.0}})],
        // A channel the desk doesn't have: left out, either way.
        vec![fader(0, 30, -9.0).set, fader(0, 1, -2.0).set],
    ];
    for patches in cases {
        let mut s = a.clone();
        apply_to(&mut s, &patches).unwrap();
        assert_eq!(s, whole(&patches), "{patches:?}");
    }
    // A different number of channels: every channel is in the patch's reach again.
    let c = Settings::new(4);
    assert!(change(&a, &c).is_some());
}

/// What is not part of a mix makes no move: the X32, the headphones, solo.
#[test]
fn what_is_not_a_mix_makes_no_move() {
    let a = Settings::new(4);
    let mut b = a.clone();
    b.x32.address = "10.0.0.9".into();
    b.record_format = "pcm24".into();
    b.monitor.fader = -20.0;
    b.channels[0].solo = true;
    b.aux[0].listen = true;
    assert_eq!(change(&a, &b), None);
}

/// A plugin's state is never in a move: a mark where it changed, the rest as any change.
#[test]
fn a_plugins_state_is_a_mark() {
    let mut a = Settings::new(2);
    a.channels[1].inserts.push(Insert {
        key: "clap:/x.clap#comp".into(),
        name: "Comp".into(),
        bypass: false,
        state: "QUJD".repeat(1000).into(),
        sleep_when_silent: None,
    });
    let mut b = a.clone();
    b.channels[1].inserts[0].state = "REVG".repeat(1000).into();
    assert_eq!(
        change(&a, &b).unwrap(),
        json!({"channels": {"1": {"inserts": {"0": {"plugin_state": true}}}}})
    );
    let mut c = a.clone();
    c.channels[1].inserts[0].bypass = true;
    assert_eq!(
        change(&a, &c).unwrap(),
        json!({"channels": {"1": {"inserts": {"0": {"bypass": true}}}}})
    );
    // Applied, the state is kept; the mark changes nothing.
    let mut s = a.clone();
    apply_to(&mut s, &[change(&a, &c).unwrap(), change(&a, &b).unwrap()]).unwrap();
    assert!(s.channels[1].inserts[0].bypass);
    assert_eq!(
        s.channels[1].inserts[0].state,
        a.channels[1].inserts[0].state
    );
    // A plugin added: whole, its state a mark.
    let mut d = a.clone();
    d.channels[0].inserts.push(Insert {
        key: "clap:/y.clap#eq".into(),
        state: "WFla".into(),
        ..Default::default()
    });
    let p = change(&a, &d).unwrap();
    assert_eq!(
        p["channels"]["0"]["inserts"][0]["plugin_state"], true,
        "{p}"
    );
    assert!(!p.to_string().contains("WFla"), "{p}");
}

/// A drag of moves every 5 ms: at most one move of that leaf in 10 ms, its last value
/// written; another leaf goes at once.
#[test]
fn moves_are_coalesced() {
    let rate = 48_000;
    let window = u64::from(rate) * COALESCE_MS / 1000;
    let mut c = Coalescer::new(rate);
    let mut out = Vec::new();
    for k in 0..=43u64 {
        let at = k * 240;
        out.extend(c.push(at, &fader(at, 0, -(k as f64)).set));
    }
    // (The last held back: 10 ms after the one at 10080 has not come yet.)
    let mute = c.push(10_400, &json!({"channels": {"1": {"mute": true}}}));
    assert_eq!(mute.len(), 1);
    assert_eq!(mute[0].at, 10_400);
    assert_eq!(mute[0].set, json!({"channels": {"1": {"mute": true}}}));
    out.extend(mute);
    let held = c.flush();
    assert_eq!(held.len(), 1);
    assert_eq!(held[0].at, 10_080 + window, "a window after the last");
    out.extend(held);
    let fades: Vec<(u64, f64)> = out
        .iter()
        .filter_map(|m| Some((m.at, m.set["channels"]["0"]["fader"].as_f64()?)))
        .collect();
    assert!(fades.len() <= 23, "{fades:?}");
    assert!(fades.len() >= 18, "{fades:?}");
    for w in fades.windows(2) {
        assert!(w[1].0 >= w[0].0 + window, "{fades:?}");
    }
    assert_eq!(fades[0], (0, 0.0));
    assert_eq!(fades.last().unwrap().1, -43.0, "the last value kept");
    assert!(c.flush().is_empty());
}

/// Where the place goes back, a leaf's next move is written at its own place, and the window
/// starts anew there; what was held back before is written at the later place.
#[test]
fn a_move_after_a_locate_back_is_at_its_own_place() {
    let rate = 48_000;
    let window = u64::from(rate) * COALESCE_MS / 1000;
    let mut c = Coalescer::new(rate);
    let mut push = |at: u64, db: f64| -> Vec<(u64, f64)> {
        c.push(at, &fader(at, 0, db).set)
            .iter()
            .map(|m| (m.at, m.set["channels"]["0"]["fader"].as_f64().unwrap()))
            .collect()
    };
    assert_eq!(push(96_000, -1.0), [(96_000, -1.0)]);
    assert!(push(96_100, -2.0).is_empty());
    // (Back to 1 s, one held back.)
    let back = push(48_000, -3.0);
    assert_eq!(back, [(96_000 + window, -2.0), (48_000, -3.0)]);
    assert!(push(48_100, -4.0).is_empty(), "coalesced there too");
    assert_eq!(push(48_000 + window, -5.0), [(48_000 + window, -5.0)]);
    // (Back again with none held.)
    assert_eq!(push(1_000, -6.0), [(1_000, -6.0)]);
    assert!(c.flush().is_empty());
    // One written a window after the last, its change having come before that: the next, come
    // after it, hasn't gone back.
    assert!(c.push(1_100, &fader(1_100, 0, -7.0).set).is_empty());
    assert_eq!(c.flush()[0].at, 1_000 + window);
    assert!(c.push(1_200, &fader(1_200, 0, -8.0).set).is_empty());
    assert_eq!(c.flush()[0].at, 1_000 + 2 * window);
    // Moved on some lanes only, by a gap opened there: the next comes before them.
    c.moved(|_, at| at + 48_000);
    assert_eq!(c.push(2_500, &fader(2_500, 0, -9.0).set)[0].at, 2_500);
}

/// A touch located back, or forward: the moves between its two stretches stay, those played
/// over go.
#[test]
fn moves_between_two_stretches_stay() {
    let stretch = |id, ats: [u64; 2]| Stretch {
        id,
        until: 0,
        moves: ats.iter().map(|at| fader(*at, 0, -30.0)).collect(),
    };
    let (late, early) = (stretch(1, [100_000, 102_000]), stretch(2, [20_000, 22_000]));
    for hand in [[late.clone(), early.clone()], [early, late]] {
        let mut log = Log::new(1000);
        log.add([10_000, 21_000, 60_000, 101_000, 110_000].map(|at| fader(at, 0, -1.0)));
        log.merge(&hand);
        let ats: Vec<u64> = log.moves.iter().map(|m| m.at).collect();
        assert_eq!(
            ats,
            [10_000, 20_000, 22_000, 60_000, 100_000, 102_000, 110_000]
        );
    }
}

/// The settings at a sample: the base and every move up to it, from a checkpoint or
/// not; the moves between two samples.
#[test]
fn the_settings_at_a_time() {
    let rate = 1000;
    let base = serde_json::to_value(Settings::new(4)).unwrap();
    let mut log = Log::new(rate);
    // A fader move every 100 ms for 100 s, and a mute at 50 s.
    log.add((1..=1000u64).map(|i| fader(i * 100, 0, -(i as f64) / 10.0)));
    log.add([Move {
        at: 50_000,
        set: json!({"channels": {"2": {"mute": true}}}),
    }]);
    let p = Player::new(base.clone(), log.clone());
    assert_eq!(p.len(), 1001);
    assert!(!p.checkpoints.is_empty(), "checkpoints kept");
    let by_hand = |t: u64| {
        let mut v = base.clone();
        for m in log.moves.iter().filter(|m| m.at <= t) {
            apply(&mut v, &m.set);
        }
        v
    };
    for t in [0, 50, 100, 49_999, 50_000, 61_234, 99_999, 100_000, 500_000] {
        assert_eq!(p.at(t), by_hand(t), "at {t}");
    }
    assert_eq!(p.at(0)["channels"][0]["fader"], 0.0);
    assert_eq!(p.at(1_250)["channels"][0]["fader"], -1.2);
    assert_eq!(p.at(50_000)["channels"][2]["mute"], true);
    assert_eq!(p.at(49_999)["channels"][2]["mute"], false);
    assert_eq!(p.due(100, 400).len(), 3);
    assert_eq!(p.due(49_950, 50_000).len(), 2);
    assert!(p.due(400, 400).is_empty());
    assert!(p.automated(&keys(&["channels", "0", "fader"])));
    assert!(
        p.automated(&keys(&["channels", "0"])),
        "a whole it is part of"
    );
    assert!(!p.automated(&keys(&["channels", "1", "fader"])));
}

/// However many moves there are, few whole desks are kept, and the settings at any
/// sample are the base with each move up to it; the same when the moves come bit by bit,
/// a few of them late.
#[test]
fn few_whole_desks_are_kept() {
    let base = serde_json::to_value(Settings::new(2)).unwrap();
    let n = 40 * CHECKPOINT_MOVES as u64 + 7;
    let mut log = Log::new(1000);
    log.add((1..=n).map(|i| fader(i * 10, (i % 2) as usize, -(i as f64) / 100.0)));
    let whole = Player::new(base.clone(), log.clone());
    assert!(whole.checkpoints.len() <= CHECKPOINTS_MAX);
    assert_eq!(whole.step, 2 * CHECKPOINT_MOVES);
    let mut bits = Player::new(base.clone(), Log::new(1000));
    for part in log.moves.chunks(100) {
        bits.append(part.to_vec());
        assert!(bits.checkpoints.len() <= CHECKPOINTS_MAX);
    }
    bits.append(Vec::new());
    assert_eq!(bits.moves, whole.moves);
    assert_eq!(bits.checkpoints, whole.checkpoints);
    assert_eq!(bits.automated, whole.automated);
    let same = |p: &Player, log: &Log| {
        for t in [0, 10, 25_555, 51_200, 51_205, 80_000, n * 10, n * 20] {
            let mut v = base.clone();
            for m in log.moves.iter().filter(|m| m.at <= t) {
                apply(&mut v, &m.set);
            }
            assert_eq!(p.at(t), v, "at {t}");
        }
    };
    same(&whole, &log);
    // Late ones: at a sample that has one already (after it), and between two.
    let late = [fader(51_200, 0, -70.0), fader(60_005, 1, -71.0)];
    bits.append(late.to_vec());
    log.add(late);
    assert_eq!(bits.moves, log.moves);
    same(&bits, &log);
    assert_eq!(bits.at(51_205)["channels"][0]["fader"], -70.0);
}

/// A file being written is read on from where it was read to: whole lines only, a half
/// one once its rest is there; a file that got shorter is another one.
#[test]
fn a_growing_file_is_read_on() {
    let dir = TempDir::new("mixer-moves-read-on");
    let path = dir.join(FILE);
    assert_eq!(Log::read_on(dir.path(), 0).unwrap(), None);
    let mut a = Appender::new(dir.path(), 48_000);
    a.put(&fader(10, 0, -1.0)).unwrap();
    a.sync().unwrap();
    let size = || std::fs::metadata(&path).unwrap().len();
    let (log, read) = Log::load_to(dir.path(), 0).unwrap().unwrap();
    assert_eq!((log.moves.len(), read), (1, size()));
    let none = Log::read_on(dir.path(), read).unwrap();
    assert_eq!(none, Some((Vec::new(), read)));
    a.put(&fader(20, 0, -2.0)).unwrap();
    a.put(&fader(30, 1, -3.0)).unwrap();
    a.sync().unwrap();
    let (more, read) = Log::read_on(dir.path(), read).unwrap().unwrap();
    assert_eq!(more, [fader(20, 0, -2.0), fader(30, 1, -3.0)]);
    assert_eq!(read, size());
    // Half a line, left for the next time, by a whole load too.
    let write = |t: &str| {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(t.as_bytes()).unwrap();
    };
    let line = fader(40, 0, -4.0).line();
    let (one, two) = line.split_at(line.len() / 2);
    write(one);
    let half = Log::read_on(dir.path(), read).unwrap();
    assert_eq!(half, Some((Vec::new(), read)));
    assert_eq!(Log::load_to(dir.path(), 0).unwrap().unwrap().1, read);
    // (Whole but for its line end: a line, and not read twice.)
    write(two);
    let (more, read) = Log::read_on(dir.path(), read).unwrap().unwrap();
    assert_eq!(more, [fader(40, 0, -4.0)]);
    write("\n");
    let (more, read) = Log::read_on(dir.path(), read).unwrap().unwrap();
    assert!(more.is_empty());
    assert_eq!(read, size());
    std::fs::write(&path, header(48_000, BASE)).unwrap();
    assert_eq!(Log::read_on(dir.path(), read).unwrap(), None);
}

/// Of the desk but its channels, only what differs is in a move.
#[test]
fn only_the_sections_that_differ_are_in_a_move() {
    let a = Settings::new(2);
    let mut b = a.clone();
    b.main.fader = -5.0;
    b.automix = !a.automix;
    b.clock = "own".into();
    b.channels[1].fader = -3.0;
    assert_eq!(
        change(&a, &b),
        Some(json!({
            "main": {"fader": -5.0},
            "automix": b.automix,
            "channels": {"1": {"fader": -3.0}},
        }))
    );
    assert_eq!(change(&a, &a), None);
}

/// A channel, a control on every channel, a control on one, a path from the top.
#[test]
fn what_a_selection_takes() {
    let ch2 = Select {
        channel: Some(2),
        control: None,
    };
    assert!(ch2.matches(&keys(&["channels", "1", "fader"])));
    assert!(ch2.matches(&keys(&["channels", "1", "eq", "2", "gain"])));
    assert!(!ch2.matches(&keys(&["channels", "0", "fader"])));
    assert!(!ch2.matches(&keys(&["main", "fader"])));
    let faders = Select {
        channel: None,
        control: Some("fader".into()),
    };
    assert!(faders.matches(&keys(&["channels", "5", "fader"])));
    assert!(!faders.matches(&keys(&["channels", "5", "mute"])));
    let eq1 = Select {
        channel: Some(1),
        control: Some("eq".into()),
    };
    assert!(eq1.matches(&keys(&["channels", "0", "eq", "2", "gain"])));
    assert!(!eq1.matches(&keys(&["channels", "1", "eq", "2", "gain"])));
    let band = Select {
        channel: Some(1),
        control: Some("eq.2".into()),
    };
    assert!(
        band.matches(&keys(&["channels", "0", "eq"])),
        "the whole EQ"
    );
    assert!(!band.matches(&keys(&["channels", "0", "eq", "3", "gain"])));
    let main = Select {
        channel: None,
        control: Some("main.fader".into()),
    };
    assert!(main.matches(&keys(&["main", "fader"])));
    assert!(!main.matches(&keys(&["main", "mute"])));
    assert!(Select::default().matches(&keys(&["anything"])));
    let ignore = [ch2, faders];
    let p = json!({"channels": {"0": {"fader": -3.0, "mute": true}, "1": {"pan": 0.5}}});
    assert_eq!(
        filter(&p, |k| !ignored(&ignore, k)),
        Some(json!({"channels": {"0": {"mute": true}}}))
    );
}

/// Moves made by hand over a log: the touched leaf's old moves between the touch's first
/// and last change go, the others stay.
#[test]
fn a_touch_replaces_only_its_leaves_in_its_span() {
    let rate = 1000;
    let mut log = Log::new(rate);
    log.add((0..=10u64).map(|s| fader(s * 1000, 0, -(s as f64))));
    log.add([Move {
        at: 5000,
        set: json!({"channels": {"0": {"mute": true}}}),
    }]);
    let overlay = [
        fader(3500, 0, -30.0),
        fader(4000, 0, -31.0),
        fader(6000, 0, -32.0),
    ];
    log.merge(&[Stretch {
        moves: overlay.to_vec(),
        ..Default::default()
    }]);
    let faders: Vec<(u64, f64)> = log
        .moves
        .iter()
        .filter_map(|m| Some((m.at, m.set["channels"]["0"]["fader"].as_f64()?)))
        .collect();
    assert_eq!(
        faders,
        [
            (0, 0.0),
            (1000, -1.0),
            (2000, -2.0),
            (3000, -3.0),
            (3500, -30.0),
            (4000, -31.0),
            (6000, -32.0),
            (7000, -7.0),
            (8000, -8.0),
            (9000, -9.0),
            (10_000, -10.0)
        ]
    );
    // The mute at 5 s kept, alone in its move (the fader's leaf there taken out).
    let at5: Vec<&Move> = log.moves.iter().filter(|m| m.at == 5000).collect();
    assert_eq!(at5.len(), 1);
    assert_eq!(at5[0].set, json!({"channels": {"0": {"mute": true}}}));
}

/// Moves appended line by line read back; a torn last line skipped, and the next move
/// on a line of its own; a rewrite keeps the file before it.
#[test]
fn the_file_line_by_line() {
    let dir = TempDir::new("mixer-moves-file");
    assert_eq!(Log::load(dir.path(), 48_000).unwrap(), None);
    let mut a = Appender::new(dir.path(), 48_000);
    for m in [
        fader(10, 0, -1.0),
        fader(2000, 1, -2.0),
        fader(4000, 0, -3.0),
    ] {
        a.put(&m).unwrap();
    }
    a.sync().unwrap();
    let text = std::fs::read_to_string(dir.join(FILE)).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    let head: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(head, json!({"at": 0, "rate": 48_000, "base": "desk.json"}));
    assert_eq!(
        serde_json::from_str::<Value>(lines[1]).unwrap(),
        json!({"at": 10, "set": {"channels": {"0": {"fader": -1.0}}}})
    );
    let log = Log::load(dir.path(), 0).unwrap().unwrap();
    assert_eq!((log.rate, log.base.as_str()), (48_000, "desk.json"));
    assert_eq!(
        log.moves,
        [
            fader(10, 0, -1.0),
            fader(2000, 1, -2.0),
            fader(4000, 0, -3.0)
        ]
    );
    drop(a);
    // Cut off mid-line.
    let mut f = OpenOptions::new()
        .append(true)
        .open(dir.join(FILE))
        .unwrap();
    f.write_all(br#"{"at": 5000, "set": {"chan"#).unwrap();
    drop(f);
    assert_eq!(Log::load(dir.path(), 0).unwrap().unwrap().moves.len(), 3);
    let mut a = Appender::new(dir.path(), 48_000);
    a.put(&fader(6000, 2, -4.0)).unwrap();
    a.sync().unwrap();
    let log = Log::load(dir.path(), 0).unwrap().unwrap();
    assert_eq!(log.moves.len(), 4);
    assert_eq!(log.moves[3], fader(6000, 2, -4.0));
    // Rewritten whole: the file before it kept beside it.
    let before = std::fs::read(dir.join(FILE)).unwrap();
    let mut l = log.clone();
    l.remove(0, u64::MAX, |_| true);
    l.save(dir.path()).unwrap();
    assert_eq!(std::fs::read(dir.join(BACKUP)).unwrap(), before);
    assert!(Log::load(dir.path(), 0).unwrap().unwrap().moves.is_empty());
}
