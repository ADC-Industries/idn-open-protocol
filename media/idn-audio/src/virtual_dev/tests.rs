use super::*;

#[test]
fn names_and_channel_maps() {
    assert_eq!(node_name("IDN Microphone"), "idn_microphone");
    assert_eq!(node_name("  Booth mic #2 "), "booth_mic_2");
    assert_eq!(channel_map(1), "mono");
    assert_eq!(channel_map(4), "aux0,aux1,aux2,aux3");
}

/// Each sound server's modules and their arguments, as `pactl load-module` is given
/// them.
#[test]
fn module_arguments() {
    let s = |v: &[&str]| v.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    assert_eq!(
        module_args(
            VirtualKind::Microphone,
            true,
            "idn_microphone",
            "IDN Microphone",
            2
        ),
        [s(&[
            "module-null-sink",
            "sink_name=idn_microphone",
            "sink_properties='device.description=\"IDN Microphone\"'",
            "media.class=Audio/Source/Virtual",
            "channel_map=front-left,front-right",
        ])]
    );
    assert_eq!(
        module_args(
            VirtualKind::Microphone,
            false,
            "idn_microphone",
            "IDN Microphone",
            1
        ),
        [
            s(&[
                "module-null-sink",
                "sink_name=idn_microphone_in",
                "sink_properties='device.description=\"IDN Microphone (input)\"'",
                "channel_map=mono",
            ]),
            s(&[
                "module-remap-source",
                "master=idn_microphone_in.monitor",
                "source_name=idn_microphone",
                "source_properties='device.description=\"IDN Microphone\"'",
                "channel_map=mono",
            ]),
        ]
    );
    for pipewire in [true, false] {
        assert_eq!(
            module_args(
                VirtualKind::Speaker,
                pipewire,
                "idn_speaker",
                "IDN Speaker",
                2
            ),
            [s(&[
                "module-null-sink",
                "sink_name=idn_speaker",
                "sink_properties='device.description=\"IDN Speaker\"'",
                "channel_map=front-left,front-right",
            ])]
        );
    }
}

/// A module's argument string read as the sound servers read it: `key=value` pairs
/// split at spaces, a value in `'` or `"` up to the matching quote (to the end when
/// there is none), else up to the next space; a key runs to the next `=`, spaces and
/// all (`pipewire-pulse`'s reading; PulseAudio refuses such a key).
fn read_args(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s;
    loop {
        rest = rest.trim_start();
        let Some(eq) = rest.find('=') else {
            break;
        };
        let key = rest[..eq].to_owned();
        let v = &rest[eq + 1..];
        let (value, after) = match v.chars().next() {
            Some(q @ ('\'' | '"')) => {
                let v = &v[1..];
                v.find(q).map_or((v, ""), |e| (&v[..e], &v[e + 1..]))
            }
            _ => v
                .find(char::is_whitespace)
                .map_or((v, ""), |e| (&v[..e], &v[e..])),
        };
        out.push((key, value.to_owned()));
        rest = after;
    }
    out
}

