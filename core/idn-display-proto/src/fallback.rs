//! What a screen shows while its feed is gone (idn-display.md §D.8.4): the last picture
//! held for `after_s`, then the fallback (the logo by default), until the feed's pictures
//! come again. `after_s` counts from when the feed was set while it has never shown a
//! picture, so a feed that never connects falls back too; after it played, from the loss.
//!
//! Pure: given what the receiver has seen, [`decide`] says the state and what is on the
//! screen, so the timing is tested without a window or a network. The desktop display and
//! the Android display both follow it ([`Track`] keeps what [`decide`] needs over time).

use crate::proto::{Fallback, Show, Showing, State};
use std::time::{Duration, Instant};

/// What the screen's receiver has seen.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Seen {
    /// A feed is set.
    pub feed: bool,
    /// Since when the feed's pictures are missing: since it was set (no picture yet), or
    /// since its connection was lost. `None`: they come.
    pub out_for: Option<Duration>,
    /// The feed has shown pictures since it was set (a loss is then "lost", not
    /// "connecting").
    pub played: bool,
    /// A picture is on the screen to hold (this feed's or the one before).
    pub picture: bool,
    /// The reconnect cap was reached.
    pub gave_up: bool,
}

/// The state and what is shown.
pub fn decide(f: &Fallback, s: &Seen) -> (State, Showing) {
    if !s.feed {
        return (State::Idle, Showing::Black);
    }
    if s.gave_up {
        return (State::Fallback, fallback_shows(f, s.picture));
    }
    match s.out_for {
        None => (State::Playing, Showing::Feed),
        Some(t) if t.as_secs_f64() < f.after_s => (
            if s.played {
                State::Lost
            } else {
                State::Connecting
            },
            if s.picture {
                Showing::Last
            } else {
                Showing::Black
            },
        ),
        Some(_) => (State::Fallback, fallback_shows(f, s.picture)),
    }
}

/// What the fallback shows: its `show`, black for "last" with no picture to hold.
pub fn fallback_shows(f: &Fallback, picture: bool) -> Showing {
    match f.show {
        Show::Last if picture => Showing::Last,
        Show::Last | Show::Black => Showing::Black,
        Show::Logo => Showing::Logo,
        Show::Slideshow => Showing::Slideshow,
    }
}

/// A feed followed over time (the screen's tick, §D.8.4): since when its pictures are
/// missing, whether it has played, whether the reconnect cap was reached.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Track {
    /// Since when the feed's pictures are missing (set with the feed, or at a loss).
    pub out_since: Option<Instant>,
    /// The feed has shown a picture since it was set.
    pub played: bool,
    /// The reconnect cap was reached (until the feed is set again).
    pub gave_up: bool,
}

impl Track {
    /// A new feed set at `now`: its pictures missing from then.
    pub fn restart(&mut self, now: Instant) {
        *self = Track {
            out_since: Some(now),
            ..Default::default()
        };
    }

    /// The feed's pictures come (again).
    pub fn back(&mut self) {
        self.out_since = None;
        self.played = true;
    }

    /// The feed's pictures went at `now` (missing already: the earlier time stays, so a
    /// feed that never came counts from when it was set).
    pub fn out(&mut self, now: Instant) {
        self.out_since.get_or_insert(now);
    }

    /// The receiver's failed attempts since it was last connected: true when the
    /// reconnect cap is reached now (the receiver is then stopped).
    pub fn attempts(&mut self, attempts: u64, f: &Fallback) -> bool {
        if !self.gave_up && self.out_since.is_some() && capped(f, attempts) {
            self.gave_up = true;
            return true;
        }
        false
    }

    /// What the receiver says now: connected, its last picture's arrival, its failed
    /// attempts since it was last connected. True when the reconnect cap is reached now
    /// (the receiver is then stopped).
    pub fn update(
        &mut self,
        connected: bool,
        last_picture: Option<Instant>,
        attempts: u64,
        f: &Fallback,
        now: Instant,
    ) -> bool {
        let back = connected && last_picture.is_some_and(|t| self.out_since.is_none_or(|o| t >= o));
        if back {
            self.back();
        } else if !connected {
            self.out(now);
        }
        self.attempts(attempts, f)
    }

    /// For [`decide`]: with a feed set or not, a picture on the screen or not.
    pub fn seen(&self, feed: bool, picture: bool, now: Instant) -> Seen {
        Seen {
            feed,
            out_for: self.out_since.map(|t| now.saturating_duration_since(t)),
            played: self.played,
            picture,
            gave_up: self.gave_up,
        }
    }
}

/// Whether the reconnect cap is reached after `attempts` failed attempts.
pub fn capped(f: &Fallback, attempts: u64) -> bool {
    f.reconnect_cap > 0 && attempts >= u64::from(f.reconnect_cap)
}

