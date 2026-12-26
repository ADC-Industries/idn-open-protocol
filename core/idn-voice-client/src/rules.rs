//! The rules this library and the browser's (media/idn-voice-web) both keep, as cases the
//! tests of both read (tests/client-rules.json): what is written twice, once in Rust and
//! once in JavaScript, is checked against one list. Here the cases of the parts in
//! idn-voice-audio; those of the session's own parts are beside them.

use idn_voice_audio::jitter::{Counters, Jitter, Policy, Pop};
use idn_voice_audio::reason::{bye, talk};
use serde_json::Value;

/// A part of the cases.
pub(crate) fn part(name: &str) -> Value {
    let all: Value = serde_json::from_str(include_str!("../tests/client-rules.json")).unwrap();
    assert!(all[name].is_object(), "no {name} in the cases");
    all[name].clone()
}

/// A part's `cases`.
pub(crate) fn cases(name: &str) -> Vec<Value> {
    part(name)["cases"].as_array().unwrap().clone()
}

/// A value of a case for this library: its own where the two libraries differ.
pub(crate) fn native(v: &Value) -> &Value {
    if v.is_object() { &v["native"] } else { v }
}

fn number(v: &Value) -> u32 {
    v.as_u64().and_then(|n| u32::try_from(n).ok()).unwrap()
}

/// A run's numbers, `[from, to]`.
fn run(v: &Value) -> std::ops::RangeInclusive<u32> {
    number(&v[0])..=number(&v[1])
}

/// Every reason the server's code lists has its case; which end the session, which are
/// connected again.
#[test]
fn bye_reasons() {
    let cases = cases("bye");
    for why in bye::ALL {
        assert!(cases.iter().any(|c| c["why"] == why), "{why}: no case");
    }
    for c in cases {
        let why = c["why"].as_str().unwrap();
        let then = if bye::resumable(why) { "again" } else { "end" };
        assert_eq!(native(&c["then"]), then, "{why}");
    }
}

#[test]
fn talk_off_reasons() {
    let cases = cases("talk_off");
    for why in talk::ALL {
        assert!(cases.iter().any(|c| c["why"] == why), "{why}: no case");
    }
    for c in cases {
        let why = c["why"].as_str().unwrap();
        assert_eq!(talk::interrupted(why), c["again"] == true, "{why}");
    }
}

fn packet(seq: u32) -> Vec<u8> {
    seq.to_le_bytes().to_vec()
}

fn seq_of(p: &[u8]) -> u32 {
    u32::from_le_bytes(p.try_into().unwrap())
}

fn said(p: Pop) -> String {
    match p {
        Pop::Silence => "silence".to_owned(),
        Pop::Play(p) => format!("play {}", seq_of(&p)),
        Pop::Lost(Some(p)) => format!("lost {}", seq_of(&p)),
        Pop::Lost(None) => "lost".to_owned(),
        Pop::Stall(n) => format!("stall {n}"),
    }
}

fn counter(c: &Counters, name: &str) -> u64 {
    match name {
        "packets" => c.packets,
        "duplicates" => c.duplicates,
        "late" => c.late,
        "lost" => c.lost,
        "stalls" => c.stalls,
        "dropped" => c.dropped,
        _ => panic!("no counter {name}"),
    }
}

#[test]
fn jitter_buffer() {
    for c in cases("jitter") {
        let mut j = Jitter::new(
            number(&c["start_ms"]),
            number(&c["max_ms"]),
            Policy::HANDSET,
        );
        if let Some(ms) = c["frame_ms"].as_u64() {
            j.set_unit(ms as u32 * idn_voice_audio::SAMPLES_PER_MS);
        }
        for (i, step) in c["steps"].as_array().unwrap().iter().enumerate() {
            let at = format!("{}, step {i}: {step}", c["name"]);
            let (what, v) = step.as_object().unwrap().iter().next().unwrap();
            match what.as_str() {
                "push" => {
                    for s in v.as_array().unwrap() {
                        j.push(number(s), packet(number(s)));
                    }
                }
                "push_run" => run(v).for_each(|s| j.push(s, packet(s))),
                "pop" => {
                    for want in v.as_array().unwrap() {
                        assert_eq!(*want, said(j.pop()), "{at}");
                    }
                }
                "silences" => {
                    for _ in 0..number(v) {
                        assert_eq!(said(j.pop()), "silence", "{at}");
                    }
                }
                "plays" => run(v).for_each(|s| {
                    assert_eq!(said(j.pop()), format!("play {s}"), "{at}");
                }),
                "stalls" => run(v).for_each(|n| {
                    assert_eq!(said(j.pop()), format!("stall {n}"), "{at}");
                }),
                "end" => j.end(),
                "limits" => j.set_limits(number(&v[0]), number(&v[1])),
                "target" => assert_eq!(j.target(), number(v), "{at}"),
                "excess" => assert_eq!(j.excess(), number(v), "{at}"),
                "waiting" => assert_eq!(j.waiting(), number(v), "{at}"),
                "counters" => {
                    for (name, want) in v.as_object().unwrap() {
                        assert_eq!(counter(&j.counters, name), want.as_u64().unwrap(), "{at}");
                    }
                }
                _ => panic!("an unknown step: {at}"),
            }
        }
    }
}

/// The values of `hello.link`: the file against the one list the server checks its settings
/// by and this library keeps what a server sends within.
#[test]
fn link_settings() {
    let cases = cases("link_settings");
    let all: Vec<Value> = idn_voice_audio::hello::ALL
        .iter()
        .map(|s| serde_json::json!([s.name, s.default, s.min, s.max]))
        .collect();
    let given: Vec<Value> = cases
        .iter()
        .map(|c| serde_json::json!([c["name"], c["default"], c["least"], c["most"]]))
        .collect();
    assert_eq!(given, all);
}

#[test]
fn numbers() {
    let n = part("numbers");
    assert_eq!(n["packet_max"], crate::framing::MAX_PACKET);
    assert_eq!(n["frame_header"], idn_voice_audio::frame::HEADER);
}
