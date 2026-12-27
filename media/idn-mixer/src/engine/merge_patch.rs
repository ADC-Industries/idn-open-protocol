//! Merge patches of the desk's settings: a patch put on them, a misspelled setting refused.

use super::*;

/// A merge patch (RFC 7386: `patch`'s members replace `target`'s, objects recursively,
/// `null` removes), except that arrays merge element by element, `null` keeping an
/// element: `"eq": [null, {"gain": 3}]` changes band 2 alone.
fn merge(target: &mut Value, patch: &Value) {
    if let (Value::Array(t), Value::Array(p)) = (&mut *target, patch) {
        for (i, v) in p.iter().enumerate() {
            match t.get_mut(i) {
                Some(_) if v.is_null() => {}
                Some(x) => merge(x, v),
                None => t.push(v.clone()),
            }
        }
        return;
    }
    if let Value::Object(p) = patch {
        if !target.is_object() {
            *target = json!({});
        }
        let t = target.as_object_mut().expect("made an object");
        for (k, v) in p {
            if v.is_null() {
                t.remove(k);
            } else {
                merge(t.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
    } else {
        *target = patch.clone();
    }
}

pub(super) fn patched<T: serde::Serialize + serde::de::DeserializeOwned>(
    v: &T,
    patch: &Value,
) -> Result<T, String> {
    /// Settings left out of what is written while they are as from the start.
    const LEFT_OUT: [&str; 2] = ["tap", "source_names"];
    let mut j = serde_json::to_value(v).map_err(|e| e.to_string())?;
    merge(&mut j, patch);
    let new: T = serde_json::from_value(j).map_err(|e| format!("bad settings: {e}"))?;
    // (A misspelled setting was passed over.)
    let mut asked = patch.clone();
    without_keys(&mut asked, &LEFT_OUT);
    let now = serde_json::to_value(&new).map_err(|e| e.to_string())?;
    match typed::not_taken(&asked, &now) {
        Some(field) => Err(format!("no such setting {field:?}")),
        None => Ok(new),
    }
}

/// `v` without these keys, at any depth.
fn without_keys(v: &mut Value, keys: &[&str]) {
    match v {
        Value::Object(o) => {
            o.retain(|k, _| !keys.contains(&k.as_str()));
            o.values_mut().for_each(|x| without_keys(x, keys));
        }
        Value::Array(a) => a.iter_mut().for_each(|x| without_keys(x, keys)),
        _ => {}
    }
}
