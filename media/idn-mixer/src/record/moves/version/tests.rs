use super::*;

fn fader(at: u64, ch: usize, db: f64) -> Move {
    Move {
        at,
        set: json!({"channels": {ch.to_string(): {"fader": db}}}),
    }
}

fn base() -> Value {
    json!({"channels": [{"fader": 0.0, "mute": false}, {"fader": 0.0, "mute": false}]})
}

fn recorded() -> Log {
    let mut l = Log::new(48_000);
    l.add([
        fader(100, 0, -1.0),
        fader(200, 0, -2.0),
        fader(300, 0, -3.0),
        fader(400, 0, -4.0),
        fader(250, 1, -9.0),
    ]);
    l
}

fn fader_at(l: &Log, t: u64, ch: usize) -> f64 {
    Player::new(base(), l.clone()).at(t)["channels"][ch]["fader"]
        .as_f64()
        .unwrap()
}

#[test]
fn names_and_files() {
    assert_eq!(
        NamedFiles::Mix.file("Podcast_2").as_deref(),
        Some("mix.Podcast_2.jsonl")
    );
    for bad in ["", "a b", "a/b", "..", "a.b", &"x".repeat(41)] {
        assert!(NamedFiles::Mix.file(bad).is_none(), "{bad}");
    }
}

