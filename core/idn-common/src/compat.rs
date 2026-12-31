//! Whether a peer's version works with this program's: `ok`, `too_old`, `too_new` or
//! `unknown`, from the version text it gave (`0.3.12`, `v0.3.8-Beta18`). The range is the
//! caller's: the oldest version it works with, and the newest series (major.minor) it
//! knows. A series keeps its formats across patch releases, so a newer patch of a known
//! series is `ok`. The Site Manager judges its machines by it (sidecar
//! §S.3.5).

/// major, minor, patch.
pub type Version = (u64, u64, u64);

/// How a version compares with a [`Range`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    TooOld,
    TooNew,
    /// No version given, or not one of the form major.minor.patch.
    Unknown,
}

impl Status {
    /// As APIs and logs show it.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::TooOld => "too_old",
            Status::TooNew => "too_new",
            Status::Unknown => "unknown",
        }
    }
}

/// The versions a program works with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// The oldest version that works.
    pub min: Version,
    /// The newest series known: one after it may send what this program reads wrongly.
    pub newest_series: (u64, u64),
}

impl Range {
    /// Older than [`min`](Self::min) is `too_old`; of a series after
    /// [`newest_series`](Self::newest_series) `too_new`; anything else, a newer patch of
    /// a known series included, `ok`. Not readable: `unknown`.
    pub fn status(&self, v: &str) -> Status {
        let Some(v) = parse(v) else {
            return Status::Unknown;
        };
        if v < self.min {
            Status::TooOld
        } else if (v.0, v.1) > self.newest_series {
            Status::TooNew
        } else {
            Status::Ok
        }
    }

    /// The oldest version as text: `0.3.0`.
    pub fn min_text(&self) -> String {
        let (a, b, c) = self.min;
        format!("{a}.{b}.{c}")
    }

    /// The newest series as text: `0.3.x`.
    pub fn max_text(&self) -> String {
        let (a, b) = self.newest_series;
        format!("{a}.{b}.x")
    }
}

/// major, minor, patch of `0.3.12` or `v0.3.8-Beta18`; a missing patch is 0. The
/// pre-release and build parts are left out: builds of one series share its formats.
pub fn parse(v: &str) -> Option<Version> {
    let v = v.trim();
    let v = v.strip_prefix(['v', 'V']).unwrap_or(v);
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_read_with_or_without_a_tag() {
        assert_eq!(parse("0.3.12"), Some((0, 3, 12)));
        assert_eq!(parse("v0.3.8-Beta18"), Some((0, 3, 8)));
        assert_eq!(parse(" 1.2 "), Some((1, 2, 0)));
        assert_eq!(parse("0.3.12+abc"), Some((0, 3, 12)));
        for bad in ["", "test", "0", "0.x.1", "0.3.1.4", "-1.2.3", "v"] {
            assert_eq!(parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_rule() {
        let r = Range {
            min: (0, 3, 0),
            newest_series: (0, 3),
        };
        assert_eq!(r.status("0.2.9"), Status::TooOld);
        assert_eq!(r.status("0.3.0"), Status::Ok);
        assert_eq!(r.status("0.3.0-Beta1"), Status::Ok);
        assert_eq!(r.status("0.3.12"), Status::Ok);
        // A newer patch of a known series works.
        assert_eq!(r.status("0.3.999"), Status::Ok);
        assert_eq!(r.status("0.4.0"), Status::TooNew);
        assert_eq!(r.status("1.0.0"), Status::TooNew);
        assert_eq!(r.status(""), Status::Unknown);
        assert_eq!(r.status("test"), Status::Unknown);
        assert_eq!(
            (r.min_text().as_str(), r.max_text().as_str()),
            ("0.3.0", "0.3.x")
        );
    }
}
