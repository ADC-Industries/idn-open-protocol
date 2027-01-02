use super::*;

/// Manual parking (the default): channels are placed once, then stay; automatic parking
/// hands them back to routing.
#[test]
fn channels_park_by_hand_unless_set_to_automatic() {
    let c = Console::start(ConsoleConfig {
        name: "Park test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let shown = |c: &Console| {
        c.settings()
            .channels
            .iter()
            .map(|ch| ch.shown)
            .collect::<Vec<_>>()
    };
    let wait = |c: &Console, want: Vec<Option<bool>>| {
        let end = Instant::now() + Duration::from_secs(3);
        while shown(c) != want && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(shown(c), want);
    };
    // No Node: every input counts as routed, so all four go on the desk.
    wait(&c, vec![Some(true); 4]);
    c.channel(2, &json!({"shown": false})).unwrap();
    c.desk(&json!({"auto_park": true})).unwrap();
    assert_eq!(shown(&c), vec![None; 4], "automatic: routing decides");
    c.desk(&json!({"auto_park": false})).unwrap();
    wait(&c, vec![Some(true); 4]);
}

/// In-process audio feed: desk inputs are 1-based and bounds-checked, and the same name
/// is the same source.
#[test]
fn feed_puts_audio_on_the_desk_inputs() {
    let c = Console::start(ConsoleConfig {
        name: "Feed test".into(),
        channels: 4,
        inputs: 8,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let block = vec![vec![0.2f32; 96], vec![0.2f32; 96]];
    // Desk inputs are 1-based.
    assert!(c.feed("prog", 0, 48_000, &block).is_err());
    // Beyond the desk's inputs is refused (8 inputs; from 8, two channels reach 9).
    assert!(c.feed("prog", 8, 48_000, &block).is_err());
    // A feed from input 3 is heard on channels 3 and 4 (each on its own input), not on 1
    // and 2; the same name is the same source (neither was checked).
    let tone: Vec<f32> = (0..480).map(|k| 0.3 * (k as f32 * 0.13).sin()).collect();
    let peak_in = |ch: usize| c.meters()["ch"][ch][0].as_f64().unwrap();
    let heard = || peak_in(2) > -20.0 && peak_in(3) > -20.0;
    let end = Instant::now() + Duration::from_secs(5);
    while !heard() && Instant::now() < end {
        c.feed("prog", 3, 48_000, &[tone.clone(), tone.clone()])
            .unwrap();
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(heard(), "{}", c.meters()["ch"]);
    assert!(
        peak_in(0) < -60.0 && peak_in(1) < -60.0,
        "{}",
        c.meters()["ch"]
    );
    assert_eq!(c.shared.feeds.lock_ok().len(), 1, "one source for the name");
    // Its map to desk inputs is kept between blocks, and follows a feed moved to others.
    let map = || c.shared.feeds.lock_ok()["prog"].1.to_vec();
    assert_eq!(map(), [(0usize, 2u16), (1, 3)]);
    c.feed("prog", 1, 48_000, std::slice::from_ref(&tone))
        .unwrap();
    assert_eq!(map(), [(0usize, 0u16)]);
    c.feed("prog", 2, 48_000, std::slice::from_ref(&tone))
        .unwrap();
    assert_eq!(map(), [(0usize, 1u16)]);
    assert_eq!(c.shared.feeds.lock_ok().len(), 1);
    c.feed_stop("prog");
    assert!(c.shared.feeds.lock_ok().is_empty());
}

/// A host gives its feed room: before the first block or while it plays, no more than a
/// second, counting from the next block on. The state says which rule it is and what is waited
/// by it, a change is a new state version, and the rule goes with the feed.
#[test]
fn a_host_gives_its_feed_room() {
    let c = small("Feed room test");
    let fed = || {
        c.feed("prog", 1, 48_000, &[vec![0.1; 480]]).unwrap();
        let state = c.state();
        let lanes = state["lanes"].as_array().unwrap();
        let lane = lanes.iter().find(|l| l["feed"] == "prog").unwrap();
        (lane["room"].clone(), lane["net_ms"].as_f64().unwrap())
    };
    c.feed_room("prog", FeedRoom::Fixed(15));
    assert_eq!(fed(), (json!({"fixed_ms": 15}), 15.0));
    c.feed_room("prog", FeedRoom::AtLeast(40));
    assert_eq!(fed(), (json!({"at_least_ms": 40}), 40.0));
    c.feed_room("prog", FeedRoom::AtLeast(5_000));
    assert_eq!(fed(), (json!({"at_least_ms": 1000}), 1000.0));
    let v = c.version();
    c.feed_room("prog", FeedRoom::Desk);
    assert!(c.version() > v, "a new state version");
    let (room, net_ms) = fed();
    assert_eq!(room, json!("desk"));
    assert!(net_ms < 1000.0, "{net_ms} ms");
    c.feed_room("prog", FeedRoom::Fixed(15));
    c.feed_stop("prog");
    assert_eq!(fed().0, json!("desk"), "gone with the feed");
}

/// A recalled snapshot leaves parking as the desk has it, and doesn't count it as a
/// change.
#[test]
fn a_recalled_snapshot_keeps_parking() {
    let c = Console::start(ConsoleConfig {
        name: "Snapshot park test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.channel(2, &json!({"shown": false})).unwrap();
    c.snapshot_save("Manual").unwrap();
    c.desk(&json!({"auto_park": true})).unwrap();
    c.snapshot_recall("Manual").unwrap();
    let s = c.settings();
    assert!(s.auto_park);
    assert!(s.channels.iter().all(|ch| ch.shown.is_none()));
    assert_eq!(
        c.state()["snapshot"],
        json!({"name": "Manual", "changed": false})
    );
    c.channel(1, &json!({"fader": -5.0})).unwrap();
    assert_eq!(c.state()["snapshot"]["changed"], json!(true));
}

/// Audio follows video (§M.12): the mixer hears a switcher's tally messages (a stand-in
/// here) over a metadata-only connection; a channel following the input on air stays
/// up, the other goes off; cut, and they swap; the switcher gone, both come up.
#[test]
fn audio_follows_the_switchers_tally() {
    let p = Publisher::new(PublisherConfig {
        mdns: Some(false),
        link: Some(idn_open_protocol::link::LinkConfig::ephemeral()),
        ..Default::default()
    })
    .unwrap();
    let sw = Arc::new(Output::new(&p, OutputConfig::new("Fake switcher")).unwrap());
    let on = Arc::new(Mutex::new("Cam 1".to_owned()));
    let stop = Arc::new(AtomicBool::new(false));
    let sender = {
        let (sw, on, stop) = (sw.clone(), on.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let now = on.lock_ok().clone();
                let _ = sw.send_metadata(&format!(
                        "<idn_tally program=\"{now}\" preview=\"\" on_air=\"{now}\" inputs=\"Cam 1&#10;Cam 2\"/>"
                    ));
                std::thread::sleep(Duration::from_millis(100));
            }
        })
    };
    let c = Console::start(ConsoleConfig {
        name: "AFV test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.channel(1, &json!({"follows": "Cam 1"})).unwrap();
    c.channel(2, &json!({"follows": "Cam 2"})).unwrap();
    c.desk(
        &json!({"afv": {"on": true, "switcher": format!("127.0.0.1:{}", sw.port()), "fade": 50}}),
    )
    .unwrap();
    let auto = |c: &Console| {
        let m = c.meters();
        (
            m["auto"][0].as_f64().unwrap(),
            m["auto"][1].as_f64().unwrap(),
        )
    };
    let wait = |c: &Console, want: (f64, f64), what: &str| {
        let end = Instant::now() + Duration::from_secs(10);
        while auto(c) != want && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(auto(c), want, "{what}");
    };
    wait(&c, (0.0, -144.0), "Cam 1 on air");
    let st = c.state();
    assert_eq!(st["afv"]["connected"], true);
    assert_eq!(st["afv"]["inputs"], json!(["Cam 1", "Cam 2"]));
    *on.lock_ok() = "Cam 2".into();
    wait(&c, (-144.0, 0.0), "cut to Cam 2");
    // The switcher goes quiet: after 6 s both come back up.
    stop.store(true, Ordering::Relaxed);
    sender.join().unwrap();
    wait(&c, (0.0, 0.0), "switcher gone");
    assert_eq!(c.state()["afv"]["connected"], false);
    assert_eq!(
        parse_tally("<idn_tally program=\"A &amp; B\" on_air=\"A &amp; B&#10;C\" inputs=\"\"/>"),
        Some(("A & B".into(), vec!["A & B".into(), "C".into()], vec![]))
    );
    assert!(parse_tally("<ntk_ptz_zoom zoom=\"1\"/>").is_none());
}

/// Multitrack recording and virtual soundcheck (§M.13): two channels recorded from
/// their inputs; the inputs gone, the recording played in their place shows on the
/// channels again; a channel kept live stays silent; back to live.
#[test]
fn record_then_soundcheck() {
    let root = idn_common::testing::TempDir::new("mixer-rec");
    let c = Arc::new(
        Console::start(ConsoleConfig {
            name: "Record test".into(),
            channels: 4,
            inputs: 4,
            mdns: Some(false),
            recordings: Some(root.path().to_owned()),
            ..Default::default()
        })
        .unwrap(),
    );
    c.channel(1, &json!({"name": "Pastor"})).unwrap();
    let tone: Vec<f32> = (0..480).map(|k| 0.3 * (k as f32 * 0.13).sin()).collect();
    let feeding = Arc::new(AtomicBool::new(true));
    let feeder = {
        let (con, on) = (c.clone(), feeding.clone());
        std::thread::spawn(move || {
            while on.load(Ordering::Relaxed) {
                let _ = con.feed("test", 1, 48_000, &[tone.clone(), tone.clone()]);
                std::thread::sleep(Duration::from_millis(10));
            }
            con.feed_stop("test");
        })
    };
    let peak_in = |c: &Console, ch: usize| c.meters()["ch"][ch][0].as_f64().unwrap();
    let wait = |c: &Console, what: &str, f: &dyn Fn(&Console) -> bool| {
        let end = Instant::now() + Duration::from_secs(15);
        while !f(c) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(f(c), "{what}: {}", c.meters()["ch"]);
    };
    wait(&c, "the feed on channels 1 and 2", &|c| {
        peak_in(c, 0) > -20.0 && peak_in(c, 1) > -20.0
    });
    let folder = c.record_start(Some(vec![1, 2]), Some("Test take")).unwrap();
    assert_eq!(folder, "Test take");
    assert!(c.record_start(None, None).is_err(), "one at a time");
    // (Twice what is asked of it below: on a loaded machine the first blocks reach the
    // recorder late.)
    std::thread::sleep(Duration::from_millis(1500));
    let st = c.record_stop().unwrap();
    assert!(st["seconds"].as_f64().unwrap() > 0.6, "{st}");
    assert!(root.join("Test take").join("01 Pastor.wav").exists());
    assert_eq!(c.recordings()[0]["name"], "Test take");
    feeding.store(false, Ordering::Relaxed);
    feeder.join().unwrap();
    wait(&c, "the inputs quiet", &|c| peak_in(c, 0) < -60.0);
    // The recording in their place.
    c.soundcheck(Some("Test take")).unwrap();
    c.soundcheck_transport(crate::record::Transport::Loop(true))
        .unwrap();
    c.soundcheck_transport(crate::record::Transport::Play)
        .unwrap();
    wait(&c, "played back", &|c| {
        peak_in(c, 0) > -20.0 && peak_in(c, 1) > -20.0
    });
    assert_eq!(c.state()["soundcheck"]["playing"], true);
    // Channel 2 kept live: its (quiet) input again.
    c.soundcheck_live(2, true).unwrap();
    wait(&c, "channel 2 live", &|c| {
        peak_in(c, 1) < -60.0 && peak_in(c, 0) > -20.0
    });
    assert_eq!(c.state()["soundcheck"]["live"][1], true);
    c.soundcheck(None).unwrap();
    wait(&c, "back to live", &|c| peak_in(c, 0) < -60.0);
    assert!(c.soundcheck(Some("../etc")).is_err());
}

/// Markers (§M.13): placed while recording (with who placed them; the desk locked too),
/// shown in the state's `record`; on the finished recording refused past its end, added,
/// changed and deleted, each an event; listed with the recording.
#[test]
fn markers_in_a_recording() {
    use crate::record::markers::MarkerFields;
    let root = idn_common::testing::TempDir::new("mixer-markers");
    let c = Console::start(ConsoleConfig {
        name: "Marker test".into(),
        channels: 2,
        inputs: 2,
        mdns: Some(false),
        recordings: Some(root.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    let folder = c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    c.lock(true);
    let booth = idn_web::Who::host("Booth");
    let a = c
        .command_answer_as(
            &booth,
            "record_marker",
            &json!({"name": "Song 1", "kind": "song", "data": {"item": 3}}),
        )
        .unwrap();
    let m = &a["marker"];
    assert_eq!(
        (m["id"].as_u64(), m["name"].as_str(), m["by"].as_str()),
        (Some(1), Some("Song 1"), Some("Booth"))
    );
    assert_eq!(m["data"], json!({"item": 3}));
    assert_eq!(c.state()["record"]["markers"][0]["kind"], "song");
    c.lock(false);
    let len = c.record_stop().unwrap()["seconds"].as_f64().unwrap();
    let e = c
        .marker_add(&folder, len + 1.0, MarkerFields::default(), None)
        .unwrap_err();
    assert!(e.contains("past the recording's end"), "{e}");
    let m2 = c
        .marker_add(&folder, 0.0, MarkerFields::default(), None)
        .unwrap();
    assert_eq!((m2.id, m2.name.as_str()), (2, "Marker 2"));
    c.command(
        "marker_set",
        &json!({"recording": folder, "id": 2, "name": "Start"}),
    )
    .unwrap();
    c.marker_delete(&folder, 1).unwrap();
    assert!(c.marker_delete(&folder, 1).is_err(), "gone");
    let listed = &c.recordings()[0];
    assert_eq!(listed["markers"].as_array().unwrap().len(), 1);
    assert_eq!(listed["markers"][0]["name"], "Start");
    assert_eq!(c.markers(&folder).unwrap()[0].name, "Start");
    let events: Vec<(String, u64)> = c
        .failure_events()
        .newest(20)
        .iter()
        .filter(|e| {
            e["event"]
                .as_str()
                .is_some_and(|n| n.starts_with("marker_"))
        })
        .map(|e| {
            assert_eq!(e["recording"], "Take");
            (
                e["event"].as_str().unwrap_or("").to_owned(),
                e["marker"]["id"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    let want = [
        ("marker_deleted", 1),
        ("marker_changed", 2),
        ("marker_added", 2),
        ("marker_added", 1),
    ]
    .map(|(n, id)| (n.to_owned(), id));
    assert_eq!(events, want, "newest first");
    assert!(
        c.marker_add("../x", 0.0, MarkerFields::default(), None)
            .is_err()
    );
}

/// Recall safes and scope (§M.15): a safe channel and a safe bus keep their settings
/// through a recall; a scoped recall touches only what it names.
#[test]
fn recall_safes_and_scope() {
    let c = Console::start(ConsoleConfig {
        name: "Safe test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.channel(1, &json!({"fader": -10.0})).unwrap();
    c.channel(2, &json!({"fader": -10.0})).unwrap();
    c.bus("main", &json!({"fader": -5.0})).unwrap();
    c.snapshot_save("Quiet").unwrap();
    c.channel(1, &json!({"fader": 0.0, "safe": true})).unwrap();
    c.channel(2, &json!({"fader": 0.0})).unwrap();
    c.bus("main", &json!({"fader": 0.0, "safe": true})).unwrap();
    c.snapshot_recall("Quiet").unwrap();
    let s = c.settings();
    assert_eq!(s.channels[0].fader, 0.0, "safe: kept");
    assert!(s.channels[0].safe, "the safe stays the desk's");
    assert_eq!(s.channels[1].fader, -10.0, "recalled");
    assert_eq!(s.main.fader, 0.0, "a safe bus: kept");
    // Scoped: channel 3 only.
    c.channel(1, &json!({"safe": false})).unwrap();
    c.channel(3, &json!({"fader": -20.0})).unwrap();
    c.channel(2, &json!({"fader": 3.0})).unwrap();
    c.snapshot_recall_scoped(
        "Quiet",
        &SnapshotRecallScope {
            channels: Some(vec![3]),
            buses: false,
            outputs: false,
            ..Default::default()
        },
    )
    .unwrap();
    let s = c.settings();
    assert_eq!(
        (
            s.channels[2].fader,
            s.channels[1].fader,
            s.channels[0].fader
        ),
        (0.0, 3.0, 0.0)
    );
}

#[test]
fn merge_patches_settings() {
    let c = Channel::default();
    let p = patched(
        &c,
        &json!({"fader": -6.0, "eq": [null, {"gain": 3.0}], "comp": {"on": true}}),
    )
    .unwrap();
    assert_eq!(p.fader, -6.0);
    assert_eq!(
        (p.eq[0].gain, p.eq[1].gain, p.eq[1].freq),
        (0.0, 3.0, c.eq[1].freq)
    );
    assert!(p.comp.on);
    assert_eq!(p.comp.ratio, c.comp.ratio, "the rest stays");
    assert!(patched(&c, &json!({"fader": "loud"})).is_err());
    // A setting it doesn't have, at any depth, was passed over.
    let e = patched(&c, &json!({"fadr": -6.0})).unwrap_err();
    assert_eq!(e, "no such setting \"fadr\"");
    let e = patched(&c, &json!({"eq": [null, {"gian": 3.0}]})).unwrap_err();
    assert_eq!(e, "no such setting \"eq.2.gian\"");
    // One left out of what is written, set to what it is already, is a setting.
    let bus = crate::desk::Bus::default();
    patched(
        &bus,
        &json!({"source_names": [], "sources": [{"level": -3.0}]}),
    )
    .unwrap();
    patched(&bus, &json!({"sources": [{"tap": null, "on": true}]})).unwrap();
}

/// Each refusal says of what kind it is: every one was a bad request.
#[test]
fn a_refusal_says_its_kind() {
    use idn_common::code::Code;
    use idn_web::engine::Engine as _;
    let c = small("Refusals");
    let who = idn_web::Who::host("test");
    for (cmd, body, status, code) in [
        (
            "snapshot_recall",
            json!({"name": "None"}),
            "404",
            Code::NotFound,
        ),
        (
            "preset_delete",
            json!({"name": "None"}),
            "404",
            Code::NotFound,
        ),
        ("soundcheck", json!({"name": "None"}), "404", Code::NotFound),
        (
            "endpoint_remove",
            json!({"id": "e9"}),
            "404",
            Code::NotFound,
        ),
        ("record_stop", json!({}), "409", Code::Conflict),
        ("player_play", json!({}), "409", Code::Conflict),
        (
            "channel",
            json!({"n": 1, "fadr": 0.0}),
            "400",
            Code::BadRequest,
        ),
        (
            "record_start",
            json!({"channels": [99]}),
            "400",
            Code::BadRequest,
        ),
        ("nothing", json!({}), "400", Code::BadRequest),
    ] {
        let e = c.run_for(&who, cmd, &body).unwrap_err();
        assert_eq!((&e.status[..3], e.code), (status, code), "{cmd}: {}", e.why);
    }
    // Locked, plugins aren't looked for either.
    c.lock(true);
    let e = c.run_for(&who, "plugins_scan", &json!({})).unwrap_err();
    assert_eq!(&e.status[..3], "423");
}

/// Another channel asked for while a channel's sound came in: both answered. As many others
/// as the analyzer has places for: refused, not answered with another's sound.
#[test]
fn a_spectrum_is_of_the_channel_asked_for() {
    let c = small("Analyzer");
    assert_eq!(c.spectrum(1).unwrap()["channel"], 1);
    let meanwhile = |others: std::ops::Range<usize>| {
        let shared = c.shared.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            for ch in others {
                shared.desk.lock_ok().set_analyze(Some(ch));
            }
        })
    };
    let t = meanwhile(4..5);
    assert_eq!(c.spectrum(2).unwrap()["channel"], 2);
    t.join().unwrap();
    let t = meanwhile(4..4 + crate::desk::ANALYZERS);
    assert_eq!(c.spectrum(3).unwrap_err(), state::ANALYZERS_FULL);
    t.join().unwrap();
}

/// The block size: asked for at the start, chosen in Setup for the
/// next start (saved with the desk), and refused when not 32, 64, 128 or 256.
#[test]
fn the_block_size_is_kept_with_the_desk() {
    let dir = idn_common::testing::TempDir::new("mixer-block");
    let cfg = |block: Option<usize>| ConsoleConfig {
        name: "Block test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        block,
        ..Default::default()
    };
    let c = Console::start(cfg(Some(64))).unwrap();
    assert_eq!(c.state()["block"], 64);
    assert_eq!(c.settings().block, 64);
    // Setup's choice: the settings now, the desk from its next start.
    c.desk(&json!({"block": 256})).unwrap();
    assert_eq!(
        (c.state()["block"].as_u64(), c.settings().block),
        (Some(64), 256)
    );
    assert!(c.desk(&json!({"block": 100})).is_err());
    assert!(c.desk(&json!({"block": 96})).is_err());
    drop(c);
    let c = Console::start(cfg(None)).unwrap();
    assert_eq!(c.state()["block"], 256, "the saved choice");
    drop(c);
}

fn small(name: &str) -> Console {
    Console::start(ConsoleConfig {
        name: name.into(),
        channels: 8,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap()
}

/// `hpf_on` / `lpf_on`: a filter switched on at its last frequency (80 Hz / 12 kHz before
/// any), off keeping it; `hpf` itself still means what it did (0: off).
#[test]
fn filters_switch_at_their_last_frequency() {
    let c = small("Filter test");
    let ch = |c: &Console| c.settings().channels[0].clone();
    assert_eq!((ch(&c).hpf, ch(&c).hpf_last), (0.0, 80.0));
    c.channel(1, &json!({"hpf_on": true, "lpf_on": true}))
        .unwrap();
    assert_eq!((ch(&c).hpf, ch(&c).lpf), (80.0, 12_000.0));
    c.channel(1, &json!({"hpf": 120.0})).unwrap();
    c.channel(1, &json!({"hpf_on": false})).unwrap();
    assert_eq!((ch(&c).hpf, ch(&c).hpf_last), (0.0, 120.0));
    // On again: where it was; already on, it stays where it is.
    c.channel(1, &json!({"hpf_on": true})).unwrap();
    assert_eq!(ch(&c).hpf, 120.0);
    c.channel(1, &json!({"hpf_on": true, "hpf": 200.0}))
        .unwrap();
    assert_eq!(ch(&c).hpf, 200.0);
    c.channel(1, &json!({"hpf": 0.0})).unwrap();
    assert_eq!((ch(&c).hpf, ch(&c).hpf_last), (0.0, 200.0));
    assert!(c.channel(1, &json!({"hpf_on": "yes"})).is_err());
    // Off with a frequency: the one it comes back on at.
    c.channel(1, &json!({"hpf_on": false, "hpf": 120.0}))
        .unwrap();
    assert_eq!((ch(&c).hpf, ch(&c).hpf_last), (0.0, 120.0));
    // On with 0: at its last; already on, it stays on where it is.
    c.channel(1, &json!({"hpf_on": true, "hpf": 0.0})).unwrap();
    assert_eq!(ch(&c).hpf, 120.0);
    c.channel(1, &json!({"hpf_on": true, "hpf": 0.0})).unwrap();
    assert_eq!(ch(&c).hpf, 120.0);
    // Not a number: refused, nothing changed.
    assert!(
        c.channel(1, &json!({"hpf_on": true, "hpf": "low"}))
            .is_err()
    );
    assert!(c.channel(1, &json!({"lpf_on": false, "lpf": "x"})).is_err());
    assert_eq!(ch(&c).hpf, 120.0);
    c.channel(1, &json!({"lpf_on": false, "lpf": 9000.0}))
        .unwrap();
    c.channel(1, &json!({"lpf_on": true})).unwrap();
    assert_eq!(ch(&c).lpf, 9000.0);
    // The state shows the frequency kept.
    assert_eq!(c.state()["settings"]["channels"][0]["hpf_last"], 120.0);
}

/// A linked pair's second channel: its name and inputs are its own; the rest of a patch
/// to it goes to the pair's first, whose settings the DSP plays the pair with (writes
/// to the second were ignored by the sound).
#[test]
fn a_linked_pairs_second_channel_patches_its_first() {
    let c = small("Pair test");
    c.channel(3, &json!({"link": true})).unwrap();
    c.channel(4, &json!({"name": "Keys R", "source": 6, "fader": -10.0, "eq": [{"gain": 3.0}], "hpf_on": true}))
        .unwrap();
    let s = c.settings();
    let (first, second) = (&s.channels[2], &s.channels[3]);
    assert_eq!((second.name.as_str(), second.source), ("Keys R", Some(6)));
    assert_eq!((first.name.as_str(), first.source), ("Ch 3", None));
    assert_eq!(
        (first.fader, first.eq[0].gain, first.hpf),
        (-10.0, 3.0, 80.0)
    );
    // The second is given the pair's settings (what every reader of it sees).
    assert_eq!(
        (second.fader, second.eq[0].gain, second.hpf, second.link),
        (-10.0, 3.0, 80.0, true)
    );
    // An input patched to the second puts the pair on the desk.
    assert_eq!((first.shown, second.shown), (Some(true), Some(true)));
    // The pair's mute from a user key on either side turns over, and back.
    c.button(1, &json!({"action": "mute:4"})).unwrap();
    c.press(1).unwrap();
    assert!(c.settings().channels[2].mute);
    c.press(1).unwrap();
    assert!(!c.settings().channels[2].mute);
    // Unlinked from the second: the pair's link is its first's; the second keeps the
    // pair's levels and processing (not what it had before the link), its name and input.
    c.channel(4, &json!({"link": false})).unwrap();
    let s = c.settings();
    assert!(!s.channels[2].link && !s.channels[3].link);
    assert_eq!(
        (
            s.channels[3].fader,
            s.channels[3].eq[0].gain,
            s.channels[3].hpf
        ),
        (-10.0, 3.0, 80.0)
    );
    assert_eq!(
        (s.channels[3].name.as_str(), s.channels[3].source),
        ("Keys R", Some(6))
    );
    // Unlinked, each side is its own.
    c.channel(4, &json!({"fader": -20.0})).unwrap();
    let s = c.settings();
    assert_eq!((s.channels[2].fader, s.channels[3].fader), (-10.0, -20.0));
    // Only an odd-numbered channel starts a pair.
    let e = c.channel(4, &json!({"link": true})).unwrap_err();
    assert!(e.contains("odd"), "{e}");
    assert!(!c.settings().channels[3].link);
}

/// What reads a linked pair's second reads the pair: a surface's
/// mute toggles and lights, recall safe set from either side, presets and copies, a
/// scoped recall naming the second.
#[test]
fn a_linked_pairs_second_reads_as_the_pair() {
    use crate::surface::{Action, Mcu};
    let c = small("Pair readers test");
    c.channel(1, &json!({"link": true, "mute": true, "fader": -6.0}))
        .unwrap();
    // The surface: strip 2's mute light on, and its button unmutes the pair.
    let mut m = Mcu::default();
    let out = m.outgoing(&c.settings());
    assert!(
        out.contains(&vec![0x90, 0x11, 0x7F]),
        "strip 2's mute light"
    );
    let a = m.incoming(&[0x90, 0x11, 0x7F], &c.settings());
    assert_eq!(a, Some(Action::Channel(2, json!({"mute": false}))));
    c.channel(2, &json!({"mute": false})).unwrap();
    assert!(!c.settings().channels[0].mute);
    // Recall safe from the second: both sides safe; a recall leaves the pair.
    c.snapshot_save("Before").unwrap();
    c.channel(2, &json!({"safe": true, "fader": -20.0}))
        .unwrap();
    let s = c.settings();
    assert!(s.channels[0].safe && s.channels[1].safe);
    c.snapshot_recall("Before").unwrap();
    let s = c.settings();
    assert_eq!((s.channels[0].fader, s.channels[1].fader), (-20.0, -20.0));
    assert_eq!(c.state()["snapshot"]["changed"], json!(true));
    // Not safe (from the first), a recall scoped to the second recalls the pair.
    c.channel(1, &json!({"safe": false})).unwrap();
    c.snapshot_recall_scoped(
        "Before",
        &SnapshotRecallScope {
            channels: Some(vec![2]),
            buses: false,
            outputs: false,
            ..Default::default()
        },
    )
    .unwrap();
    let s = c.settings();
    assert_eq!((s.channels[0].fader, s.channels[1].fader), (-6.0, -6.0));
    // A preset loaded on, and a copy to, the second go on the pair.
    c.channel(5, &json!({"hpf": 150.0, "comp": {"on": true}}))
        .unwrap();
    c.preset_save("Bright", 5).unwrap();
    c.preset_load("Bright", 2).unwrap();
    let s = c.settings();
    assert_eq!((s.channels[0].hpf, s.channels[1].hpf), (150.0, 150.0));
    c.channel(6, &json!({"delay": 12.0})).unwrap();
    c.copy_channel(6, 2).unwrap();
    let s = c.settings();
    assert_eq!((s.channels[0].delay, s.channels[1].delay), (12.0, 12.0));
    // A DCA joined from the second: both sides members.
    c.channel(2, &json!({"dca": [true]})).unwrap();
    assert_eq!(
        c.state()["strips"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["kind"] == "dca" && x["index"] == 1)
            .unwrap()["members"],
        json!([1, 2])
    );
}

/// A snapshot saved before the filters' last frequencies (hpf_last, lpf_last) were kept
/// isn't "changed" right after its recall: snapshots are made what the
/// desk's settings are made on loading.
#[test]
fn an_older_snapshot_is_unchanged_after_its_recall() {
    let dir = idn_common::testing::TempDir::new("mixer-oldsnapshot");
    let mut old = serde_json::to_value(Settings::new(4)).unwrap();
    old["channels"][0]["hpf"] = json!(120.0);
    old["channels"][1]["lpf"] = json!(9000.0);
    for ch in old["channels"].as_array_mut().unwrap() {
        let o = ch.as_object_mut().unwrap();
        o.remove("hpf_last");
        o.remove("lpf_last");
    }
    std::fs::write(
        dir.join("snapshots.json"),
        json!({ "Old": old }).to_string(),
    )
    .unwrap();
    let c = Console::start(ConsoleConfig {
        name: "Old snapshot test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    c.snapshot_recall("Old").unwrap();
    assert_eq!(c.settings().channels[0].hpf_last, 120.0);
    assert_eq!(
        c.state()["snapshot"],
        json!({"name": "Old", "changed": false})
    );
    drop(c);
}

/// A desk whose state folder another program's desk holds is refused, and starts once that
/// one has ended.
#[test]
fn a_state_folder_held_by_another_program_is_refused() {
    let dir = idn_common::testing::TempDir::new("mixer-state-held");
    let start = || {
        Console::start(ConsoleConfig {
            name: "State held test".into(),
            channels: 2,
            mdns: Some(false),
            state_dir: Some(dir.path().to_owned()),
            ..Default::default()
        })
    };
    let other = std::fs::File::create(dir.join(super::STATE_LOCK)).unwrap();
    other.try_lock().unwrap();
    let e = start().err().expect("refused");
    assert_eq!(idn_common::code::code_of(&e), idn_common::code::Code::InUse);
    assert!(e.to_string().contains("another program's desk"), "{e}");
    drop(other);
    let c = start().unwrap();
    // (Its own second one is refused as before.)
    assert!(start().is_err());
    drop(c);
    drop(start().unwrap());
}

/// The desk's saved states are snapshots (§M.4): the scene command names are refused,
/// no aliases.
#[test]
fn scene_commands_are_refused() {
    let c = small("Scene names test");
    for cmd in ["scene_save", "scene_recall", "scene_delete"] {
        assert!(c.command(cmd, &json!({"name": "Sermon"})).is_err(), "{cmd}");
    }
}

/// A damaged saved file of the desk's (its channel count for the next start, the
/// snapshots' order) is set aside as `NAME.bad-SECS-PID-N`, not read as none and saved over.
#[test]
fn a_damaged_state_file_is_set_aside() {
    let dir = idn_common::testing::TempDir::new("mixer-damaged");
    std::fs::write(dir.join(SHAPE_FILE), "{\"channels\": 2").unwrap();
    std::fs::write(dir.join(SNAPSHOT_ORDER_FILE), "[\"A\"").unwrap();
    assert_eq!(super::saved_channel_count(&dir), None);
    let c = Console::start(ConsoleConfig {
        name: "Damaged state test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    drop(c);
    let aside = |file: &str| {
        std::fs::read_dir(dir.path()).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(&format!("{file}.bad-"))
        })
    };
    for file in [SHAPE_FILE, SNAPSHOT_ORDER_FILE] {
        assert!(aside(file), "{file} set aside");
    }
}

/// A damaged file of the desk itself, of its snapshots or its presets is set aside with
/// every byte in it; the desk starts without it, and saves beside it.
#[test]
fn damaged_main_files_are_set_aside_whole() {
    let dir = idn_common::testing::TempDir::new("mixer-damaged-main");
    let files = [DESK_FILE, SNAPSHOTS_FILE, PRESETS_FILE];
    for file in files {
        std::fs::write(dir.join(file), format!("{{\"{file}\": {{")).unwrap();
    }
    let c = Console::start(ConsoleConfig {
        name: "Damaged files test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(c.settings().channels.len(), 4);
    assert_eq!(c.state()["snapshots"], json!([]));
    c.snapshot_save("Sunday").unwrap();
    c.preset_save("Voice", 1).unwrap();
    let told = |c: &Console| -> Vec<Value> {
        let all = c.problems();
        let aside = all.iter().filter(|p| p["problem"] == "state_set_aside");
        aside.map(|p| p["file"].clone()).collect()
    };
    assert_eq!(told(&c), files.map(|f| json!(f)));
    drop(c);
    for file in files {
        let aside = idn_common::fsutil::set_aside_copies(&dir.join(file));
        assert_eq!(aside.len(), 1, "{file}: {aside:?}");
        let kept = std::fs::read_to_string(&aside[0]).unwrap();
        assert_eq!(kept, format!("{{\"{file}\": {{"));
        let new = std::fs::read(dir.join(file)).unwrap();
        assert!(serde_json::from_slice::<Value>(&new).is_ok(), "{file}");
    }
}

/// One snapshot that can't be read leaves the others on the desk, and the file as it was
/// is kept beside the next save's.
#[test]
fn one_unreadable_snapshot_leaves_the_others() {
    let dir = idn_common::testing::TempDir::new("mixer-one-snapshot");
    let good = serde_json::to_value(Settings::new(4)).unwrap();
    let text = json!({"Good": good, "Newer": {"channels": "elsewhere"}}).to_string();
    std::fs::write(dir.join(SNAPSHOTS_FILE), &text).unwrap();
    let c = Console::start(ConsoleConfig {
        name: "One snapshot test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(c.state()["snapshots"], json!(["Good"]));
    c.snapshot_save("Evening").unwrap();
    drop(c);
    let saved = std::fs::read(dir.join(SNAPSHOTS_FILE)).unwrap();
    let saved: BTreeMap<String, Value> = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved.keys().collect::<Vec<_>>(), ["Evening", "Good"]);
    let kept = idn_common::fsutil::set_aside_copies(&dir.join(SNAPSHOTS_FILE))
        .iter()
        .any(|p| std::fs::read_to_string(p).is_ok_and(|t| t == text));
    assert!(kept, "the file as it was is kept");
}

/// Files of the desk's that can't be read (folders in their places) are not saved over, and
/// are problems. The lists are changed again once they can be read, beside what they hold;
/// the desk stays unsaved until it is tried again (here: not within the test).
#[test]
fn files_that_cant_be_read_are_not_saved_over() {
    let dir = idn_common::testing::TempDir::new("mixer-unread");
    let start = || {
        Console::start(ConsoleConfig {
            name: "Unread test".into(),
            channels: 4,
            mdns: Some(false),
            state_retry: (Duration::from_secs(3600), Duration::from_secs(3600)),
            state_dir: Some(dir.path().to_owned()),
            ..Default::default()
        })
        .unwrap()
    };
    let c = start();
    c.snapshot_save("Sunday").unwrap();
    c.preset_save("Voice", 1).unwrap();
    save_desk(&c.shared, &mut SavedDesk::default());
    drop(c);
    let files = [DESK_FILE, SNAPSHOTS_FILE, PRESETS_FILE];
    let kept = |file: &str| dir.join(format!("{file}.kept"));
    for file in files {
        std::fs::rename(dir.join(file), kept(file)).unwrap();
        std::fs::create_dir(dir.join(file)).unwrap();
    }
    let c = start();
    let refused = |cmd: &str, body: Value| {
        let who = idn_web::Who::host("test");
        let e = idn_web::engine::Engine::run_for(&c, &who, cmd, &body).unwrap_err();
        assert_eq!(e.code, idn_common::code::Code::Busy, "{cmd}: {}", e.why);
    };
    refused("snapshot_save", json!({"name": "Evening"}));
    refused("preset_delete", json!({"name": "Voice"}));
    save_desk(&c.shared, &mut SavedDesk::default());
    let problems = c.problems();
    for file in files {
        assert!(dir.join(file).is_dir(), "{file}");
        let told = problems.iter().find(|p| p["file"] == file);
        let text = told.and_then(|p| p["text"].as_str()).unwrap_or_default();
        let unread = format!("{file} couldn't be read, so it isn't written: ");
        assert!(text.starts_with(&unread), "{file}: {text}");
    }

    let desk = std::fs::read(kept(DESK_FILE)).unwrap();
    for file in files {
        std::fs::remove_dir(dir.join(file)).unwrap();
        std::fs::rename(kept(file), dir.join(file)).unwrap();
    }
    c.snapshot_save("Evening").unwrap();
    c.preset_load("Voice", 2).unwrap();
    let saved = std::fs::read(dir.join(SNAPSHOTS_FILE)).unwrap();
    let saved: BTreeMap<String, Value> = serde_json::from_slice(&saved).unwrap();
    assert_eq!(saved.keys().collect::<Vec<_>>(), ["Evening", "Sunday"]);
    drop(c);
    assert_eq!(std::fs::read(dir.join(DESK_FILE)).unwrap(), desk);
}

/// A snapshot or preset whose file can't be written is refused and not listed (it looked
/// saved, and was gone after a restart); one deleted stays while its file has it.
#[test]
fn a_snapshot_that_cant_be_written_is_not_saved() {
    let dir = idn_common::testing::TempDir::new("mixer-unwritten");
    let c = Console::start(ConsoleConfig {
        name: "Unwritten test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert!(c.snapshot_save("Sunday").unwrap().is_empty());
    assert!(c.preset_save("Voice", 1).unwrap().is_empty());
    // (A folder in the file's place: nothing can be written over it.)
    for file in [SNAPSHOTS_FILE, PRESETS_FILE] {
        std::fs::remove_file(dir.join(file)).unwrap();
        std::fs::create_dir_all(dir.join(file).join("in the way")).unwrap();
    }
    let e = c.snapshot_save("Evening").unwrap_err();
    assert!(e.starts_with("not saved: snapshots.json"), "{e}");
    assert!(c.preset_save("Choir", 1).is_err());
    assert!(c.snapshot_delete("Sunday").is_err());
    assert!(c.preset_delete("Voice").is_err());
    let names = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let s = c.state();
    assert_eq!(names(&s["snapshots"]), [json!("Sunday")]);
    assert_eq!(s["snapshot"]["name"], "Sunday");
    let kept: Vec<String> = c.shared.presets.lock_ok().keys().cloned().collect();
    assert_eq!(kept, ["Voice"]);
    for file in [SNAPSHOTS_FILE, PRESETS_FILE] {
        std::fs::remove_dir_all(dir.join(file)).unwrap();
    }
    c.snapshot_save("Evening").unwrap();
    assert_eq!(names(&c.state()["snapshots"]).len(), 2);
}

/// `channels`: one patch on several channels, all or nothing (a panel's "clear page").
#[test]
fn channels_patches_several_at_once() {
    let c = small("Bulk test");
    let clear = json!({"main": false, "sends": [{"on": true}, {"on": true}], "groups": [true]});
    c.command("channels", &json!({"n": [1, 2, 5], "main": false, "sends": [{"on": true}, {"on": true}], "groups": [true]}))
        .unwrap();
    let s = c.settings();
    for i in [0, 1, 4] {
        let ch = &s.channels[i];
        assert!(
            !ch.main && ch.sends[0].on && ch.sends[1].on && ch.groups[0],
            "{i}"
        );
    }
    assert!(s.channels[2].main && !s.channels[2].sends[0].on);
    // One channel out of range: nothing changes.
    let mut p = clear.clone();
    p["n"] = json!([3, 99]);
    assert!(c.command("channels", &p).is_err());
    assert!(c.settings().channels[2].main);
    assert!(
        c.command("channels", &json!({"n": [], "mute": true}))
            .is_err()
    );
    assert!(
        c.command("channels", &json!({"n": 3, "mute": true}))
            .is_err()
    );
    // Typed.
    c.run(crate::Command::Channels {
        n: vec![7, 8],
        patch: json!({"mute": true}).as_object().unwrap().clone(),
    })
    .unwrap();
    let s = c.settings();
    assert!(s.channels[6].mute && s.channels[7].mute && !s.channels[5].mute);
}

/// Named output endpoints: each its own IDN output, in the state with
/// its source name; renamed, given other outputs, removed; bad ones refused.
#[test]
fn output_endpoints_are_their_own_outputs() {
    let c = Console::start(ConsoleConfig {
        name: "Endpoint test".into(),
        channels: 4,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    let id = c
        .endpoint_add(&json!({"name": "PA", "outputs": [1, 2]}))
        .unwrap();
    assert_eq!(id, "e1");
    let st = c.state();
    let e = &st["endpoints"][0];
    assert_eq!(
        (e["id"].as_str(), e["name"].as_str()),
        (Some("e1"), Some("PA"))
    );
    assert!(
        e["source"].as_str().unwrap().contains("Endpoint test PA"),
        "{e}"
    );
    assert_eq!(e["channels"].as_array().unwrap().len(), 2);
    assert_eq!(st["settings"]["endpoints"][0]["outputs"], json!([1, 2]));
    // Who listens: the desk's own output and the endpoint's, none yet.
    assert_eq!(st["listeners"], json!({"desk": [], "e1": []}));
    let l = c.listeners();
    assert_eq!(l.len(), 2);
    assert_eq!((l[0].0.as_deref(), l[0].1.len()), (None, 0));
    assert_eq!((l[1].0.as_deref(), l[1].1.len()), (Some("e1"), 0));
    // Refused: the same name, no outputs, an output past the desk's.
    assert!(
        c.endpoint_add(&json!({"name": "PA", "outputs": [3]}))
            .is_err()
    );
    assert!(
        c.endpoint_add(&json!({"name": "Lobby", "outputs": []}))
            .is_err()
    );
    assert!(
        c.endpoint_add(&json!({"name": "Lobby", "outputs": [999]}))
            .is_err()
    );
    // Renamed and given other outputs: its output made again under the new name.
    c.endpoint(&json!({"id": "e1", "name": "Main PA", "outputs": [3, 4, 5]}))
        .unwrap();
    let e = c.state()["endpoints"][0].clone();
    assert!(e["source"].as_str().unwrap().contains("Main PA"), "{e}");
    assert_eq!(e["channels"].as_array().unwrap().len(), 3);
    // The typed command answers the id as the API does.
    let who = idn_web::Who::host("test");
    let a = c
        .command_answer_as(
            &who,
            "endpoint_add",
            &json!({"name": "Lobby", "outputs": [6]}),
        )
        .unwrap();
    assert_eq!(a["id"], "e2");
    c.endpoint_remove(&json!({"id": "e1"})).unwrap();
    let st = c.state();
    assert_eq!(st["endpoints"].as_array().unwrap().len(), 1);
    assert!(c.endpoint_remove(&json!({"id": "e1"})).is_err());
}

/// An endpoint can't take the IEM flow's name (both would be published as `<desk> IEM`),
/// nor another endpoint's in other case: names on the network compare without case (bug
/// run 2026-12).
#[test]
fn endpoint_names_clash_without_case_and_with_the_iem_flow() {
    let c = small("endpoint names");
    for iem in ["IEM", "iem", " Iem "] {
        let e = c
            .endpoint_add(&json!({"name": iem, "outputs": [1, 2]}))
            .unwrap_err();
        assert!(e.contains("IEM flow"), "{e}");
    }
    c.endpoint_add(&json!({"name": "PA", "outputs": [1, 2]}))
        .unwrap();
    assert!(
        c.endpoint_add(&json!({"name": "pa", "outputs": [3]}))
            .is_err()
    );
    let id = c
        .endpoint_add(&json!({"name": "Lobby", "outputs": [3]}))
        .unwrap();
    assert!(c.endpoint(&json!({"id": id, "name": "pA"})).is_err());
    assert!(c.endpoint(&json!({"id": id, "name": "iem"})).is_err());
    // Its own name in other case: fine.
    c.endpoint(&json!({"id": id, "name": "LOBBY"})).unwrap();
    assert_eq!(c.settings().endpoints.len(), 2);
}

/// The state says what leads the desk's blocks and which clock is known from the Node, and
/// nothing else of a clock: none is chosen.
/// The settings there were for that are refused by name, and change nothing.
#[test]
fn no_clock_is_chosen() {
    let c = small("Clock test");
    let clock = c.state()["clock"].clone();
    assert!(clock["source"].is_string(), "{clock}");
    assert!(clock["in_use"].is_string(), "{clock}");
    let keys = ["source", "in_use", "held_s"];
    let known = |key: &String| keys.contains(&key.as_str());
    assert!(clock.as_object().unwrap().keys().all(known), "{clock}");
    let before = c.settings();
    for key in ["clock", "clock_device"] {
        assert_eq!(
            c.command("desk", &json!({key: "own", "behind_ms": 9.0})),
            Err(format!("desk: no such field \"{key}\""))
        );
    }
    assert_eq!(c.settings(), before);
}

/// `channel_reset` (§M.28): the channel as on a fresh desk, its name, colour and input kept.
#[test]
fn a_channel_resets_keeping_what_it_is() {
    let c = small("reset");
    c.command(
        "channel",
        &serde_json::json!({"n": 3, "name": "Kick", "color": "#ff0000", "source": 5,
            "fader": -10.0, "gate": {"on": true, "mode": "ducker", "key": 1},
            "comp": {"on": true, "mix": 40.0}}),
    )
    .unwrap();
    c.command("channel_reset", &serde_json::json!({"n": 3}))
        .unwrap();
    let s = c.settings();
    let ch = &s.channels[2];
    assert_eq!(
        (ch.name.as_str(), ch.color.as_str(), ch.source),
        ("Kick", "#ff0000", Some(5))
    );
    assert!(!ch.gate.on && ch.gate.key == 0 && !ch.comp.on && ch.comp.mix == 100.0);
    assert_eq!(ch.fader, s.channels[3].fader, "its fader as a fresh one's");
    // DCA and mute-group colours: kept when #rrggbb, dropped otherwise.
    c.command("dca", &serde_json::json!({"dca": 2, "color": "#00ff00"}))
        .unwrap();
    c.command(
        "mute_group",
        &serde_json::json!({"group": 1, "color": "green"}),
    )
    .unwrap();
    let s = c.settings();
    assert_eq!(s.dca[1].color, "#00ff00");
    assert_eq!(s.mute_groups[0].color, "");
}

/// Recall parts, fade and order (§M.28): only the levels taken, the rest as the desk
/// has it; a fade out of range refused; the snapshots listed in the order set.
#[test]
fn recall_parts_fade_and_order() {
    let c = small("parts");
    let ch = |p: serde_json::Value| {
        let mut p = p;
        p["n"] = json!(1);
        c.command("channel", &p).unwrap();
    };
    ch(json!({"fader": -10.0, "gate": {"on": true}, "name": "Pastor"}));
    c.command("snapshot_save", &json!({"name": "A"})).unwrap();
    ch(json!({"fader": 0.0, "gate": {"on": false}, "name": "Band"}));
    c.command(
        "snapshot_recall",
        &json!({"name": "A", "scope": {"parts": ["levels"]}, "fade_s": 1.5}),
    )
    .unwrap();
    let s = c.settings();
    assert_eq!(s.channels[0].fader, -10.0, "the level taken");
    assert!(!s.channels[0].gate.on, "the processing left");
    assert_eq!(s.channels[0].name, "Band", "the name left");
    assert!(
        c.command("snapshot_recall", &json!({"name": "A", "fade_s": 20}))
            .is_err()
    );
    assert!(
        c.command(
            "snapshot_recall",
            &json!({"name": "A", "scope": {"parts": ["colour"]}})
        )
        .is_err()
    );
    for n in ["B", "C"] {
        c.command("snapshot_save", &json!({"name": n})).unwrap();
    }
    c.command("snapshot_order", &json!({"names": ["C", "nope", "A"]}))
        .unwrap();
    assert_eq!(c.state()["snapshots"], json!(["C", "A", "B"]));
}

/// `channel_count` and `restart` (§M.28): the count kept for the next start and shown
/// until then; a restart refused for a desk the IDN Node didn't start.
#[test]
fn the_channel_count_is_kept_for_the_next_start() {
    let dir = idn_common::testing::TempDir::new("mixer-count");
    let c = Console::start(ConsoleConfig {
        name: "Count test".into(),
        channels: 8,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    assert!(c.state()["channels_next"].is_null());
    c.command("channel_count", &json!({"n": 24})).unwrap();
    assert_eq!(c.state()["channels_next"], 24);
    assert!(c.command("channel_count", &json!({"n": 65})).is_err());
    assert_eq!(super::saved_channel_count(&dir), Some(24));
    // Not under the Node's supervisor here.
    let e = c.command("restart", &json!({})).unwrap_err();
    assert!(e.contains("IDN Node"), "{e}");
    assert_eq!(c.state()["restartable"], false);
    drop(c);
}

/// The calculated round trip in the state (§M.28.2): a block, output delays; no measurement
/// yet.
#[test]
fn the_state_adds_up_the_desks_delays() {
    let c = small("latency");
    c.command("desk", &json!({"output_delay": [0.0, 12.5]}))
        .unwrap();
    let l = c.state()["latency"].clone();
    // (The delay taken, and counted: neither was checked before.)
    assert_eq!(l["output_delay_ms"], 12.5, "{l}");
    assert!(l["block_ms"].as_f64().unwrap() > 0.0);
    // (Nothing is waited for while nothing comes in.)
    assert_eq!(l["input_ms"], 0.0);
    assert!(l["measured"].is_null());
    let total = l["total_ms"].as_f64().unwrap();
    let sum: f64 = [
        "input_ms",
        "block_ms",
        "plugins_ms",
        "denoise_ms",
        "output_delay_ms",
        "last_stage_ms",
    ]
    .iter()
    .map(|k| l[*k].as_f64().unwrap())
    .sum();
    assert!((total - sum).abs() < 0.02, "{l}");
}

/// The inputs' delay is the longest of the sources that are heard and of the wait for the
/// card; one that is away counts for nothing.
#[test]
fn the_inputs_delay_is_the_longest_that_is_heard() {
    let source = |delay_ms: f64, away: bool| idn_audio::timed_desk::NetState {
        source: String::new(),
        blocks: 1,
        delay_ms,
        needs_ms: delay_ms,
        net_ms: 0.0,
        net_learned_ms: 0.0,
        safety_ms: 0.0,
        room: FeedRoom::Desk,
        missing_samples: 0,
        rises: 0,
        slow_rises: 0,
        clock_off_ms: None,
        clock_looks_right: false,
        way_or_clock_ms: None,
        clock: "measured",
        late_least_ms: None,
        clock_left_out: 0,
        clock_beside: 0,
        learned_from_kept_ms: None,
        dead_moments: 0,
        longest_dead_ms: 0.0,
        away,
    };
    let ms = super::state::longest_input_ms;
    assert_eq!(ms(&[], 0), 0.0);
    assert_eq!(ms(&[], 1_500_000), 1.5);
    let sources = [source(4.254, false), source(7.0, false), source(90.0, true)];
    assert_eq!(ms(&sources, 1_500_000), 7.0);
    assert_eq!(ms(&sources[..1], 1_500_000), 4.25);
    assert_eq!(ms(&sources[2..], 1_500_000), 1.5);
}

/// The desk's clock in the state (§M.39): `samples_run` grows as it runs, in whole blocks;
/// `behind` carries the desk's `behind_ms` (0.5 to 50 ms, 5 by default), which a change
/// sets at once and a wrong value leaves as it was.
#[test]
fn the_state_says_the_desks_clock_and_how_it_fell_behind() {
    let c = small("Behind test");
    let block = c.state()["block"].as_u64().unwrap();
    let first = c.state()["samples_run"].as_u64().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let later = loop {
        std::thread::sleep(Duration::from_millis(100));
        let n = c.state()["samples_run"].as_u64().unwrap();
        if n > first || Instant::now() > end {
            break n;
        }
    };
    assert!(later > first, "the clock ran no frames");
    assert_eq!(later % block, 0);
    let b = c.state()["behind"].clone();
    assert_eq!(b["threshold_ms"].as_f64(), Some(5.0), "{b}");
    assert!(b["count"].as_u64().is_some() && b["total_ms"].as_f64().is_some());
    assert!(b["now"].as_bool().is_some(), "{b}");
    c.desk(&json!({"behind_ms": 2.5})).unwrap();
    assert_eq!(c.state()["behind"]["threshold_ms"].as_f64(), Some(2.5));
    for bad in [json!(0.1), json!(51), json!("5")] {
        let e = c.desk(&json!({"behind_ms": bad})).unwrap_err();
        assert!(e.starts_with("behind_ms:"), "{e}");
    }
    assert_eq!(c.settings().behind_ms, 2.5);
    // Null: unchanged, as the typed `desk` takes it.
    c.desk(&json!({"behind_ms": null})).unwrap();
    assert_eq!(c.settings().behind_ms, 2.5);
}

/// The state counts the clock's late wakes (`clock_held`), and how many a minute are a
/// problem is a setting: 0 to 600, 3 by default; a wrong value or null leaves it.
#[test]
fn how_often_the_clock_may_be_woken_late_is_a_setting() {
    let c = small("Held setting test");
    let h = c.state()["clock_held"].clone();
    assert!(h["count"].as_u64().is_some(), "{h}");
    assert!(h["worst_ms"].as_f64().is_some(), "{h}");
    assert!(
        c.state().get("clock_timer").is_some(),
        "how fine its wait is"
    );
    assert_eq!(c.settings().clock_held_max, 3);
    c.desk(&json!({"clock_held_max": 0})).unwrap();
    assert_eq!(c.settings().clock_held_max, 0);
    for bad in [json!(601), json!(-1), json!("5")] {
        let e = c.desk(&json!({"clock_held_max": bad})).unwrap_err();
        assert!(e.starts_with("clock_held_max:"), "{e}");
    }
    c.desk(&json!({"clock_held_max": null})).unwrap();
    assert_eq!(c.settings().clock_held_max, 0);
}

/// How long the clock started again and a source's missing sound stay problems are
/// settings, with their limits; a wrong value or null leaves them.
#[test]
fn how_long_past_faults_stay_is_a_setting() {
    let c = small("Fault times setting test");
    let now = |c: &Console| {
        let s = c.settings();
        (s.clock_restarted_keep_s, s.sound_missing_clear_s)
    };
    assert_eq!(now(&c), (600, 60));
    c.desk(&json!({"clock_restarted_keep_s": 10, "sound_missing_clear_s": 3600}))
        .unwrap();
    assert_eq!(now(&c), (10, 3600));
    for (key, bad) in [
        ("clock_restarted_keep_s", json!(9)),
        ("clock_restarted_keep_s", json!(86_401)),
        ("sound_missing_clear_s", json!(4)),
        ("sound_missing_clear_s", json!("60")),
    ] {
        let e = c.desk(&json!({key: bad})).unwrap_err();
        assert!(e.starts_with(key), "{e}");
    }
    c.desk(&json!({"clock_restarted_keep_s": null, "sound_missing_clear_s": null}))
        .unwrap();
    assert_eq!(now(&c), (10, 3600));
}

/// The most silence a recording has for one gap: 1 to 3600 s, 60 by default; a wrong value
/// or null leaves it as it was.
#[test]
fn the_longest_gap_of_a_recording_is_a_setting() {
    let c = small("Gap setting test");
    assert_eq!(c.settings().record_gap_max_s, 60);
    c.desk(&json!({"record_gap_max_s": 120})).unwrap();
    for bad in [json!(0), json!(3601), json!("5"), json!(1.5)] {
        let e = c.desk(&json!({"record_gap_max_s": bad})).unwrap_err();
        assert!(e.starts_with("record_gap_max_s:"), "{e}");
    }
    c.desk(&json!({"record_gap_max_s": null})).unwrap();
    assert_eq!(c.settings().record_gap_max_s, 120);
}

/// How much of a recording can wait for its disk, and when one that is behind is a problem
/// and when that is over: settings with their limits; a wrong value or null leaves them, and
/// the watch goes by them.
#[test]
fn a_recordings_slow_disk_has_settings() {
    let c = small("Slow disk setting test");
    let now = |c: &Console| {
        let s = c.settings();
        assert_eq!(s.record_buffer_mb, 512);
        (s.record_buffer_s, s.record_late_s, s.record_late_clear_s)
    };
    let watched = |c: &Console| {
        let l = problems::look(&c.shared);
        (l.record_late_s, l.record_late_clear)
    };
    assert_eq!(now(&c), (4, 2.0, 30));
    assert_eq!(watched(&c), (2.0, Duration::from_secs(30)));
    c.desk(&json!({"record_buffer_s": 10, "record_late_s": 4.5, "record_late_clear_s": 60}))
        .unwrap();
    assert_eq!(now(&c), (10, 4.5, 60));
    assert_eq!(watched(&c), (4.5, Duration::from_secs(60)));
    for (key, bad) in [
        ("record_buffer_s", json!(0)),
        ("record_buffer_s", json!(31)),
        ("record_buffer_s", json!(1.5)),
        ("record_buffer_mb", json!(15)),
        ("record_buffer_mb", json!(16_385)),
        ("record_buffer_mb", json!("512")),
        ("record_late_s", json!(0.4)),
        ("record_late_s", json!(31)),
        ("record_late_clear_s", json!(4)),
        ("record_late_clear_s", json!("60")),
    ] {
        let e = c.desk(&json!({key: bad})).unwrap_err();
        assert!(e.starts_with(&format!("{key}:")), "{e}");
    }
    c.desk(&json!({"record_buffer_s": null, "record_late_s": null, "record_late_clear_s": null}))
        .unwrap();
    assert_eq!(now(&c), (10, 4.5, 60));
}

/// Whether a strip plays without a plugin that can't be loaded: off by default, true or
/// false, kept with the desk when a snapshot from before is recalled.
#[test]
fn running_without_a_failed_plugin_is_a_setting() {
    let c = small("Without failed test");
    assert!(!c.settings().plugins_run_without_failed);
    c.command("snapshot_save", &json!({"name": "Before"}))
        .unwrap();
    c.desk(&json!({"plugins_run_without_failed": true}))
        .unwrap();
    let e = c
        .desk(&json!({"plugins_run_without_failed": "yes"}))
        .unwrap_err();
    assert!(e.starts_with("plugins_run_without_failed:"), "{e}");
    c.command("snapshot_recall", &json!({"name": "Before"}))
        .unwrap();
    assert!(c.settings().plugins_run_without_failed);
}

/// The share of a block one plugin may take before it is counted: 0.05 to 1, a half by
/// default; a wrong value or null leaves it as it was.
#[test]
fn the_share_a_plugin_may_take_is_a_setting() {
    let c = small("Over share test");
    assert_eq!(c.settings().plugins_over_share, 0.5);
    c.desk(&json!({"plugins_over_share": 0.25})).unwrap();
    for bad in [json!(0), json!(1.5), json!("half")] {
        let e = c.desk(&json!({"plugins_over_share": bad})).unwrap_err();
        assert!(e.starts_with("plugins_over_share:"), "{e}");
    }
    c.desk(&json!({"plugins_over_share": null})).unwrap();
    assert_eq!(c.settings().plugins_over_share, 0.25);
    // Without plugins the state lists no strip, and there is no share to show.
    let st = c.state();
    assert_eq!(st["plugins"]["strips"], json!([]));
    assert!(st["plugins"]["block_us"].is_null() && st["plugins_load_pct"].is_null());
}

/// Whether silent strips' plugins sleep, and after how long (10 s by default, 1 to 3600 s),
/// kept with the desk when a snapshot from before is recalled.
#[test]
fn plugins_sleeping_is_a_setting() {
    let c = small("Plugins sleep test");
    let now = || {
        (
            c.settings().plugins_sleep,
            c.settings().plugins_sleep_after_s,
        )
    };
    assert_eq!(now(), (true, 10.0));
    c.command("snapshot_save", &json!({"name": "Before"}))
        .unwrap();
    c.desk(&json!({"plugins_sleep": false, "plugins_sleep_after_s": 30}))
        .unwrap();
    for bad in [json!(0.5), json!(4000), json!("10")] {
        let e = c.desk(&json!({"plugins_sleep_after_s": bad})).unwrap_err();
        assert!(e.starts_with("plugins_sleep_after_s:"), "{e}");
    }
    assert!(c.desk(&json!({"plugins_sleep": 1})).is_err());
    c.command("snapshot_recall", &json!({"name": "Before"}))
        .unwrap();
    assert_eq!(now(), (false, 30.0));
}

/// A recall's fade is set in its own change's turn: one waiting for its turn has set none
/// yet, for another change to take (one recall got the other's fade).
#[test]
fn a_recalls_fade_waits_for_its_turn() {
    let c = Arc::new(small("fade turn"));
    c.command("snapshot_save", &json!({"name": "A"})).unwrap();
    let turn = c.shared.editing.alone();
    let recall = {
        let c = c.clone();
        std::thread::spawn(move || {
            c.command("snapshot_recall", &json!({"name": "A", "fade_s": 10}))
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(c.shared.desk.lock_ok().fade_pending(), None);
    drop(turn);
    recall.join().unwrap().unwrap();
    assert_eq!(
        c.shared.desk.lock_ok().fade_pending(),
        None,
        "taken by its own change"
    );
}

/// `output` with a source refused changes nothing: its delay isn't set either (
/// the delay stayed, with an error).
#[test]
fn a_refused_output_changes_nothing() {
    let c = small("output");
    for source in [json!("bogus:1"), json!(null)] {
        let body = json!({"out": 3, "delay": 120, "source": source});
        assert!(c.command("output", &body).is_err(), "{body}");
        assert_eq!(c.settings().output_delay[2], 0.0, "{body}");
    }
    c.command(
        "output",
        &json!({"out": 3, "delay": 120, "source": "bus:0"}),
    )
    .unwrap();
    assert_eq!(c.settings().output_delay[2], 120.0);
    assert_eq!(c.settings().outputs[2], "bus:0");
    // A source that names nothing on the desk is refused, the patch as it was.
    for bad in [
        "bus:9999", "pre:0", "post:999", "in:0", "in:9999", "bus:x", "aux:1",
    ] {
        let e = c.command("output", &json!({"out": 3, "source": bad}));
        assert!(e.is_err(), "{bad}");
        assert_eq!(c.settings().outputs[2], "bus:0", "{bad}");
    }
}

/// The typed state (refactor 4): the state a desk gives has exactly the keys its schema
/// declares (none undeclared, none missing).
#[test]
fn the_state_has_its_schemas_keys() {
    let c = small("schema");
    let st = c.state();
    let have: std::collections::BTreeSet<String> =
        st.as_object().unwrap().keys().cloned().collect();
    let schema = super::state::state_schema();
    let declared: std::collections::BTreeSet<String> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(have, declared);
}

/// Identify (idn-extensions.md §E.29, §M.30): the commands' checks say why in words, and
/// they work while the desk is locked (they change nothing on it), but not with the tone;
/// the tone to receivers only to one named receiver.
#[test]
fn identify_commands_say_why_not() {
    let c = small("Identify test");
    let err = |cmd: &str, v: Value| c.command(cmd, &v).unwrap_err();
    // No IDN Node in a test: nothing routed feeds an input.
    let e = err("identify_input", json!({"input": 3}));
    assert!(e.contains("IDN Node"), "{e}");
    assert!(err("identify_input", json!({"input": 0})).starts_with("input:"));
    assert!(err("identify_input", json!({"input": 1, "seconds": 0})).starts_with("seconds:"));
    assert!(err("identify_input", json!({"input": 1, "seconds": 61})).starts_with("seconds:"));
    // Missing or not a number: in plain words, not the typed parser's.
    for v in [json!({}), json!({"input": "one"}), json!({"input": -1})] {
        assert_eq!(err("identify_input", v), "input: the desk input, from 1");
    }
    // `desk` (the state's `listeners` key for it) and "" are the desk's own output.
    for output in ["desk", ""] {
        assert_eq!(
            err("identify_receiver", json!({"output": output})),
            "nothing is receiving that output",
            "{output:?}"
        );
    }
    // A wrong `seconds` or `tone` refused in plain words, not taken as the default.
    for (cmd, v) in [
        ("identify_input", json!({"input": 1, "seconds": "ten"})),
        ("identify_input", json!({"input": 1, "seconds": 2.5})),
        ("identify_input", json!({"input": 1, "seconds": -1})),
        ("identify_receiver", json!({"seconds": 5_000_000_000u64})),
    ] {
        assert_eq!(err(cmd, v), "seconds: 1 to 60", "{cmd}");
    }
    for (cmd, v) in [
        ("identify_input", json!({"input": 1, "tone": "yes"})),
        (
            "identify_receiver",
            json!({"receiver": "PC (Lobby)", "tone": 1}),
        ),
    ] {
        assert_eq!(err(cmd, v), "tone: true or false", "{cmd}");
    }
    // The tone for one named receiver only.
    assert_eq!(
        err("identify_receiver", json!({"tone": true})),
        "tone: name one receiver"
    );
    assert_eq!(
        err("identify_receiver", json!({})),
        "nothing is receiving that output"
    );
    assert_eq!(
        err(
            "identify_receiver",
            json!({"receiver": "PC (Lobby)", "tone": true})
        ),
        "PC (Lobby) isn't receiving that output"
    );
    assert_eq!(
        err("identify_receiver", json!({"output": "e9"})),
        "no endpoint \"e9\""
    );
    assert!(works_locked("identify_input") && works_locked("identify_receiver"));
    // Locked: identify still asks (the same errors here), the tone is refused.
    c.command("lock", &json!({"on": true})).unwrap();
    assert!(err("identify_input", json!({"input": 3})).contains("IDN Node"));
    assert_eq!(
        err("identify_receiver", json!({"receiver": "PC (Lobby)"})),
        "PC (Lobby) isn't receiving that output"
    );
    for (cmd, v) in [
        ("identify_input", json!({"input": 3, "tone": true})),
        (
            "identify_receiver",
            json!({"receiver": "PC (Lobby)", "tone": true}),
        ),
    ] {
        assert_eq!(err(cmd, v), "tone: not while the desk is locked", "{cmd}");
    }
    c.command("lock", &json!({"on": false})).unwrap();
}

/// An endpoint edited after a snapshot was saved doesn't show the snapshot changed: the
/// endpoints are the desk's, not the snapshot's.
#[test]
fn an_endpoint_edit_leaves_the_snapshot_unchanged() {
    let c = small("Endpoint snapshot test");
    c.snapshot_save("Service").unwrap();
    c.endpoint_add(&json!({"name": "PA", "outputs": [1, 2]}))
        .unwrap();
    assert_eq!(
        c.state()["snapshot"],
        json!({"name": "Service", "changed": false})
    );
    c.endpoint(&json!({"id": "e1", "name": "Main PA"})).unwrap();
    assert_eq!(c.state()["snapshot"]["changed"], json!(false));
    c.snapshot_recall("Service").unwrap();
    assert_eq!(c.settings().endpoints.len(), 1, "kept through a recall");
}

/// A desk file edited by hand with endpoint ids that aren't `eN` (`desk`, "") or the same
/// twice loads with each its own `eN`, and every one is published.
#[test]
fn bad_endpoint_ids_are_made_unique_on_load() {
    let dir = idn_common::testing::TempDir::new("mixer-endpoint-ids");
    let mut desk = serde_json::to_value(Settings::new(4)).unwrap();
    desk["endpoints"] = json!([
        {"id": "desk", "name": "A", "outputs": [1]},
        {"id": "", "name": "B", "outputs": [2]},
        {"id": "e1", "name": "C", "outputs": [3]},
        {"id": "e1", "name": "D", "outputs": [4]},
    ]);
    std::fs::write(dir.join(DESK_FILE), desk.to_string()).unwrap();
    let c = Console::start(ConsoleConfig {
        name: "Endpoint ids test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    let ids: Vec<String> = c
        .settings()
        .endpoints
        .iter()
        .map(|e| e.id.clone())
        .collect();
    assert_eq!(ids, ["e2", "e3", "e1", "e4"]);
    c.reconcile_endpoints();
    let st = c.state();
    let published: Vec<&str> = st["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_str().unwrap())
        .collect();
    assert_eq!(published.len(), 4, "{published:?}");
    for id in ["e1", "e2", "e3", "e4"] {
        assert!(published.contains(&id), "{id} in {published:?}");
    }
    // Each listed once in `listeners`, beside the desk's own.
    assert_eq!(st["listeners"].as_object().unwrap().len(), 5);
    drop(c);
}

/// A desk file edited by hand with an endpoint named as the IEM flow (any case): not
/// published, as the commands refuse that name; the others are.
#[test]
fn an_endpoint_named_as_the_iem_flow_in_a_desk_file_isnt_published() {
    let dir = idn_common::testing::TempDir::new("mixer-endpoint-iem-name");
    let mut desk = serde_json::to_value(Settings::new(4)).unwrap();
    desk["endpoints"] = json!([
        {"id": "e1", "name": "iem", "outputs": [1]},
        {"id": "e2", "name": "PA", "outputs": [2]},
    ]);
    std::fs::write(dir.join(DESK_FILE), desk.to_string()).unwrap();
    let c = Console::start(ConsoleConfig {
        name: "Endpoint IEM name test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    c.reconcile_endpoints();
    let st = c.state();
    let published: Vec<&str> = st["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["name"].as_str().unwrap())
        .collect();
    assert_eq!(published, ["PA"]);
    drop(c);
}

/// The round trip is measured while the desk is locked (§M.28): its answer, whatever it
/// is, isn't the lock's.
#[test]
fn a_locked_desk_still_measures() {
    let c = small("Locked latency test");
    assert!(works_locked("latency_test"));
    c.command("lock", &json!({"on": true})).unwrap();
    let who = idn_web::Who::host("test");
    let body = json!({"output": 999, "input": 999});
    let e = c
        .command_answer_as(&who, "latency_test", &body)
        .unwrap_err();
    assert_ne!(e, "the desk is locked");
    let e = c.command_as(&who, "latency_test", &body).unwrap_err();
    assert_ne!(e, "the desk is locked");
    c.command("lock", &json!({"on": false})).unwrap();
}

/// A phone says which mix it plays while the desk is locked (§M.26), as it changes its own
/// mix then: what is refused is the mix the desk doesn't have, not the lock.
#[test]
fn a_locked_desk_still_hears_which_mix_a_phone_plays() {
    let c = small("Locked iem playing test");
    assert!(works_locked("iem_playing"));
    c.command("lock", &json!({"on": true})).unwrap();
    let who = idn_web::Who::host("test");
    let run = |cmd: &str, body: Value| idn_web::engine::Engine::run_for(&c, &who, cmd, &body);
    let e = run("iem_playing", json!({"client": "1", "mix": "none"})).unwrap_err();
    assert!(e.why.contains("no IEM mix"), "{e:?}");
    let e = run("dca", json!({"dca": 1, "mute": true})).unwrap_err();
    assert_eq!(e.why, "the desk is locked");
    c.command("lock", &json!({"on": false})).unwrap();
}

/// The `desk` keys a null leaves as they are.
const DESK_KEYS: [&str; 36] = [
    "solo_afl",
    "auto_park",
    "automix",
    "duckers",
    "afv",
    "block",
    "output_delay",
    "last_stage",
    "x32",
    "iem_control",
    "iem_meter_hz",
    "iem_frame_ms",
    "feedback",
    "record_format",
    "recordings_place",
    "edit_history_max",
    "edit_cut_fade_ms",
    "osc_client_keep_s",
    "behind_ms",
    "level_ramp_ms",
    "net_wait",
    "net_wait_ms",
    "net_safety_pct",
    "net_kept_days",
    "clock_held_max",
    "clock_restarted_keep_s",
    "sound_missing_clear_s",
    "record_gap_max_s",
    "record_buffer_s",
    "record_buffer_mb",
    "record_late_s",
    "record_late_clear_s",
    "plugins_run_without_failed",
    "plugins_sleep",
    "plugins_sleep_after_s",
    "plugins_over_share",
];

/// `desk` takes null as the typed command does: unchanged for `iem_meter_hz`
/// and `iem_control`.
#[test]
fn desk_nulls_are_unchanged() {
    let c = small("Desk null test");
    c.desk(&json!({"iem_meter_hz": 4, "iem_control": true}))
        .unwrap();
    c.desk(&json!({"iem_meter_hz": null, "iem_control": null}))
        .unwrap();
    let s = c.settings();
    assert_eq!((s.iem_meter_hz, s.iem_control), (4, true));
    // Every key as null but the one that says something by it: nothing changes.
    let every = serde_json::to_value(typed::schema()).unwrap().to_string();
    for key in DESK_KEYS {
        assert!(every.contains(&format!("\"{key}\"")), "{key}");
        c.desk(&json!({ key: null }))
            .unwrap_or_else(|e| panic!("{key}: {e}"));
    }
    assert_eq!(c.settings(), s);
    // The typed form, with those as None, runs the same.
    let t = typed::parse("desk", &json!({"iem_meter_hz": null, "iem_control": null})).unwrap();
    assert!(matches!(
        t,
        typed::Command::Desk(typed::DeskPatch {
            iem_meter_hz: None,
            iem_control: None,
            ..
        })
    ));
}

/// How long the network is waited for: the mode and its figure, together or one by one, the
/// other kept; what is none is refused with what may be, and nothing changes.
#[test]
fn the_wait_for_the_network_is_a_mode_and_a_figure() {
    use idn_sound::delay::NetWait;
    let c = small("Net wait test");
    let wait = || c.settings().network_wait();
    assert_eq!(wait(), NetWait::Auto);
    c.desk(&json!({"net_wait": "fixed", "net_wait_ms": 8}))
        .unwrap();
    assert_eq!(wait(), NetWait::Fixed(8_000_000));
    c.desk(&json!({"net_wait_ms": 0})).unwrap();
    assert_eq!(wait(), NetWait::Fixed(0));
    c.desk(&json!({"net_wait_ms": 30})).unwrap();
    c.desk(&json!({"net_wait": "ceiling"})).unwrap();
    assert_eq!(wait(), NetWait::Ceiling(30_000_000));
    for (wrong, says) in [
        (json!({"net_wait": "never"}), "\"fixed\""),
        (json!({"net_wait": 3}), "\"fixed\""),
        (json!({"net_wait_ms": 1_001}), "0 to 1000 ms"),
        (json!({"net_wait_ms": -1}), "0 to 1000 ms"),
        (
            json!({"net_wait": "auto", "net_wait_ms": 1.5}),
            "0 to 1000 ms",
        ),
    ] {
        let e = c.desk(&wrong).unwrap_err();
        assert!(e.contains(says), "{wrong}: {e}");
    }
    assert_eq!(wait(), NetWait::Ceiling(30_000_000));
    c.desk(&json!({"net_wait": "auto"})).unwrap();
    assert_eq!(wait(), NetWait::Auto);
}

/// How much of a source's delay is waited for on top is a whole number of percent, 5 until it
/// is set; what is none that may be is refused, and nothing changes. Null is unchanged.
#[test]
fn the_share_on_top_of_a_sources_delay_is_set_in_percent() {
    let c = small("Net safety test");
    let share = || c.settings().net_safety_pct;
    assert_eq!(share(), 5);
    for pct in [0, 50, 12] {
        c.desk(&json!({"net_safety_pct": pct})).unwrap();
        assert_eq!(share(), pct);
    }
    for wrong in [json!(51), json!(-1), json!(2.5), json!("5")] {
        let e = c.desk(&json!({"net_safety_pct": wrong})).unwrap_err();
        assert!(e.contains("0 to 50 percent"), "{wrong}: {e}");
    }
    c.desk(&json!({"net_safety_pct": null})).unwrap();
    assert_eq!(share(), 12);
}

/// Whether sources the site's list doesn't have are looked for on the local network: as the
/// desk was started until it is set, changed while it runs, kept with the desk, and null gives
/// it back to how the desk was started.
#[test]
fn looking_on_the_local_network_is_a_setting_of_the_running_desk() {
    let dir = idn_common::testing::TempDir::new("desk-mdns-fallback");
    let start = |on: bool| {
        Console::start(ConsoleConfig {
            name: "Local network test".into(),
            channels: 4,
            mdns: Some(false),
            state_dir: Some(dir.path().to_owned()),
            mdns_fallback: on,
            ..Default::default()
        })
        .unwrap()
    };
    let c = start(true);
    // (What every input of the desk holds a clone of.)
    let held = c.shared.mdns_fallback.clone();
    assert!(held.is_on());
    assert_eq!(c.state()["mdns_fallback"], true);
    c.desk(&json!({"mdns_fallback": false})).unwrap();
    assert!(!held.is_on(), "the inputs that run go by it");
    assert_eq!(c.state()["mdns_fallback"], false);
    let e = c.desk(&json!({"mdns_fallback": "no"})).unwrap_err();
    assert!(e.contains("mdns_fallback"), "{e}");
    save_desk(&c.shared, &mut SavedDesk::default());
    drop(c);
    let c = start(true);
    assert!(!c.shared.mdns_fallback.is_on(), "kept over a restart");
    c.desk(&json!({"mdns_fallback": null})).unwrap();
    assert!(c.shared.mdns_fallback.is_on());
    save_desk(&c.shared, &mut SavedDesk::default());
    drop(c);
    let c = start(false);
    assert!(!c.shared.mdns_fallback.is_on(), "as it was started");
}

/// Snapshots and presets are capped in number and name length (§M.4): a new name past
/// either is refused, saving over one kept still works.
#[test]
fn snapshots_are_capped() {
    let mut map: BTreeMap<String, ()> = BTreeMap::new();
    for i in 0..snapshots::MAX_SNAPSHOTS {
        snapshots::check_new(&map, &format!("S{i}"), "snapshot").unwrap();
        map.insert(format!("S{i}"), ());
    }
    assert!(snapshots::check_new(&map, "One more", "snapshot").is_err());
    snapshots::check_new(&map, "S0", "snapshot").unwrap();
    assert!(snapshots::check_new(&map, "", "snapshot").is_err());

    let c = small("Snapshot cap test");
    let long = "x".repeat(snapshots::MAX_SNAPSHOT_NAME + 1);
    assert!(c.snapshot_save(&long).is_err());
    assert!(c.preset_save(&long, 1).is_err());
    c.snapshot_save(&"x".repeat(snapshots::MAX_SNAPSHOT_NAME))
        .unwrap();
}

/// Talkback's IEM mixes are given whole: a shorter list takes the place of a longer one,
/// and an empty one (or "all") is every mix again.
#[test]
fn talkbacks_mixes_are_given_whole() {
    let c = small("Talkback mixes");
    for name in ["Drums", "Keys", "Bass"] {
        c.iem_mix_add(name, None).unwrap();
    }
    let mixes = || c.settings().talkback.iem_mixes.clone();
    c.talkback(&json!({"to_iem": true, "iem_mixes": ["drums", "bass"]}))
        .unwrap();
    assert_eq!(mixes(), ["drums", "bass"]);
    c.talkback(&json!({"iem_mixes": ["keys"]})).unwrap();
    assert_eq!(mixes(), ["keys"]);
    c.talkback(&json!({"on": false})).unwrap();
    assert_eq!(mixes(), ["keys"], "not given: as it was");
    c.talkback(&json!({"iem_mixes": []})).unwrap();
    assert!(mixes().is_empty(), "every mix");
    c.talkback(&json!({"iem_mixes": ["keys"]})).unwrap();
    c.talkback(&json!({"iem_mixes": "all"})).unwrap();
    assert!(mixes().is_empty(), "every mix");
}

/// A file that stays in its opening until the other end is opened and closed.
#[cfg(unix)]
fn fifo(path: &std::path::Path) {
    let made = std::process::Command::new("mkfifo").arg(path).status();
    assert!(made.unwrap().success());
}

/// Runs `load`, which opens `fifo` among its files and then fails on it, and looks
/// meanwhile that the desk (which the clock takes every block) is free.
#[cfg(unix)]
fn the_desk_is_free_while_opening(
    c: &Console,
    fifo: &std::path::Path,
    load: impl FnOnce() -> Result<(), String> + Send,
) {
    std::thread::scope(|s| {
        let load = s.spawn(load);
        // (Opened once the load has opened its end: it is then among its files.)
        let (tx, rx) = std::sync::mpsc::channel();
        let path = fifo.to_owned();
        std::thread::spawn(move || {
            let _ = tx.send(std::fs::OpenOptions::new().write(true).open(path));
        });
        let writer = rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the load opens the file")
            .unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        let mut free = false;
        while !free && Instant::now() < end {
            free = c.shared.desk.try_lock_ok().is_some();
            std::thread::sleep(Duration::from_millis(1));
        }
        // (The load reads the end of the file, and ends.)
        drop(writer);
        assert!(load.join().unwrap().is_err());
        assert!(free, "the desk was held while the files were opened");
    });
}

#[cfg(unix)]
#[test]
fn a_set_list_is_opened_with_the_desk_free() {
    let tracks = idn_common::testing::TempDir::new("mixer-free-tracks");
    std::fs::create_dir_all(tracks.join("Song")).unwrap();
    let stem = tracks.join("Song").join("drums.wav");
    fifo(&stem);
    let c = Console::start(ConsoleConfig {
        name: "Free desk player test".into(),
        channels: 4,
        mdns: Some(false),
        tracks: Some(tracks.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    the_desk_is_free_while_opening(&c, &stem, || c.player_load(&["Song".to_owned()]));
}

#[cfg(unix)]
#[test]
fn a_soundcheck_is_opened_with_the_desk_free() {
    let recordings = idn_common::testing::TempDir::new("mixer-free-rec");
    let take = recordings.join("Take");
    std::fs::create_dir_all(&take).unwrap();
    std::fs::write(
        take.join(crate::record::SESSION),
        serde_json::to_vec(&json!({"rate": 48_000, "format": "f32", "tracks": [
            {"channel": 1, "name": "Vox", "input": 1, "file": "01 Vox.wav"}
        ]}))
        .unwrap(),
    )
    .unwrap();
    let track = take.join("01 Vox.wav");
    fifo(&track);
    let c = Console::start(ConsoleConfig {
        name: "Free desk soundcheck test".into(),
        channels: 4,
        mdns: Some(false),
        rate: Some(48_000),
        recordings: Some(recordings.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    the_desk_is_free_while_opening(&c, &track, || c.soundcheck(Some("Take")));
}

/// A file of the desk's that can't be saved is one problem, however often it is tried,
/// and none once it is saved: the two small ones are tried again by themselves.
#[test]
fn a_save_that_fails_is_a_problem_until_it_works() {
    let dir = idn_common::testing::TempDir::new("mixer-unsaved");
    let c = Console::start(ConsoleConfig {
        name: "Unsaved test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    // (A folder in the file's place, not empty: nothing can take its name.)
    let block = |file: &str| {
        let _ = std::fs::remove_file(dir.join(file));
        std::fs::create_dir_all(dir.join(file).join("in-the-way")).unwrap();
    };
    let unsaved = || -> Vec<String> {
        c.problems()
            .iter()
            .filter(|p| p["problem"] == "state_not_saved")
            .map(|p| {
                assert!(!p["error"].as_str().unwrap().is_empty(), "{p}");
                p["file"].as_str().unwrap().to_owned()
            })
            .collect()
    };
    block(DESK_FILE);
    save_desk(&c.shared, &mut SavedDesk::default());
    save_desk(&c.shared, &mut SavedDesk::default());
    assert_eq!(unsaved(), [DESK_FILE]);
    let shown = c.state()["problems"].clone();
    let shown = shown.as_array().unwrap();
    assert!(shown.iter().any(|p| p["problem"] == "state_not_saved"));
    std::fs::remove_dir_all(dir.join(DESK_FILE)).unwrap();
    save_desk(&c.shared, &mut SavedDesk::default());
    assert!(unsaved().is_empty());
    block(SWITCHERS_FILE);
    block(SNAPSHOT_FILE);
    save_switchers(&c.shared);
    c.snapshot_save("Sunday").unwrap();
    assert_eq!(unsaved(), [SNAPSHOT_FILE, SWITCHERS_FILE]);
    std::fs::remove_dir_all(dir.join(SWITCHERS_FILE)).unwrap();
    std::fs::remove_dir_all(dir.join(SNAPSHOT_FILE)).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while !unsaved().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(unsaved().is_empty(), "{:?}", unsaved());
    let name = std::fs::read_to_string(dir.join(SNAPSHOT_FILE)).unwrap();
    assert_eq!(name, "Sunday");
}

/// A desk whose Node didn't answer says so and lets no receiver in unencrypted; one told
/// to do without the Node (`--no-node`) isn't held back.
#[test]
fn a_desk_without_its_node_takes_no_receiver() {
    use idn_open_protocol::input::{Input, InputConfig, InputEvent};
    let hears = |secure| {
        let c = Console::start(ConsoleConfig {
            name: "Waiting test".into(),
            mdns: Some(false),
            secure,
            ..Default::default()
        })
        .unwrap();
        let waiting = c.state()["waiting_for_node"].as_bool().unwrap();
        let port = c.shared.out.port();
        let i = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        let mut heard = false;
        while !heard && Instant::now() < until {
            heard = matches!(
                i.recv(Duration::from_millis(100)),
                Some(InputEvent::Audio(_))
            );
        }
        (waiting, heard)
    };
    assert_eq!(hears(Some(waiting_config())), (true, false));
    assert_eq!(hears(None), (false, true));
}

/// A receiver of an output of this desk at `port`.
pub(super) fn listen(port: u16) -> idn_open_protocol::input::Input {
    use idn_open_protocol::input::{Input, InputConfig};
    Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap()
}

/// A block's account, its stamp (100 ns) and how many samples it has.
type Numbered = (idn_sound::time::Account, i64, usize);

/// The next block of sound at `input`. A block without an account fails the test.
pub(super) fn next_numbered(input: &idn_open_protocol::input::Input) -> Numbered {
    use idn_open_protocol::input::InputEvent;
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if let Some(InputEvent::Audio(a)) = input.recv(Duration::from_millis(100)) {
            let account = a.account.expect("the block has its sample numbers");
            return (account, a.header.timestamp, a.channels[0].len());
        }
    }
    panic!("no sound within 20 s");
}

/// `n` blocks at `input` that go on exactly from one to the next. (On a busy machine the
/// desk may leave blocks out: looked for again then.)
fn numbered_run(input: &idn_open_protocol::input::Input, n: usize) -> Vec<Numbered> {
    let end = Instant::now() + Duration::from_secs(30);
    let mut run: Vec<Numbered> = Vec::new();
    while run.len() < n {
        assert!(Instant::now() < end, "{} in a row at most", run.len());
        let block = next_numbered(input);
        if let Some((was, _, len)) = run.last()
            && was.skip(*len) != block.0
        {
            run.clear();
        }
        run.push(block);
    }
    run
}

/// Every block the desk sends says where its samples lie on the desk's timeline, its own
/// output's and an endpoint's alike: the numbers go on from block to block, the time they
/// give goes with the stamps, and an endpoint made anew goes on with the same count.
#[test]
fn the_desks_outputs_go_out_with_their_sample_numbers() {
    let c = small("Numbers test");
    let id = c
        .endpoint_add(&json!({"name": "Stream", "outputs": [1]}))
        .unwrap();
    let block = c.shared.said.block() as i64;
    let own = numbered_run(&listen(c.shared.out.port()), 200);
    // (Both against the system's clock, which may be read a little late now and then.)
    let sample = 1_000_000_000 / i64::from(c.shared.rate);
    let apart =
        |(account, stamp, _): &Numbered| (i128::from(*stamp) * 100 - account.earliest()) as i64;
    let steady = own
        .windows(2)
        .filter(|w| (apart(&w[1]) - apart(&w[0])).abs() <= sample + 100)
        .count();
    assert!(steady >= 150, "{steady} of 199 stamps go with the numbers");
    // On the desk's own blocks, its last stage taken off.
    let late = c.shared.said.last_delay() as i64;
    let (own, _, len) = own[199];
    assert_eq!(len as i64, block);
    assert_eq!((own.first + late).rem_euclid(block), 0);
    let endpoint = || {
        let port = c.shared.endpoints.port(&id).unwrap();
        let (account, _, len) = numbered_run(&listen(port), 50)[49];
        assert_eq!(len as i64, block);
        account
    };
    let before = endpoint();
    c.endpoint(&json!({"id": id, "name": "Lobby"})).unwrap();
    let after = endpoint();
    for (was, now) in [(own, before), (before, after)] {
        assert_eq!(
            (now.clock, now.rate, now.added_ns),
            (was.clock, was.rate, was.added_ns)
        );
        let on = now.first - was.first;
        assert!(on > 0 && on % block == 0, "{on} samples on");
    }
}

/// The desk tells its output's receivers how late its processing has each channel, and an
/// endpoint's how late its own are: a bus's noise suppression once it is on. The last stage's
/// look-ahead (1 ms, on every output) is in the sound's numbers and is told by itself, for
/// receivers that don't play by them; the state's figures have it.
#[test]
fn the_desk_tells_its_receivers_how_late_its_outputs_are() {
    use idn_open_protocol::input::{Input, InputConfig, InputEvent};
    let c = small("Late test");
    c.patch_output(1, "bus:0").unwrap();
    c.patch_output(2, &format!("bus:{}", crate::desk::STREAM))
        .unwrap();
    let id = c
        .endpoint_add(&json!({"name": "Stream", "outputs": [2]}))
        .unwrap();
    let hears = |port: u16, start: &str, end: &str| {
        let i = Input::open(InputConfig::new(&format!("127.0.0.1:{port}"))).unwrap();
        idn_common::testing::wait_until(Duration::from_secs(20), || {
            matches!(
                i.recv(Duration::from_millis(100)),
                Some(InputEvent::Metadata { xml, .. })
                    if xml.starts_with(start) && xml.ends_with(end)
            )
        })
    };
    let own = c.shared.out.port();
    let endpoint = c.shared.endpoints.port(&id).unwrap();
    let (one, none) = ("\" last=\"1\"/>", "\" last=\"0\"/>");
    assert!(hears(own, "<idn_late ms=\"0,0,", one));
    assert!(hears(endpoint, "<idn_late ms=\"0", one));
    c.command("bus", &json!({"bus": "stream", "denoise": true}))
        .unwrap();
    assert!(hears(own, "<idn_late ms=\"0,20,", one));
    assert!(hears(endpoint, "<idn_late ms=\"20", one));
    let state = || {
        let l = c.state()["latency"]["outputs_late_ms"].clone();
        (l[0].as_f64(), l[1].as_f64())
    };
    assert_eq!(state(), (Some(1.0), Some(21.0)));
    c.command("desk", &json!({"last_stage": {"on": false}}))
        .unwrap();
    idn_common::testing::wait_for("the state without it", Duration::from_secs(20), || {
        state() == (Some(0.0), Some(20.0))
    });
    assert!(hears(own, "<idn_late ms=\"0,20,", none));
}

/// A channel with every setting unlike a fresh one's. (Every field written out: a setting
/// added to a channel is given its place here, and in the lists of the tests below.)
fn a_channel_unlike_a_fresh_one() -> Channel {
    let mut fresh = Channel::default();
    fresh.gate.on = !fresh.gate.on;
    fresh.eq[0].on = !fresh.eq[0].on;
    fresh.comp.on = !fresh.comp.on;
    fresh.deesser.on = !fresh.deesser.on;
    fresh.limiter.on = !fresh.limiter.on;
    fresh.sends[0].on = !fresh.sends[0].on;
    fresh.fx_sends[0].on = !fresh.fx_sends[0].on;
    fresh.stream.on = !fresh.stream.on;
    fresh.dca[0] = !fresh.dca[0];
    fresh.groups[0] = !fresh.groups[0];
    fresh.mute_groups[0] = !fresh.mute_groups[0];
    Channel {
        name: "Kick".into(),
        color: "#ff0000".into(),
        source: Some(5),
        input_b: 6,
        use_b: true,
        failover: true,
        shown: Some(false),
        trim: 3.0,
        polarity: true,
        delay: 12.0,
        hpf: 100.0,
        lpf: 9000.0,
        hpf_last: 101.0,
        lpf_last: 9001.0,
        hpf_slope: 24,
        lpf_slope: 48,
        gate: fresh.gate,
        eq_on: false,
        eq: fresh.eq,
        comp: fresh.comp,
        deesser: fresh.deesser,
        limiter: fresh.limiter,
        denoise: true,
        denoise_amount: 40.0,
        denoise_kind: crate::desk::DenoiseKind::LowDelay,
        denoise_print: crate::desk::NoisePrint(idn_dsp::low_delay::Print::from_bytes(
            &[&48_000u32.to_le_bytes()[..], &[7u8; 129]].concat(),
        )),
        mute: true,
        fader: -7.0,
        pan: 0.5,
        link: true,
        solo: true,
        sends: fresh.sends,
        fx_sends: fresh.fx_sends,
        stream: fresh.stream,
        inserts: vec![Insert {
            key: "clap:/plugins/a.clap#a".into(),
            name: "A".into(),
            bypass: true,
            state: "AAAA".into(),
            sleep_when_silent: Some(true),
        }],
        insert_point: crate::desk::InsertPoint::Pre,
        dca: fresh.dca,
        main: false,
        groups: fresh.groups,
        mute_groups: fresh.mute_groups,
        automix: true,
        automix_weight: 4.0,
        follows: "CAM 1".into(),
        safe: true,
        iem: true,
        iem_only: true,
    }
}

/// The keys whose values are not the same in two settings, in order.
fn keys_changed(a: &impl serde::Serialize, b: &impl serde::Serialize) -> Vec<String> {
    let a = serde_json::to_value(a).unwrap();
    let b = serde_json::to_value(b).unwrap();
    let keys = |v: &Value| -> std::collections::BTreeSet<String> {
        v.as_object().unwrap().keys().cloned().collect()
    };
    keys(&a)
        .union(&keys(&b))
        .filter(|k| a.get(k.as_str()) != b.get(k.as_str()))
        .cloned()
        .collect()
}

fn in_order(keys: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = keys.iter().map(|k| (*k).to_owned()).collect();
    keys.sort();
    keys
}

/// The settings of a channel that are its processing.
const PROCESSING: [&str; 21] = [
    "trim",
    "polarity",
    "delay",
    "hpf",
    "lpf",
    "hpf_last",
    "lpf_last",
    "hpf_slope",
    "lpf_slope",
    "gate",
    "eq_on",
    "eq",
    "comp",
    "deesser",
    "limiter",
    "denoise",
    "denoise_amount",
    "denoise_kind",
    "denoise_print",
    "inserts",
    "insert_point",
];

/// Each part of a recall takes the settings said to be of it and no other, and those in no
/// part are the ones named here: a setting in none by oversight stayed the desk's in every
/// recall by parts.
#[test]
fn each_recall_part_takes_its_own_settings_and_no_other() {
    let from = a_channel_unlike_a_fresh_one();
    let fresh = Channel::default();
    let parts: [(RecallPart, &[&str]); 5] = [
        (RecallPart::Levels, &["fader", "mute", "pan", "solo"]),
        (
            RecallPart::Sends,
            &[
                "sends",
                "fx_sends",
                "stream",
                "main",
                "groups",
                "dca",
                "mute_groups",
            ],
        ),
        (RecallPart::Processing, &PROCESSING),
        (
            RecallPart::Inputs,
            &["source", "input_b", "use_b", "failover"],
        ),
        (RecallPart::Names, &["name", "color"]),
    ];
    for (part, keys) in &parts {
        let mut o = fresh.clone();
        take_parts(&mut o, &from, &[*part]);
        assert_eq!(keys_changed(&fresh, &o), in_order(keys), "{part:?}");
    }
    let mut all = fresh.clone();
    take_parts(&mut all, &from, &parts.map(|(p, _)| p));
    assert_eq!(
        keys_changed(&all, &from),
        in_order(&[
            "automix",
            "automix_weight",
            "follows",
            "link",
            "shown",
            "safe",
            "iem",
            "iem_only",
        ]),
        "in no part"
    );
}

/// A channel preset holds the processing, every setting of it, and puts nothing else on the
/// channel: its name, inputs, levels and sends stay.
#[test]
fn a_channel_preset_puts_back_the_processing_alone() {
    let from = a_channel_unlike_a_fresh_one();
    let fresh = Channel::default();
    // As the presets' file has it.
    let kept = serde_json::to_vec(&ChannelPreset::of(&from)).unwrap();
    let preset: ChannelPreset = serde_json::from_slice(&kept).unwrap();
    let mut o = fresh.clone();
    preset.apply(&mut o);
    // (The trim is the microphone's, not the preset's; the frequencies last used stay the
    // channel's own.)
    let held: Vec<&str> = PROCESSING
        .into_iter()
        .filter(|k| !["trim", "hpf_last", "lpf_last"].contains(k))
        .collect();
    assert_eq!(keys_changed(&fresh, &o), in_order(&held));
}

/// `channel_reset` leaves what says which channel this is and how it is set up on the desk
/// (its inputs, its link, whether it is on the desk, its IEM marks, its recall safe), and
/// resets the rest.
#[test]
fn a_channel_reset_keeps_its_inputs_link_and_marks() {
    let c = small("reset keeps");
    c.channel(
        3,
        &json!({"input_b": 7, "use_b": true, "failover": true, "shown": true, "link": true,
            "iem": true, "safe": true, "fader": -10.0, "trim": 5.0, "mute": true}),
    )
    .unwrap();
    c.channel(5, &json!({"iem_only": true})).unwrap();
    let before = c.settings();
    c.command("channel_reset", &json!({"n": 3})).unwrap();
    c.command("channel_reset", &json!({"n": 5})).unwrap();
    let after = c.settings();
    let set_up = |s: &Settings| {
        let ch = &s.channels[2];
        (
            (ch.input_b, ch.use_b, ch.failover),
            (ch.shown, ch.link, ch.iem, ch.safe),
        )
    };
    assert_eq!(
        set_up(&after),
        ((7, true, true), (Some(true), true, true, true))
    );
    assert_eq!(set_up(&after), set_up(&before));
    assert!(before.channels[4].iem_only && after.channels[4].iem_only);
    let ch = &after.channels[2];
    let fresh = &after.channels[7];
    assert_eq!(
        (ch.fader, ch.trim, ch.mute),
        (fresh.fader, fresh.trim, false),
        "reset"
    );
}

/// The settings kept with the desk are taken from no snapshot: every one the mix moves
/// leave out but the headphones and how solo is heard; the rest is the snapshot's. A new
/// setting of the desk is put in one of the two lists.
#[test]
fn what_is_kept_with_the_desk_is_taken_from_no_snapshot() {
    let mut desk = Settings::new(2);
    desk.rate = Some(96_000);
    desk.mdns_fallback = Some(true);
    desk.includes_iem = true;
    let keys = |s: &Settings| -> Vec<String> {
        let v = serde_json::to_value(s).unwrap();
        v.as_object().unwrap().keys().cloned().collect()
    };
    let not_mix = crate::record::moves::NOT_MIX;
    let mix = [
        "channels",
        "main",
        "aux",
        "dca",
        "groups",
        "matrix",
        "fx",
        "mute_groups",
        "talkback",
        "buttons",
        "stream",
        "outputs",
        "automix",
        "duckers",
        "afv",
        "output_delay",
    ];
    let mut listed: Vec<&str> = not_mix.iter().chain(&mix).copied().collect();
    listed.sort_unstable();
    let mut have = keys(&desk);
    have.sort();
    assert_eq!(have, listed, "each setting is in one of the lists");

    // Another desk's, unlike this one in all that is kept with the desk.
    let mut other = Settings::new(2);
    other.x32.address = "192.0.2.7".into();
    other.endpoints = vec![crate::desk::Endpoint {
        id: "lobby".into(),
        name: "Lobby".into(),
        outputs: vec![1],
    }];
    other.block = if desk.block == 64 { 128 } else { 64 };
    other.rate = Some(44_100);
    other.last_stage.ceiling = -3.0;
    other.record_format = "pcm24".into();
    other.recordings_place = "folder".into();
    other.edit_history_max = 7;
    other.edit_cut_fade_ms = 9;
    other.osc_client_keep_s = 77;
    other.behind_ms = 33.0;
    other.level_ramp_ms = 7.0;
    other.net_wait = "fixed".into();
    other.net_wait_ms = 40;
    other.net_safety_pct = 12;
    other.mdns_fallback = Some(false);
    other.net_kept_days = 9;
    other.clock_held_max = 12;
    other.clock_restarted_keep_s = 70;
    other.sound_missing_clear_s = 71;
    other.record_gap_max_s = 11;
    other.record_buffer_s = 12;
    other.record_buffer_mb = 100;
    other.record_late_s = 6.0;
    other.record_late_clear_s = 72;
    other.plugins_run_without_failed = !desk.plugins_run_without_failed;
    other.plugins_sleep = !desk.plugins_sleep;
    other.plugins_sleep_after_s = 44.0;
    other.plugins_over_share = 0.25;
    other.player_patch.insert("drums".into(), 2);
    other.auto_park = !desk.auto_park;
    other.iem_control = !desk.iem_control;
    other.iem_meter_hz = 2;
    other.iem_frame_ms = Some(10.0);
    other.iem_mixes = vec![crate::iem::IemMix {
        id: "drummer".into(),
        ..Default::default()
    }];
    other.feedback.min_level_db = -33.0;
    other.monitor.fader = -13.0;
    other.solo_afl = !desk.solo_afl;
    if other.recordings_place == desk.recordings_place {
        other.recordings_place = "library".into();
    }
    assert_eq!(
        keys_changed(&desk, &other),
        in_order(&not_mix),
        "unlike in each of them"
    );
    let mut s = other.clone();
    keep_parking(&mut s, &desk);
    assert_eq!(keys_changed(&desk, &s), ["monitor", "solo_afl"]);
    // A snapshot that holds the IEM mixes brings them.
    let mut s = other.clone();
    s.includes_iem = true;
    keep_parking(&mut s, &desk);
    assert_eq!(s.iem_mixes, other.iem_mixes);
}

/// A recall's scope as a command gives it: `channels: false` is no channel, `buses: false`
/// and `outputs: false` leave those of the desk, and what is none of the kinds taken is
/// refused, nothing recalled.
#[test]
fn a_recalls_scope_leaves_what_is_said_false() {
    let c = small("scope");
    let set = |fader: f64, output: &str| {
        c.channel(1, &json!({"fader": fader})).unwrap();
        c.bus("main", &json!({"fader": fader})).unwrap();
        c.patch_output(5, output).unwrap();
    };
    let now = || {
        let s = c.settings();
        (
            s.channels[0].fader,
            s.main.fader,
            s.outputs[4].as_str().to_owned(),
        )
    };
    set(-10.0, "in:1");
    c.snapshot_save("A").unwrap();
    for (scope, want) in [
        (json!({"channels": false}), (0.0, -10.0, "in:1")),
        (json!({"buses": false}), (-10.0, 0.0, "in:1")),
        (json!({"outputs": false}), (-10.0, -10.0, "in:2")),
        (json!({}), (-10.0, -10.0, "in:1")),
    ] {
        set(0.0, "in:2");
        c.command("snapshot_recall", &json!({"name": "A", "scope": scope}))
            .unwrap();
        let (channel, bus, output) = now();
        assert_eq!((channel, bus, output.as_str()), want, "{scope}");
    }
    set(0.0, "in:2");
    for scope in [
        json!({"channels": 1}),
        json!({"channels": [0]}),
        json!({"channels": ["1"]}),
        json!({"buses": 0}),
        json!({"outputs": "no"}),
        json!({"parts": "levels"}),
    ] {
        assert!(
            c.command("snapshot_recall", &json!({"name": "A", "scope": scope}))
                .is_err(),
            "{scope}"
        );
        assert_eq!(now(), (0.0, 0.0, "in:2".to_owned()), "{scope}");
    }
}

/// The rate a desk starts at: the one asked for, else the desk's own saved one, else the
/// machine's; a rate no desk runs at counts as none.
#[test]
fn the_desks_own_rate_goes_before_the_machines() {
    let dir = idn_common::testing::TempDir::new("mixer-rate");
    let start = |rate: Option<u32>, machine_rate: Option<u32>| {
        Console::start(ConsoleConfig {
            name: "Rate test".into(),
            channels: 2,
            mdns: Some(false),
            state_dir: Some(dir.path().to_owned()),
            rate,
            machine_rate,
            ..Default::default()
        })
        .unwrap()
    };
    let c = start(None, Some(44_100));
    assert_eq!(c.shared.rate, 44_100, "the machine's");
    c.desk(&json!({"rate": 96_000})).unwrap();
    assert_eq!(c.shared.rate, 44_100, "from its next start");
    drop(c);
    let c = start(None, Some(44_100));
    assert_eq!(c.shared.rate, 96_000, "its own");
    drop(c);
    let c = start(Some(48_000), Some(44_100));
    assert_eq!(c.shared.rate, 48_000, "the one asked for");
    drop(c);
    let c = start(Some(12_345), Some(44_100));
    assert_eq!(c.shared.rate, 96_000, "a wrong one counts as none");
}

/// What the desk keeps of the switchers' outputs is read again at its next start: the
/// inputs each is on, those the user took off, the feeds, and whether they are brought in.
#[test]
fn the_switchers_outputs_are_kept_over_a_restart() {
    let dir = idn_common::testing::TempDir::new("mixer-switchers");
    std::fs::write(
        dir.join(SWITCHERS_FILE),
        r#"{"on": false,
            "outputs": {
                "HOST (Program)": {"inputs": [30, 31], "seen": 5, "confirmed": true},
                "HOST (Clean)": {"inputs": null, "seen": 6}
            },
            "feeds": {"HOST (Program)": "aux:2"}}"#,
    )
    .unwrap();
    let start = || {
        Console::start(ConsoleConfig {
            name: "Switchers test".into(),
            channels: 2,
            mdns: Some(false),
            state_dir: Some(dir.path().to_owned()),
            ..Default::default()
        })
        .unwrap()
    };
    let c = start();
    let kept = c.shared.switchers.lock_ok().clone();
    assert!(!kept.on);
    let program = &kept.outputs["HOST (Program)"];
    assert_eq!((program.inputs, program.confirmed), (Some([30, 31]), true));
    assert_eq!(kept.outputs["HOST (Clean)"].inputs, None, "taken off");
    assert_eq!(kept.feeds["HOST (Program)"], "aux:2");
    // By the commands.
    c.command("switcher_inputs", &json!({"on": true})).unwrap();
    c.command(
        "switcher_feed",
        &json!({"name": "HOST (Clean)", "bus": "group:1"}),
    )
    .unwrap();
    c.command(
        "switcher_feed",
        &json!({"name": "HOST (Program)", "bus": null}),
    )
    .unwrap();
    assert!(
        c.command(
            "switcher_feed",
            &json!({"name": "HOST (Clean)", "bus": "dca:1"})
        )
        .is_err()
    );
    // (No Node here to route by.)
    assert!(
        c.command("switcher_input", &json!({"name": "HOST (Clean)"}))
            .is_err()
    );
    drop(c);
    let c = start();
    let kept = c.shared.switchers.lock_ok().clone();
    assert!(kept.on);
    let feeds: Vec<(&str, &str)> = kept
        .feeds
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_str()))
        .collect();
    assert_eq!(feeds, [("HOST (Clean)", "group:1")]);
    assert_eq!(kept.outputs.len(), 2);
    drop(c);
}

/// A user button does the action set on it, and the ones that turn something over turn it
/// back at the next press.
#[test]
fn each_button_does_its_action() {
    let c = small("buttons");
    // (On the desk by hand: placed by the routing check, they changed meanwhile.)
    c.channels(&[1, 2, 3, 4, 5, 6, 7, 8], &json!({"shown": true}))
        .unwrap();
    let set = |k: usize, action: &str| {
        c.command("button", &json!({"button": k, "action": action}))
            .unwrap();
    };
    let press = |k: usize| c.command("press", &json!({"button": k}));
    let on = |k: usize| {
        let s = c.settings();
        match k {
            1 => s.channels[1].mute,
            2 => s.mute_groups[0].on,
            3 => s.dca[2].mute,
            4 => s.talkback.on,
            _ => s.fx.iter().all(|f| f.mute),
        }
    };
    for (k, action) in [
        (1, "mute:2"),
        (2, "mute_group:1"),
        (3, "dca_mute:3"),
        (4, "talkback"),
        (5, "fx_mute"),
    ] {
        set(k, action);
        let was = c.settings();
        assert!(!on(k), "{action}");
        press(k).unwrap();
        assert!(on(k), "{action}: pressed");
        press(k).unwrap();
        assert!(!on(k), "{action}: pressed again");
        assert_eq!(was, c.settings(), "{action}: nothing else changed");
    }
    // The FX returns, one of them muted by hand: all muted, then all open.
    c.bus_strip(
        named_bus(&json!({"fx": 1})).unwrap(),
        &json!({"mute": true}),
    )
    .unwrap();
    press(5).unwrap();
    assert!(c.settings().fx.iter().all(|f| f.mute));
    press(5).unwrap();
    assert!(c.settings().fx.iter().all(|f| !f.mute));
    // A snapshot recalled, and the solos cleared.
    set(6, "snapshot:Quiet");
    set(7, "clear_solo");
    c.channel(1, &json!({"fader": -20.0})).unwrap();
    c.snapshot_save("Quiet").unwrap();
    c.channel(1, &json!({"fader": 0.0, "solo": true})).unwrap();
    c.bus("1", &json!({"listen": true})).unwrap();
    press(7).unwrap();
    let s = c.settings();
    assert!(!s.channels[0].solo && !s.aux[0].listen);
    assert_eq!(s.channels[0].fader, 0.0);
    press(6).unwrap();
    assert_eq!(c.settings().channels[0].fader, -20.0);
    // One with no action does nothing; one that can't be done says why.
    press(8).unwrap();
    for action in ["mute:99", "mute_group:0", "dca_mute:x", "snapshot:None"] {
        set(8, action);
        assert!(press(8).is_err(), "{action}");
    }
    assert!(press(9).is_err());
}

/// The snapshots' order and the one loaded last are kept over a restart.
#[test]
fn the_snapshots_order_and_the_last_one_are_kept_over_a_restart() {
    let dir = idn_common::testing::TempDir::new("mixer-snap-order");
    let start = || {
        Console::start(ConsoleConfig {
            name: "Order test".into(),
            channels: 2,
            mdns: Some(false),
            state_dir: Some(dir.path().to_owned()),
            ..Default::default()
        })
        .unwrap()
    };
    let c = start();
    for n in ["A", "B", "C"] {
        c.snapshot_save(n).unwrap();
    }
    c.command("snapshot_order", &json!({"names": ["C", "A", "B"]}))
        .unwrap();
    c.snapshot_recall("A").unwrap();
    drop(c);
    let c = start();
    let st = c.state();
    assert_eq!(st["snapshots"], json!(["C", "A", "B"]));
    assert_eq!(st["snapshot"]["name"], "A");
}

/// One channel preset that can't be read leaves the others on the desk, and the file as it
/// was is kept beside the next save's.
#[test]
fn one_unreadable_preset_leaves_the_others() {
    let dir = idn_common::testing::TempDir::new("mixer-one-preset");
    let good = serde_json::to_value(ChannelPreset::of(&Channel::default())).unwrap();
    let text = json!({"Good": good, "Newer": {"gate": "elsewhere"}}).to_string();
    std::fs::write(dir.join(PRESETS_FILE), &text).unwrap();
    let c = Console::start(ConsoleConfig {
        name: "One preset test".into(),
        channels: 4,
        mdns: Some(false),
        state_dir: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    let names = || -> Vec<String> { c.shared.presets.lock_ok().keys().cloned().collect() };
    assert_eq!(names(), ["Good"]);
    c.preset_save("Vocal", 1).unwrap();
    assert_eq!(names(), ["Good", "Vocal"]);
    let kept = idn_common::fsutil::set_aside_copies(&dir.join(PRESETS_FILE))
        .iter()
        .any(|p| std::fs::read_to_string(p).is_ok_and(|t| t == text));
    assert!(kept, "the file as it was is kept");
}

/// Settings changed by many threads at once while the clock runs all arrive: none is lost
/// to another, each is in the state as soon as its command returns, and it is the clock's
/// thread that put them in force, between two blocks.
#[test]
fn settings_changed_from_many_threads_while_the_clock_runs_all_arrive() {
    let c = small("changes at once");
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || c.shared.mail.taken()
    ));
    let before = c.shared.mail.count();
    std::thread::scope(|threads| {
        for ch in 0..8usize {
            let c = &c;
            threads.spawn(move || {
                for step in 0..40 {
                    let fader = -40.0 + step as f32;
                    change_settings(&c.shared, false, |s| {
                        s.channels[ch].fader = fader;
                        Ok(())
                    })
                    .expect("changed");
                    assert_eq!(c.settings().channels[ch].fader, fader, "said at once");
                }
            });
        }
    });
    let s = c.settings();
    for ch in 0..8 {
        assert_eq!(s.channels[ch].fader, -1.0, "channel {ch}");
    }
    // (A clock held up for long on a loaded test machine lets the asking thread do it.
    // Those that waited together were one change, of two asks: what it needs made ahead,
    // then to be put in force. One thread's 40 are never together.)
    let by_clock = c.shared.mail.count() - before;
    assert!(by_clock >= 40, "{by_clock} of at least 80 by the clock");
}

/// Commands run together are one change: seen by those after them at once, in force at the
/// end, with what another thread changed meanwhile kept (of the same setting, the newest).
/// One that does more than change settings finds those before it in force.
#[test]
fn commands_run_together_are_one_change() {
    let c = small("together");
    let fader = |c: &Console, ch: usize| c.shared.said.settings().channels[ch].fader;
    let set = |ch: usize, db: f32| {
        c.command("channel", &json!({"n": ch + 1, "fader": db}))
            .unwrap();
    };
    let ((), failed) = c.together(|| {
        set(0, -6.0);
        set(1, -7.0);
        assert_eq!(c.settings().channels[0].fader, -6.0);
        assert_ne!(fader(&c, 0), -6.0, "in force only at the end");
        std::thread::scope(|threads| {
            threads.spawn(|| {
                set(1, -20.0);
                set(2, -21.0);
            });
        });
        assert_eq!(fader(&c, 1), -20.0);
    });
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!([0, 1, 2].map(|ch| fader(&c, ch)), [-6.0, -7.0, -21.0]);

    let ((), failed) = c.together(|| {
        set(0, -30.0);
        c.command("snapshot_save", &json!({"name": "Between"}))
            .unwrap();
        assert_eq!(fader(&c, 0), -30.0);
        set(0, -31.0);
        // (One refused changes nothing, and the others are done.)
        assert!(
            c.command("channel", &json!({"n": 99, "mute": true}))
                .is_err()
        );
    });
    assert!(failed.is_empty(), "{failed:?}");
    assert_eq!(fader(&c, 0), -31.0);
    c.command("snapshot_recall", &json!({"name": "Between"}))
        .unwrap();
    assert_eq!(fader(&c, 0), -30.0);
}

/// Runs `group` together, `others` done by another client once the last of it is done and
/// before it is in force: the group's commands that failed after all.
fn beside(c: &Console, group: &[(&str, Value)], others: &[(&str, Value)]) -> Vec<(usize, String)> {
    let run = |list: &[(&str, Value)]| {
        for (cmd, v) in list {
            c.counted();
            c.command(cmd, v).unwrap();
        }
    };
    let ((), failed) = c.together(|| {
        run(group);
        std::thread::scope(|threads| {
            threads.spawn(|| run(others));
        });
    });
    failed
}

/// What another client does to the IEM mixes between a group's first command and its end
/// stays: a mix added is there, one deleted isn't, and the group's change is in the mix it
/// was meant for, wherever that stands by then. For one that is gone its client is told.
#[test]
fn a_group_keeps_the_mixes_another_client_adds_and_deletes() {
    let add = |id: &str| ("iem_mix_add", json!({"name": id, "id": id}));
    let delete = |id: &str| ("iem_mix_delete", json!({"id": id}));
    let level = |id: &str| ("iem_mix", json!({"id": id, "master_db": -9.0}));
    for (who, others, mixes) in [
        (
            "a",
            vec![add("d")],
            vec![("a", -9.0), ("b", 0.0), ("d", 0.0)],
        ),
        ("b", vec![delete("a")], vec![("b", -9.0)]),
        (
            "b",
            vec![delete("a"), add("d")],
            vec![("b", -9.0), ("d", 0.0)],
        ),
        (
            "a",
            vec![delete("a"), add("d")],
            vec![("b", 0.0), ("d", 0.0)],
        ),
    ] {
        let c = small("mixes beside a group");
        for (cmd, v) in [add("a"), add("b")] {
            c.command(cmd, &v).unwrap();
        }
        let fader = ("channel", json!({"n": 1, "fader": -5.0}));
        let failed = beside(&c, &[level(who), fader], &others);
        let s = c.shared.said.settings();
        let now: Vec<_> = (s.iem_mixes.iter())
            .map(|m| (m.id.as_str(), m.master_db))
            .collect();
        assert_eq!(now, mixes);
        assert_eq!(s.channels[0].fader, -5.0, "the rest of the group is done");
        if mixes.iter().any(|m| m.0 == who) {
            assert!(failed.is_empty(), "{failed:?}");
        } else {
            assert_eq!(failed, [(0, format!("no IEM mix {who:?}"))]);
        }
    }
}

/// A group takes effect when it is put in force: of a setting another client changed since
/// its first command the group's last value is the newest, also when that is the value there
/// was before the group. What both turn over is turned over twice.
#[test]
fn a_groups_last_value_is_the_newest() {
    let c = small("one fader, two clients");
    let fader = |db: f32| ("channel", json!({"n": 1, "fader": db}));
    let now = |c: &Console| c.shared.said.settings().channels[0].fader;
    c.command("channel", &fader(-10.0).1).unwrap();
    // The other's after the group's.
    assert!(beside(&c, &[fader(-6.0)], &[fader(-20.0)]).is_empty());
    assert_eq!(now(&c), -6.0);
    // The other's before the group's, though after the group began.
    let ((), failed) = c.together(|| {
        c.command("channel", &json!({"n": 2, "fader": -1.0}))
            .unwrap();
        std::thread::scope(|threads| {
            threads.spawn(|| c.command("channel", &fader(-20.0).1).unwrap());
        });
        c.command("channel", &fader(-7.0).1).unwrap();
    });
    assert!(failed.is_empty());
    assert_eq!(now(&c), -7.0);
    // Back to where it was.
    assert!(beside(&c, &[fader(-3.0), fader(-7.0)], &[fader(-20.0)]).is_empty());
    assert_eq!(now(&c), -7.0);

    let mute = json!({"button": 1, "action": "mute:1"});
    c.command("button", &mute).unwrap();
    let press = || ("press", json!({"button": 1}));
    let muted = c.shared.said.settings().channels[0].mute;
    assert!(beside(&c, &[press()], &[press()]).is_empty());
    assert_eq!(c.shared.said.settings().channels[0].mute, muted);
}

/// Of a button pressed many times at once each press counts.
#[test]
fn no_press_of_a_button_is_lost() {
    let c = small("presses");
    let mute = json!({"button": 1, "action": "mute:1"});
    c.command("button", &mute).unwrap();
    std::thread::scope(|threads| {
        for _ in 0..5 {
            threads.spawn(|| {
                for _ in 0..5 {
                    c.press(1).unwrap();
                }
            });
        }
    });
    assert!(c.shared.said.settings().channels[0].mute, "25 presses");
}

/// Changes that wait while another is put in force go to the desk as one.
#[test]
fn changes_that_wait_go_together() {
    let c = pretend::desk("waiting changes", 8, 128);
    let clock = pretend::Clock::begin(&c);
    let turn = c.shared.editing.alone();
    let before = clock.asks();
    std::thread::scope(|threads| {
        let changing = [0, 1, 2, 3, 4, 5, 6, 7].map(|ch| {
            let c = &c;
            threads.spawn(move || {
                c.command("channel", &json!({"n": ch + 1, "fader": -10.0}))
                    .unwrap();
                assert_eq!(c.shared.said.settings().channels[ch].fader, -10.0);
            })
        });
        std::thread::sleep(Duration::from_millis(200));
        assert_ne!(c.shared.said.settings().channels[0].fader, -10.0);
        drop(turn);
        while changing.iter().any(|t| !t.is_finished()) {
            clock.block();
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let s = c.shared.said.settings();
    assert!((0..8).all(|ch| s.channels[ch].fader == -10.0));
    // (Two asks a change: the first by itself, the rest behind it; one more at the most
    // for a thread the machine held up.)
    let asked = clock.asks() - before;
    assert!((2..=6).contains(&asked), "{asked} asks for 8 changes");
}

/// What the other threads read of the desk shows a change as soon as the ask for it
/// returns, though they never take the desk for it: a channel that is hidden is out of use
/// at once, and in use at once when it is shown again.
#[test]
fn what_is_seen_of_the_desk_shows_a_change_at_once() {
    let c = small("seen at once");
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || c.shared.mail.taken()
    ));
    let before = c.shared.mail.count();
    for round in 0..40 {
        let shown = round % 2 == 1;
        change_settings(&c.shared, false, |s| {
            s.channels[0].shown = Some(shown);
            Ok(())
        })
        .expect("changed");
        let seen = asks::seen(&c.shared);
        assert_eq!(
            seen.active(0),
            shown,
            "round {round}: {} asks done, {} shown, taken {}",
            c.shared.mail.count(),
            c.shared.seen_asks.load(Ordering::Acquire),
            c.shared.mail.taken()
        );
    }
    assert!(c.shared.mail.count() > before, "by the clock");
}

/// A change that begins at a sample still to come: said at once, in force when the clock's
/// blocks reach it, and what is seen of the desk tells how far they are. What the desk
/// changes by itself meanwhile (its channels placed as their inputs are routed, a moment
/// after it started), or another by hand, is in force at once and doesn't bring it on.
#[test]
fn a_change_at_a_sample_waits_for_it() {
    let c = small("change at a sample");
    clock_runs(&c);
    // (Its first block run: before it the desk has no place on its clock's timeline.)
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || asks::seen(&c.shared).next_sample > 0
    ));
    // (Far enough ahead for a loaded test machine: two seconds.)
    let at = asks::seen(&c.shared).next_sample + 2 * i64::from(c.shared.rate);
    workers::change_settings_at(&c.shared, Some(at), false, |s| {
        s.channels[0].fader = -9.0;
        Ok(())
    })
    .expect("changed");
    assert_eq!(c.settings().channels[0].fader, -9.0, "said at once");
    let in_force = || {
        let d = c.shared.desk.lock_ok();
        (d.settings().channels[0].fader, d.next_sample())
    };
    let waits = |what: &str| {
        let (fader, next) = in_force();
        assert!(
            next > at || fader != -9.0,
            "{what}: in force at {next}, for {at}"
        );
    };
    waits("asked");
    change_settings(&c.shared, false, |s| {
        s.channels[1].fader = -7.0;
        s.channels[2].shown = Some(true);
        Ok(())
    })
    .expect("changed");
    let now = c.shared.desk.lock_ok().settings_arc();
    assert_eq!(now.channels[1].fader, -7.0, "at once");
    waits("another changed");
    let said = c.settings();
    assert_eq!(
        (said.channels[0].fader, said.channels[1].fader),
        (-9.0, -7.0)
    );
    // (The desk's own look at its routes, which places the channels.)
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || c.settings().channels[0].shown == Some(true)
    ));
    waits("channels placed");
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || in_force().0 == -9.0
    ));
    assert!(in_force().1 > at);
    assert!(Arc::ptr_eq(
        &c.shared.said.settings(),
        &c.shared.desk.lock_ok().settings_arc()
    ));
}

/// A thread that asks something of the desk and is then held up for good, its answer
/// never fetched, holds up neither the clock nor the others' asks.
#[test]
fn a_thread_that_never_fetches_its_answer_holds_up_nobody() {
    let c = small("answer left");
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        || c.shared.mail.taken()
    ));
    // (Posted by hand, as a thread stopped between its ask and its look for the answer.)
    let _left = loop {
        match c.shared.mail.post(Ask::ResetLoudness) {
            Ok(ticket) => break ticket,
            Err(_) => std::thread::sleep(Duration::from_micros(100)),
        }
    };
    for step in 0..20 {
        let fader = -20.0 + step as f32;
        change_settings(&c.shared, false, |s| {
            s.channels[0].fader = fader;
            Ok(())
        })
        .expect("changed");
        assert_eq!(c.settings().channels[0].fader, fader);
    }
    assert!(c.shared.clock_beat.alive(Duration::from_secs(1)));
}

/// Waits until `c`'s clock runs its blocks.
fn clock_runs(c: &Console) {
    let runs = || c.shared.mail.taken();
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        runs
    ));
}

/// The clock's thread ends with an ask in hand, before it does it or right after: whoever
/// asked is told to try again, soon, and nobody asks it a second time for them. The clock
/// that starts again shows it done or not done at all, and takes the next ask.
#[test]
fn an_ask_that_goes_with_the_clocks_thread_is_answered_and_not_done_twice() {
    use crate::desk::RoundTrip;
    for done in [false, true] {
        let c = small("ask lost");
        clock_runs(&c);
        let test = || Ask::RoundTrip {
            output: 1,
            input: 1,
            told: Ok(()),
        };
        let is_it = |a: &Ask| matches!(a, Ask::RoundTrip { .. });
        asks::TestCrash::set(&c.shared, is_it, done);
        let asked = Instant::now();
        let answer = asks::ask(&c.shared, test()).map(|_| ());
        assert!(asked.elapsed() < Duration::from_secs(5), "bounded");
        let told = answer.map_err(String::from);
        assert_eq!(told, Err(asks::CLOCK_ENDED.to_owned()), "done: {done}");
        clock_runs(&c);
        assert_eq!(c.shared.clock_beat.restarts(), 1);
        {
            let t = c.shared.test_crash.lock_ok();
            assert_eq!((t.began, t.did), (1, usize::from(done)));
        }
        // In force, or not at all: as asked again shows, by the clock that runs now.
        let before = c.shared.mail.count();
        assert!(asks::ask(&c.shared, Ask::ResetLoudness).is_ok());
        let begun = asks::seen(&c.shared).round_trip != RoundTrip::Idle;
        assert_eq!(begun, done);
        assert!(c.shared.mail.count() > before, "by the clock");
        assert!(c.shared.clock_beat.alive(Duration::from_secs(1)));
    }
}

/// A setting whose change goes with the clock's thread is in force all the same when the
/// command returns (it holds the whole of it, so it is put in force again), on the desk as
/// in what is said of it; the changes after it arrive too.
#[test]
fn a_setting_is_in_force_though_the_clock_ended_with_it() {
    for done in [false, true] {
        let c = small("setting kept");
        clock_runs(&c);
        let is_it = |a: &Ask| matches!(a, Ask::Settings { .. });
        asks::TestCrash::set(&c.shared, is_it, done);
        for (step, fader) in [-12.0, -7.0].into_iter().enumerate() {
            let asked = Instant::now();
            change_settings(&c.shared, false, |s| {
                s.channels[0].fader = fader;
                s.channels[1].fader = fader - 1.0;
                Ok(())
            })
            .expect("changed");
            assert!(asked.elapsed() < Duration::from_secs(5), "bounded");
            let d = c.shared.desk.lock_ok();
            let has = [0, 1].map(|ch| d.settings().channels[ch].fader);
            drop(d);
            assert_eq!(has, [fader, fader - 1.0], "done: {done}, step {step}");
            let said = c.settings();
            assert_eq!(said.channels[0].fader, fader);
            assert_eq!(said.channels[1].fader, fader - 1.0);
            clock_runs(&c);
        }
        assert_eq!(c.shared.clock_beat.restarts(), 1);
    }
}

/// The clock's thread ends with a recording's start in hand: the recording takes the desk's
/// blocks all the same, and its stop still ends it.
#[test]
fn a_recording_started_as_the_clock_ends_records() {
    for done in [false, true] {
        let dir = idn_common::testing::TempDir::new("mixer-record-crash");
        let c = Console::start(ConsoleConfig {
            name: "Record crash test".into(),
            channels: 4,
            inputs: 4,
            mdns: Some(false),
            recordings: Some(dir.path().to_owned()),
            ..Default::default()
        })
        .unwrap();
        clock_runs(&c);
        let is_it = |a: &Ask| matches!(a, Ask::Recorder(Some(_)));
        asks::TestCrash::set(&c.shared, is_it, done);
        c.record_start(Some(vec![1, 2]), Some("Take")).unwrap();
        let at = || {
            let r = c.shared.recorder.lock_ok();
            r.as_ref().map_or(0, crate::record::Recorder::position)
        };
        let grows = || at() >= 4_800;
        assert!(idn_common::testing::wait_until(
            Duration::from_secs(20),
            grows
        ));
        let st = c.record_stop().unwrap();
        assert!(st["seconds"].as_f64().unwrap() >= 0.1, "{st}");
        assert!(st["error"].is_null(), "{st}");
        assert!(c.shared.beside.lock_ok().recorder.is_none());
        assert_eq!(c.shared.clock_beat.restarts(), 1);
    }
}

/// Threads that hold what the state and the panels read of a recording, a soundcheck and a
/// set list for a long time hold up no block of the desk.
#[test]
fn who_holds_the_recorders_places_holds_up_no_block() {
    let c = small("places held");
    clock_runs(&c);
    let sh = &c.shared;
    let (_recorder, _soundcheck) = (sh.recorder.lock_ok(), sh.soundcheck.lock_ok());
    let (_player, _live) = (sh.player.lock_ok(), sh.live.lock_ok());
    let _seen = sh.seen.lock_ok();
    let before = sh.behind.samples_run();
    let ran = || sh.behind.samples_run() >= before + 48_000 / 5;
    assert!(idn_common::testing::wait_until(
        Duration::from_secs(20),
        ran
    ));
}
