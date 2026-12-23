//! The speed a copy made by IDN's own code may take ([`Limiter`]), and what a limit's text
//! says ([`rates`]).

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A speed limit for one sender, changed while it sends ([`crate::speed::Limited`]): the
/// sender says what it sent and is told how long to wait for it.
#[derive(Debug, Default)]
pub struct Limiter {
    state: Mutex<State>,
    /// It takes the limit's second side (the download's) instead of the first.
    down: bool,
}

#[derive(Debug, Default)]
struct State {
    /// Bytes a second; 0: no limit.
    rate: u64,
    /// When what was sent so far is paid for at `rate`.
    paid: Option<Instant>,
    /// Transfers wait where they are ([`crate::speed::Limited::held`]).
    held: bool,
}

/// The most a sender is ever behind: what was sent longer ago than this is forgotten,
/// so a pause isn't followed by a burst.
const SLACK: Duration = Duration::from_millis(250);

/// The wait after each piece while transfers are held: long enough that next to nothing is
/// sent, short enough that a connection isn't given up by the other end, and that a
/// transfer goes on soon after the hold ends.
const HOLD_STEP: Duration = Duration::from_secs(10);

impl Limiter {
    /// One for sending with the limit `limit` (as [`rate`] reads it).
    pub fn new(limit: &str) -> Limiter {
        let l = Limiter::default();
        l.set(limit);
        l
    }

    /// One for fetching: of a limit in two (`UP:DOWN`) it takes the second.
    pub fn down(limit: &str) -> Limiter {
        let l = Limiter {
            down: true,
            ..Limiter::default()
        };
        l.set(limit);
        l
    }

    /// The limit changed to `limit`: it holds for what is sent from now on.
    pub fn set(&self, limit: &str) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (up, down) = rates(limit);
        st.rate = if self.down { down } else { up };
        st.paid = None;
        st.held = false;
    }

    /// `bytes` more were sent: how long the sender waits before it sends more (nothing
    /// without a limit; while transfers are held, a long time after every piece).
    pub fn owe(&self, bytes: u64) -> Duration {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.held && bytes > 0 {
            return HOLD_STEP;
        }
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

    fn held(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).held = true;
    }
}

/// The bytes a second an upload may take under `limit`, written as rclone writes a
/// limit: a number with a unit (`B`, `K`, `M`, `G`, `T`, in powers of 1024; none:
/// `K`), or `off`; two of them joined by `:` are the upload's and the download's, of
/// which the upload's counts here. 0: no limit (empty, `off`, 0, or not understood).
pub fn rate(limit: &str) -> u64 {
    side(limit.split(':').next().unwrap_or(""))
}

/// The bytes a second `limit` lets be sent and be fetched (0: no limit): one speed is for
/// each of the two, `UP:DOWN` says them apart.
pub fn rates(limit: &str) -> (u64, u64) {
    let mut sides = limit.splitn(2, ':');
    let up = side(sides.next().unwrap_or(""));
    (up, sides.next().map_or(up, side))
}

/// The lower of the limits `a` and `b`, each way, as rclone writes one.
pub fn lower(a: &str, b: &str) -> String {
    /// The two sides of `limit`, as written.
    fn sides(limit: &str) -> (&str, &str) {
        let limit = limit.trim();
        let (up, down) = limit.split_once(':').unwrap_or((limit, limit));
        (up.trim(), down.trim())
    }
    let least = |x: &str, y: &str| match (side(x), side(y)) {
        (0, 0) => "off".to_owned(),
        (0, _) => y.to_owned(),
        (_, 0) => x.to_owned(),
        (m, n) if m <= n => x.to_owned(),
        _ => y.to_owned(),
    };
    let ((a_up, a_down), (b_up, b_down)) = (sides(a), sides(b));
    let (up, down) = (least(a_up, b_up), least(a_down, b_down));
    match (up == down, up == "off") {
        (true, true) => String::new(),
        (true, false) => up,
        _ => format!("{up}:{down}"),
    }
}

/// One side of a limit.
fn side(up: &str) -> u64 {
    let up = up.trim();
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
        "T" | "TI" | "TIB" => 1024.0f64.powi(4),
        "P" | "PI" | "PIB" => 1024.0f64.powi(5),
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
        // Both ways.
        assert_eq!(rates("1M"), (1 << 20, 1 << 20));
        assert_eq!(rates("1M:2M"), (1 << 20, 2 << 20));
        assert_eq!(rates("1M:off"), (1 << 20, 0));
        assert_eq!(rates("1M:"), (1 << 20, 0));
        assert_eq!(rates(""), (0, 0));
    }

    #[test]
    fn the_lower_of_two_limits_each_way() {
        assert_eq!(lower("5M", "2M"), "2M");
        assert_eq!(lower("", "2M"), "2M");
        assert_eq!(lower("500k", "2M"), "500k");
        assert_eq!(lower("5M:1M", "2M"), "2M:1M");
        assert_eq!(lower("5M:off", "2M"), "2M");
        assert_eq!(lower("5M", "2M:off"), "2M:5M");
        assert_eq!(lower("", "2M:off"), "2M:off");
        assert_eq!(lower("off", ""), "");
        for l in [lower("5M:1M", "2M"), lower("", "2M:off")] {
            assert!(idn_rclone::rc::limit_ok(&l), "{l}");
        }
    }

    #[test]
    fn held_every_piece_waits_long_until_a_limit_is_given_again() {
        use crate::speed::Limited as _;
        let l = Limiter::down("off:100B");
        assert!(l.owe(50) > Duration::from_millis(400));
        l.held();
        assert_eq!(l.owe(0), Duration::ZERO);
        assert_eq!(l.owe(1), HOLD_STEP);
        assert_eq!(l.owe(1), HOLD_STEP);
        l.limited("");
        assert_eq!(l.owe(1 << 30), Duration::ZERO);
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
