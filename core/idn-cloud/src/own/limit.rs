//! The speed a copy made by this crate's own code may take ([`Limiter`]).

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A speed limit for one sender, changed while it sends ([`crate::speed::Limited`]): the
/// sender says what it sent and is told how long to wait for it.
#[derive(Debug, Default)]
pub(crate) struct Limiter {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// Bytes a second; 0: no limit.
    rate: u64,
    /// When what was sent so far is paid for at `rate`.
    paid: Option<Instant>,
}

/// The most a sender is ever behind: what was sent longer ago than this is forgotten,
/// so a pause isn't followed by a burst.
const SLACK: Duration = Duration::from_millis(250);

impl Limiter {
    /// One with the limit `limit` (as [`rate`] reads it).
    pub(crate) fn new(limit: &str) -> Limiter {
        let l = Limiter::default();
        l.set(limit);
        l
    }

    /// The limit changed to `limit`: it holds for what is sent from now on.
    pub(crate) fn set(&self, limit: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.rate = rate(limit);
        st.paid = None;
    }

    /// `bytes` more were sent: how long the sender waits before it sends more (nothing
    /// without a limit).
    pub(crate) fn owe(&self, bytes: u64) -> Duration {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.rate == 0 || bytes == 0 {
            return Duration::ZERO;
        }
        let now = Instant::now();
        let cost = Duration::from_secs_f64(bytes as f64 / st.rate as f64);
        let from = st
            .paid
            .map_or(now, |p| p.max(now.checked_sub(SLACK).unwrap_or(now)));
        let paid = from + cost;
        st.paid = Some(paid);
        paid.saturating_duration_since(now)
    }
}

impl crate::speed::Limited for Limiter {
    fn limited(&self, part: &str) {
        self.set(part);
    }
}

/// The bytes a second an upload may take under `limit`, written as rclone writes a
/// limit: a number with a unit (`B`, `K`, `M`, `G`, `T`, in powers of 1024; none:
/// `K`), or `off`; two of them joined by `:` are the upload's and the download's, of
/// which the upload's counts here. 0: no limit (empty, `off`, 0, or not understood).
pub(crate) fn rate(limit: &str) -> u64 {
    let up = limit.trim().split(':').next().unwrap_or("").trim();
    if up.is_empty() || up.eq_ignore_ascii_case("off") {
        return 0;
    }
    let end = up
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(up.len());
    let Ok(n) = up[..end].parse::<f64>() else {
        return 0;
    };
    let unit = match up[end..].trim().to_ascii_uppercase().as_str() {
        "B" => 1.0,
        "" | "K" | "KI" | "KIB" => 1024.0,
        "M" | "MI" | "MIB" => 1024.0 * 1024.0,
        "G" | "GI" | "GIB" => 1024.0 * 1024.0 * 1024.0,
        "T" | "TI" | "TIB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return 0,
    };
    let v = n * unit;
    if v.is_finite() && v >= 1.0 {
        v as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_limit_is_read_as_rclone_writes_it() {
        assert_eq!(rate(""), 0);
        assert_eq!(rate("off"), 0);
        assert_eq!(rate("0"), 0);
        assert_eq!(rate("10"), 10 * 1024);
        assert_eq!(rate("500k"), 500 * 1024);
        assert_eq!(rate("5M"), 5 * 1024 * 1024);
        assert_eq!(rate("1.5M"), 1024 * 1024 * 3 / 2);
        assert_eq!(rate("100B"), 100);
        assert_eq!(rate("2G"), 2 * 1024 * 1024 * 1024);
        // The upload's side of an up:down pair.
        assert_eq!(rate("1M:off"), 1024 * 1024);
        assert_eq!(rate("off:1M"), 0);
        assert_eq!(rate("fast"), 0);
    }

    #[test]
    fn what_is_sent_is_waited_for_at_the_limit() {
        let l = Limiter::new("100B");
        // 50 bytes at 100 a second: half a second, and the next 50 another half after it.
        let a = l.owe(50);
        assert!(
            a > Duration::from_millis(400) && a <= Duration::from_millis(500),
            "{a:?}"
        );
        let b = l.owe(50);
        assert!(
            b > Duration::from_millis(900) && b <= Duration::from_secs(1),
            "{b:?}"
        );
        // Without a limit nothing is waited for.
        l.set("");
        assert_eq!(l.owe(1 << 30), Duration::ZERO);
    }
}
