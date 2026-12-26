//! Addresses shown without their secrets: a camera's password, a stream's key. What the
//! switcher shows (its state, its errors, its log) has them hidden; what it keeps in its
//! folder has them whole, and an administrator may ask for one (`address_whole`).

use idn_common::text::{UrlMask, url_masked};
use serde_json::Value;

/// The query keys whose values [`hide_password`] hides, in any case.
const SECRET_KEYS: [&str; 14] = [
    "passphrase",
    "password",
    "pass",
    "pwd",
    "token",
    "access_token",
    "key",
    "apikey",
    "api_key",
    "secret",
    "sig",
    "signature",
    "streamid",
    "auth",
];

/// The fields of an input, a title, a filter, a list or a command's body that may hold an
/// address.
const ADDRESS_FIELDS: [&str; 11] = [
    "backup", "file", "from", "item", "items", "network", "path", "picture", "pictures", "stream",
    "url",
];

/// An address with its password (`user:password@`) as `user:***@`; also each secret in its
/// query ([`SECRET_KEYS`]: SRT's `passphrase=`, `password=`, `token=`…), and the last part
/// of an RTMP address's path: its stream key (`rtmp://host/app/***`).
pub(crate) fn hide_password(url: &str) -> String {
    url_masked(
        url,
        &UrlMask {
            mark: "***",
            keep_user: true,
            query_keys: Some(&SECRET_KEYS),
        },
    )
}

/// Whether an address is RTMP's, whose path ends with the stream's key.
pub(crate) fn is_rtmp(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("rtmp") || scheme.eq_ignore_ascii_case("rtmps")
    })
}

/// The addresses in `v`'s [`ADDRESS_FIELDS`] that hold a secret, each with how it is shown,
/// in their order (several in one field, separated by `|`, each on its own too).
fn secrets_in(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    gather(v, false, &mut |s| {
        add_secret(s, &mut out);
        if s.contains('|') {
            s.split('|')
                .for_each(|part| add_secret(part.trim(), &mut out));
        }
    });
    out
}

/// `s` with how it is shown, if it is an address that holds a secret.
fn add_secret(s: &str, out: &mut Vec<(String, String)>) {
    if s.contains("://") {
        let shown = hide_password(s);
        if shown != s {
            out.push((s.to_owned(), shown));
        }
    }
}

/// `f` over each text in `v`'s [`ADDRESS_FIELDS`]; `address`: whether `v` is in one.
fn gather(v: &Value, address: bool, f: &mut impl FnMut(&str)) {
    match v {
        Value::String(s) if address => f(s.trim()),
        Value::Array(a) => a.iter().for_each(|x| gather(x, address, f)),
        Value::Object(m) => m
            .iter()
            .for_each(|(k, x)| gather(x, ADDRESS_FIELDS.contains(&k.as_str()), f)),
        _ => {}
    }
}

/// One address in a kept value: where it stands (a JSON pointer), whole, and whether it is
/// shown masked.
struct Found {
    at: String,
    whole: String,
    masked: bool,
}

