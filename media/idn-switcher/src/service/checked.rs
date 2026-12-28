//! A command's body held against its typed form ([`Command`](super::Command)'s schema)
//! before it runs, as the desk does: a field the command doesn't have, or one of another
//! kind, is refused, naming it. (It was passed over: the command did nothing, or something
//! else than asked, and answered ok.) What is missing, and what a value may be, the command
//! says itself. (What the schema leaves open, a title's layers or a show's cues: [`inside`].)
//!
//! [`inside`]: super::inside

use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// The commands' schema, taken apart once.
struct Forms {
    defs: Value,
    /// Each command's body, by its name.
    bodies: BTreeMap<String, Value>,
}

fn forms() -> &'static Forms {
    static FORMS: OnceLock<Forms> = OnceLock::new();
    FORMS.get_or_init(|| {
        let mut all = super::typed::schema();
        let list = match all["oneOf"].take() {
            Value::Null => all["anyOf"].take(),
            l => l,
        };
        let bodies = list.as_array().into_iter().flatten().filter_map(|c| {
            let (parts, cmd) = (&c["properties"], &c["properties"]["cmd"]);
            let name = cmd["const"].as_str().or(cmd["enum"][0].as_str())?;
            Some((name.to_owned(), parts["body"].clone()))
        });
        Forms {
            bodies: bodies.collect(),
            defs: all["$defs"].take(),
        }
    })
}

/// Why `v` isn't a body of `cmd`. A field given as null asks for nothing: let through. So
/// is a command there isn't, which is refused as it runs.
pub(super) fn check(cmd: &str, v: &Value) -> Result<(), String> {
    let f = forms();
    let Some(body) = f.bodies.get(cmd).filter(|_| !v.is_null()) else {
        return Ok(());
    };
    let given = v
        .as_object()
        .ok_or_else(|| format!("{cmd}: its body is an object"))?;
    for (k, x) in given.iter().filter(|(_, x)| !x.is_null()) {
        // An input by its label, under any of the names a cue gives it; and a cue's number.
        let label = matches!(k.as_str(), "input" | "camera") && x.is_string();
        let known = &body["properties"][k.as_str()];
        if known.is_null() {
            let cue = k == "cue" && matches!(cmd, "cue_standby" | "cue_fire");
            // (`stream_add` refuses them itself, with the right name where it knows it.)
            if (label && takes_input(cmd)) || cue || cmd == "stream_add" {
                continue;
            }
            return Err(format!("{cmd}: no such field {k:?}"));
        }
        if !label {
            f.held(known, x, k).map_err(|e| format!("{cmd}: {e}"))?;
        }
    }
    super::inside::check(cmd, v).map_err(|e| format!("{cmd}: {e}"))
}

/// Whether `cmd` has the field `key`.
pub(super) fn takes(cmd: &str, key: &str) -> bool {
    let body = forms().bodies.get(cmd);
    body.is_some_and(|b| !b["properties"][key].is_null())
}

/// Whether `cmd` takes an input as its `id`: by number or label.
pub(super) fn takes_input(cmd: &str) -> bool {
    let f = forms();
    let id = f.bodies.get(cmd).map(|b| &b["properties"]["id"]);
    id.filter(|id| !id.is_null())
        .is_some_and(|id| f.fits(id, &Value::from("label")) && f.fits(id, &Value::from(1)))
}

impl Forms {
    /// `s` itself: what it refers to, and what it is when it is given.
    fn whole<'a>(&'a self, mut s: &'a Value) -> &'a Value {
        loop {
            if let Some(name) = s["$ref"].as_str().and_then(|r| r.rsplit('/').next()) {
                s = &self.defs[name];
                continue;
            }
            let any = s["anyOf"].as_array().into_iter().flatten();
            let mut given = any.filter(|s| s["type"] != "null");
            match (given.next(), given.next()) {
                (Some(one), None) => s = one,
                _ => return s,
            }
        }
    }

