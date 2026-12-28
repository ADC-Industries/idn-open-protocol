//! Export (§M.33): what a render is asked to make ([`Spec`]) and how its sound is finished
//! into files ([`finish`]): one gain to a loudness target, fades, a limiter only where the
//! true peak asks for one, then a WAV, or MP3, Opus or FLAC through the media worker
//! (`idn_common::media_worker`), with tags and the markers as chapters.
//!
//! The desk's part (running the recording through an offline desk faster than real time)
//! is the engine's; nothing here touches a desk.

use idn_common::media_worker::SoundFormat;
use serde_json::{Value, json};

pub mod finish;

/// A place in a recording: seconds from its start, or one of its markers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Pos {
    Seconds(f64),
    /// A recorded marker, by its id.
    Marker(u64),
    /// A marker of an edit list's timeline (§M.37), by the number of its id (`"m5"`: 5).
    Timeline(u64),
}

impl Pos {
    /// From a request's value: a number of seconds, or `{"marker": id}` (a recorded
    /// marker's number, or an edit list's timeline marker's `"mN"`).
    fn of(v: &Value, key: &str) -> Result<Option<Pos>, String> {
        let bad = || format!("{key}: seconds, or {{\"marker\": id}}");
        match v {
            Value::Null => Ok(None),
            Value::Number(n) => match n.as_f64() {
                Some(s) if s.is_finite() && s >= 0.0 => Ok(Some(Pos::Seconds(s))),
                _ => Err(format!("{key}: seconds from the start, 0 or more")),
            },
            Value::Object(o) => match o.get("marker") {
                Some(Value::Number(n)) => {
                    n.as_u64().map(|id| Some(Pos::Marker(id))).ok_or_else(bad)
                }
                Some(Value::String(s)) => s
                    .strip_prefix('m')
                    .and_then(|n| n.parse::<u64>().ok())
                    .map(|n| Some(Pos::Timeline(n)))
                    .ok_or_else(bad),
                _ => Err(bad()),
            },
            _ => Err(bad()),
        }
    }
}

/// One thing a render makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum What {
    /// The main mix, stereo.
    Main,
    /// Mix bus `n` (from 1), stereo when linked.
    Bus(usize),
    /// Every channel after its processing and fader, a file each.
    Stems,
    /// The recorded tracks as they are, cut to the range.
    Tracks,
}

impl What {
    fn of(v: &Value) -> Result<What, String> {
        let bad = || "what: \"main\", {\"bus\": n}, \"stems\" or \"tracks\"".to_owned();
        match v {
            Value::String(s) => match s.as_str() {
                "main" => Ok(What::Main),
                "stems" => Ok(What::Stems),
                "tracks" => Ok(What::Tracks),
                _ => Err(bad()),
            },
            Value::Object(o) => match o.get("bus").and_then(Value::as_u64) {
                Some(n @ 1..=64) => Ok(What::Bus(n as usize)),
                _ => Err(bad()),
            },
            _ => Err(bad()),
        }
    }

    /// As a request names it.
    pub fn json(self) -> Value {
        match self {
            What::Main => json!("main"),
            What::Bus(n) => json!({"bus": n}),
            What::Stems => json!("stems"),
            What::Tracks => json!("tracks"),
        }
    }

    /// Whether it is a mix (loudness and the limiter are for mixes; stems and tracks
    /// keep their levels against each other).
    pub fn is_mix(self) -> bool {
        matches!(self, What::Main | What::Bus(_))
    }
}

/// The files' format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// WAV: 32-bit float, or 24-bit.
    Wav {
        float: bool,
    },
    Mp3 {
        kbps: u32,
    },
    Opus {
        kbps: u32,
    },
    Flac,
}

