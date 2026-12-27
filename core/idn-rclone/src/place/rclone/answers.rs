//! What rclone is asked for, and its answers read: sizes, paths, hashes.

use super::*;

/// The size of the file rclone's `operations/stat` was asked for; `None`: there is none.
pub(super) fn stat_size(answer: io::Result<Value>) -> io::Result<Option<u64>> {
    match answer {
        Ok(v) if v["item"].is_object() && v["item"]["IsDir"] != true => {
            let size = v["item"]["Size"].as_i64().filter(|s| *s > 0).unwrap_or(0);
            Ok(Some(size as u64))
        }
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// What a look at a remote's folders asks for: their names only.
pub(super) fn folders_only() -> Value {
    json!({"dirsOnly": true, "noMimeType": true, "noModTime": true})
}

/// The file name `name` as a rule of rclone's filters that is that name alone.
pub(super) fn as_a_rule(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if "\\*?[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The path of an entry of rclone's `operations/list` answer.
pub(super) fn path_of(x: &Value) -> Option<&str> {
    x["Path"].as_str().or(x["Name"].as_str())
}

/// The hashes of kind `kind` in rclone's `operations/list` answer, by path: those of the
/// files it gave one for.
pub(super) fn listed_sums(list: &[Value], kind: &str) -> Sums {
    list.iter()
        .filter(|x| x["IsDir"] != true)
        .filter_map(|x| {
            let (_, h) = x["Hashes"].as_object()?.iter().find(|(n, _)| {
                let n: String = n.chars().filter(|c| *c != '-').collect();
                n.eq_ignore_ascii_case(kind)
            })?;
            let h = h.as_str().filter(|h| !h.is_empty())?;
            Some((path_of(x)?.to_owned(), h.to_ascii_lowercase()))
        })
        .collect()
}

/// The hashes in rclone's `operations/hashsum` answer (`hashsum: ["HASH  PATH", …]`), by
/// path: only those read (hex; not `ERROR` or `UNSUPPORTED`).
pub(super) fn hashsums(v: &Value) -> Sums {
    v["hashsum"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|line| {
            let (h, p) = line.trim_start().split_once("  ")?;
            let ok = !h.is_empty() && h.bytes().all(|b| b.is_ascii_hexdigit());
            (ok && !p.is_empty()).then(|| (p.to_owned(), h.to_ascii_lowercase()))
        })
        .collect()
}
