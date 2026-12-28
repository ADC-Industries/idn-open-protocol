//! One thread held up on purpose, for tests: it sleeps for a while every so often, so that
//! what a late thread does to the rest can be measured without loading the whole machine.
//! Off unless its switch ([`crate::switches`]) is set.

use std::time::{Duration, Instant};

/// How often it sleeps when the switch doesn't say, ms.
const EVERY_MS: u64 = 1000;

/// A thread's sleeps: `<ms>`, `<ms>/<every_ms>` or `<ms>/<every_ms>/<name>` in its switch.
/// Its [`turn`](Self::turn) is called each time round the thread's loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stall {
    sleep: Duration,
    every: Duration,
    /// Only for what has this in its name.
    only: Option<String>,
    /// When the last sleep began (at first, when it was made).
    last: Instant,
}

impl Stall {
    /// As the switch `name` says; `None` when it is not set, empty, 0 or not understood.
    /// Read once, at the thread's start.
    pub fn from_env(name: &str) -> Option<Stall> {
        Self::parse(&crate::switches::value(name)?)
    }

    fn parse(v: &str) -> Option<Stall> {
        let mut parts = v.splitn(3, '/').map(str::trim);
        let ms: u64 = parts.next()?.parse().ok()?;
        if ms == 0 {
            return None;
        }
        let every: u64 = match parts.next() {
            Some(e) => e.parse().ok()?,
            None => EVERY_MS,
        };
        Some(Stall {
            sleep: Duration::from_millis(ms.clamp(1, 2000)),
            every: Duration::from_millis(every.clamp(100, 60_000)),
            only: parts.next().filter(|n| !n.is_empty()).map(str::to_owned),
            last: Instant::now(),
        })
    }

    /// Whether it is for what is called `name`: any, unless the switch names some.
    pub fn is_for(&self, name: &str) -> bool {
        self.only.as_deref().is_none_or(|o| name.contains(o))
    }

    /// Says in the log that `thread` is held up on purpose, and how much.
    pub fn say(&self, thread: &str) {
        crate::log::log(&format!(
            "WARNING: {thread} is held up on purpose for a lab test: {} ms every {} ms",
            self.sleep.as_millis(),
            self.every.as_millis()
        ));
    }

    /// Sleeps when the last sleep began a period ago or more: a turn without one costs a
    /// look at the clock.
    pub fn turn(&mut self) {
        let now = Instant::now();
        if now.duration_since(self.last) >= self.every {
            self.last = now;
            std::thread::sleep(self.sleep);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sleep and the period, ms, and the name.
    fn parsed(v: &str) -> Option<(u128, u128, Option<String>)> {
        Stall::parse(v).map(|s| (s.sleep.as_millis(), s.every.as_millis(), s.only))
    }

    #[test]
    fn a_sleep_a_period_and_a_name() {
        assert_eq!(parsed("40"), Some((40, 1000, None)));
        assert_eq!(parsed(" 40 / 500 "), Some((40, 500, None)));
        assert_eq!(parsed("40/500/"), Some((40, 500, None)));
        assert_eq!(
            parsed("40/500/CAM 1"),
            Some((40, 500, Some("CAM 1".into())))
        );
        assert_eq!(parsed("40/500/a/b"), Some((40, 500, Some("a/b".into()))));
    }

    #[test]
    fn kept_within_limits() {
        assert_eq!(parsed("9000/1"), Some((2000, 100, None)));
        assert_eq!(parsed("1/900000"), Some((1, 60_000, None)));
    }

    #[test]
    fn off_when_empty_zero_or_not_understood() {
        for v in ["", "0", "0/500", "-5", "off", "4.5", "40/", "40/x", "/500"] {
            assert_eq!(parsed(v), None, "{v}");
        }
    }

    #[test]
    fn a_name_picks_what_it_is_for() {
        let all = Stall::parse("40").unwrap();
        assert!(all.is_for("PC (CAM 1)"));
        let one = Stall::parse("40/500/CAM 1").unwrap();
        assert!(one.is_for("PC (CAM 1)"));
        assert!(!one.is_for("PC (CAM 2)"));
    }
}
