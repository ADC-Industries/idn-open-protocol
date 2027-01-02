use super::*;

#[test]
fn version_is_the_crates() {
    assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
}

fn config(dir: &std::path::Path) -> Config {
    serde_json::from_value(serde_json::json!({
        "name": "Lobby left", "state_dir": dir, "codecs": ["hevc", "avc", "vp9"],
        "width": 1920, "height": 1080, "refresh_hz": 60
    }))
    .unwrap()
}

/// `Config`'s serde field names, as its derived `Deserialize` asks for them.
fn config_fields() -> Vec<&'static str> {
    use serde::de::{self, Visitor};
    struct Fields(Vec<&'static str>);
    impl<'de> de::Deserializer<'de> for &mut Fields {
        type Error = de::value::Error;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("only a struct's fields"))
        }
        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            self.0 = fields.to_vec();
            Err(de::Error::custom("fields read"))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string bytes
            byte_buf option unit unit_struct newtype_struct seq tuple tuple_struct map
            enum identifier ignored_any
        }
    }
    let mut f = Fields(Vec::new());
    let _ = Config::deserialize(&mut f);
    f.0
}

#[test]
fn the_kotlin_config_sends_every_config_field_by_its_name() {
    // The keys `IdnConfig.toJson` puts, read from the Kotlin source.
    let kt = include_str!("../android/src/org/idn/android/IdnDisplay.kt");
    let body = kt
        .split("fun toJson(): String {")
        .nth(1)
        .and_then(|b| b.split("return j.toString()").next())
        .expect("IdnConfig.toJson in IdnDisplay.kt");
    let mut kotlin: Vec<&str> = body
        .split("put(\"")
        .skip(1)
        .filter_map(|p| p.split('"').next())
        .collect();
    let mut rust = config_fields();
    assert!(rust.contains(&"local_port"), "{rust:?}");
    assert!(rust.contains(&"decode_limit"), "{rust:?}");
    kotlin.sort_unstable();
    rust.sort_unstable();
    assert_eq!(kotlin, rust, "IdnConfig.toJson's keys vs Config's fields");
    // The Kotlin side leaves the port and the outbox's limit out unless the app gives
    // them: the defaults are this side's.
    assert!(body.contains("lanPort?.let"), "lan_port only when given");
    assert!(
        body.contains("outboxMaxMb?.let"),
        "outbox_max_mb only when given"
    );
    assert_eq!(
        config(std::path::Path::new("/tmp/x")).lan_port,
        idn_common::ports::DISPLAY_LAN
    );
}

/// Names the site doesn't have are looked for on the local network unless the app says no.
#[test]
fn the_app_says_whether_strangers_are_looked_for() {
    use idn_open_protocol::input::MdnsFallback;
    let c = config(std::path::Path::new("/tmp/x"));
    assert_eq!(c.mdns_fallback().is_on(), MdnsFallback::usual());
    for on in [false, true] {
        let c: Config = serde_json::from_value(serde_json::json!({
            "name": "Lobby left", "state_dir": "/tmp/x", "width": 1920, "height": 1080,
            "mdns_fallback": on
        }))
        .unwrap();
        assert_eq!(c.mdns_fallback().is_on(), on);
    }
}

