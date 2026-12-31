//! The early aim (Linux, idn-node.md §N.14.3): the environment that aims this process's
//! ALSA `pipewire` / `pulse` device at the virtual device this run makes (`mic`'s IDN
//! Microphone, `speaker`'s IDN Speaker, `send --app`'s capture sink), worked out from the
//! arguments alone. [`super::main`] sets it first, while the process has one thread; it is
//! never changed after. The commands ask the same functions for the device they make
//! ([`mic::own_microphone`], [`send::virtual_device`]), and the device is made only where
//! the process is aimed (`VirtualDevice::create`), so the two can't part.

use super::{mic, send};
use crate::virtual_dev::{VirtualKind, aim_env, node_name};
use std::collections::BTreeMap;

/// The environment for the virtual device a run of `args` (the tool's arguments: `mic …`,
/// `speaker …`, `send …`) makes; empty when it makes none. The arguments only: no I/O, no
/// thread, no log.
pub(super) fn early(args: &[String]) -> Vec<(&'static str, String)> {
    match target(args) {
        Some((kind, description)) => aim_env(kind, &node_name(&description)),
        None => Vec::new(),
    }
}

/// The virtual device a run of `args` makes: its kind and its name as programs show it.
fn target(args: &[String]) -> Option<(VirtualKind, String)> {
    let (command, rest) = args.split_first()?;
    match command.as_str() {
        "mic" => {
            let v = values(rest, mic::VALUE_FLAGS);
            let name = v.get("--name").copied().unwrap_or(mic::DEFAULT_NAME);
            mic::own_microphone(name, v.get("--device").copied())
                .map(|d| (VirtualKind::Microphone, d))
        }
        "speaker" | "send" => {
            let v = values(rest, send::VALUE_FLAGS);
            send::virtual_device(
                command == "speaker",
                v.get("--name").copied(),
                v.get("--app").copied(),
            )
            .map(|d| (VirtualKind::Speaker, d))
        }
        _ => None,
    }
}

