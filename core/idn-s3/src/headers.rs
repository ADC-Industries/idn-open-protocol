//! What an answer's headers say of an object: its size, its time, its tag, its SHA-256.

use super::*;

/// An object's size, time and tag from the store's answer to a `HEAD`.
pub(super) fn head_of(a: &Answer) -> io::Result<Head> {
    let size = a
        .header("content-length")
        .and_then(|n| n.trim().parse().ok())
        .ok_or_else(|| bad("the store's answer names no size"))?;
    Ok(Head {
        size,
        modified: a.header("last-modified").and_then(http_date),
        etag: a.header("etag").map(bare_etag).unwrap_or_default(),
        sha256: a.header(SUM_HEADER).and_then(sum_of),
    })
}

/// A SHA-256 as noted with an object, in small letters; `None` for what isn't one.
fn sum_of(s: &str) -> Option<String> {
    let s = s.trim();
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

/// An entity tag without its quotes (and without the `W/` of a weak one).
pub(super) fn bare_etag(s: &str) -> String {
    let s = s.trim();
    s.strip_prefix("W/")
        .unwrap_or(s)
        .trim_matches('"')
        .to_owned()
}

/// Seconds since 1970 of a time, UTC; `None` for one before 1970 or out of range.
fn unix_of(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    if !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || !(0..=23).contains(&h)
        || !(0..=59).contains(&mi)
        || !(0..=60).contains(&s)
        || !(1..=9999).contains(&y)
    {
        return None;
    }
    let days = idn_common::epoch::days_from_civil(y, mo, d);
    Some(days * 86_400 + h * 3600 + mi * 60 + s)
}

/// `HH:MM:SS`, with any fraction of a second after it dropped.
fn clock(s: &str) -> Option<(i64, i64, i64)> {
    let s = s.split('.').next()?;
    let mut c = s.split(':');
    let h = c.next()?.parse().ok()?;
    let m = c.next()?.parse().ok()?;
    let sec = c.next()?.parse().ok()?;
    c.next().is_none().then_some((h, m, sec))
}

/// An HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`, as `Last-Modified` gives it) in
/// seconds since 1970; `None` when not understood.
pub(super) fn http_date(s: &str) -> Option<u64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut w = s.split_whitespace();
    let _weekday = w.next()?;
    let d = w.next()?.parse().ok()?;
    let mon = w.next()?;
    let mo = MONTHS.iter().position(|m| m.eq_ignore_ascii_case(mon))? as i64 + 1;
    let y = w.next()?.parse().ok()?;
    let (h, mi, sec) = clock(w.next()?)?;
    if !w.next()?.eq_ignore_ascii_case("GMT") || w.next().is_some() {
        return None;
    }
    u64::try_from(unix_of(y, mo, d, h, mi, sec)?).ok()
}