/// The slide shown `elapsed` into the fallback, of `n` slides each `slide_s`.
pub fn slide(n: usize, slide_s: u32, elapsed: Duration) -> Option<usize> {
    (n > 0).then(|| (elapsed.as_secs() / u64::from(slide_s.max(1))) as usize % n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: f64) -> Option<Duration> {
        Some(Duration::from_secs_f64(s))
    }

    #[test]
    fn the_last_picture_is_held_then_the_logo_shows_until_the_feed_is_back() {
        let f = Fallback::default();
        let lost = |t| Seen {
            feed: true,
            out_for: at(t),
            played: true,
            picture: true,
            gave_up: false,
        };
        assert_eq!(
            decide(
                &f,
                &Seen {
                    out_for: None,
                    ..lost(0.0)
                }
            ),
            (State::Playing, Showing::Feed)
        );
        assert_eq!(decide(&f, &lost(0.1)), (State::Lost, Showing::Last));
        assert_eq!(decide(&f, &lost(4.9)), (State::Lost, Showing::Last));
        assert_eq!(decide(&f, &lost(5.0)), (State::Fallback, Showing::Logo));
        assert_eq!(decide(&f, &lost(600.0)), (State::Fallback, Showing::Logo));
        // A new feed that never comes: connecting (black, nothing to hold), then the logo.
        let new = Seen {
            feed: true,
            out_for: at(1.0),
            ..Default::default()
        };
        assert_eq!(decide(&f, &new), (State::Connecting, Showing::Black));
        // The picture of the feed before is held while the new one connects (no gap).
        let swap = Seen {
            picture: true,
            ..new
        };
        assert_eq!(decide(&f, &swap), (State::Connecting, Showing::Last));
        assert_eq!(
            decide(
                &f,
                &Seen {
                    out_for: at(7.0),
                    ..swap
                }
            ),
            (State::Fallback, Showing::Logo)
        );
        // No feed: black, idle.
        assert_eq!(decide(&f, &Seen::default()), (State::Idle, Showing::Black));
    }

    #[test]
    fn each_fallback_and_the_reconnect_cap() {
        let mut f = Fallback {
            after_s: 2.0,
            ..Default::default()
        };
        let s = Seen {
            feed: true,
            out_for: at(3.0),
            played: true,
            picture: true,
            gave_up: false,
        };
        for (show, shown) in [
            (Show::Last, Showing::Last),
            (Show::Black, Showing::Black),
            (Show::Logo, Showing::Logo),
            (Show::Slideshow, Showing::Slideshow),
        ] {
            f.show = show;
            assert_eq!(decide(&f, &s), (State::Fallback, shown), "{show:?}");
        }
        // "Last" with nothing to hold: black.
        f.show = Show::Last;
        assert_eq!(
            decide(
                &f,
                &Seen {
                    picture: false,
                    ..s
                }
            ),
            (State::Fallback, Showing::Black)
        );
        // Given up: the fallback at once, whatever the time.
        f.show = Show::Logo;
        let given_up = Seen {
            out_for: at(0.5),
            gave_up: true,
            ..s
        };
        assert_eq!(decide(&f, &given_up), (State::Fallback, Showing::Logo));
        assert!(!capped(&f, 1_000_000), "0: for ever");
        f.reconnect_cap = 3;
        assert!(!capped(&f, 2) && capped(&f, 3));
        // Slides in turn.
        assert_eq!(slide(0, 8, Duration::from_secs(9)), None);
        assert_eq!(slide(3, 8, Duration::from_secs(7)), Some(0));
        assert_eq!(slide(3, 8, Duration::from_secs(9)), Some(1));
        assert_eq!(slide(3, 8, Duration::from_secs(25)), Some(0));
    }

    #[test]
    fn a_feed_that_never_connects_falls_back_after_after_s_from_when_it_was_set() {
        let f = Fallback::default();
        let t0 = Instant::now();
        let mut t = Track::default();
        t.restart(t0);
        // Connection attempts failing meanwhile don't move the start.
        t.update(false, None, 1, &f, t0 + Duration::from_secs(2));
        t.out(t0 + Duration::from_secs(3));
        let at = |s| decide(&f, &t.seen(true, false, t0 + Duration::from_secs_f64(s)));
        assert_eq!(at(4.9), (State::Connecting, Showing::Black));
        assert_eq!(at(5.0), (State::Fallback, Showing::Logo));
    }

    #[test]
    fn a_feed_lost_after_playing_falls_back_after_after_s_from_the_loss() {
        let f = Fallback::default();
        let t0 = Instant::now();
        let mut t = Track::default();
        t.restart(t0);
        t.back();
        let lost = t0 + Duration::from_secs(60);
        t.out(lost);
        let at = |s| decide(&f, &t.seen(true, true, lost + Duration::from_secs_f64(s)));
        assert_eq!(at(0.0), (State::Lost, Showing::Last));
        assert_eq!(at(4.9), (State::Lost, Showing::Last));
        assert_eq!(at(5.0), (State::Fallback, Showing::Logo));
        // Back: playing again; the cap counts only while the pictures are missing.
        t.back();
        assert_eq!(
            decide(&f, &t.seen(true, true, lost + Duration::from_secs(9))),
            (State::Playing, Showing::Feed)
        );
        let capped_at = Fallback {
            reconnect_cap: 2,
            ..f
        };
        assert!(!t.attempts(5, &capped_at));
        t.out(lost + Duration::from_secs(10));
        assert!(t.attempts(2, &capped_at));
        assert!(!t.attempts(3, &capped_at), "once");
    }
}