impl Format {
    fn of(v: &Value) -> Result<Format, String> {
        let bad = || {
            "format: \"wav\", \"mp3\", \"opus\" or \"flac\", or {\"type\", \"bits\"?, \"kbps\"?}"
                .to_owned()
        };
        let (kind, o) = match v {
            Value::Null => ("wav", None),
            Value::String(s) => (s.as_str(), None),
            Value::Object(o) => (
                o.get("type").and_then(Value::as_str).ok_or_else(bad)?,
                Some(o),
            ),
            _ => return Err(bad()),
        };
        let num = |k: &str| o.and_then(|o| o.get(k)).and_then(Value::as_u64);
        let kbps = |def: u32, lo: u32, hi: u32| match num("kbps") {
            None => Ok(def),
            Some(k) if (u64::from(lo)..=u64::from(hi)).contains(&k) => Ok(k as u32),
            Some(_) => Err(format!("format.kbps: {lo} to {hi}")),
        };
        match kind {
            "wav" => match num("bits") {
                None | Some(32) => Ok(Format::Wav { float: true }),
                Some(24) => Ok(Format::Wav { float: false }),
                Some(_) => Err("format.bits: 24, or 32 (float)".into()),
            },
            "mp3" => Ok(Format::Mp3 {
                kbps: kbps(192, 64, 320)?,
            }),
            "opus" => Ok(Format::Opus {
                kbps: kbps(128, 24, 256)?,
            }),
            "flac" => Ok(Format::Flac),
            _ => Err(bad()),
        }
    }

    /// Its files' ending.
    pub fn ext(self) -> &'static str {
        match self {
            Format::Wav { .. } => "wav",
            Format::Mp3 { .. } => "mp3",
            Format::Opus { .. } => "opus",
            Format::Flac => "flac",
        }
    }

    /// What the media worker makes of it (`None`: a WAV, written without one).
    pub fn encoder(self) -> Option<SoundFormat> {
        match self {
            Format::Wav { .. } => None,
            Format::Mp3 { kbps } => Some(SoundFormat::Mp3 { kbps }),
            Format::Opus { kbps } => Some(SoundFormat::Opus { kbps }),
            Format::Flac => Some(SoundFormat::Flac),
        }
    }

    /// The room kept under a true-peak target, dB: a lossy coder's own overshoot (its
    /// output's peaks stand a little above its input's); none for the exact formats.
    pub fn coder_room_db(self) -> f32 {
        match self {
            Format::Mp3 { .. } | Format::Opus { .. } => 0.5,
            Format::Wav { .. } | Format::Flac => 0.0,
        }
    }

    /// As a state names it.
    pub fn json(self) -> Value {
        match self {
            Format::Wav { float } => json!({"type": "wav", "bits": if float { 32 } else { 24 }}),
            Format::Mp3 { kbps } => json!({"type": "mp3", "kbps": kbps}),
            Format::Opus { kbps } => json!({"type": "opus", "kbps": kbps}),
            Format::Flac => json!({"type": "flac"}),
        }
    }
}

/// A loudness target for the mixes: integrated loudness, and the true peak never over.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Target {
    pub lufs: f32,
    pub true_peak: f32,
}

/// Fades at the range's ends, seconds (0: none).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Fades {
    pub in_s: f64,
    pub out_s: f64,
}

/// Where a render's files go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Store {
    /// A new folder of the desk's exports folder, on this machine only.
    #[default]
    Local,
    /// A new folder of the media library's `Exports/`: items of the library, which stay
    /// on this campus.
    Library,
}

impl Store {
    fn of(v: &Value) -> Result<Store, String> {
        match v.as_str() {
            None if v.is_null() => Ok(Store::Local),
            Some("local") => Ok(Store::Local),
            Some("library") => Ok(Store::Library),
            _ => Err("store: \"local\" or \"library\"".into()),
        }
    }

    /// As a request names it.
    pub fn name(self) -> &'static str {
        match self {
            Store::Local => "local",
            Store::Library => "library",
        }
    }
}

/// The most tags a render takes, and the most text in one.
const TAGS_MAX: usize = 32;
const TAG_TEXT_MAX: usize = 1024;

/// What a render is asked to make (`render`'s fields).
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    /// The range; `None`: from the start, to the end.
    pub from: Option<Pos>,
    pub to: Option<Pos>,
    /// What to make in the one pass, each once, in a set order.
    pub what: Vec<What>,
    pub format: Format,
    pub loudness: Option<Target>,
    pub fades: Fades,
    /// The export's name (its folder's); `None`: the recording's and the range.
    pub name: Option<String>,
    /// Tags for MP3, Opus and FLAC: `title`, `artist`, `album`, `date`, `comment` and
    /// any others, by name.
    pub tags: Vec<(String, String)>,
    /// The markers in the range as chapters.
    pub chapters: bool,
    /// Where its files go.
    pub store: Store,
}

