//! An event as it is kept: made whole and within its size, and what of it a caller below
//! Operator reads.

use super::*;

/// What happened to a machine as the site tells it, whichever side saw it: `online`,
/// `offline`, `joined`, `left` or `revoked` (`what`) of the machine `fp`, with its `name`
/// for people and its level as an MQTT topic (`topic`).
pub(crate) fn machine_event(what: &str, fp: &str, name: &str, topic: Option<&str>) -> Value {
    let who = if name.is_empty() {
        fp.get(..16).unwrap_or(fp)
    } else {
        name
    };
    let (level, said) = match what {
        "online" => ("ok", "is connected"),
        "offline" => ("warning", "lost its connection"),
        "joined" => ("ok", "joined the site"),
        "left" => ("info", "left the site"),
        "revoked" => ("warning", "was removed from the site"),
        other => ("info", other),
    };
    serde_json::json!({
        "event": what, "level": level, "text": format!("{who} {said}"),
        "fingerprint": fp, "machine": topic, "name": (!name.is_empty()).then_some(name),
    })
}

/// An event as a caller below Operator reads it (§SM.3.2): a request's payload left out,
/// marked `payload_hidden`; everything else, its `text` too, kept.
pub(crate) fn without_payload(v: &mut Value) {
    if let Some(o) = v.as_object_mut() {
        let mut had = false;
        for k in ["payload", "payload_b64"] {
            had |= o.remove(k).is_some();
        }
        if had {
            o.insert("payload_hidden".into(), true.into());
        }
    }
}

/// `ev` within [`EVENT_MOST`] as it is kept: a larger one loses its largest fields, long texts
/// cut and the rest left out, and says so (`cut: true`). (An event may carry what a machine
/// sent.)
pub(super) fn bounded(mut ev: Value) -> Value {
    let size = |v: &Value| v.to_string().len();
    let mut left = size(&ev);
    if left <= EVENT_MOST {
        return ev;
    }
    if let Some(o) = ev.as_object_mut() {
        let mut fields: Vec<(usize, String)> =
            o.iter().map(|(k, v)| (size(v), k.clone())).collect();
        fields.sort();
        while left > EVENT_MOST
            && let Some((bytes, k)) = fields.pop()
        {
            left = left.saturating_sub(bytes);
            match o.get_mut(&k) {
                Some(Value::String(s)) => *s = s.chars().take(256).collect(),
                _ => drop(o.remove(&k)),
            }
        }
        o.insert("cut".into(), true.into());
    }
    ev
}

/// An event made whole before it is kept: `msg: "event"`, its own `id` (one it came with
/// moved to `ref`), `time_ms`, and the typed fields (`type: "event"`, `level`, `text`,
/// `at`) it lacks: `info`, and a text from its name and machine. A `type` other than
/// `event` it came with moves to `item_type`.
pub(crate) fn complete(ev: Value) -> Value {
    let mut ev = match ev {
        Value::Object(m) => Value::Object(m),
        other => serde_json::json!({ "event": "note", "value": other }),
    };
    ev["msg"] = "event".into();
    // `type: "event"` on every entry (§SM.7.5): on the push channel `type` says what a
    // message is. A request's own kind is its `item_type`; one
    // still given as `type` moves there.
    if let Some(t) = ev
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| *t != "event")
        && ev.get("item_type").is_none()
    {
        ev["item_type"] = t.to_owned().into();
    }
    ev["type"] = "event".into();
    if let Some(own) = ev.as_object_mut().and_then(|o| o.remove("id")) {
        ev["ref"] = own;
    }
    ev["id"] = idn_open_protocol::random::token_hex(16).into();
    let ms = match ev.get("time_ms").and_then(Value::as_i64) {
        Some(ms) => ms,
        None => match ev.get("at").and_then(Value::as_u64) {
            Some(s) => (s as i64).saturating_mul(1000),
            None => idn_common::epoch::millis() as i64,
        },
    };
    ev["time_ms"] = ms.into();
    if ev.get("at").is_none() {
        ev["at"] = (ms.max(0) as u64 / 1000).into();
    }
    if ev.get("level").and_then(Value::as_str).is_none() {
        ev["level"] = "info".into();
    }
    if ev.get("text").and_then(Value::as_str).is_none() {
        let what = ev["event"].as_str().unwrap_or("event").to_owned();
        let who = ["name", "machine", "fingerprint"]
            .iter()
            .find_map(|k| ev[*k].as_str().filter(|s| !s.is_empty()).map(str::to_owned));
        ev["text"] = match who {
            Some(w) => format!("{w}: {what}"),
            None => what,
        }
        .into();
    }
    ev
}
