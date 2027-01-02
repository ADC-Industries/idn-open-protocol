//! The napi binding's index.d.ts is written by hand: these tests hold its answer types to
//! what the engine sends. Each interface's fields are
//! read from the file and compared with the Rust type's (its JSON schema, or a value with
//! every optional part filled). A field the engine adds or renames fails here until the
//! d.ts says so too.

use std::collections::BTreeSet;

/// The napi binding's type file.
fn dts() -> String {
    of_the_binding("index.d.ts")
}

/// A file of the napi binding's.
fn of_the_binding(name: &str) -> String {
    let p = format!(
        "{}/../idn-site-manager-napi/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{name}: {e}"))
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
pub(crate) fn interface(name: &str) -> BTreeSet<String> {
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
pub(crate) fn keys(v: &serde_json::Value) -> BTreeSet<String> {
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
        interface("VoiceDeliveredBody"),
        schema_fields::<engine::DeliveryNotice>()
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
    assert_eq!(
        interface("RefusedHealth"),
        schema_fields::<crate::link::server::sidecar::RefusedHealth>()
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
        interface("VoiceElsewhere"),
        schema_fields::<engine::VoiceElsewhere>()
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

/// A minted token, and one in the list with the request made with it.
#[test]
fn tokens_are_the_engine_s() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        use crate::link::server::{Config, Listen, OffSite, SiteManager};
        let d = idn_common::testing::TempDir::new("idn-sm-dts-tokens");
        let config = |folder: &str, public_urls: Vec<String>| Config {
            data_dir: d.path().join(folder),
            listen: Listen {
                public_urls,
                ..Listen::default()
            },
            off_site: OffSite {
                stun: Vec::new(),
                ..OffSite::default()
            },
            ..Config::default()
        };
        let ask = || crate::site_api::site_admin::MintAsk {
            name: None,
            tags: Default::default(),
            hours: None,
            waiting: true,
        };
        let mint = crate::site_api::site_admin::token_mint;
        // With no address to put in it, no machine could join with one.
        let sm = SiteManager::start(config("without", Vec::new()))
            .await
            .unwrap();
        let e = mint(&sm, ask(), "key").await.unwrap_err();
        assert_eq!(e.status(), 409, "{e:?}");
        assert!(sm.tokens().unwrap().is_empty());
        sm.shutdown().await;
        let urls = vec!["wss://site.example.com/idn/link".into()];
        let sm = SiteManager::start(config("with", urls)).await.unwrap();
        let minted = mint(&sm, ask(), "key").await.unwrap();
        assert_eq!(interface("Token"), keys(&minted));
        let listed = crate::site_api::site_admin::tokens_list(&sm).unwrap();
        assert_eq!(interface("TokenEntry"), keys(&listed[0]));
        sm.shutdown().await;
    });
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
    let js = of_the_binding("index.js");
    for name in [
        "EndpointOptions",
        "StoreOptions",
        "DoorOptions",
        "FeaturesChange",
        "OfferUpdateOptions",
        "StreamOptions",
        "EventsOptions",
        "MintTokenOptions",
        "LinkTestOptions",
        "CommandOptions",
        "RequestAnswer",
        "SendDownOptions",
        "GetFileOptions",
        "FileNameOptions",
        "InboxOptions",
        "DeadLettersOptions",
        "RemoveStorageLocationOptions",
        "SiteChange",
        "UserChange",
        "SnapshotOptions",
        "AuditOptions",
        "RequestOptions",
        "RestoreSnapshotOptions",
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

/// The addon's options, which it takes from Rust structs that pass over a field they don't
/// have: each struct's fields are the d.ts's. (One listed there alone would be accepted and do
/// nothing.)
#[test]
fn the_options_the_addon_reads_are_the_d_ts_s() {
    let camel = |field: &str| {
        let mut out = String::new();
        let mut parts = field.split('_');
        out.push_str(parts.next().unwrap_or_default());
        for p in parts {
            let (first, rest) = p.split_at(1);
            out.push_str(&first.to_uppercase());
            out.push_str(rest);
        }
        out
    };
    let source = without_comments(&of_the_binding("src/endpoint.rs"));
    for name in ["EndpointOptions", "StoreOptions", "FeaturesChange"] {
        let open = format!("pub struct {name} {{");
        let at = source.find(&open).unwrap_or_else(|| panic!("{name}")) + open.len();
        let body = &source[at..at + source[at..].find('}').expect("its end")];
        let reads: BTreeSet<String> = body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("pub ")?.split(':').next())
            .map(camel)
            .collect();
        assert_eq!(reads, interface(name), "{name}");
    }
}

/// The code of an answer that says none, by its status: `index.js` has the engine's table.
#[test]
fn the_codes_by_status_are_the_engine_s() {
    let js = of_the_binding("index.js");
    let at = js.find("function codeOfStatus(status)").expect("the table");
    let table = &js[at..at + js[at..].find("};").expect("its end")];
    let known: std::collections::BTreeMap<u16, &str> = table
        .lines()
        .filter_map(|l| {
            let (status, code) = l.trim().split_once(": ")?;
            Some((status.parse().ok()?, code.split('\'').nth(1)?))
        })
        .collect();
    assert!(!known.is_empty());
    for status in 400..=599 {
        let other = if status < 500 {
            "bad_request"
        } else {
            "internal"
        };
        let code = known.get(&status).copied().unwrap_or(other);
        assert_eq!(code, crate::Code::of_status(status).as_str(), "{status}");
    }
}

/// The interfaces no test here compares with the engine's: a new one is compared, or put here
/// with the ones that wait for it.
const NOT_COMPARED: &[&str] = &[
    "ClosingMessage",
    "CompatChangedEvent",
    "DeadLetterEvent",
    "EndpointInfo",
    "ErrorMessage",
    "EventMessage",
    "FileLimits",
    "InboxLimits",
    "InboxMachine",
    "KeptFile",
    "LinkLimits",
    "LinkTestLeg",
    "MachineSqlQuery",
    "Monitor",
    "RawAnswer",
    "Release",
    "ReportedValue",
    "RequestEvent",
    "Revocation",
    "ScreenStarted",
    "StorageHealth",
    "StorageLocation",
    "StorageLocationSettings",
    "StorageRemoteChange",
    "VoiceInfo",
    "VoiceRecordingsOptions",
    "VoiceTranscriptsOptions",
    "WaitingLan",
    "WaitingProgram",
    "WaitingToken",
];

/// Every interface of index.d.ts is compared in a test, but those named above.
#[test]
fn every_interface_is_compared_or_named() {
    let here = include_str!("dts.rs");
    let list = here.find("const NOT_COMPARED").expect("the list");
    let after = list + here[list..].find("];").expect("its end");
    let tests = [
        &here[..list],
        &here[after..],
        include_str!("link/server/broker_side.rs"),
        include_str!("link/server/sidecar/snapshot.rs"),
        include_str!("link/server/dead_letters.rs"),
    ];
    let text = without_comments(&dts());
    let left: BTreeSet<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("export interface "))
        .filter_map(|l| l.split([' ', '<', '{']).next())
        .filter(|name| {
            let quoted = format!("\"{name}\"");
            !tests.iter().any(|t| t.contains(&quoted))
        })
        .collect();
    assert_eq!(left, NOT_COMPARED.iter().copied().collect());
}

