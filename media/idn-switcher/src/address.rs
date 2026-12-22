//! Addresses shown without their secrets: a camera's password, a stream's key. What the
//! switcher shows (its state, its errors, its log) has them hidden; what it keeps in its
//! folder has them whole, and an administrator may ask for one (`address_whole`).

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
    let mut out = match url.split_once("://") {
        Some((scheme, rest)) => {
            let (auth, tail) = match rest.find('/') {
                Some(i) => rest.split_at(i),
                None => (rest, ""),
            };
            match auth.rsplit_once('@') {
                Some((cred, host)) => {
                    let user = cred.split_once(':').map_or(cred, |(u, _)| u);
                    format!("{scheme}://{user}:***@{host}{tail}")
                }
                None => url.to_owned(),
            }
        }
        None => url.to_owned(),
    };
    if let Some(key) = stream_key(&out) {
        out.replace_range(key, "***");
    }
    // Every one, in any case, however often (only the first lowercase
    // `passphrase=` and `password=` were hidden, and every client sees the state).
    if let Some(q) = out.find('?') {
        let query = out[q + 1..]
            .split('&')
            .map(|p| match p.split_once('=') {
                Some((k, _)) if SECRET_KEYS.iter().any(|s| k.eq_ignore_ascii_case(s)) => {
                    format!("{k}=***")
                }
                _ => p.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("&");
        out.replace_range(q + 1.., &query);
    }
    out
}

/// Whether an address is RTMP's, whose path ends with the stream's key.
pub(crate) fn is_rtmp(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("rtmp") || scheme.eq_ignore_ascii_case("rtmps")
    })
}

/// Where in an RTMP address its stream key stands: the last part of its path.
fn stream_key(url: &str) -> Option<std::ops::Range<usize>> {
    if !is_rtmp(url) {
        return None;
    }
    let start = url.find("://")? + 3;
    let end = url[start..].find('?').map_or(url.len(), |q| start + q);
    let path = url[start..end].trim_end_matches('/');
    let key = path.rfind('/')? + 1;
    Some(start + key..start + path.len())
}

/// The addresses in `v`'s [`ADDRESS_FIELDS`] that hold a secret, each with how it is shown,
/// in their order (several in one field, separated by `|`, each on its own too).
fn secrets_in(v: &Value) -> Vec<(String, String)> {
    fn add(s: &str, out: &mut Vec<(String, String)>) {
        if s.contains("://") {
            let shown = hide_password(s);
            if shown != s {
                out.push((s.to_owned(), shown));
            }
        }
    }
    fn walk(v: &Value, address: bool, out: &mut Vec<(String, String)>) {
        match v {
            Value::String(s) if address => {
                let s = s.trim();
                add(s, out);
                if s.contains('|') {
                    s.split('|').for_each(|part| add(part.trim(), out));
                }
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, address, out)),
            Value::Object(m) => m
                .iter()
                .for_each(|(k, x)| walk(x, ADDRESS_FIELDS.contains(&k.as_str()), out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, false, &mut out);
    out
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
/// Several shown alike are taken in their order.
pub(crate) fn whole_addresses(v: &mut Value, was: &Value) {
    let mut found = secrets_in(was);
    if found.is_empty() {
        return;
    }
    each_text(v, true, &mut |s, address| {
        if !address {
            return;
        }
        let Some(k) = found.iter().position(|(_, shown)| shown == s.trim()) else {
            return;
        };
        *s = found[k].0.clone();
        // (The last one shown so stays for any more.)
        if found[k + 1..].iter().any(|(_, shown)| *shown == found[k].1) {
            found.remove(k);
        }
    });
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
        whole_addresses(&mut v, &was);
        assert_eq!(v["items"][0], was["items"][0]);
        assert_eq!(v["items"][1], was["items"][1]);
        assert_eq!(v["items"][2]["path"], "c.mp4");
        // Another address stays as it was given.
        let mut v = json!({"items": [{"path": "http://a:***@other/x.mp4"}]});
        whole_addresses(&mut v, &was);
        assert_eq!(v["items"][0]["path"], "http://a:***@other/x.mp4");
    }
}