fn arg(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// A description with spaces comes through both readings whole (the module's
/// arguments, then its properties), every key a plain name, and the PipeWire
/// microphone keeps its media class. The form before is cut at the space, as the lab
/// saw on PipeWire 1.6.2.
#[test]
fn descriptions_with_spaces_come_through_whole() {
    for (kind, pipewire) in [
        (VirtualKind::Microphone, true),
        (VirtualKind::Microphone, false),
        (VirtualKind::Speaker, true),
        (VirtualKind::Speaker, false),
    ] {
        for m in module_args(
            kind,
            pipewire,
            "idn_capture_my_app",
            "IDN capture: My App",
            2,
        ) {
            // (As `pactl` joins them.)
            let line = m[1..].join(" ");
            let args = read_args(&line);
            assert_eq!(args.len(), m.len() - 1, "{line}");
            for (k, _) in &args {
                assert!(!k.contains([' ', '"', '\'']), "{k:?} in {line}");
            }
            let props = arg(&args, "sink_properties")
                .or_else(|| arg(&args, "source_properties"))
                .expect("properties");
            let d = arg(&read_args(&props), "device.description").expect("description");
            assert!(
                d == "IDN capture: My App" || d == "IDN capture: My App (input)",
                "{d:?} from {line}"
            );
            assert_eq!(
                arg(&args, "media.class").as_deref(),
                (kind == VirtualKind::Microphone && pipewire).then_some("Audio/Source/Virtual"),
                "{line}"
            );
        }
    }
    let before = read_args(
        "sink_name=idn_microphone sink_properties=device.description=\"IDN Microphone\" media.class=Audio/Source/Virtual",
    );
    let props = arg(&before, "sink_properties").expect("properties");
    assert_eq!(
        arg(&read_args(&props), "device.description").as_deref(),
        Some("IDN")
    );
    assert_eq!(arg(&before, "media.class"), None);
}

fn vars(p: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
    p.iter().map(|(k, v)| (*k, (*v).to_owned())).collect()
}

/// The aim for each kind, both sound servers' variables, as `aim()` set them one
/// server at a time before.
#[test]
fn the_aim_for_each_kind() {
    assert_eq!(
        aim_env(VirtualKind::Microphone, "idn_microphone"),
        vars(&[
            ("PIPEWIRE_NODE", "idn_microphone"),
            ("PULSE_SINK", "idn_microphone_in"),
        ])
    );
    assert_eq!(
        aim_env(VirtualKind::Speaker, "idn_speaker"),
        vars(&[
            ("PIPEWIRE_NODE", "idn_speaker"),
            ("PIPEWIRE_PROPS", "{ stream.capture.sink=true }"),
            ("PULSE_SOURCE", "idn_speaker.monitor"),
        ])
    );
    // Every variable set is one the tools' commands are kept from.
    for kind in [VirtualKind::Microphone, VirtualKind::Speaker] {
        for (k, _) in aim_env(kind, "x") {
            assert!(AIM_VARS.contains(&k), "{k}");
        }
    }
}

/// A tool's command has every variable of the aim taken out (its own alone).
#[test]
fn tools_run_without_the_aim() {
    let mut c = Command::new("pactl");
    without_aim(&mut c);
    let removed: Vec<String> = c
        .get_envs()
        .filter(|(_, v)| v.is_none())
        .map(|(k, _)| k.to_string_lossy().into_owned())
        .collect();
    for k in AIM_VARS {
        assert!(removed.iter().any(|r| r == k), "{k}: {removed:?}");
    }
}

/// A device is made only where the process is aimed: every variable as the aim has
/// it; one unset or for another device is said.
#[test]
fn a_device_needs_the_aim_at_it() {
    let env = |set: Vec<(&'static str, String)>| {
        move |k: &str| {
            set.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| OsString::from(v))
        }
    };
    let mic = aim_env(VirtualKind::Microphone, "idn_microphone");
    assert_eq!(
        aim_mismatch(VirtualKind::Microphone, "idn_microphone", env(mic.clone())),
        None
    );
    let e = aim_mismatch(VirtualKind::Microphone, "booth_mic", env(mic)).expect("said");
    assert!(
        e.contains("PIPEWIRE_NODE") && e.contains("booth_mic"),
        "{e}"
    );
    let e = aim_mismatch(VirtualKind::Speaker, "idn_speaker", env(Vec::new())).expect("said");
    assert!(e.contains("unset"), "{e}");
    // A speaker's aim is not a microphone's.
    let spk = aim_env(VirtualKind::Speaker, "idn_speaker");
    assert!(aim_mismatch(VirtualKind::Microphone, "idn_speaker", env(spk)).is_some());
}