/// Every request `index.js` makes is a route of the engine's: its method and its path, a part
/// filled in wherever the route has one. (One that isn't was a method answering 404, seen at
/// its first call.)
#[test]
fn index_js_calls_only_routes_there_are() {
    /// `path` with `{}` for each part filled in (`${…}` in the one, `{name}` in the other),
    /// and without a query.
    fn shape(path: &str) -> String {
        let path = path.split("${query(").next().unwrap_or("");
        let mut out = String::new();
        let mut rest = path;
        while let Some(at) = rest.find('{') {
            out.push_str(rest[..at].trim_end_matches('$'));
            out.push_str("{}");
            rest = rest[at..].find('}').map_or("", |end| &rest[at + end + 1..]);
        }
        out + rest
    }
    let js = of_the_binding("index.js");
    let routes: BTreeSet<String> = crate::ops::link_doors()
        .map(|(_, d)| format!("{} {}", d.0, shape(d.1)))
        .collect();
    let mut asked = 0;
    for call in ["this.request(", "this.#native.storageRequest("] {
        for (at, _) in js.match_indices(call) {
            let args = js[at + call.len()..].trim_start();
            let Some((method, rest)) = args.strip_prefix('\'').and_then(|a| a.split_once("',"))
            else {
                panic!("a request without its method: {}", &args[..40]);
            };
            let rest = rest.trim_start();
            let path = match rest.chars().next() {
                Some(q @ ('\'' | '`')) => rest[1..].split(q).next(),
                // (Put together in the line above.)
                _ => {
                    let name = rest.split([',', ')']).next().unwrap_or("");
                    let made = format!("const {name} = `");
                    js[..at]
                        .rfind(&made)
                        .and_then(|i| js[i + made.len()..].split('`').next())
                }
            };
            let asks = format!("{method} {}", shape(path.expect("the request's path")));
            assert!(routes.contains(&asks), "{asks}");
            asked += 1;
        }
    }
    assert!(asked >= 60, "only {asked} requests found");
}