/// Every address in `v`'s [`ADDRESS_FIELDS`], in their order.
fn addresses_in(v: &Value) -> Vec<Found> {
    fn walk(v: &Value, address: bool, at: &str, out: &mut Vec<Found>) {
        match v {
            Value::String(s) if address && s.contains("://") => {
                let hidden = |s: &str| hide_password(s) != s;
                out.push(Found {
                    at: at.to_owned(),
                    whole: s.clone(),
                    // (Several in one field, as `secrets_in` has them.)
                    masked: hidden(s.trim()) || s.split('|').any(|p| hidden(p.trim())),
                });
            }
            Value::Array(a) => a
                .iter()
                .enumerate()
                .for_each(|(i, x)| walk(x, address, &format!("{at}/{i}"), out)),
            Value::Object(m) => m.iter().for_each(|(k, x)| {
                let key = k.replace('~', "~0").replace('/', "~1");
                walk(
                    x,
                    ADDRESS_FIELDS.contains(&k.as_str()),
                    &format!("{at}/{key}"),
                    out,
                );
            }),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, false, "", &mut out);
    out
}

/// The address at `at` (a JSON pointer) in `v`, a value as it is kept, whole; without `at`
/// the one shown masked there, or the only one. Several: an error with where each stands,
/// never what it is.
pub(crate) fn whole_address(v: &Value, at: Option<&str>) -> Result<String, String> {
    /// The most places an error lists.
    const LISTED: usize = 16;
    let mut found = addresses_in(v);
    if let Some(at) = at
        && let Some(k) = found.iter().position(|f| f.at == at)
    {
        return Ok(found.swap_remove(k).whole);
    }
    if found.iter().any(|f| f.masked) {
        found.retain(|f| f.masked);
    }
    // One address standing in two places is one.
    let mut seen = std::collections::BTreeSet::new();
    found.retain(|f| seen.insert(f.whole.clone()));
    if at.is_none() && found.len() == 1 {
        return Ok(found.remove(0).whole);
    }
    if found.is_empty() {
        return Err("no address there".into());
    }
    let more = if found.len() > LISTED { ", …" } else { "" };
    let places: Vec<&str> = found.iter().take(LISTED).map(|f| f.at.as_str()).collect();
    Err(format!("at: one of {}{more}", places.join(", ")))
}

/// `f` over every text in `v`; `address`: whether it is in one of [`ADDRESS_FIELDS`].
fn each_text(v: &mut Value, address: bool, f: &mut impl FnMut(&mut String, bool)) {
    match v {
        Value::String(s) => f(s, address),
        Value::Array(a) => a.iter_mut().for_each(|x| each_text(x, address, f)),
        Value::Object(m) => m
            .iter_mut()
            .for_each(|(k, x)| each_text(x, ADDRESS_FIELDS.contains(&k.as_str()), f)),
        _ => {}
    }
}

/// The longest first: an address that begins with another isn't cut short by it.
fn longest_first(mut found: Vec<(String, String)>) -> Vec<(String, String)> {
    found.sort_by_key(|(whole, _)| std::cmp::Reverse(whole.len()));
    found
}

/// Hides the secrets of the addresses in `v` wherever they stand in it (a label or an
/// error can quote one).
pub(crate) fn hide_addresses(v: &mut Value) {
    let found = longest_first(secrets_in(v));
    if found.is_empty() {
        return;
    }
    each_text(v, false, &mut |s, _| {
        for (whole, shown) in &found {
            if s.contains(whole.as_str()) {
                *s = s.replace(whole.as_str(), shown);
            }
        }
    });
}

/// `text` (an error about `v`, a log line) with the secrets of `v`'s addresses hidden.
pub(crate) fn hide_in_text(text: &str, v: &Value) -> String {
    longest_first(secrets_in(v))
        .iter()
        .fold(text.to_owned(), |t, (whole, shown)| t.replace(whole, shown))
}

/// The addresses of `v`, read from the state with their secrets hidden and sent back in an
/// edit, whole again as `was` has them: changing a title's text keeps its data's password.
/// Several shown alike are taken in their order while as many come back as there were; with
/// one of them gone or added nothing says which is which, and the error asks for it whole.
/// (The one left got the secret of the one removed.)
pub(crate) fn whole_addresses(v: &mut Value, was: &Value) -> Result<(), String> {
    make_whole(v, was, true)
}

/// As [`whole_addresses`], for a part copied from anywhere in `was`: several shown alike are
/// never told by their order.
pub(crate) fn whole_copies(v: &mut Value, was: &Value) -> Result<(), String> {
    make_whole(v, was, false)
}

fn make_whole(v: &mut Value, was: &Value, in_order: bool) -> Result<(), String> {
    use std::collections::BTreeMap;
    let all = secrets_in(was);
    if all.is_empty() {
        return Ok(());
    }
    // (Each field as it stands, several addresses in it too, as the state shows it.)
    let mut fields = Vec::new();
    gather(was, false, &mut |s| {
        let shown = hide_in_text(s, &serde_json::json!({ "url": s }));
        if shown != s {
            fields.push((s.to_owned(), shown));
        }
    });
    let mut back = BTreeMap::<String, usize>::new();
    gather(v, true, &mut |s| {
        *back.entry(s.to_owned()).or_default() += 1
    });
    for (shown, n) in &back {
        let kept = kept_as(&fields, &all, shown);
        let alike = kept.iter().any(|w| *w != kept[0]);
        if alike && !(in_order && kept.len() == *n) {
            return Err(format!(
                "{shown}: more than one address here is shown so: send this one whole"
            ));
        }
    }
    let mut taken = BTreeMap::<String, usize>::new();
    each_text(v, true, &mut |s, address| {
        if !address {
            return;
        }
        let kept = kept_as(&fields, &all, s.trim());
        let k = taken.entry(s.trim().to_owned()).or_default();
        // (One address for any number of places, else one each, in their order.)
        if let Some(whole) = kept.get(*k).or(kept.last()) {
            *s = (*whole).to_owned();
        }
        *k += 1;
    });
    Ok(())
}

/// The addresses shown as `shown`, whole, in their order: whole `fields`, or, only where none
/// is shown so, one of several in a field (among `all`).
fn kept_as<'a>(
    fields: &'a [(String, String)],
    all: &'a [(String, String)],
    shown: &str,
) -> Vec<&'a str> {
    let of = |list: &'a [(String, String)]| -> Vec<&'a str> {
        let found = list.iter().filter(|f| f.1 == shown);
        found.map(|f| f.0.as_str()).collect()
    };
    let kept = of(fields);
    if kept.is_empty() { of(all) } else { kept }
}

