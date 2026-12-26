//! The model behind a host's outputs settings: the saved settings of its program output
//! and its preview output in one JSON object, their defaults, the settings each output is
//! made with ([`crate::OutputSettings`]'s keys), and a change checked before it is taken.

use idn_open_protocol::discovery::extra_source_name;
use idn_open_protocol::secure::check_passphrase;
use serde_json::{Value, json};

/// The settings as first saved: both outputs off, named after the host.
pub fn defaults() -> Value {
    let name = crate::host().name;
    json!({
        "enabled": false, "name": name, "quality": 92, "encoding": "machine",
        "preview_enabled": false, "preview_name": extra_source_name(name, "Preview"),
        "video_threads": 0, "use_node": true, "passphrase": "", "server": "", "trust_dir": "",
    })
}

/// `saved` over [`defaults`]: a key saved wins, a key missing keeps its default.
pub fn with_defaults(saved: Option<&Value>) -> Value {
    let mut settings = defaults();
    if let (Some(d), Some(o)) = (settings.as_object_mut(), saved.and_then(Value::as_object)) {
        for (k, v) in o {
            d.insert(k.clone(), v.clone());
        }
    }
    settings
}

/// The settings an output is made with: the shared ones, its name and role.
pub fn for_output(settings: &Value, preview: bool) -> Value {
    let mut o = settings.clone();
    if let Some(m) = o.as_object_mut() {
        if preview {
            let name = m
                .get("preview_name")
                .cloned()
                .unwrap_or_else(|| json!(extra_source_name(crate::host().name, "Preview")));
            m.insert("name".into(), name);
        }
        for k in ["enabled", "preview_enabled", "preview_name"] {
            m.remove(k);
        }
        m.insert(
            "role".into(),
            json!(if preview { "preview" } else { "program" }),
        );
    }
    o
}

/// Whether `settings` hold a passphrase.
pub fn has_passphrase(settings: &Value) -> bool {
    settings["passphrase"]
        .as_str()
        .is_some_and(|p| !p.is_empty())
}

/// `patch` (a change: some keys, each of the right kind) applied to a copy of
/// `current`; an error names the first wrong key, and then nothing changes.
pub fn apply_patch(current: &Value, patch: &Value) -> Result<Value, String> {
    let obj = patch.as_object().ok_or("a JSON object")?;
    let mut next = current.clone();
    for (k, val) in obj {
        let ok = match k.as_str() {
            "enabled" | "use_node" | "preview_enabled" => val.is_boolean(),
            "quality" => val.as_i64().is_some_and(|q| (50..=100).contains(&q)),
            "video_threads" => val.as_i64().is_some_and(|t| (0..=64).contains(&t)),
            "encoding" => val
                .as_str()
                .is_some_and(|e| ["machine", "auto", "offer", "cpu", "force"].contains(&e)),
            "name" | "preview_name" => val
                .as_str()
                .is_some_and(|n| !n.trim().is_empty() && n.len() <= 100),
            "passphrase" => val
                .as_str()
                .is_some_and(|p| p.is_empty() || check_passphrase(p).is_ok()),
            "server" => val.is_string(),
            "trust_dir" => val.as_str().is_some_and(|d| !crate::is_network_path(d)),
            _ => return Err(format!("no setting {k:?}")),
        };
        if !ok {
            return Err(format!("{k}: not a valid value"));
        }
        next[k] = if k.ends_with("name") {
            json!(val.as_str().unwrap_or("").trim())
        } else {
            val.clone()
        };
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change is taken whole or not at all; names are trimmed; each output gets its
    /// own name and role and none of the keys that only say which output is on.
    #[test]
    fn a_change_is_checked_and_each_output_gets_its_settings() {
        let s = with_defaults(Some(&json!({"quality": 80})));
        assert_eq!(s["quality"], 80);
        assert_eq!(s["encoding"], "machine");
        assert!(apply_patch(&s, &json!({"quality": 10})).is_err());
        assert!(apply_patch(&s, &json!({"name": "A", "bogus": 1})).is_err());
        let s = apply_patch(&s, &json!({"name": " Stage ", "preview_name": "Cue"})).unwrap();
        assert_eq!(s["name"], "Stage");
        let p = for_output(&s, false);
        assert_eq!(
            (p["name"].clone(), p["role"].clone()),
            (json!("Stage"), json!("program"))
        );
        assert!(p.get("enabled").is_none() && p.get("preview_name").is_none());
        let p = for_output(&s, true);
        assert_eq!(
            (p["name"].clone(), p["role"].clone()),
            (json!("Cue"), json!("preview"))
        );
        assert!(!has_passphrase(&s));
        let long = json!({"passphrase": "twelve chars"});
        assert!(has_passphrase(&apply_patch(&s, &long).unwrap()));
        // One too short is refused as it is set; none is taken.
        assert!(apply_patch(&s, &json!({"passphrase": "x"})).is_err());
        assert!(apply_patch(&s, &json!({"passphrase": ""})).is_ok());
        // A trust directory is on this machine.
        assert!(apply_patch(&s, &json!({"trust_dir": r"\\host\share"})).is_err());
        assert!(apply_patch(&s, &json!({"trust_dir": "/var/lib/idn"})).is_ok());
    }
}
