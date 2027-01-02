//! The typed commands' tests: names, bodies and parsing match the dispatcher, the schema.

use super::*;
use std::collections::BTreeSet;

/// The names the dispatcher matches: its arms at the match's own level.
fn dispatched() -> BTreeSet<String> {
    let src = include_str!("../commands.rs");
    let start = src.find("match cmd {").expect("the dispatcher");
    let end = start
        + src[start..]
            .find("other => Err(format!(\"no command")
            .expect("its end");
    // The arms sit one level in from `match cmd {` (its line's indent + 4).
    let line_start = src[..start].rfind('\n').map_or(0, |i| i + 1);
    let indent = start - line_start + 4;
    let mut names = BTreeSet::new();
    for line in src[start..end].lines() {
        let t = line.trim_start();
        if line.len() - t.len() != indent || !t.starts_with('"') {
            continue;
        }
        let head = t.split("=>").next().unwrap_or("");
        let head = head.split(" if ").next().unwrap_or("");
        for alt in head.split('|') {
            let alt = alt.trim().trim_matches('"');
            assert!(!alt.is_empty(), "{line}");
            names.insert(alt.to_owned());
        }
    }
    names
}

/// The variants' names, from the schema (each variant's `cmd` constant).
fn variants() -> BTreeSet<String> {
    fn walk(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(o) => {
                if let Some(c) = o.get("properties").and_then(|p| p.get("cmd")) {
                    if let Some(s) = c["const"].as_str() {
                        out.insert(s.to_owned());
                    }
                    for s in c["enum"].as_array().into_iter().flatten() {
                        out.insert(s.as_str().unwrap_or("").to_owned());
                    }
                }
                o.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(&schema(), &mut out);
    out
}

#[test]
fn typed_commands_are_the_dispatchers() {
    let d = dispatched();
    assert!(d.len() >= 30, "{d:?}");
    assert_eq!(d, variants());
}

/// What runs while the desk is locked, whole: a command let through a locked desk is added
/// here with care (it changes nothing of the desk's sound but what a service needs).
#[test]
fn these_commands_alone_run_on_a_locked_desk() {
    let run: Vec<String> = variants()
        .into_iter()
        .filter(|c| crate::engine::works_locked(c))
        .collect();
    let mut want = [
        "lock",
        "iem_mix",
        "identify_input",
        "identify_receiver",
        "latency_test",
        "osc_clients",
        "record_marker",
        "marker_add",
        "marker_set",
        "marker_delete",
        "player_load",
        "player_play",
        "player_pause",
        "player_stop",
        "player_next",
        "player_jump",
        "player_loop",
        "player_count_in",
        "recording_desk",
        "peaks_make",
        "moves",
        "edit_get",
        "edit_history",
    ];
    want.sort_unstable();
    assert_eq!(run, want);
}

/// One of every variant.
fn samples() -> Vec<Command> {
    let name = || "A".to_owned();
    let p = || one("name", json!("X"));
    vec![
        Command::Starter { name: name() },
        Command::PluginsScan {},
        Command::Route {
            receiver: name(),
            changes: vec![RouteChange {
                ch: 3,
                tx: None,
                tx_ch: None,
            }],
        },
        Command::ReceiverLatency {
            receiver: name(),
            ms: None,
        },
        Command::IdentifyInput {
            input: 3,
            seconds: Some(20),
            tone: None,
        },
        Command::IdentifyReceiver {
            output: Some("e1".into()),
            receiver: None,
            seconds: None,
            tone: Some(true),
        },
        Command::Lock { on: None },
        Command::Group {
            group: 1,
            patch: p(),
        },
        Command::Matrix {
            matrix: 2,
            patch: p(),
        },
        Command::Fx { fx: 3, patch: p() },
        Command::MuteGroup {
            group: 1,
            name: None,
            on: Some(true),
            color: Some("#ff8800".into()),
        },
        Command::Talkback(TalkbackPatch {
            channel: Some(8),
            level: Some(-6.0),
            aux: Some(vec![Some(true), None]),
            dim_main: Some(-10.0),
            to_iem: Some(true),
            iem_mixes: Some(vec!["bass".into()]),
            iem_db: Some(-3.0),
            iem_dim_db: Some(-12.0),
            ..Default::default()
        }),
        Command::Button {
            button: 1,
            label: Some("Mute 1".into()),
            action: Some("mute:1".into()),
        },
        Command::Press { button: 2 },
        Command::ClearSolo {},
        Command::LoudnessReset {},
        Command::FeedbackClear {
            bus: None,
            group: None,
            matrix: None,
            fx: None,
        },
        Command::FeedbackClear {
            bus: Some(BusRef::Aux(2)),
            group: None,
            matrix: None,
            fx: None,
        },
        Command::DenoiseLearn {
            strip: Strip::Channel(1),
            step: LearnStep::Start,
        },
        Command::DenoiseLearn {
            strip: Strip::Bus(BusRef::Named(BusName::Stream)),
            step: LearnStep::Clear,
        },
        Command::RecordStart {
            channels: None,
            name: None,
            wait: None,
        },
        Command::RecordStop { wait: Some(false) },
        Command::RecordMarker {
            name: Some("Sermon".into()),
            color: None,
            kind: Some("sermon".into()),
            data: Some(json!({"item": 7})),
            ago_ms: Some(1500),
        },
        Command::MarkerAdd {
            recording: "Sunday".into(),
            at: 12.5,
            name: None,
            color: Some("#ff8800".into()),
            kind: None,
            data: None,
        },
        Command::MarkerSet {
            recording: "Sunday".into(),
            id: 2,
            name: Some("Verse 1".into()),
            color: None,
            kind: None,
            data: Some(json!({"song": "Amazing Grace"})),
            at: Some(30.0),
        },
        Command::MarkerDelete {
            recording: "Sunday".into(),
            id: 2,
        },
        Command::RecordingDesk {
            recording: "Sunday".into(),
            end: Some(true),
        },
        Command::SnapshotFromRecording {
            recording: "Sunday".into(),
            name: "As Sunday".into(),
            end: None,
            include_iem: Some(false),
        },
        Command::PeaksMake {
            recording: "Sunday".into(),
        },
        Command::RecordingMove {
            recording: "Sunday".into(),
            to: "library".into(),
        },
        Command::RecordingRename {
            recording: "Sunday".into(),
            name: "Sunday early".into(),
        },
        Command::RecordingDelete {
            recording: "Sunday".into(),
        },
        Command::Moves {
            recording: "Sunday".into(),
            from: Some(60.0),
            to: None,
            channel: Some(3),
            control: Some("fader".into()),
            version: Some("podcast".into()),
        },
        Command::MovesSet {
            recording: "Sunday".into(),
            changes: vec![crate::record::moves::MoveChange {
                at: None,
                at_s: Some(61.5),
                set: json!({"channels": {"2": {"fader": -6.0}}}),
                release: vec!["channels.3.fader".into()],
            }],
            replace: Some(crate::record::moves::MovesSpan {
                from: 60.0,
                to: 90.0,
                channel: Some(3),
                control: Some("fader".into()),
            }),
            version: None,
        },
        Command::MixOpen {
            name: Some("podcast".into()),
            store: Some("library".into()),
        },
        Command::MixDelete {
            recording: "Sunday".into(),
            name: "podcast".into(),
        },
        Command::MixStore {
            recording: Some("Sunday".into()),
            name: "podcast".into(),
            to: "library".into(),
            replace: Some(false),
        },
        Command::Edit(EditStep {
            ops: vec![json!({"op": "split", "at_s": 12.5, "lanes": "all", "snap": "zero"})],
            description: Some("Cut the welcome".into()),
            rev: Some(41),
            ..Default::default()
        }),
        Command::EditOpen {
            name: Some("podcast".into()),
            store: Some("library".into()),
        },
        Command::EditGet {
            name: None,
            lanes: json!(["all", 2]),
            from: None,
            to: None,
            from_s: Some(60.0),
            to_s: Some(90.0),
        },
        Command::EditUndo { steps: Some(2) },
        Command::EditRedo { steps: None },
        Command::EditHistory {},
        Command::EditCopy {
            from: "podcast".into(),
            to: "short".into(),
        },
        Command::EditRename {
            from: "short".into(),
            to: "clip".into(),
        },
        Command::EditDelete {
            name: "clip".into(),
        },
        Command::EditStore {
            name: "podcast".into(),
            to: "library".into(),
            replace: None,
        },
        Command::MovesPlay { on: true },
        Command::MovesRecord { on: false },
        Command::MovesIgnore {
            channel: Some(3),
            control: None,
            on: true,
        },
        Command::Soundcheck { name: None },
        Command::SoundcheckTransport(Transport::Play),
        Command::SoundcheckTransport(Transport::Loop { on: Some(false) }),
        Command::SoundcheckLoop {
            from: json!(12.5),
            to: json!({"marker": 3}),
            speed: Some(0.75),
            on: None,
        },
        Command::SoundcheckLive {
            n: 1,
            live: Some(false),
        },
        Command::Render(RenderAsk {
            recording: Some("Sunday".into()),
            from: json!(12.5),
            to: json!({"marker": 3}),
            what: json!(["main", {"bus": 2}, "stems"]),
            format: json!({"type": "mp3", "kbps": 192}),
            loudness: json!({"lufs": -16}),
            fades: json!({"out_s": 2}),
            tags: json!({"title": "Sunday"}),
            chapters: Some(true),
            store: Some("library".into()),
            edit: json!("podcast"),
            ..Default::default()
        }),
        Command::RenderCancel { id: None },
        Command::PlayerLoad {
            tracks: vec!["Opener".into(), "Closer".into()],
        },
        Command::PlayerPlay {
            track: Some("Opener".into()),
            section: Some("Chorus 1".into()),
        },
        Command::PlayerPause {},
        Command::PlayerStop { fade_s: Some(2.0) },
        Command::PlayerNext {},
        Command::PlayerJump {
            section: "Bridge".into(),
            now: Some(true),
        },
        Command::PlayerLoop {
            section: None,
            on: true,
        },
        Command::PlayerCountIn { bars: 2 },
        Command::PlayerPatch {
            role: "click".into(),
            channel: Some(31),
        },
        Command::Output {
            out: 1,
            source: Some("bus:1".into()),
            delay: Some(10.0),
        },
        Command::Desk(DeskPatch {
            solo_afl: Some(true),
            auto_park: Some(false),
            duckers: Some(vec![json!({"on": true}), Value::Null]),
            afv: Some(AfvPatch {
                on: Some(true),
                fade: Some(500.0),
                ..Default::default()
            }),
            rate: Some(Rate::Text(String::new())),
            x32: Some(X32Patch {
                address: Some("auto".into()),
            }),
            iem_control: Some(true),
            iem_meter_hz: Some(10),
            iem_frame_ms: Some(5.0),
            feedback: Some(FeedbackPatch {
                notch_db: Some(6.0),
                notch_hold_s: Some(0.0),
                ..Default::default()
            }),
            record_format: Some("pcm24".into()),
            recordings_place: Some("folder".into()),
            edit_history_max: Some(200),
            edit_cut_fade_ms: Some(10),
            osc_client_keep_s: Some(600),
            behind_ms: Some(2.5),
            level_ramp_ms: Some(5.0),
            clock_held_max: Some(10),
            clock_restarted_keep_s: Some(120),
            sound_missing_clear_s: Some(30),
            record_gap_max_s: Some(120),
            record_buffer_s: Some(10),
            record_buffer_mb: Some(1024),
            record_late_s: Some(5.0),
            record_late_clear_s: Some(60),
            plugins_run_without_failed: Some(true),
            plugins_sleep: Some(false),
            plugins_sleep_after_s: Some(20.0),
            plugins_over_share: Some(0.25),
            ..Default::default()
        }),
        Command::Preamp {
            n: 1,
            gain_db: Some(24.0),
            phantom: None,
            invert: Some(false),
        },
        Command::PresetSave { name: name(), n: 1 },
        Command::PresetLoad { name: name(), n: 2 },
        Command::PresetDelete { name: name() },
        Command::ChannelCount { n: 16 },
        Command::Restart {},
        Command::LatencyTest {
            output: 1,
            input: 1,
        },
        Command::OscClients {},
        Command::ChannelReset { n: 3 },
        Command::CopyChannel { from: 1, n: 2 },
        Command::Channel { n: 1, patch: p() },
        Command::Channels {
            n: vec![1, 3],
            patch: one("mute", json!(true)),
        },
        Command::Bus {
            bus: BusRef::Named(BusName::Headphones),
            patch: p(),
        },
        Command::Dca {
            dca: 1,
            name: None,
            fader: Some(-6.0),
            mute: None,
            color: None,
        },
        Command::SnapshotSave {
            name: name(),
            include_iem: Some(true),
        },
        Command::IemMixAdd {
            name: name(),
            id: None,
        },
        Command::IemMix {
            id: "drums".into(),
            name: None,
            master_db: Some(-3.0),
            channels: Some(
                [
                    (
                        "3".to_owned(),
                        Some(IemSendPatch {
                            level_db: Some(-6.0),
                            ..Default::default()
                        }),
                    ),
                    ("4".to_owned(), None),
                ]
                .into(),
            ),
        },
        Command::IemMixDelete { id: "drums".into() },
        Command::Send {
            n: 2,
            bus: SendBus::Aux(5),
            level: Some(-10.0),
            on: Some(true),
            pan: None,
            pre: None,
        },
        Command::Send {
            n: 1,
            bus: SendBus::Named(SendBusName::Stream),
            level: Some(-3.0),
            on: None,
            pan: None,
            pre: None,
        },
        Command::EndpointAdd {
            name: "PA".into(),
            outputs: Some(vec![1, 2]),
            bus: None,
        },
        Command::EndpointAdd {
            name: "Lobby".into(),
            outputs: None,
            bus: Some(BusRef::Named(BusName::Main)),
        },
        Command::Endpoint {
            id: "e1".into(),
            name: Some("Main PA".into()),
            outputs: None,
            bus: Some(BusRef::Aux(2)),
        },
        Command::EndpointRemove { id: "e1".into() },
        Command::SnapshotRecall {
            name: name(),
            scope: Some(SnapshotScope {
                channels: Some(ScopeChannels::All(false)),
                ..Default::default()
            }),
            fade_s: Some(2.0),
        },
        Command::SnapshotOrder {
            names: vec![name()],
        },
        Command::SnapshotDelete { name: name() },
        Command::SwitcherInputs { on: None },
        Command::SwitcherInput {
            name: name(),
            on: Some(false),
        },
        Command::SwitcherFeed {
            name: name(),
            bus: Some("main".into()),
        },
        Command::Insert {
            strip: Strip::Channel(1),
            op: InsertOp::Add {
                key: "clap:x#y".into(),
                name: None,
                at: Some(0),
            },
        },
        Command::Insert {
            strip: Strip::Group(2),
            op: InsertOp::Bypass { index: 0, on: true },
        },
        Command::Insert {
            strip: Strip::Fx(1),
            op: InsertOp::Remove { index: 1 },
        },
        Command::Insert {
            strip: Strip::Fx(1),
            op: InsertOp::Sleep {
                index: 0,
                when_silent: Some(true),
            },
        },
        Command::PluginSet {
            strip: Strip::Matrix(1),
            index: 0,
            param: 1,
            value: 1.0,
        },
        Command::PluginWindow {
            strip: Strip::Bus(BusRef::Aux(3)),
            index: 0,
            open: None,
            parent: Some("x11:42".into()),
        },
    ]
}

/// Every variant back from `{"cmd": name, "body": body()}` (a JSON client's form, `{}`
/// bodies included), and the samples cover every variant.
#[test]
/// One command path (refactor 4): every typed command reaches a handler of the
/// desk's (none falls to "no command"), and a name the types don't know is refused
/// before it runs.
fn every_typed_command_has_a_handler() {
    // (`record_start` records: into a folder of the test's, not the working one.)
    let dir = idn_common::testing::TempDir::new("mixer-typed-rec");
    let c = crate::Console::start(crate::ConsoleConfig {
        name: "Typed test".into(),
        channels: 8,
        mdns: Some(false),
        recordings: Some(dir.path().to_owned()),
        ..Default::default()
    })
    .unwrap();
    for cmd in samples() {
        // (Restart would end the test's process under a supervisor; it isn't one.)
        if let Err(e) = c.command(cmd.name(), &cmd.body()) {
            assert!(!e.starts_with("no command"), "{}: {e}", cmd.name());
        }
    }
    assert_eq!(
        c.command("frobnicate", &json!({})).unwrap_err(),
        "no such command \"frobnicate\""
    );
    assert!(
        c.command("channel", &json!({"n": "one"}))
            .unwrap_err()
            .starts_with("channel:")
    );
    drop(c);
}

#[test]
fn typed_every_variant_round_trips() {
    let mut names = BTreeSet::new();
    for c in samples() {
        names.insert(c.name().to_owned());
        let wire = json!({"cmd": c.name(), "body": c.body()});
        let back: Command =
            serde_json::from_value(wire.clone()).unwrap_or_else(|e| panic!("{wire}: {e}"));
        assert_eq!(back, c, "{wire}");
    }
    assert_eq!(names, variants());
}

#[test]
fn typed_round_trips() {
    let cases = [
        (
            Command::Channel {
                n: 1,
                patch: json!({"fader": -10.0, "mute": true})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            json!({"n": 1, "fader": -10.0, "mute": true}),
        ),
        (
            Command::Bus {
                bus: BusRef::Named(BusName::Main),
                patch: one("fader", json!(-3.0)),
            },
            json!({"bus": "main", "fader": -3.0}),
        ),
        (
            Command::Bus {
                bus: BusRef::Aux(2),
                patch: one("mute", json!(true)),
            },
            json!({"bus": 2, "mute": true}),
        ),
        (Command::ClearSolo {}, json!({})),
        (Command::Lock { on: Some(false) }, json!({"on": false})),
        (
            Command::RecordStart {
                channels: Some(vec![1, 2]),
                name: Some("Sunday".into()),
                wait: None,
            },
            json!({"channels": [1, 2], "name": "Sunday"}),
        ),
        (
            Command::SoundcheckTransport(Transport::Locate {
                seconds: Some(12.5),
            }),
            json!({"action": "locate", "seconds": 12.5}),
        ),
        (
            Command::SnapshotRecall {
                name: "Sermon".into(),
                scope: Some(SnapshotScope {
                    channels: Some(ScopeChannels::List(vec![1, 3])),
                    buses: Some(false),
                    outputs: None,
                    parts: None,
                }),
                fade_s: None,
            },
            json!({"name": "Sermon", "scope": {"channels": [1, 3], "buses": false}}),
        ),
        (
            Command::Insert {
                strip: Strip::Bus(BusRef::Named(BusName::Main)),
                op: InsertOp::Move { index: 0, to: 2 },
            },
            json!({"bus": "main", "op": "move", "index": 0, "to": 2}),
        ),
        (
            Command::PluginSet {
                strip: Strip::Channel(4),
                index: 1,
                param: 7,
                value: 0.5,
            },
            json!({"channel": 4, "index": 1, "param": 7, "value": 0.5}),
        ),
        (
            Command::Desk(DeskPatch {
                automix: Some(true),
                block: Some(64),
                rate: Some(Rate::Hz(96000)),
                output_delay: Some(vec![None, Some(5.0)]),
                ..Default::default()
            }),
            json!({"automix": true, "block": 64, "rate": 96000, "output_delay": [null, 5.0]}),
        ),
        (
            Command::Route {
                receiver: "Mixer".into(),
                changes: vec![RouteChange {
                    ch: 0,
                    tx: Some("B (Mic)".into()),
                    tx_ch: Some(1),
                }],
            },
            json!({"receiver": "Mixer", "changes": [{"ch": 0, "tx": "B (Mic)", "tx_ch": 1}]}),
        ),
    ];
    for (c, body) in cases {
        assert_eq!(c.body(), body, "{c:?}");
        let back: Command = serde_json::from_value(json!({"cmd": c.name(), "body": body})).unwrap();
        assert_eq!(back, c);
        // name() agrees with serde's tag.
        assert_eq!(serde_json::to_value(&c).unwrap()["cmd"], c.name());
    }
}

/// A misspelled field was passed over, and the command did more than asked.
#[test]
fn a_field_a_command_doesnt_have_is_refused() {
    let e = parse("record_start", &json!({"chanels": [1]})).unwrap_err();
    assert_eq!(e, "record_start: no such field \"chanels\"");
    let e = parse(
        "snapshot_recall",
        &json!({"name": "A", "scope": {"bus": true}}),
    )
    .unwrap_err();
    assert!(e.contains("\"scope.bus\""), "{e}");
    let e = parse(
        "route",
        &json!({"receiver": "A", "changes": [{"ch": 1}, {"ch": 2, "txch": 1}]}),
    )
    .unwrap_err();
    assert!(e.contains("\"changes.2.txch\""), "{e}");
    // Given as null it asks for nothing; a value taken in another form is no other field.
    parse("record_start", &json!({"chanels": null, "name": null})).unwrap();
    parse("bus", &json!({"bus": "3", "mute": true})).unwrap();
    parse("talkback", &json!({"iem_mixes": "all"})).unwrap();
}

#[test]
fn typed_commands_run_on_a_console() {
    let c = Console::start(crate::engine::ConsoleConfig {
        name: "Typed test".into(),
        channels: 8,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.run(Command::Channel {
        n: 2,
        patch: one("name", json!("Pastor")),
    })
    .unwrap();
    c.set_fader(2, -10.0).unwrap();
    c.set_mute(3, true).unwrap();
    c.set_bus_fader(BusRef::Named(BusName::Main), -3.0).unwrap();
    let s = c.state();
    let ch = &s["settings"]["channels"];
    assert_eq!(ch[1]["name"], "Pastor");
    assert_eq!(ch[1]["fader"], -10.0);
    assert_eq!(ch[2]["mute"], true);
    assert_eq!(s["settings"]["main"]["fader"], -3.0);
    assert!(
        c.run(Command::Channel {
            n: 99,
            patch: Map::new()
        })
        .is_err()
    );
    assert!(schema()["$schema"].is_string());
}

#[test]
fn the_typed_meters_say_what_the_json_meters_say() {
    use crate::desk::{BUS_STRIPS, STREAM_STRIP};
    let c = Console::start(crate::engine::ConsoleConfig {
        name: "Typed meters".into(),
        channels: 8,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.run(Command::Bus {
        bus: BusRef::Aux(2),
        patch: one("loudness", json!(true)),
    })
    .unwrap();
    // A few blocks, so the meters are filled.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let (v, j) = (c.meters_view(), c.meters());
    let near = |a: f32, b: &Value| (f64::from(a) - b.as_f64().unwrap()).abs() < 3.0;
    assert_eq!(v.channels.len(), j["ch"].as_array().unwrap().len());
    assert_eq!(v.outputs.len(), j["out"].as_array().unwrap().len());
    assert_eq!(v.buses.len(), BUS_STRIPS);
    assert_eq!(j["bus_lufs"].as_array().unwrap().len(), BUS_STRIPS);
    for (i, ch) in v.channels.iter().enumerate() {
        assert!(near(ch.input.peak, &j["ch"][i][0]), "channel {i}");
        assert!(near(ch.output.rms, &j["ch"][i][3]), "channel {i}");
    }
    // The strips in the meters' order, named as the commands name them.
    assert_eq!(v.buses[0].name, "main");
    assert_eq!(v.buses[2].name, "aux 2");
    assert_eq!(v.buses[STREAM_STRIP].name, "stream");
    assert_eq!(v.buses[BUS_STRIPS - 1].name, "headphones");
    // Loudness where it is metered: main and stream always, aux 2 turned on, no other.
    for (k, b) in v.buses.iter().enumerate() {
        let metered = k == 0 || k == 2 || k == STREAM_STRIP;
        assert_eq!(b.loudness.is_some(), metered, "{}", b.name);
        assert_eq!(!j["bus_lufs"][k].is_null(), metered, "{}", b.name);
    }
    assert_eq!(v.bus("aux 2").map(|b| b.late), Some(0));
    assert_eq!(v.buses[0].loudness, Some(v.main));
}

/// Each typed level is its own channel's and its own reading: with a loud and a quiet
/// channel, the loud one's fader down, no level is another's.
#[test]
fn the_typed_meters_tell_the_channels_and_the_readings_apart() {
    let c = Console::start(crate::engine::ConsoleConfig {
        name: "Typed levels".into(),
        channels: 8,
        mdns: Some(false),
        ..Default::default()
    })
    .unwrap();
    c.set_fader(1, -30.0).unwrap();
    // Sines of 100 Hz (whole ones in the 20 ms fed at a time): the peak 3 dB over the RMS.
    let tone = |level: f32| -> Vec<f32> {
        (0..960)
            .map(|i| level * (std::f32::consts::TAU * i as f32 / 480.0).sin())
            .collect()
    };
    let block = [tone(0.5), tone(0.05)];
    let near = |a: f32, b: f32| (a - b).abs() < 1.0;
    idn_common::testing::wait_for(
        "the levels of both channels",
        std::time::Duration::from_secs(20),
        || {
            c.feed("tones", 1, 48_000, &block).unwrap();
            let v = c.meters_view();
            let ch = &v.channels;
            // −6 and −26 dBFS in, −36 and −26 out (each side at the pan's centre, lower).
            near(ch[0].input.peak, -6.0)
                && near(ch[0].input.rms, -9.0)
                && near(ch[1].input.peak, -26.0)
                && near(ch[1].input.rms, -29.0)
                && near(ch[0].output.peak - ch[0].output.rms, 3.0)
                && near(ch[1].output.peak - ch[0].output.peak, 10.0)
        },
    );
}

#[test]
fn the_typed_routing_reads_the_matrix() {
    use idn_open_protocol::node::routing::{DelayMode, RoutePlayout, matrix_json, with_playout};
    use idn_open_protocol::xml::Element;
    let route = Element::new("route")
        .with_attr("ch", "3")
        .with_attr("tx", "STAGE (Stage box)")
        .with_attr("tx_ch", "0")
        .with_attr("state", "playing")
        .with_attr("sig", "1")
        .with_attr("via", "multicast");
    let playout = RoutePlayout {
        mode: DelayMode::Set(8),
        delay_ms: 8.0,
        needs_ms: 9.25,
        missing_samples: 960,
        ..Default::default()
    };
    let route = with_playout(route, &playout);
    let status = Element::new("status")
        .with_child(
            Element::new("audio_tx")
                .with_attr("name", "Desk out")
                .with_attr("channels", "8")
                .with_attr("labels", "Main L, Main R"),
        )
        .with_child(
            Element::new("audio_rx")
                .with_attr("name", "Desk")
                .with_attr("channels", "32")
                .with_attr("latency_ms", "10")
                .with_child(route)
                // A route not yet connected: nothing but its ends.
                .with_child(
                    Element::new("route")
                        .with_attr("ch", "4")
                        .with_attr("tx", "STAGE (Stage box)")
                        .with_attr("tx_ch", "1"),
                ),
        );
    let v: views::RoutingView = serde_json::from_value(json!({
        "audio": matrix_json(&status, "FOH"),
        "desk": {"receiver": "Desk", "transmitter": "Desk out"},
        "network": [{"name": "STAGE (Stage box)", "channels": 16, "found_by": "site"},
                    {"name": "ELSEWHERE (x)", "channels": null,
                     "found_by": "local_network"}],
    }))
    .unwrap();
    assert_eq!(v.desk.receiver, "Desk");
    let by: Vec<&str> = v.network.iter().map(|s| s.found_by.as_str()).collect();
    assert_eq!(by, ["site", "local_network"]);
    let tx = &v.audio.transmitters[0];
    assert_eq!(
        (tx.name.as_str(), tx.channels, tx.machine.as_str()),
        ("Desk out", 8, "FOH")
    );
    assert_eq!(tx.labels, ["Main L", "Main R"]);
    let rx = &v.audio.receivers[0];
    assert_eq!(
        (rx.name.as_str(), rx.channels, rx.latency_ms),
        ("Desk", 32, Some(10))
    );
    let r = &rx.routes[0];
    assert_eq!(
        (r.ch, r.tx.as_str(), r.tx_ch),
        (Some(3), "STAGE (Stage box)", Some(0))
    );
    assert!(r.signal);
    assert_eq!(r.via.as_deref(), Some("network"));
    assert_eq!(r.cast.as_deref(), Some("multicast"));
    // Its playout as the Node's own type, and in the JSON again as it was.
    assert_eq!(r.playout, Some(playout));
    assert_eq!(serde_json::to_value(r).unwrap()["playout"], playout.json());
    let idle = &rx.routes[1];
    assert_eq!(
        (idle.ch, idle.signal, idle.via.as_deref()),
        (Some(4), false, None)
    );
    assert_eq!(idle.playout, None);
    assert_eq!(v.network[0].channels, Some(16));
    assert_eq!(v.network[1].channels, None);
}

/// `talkback`'s mixes as the word "all": every mix, in the typed form as in the plain
/// one; a list is taken as it is.
#[test]
fn talkback_takes_all_for_every_mix() {
    let all = parse("talkback", &json!({"on": true, "iem_mixes": "all"})).unwrap();
    assert!(
        matches!(&all, Command::Talkback(TalkbackPatch { iem_mixes: Some(m), .. }) if m.is_empty())
    );
    let some = parse("talkback", &json!({"iem_mixes": ["drums"]})).unwrap();
    assert!(
        matches!(&some, Command::Talkback(TalkbackPatch { iem_mixes: Some(m), .. }) if m == &["drums"])
    );
    let none = parse("talkback", &json!({"on": false})).unwrap();
    assert!(matches!(
        &none,
        Command::Talkback(TalkbackPatch {
            iem_mixes: None,
            ..
        })
    ));
    assert!(parse("talkback", &json!({"iem_mixes": "some"})).is_err());
}