/// Frames cut by a read are carried over and completed by the next: 3-channel float
/// frames fed in pieces of odd sizes come out whole, every sample in order.
#[test]
fn frames_cut_by_a_read_are_carried_to_the_next() {
    let samples: Vec<f32> = (0..300).map(|i| i as f32 - 150.5).collect();
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let frame = 12;
    let mut buf = vec![0u8; 8 * frame];
    let (mut have, mut at) = (0usize, 0usize);
    let (mut out, mut got) = (Vec::new(), Vec::new());
    for &n in [1usize, 7, 13, 5, 11, 64, 3, 1, 29, 2, 23].iter().cycle() {
        if at >= bytes.len() {
            break;
        }
        let n = n.min(bytes.len() - at).min(buf.len() - have);
        buf[have..have + n].copy_from_slice(&bytes[at..at + n]);
        at += n;
        have = whole_frames(&mut buf, have + n, frame, &mut out);
        assert!(have < frame, "{have} bytes carried");
        assert_eq!(out.len() % 3, 0, "whole frames only");
        got.extend_from_slice(&out);
    }
    assert_eq!(have, 0);
    assert_eq!(got, samples);
    // Less than a frame: nothing yet, all of it kept.
    buf[..5].copy_from_slice(&bytes[..5]);
    assert_eq!(whole_frames(&mut buf, 5, frame, &mut out), 5);
    assert!(out.is_empty());
    assert_eq!(&buf[..5], &bytes[..5]);
}

#[test]
fn parecs_command_line() {
    assert_eq!(
        parec_args(48000, 2, 128),
        [
            "--device=@DEFAULT_MONITOR@",
            "--raw",
            "--format=float32le",
            "--rate=48000",
            "--channels=2",
            "--latency=1024",
            "--client-name=IDN",
            "--stream-name=IDN desktop sound",
        ]
    );
    assert!(parec_args(44100, 1, 512).contains(&"--latency=2048".to_owned()));
}

/// A capture's work with nothing correcting (no clock in a test), its state.
fn work(channels: usize) -> (Work, Arc<State>) {
    use idn_open_protocol::audio::{resample::Rate, servo::Servo};
    let state = Arc::new(State {
        health: Default::default(),
        live: Default::default(),
        stats: Mutex::new(crate::CaptureStats::default()),
    });
    let mut rate = Rate::new(48000, 48000, channels, 128, 0.002).unwrap();
    rate.allow_through(true);
    rate.set_through(true);
    let w = Work::new(
        rate,
        Servo::new(0.0),
        channels,
        channels,
        48000,
        Box::new(|_: &mut idn_open_protocol::api::AudioBlock, _: i64, _| {}),
        state.clone(),
    );
    (w, state)
}

fn sh(script: &str) -> Command {
    let mut c = Command::new("sh");
    c.args(["-c", script]);
    c
}

/// The tool missing: said, with what is needed.
#[test]
fn a_missing_tool_is_said() {
    let (w, st) = work(2);
    let cmd = Command::new("idn-no-such-tool-7f3a");
    let e = DesktopSound::start_with(cmd, 2, 128, w, st)
        .err()
        .expect("an error");
    assert!(e.to_string().contains("PulseAudio utilities"), "{e}");
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
}

/// A tool that ends at once (the sound server refusing it): an error at start, with
/// its exit and its words.
#[test]
fn an_end_at_start_is_an_error_with_its_words() {
    let (w, st) = work(2);
    let cmd = sh("echo 'Connection failure: Connection refused' >&2; exit 1");
    let e = DesktopSound::start_with(cmd, 2, 128, w, st)
        .err()
        .expect("an error");
    let t = e.to_string();
    assert!(t.contains("Connection refused"), "{t}");
    assert!(t.contains("exit status: 1"), "{t}");
}