/// The last value of each flag of `with_value` in `args`, read as the commands' own parse
/// reads them: such a flag takes the argument after it, whatever it is (`--labels
/// --app`: `--app` is the labels); every other argument stands alone. (One the command
/// refuses, or `--help`, ends that run before it makes anything.)
fn values<'a>(args: &'a [String], with_value: &[&str]) -> BTreeMap<&'a str, &'a str> {
    let mut out = BTreeMap::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if with_value.contains(&a.as_str()) {
            let Some(v) = it.next() else {
                break;
            };
            out.insert(a.as_str(), v.as_str());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtual_dev::aim_mismatch;
    use std::collections::BTreeSet;
    use std::ffi::OsString;

    fn env(args: &[&str]) -> Vec<(&'static str, String)> {
        early(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    fn vars(p: &[(&'static str, &str)]) -> Vec<(&'static str, String)> {
        p.iter().map(|(k, v)| (*k, (*v).to_owned())).collect()
    }

    /// The aim at a sink this process records (a speaker, a capture sink).
    fn recorded(node: &str) -> Vec<(&'static str, String)> {
        vars(&[
            ("PIPEWIRE_NODE", node),
            ("PIPEWIRE_PROPS", "{ stream.capture.sink=true }"),
            ("PULSE_SOURCE", format!("{node}.monitor").as_str()),
        ])
    }

    /// `mic`: aimed at its microphone unless `--device` names a device (any, even empty).
    #[test]
    fn the_microphone_is_aimed_unless_a_device_is_named() {
        let mic = |node: &str| {
            vars(&[
                ("PIPEWIRE_NODE", node),
                ("PULSE_SINK", format!("{node}_in").as_str()),
            ])
        };
        assert_eq!(env(&["mic"]), mic("idn_microphone"));
        assert_eq!(
            env(&[
                "mic",
                "--name",
                "Booth mic",
                "--latency",
                "40",
                "--seconds",
                "5"
            ]),
            mic("booth_mic")
        );
        // The last --name wins, as in the parse.
        assert_eq!(env(&["mic", "--name", "A", "--name", "B"]), mic("b"));
        // A value is a value, even one that looks like a flag.
        assert_eq!(env(&["mic", "--name", "--device"]), mic("device"));
        assert_eq!(
            env(&["mic", "--latency", "--device"]),
            mic("idn_microphone")
        );
        assert!(env(&["mic", "--device", "hw:1"]).is_empty());
        assert!(env(&["mic", "--name", "X", "--device", ""]).is_empty());
    }

    /// `speaker`: aimed at its speaker; with `--app` (refused) at nothing.
    #[test]
    fn the_speaker_is_aimed() {
        let speaker = recorded;
        assert_eq!(env(&["speaker"]), speaker("idn_speaker"));
        assert_eq!(
            env(&[
                "speaker",
                "--name",
                "Stream PC",
                "--channels",
                "4",
                "--no-mdns"
            ]),
            speaker("stream_pc")
        );
        // `--passphrase` takes `--app` as its value: no --app here.
        assert_eq!(
            env(&["speaker", "--passphrase", "--app", "--name", "S"]),
            speaker("s")
        );
        assert!(env(&["speaker", "--app", "spotify"]).is_empty());
    }

    /// `send`: aimed at the capture sink with `--app`, else at nothing.
    #[test]
    fn one_programs_capture_sink_is_aimed() {
        let sink = recorded;
        assert_eq!(
            env(&["send", "--app", "spotify"]),
            sink("idn_capture_spotify")
        );
        assert_eq!(
            env(&[
                "send",
                "--app",
                "firefox.exe",
                "--name",
                "Web",
                "--low-latency"
            ]),
            sink("idn_capture_web")
        );
        assert_eq!(
            env(&[
                "send",
                "--trust-dir",
                "/x",
                "--app",
                "chrome",
                "--server",
                "sm"
            ]),
            sink("idn_capture_chrome")
        );
        assert!(env(&["send", "--name", "Desk", "--device", "hw:1"]).is_empty());
        assert!(env(&["send", "--loopback", "--name", "Desktop"]).is_empty());
        assert!(env(&["send", "--labels", "--app", "--name", "X"]).is_empty());
        assert!(env(&["send", "--app"]).is_empty());
    }

    /// Other commands, and none: nothing.
    #[test]
    fn other_commands_are_not_aimed() {
        let lines: [&[&str]; 6] = [
            &[],
            &["recv", "--app", "x"],
            &["devices"],
            &["apps"],
            &["--version"],
            &["aes67", "recv", "mic"],
        ];
        for a in lines {
            assert!(env(a).is_empty(), "{a:?}");
        }
    }

    /// The early aim satisfies the device the command then makes: from the values its
    /// parse would hold, the same function's device, and `create`'s check on it passes
    /// with the early environment (and fails for another name).
    #[test]
    fn the_early_aim_is_the_commands_device() {
        // `args`, and the device the command makes from the values its parse holds.
        fn agree(args: &[&str], kind: VirtualKind, made: Option<String>) {
            let made = made.expect("a device");
            let set = env(args);
            let var = |k: &str| {
                set.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(v))
            };
            assert_eq!(aim_mismatch(kind, &node_name(&made), var), None, "{args:?}");
            assert!(aim_mismatch(kind, "another", var).is_some(), "{args:?}");
        }
        let (mic_kind, spk) = (VirtualKind::Microphone, VirtualKind::Speaker);
        agree(
            &["mic"],
            mic_kind,
            mic::own_microphone(mic::DEFAULT_NAME, None),
        );
        agree(
            &["mic", "--name", "Booth"],
            mic_kind,
            mic::own_microphone("Booth", None),
        );
        agree(&["speaker"], spk, send::virtual_device(true, None, None));
        agree(
            &["speaker", "--name", "Stage"],
            spk,
            send::virtual_device(true, Some("Stage"), None),
        );
        agree(
            &["send", "--app", "spotify.exe"],
            spk,
            send::virtual_device(false, None, Some("spotify.exe")),
        );
        agree(
            &["send", "--name", "Music", "--app", "spotify"],
            spk,
            send::virtual_device(false, Some("Music"), Some("spotify")),
        );
    }

    /// The flags read with a value in a command's source: `args.value("--x")` and
    /// `args.value::<String>("--x")`.
    fn value_flags_in(src: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for pat in ["value(\"--", "value::<String>(\"--"] {
            let mut rest = src;
            while let Some(i) = rest.find(pat) {
                rest = &rest[i + pat.len() - 2..];
                if let Some(end) = rest.find('"') {
                    out.insert(rest[..end].to_owned());
                }
            }
        }
        out
    }

    /// The early aim knows every flag the commands read a value after: one it missed
    /// would read that value as a flag of its own.
    #[test]
    fn the_value_flags_are_the_commands() {
        let set = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<BTreeSet<_>>();
        let mut mic = value_flags_in(include_str!("mic.rs"));
        // (The network wait is read by the receiver's own reader, in recv.rs.)
        mic.extend(set(&["--net-wait", "--net-wait-ms"]));
        assert_eq!(set(mic::VALUE_FLAGS), mic);
        let mut flags = value_flags_in(include_str!("send.rs"));
        // The encryption options (`SecureArgs::take`, the only flags read in cli.rs).
        flags.extend(value_flags_in(include_str!(
            "../../../../core/idn-open-protocol/src/cli.rs"
        )));
        assert_eq!(set(send::VALUE_FLAGS), flags);
    }
}