impl Spec {
    /// From `render`'s fields: `{from?, to?, what, format?, loudness?, fades?, name?,
    /// tags?, chapters?, store?}`. `what` is one thing or a list; `format` defaults to
    /// float WAV, `chapters` to on, `store` to `"local"`.
    pub fn from_json(v: &Value) -> Result<Spec, String> {
        // (A misspelt name was passed over, and its default taken.)
        for (part, known) in [
            ("format", ["type", "bits", "kbps"].as_slice()),
            ("loudness", &["lufs", "true_peak"]),
            ("fades", &["in_s", "out_s"]),
        ] {
            if let Some(k) = idn_common::text::unknown_key(&v[part], known) {
                return Err(format!("no such field {:?}", format!("{part}.{k}")));
            }
        }
        let mut what = match &v["what"] {
            Value::Array(a) => a.iter().map(What::of).collect::<Result<Vec<_>, _>>()?,
            Value::Null => vec![What::Main],
            one => vec![What::of(one)?],
        };
        what.sort();
        what.dedup();
        if what.is_empty() {
            return Err("what: nothing to make".into());
        }
        let loudness = match &v["loudness"] {
            Value::Null => None,
            l => {
                let lufs = l["lufs"].as_f64().unwrap_or(-16.0) as f32;
                let true_peak = l["true_peak"].as_f64().unwrap_or(-1.0) as f32;
                if !(-40.0..=-5.0).contains(&lufs) {
                    return Err("loudness.lufs: -40 to -5".into());
                }
                if !(-9.0..=0.0).contains(&true_peak) {
                    return Err("loudness.true_peak: -9 to 0".into());
                }
                Some(Target { lufs, true_peak })
            }
        };
        let fade = |k: &str| match &v["fades"][k] {
            Value::Null => Ok(0.0),
            x => match x.as_f64() {
                Some(s) if (0.0..=60.0).contains(&s) => Ok(s),
                _ => Err(format!("fades.{k}: 0 to 60 seconds")),
            },
        };
        let name = match &v["name"] {
            Value::Null => None,
            Value::String(s) => {
                let s = s.trim();
                // (A hidden name: a folder the library's look never lists.)
                if !plain_name(s) {
                    return Err("name: a plain name (no folders, no leading dot)".into());
                }
                Some(s.to_owned())
            }
            _ => return Err("name: text".into()),
        };
        let mut tags = Vec::new();
        if let Some(o) = v["tags"].as_object() {
            if o.len() > TAGS_MAX {
                return Err(format!("tags: {TAGS_MAX} at most"));
            }
            for (k, t) in o {
                let text = match t {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    _ => return Err(format!("tags.{k}: text")),
                };
                let key_ok = !k.is_empty()
                    && k.len() <= 64
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !key_ok {
                    return Err(format!(
                        "tags: {k:?} is not a tag's name (letters, digits, _)"
                    ));
                }
                if text.len() > TAG_TEXT_MAX {
                    return Err(format!("tags.{k}: {TAG_TEXT_MAX} bytes at most"));
                }
                tags.push((k.to_ascii_lowercase(), text));
            }
        } else if !v["tags"].is_null() {
            return Err("tags: {name: text}".into());
        }
        Ok(Spec {
            from: Pos::of(&v["from"], "from")?,
            to: Pos::of(&v["to"], "to")?,
            what,
            format: Format::of(&v["format"])?,
            loudness,
            fades: Fades {
                in_s: fade("in_s")?,
                out_s: fade("out_s")?,
            },
            name,
            tags,
            chapters: v["chapters"].as_bool().unwrap_or(true),
            store: Store::of(&v["store"])?,
        })
    }
}

/// The longest name an export takes, bytes: room is left for what is put around it.
const NAME_MOST: usize = 120;

/// Whether `s` can name a file or folder on every system
/// ([`idn_common::fsutil::safe_name`]), 120 bytes at most.
pub fn plain_name(s: &str) -> bool {
    s.len() <= NAME_MOST && idn_common::fsutil::safe_name(s)
}