/// A list's `items` sent back as the state shows them, each address whole again as the kept
/// item (`was`) of the same `id` has it.
#[cfg(feature = "ffmpeg")]
pub(crate) fn whole_items(items: &mut Value, was: &Value) {
    for item in items.as_array_mut().into_iter().flatten() {
        let Some(id) = item["id"].as_u64() else {
            continue;
        };
        let mut kept = was.as_array().into_iter().flatten();
        let whole = kept
            .find(|w| w["id"].as_u64() == Some(id))
            .and_then(|w| w["path"].as_str());
        if let (Some(whole), Some(path)) = (whole, item["path"].as_str())
            && path.trim() == hide_password(whole.trim())
        {
            item["path"] = Value::from(whole);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_secret_is_hidden_wherever_its_address_stands() {
        let raw = "rtsp://cam:hunter2@10.0.0.9/s1?token=abc";
        let shown = "rtsp://cam:***@10.0.0.9/s1?token=***";
        let mut v = json!({
            "path": raw, "error": format!("{raw}: refused"), "label": "Door",
            "pictures": ["a.png", raw], "text": "https://example.org/?key=shown",
        });
        hide_addresses(&mut v);
        assert_eq!(
            v,
            json!({
                "path": shown, "error": format!("{shown}: refused"), "label": "Door",
                "pictures": ["a.png", shown], "text": "https://example.org/?key=shown",
            })
        );
        let body = json!({"file": raw});
        assert_eq!(
            hide_in_text(&format!("{raw}: refused"), &body),
            format!("{shown}: refused")
        );
        // Several in one field, one of them quoted.
        let body = json!({"slideshow": {"from": format!("a.png|{raw}")}});
        assert_eq!(hide_in_text(raw, &body), shown);
        assert_eq!(
            hide_password("https://h/x.csv?API_KEY=a&sig=b&n=1"),
            "https://h/x.csv?API_KEY=***&sig=***&n=1"
        );
    }

    /// An RTMP address's stream key is the last part of its path, whatever follows it.
    #[test]
    fn a_stream_key_in_an_rtmp_path_is_hidden() {
        for (raw, shown) in [
            (
                "rtmp://a.example/live2/abcd-efgh",
                "rtmp://a.example/live2/***",
            ),
            (
                "RTMPS://a.example:443/app/KEY/",
                "RTMPS://a.example:443/app/***/",
            ),
            (
                "rtmps://me:pw@a.example/app/inst/KEY?backup=1&token=t",
                "rtmps://me:***@a.example/app/inst/***?backup=1&token=***",
            ),
            ("rtmp://a.example/app/***", "rtmp://a.example/app/***"),
            ("rtmp://a.example", "rtmp://a.example"),
            ("rtmp://a.example/", "rtmp://a.example/"),
            ("srt://a.example:9000/app/x", "srt://a.example:9000/app/x"),
            (
                "https://a.example/app/x.m3u8",
                "https://a.example/app/x.m3u8",
            ),
        ] {
            assert_eq!(hide_password(raw), shown, "{raw}");
        }
        // A stream's backup too, and one key that begins with another.
        let mut v = json!({"body": {
            "url": "rtmp://a.example/live/KEY", "backup": "rtmp://a.example/live/KEY-B"
        }});
        hide_addresses(&mut v);
        let shown = "rtmp://a.example/live/***";
        assert_eq!(v, json!({"body": {"url": shown, "backup": shown}}));
    }

    /// One address is found by its place, or alone; an error says the places only.
    #[test]
    fn an_address_is_found_whole_by_its_place() {
        let mask = "https://h/m.png?token=T1";
        let picture = "http://a:P2@h/x.png";
        let v = json!({
            "source": {"slideshow": {
                "pictures": ["a.png", picture, "http://h/plain.png"],
                "now": {"picture": picture},
            }},
            "filters": [{"type": "crop"}, {"type": "mask", "file": mask}],
            "text": "https://h/?token=not-an-address-field",
        });
        assert_eq!(whole_address(&v, Some("/filters/1/file")).unwrap(), mask);
        assert_eq!(
            whole_address(&v, Some("/source/slideshow/pictures/1")).unwrap(),
            picture
        );
        assert_eq!(
            whole_address(&v, Some("/source/slideshow/pictures/2")).unwrap(),
            "http://h/plain.png"
        );
        // Several, or a place with none: where they are, not what.
        for at in [None, Some("/text"), Some("/source/slideshow/pictures/0")] {
            let e = whole_address(&v, at).unwrap_err();
            assert!(e.contains("/filters/1/file"), "{e}");
            assert!(e.contains("/source/slideshow/"), "{e}");
            assert!(!e.contains("T1") && !e.contains("P2"), "{e}");
        }
        // The one masked is meant, though others stand beside it; one in two places is one.
        assert_eq!(whole_address(&v["source"], None).unwrap(), picture);
        assert_eq!(whole_address(&v["filters"], None).unwrap(), mask);
        // One that isn't masked, alone; none.
        let v = json!({"url": "srt://h:9000?mode=caller"});
        assert_eq!(whole_address(&v, None).unwrap(), "srt://h:9000?mode=caller");
        assert!(whole_address(&json!({"file": "a.mp4"}), None).is_err());
        // Several in one field, the second with a secret.
        let from = format!("http://h/a.png|{picture}");
        assert_eq!(whole_address(&json!({"from": from}), None).unwrap(), from);
    }

    #[test]
    fn an_address_sent_back_as_shown_is_whole_again() {
        let was = json!({"items": [
            {"path": "http://a:one@h/x.mp4"}, {"path": "http://a:two@h/x.mp4"}, {"path": "b.mp4"}
        ]});
        let mut v = was.clone();
        hide_addresses(&mut v);
        assert!(!v.to_string().contains("one") && !v.to_string().contains("two"));
        v["items"][2]["path"] = json!("c.mp4");
        whole_addresses(&mut v, &was).unwrap();
        assert_eq!(v["items"][0], was["items"][0]);
        assert_eq!(v["items"][1], was["items"][1]);
        assert_eq!(v["items"][2]["path"], "c.mp4");
        // One of them gone, or one more: nothing says whose the one left is.
        for items in [
            json!([{"path": "http://a:***@h/x.mp4"}]),
            json!([was["items"][0], {"path": "http://a:***@h/x.mp4"}]),
            json!([
                {"path": "http://a:***@h/x.mp4"}, {"path": "http://a:***@h/x.mp4"},
                {"path": "http://a:***@h/x.mp4"},
            ]),
        ] {
            let mut v = json!({ "items": items });
            let before = v.clone();
            let e = whole_addresses(&mut v, &was).unwrap_err();
            assert!(e.contains("send this one whole"), "{e}");
            assert!(!e.contains("one@") && !e.contains("two@"), "{e}");
            assert_eq!(v, before);
        }
        // Nor is a copy from anywhere told by the order; one address is one in any number of
        // places.
        let mut v = was.clone();
        hide_addresses(&mut v);
        assert!(whole_copies(&mut v, &was).is_err());
        let one = json!({"items": [{"path": "http://a:one@h/x.mp4"}]});
        let mut v = json!({"items": ["http://a:***@h/x.mp4", "http://a:***@h/x.mp4"]});
        whole_copies(&mut v, &one).unwrap();
        assert_eq!(
            v,
            json!({"items": ["http://a:one@h/x.mp4", "http://a:one@h/x.mp4"]})
        );
        // Several in one field.
        let was_from = json!({"from": "http://a:one@h/1.png|http://a:two@h/2.png"});
        let mut v = was_from.clone();
        hide_addresses(&mut v);
        assert_eq!(v["from"], "http://a:***@h/1.png|http://a:***@h/2.png");
        whole_addresses(&mut v, &was_from).unwrap();
        assert_eq!(v, was_from);
        // Another address stays as it was given.
        let mut v = json!({"items": [{"path": "http://a:***@other/x.mp4"}]});
        whole_addresses(&mut v, &was).unwrap();
        assert_eq!(v["items"][0]["path"], "http://a:***@other/x.mp4");
    }

    /// A list's items are told apart by their ids, moved or with one of them gone.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn a_lists_items_keep_their_own_address_by_id() {
        let was = json!([
            {"id": 1, "path": "http://a:one@h/x.mp4"}, {"id": 2, "path": "http://a:two@h/x.mp4"},
        ]);
        let shown = "http://a:***@h/x.mp4";
        let mut v = json!([{"id": 2, "path": shown}, {"id": 1, "path": shown}, "b.mp4"]);
        whole_items(&mut v, &was);
        assert_eq!(v, json!([was[1], was[0], "b.mp4"]));
        let mut v = json!([{"id": 2, "path": shown}, {"id": 1, "path": "c.mp4"}, {"path": shown}]);
        whole_items(&mut v, &was);
        assert_eq!(
            v,
            json!([was[1], {"id": 1, "path": "c.mp4"}, {"path": shown}])
        );
    }

    /// What the switcher hides of an address, the streams' side hides too, and the other way
    /// round: both show a stream's target and its errors.
    #[cfg(feature = "ffmpeg")]
    #[test]
    fn both_rules_hide_the_same() {
        use idn_ffmpeg::gateway::Destination;
        for url in [
            "rtmp://h.example/HUSH",
            "RTMPS://h.example:443/HUSH/",
            "rtmp://h.example/app/HUSH",
            "rtmp://me:HUSH@h.example/app/HUSH?token=HUSH",
            "srt://h.example:9000?mode=caller&passphrase=HUSH&streamid=HUSH",
        ] {
            let sides = [
                hide_password(url),
                Destination::Rtmp(url.to_owned()).describe(),
            ];
            for shown in sides {
                assert!(!shown.contains("HUSH"), "{url}: {shown}");
                assert!(shown.contains("h.example"), "{url}: {shown}");
            }
        }
    }
}