    /// The kinds of value `s` takes (JSON schema's names); none: any.
    fn kinds<'a>(&'a self, s: &'a Value) -> Vec<&'a str> {
        let s = self.whole(s);
        let several = s["anyOf"].as_array().or(s["oneOf"].as_array());
        let mut kinds: Vec<&str> = match (several, &s["type"]) {
            (Some(list), _) => list.iter().flat_map(|s| self.kinds(s)).collect(),
            (None, Value::String(t)) => vec![t],
            (None, Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        kinds.retain(|k| *k != "null");
        kinds.sort_unstable();
        kinds.dedup();
        kinds
    }

    fn fits(&self, s: &Value, x: &Value) -> bool {
        let kinds = self.kinds(s);
        kinds.is_empty()
            || kinds.iter().any(|k| match *k {
                "string" => x.is_string(),
                "integer" => x.is_i64() || x.is_u64(),
                "number" => x.is_number(),
                "boolean" => x.is_boolean(),
                "array" => x.is_array(),
                "object" => x.is_object(),
                _ => true,
            })
    }

    /// Why `x`, given `at` that field, isn't what `s` says; its own fields too.
    fn held(&self, s: &Value, x: &Value, at: &str) -> Result<(), String> {
        if !self.fits(s, x) {
            let wanted: Vec<&str> = self.kinds(s).into_iter().map(said).collect();
            return Err(format!("{at}: {}", wanted.join(" or ")));
        }
        let fields = self.whole(s)["properties"].as_object();
        let (Some(fields), Some(given)) = (fields, x.as_object()) else {
            return Ok(());
        };
        for (k, x) in given.iter().filter(|(_, x)| !x.is_null()) {
            let at = format!("{at}.{k}");
            let s = fields
                .get(k)
                .ok_or_else(|| format!("no such field {at:?}"))?;
            self.held(s, x, &at)?;
        }
        Ok(())
    }
}

/// A kind of value, for a person.
fn said(kind: &str) -> &str {
    match kind {
        "string" => "a text",
        "integer" => "a whole number",
        "number" => "a number",
        "boolean" => "true or false",
        "array" => "a list",
        "object" => "an object",
        k => k,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_field_misspelt_or_of_another_kind_is_refused_by_name() {
        for (cmd, body, why) in [
            (
                "tbar",
                json!({"positon": 0.5}),
                "tbar: no such field \"positon\"",
            ),
            (
                "tbar",
                json!({"position": "half"}),
                "tbar: position: a number",
            ),
            ("cut", json!({"id": 1}), "cut: no such field \"id\""),
            ("cut", json!([1]), "cut: its body is an object"),
            (
                "keep_active",
                json!({"id": 1, "on": "yes"}),
                "keep_active: on: true or false",
            ),
            (
                "stream_pause",
                json!({"id": 1.5}),
                "stream_pause: id: a whole number",
            ),
            (
                "program",
                json!({"id": true}),
                "program: id: a whole number or a text",
            ),
            (
                "add_input",
                json!({"list": {"items": [], "shufle": true}}),
                "add_input: no such field \"list.shufle\"",
            ),
            (
                "add_input",
                json!({"virtual": {"input": 1, "view": {"zoom": "2"}}}),
                "add_input: virtual.view.zoom: a number",
            ),
            // (Neither is an input's id: a label there names nothing.)
            (
                "stream_remove",
                json!({"id": 1, "input": "Cam"}),
                "stream_remove: no such field \"input\"",
            ),
        ] {
            assert_eq!(check(cmd, &body), Err(why.to_owned()), "{cmd} {body}");
        }
    }

    #[test]
    fn labels_nulls_and_what_the_command_says_itself_go_through() {
        for (cmd, body) in [
            ("program", json!({"input": "Wide"})),
            ("ptz", json!({"camera": "Cam 1", "move": "stop"})),
            ("stinger", json!({"n": 1, "input": "Clip"})),
            ("cue_fire", json!({"cue": 2})),
            ("tbar", json!({"position": null, "gone": null})),
            ("tbar", json!({"position": 1})),
            ("cut", Value::Null),
            ("timer", json!({"name": "A", "seconds": "5:00"})),
            ("audio", json!({"source": {"card": null}})),
            (
                "add_input",
                json!({"list": {"items": ["a.mp4"], "loop": false, "paused": true}}),
            ),
            // (Missing, and a word it doesn't have: the command's own words.)
            ("recordings", json!({})),
            ("list", json!({"id": 1, "action": "fly"})),
            ("no_such", json!({"x": 1})),
        ] {
            assert_eq!(check(cmd, &body), Ok(()), "{cmd} {body}");
        }
        assert!(takes_input("program") && !takes_input("stream_remove") && !takes_input("cut"));
        assert!(!takes_input("destination_remove") && !takes_input("global_layer_remove"));
        assert!(takes("monitor_solo", "input") && !takes("program", "input"));
    }
}