/// `s` made a plain name: what [`plain_name`] refuses replaced by `_`, dots before it
/// taken off; `export` when nothing is left.
pub fn to_plain_name(s: &str) -> String {
    let s = s.trim_start_matches(|c: char| c == '.' || c.is_whitespace());
    idn_common::fsutil::to_safe_name(s, NAME_MOST).unwrap_or_else(|| "export".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the lossy formats keep room under the true peak asked.
    #[test]
    fn lossy_formats_keep_room_under_the_peak() {
        assert_eq!(Format::Wav { float: true }.coder_room_db(), 0.0);
        assert_eq!(Format::Flac.coder_room_db(), 0.0);
        assert_eq!(Format::Mp3 { kbps: 192 }.coder_room_db(), 0.5);
        assert_eq!(Format::Opus { kbps: 96 }.coder_room_db(), 0.5);
    }

    /// A request's fields as asked, with the defaults: the main mix, float WAV, chapters.
    #[test]
    fn a_spec_from_its_fields() {
        let s = Spec::from_json(&json!({})).unwrap();
        assert_eq!(s.what, [What::Main]);
        assert_eq!(s.format, Format::Wav { float: true });
        assert!(s.chapters && s.loudness.is_none() && s.from.is_none());
        assert_eq!(s.store, Store::Local);
        let s = Spec::from_json(&json!({
            "from": 12.5, "to": {"marker": 7},
            "what": ["stems", "main", {"bus": 3}, "main"],
            "format": {"type": "mp3", "kbps": 256},
            "loudness": {"lufs": -14},
            "fades": {"out_s": 2},
            "name": "Sunday sermon",
            "tags": {"Title": "Hope", "year": 2026},
            "chapters": false,
            "store": "library",
        }))
        .unwrap();
        assert_eq!(
            (s.from, s.to),
            (Some(Pos::Seconds(12.5)), Some(Pos::Marker(7)))
        );
        assert_eq!(s.what, [What::Main, What::Bus(3), What::Stems]);
        assert_eq!(s.format, Format::Mp3 { kbps: 256 });
        assert_eq!(
            s.loudness,
            Some(Target {
                lufs: -14.0,
                true_peak: -1.0
            })
        );
        assert_eq!((s.fades.in_s, s.fades.out_s), (0.0, 2.0));
        assert_eq!(s.name.as_deref(), Some("Sunday sermon"));
        assert_eq!(
            s.tags,
            [
                ("title".to_owned(), "Hope".to_owned()),
                ("year".to_owned(), "2026".to_owned())
            ]
        );
        assert!(!s.chapters);
        assert_eq!(s.store, Store::Library);
        let s = Spec::from_json(&json!({"store": "local"})).unwrap();
        assert_eq!(s.store, Store::Local);
    }

    /// What can't be made is refused with the field's name.
    #[test]
    fn a_bad_spec_is_refused() {
        for (v, word) in [
            (json!({"what": "everything"}), "what"),
            (json!({"what": []}), "what"),
            (json!({"what": {"bus": 0}}), "what"),
            (json!({"format": "aac"}), "format"),
            (json!({"format": {"type": "wav", "bits": 16}}), "bits"),
            (json!({"format": {"type": "opus", "kbps": 999}}), "kbps"),
            (
                json!({"format": {"type": "opus", "kpbs": 96}}),
                "no such field \"format.kpbs\"",
            ),
            (
                json!({"loudness": {"lufs": -16, "true_peek": -1}}),
                "no such field \"loudness.true_peek\"",
            ),
            (json!({"fades": {"out": 2}}), "no such field \"fades.out\""),
            (json!({"from": -1}), "from"),
            (json!({"to": "end"}), "to"),
            (json!({"loudness": {"lufs": 3}}), "lufs"),
            (json!({"fades": {"in_s": 900}}), "fades"),
            (json!({"name": "a/b"}), "name"),
            (json!({"tags": {"bad key": "x"}}), "tags"),
            (json!({"tags": ["x"]}), "tags"),
            (json!({"name": ".hidden"}), "name"),
            (json!({"store": "Exports"}), "store"),
            (json!({"store": true}), "store"),
        ] {
            let e = Spec::from_json(&v).unwrap_err();
            assert!(e.contains(word), "{v}: {e}");
        }
    }

    #[test]
    fn names_made_plain() {
        assert!(plain_name("Sunday 9am"));
        assert!(!plain_name("a/b") && !plain_name("..") && !plain_name("x."));
        assert!(!plain_name(".hidden") && !plain_name("con"));
        assert!(plain_name(&"a".repeat(120)) && !plain_name(&"a".repeat(121)));
        assert_eq!(to_plain_name(".hidden"), "hidden");
        assert!(plain_name(&to_plain_name("aux")));
        assert_eq!(to_plain_name("Sun: 9/12?"), "Sun_ 9_12_");
        assert_eq!(to_plain_name("  ..  "), "export");
    }
}
