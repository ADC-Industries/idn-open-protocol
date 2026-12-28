//! The names inside what a command's schema leaves open: a title's layers and data, a scene's
//! or global layer's items, an input's filters, a show's cues and their actions. One that
//! means nothing there is refused with its place (`items[2].opacty`, places from 0). (It was
//! passed over: the default was taken for what the misspelt one said.) A title's `fields` have
//! the names a person gives them, and what is read back from the switcher's own files isn't
//! checked: a name a later version adds doesn't cost the setup.

use super::checked;
use super::parsing::{STREAM_ADD_FIELDS, STREAM_ADD_HINTS, known_fields};
use idn_common::text::unknown_key;
use serde_json::Value;

/// A scene's item, as the state's [`Layer`](super::state_schema::Layer).
const ITEM: &[&str] = &[
    "id",
    "name",
    "volunteer",
    "locked",
    "fade",
    "global",
    "source",
    "rect",
    "crop",
    "rotation",
    "opacity",
    "blend",
    "border",
    "border_colour",
    "radius",
    "key",
    "visible",
    "volume_db",
    "muted",
];
const ITEM_SOURCE: &[&str] = &["colour"];

const TITLE: &[&str] = &["layers", "fields", "data"];
const TITLE_BOX: &[&str] = &["type", "rect", "visible", "colour", "radius"];
const TITLE_PICTURE: &[&str] = &["type", "rect", "visible", "file", "opacity"];
const TITLE_TEXT: &[&str] = &[
    "type",
    "rect",
    "visible",
    "text",
    "font",
    "size",
    "bold",
    "italic",
    "colour",
    "align",
    "valign",
    "wrap",
    "line",
    "outline",
    "outline_colour",
    "shadow",
];
const TITLE_SHADOW: &[&str] = &["offset", "blur", "colour"];
const TITLE_DATA: &[&str] = &["feed", "from", "format", "every", "advance"];

const SHOW: &[&str] = &["name", "source", "cues"];
const CUE: &[&str] = &["name", "notes", "kind", "length", "follow", "actions"];

/// The keys of a cue's action `kind`; `None`: no such kind, which its parser says.
fn action_keys(kind: &str) -> Option<&'static [&'static str]> {
    let keys: &'static [&'static str] = match kind {
        "switcher" => &["do", "command", "body"],
        "mixer" => &["do", "desk", "url", "snapshot"],
        "http" => &["do", "method", "url", "body"],
        "osc" => &["do", "to", "path", "args"],
        _ => return None,
    };
    Some(keys)
}

/// The keys of a title's layer of the type `ty`, as [`action_keys`].
fn title_layer_keys(ty: &str) -> Option<&'static [&'static str]> {
    Some(match ty {
        "text" => TITLE_TEXT,
        "box" => TITLE_BOX,
        "picture" => TITLE_PICTURE,
        _ => return None,
    })
}

/// Why something inside `cmd`'s body `v` has a name that means nothing there.
pub(super) fn check(cmd: &str, v: &Value) -> Result<(), String> {
    match cmd {
        "scene_items" => each(&v["items"], "items", item),
        "global_layer" => item(&v["layer"], "layer"),
        "filters" => each(&v["filters"], "filters", filter),
        "title" => layers_and_data(v, ""),
        "add_input" | "title_template" => title(&v["title"], "title"),
        "show_set" => {
            only(&v["show"], "show", SHOW)?;
            each(&v["show"]["cues"], "show.cues", cue)
        }
        "cue_add" | "cue_update" => cue(&v["cue"], "cue"),
        _ => Ok(()),
    }
}

/// Refuses `v`, given at `at`, for a key not among `known`.
fn only(v: &Value, at: &str, known: &[&str]) -> Result<(), String> {
    match unknown_key(v, known) {
        Some(k) => Err(format!("no such field {:?}", format!("{at}.{k}"))),
        None => Ok(()),
    }
}

/// `look` at each of the list `v`, with its place.
fn each(
    v: &Value,
    at: &str,
    look: impl Fn(&Value, &str) -> Result<(), String>,
) -> Result<(), String> {
    let mut all = v.as_array().into_iter().flatten().enumerate();
    all.try_for_each(|(i, x)| look(x, &format!("{at}[{i}]")))
}