/// Sound that comes and then stops by itself: every frame reaches the work, and the
/// end is reported as a device's error.
#[test]
fn sound_then_an_end_is_reported() {
    let (w, st) = work(1);
    // 1000 mono frames of silence, then the tool ends.
    let cmd = sh("head -c 4000 /dev/zero; sleep 0.2; echo 'Stream died' >&2");
    let d = DesktopSound::start_with(cmd, 1, 128, w, st.clone()).expect("started");
    let end = Instant::now() + Duration::from_secs(5);
    while st.stats().errors == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let s = st.stats();
    assert_eq!((s.frames_in, s.errors), (1000, 1));
    let last = st.health.status(s.frames_in, s.errors, None).last_error;
    let last = last.unwrap_or_default();
    assert!(
        last.contains("ended") && last.contains("Stream died"),
        "{last}"
    );
    // Collected (no finished process left behind) while it waits to start it again.
    assert_eq!(d.child_id(), None);
    // Started again after the first wait: its sound comes once more, and its next end
    // is reported too.
    let end = Instant::now() + Duration::from_secs(5);
    while st.stats().errors < 2 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let s = st.stats();
    assert_eq!((s.frames_in, s.errors), (2000, 2));
    // Stopped in the pause: at once, nothing started after.
    let t = Instant::now();
    drop(d);
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(st.stats().frames_in, 2000);
}

/// The tool killed by hand while it runs: the end is reported once,
/// the child collected, and a new one started that brings sound again.
#[test]
fn a_killed_tool_is_started_again() {
    let (w, st) = work(2);
    let d =
        DesktopSound::start_with(sh("exec cat /dev/zero"), 2, 128, w, st.clone()).expect("started");
    let first = d.child_id().expect("running");
    let killed = Command::new("kill")
        .args(["-TERM", &first.to_string()])
        .status()
        .expect("kill runs");
    assert!(killed.success());
    let end = Instant::now() + Duration::from_secs(5);
    let again = loop {
        if let Some(id) = d.child_id().filter(|id| *id != first) {
            break id;
        }
        assert!(Instant::now() < end, "not started again");
        std::thread::sleep(Duration::from_millis(20));
    };
    // The killed one is gone, not left as a finished process waiting to be collected.
    assert!(
        !std::path::Path::new(&format!("/proc/{first}")).exists(),
        "{first} left behind"
    );
    let before = st.stats().frames_in;
    std::thread::sleep(Duration::from_millis(100));
    let s = st.stats();
    assert!(s.frames_in > before, "no sound after the start again");
    assert_eq!(s.errors, 1);
    let last = st.health.status(s.frames_in, s.errors, None).last_error;
    assert!(last.unwrap_or_default().contains("SIGTERM"));
    drop(d);
    assert!(!std::path::Path::new(&format!("/proc/{again}")).exists());
}

/// The waits between starts: 1 s, doubling to 10 s while it keeps ending; from 1 s
/// again after a run that brought sound for long enough, not after a short one or one
/// without sound.
#[test]
fn starts_again_back_off() {
    let mut w = reopen_waits();
    let short = Duration::from_secs(2);
    let secs: Vec<u64> = (0..6)
        .map(|_| reopen_wait(&mut w, short, true).as_secs())
        .collect();
    assert_eq!(secs, [1, 2, 4, 8, 10, 10]);
    assert_eq!(reopen_wait(&mut w, RAN_WELL * 2, false), REOPEN_MOST);
    assert_eq!(reopen_wait(&mut w, RAN_WELL, true), REOPEN_FIRST);
    assert_eq!(reopen_wait(&mut w, short, true), REOPEN_FIRST * 2);
}

/// Stopping: the child stopped by its id, the reader joined at once, no error said.
#[test]
fn dropping_stops_the_child_without_an_error() {
    let (w, st) = work(2);
    let d =
        DesktopSound::start_with(sh("exec cat /dev/zero"), 2, 128, w, st.clone()).expect("started");
    std::thread::sleep(Duration::from_millis(50));
    let t = Instant::now();
    drop(d);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    let s = st.stats();
    assert!(s.frames_in > 0);
    assert_eq!(s.errors, 0);
}
