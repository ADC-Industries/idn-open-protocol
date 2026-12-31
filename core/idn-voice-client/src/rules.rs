//! The rules this library and the browser's (media/idn-voice-web) both keep, as cases the
//! tests of both read (tests/client-rules.json): what is written twice, once in Rust and
//! once in JavaScript, is checked against one list. Here the cases of the parts in
//! idn-voice-audio; those of the session's own parts are beside them.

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