#[test]
fn the_outbox_limit_is_the_apps_within_its_bounds() {
    let mut c = config(std::path::Path::new("/tmp/x"));
    assert_eq!(c.outbox_max_mb, None);
    assert_eq!(c.outbox_mb().unwrap(), site::OUTBOX_MB);
    c = serde_json::from_value(serde_json::json!({
        "name": "Lobby left", "state_dir": "/tmp/x", "width": 1920, "height": 1080,
        "outbox_max_mb": 256
    }))
    .unwrap();
    assert_eq!(c.outbox_mb().unwrap(), 256);
    for (mb, ok) in [
        (16, true),
        (1024, true),
        (15, false),
        (1025, false),
        (0, false),
        (-1, false),
    ] {
        c.outbox_max_mb = Some(mb);
        assert_eq!(c.outbox_mb().is_ok(), ok, "{mb}");
    }
    let dir = std::env::temp_dir().join(format!("idn-android-outbox-{}", std::process::id()));
    let mut c = config(&dir);
    c.lan_port = 0;
    c.outbox_max_mb = Some(8);
    assert!(Display::start(c).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Each native method the Kotlin class declares is exported under its name with its
/// types, and none more. (A name that isn't found ends the app at its first call, and
/// other types read the wrong values.)
#[test]
fn the_kotlin_native_methods_are_the_exports() {
    // (name, the parameters' JNI types, the result's), sorted.
    type Native = (String, Vec<String>, String);
    let jni = |t: &str| match t.trim().trim_end_matches('?') {
        "Long" => "jlong",
        "Int" => "jint",
        "String" => "JString",
        "ByteArray" => "JByteArray",
        "android.view.Surface" => "JObject",
        t => panic!("a type this test doesn't know: {t:?}"),
    };
    let mut declared: Vec<Native> = include_str!("../android/src/org/idn/android/IdnDisplay.kt")
        .split("external fun ")
        .skip(1)
        .map(|d| {
            let line = d.lines().next().unwrap();
            let (name, rest) = line.split_once('(').unwrap();
            let (params, result) = rest.split_once(')').unwrap();
            let params = params
                .split(',')
                .filter_map(|p| p.split_once(':'))
                .map(|(_, t)| jni(t).to_owned())
                .collect();
            let result = match result.trim().strip_prefix(':').map(jni) {
                // (A string given back is a raw reference.)
                Some("JString") => "jstring",
                Some(t) => t,
                None => "",
            };
            (name.to_owned(), params, result.to_owned())
        })
        .collect();
    let rust = include_str!("jni.rs");
    let mut exported: Vec<Native> = rust
        .split("Java_org_idn_android_IdnDisplay_")
        .skip(1)
        .map(|d| {
            // `NAME<'l>(`, its parameters (the first two are the call's own), `)`, and
            // its result before `{`.
            let (name, rest) = d.split_once("<'l>(").unwrap();
            let (params, after) = rest.split_once(')').unwrap();
            let params = params
                .split(',')
                .filter_map(|p| p.split_once(':'))
                .map(|(_, t)| t.trim().trim_end_matches("<'l>").to_owned())
                .skip(2)
                .collect();
            let result = after.split('{').next().unwrap().trim();
            let result = result.trim_start_matches("->").trim();
            (name.to_owned(), params, result.to_owned())
        })
        .collect();
    declared.sort();
    exported.sort();
    assert!(!declared.is_empty());
    assert_eq!(declared, exported);
}

/// The Kotlin side refuses a payload over the link's limit before it is copied across.
#[test]
fn the_kotlin_payload_limit_is_the_links() {
    let kt = include_str!("../android/src/org/idn/android/IdnDisplay.kt");
    assert!(
        kt.contains("MAX_PAYLOAD = 16 shl 20"),
        "IdnDisplay.MAX_PAYLOAD"
    );
    assert_eq!(idn_link::wire::MAX_PAYLOAD, 16 << 20);
}

#[test]
fn the_config_names_the_receiver_and_its_codecs() {
    let c = config(std::path::Path::new("/tmp/x"));
    assert_eq!(c.receiver_name(), "LOBBY-LEFT (Display)");
    assert_eq!(c.codecs(), [Codec::Hevc, Codec::H264]);
    // Automatic unless the app says.
    assert_eq!(c.decode_limit, "auto");
}

#[test]
fn a_decode_limit_the_display_does_not_take_is_refused() {
    let dir = std::env::temp_dir().join(format!("idn-android-limit-{}", std::process::id()));
    let mut c = config(&dir);
    c.lan_port = 0;
    c.decode_limit = "4k".into();
    assert!(Display::start(c).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_display_takes_service_commands_and_reports_its_status() {
    let dir = std::env::temp_dir().join(format!("idn-android-{}", std::process::id()));
    let mut c = config(&dir);
    // (A port of its own, so tests running at once don't meet.)
    c.lan_port = 0;
    let d = Display::start(c).unwrap();
    // The service's one screen (listed as the service starts): identify starts it,
    // and the app hears it.
    let mut r = d.command("identify", r#"{"screen": 1, "seconds": 3}"#);
    for _ in 0..40 {
        if r.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
        r = d.command("identify", r#"{"screen": 1, "seconds": 3}"#);
    }
    r.unwrap();
    assert!(d.command("fireworks", "{}").is_err());
    assert!(
        d.command("settings", r#"{"screen": 1, "audio": {"volume_db": 40}}"#)
            .is_err(),
        "settings are checked"
    );
    let mut seen = Vec::new();
    for _ in 0..80 {
        if let Some(e) = d.next_event(Duration::from_millis(100)) {
            seen.push(e);
        }
        if d.status().is_some() && seen.iter().any(|e| e.contains(r#""t":"identify""#)) {
            break;
        }
    }
    assert!(d.status().is_some(), "{seen:?}");
    assert!(
        seen.iter().any(|e| e.contains(r#""t":"identify""#)),
        "{seen:?}"
    );
    let st = d.service_state();
    assert_eq!(st["screens"][0]["name"], "HDMI", "{st}");
    assert_eq!(d.site_state()["trust"]["state"], "none");
    assert!(d.join("magic", "").is_err());
    // The app's own items: queued with no site, each with its id.
    assert_eq!(
        d.queue_message("lobby.visitor", b"{}".to_vec())
            .unwrap()
            .len(),
        32
    );
    assert!(d.queue_values("[]").is_err());
    assert!(d.queue_file("note.txt", "note.txt").is_err());
    drop(d);
    let _ = std::fs::remove_dir_all(&dir);
}
