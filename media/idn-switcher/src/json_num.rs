//! Numbers and colours in the API's JSON, as titles, filters and scenes take and give them:
//! each caller its own limits, a refusal naming the field.

use crate::frame::Ycc;
use serde_json::Value;

/// A colour's red, green and blue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rgb(pub u8, pub u8, pub u8);

/// `#rrggbb`, or `#rrggbbaa` with its alpha.
pub(crate) fn hex(s: &str) -> Option<(Rgb, Option<u8>)> {
    let h = s.strip_prefix('#')?;
    // (ASCII first: the pairs are cut by bytes.)
    if !h.is_ascii() || (h.len() != 6 && h.len() != 8) {
        return None;
    }
    let b = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    let alpha = if h.len() == 8 { Some(b(6)?) } else { None };
    Some((Rgb(b(0)?, b(2)?, b(4)?), alpha))
}

/// The colour `v`, `#rrggbb`; `d` when it is missing.
pub(crate) fn colour(v: &Value, what: &str, d: Ycc) -> Result<Ycc, String> {
    match v {
        Value::Null => Ok(d),
        v => crate::scene::parse_colour(v.as_str().unwrap_or(""))
            .ok_or_else(|| format!("{what}: #rrggbb")),
    }
}

/// The number `v` held to `lo`–`hi`; `d` when it is missing.
pub(crate) fn num(v: &Value, what: &str, d: f32, lo: f32, hi: f32) -> Result<f32, String> {
    match v {
        Value::Null => Ok(d),
        v => finite(v)
            .map(|x| x.clamp(lo, hi))
            .ok_or_else(|| format!("{what}: a number")),
    }
}

/// The four numbers `v`, as they are; `d` when they are missing.
pub(crate) fn four(
    v: &Value,
    what: &str,
    d: (f32, f32, f32, f32),
) -> Result<(f32, f32, f32, f32), String> {
    let four = match v {
        Value::Null => return Ok(d),
        Value::Array(a) => match a.as_slice() {
            [x, y, z, w] => (finite(x), finite(y), finite(z), finite(w)),
            _ => (None, None, None, None),
        },
        _ => (None, None, None, None),
    };
    match four {
        (Some(x), Some(y), Some(z), Some(w)) => Ok((x, y, z, w)),
        _ => Err(format!("{what}: four numbers")),
    }
}

fn finite(v: &Value) -> Option<f32> {
    v.as_f64().filter(|x| x.is_finite()).map(|x| x as f32)
}

/// A fraction for the JSON: four places (not an f32's float noise).
pub(crate) fn r4(x: f32) -> f64 {
    (x as f64 * 1e4).round() / 1e4
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn colours_with_and_without_alpha() {
        assert_eq!(hex("#102030"), Some((Rgb(16, 32, 48), None)));
        assert_eq!(hex("#10203040"), Some((Rgb(16, 32, 48), Some(64))));
        for bad in ["102030", "#1020", "#10203g", "#1020304", "#\u{e9}1234", ""] {
            assert_eq!(hex(bad), None, "{bad}");
        }
        let d = Ycc::WHITE;
        assert_eq!(colour(&Value::Null, "key", d), Ok(d));
        assert_eq!(colour(&json!("#000000"), "key", d), Ok(Ycc::BLACK));
        // A layer's colour has no alpha.
        for bad in [json!("#00000080"), json!(7)] {
            assert_eq!(colour(&bad, "key", d), Err("key: #rrggbb".into()));
        }
    }

    #[test]
    fn numbers_and_their_limits() {
        assert_eq!(num(&Value::Null, "size", 0.5, 0.0, 1.0), Ok(0.5));
        assert_eq!(num(&json!(3), "size", 0.5, 0.0, 1.0), Ok(1.0));
        assert_eq!(
            num(&json!("3"), "size", 0.5, 0.0, 1.0),
            Err("size: a number".into())
        );
        let d = (0.0, 0.0, 1.0, 1.0);
        assert_eq!(four(&Value::Null, "rect", d), Ok(d));
        assert_eq!(
            four(&json!([-3, 0, 0.5, 9]), "rect", d),
            Ok((-3.0, 0.0, 0.5, 9.0))
        );
        for bad in [json!([1, 2, 3]), json!([1, 2, 3, "4"]), json!(1)] {
            assert_eq!(four(&bad, "rect", d), Err("rect: four numbers".into()));
        }
        assert_eq!(r4(0.1), 0.1);
    }
}
