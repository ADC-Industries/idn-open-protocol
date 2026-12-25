//! The napi binding's index.d.ts is written by hand: these tests hold its answer types to
//! what the engine sends. Each interface's fields are
//! read from the file and compared with the Rust type's (its JSON schema, or a value with
//! every optional part filled). A field the engine adds or renames fails here until the
//! d.ts says so too.

use std::collections::BTreeSet;

/// The napi binding's type file.
fn dts() -> String {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../idn-site-manager-napi/index.d.ts"
    );
    std::fs::read_to_string(p).expect("index.d.ts")
}

/// `text` without its comments (`/* … */`, `// …`).
fn without_comments(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("/*") {
        out.push_str(&rest[..at]);
        rest = rest[at..]
            .find("*/")
            .map_or("", |end| &rest[at + end + 2..]);
    }
    out.push_str(rest);
    out.lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The field names (optional ones too) of the object that starts right after `open` in
/// `text`, at its own level only.
fn fields_after(text: &str, open: &str) -> BTreeSet<String> {
    let start = text
        .find(open)
        .unwrap_or_else(|| panic!("{open:?} not in index.d.ts"));
    let body = &text[start + open.len()..];
    let (mut depth, mut out, mut word) = (1usize, BTreeSet::new(), String::new());
    for c in body.chars() {
        match c {
            '{' | '<' | '(' | '[' => {
                depth += 1;
                word.clear();
            }
            '}' | '>' | ')' | ']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            ':' if depth == 1 => {
                let name = word.trim().trim_end_matches('?');
                if !name.is_empty() {
                    out.insert(name.to_owned());
                }
                word.clear();
            }
            ';' | ',' | '\n' if depth == 1 => word.clear(),
            _ if depth == 1 => word.push(c),
            _ => {}
        }
    }
    out
}

/// Interface `name`'s fields.
fn interface(name: &str) -> BTreeSet<String> {
    fields_after(
        &without_comments(&dts()),
        &format!("export interface {name} {{"),
    )
}

/// The properties of `T`'s JSON schema.
fn schema_fields<T: schemars::JsonSchema>() -> BTreeSet<String> {
    let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
    schema["properties"]
        .as_object()
        .expect("an object schema")
        .keys()
        .cloned()
        .collect()
}

/// The keys of a JSON object.
fn keys(v: &serde_json::Value) -> BTreeSet<String> {
    v.as_object().expect("an object").keys().cloned().collect()
}

#[test]
fn machine_is_the_engine_s() {
    assert_eq!(
        interface("Machine"),
        schema_fields::<crate::status::MachineStatus>()
    );
}

#[test]
fn health_is_the_engine_s() {
    assert_eq!(
        interface("Health"),
        schema_fields::<crate::link::server::sidecar::Health>()
    );
    assert_eq!(
        interface("StoreHealth"),
        schema_fields::<crate::link::server::sidecar::StoreHealth>()
    );
}

#[test]
fn voice_message_is_the_engine_s() {
    assert_eq!(
        interface("VoiceMessage"),
        schema_fields::<crate::link::server::sidecar::VoiceNotice>()
    );
}

#[test]
fn app_data_is_the_engine_s() {
    use crate::link::server::sidecar as engine;
    assert_eq!(
        interface("VoiceDataBody"),
        schema_fields::<engine::DataNotice>()
    );
    assert_eq!(
        interface("VoiceSessionBody"),
        schema_fields::<engine::SessionNotice>()
    );
    assert_eq!(
        interface("VoiceSession"),
        schema_fields::<crate::VoiceSession>()
    );
}

#[test]
fn door_health_is_the_engine_s() {
    assert_eq!(
        interface("DoorHealth"),
        schema_fields::<crate::link::server::sidecar::DoorHealth>()
    );
    assert_eq!(
        interface("DoorTurnedAway"),
        schema_fields::<crate::link::server::sidecar::DoorTurnedAway>()
    );
}

#[test]
fn voice_recordings_health_is_the_engine_s() {
    assert_eq!(
        interface("VoiceRecordingsHealth"),
        schema_fields::<crate::link::server::sidecar::VoiceRecordingsHealth>()
    );
}