fn item(v: &Value, at: &str) -> Result<(), String> {
    only(v, at, ITEM)?;
    only(&v["source"], &format!("{at}.source"), ITEM_SOURCE)
}

/// (Its keys are those of the filters' own schema.)
fn filter(v: &Value, at: &str) -> Result<(), String> {
    let of_type = crate::filter::SCHEMA.iter().find(|f| v["type"] == f.0);
    let Some((_, _, settings)) = of_type else {
        return Ok(());
    };
    let mut known = vec!["type", "on"];
    known.extend(settings.iter().map(|s| s.0));
    only(v, at, &known)
}

fn title(v: &Value, at: &str) -> Result<(), String> {
    only(v, at, TITLE)?;
    layers_and_data(v, &format!("{at}."))
}

/// A title's layers and data, `before` what stands before their names.
fn layers_and_data(v: &Value, before: &str) -> Result<(), String> {
    each(&v["layers"], &format!("{before}layers"), title_layer)?;
    only(&v["data"], &format!("{before}data"), TITLE_DATA)
}

fn title_layer(v: &Value, at: &str) -> Result<(), String> {
    if let Some(known) = title_layer_keys(v["type"].as_str().unwrap_or("text")) {
        only(v, at, known)?;
    }
    only(&v["shadow"], &format!("{at}.shadow"), TITLE_SHADOW)
}

fn cue(v: &Value, at: &str) -> Result<(), String> {
    only(v, at, CUE)?;
    each(&v["actions"], &format!("{at}.actions"), action)
}

