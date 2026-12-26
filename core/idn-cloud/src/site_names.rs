//! The names of a site's backups (`site-backup-HOST-SITE-YYYYMMDD-HHMMSS.idnsite`, a counter
//! after the time for a second one within the second: `…-2.idnsite`): how they are read, by
//! the Site Manager that makes them and by a restore that looks for the newest.

/// A site backup's name starts so.
pub const PREFIX: &str = "site-backup-";
/// And ends so.
pub const SUFFIX: &str = ".idnsite";

/// How a time in a name is written (`YYYYMMDD-HHMMSS`): its letters.
const STAMP: usize = 15;

/// Whether `s` is a time as a name has it.
fn is_stamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == STAMP
        && b.iter().enumerate().all(|(i, c)| match i {
            8 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

/// When `name` was made, as it says itself (the order of files in a place that doesn't keep a
/// file's own time), and its place among those of the same second, when it is a backup of the
/// site `site` by its whole name: a host's name, whichever, the site's id, the time, then
/// nothing (1) or a counter (`-2`, `-3`, …). A name with another site's id there, or with
/// none, is not one.
pub fn own_made<'a>(name: &'a str, site: &str) -> Option<(&'a str, u32)> {
    let stem = name.strip_prefix(PREFIX)?.strip_suffix(SUFFIX)?;
    // (The last one: a host may be named anything.)
    let (host, date) = stem.rsplit_once(&format!("-{site}-"))?;
    if host.is_empty() || site.is_empty() {
        return None;
    }
    let (stamp, rest) = date.split_at_checked(STAMP)?;
    if !is_stamp(stamp) {
        return None;
    }
    let n = match rest.strip_prefix('-') {
        None if rest.is_empty() => 1,
        Some(n) if n.bytes().all(|c| c.is_ascii_digit()) => n.parse().ok()?,
        _ => return None,
    };
    Some((stamp, n))
}

/// [`own_made`] where the site's id isn't known (a new machine that is to take its place):
/// by the end of the name alone, whatever is before it. A name without a time counts as the
/// oldest.
pub fn made(name: &str) -> (String, u32) {
    let stem = name.strip_suffix(SUFFIX).unwrap_or(name);
    let last = |s: &str| {
        s.len()
            .checked_sub(STAMP)
            .and_then(|at| s.get(at..))
            .filter(|s| is_stamp(s))
            .map(str::to_owned)
    };
    if let Some(stamp) = last(stem) {
        return (stamp, 1);
    }
    stem.rsplit_once('-')
        .and_then(|(s, n)| Some((last(s)?, n.parse().ok()?)))
        .unwrap_or_default()
}

/// The seconds from 1970 to `stamp` (`YYYYMMDD-HHMMSS`), taken as it stands: for the
/// distance between two of them.
pub fn stamp_secs(stamp: &str) -> i64 {
    let n = |at: std::ops::Range<usize>| {
        let part = stamp.get(at).and_then(|s| s.parse::<i64>().ok());
        part.unwrap_or(0)
    };
    let days = idn_common::epoch::days_from_civil(n(0..4), n(4..6), n(6..8));
    days * 86_400 + n(9..11) * 3600 + n(11..13) * 60 + n(13..15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backups_name_says_when_it_was_made() {
        let m = |s: &str| made(&format!("site-backup-a-b-{s}.idnsite"));
        assert_eq!(m("20300102-030405"), ("20300102-030405".to_owned(), 1));
        assert!(m("20300102-030405") < m("20300102-030405-2"));
        assert!(m("20300102-030405-9") < m("20300103-000000"));
        assert_eq!(made("mine.idnsite"), (String::new(), 0));
    }

    /// Both readers say the same of a site's own backup; another site's is not one of its.
    #[test]
    fn a_sites_own_backups_are_told_from_anothers() {
        let (site, other) = ("0123456789abcdef", "fedcba9876543210");
        let name = |id: &str, end: &str| format!("{PREFIX}host-{id}-{end}{SUFFIX}");
        for (end, n) in [("20300102-030405", 1), ("20300102-030405-7", 7)] {
            let own = name(site, end);
            assert_eq!(own_made(&own, site), Some(("20300102-030405", n)));
            assert_eq!(made(&own), ("20300102-030405".to_owned(), n));
            assert_eq!(own_made(&own, other), None);
        }
        for end in ["20300102", "20300102-030405-", "20300102-030405x", "é"] {
            assert_eq!(own_made(&name(site, end), site), None, "{end}");
        }
    }

    #[test]
    fn a_time_in_seconds() {
        assert_eq!(stamp_secs("19700102-000001"), 86_401);
        assert_eq!(
            stamp_secs("20270101-000000") - stamp_secs("20261231-235959"),
            1
        );
    }
}
