//! Tells when an engine has ended: its threads, its outputs and its GPU gone, whoever let go
//! of it last.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

/// How often a wait looks whether the engine has ended.
const LOOK_EVERY: Duration = Duration::from_millis(5);

/// Kept by each part of a running engine, as the last thing it lets go of: the engine has
/// ended once nobody has one.
#[derive(Clone, Default)]
pub(crate) struct Alive(Arc<()>);

impl Alive {
    /// What tells when nobody keeps this any more.
    pub(crate) fn end(&self) -> EngineEnd {
        EngineEnd(Arc::downgrade(&self.0))
    }
}

/// Tells when an engine has ended ([`Switcher::end`](super::Switcher::end)). It keeps nothing
/// of the engine running.
#[derive(Debug, Clone)]
pub struct EngineEnd(Weak<()>);

impl EngineEnd {
    /// Whether the engine has ended.
    pub fn ended(&self) -> bool {
        self.0.strong_count() == 0
    }

    /// Waits at most `limit` for the engine to end; whether it has. It ends once every
    /// [`Switcher`](super::Switcher) `Arc` is let go: this doesn't stop it.
    pub fn wait(&self, limit: Duration) -> bool {
        let begun = Instant::now();
        while !self.ended() {
            let left = limit.saturating_sub(begun.elapsed());
            if left.is_zero() {
                return false;
            }
            std::thread::sleep(left.min(LOOK_EVERY));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_engine_has_ended_once_no_part_keeps_it() {
        let a = Alive::default();
        let b = a.clone();
        let end = a.end();
        drop(a);
        assert!(!end.ended());
        assert!(!end.wait(Duration::from_millis(20)));
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(b);
        });
        assert!(end.wait(Duration::from_secs(20)));
        assert!(end.ended() && end.wait(Duration::ZERO));
        t.join().unwrap();
    }
}