#[test]
fn voice_health_is_the_engine_s() {
    use crate::link::server::sidecar as engine;
    assert_eq!(
        interface("VoiceHealth"),
        schema_fields::<engine::VoiceHealth>()
    );
    assert_eq!(
        interface("VoiceFeatures"),
        schema_fields::<crate::VoiceFeatures>()
    );
    assert_eq!(
        interface("VoiceStoreHealth"),
        schema_fields::<engine::VoiceStoreHealth>()
    );
    assert_eq!(
        interface("VoiceSetAside"),
        schema_fields::<engine::VoiceSetAside>()
    );
    assert_eq!(
        interface("VoiceProblem"),
        schema_fields::<engine::VoiceProblem>()
    );
}

#[test]
fn hello_is_the_engine_s() {
    assert_eq!(
        interface("HelloMessage"),
        schema_fields::<crate::link::server::sidecar::Hello>()
    );
}

#[test]
fn link_record_is_the_engine_s() {
    use crate::link::server::{Machine, Online};
    // Every optional part filled, so every field is there.
    let m = Machine {
        fingerprint: "f".into(),
        name: "n".into(),
        topic: "t".into(),
        tags: Default::default(),
        enrolled_ms: 1,
        last_seen_ms: 2,
        version: "0".into(),
        carrier: "c".into(),
        revoked: false,
        left: true,
        online: Some(Online {
            transport: "quic".into(),
            address: "a".into(),
            since_ms: 3,
            clock_offset_ms: 0,
            quic_via: None,
            quic_error: None,
            rtt_ms: None,
            bandwidth: Default::default(),
        }),
    };
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(interface("LinkRecord"), keys(&v));
    let text = without_comments(&dts());
    let link = &text[text.find("export interface LinkRecord {").unwrap()..];
    assert_eq!(fields_after(link, "online: null | {"), keys(&v["online"]));
}

#[test]
fn waiting_down_is_the_engine_s() {
    let w = crate::link::server::WaitingDown {
        id: "00".into(),
        kind: idn_link::mqtt::KIND.into(),
        time_ms: 1,
        tries: 0,
    };
    assert_eq!(
        interface("WaitingDown"),
        keys(&serde_json::to_value(&w).unwrap())
    );
}

/// The codes a call can be refused with are the engine's one list, in its order.
#[test]
fn refusal_codes_are_the_engine_s() {
    let text = without_comments(&dts());
    let at = text.find("export type RefusalCode =").expect("the type");
    let list = &text[at..];
    let list = &list[..list.find(';').expect("its end")];
    let named: Vec<&str> = list.split('\'').skip(1).step_by(2).collect();
    let ours: Vec<&str> = crate::Code::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(named, ours);
}

#[test]
fn the_reader_reads_nested_and_optional_fields() {
    let t = "export interface A {\n  a: string;\n  b?: { c: number; d: Array<{ e: 1 }> };\n  \
             f: Record<string, { g: 2 }>;\n}";
    assert_eq!(
        fields_after(t, "export interface A {"),
        ["a", "b", "f"].map(String::from).into()
    );
    assert_eq!(
        fields_after(t, "b?: {"),
        ["c", "d"].map(String::from).into()
    );
}

/// The options `index.js` takes (it refuses any other) are those index.d.ts lists.
#[test]
fn the_options_index_js_takes_are_the_d_ts_s() {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../idn-site-manager-napi/index.js"
    );
    let js = std::fs::read_to_string(p).expect("index.js");
    for name in [
        "EndpointOptions",
        "StoreOptions",
        "DoorOptions",
        "FeaturesChange",
    ] {
        let open = format!("  {name}: [");
        let at = js
            .find(&open)
            .unwrap_or_else(|| panic!("{name} in index.js"))
            + open.len();
        let list = &js[at..at + js[at..].find(']').expect("its end")];
        let takes: BTreeSet<String> = list
            .split(',')
            .map(|o| o.trim().trim_matches('\'').to_owned())
            .filter(|o| !o.is_empty())
            .collect();
        assert_eq!(takes, interface(name), "{name}");
    }
}
