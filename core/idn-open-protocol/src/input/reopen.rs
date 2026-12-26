//! An input opened again until it opens: the one rule for every program that keeps one.
//! [`Input::open`] fails only when its local ports or threads can't be had, which can pass
//! (an interface not up yet at boot, a fixed port a closing program still holds).

use super::{Input, InputConfig};
use idn_common::backoff::Backoff;
use std::io;
use std::time::{Duration, Instant};

/// How often a wait looks whether it is to end.
const LOOK: Duration = Duration::from_millis(100);

/// When to try again, and what to say of it: 1 s after the first failure and twice as long
/// each time up to `IDN_INPUT_OPEN_RETRY_S` (default 30 s); each reason said once.
#[derive(Debug, Default)]
pub struct Reopen {
    /// The first wait and the longest, where they are the caller's.
    waits: Option<(Duration, Duration)>,
    /// (Made at the first failure: the switch is read only then.)
    backoff: Option<Backoff>,
    said: Option<String>,
    next: Option<Instant>,
}

impl Reopen {
    /// With waits from `first` up to `most`, for an input an operator is waiting for.
    pub fn within(first: Duration, most: Duration) -> Reopen {
        Reopen {
            waits: Some((first, most)),
            ..Default::default()
        }
    }

    /// Whether it is time to try.
    pub fn due(&self) -> bool {
        self.next.is_none_or(|t| Instant::now() >= t)
    }

    /// A try failed: whether to say so (the first time, or another reason than the last).
    pub fn failed(&mut self, e: &io::Error) -> bool {
        let backoff = self.backoff.get_or_insert_with(|| {
            let (first, most) = self
                .waits
                .unwrap_or_else(|| (Duration::from_secs(1), retry_max()));
            Backoff::new(first, most)
        });
        self.next = Some(Instant::now() + backoff.next());
        let e = e.to_string();
        let new = self.said.as_ref() != Some(&e);
        self.said = Some(e);
        new
    }

    /// It opened: whether a failure had been said. The waits start again.
    pub fn opened(&mut self) -> bool {
        (self.backoff, self.next) = (None, None);
        self.said.take().is_some()
    }

    /// Waits until the next try is due; `false` as soon as `stopped`.
    pub fn wait(&self, stopped: impl Fn() -> bool) -> bool {
        loop {
            if stopped() {
                return false;
            }
            let left = self.next.map_or(Duration::ZERO, |t| {
                t.saturating_duration_since(Instant::now())
            });
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(LOOK));
        }
    }
}

/// The input `make` gives, opened: tried again ([`Reopen`]) until it opens, or `None` once
/// `stopped`. `failed` hears every failure, and whether to say it; the input comes with
/// whether one had been said.
pub fn open_kept(
    make: impl Fn() -> InputConfig,
    stopped: impl Fn() -> bool,
    mut failed: impl FnMut(&io::Error, bool),
) -> Option<(Input, bool)> {
    let mut again = Reopen::default();
    loop {
        match Input::open(make()) {
            Ok(i) => return Some((i, again.opened())),
            Err(e) => {
                let say = again.failed(&e);
                failed(&e, say);
            }
        }
        if !again.wait(&stopped) {
            return None;
        }
    }
}

/// The longest wait between tries (`IDN_INPUT_OPEN_RETRY_S`, seconds, at least 1).
fn retry_max() -> Duration {
    let s = idn_common::switches::value("IDN_INPUT_OPEN_RETRY_S")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(30);
    Duration::from_secs(s.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_is_said_once_and_the_waits_grow() {
        let ms = Duration::from_millis;
        let mut r = Reopen::within(ms(20), ms(40));
        assert!(r.due());
        let (a, b) = (io::Error::other("no port"), io::Error::other("no thread"));
        assert!(r.failed(&a) && !r.due());
        let t = Instant::now();
        assert!(r.wait(|| false) && r.due());
        assert!(!r.failed(&a), "said already");
        assert!(r.wait(|| false));
        assert!(t.elapsed() >= ms(50), "20 ms, then 40");
        assert!(r.failed(&b), "another reason");
        assert!(r.opened() && r.due());
        assert!(!r.opened(), "nothing said since");
    }

    #[test]
    fn a_stop_ends_the_wait() {
        let mut r = Reopen::within(Duration::from_secs(60), Duration::from_secs(60));
        r.failed(&io::Error::other("no port"));
        let t = Instant::now();
        assert!(!r.wait(|| t.elapsed() > Duration::from_millis(50)));
        assert!(t.elapsed() < Duration::from_secs(10));
    }
}