/// A version's file read back as written, releases and all; a torn line skipped.
#[test]
fn a_version_is_read_as_written() {
    let mut v = Version::new("a", 48_000);
    v.merge(&played(&[fader(150, 0, -20.0), fader(220, 0, -21.0)], 0));
    let text = v.text();
    assert!(text.starts_with(r#"{"at":0,"base":"moves.jsonl","rate":48000,"version":"a"}"#));
    assert_eq!(Version::parse("a", &text, 44_100), v);
    let torn = format!("{text}{{\"at\":900,\"se");
    assert_eq!(Version::parse("a", &torn, 44_100), v);
}

/// A touch on a control: the version has it for the touch, then the recorded moves
/// again, from the value they have there; other controls are the recorded ones.
#[test]
fn a_touch_holds_a_control_then_gives_it_back() {
    let mut v = Version::new("a", 48_000);
    v.merge(&played(&[fader(150, 0, -20.0), fader(320, 0, -21.0)], 0));
    assert_eq!(
        v.lines.last(),
        Some(&VersionLine::Release {
            at: 321,
            paths: vec![keys_of("channels.0.fader")]
        })
    );
    let l = v.over(&base(), &recorded());
    for (t, want) in [
        (120, -1.0),
        (150, -20.0),
        (200, -20.0),
        (300, -20.0),
        (320, -21.0),
        (321, -3.0),
        (400, -4.0),
    ] {
        assert_eq!(fader_at(&l, t, 0), want, "at {t}");
    }
    assert_eq!(fader_at(&l, 260, 1), -9.0);
    // (The recorded moves themselves are as they were.)
    assert_eq!(recorded().moves.len(), 5);
}

/// The same touch written again as it goes on (a save every few seconds): one
/// release, at its end.
#[test]
fn a_touch_saved_as_it_goes_keeps_one_release() {
    let hand = [
        fader(150, 0, -20.0),
        fader(220, 0, -21.0),
        fader(390, 0, -22.0),
    ];
    let mut v = Version::new("a", 48_000);
    v.merge(&played(&hand[..2], 0));
    v.merge(&played(&hand, 0));
    v.merge(&played(&hand, 0));
    let releases: Vec<u64> = v
        .lines
        .iter()
        .filter(|l| matches!(l, VersionLine::Release { .. }))
        .map(VersionLine::at)
        .collect();
    assert_eq!(releases, [391]);
    let l = v.over(&base(), &recorded());
    assert_eq!(fader_at(&l, 300, 0), -21.0);
    assert_eq!(fader_at(&l, 395, 0), -3.0);
    assert_eq!(fader_at(&l, 400, 0), -4.0);
}

/// A control set once by hand and held: it keeps its value to where the touch ends,
/// also when the touch is saved on the way; then the recorded moves again.
#[test]
fn a_control_set_and_held_keeps_its_value_to_the_touchs_end() {
    let hand = [fader(150, 0, -20.0)];
    let mut v = Version::new("a", 48_000);
    v.merge(&played(&hand, 200));
    v.merge(&played(&hand, 320));
    v.merge(&played(&hand, 390));
    let releases: Vec<u64> = v
        .lines
        .iter()
        .filter(|l| matches!(l, VersionLine::Release { .. }))
        .map(VersionLine::at)
        .collect();
    assert_eq!(releases, [391]);
    let l = v.over(&base(), &recorded());
    for t in [150, 151, 260, 390] {
        assert_eq!(fader_at(&l, t, 0), -20.0, "at {t}");
    }
    assert_eq!(fader_at(&l, 395, 0), -3.0);
    // (A place before the last change, a loop's turn: the last change ends it.)
    let mut v = Version::new("a", 48_000);
    v.merge(&played(&[fader(150, 0, -20.0), fader(220, 0, -21.0)], 10));
    assert_eq!(v.lines.last().map(VersionLine::at), Some(221));
}

/// A control the version holds without an end (set by `moves_set`): a touch inside
/// adds no release, and the recorded moves after it stay out.
#[test]
fn a_held_control_stays_held() {
    let mut v = Version::new("a", 48_000);
    v.add([VersionLine::Set {
        at: 50,
        set: fader(0, 0, -30.0).set,
    }]);
    v.merge(&played(&[fader(150, 0, -20.0)], 0));
    assert!(v.lines.iter().all(|l| matches!(l, VersionLine::Set { .. })));
    let l = v.over(&base(), &recorded());
    assert_eq!(fader_at(&l, 60, 0), -30.0);
    assert_eq!(fader_at(&l, 400, 0), -20.0);
}

/// Recorded moves added under a version: as the version over all of them, those of a
/// control it holds left out from where it holds it; one at or before a release, or at a
/// line's sample, asks for the whole again.
#[test]
fn moves_added_under_a_version() {
    let mut v = Version::new("a", 48_000);
    v.add([
        VersionLine::Set {
            at: 120,
            set: fader(0, 1, -30.0).set,
        },
        VersionLine::Release {
            at: 220,
            paths: vec![keys_of("channels.1.fader")],
        },
        VersionLine::Set {
            at: 450,
            set: fader(0, 0, -20.0).set,
        },
    ]);
    let held = v.held();
    let both = json!({"channels": {"0": {"fader": -7.0, "mute": true}}});
    let more = [
        fader(440, 0, -5.0),
        fader(460, 0, -6.0),
        fader(470, 1, -8.0),
        Move { at: 480, set: both },
    ];
    let mut p = Player::new(base(), v.over(&base(), &recorded()));
    p.append(held.added(more.to_vec()).unwrap());
    let mut all = recorded();
    all.add(more);
    let whole = Player::new(base(), v.over(&base(), &all));
    assert_eq!(p.moves, whole.moves);
    assert_eq!(p.automated, whole.automated);
    let at = |t: u64, ch: usize| p.at(t)["channels"][ch].clone();
    assert_eq!(at(440, 0)["fader"], -5.0);
    assert_eq!(at(500, 0), json!({"fader": -20.0, "mute": true}));
    assert_eq!(at(500, 1)["fader"], -8.0);
    for t in [210, 220, 450] {
        assert_eq!(held.added(vec![fader(t, 1, -1.0)]), None, "at {t}");
    }
    assert_eq!(held.added(Vec::new()), Some(Vec::new()));
}

/// A release of a channel gives back every control of it the version held.
#[test]
fn a_release_of_a_whole_gives_its_parts_back() {
    let mut v = Version::new("a", 48_000);
    v.add([
        VersionLine::Set {
            at: 10,
            set: json!({"channels": {"0": {"fader": -40.0, "mute": true}}}),
        },
        VersionLine::Release {
            at: 210,
            paths: vec![keys_of("channels.0")],
        },
    ]);
    let p = Player::new(base(), v.over(&base(), &recorded()));
    assert_eq!(
        p.at(205)["channels"][0],
        json!({"fader": -40.0, "mute": true})
    );
    assert_eq!(
        p.at(210)["channels"][0],
        json!({"fader": -2.0, "mute": false})
    );
    assert_eq!(p.at(300)["channels"][0]["fader"], json!(-3.0));
}

/// A ripple of an edit list moves the lines from its place on; one that closes a span
/// takes the lines in it to the cut, and nothing before 0; one of some controls only
/// moves their part of a line, a release by its paths.
#[test]
fn a_ripple_moves_the_lines_after_it() {
    let mut all = Version::new("a", 48_000);
    all.add([
        VersionLine::Set {
            at: 50,
            set: fader(0, 0, -1.0).set,
        },
        VersionLine::Set {
            at: 150,
            set: fader(0, 0, -2.0).set,
        },
        VersionLine::Set {
            at: 250,
            set: json!({"channels": {"0": {"fader": -3.0}, "1": {"fader": -4.0}}}),
        },
        VersionLine::Release {
            at: 300,
            paths: vec![keys_of("channels.0.fader"), keys_of("channels.1.fader")],
        },
    ]);
    let ats = |v: &Version| v.lines.iter().map(VersionLine::at).collect::<Vec<u64>>();
    // Every control: the 100 samples before 200 cut away, then opened again.
    let mut v = all.clone();
    assert!(v.rippled(200, -100, |_| true));
    assert_eq!(ats(&v), [50, 100, 150, 200]);
    assert!(v.rippled(100, 100, |_| true));
    assert_eq!(ats(&v), [50, 200, 250, 300]);
    assert!(!v.rippled(400, 50, |_| true), "nothing from there on");
    assert!(!v.rippled(100, 0, |_| true));
    // Not before 0.
    let mut v = all.clone();
    assert!(v.rippled(100, -500, |_| true));
    assert_eq!(ats(&v), [0, 0, 0, 0]);
    // Channel 1's controls only.
    let mut v = all.clone();
    assert!(v.rippled(200, 1000, |k| k.get(1).is_some_and(|n| n == "1")));
    assert_eq!(
        v.lines,
        [
            all.lines[0].clone(),
            all.lines[1].clone(),
            VersionLine::Set {
                at: 250,
                set: json!({"channels": {"0": {"fader": -3.0}}})
            },
            VersionLine::Release {
                at: 300,
                paths: vec![keys_of("channels.0.fader")]
            },
            VersionLine::Set {
                at: 1250,
                set: json!({"channels": {"1": {"fader": -4.0}}})
            },
            VersionLine::Release {
                at: 1300,
                paths: vec![keys_of("channels.1.fader")]
            },
        ]
    );
    assert!(
        !all.clone()
            .rippled(200, 1000, |k| k.first().is_some_and(|t| t == "main"))
    );
}

/// A ripple that closes a span says what it took to the cut (a line's part of the
/// controls it moves, one at the cut itself too); turned back with that, every line
/// is where it was, also one of other controls and one that came from the span's end.
/// Turned back without it, what it took waits where the span ends.
#[test]
fn a_ripple_turned_back_puts_what_it_took_back() {
    let mut all = Version::new("a", 48_000);
    all.add([
        VersionLine::Set {
            at: 50,
            set: fader(0, 0, -1.0).set,
        },
        VersionLine::Set {
            at: 100,
            set: json!({"channels": {"0": {"fader": -2.0}, "1": {"fader": -5.0}}}),
        },
        VersionLine::Set {
            at: 150,
            set: json!({"channels": {"0": {"fader": -3.0}, "1": {"fader": -6.0}}}),
        },
        VersionLine::Release {
            at: 170,
            paths: vec![keys_of("channels.0.fader")],
        },
        VersionLine::Set {
            at: 200,
            set: fader(0, 0, -4.0).set,
        },
        VersionLine::Set {
            at: 250,
            set: fader(0, 0, -7.0).set,
        },
    ]);
    let ch0 = |k: &[String]| k.get(1).is_some_and(|n| n == "0");
    // The first channel's controls: 100 to 200 cut away.
    let mut v = all.clone();
    let (moved, taken) = v.rippled_taking(200, -100, ch0);
    assert!(moved);
    assert_eq!(
        taken,
        [
            VersionLine::Set {
                at: 100,
                set: json!({"channels": {"0": {"fader": -2.0}}})
            },
            VersionLine::Set {
                at: 150,
                set: json!({"channels": {"0": {"fader": -3.0}}})
            },
            VersionLine::Release {
                at: 170,
                paths: vec![keys_of("channels.0.fader")]
            },
        ]
    );
    let ats = |v: &Version| v.lines.iter().map(VersionLine::at).collect::<Vec<u64>>();
    assert_eq!(ats(&v), [50, 100, 100, 100, 100, 150, 150]);
    // (As a file keeps them.)
    let taken: Vec<VersionLine> = taken
        .iter()
        .map(|l| VersionLine::of(&l.json()).unwrap())
        .collect();
    let mut back = v.clone();
    assert!(back.unrippled(100, 100, &taken, ch0));
    let want = Player::new(base(), all.over(&base(), &recorded()));
    let got = Player::new(base(), back.over(&base(), &recorded()));
    for t in [50, 99, 100, 149, 150, 169, 170, 199, 200, 249, 250, 400] {
        assert_eq!(got.at(t), want.at(t), "at {t}");
    }
    // (The lines at 100 and 150 split as the ripple split them: one sample each.)
    assert_eq!(ats(&back), [50, 100, 100, 150, 150, 170, 200, 250]);
    // Without it: what it took waits where the span ends.
    let mut plain = v.clone();
    assert!(plain.rippled(100, 100, ch0));
    assert_eq!(ats(&plain), [50, 100, 150, 200, 200, 200, 200, 250]);
}

#[test]
fn versions_are_listed_and_kept_with_a_backup() {
    let dir = idn_common::testing::TempDir::new("mix-versions");
    let mut v = Version::new("b", 48_000);
    v.save(dir.path()).unwrap();
    v.merge(&played(&[fader(5, 0, -1.0)], 0));
    v.save(dir.path()).unwrap();
    Version::new("a", 48_000).save(dir.path()).unwrap();
    std::fs::write(dir.path().join("mix.not a name.jsonl"), "").unwrap();
    assert_eq!(NamedFiles::Mix.names(dir.path()), ["a", "b"]);
    assert!(dir.path().join("mix.b.jsonl.bak").is_file());
    assert_eq!(Version::load(dir.path(), "b", 44_100).unwrap(), Some(v));
    assert_eq!(Version::load(dir.path(), "c", 44_100).unwrap(), None);
}

/// A recording's versions listed from both places with their store; one moved between
/// them whole, never over one of its name unless asked, the one replaced kept.
#[test]
fn versions_are_listed_and_moved_between_the_two_places() {
    let root = idn_common::testing::TempDir::new("mix-versions-stores");
    let rec = root.path().join("Sunday");
    let local = local_dir(&root.path().join("state").join(LOCAL_FOLDER), "Sunday");
    assert_eq!(local, root.path().join("state/versions/Sunday"));
    std::fs::create_dir_all(&rec).unwrap();
    let mut a = Version::new("a", 48_000);
    a.merge(&played(&[fader(5, 0, -1.0)], 0));
    a.save(&local).unwrap();
    Version::new("b", 48_000).save(&rec).unwrap();
    assert_eq!(
        NamedFiles::Mix.listing(&rec, Some(local.as_path())),
        [
            json!({"name": "a", "store": "local"}),
            json!({"name": "b", "store": "library"})
        ]
    );
    assert_eq!(
        NamedFiles::Mix.listing(&rec, None),
        [json!({"name": "b", "store": "library"})]
    );
    // To the recording, and back.
    NamedFiles::Mix.move_to("a", &local, &rec, false).unwrap();
    assert_eq!(NamedFiles::Mix.names(&local), Vec::<String>::new());
    assert_eq!(Version::load(&rec, "a", 0).unwrap(), Some(a.clone()));
    NamedFiles::Mix.move_to("a", &rec, &local, false).unwrap();
    assert_eq!(NamedFiles::Mix.names(&rec), ["b"]);
    assert_eq!(Version::load(&local, "a", 0).unwrap(), Some(a.clone()));
    // Not over another of its name, unless asked.
    Version::new("a", 48_000).save(&rec).unwrap();
    let e = NamedFiles::Mix
        .move_to("a", &local, &rec, false)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
    assert!(local.join("mix.a.jsonl").is_file());
    NamedFiles::Mix.move_to("a", &local, &rec, true).unwrap();
    assert_eq!(Version::load(&rec, "a", 0).unwrap(), Some(a));
    let kept = std::fs::read_to_string(rec.join("mix.a.jsonl.bak")).unwrap();
    assert_eq!(kept, Version::new("a", 48_000).text());
    assert!(!local.join("mix.a.jsonl").exists());
    // None there: nothing moved.
    let e = NamedFiles::Mix
        .move_to("c", &local, &rec, false)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
}

/// One stretch of `moves`, played to `until`.
fn played(moves: &[Move], until: u64) -> [Stretch; 1] {
    [Stretch {
        id: 0,
        until,
        moves: moves.to_vec(),
    }]
}

/// Channel 1's fader lines of a version: a value, or its release.
fn fader_lines(v: &Version) -> Vec<(u64, Option<f64>)> {
    let line = |l: &VersionLine| match l {
        VersionLine::Set { at, set } => (*at, set["channels"]["0"]["fader"].as_f64()),
        VersionLine::Release { at, .. } => (*at, None),
    };
    v.lines.iter().map(line).collect()
}

/// A touch located back, or forward: what the version has between the two stretches stays,
/// what was played goes, each stretch is released at its end; merged again, the same.
#[test]
fn what_lies_between_two_stretches_stays() {
    let stretch = |id, at, db, until| Stretch {
        id,
        until,
        moves: vec![fader(at, 0, db)],
    };
    let (late, early) = (
        stretch(1, 100_000, -30.0, 104_000),
        stretch(2, 20_000, -31.0, 23_000),
    );
    for hand in [[late.clone(), early.clone()], [early, late]] {
        let mut v = Version::new("a", 1000);
        for at in [10_000, 22_000, 60_000, 102_000, 110_000] {
            v.add([
                VersionLine::Set {
                    at,
                    set: fader(at, 0, -1.0).set,
                },
                VersionLine::Release {
                    at: at + 500,
                    paths: vec![["channels", "0", "fader"].map(str::to_owned).to_vec()],
                },
            ]);
        }
        let want = [
            (10_000, Some(-1.0)),
            (10_500, None),
            (20_000, Some(-31.0)),
            (23_001, None),
            (60_000, Some(-1.0)),
            (60_500, None),
            (100_000, Some(-30.0)),
            (104_001, None),
            (110_000, Some(-1.0)),
            (110_500, None),
        ];
        // (Saved with the first stretch alone, then with both, twice.)
        v.merge(&hand[..1]);
        for _ in 0..2 {
            v.merge(&hand);
            assert_eq!(fader_lines(&v), want);
        }
    }
}

/// A stretch played again over a part of one before: the last time counts there, and the
/// value held before goes on after it; merged again, the same.
#[test]
fn what_is_played_again_goes_by_the_last_time() {
    let hand = [
        Stretch {
            id: 1,
            until: 200,
            moves: vec![fader(100, 0, -10.0)],
        },
        Stretch {
            id: 2,
            until: 150,
            moves: vec![fader(120, 0, -20.0), fader(130, 0, -21.0)],
        },
    ];
    let mut v = Version::new("a", 1000);
    v.merge(&hand[..1]);
    for _ in 0..2 {
        v.merge(&hand);
        assert_eq!(
            fader_lines(&v),
            [
                (100, Some(-10.0)),
                (120, Some(-20.0)),
                (130, Some(-21.0)),
                (151, Some(-10.0)),
                (201, None),
            ]
        );
    }
}