/// (A switcher command's body is held against that command, as when the cue fires.)
fn action(v: &Value, at: &str) -> Result<(), String> {
    let kind = v["do"].as_str().unwrap_or("");
    if let Some(known) = action_keys(kind) {
        only(v, at, known)?;
    }
    let (Some(command), "switcher") = (v["command"].as_str(), kind) else {
        return Ok(());
    };
    let (command, body) = (command.trim(), &v["body"]);
    let held = match command {
        "stream_add" => known_fields(command, body, STREAM_ADD_FIELDS, STREAM_ADD_HINTS),
        _ => Ok(()),
    };
    held.and_then(|()| checked::check(command, body))
        .map_err(|e| format!("{at}.body: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeSet;

    fn keys(v: &Value) -> BTreeSet<&str> {
        v.as_object().unwrap().keys().map(String::as_str).collect()
    }

    fn set<'a>(known: &[&'a str]) -> BTreeSet<&'a str> {
        known.iter().copied().collect()
    }

    /// What the state shows of each may be sent back, and nothing is listed that it hasn't.
    #[test]
    fn the_names_are_those_the_state_shows() {
        let item = crate::scene::Item::default().to_json();
        assert_eq!(keys(&item), set(ITEM));
        for (ty, known) in [
            ("text", TITLE_TEXT),
            ("box", TITLE_BOX),
            ("picture", TITLE_PICTURE),
        ] {
            let given = json!({"type": ty, "file": "a.png", "shadow": {}});
            let shown = crate::title::Layer::from_json(&given).unwrap().to_json();
            assert_eq!(keys(&shown), set(known), "{ty}");
            if ty == "text" {
                assert_eq!(keys(&shown["shadow"]), set(TITLE_SHADOW));
            }
        }
        let title = crate::title::Title::default().to_json();
        assert_eq!(keys(&title), set(TITLE));
        let mut data = BTreeSet::new();
        let sources = [json!({"feed": "A"}), json!({"from": "a.csv"})]
            .map(|d| crate::data::Source::from_json(&d).unwrap().to_json());
        sources.iter().for_each(|s| data.extend(keys(s)));
        assert_eq!(data, set(TITLE_DATA));
        assert_eq!(keys(&crate::show::Show::default().to_json()), set(SHOW));
        assert_eq!(keys(&crate::show::Cue::default().to_json()), set(CUE));
        for (ty, _, _) in crate::filter::SCHEMA {
            let given = json!({"type": ty, "file": "a.png"});
            let shown = crate::filter::Item::from_json(&given).unwrap().to_json();
            assert_eq!(filter(&shown, "f"), Ok(()), "{ty}");
        }
    }

    #[test]
    fn a_misspelt_name_is_refused_with_its_place() {
        let action = |a: Value| json!({"show": {"cues": [{"name": "A"}, {"actions": [a]}]}});
        for (cmd, body, why) in [
            (
                "scene_items",
                json!({"items": [{"source": 1}, {}, {"source": 1, "opacty": 0.5}]}),
                "no such field \"items[2].opacty\"",
            ),
            (
                "scene_items",
                json!({"items": [{"source": {"color": "#ffffff"}}]}),
                "no such field \"items[0].source.color\"",
            ),
            (
                "global_layer",
                json!({"layer": {"source": 1, "rects": []}}),
                "no such field \"layer.rects\"",
            ),
            (
                "filters",
                json!({"filters": [{"type": "correct", "gama": 2}]}),
                "no such field \"filters[0].gama\"",
            ),
            (
                "filters",
                json!({"filters": [{"type": "sharpen", "gamma": 2}]}),
                "no such field \"filters[0].gamma\"",
            ),
            (
                "title",
                json!({"id": 1, "layers": [{"text": "A", "sise": 0.1}]}),
                "no such field \"layers[0].sise\"",
            ),
            (
                "title",
                json!({"id": 1, "layers": [{"shadow": {"soft": 1}}]}),
                "no such field \"layers[0].shadow.soft\"",
            ),
            (
                "add_input",
                json!({"title": {"layers": [], "data": {"feed": "A", "evry": 5}}}),
                "no such field \"title.data.evry\"",
            ),
            (
                "title_template",
                json!({"name": "A", "title": {"layers": [], "field": {}}}),
                "no such field \"title.field\"",
            ),
            (
                "show_set",
                json!({"show": {"cue": []}}),
                "no such field \"show.cue\"",
            ),
            (
                "show_set",
                action(json!({"do": "osc", "to": "h:1", "path": "/a", "arg": []})),
                "no such field \"show.cues[1].actions[0].arg\"",
            ),
            (
                "show_set",
                action(json!({"do": "switcher", "command": "tbar", "body": {"positon": 1}})),
                "show.cues[1].actions[0].body: tbar: no such field \"positon\"",
            ),
            (
                "cue_update",
                json!({"n": 1, "cue": {"folow": 5}}),
                "no such field \"cue.folow\"",
            ),
        ] {
            assert_eq!(check(cmd, &body), Err(why.to_owned()), "{cmd} {body}");
            // (And through the command, which says which.)
            let e = checked::check(cmd, &body).unwrap_err();
            assert_eq!(e, format!("{cmd}: {why}"));
        }
        let e = check(
            "cue_add",
            &json!({"cue": {"actions": [{"do": "switcher", "command": "stream_add",
                "body": {"url": "srt://h", "width": 1280}}]}}),
        );
        let e = e.unwrap_err();
        assert!(
            e.starts_with("cue.actions[0].body: unknown field `width`"),
            "{e}"
        );
    }

    /// A title's fields are a person's own names, a null asks for nothing, a label stands for
    /// an input, and a type there isn't is its parser's to refuse.
    #[test]
    fn what_is_free_goes_through() {
        for (cmd, body) in [
            (
                "title",
                json!({"id": 1, "layers": [{"type": "box", "gone": null}], "fields": {"Any": 1}}),
            ),
            (
                "title",
                json!({"id": 1, "layers": [{"type": "star", "x": 1}]}),
            ),
            ("filters", json!({"filters": [{"type": "blur", "x": 1}]})),
            ("title_template", json!({"name": "A", "title": null})),
            ("add_input", json!({"colour": "#ffffff"})),
            (
                "cue_add",
                json!({"cue": {"actions": [
                    {"do": "switcher", "command": "program", "body": {"input": "Wide"}},
                    {"do": "switcher", "command": "cut"},
                ]}}),
            ),
        ] {
            assert_eq!(check(cmd, &body), Ok(()), "{cmd} {body}");
        }
    }
}
