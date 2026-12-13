//! The screen's fallback (idn-display.md §D.8.4) follows `idn_display_proto::fallback`,
//! the rule the Android display follows too. Here: that rule driven by a real receiver.

/// A feed that isn't there, received for real (no window): connecting with the screen
/// black, the fallback once `after_s` has passed, the receiver's failed attempts counted
/// (`InputStats::retries`) and the cap reached.
mod absent {
    use crate::proto::{Fallback, Show, Showing, State};
    use crate::receive::{self, Latest, Link};
    use idn_common::sync::LockOk as _;
    use idn_display_proto::fallback::{Track, decide};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    #[test]
    fn an_absent_feed_falls_back_and_gives_up_at_its_cap() {
        // Nothing listens on the discard port here: each attempt is refused at once.
        let (latest, link, stop) = (
            Arc::new(Latest::default()),
            Arc::new(Link::default()),
            Arc::new(AtomicBool::new(false)),
        );
        let t = receive::run(
            receive::Config {
                source: "127.0.0.1:9".into(),
                receiver_name: "test".into(),
                audio: None,
                secure: None,
                discovery_server: None,
                gpu: None,
                gpu_software: false,
                game: false,
                sync: None,
                lead: None,
            },
            latest,
            link.clone(),
            stop.clone(),
            || {},
        );
        let f = Fallback {
            after_s: 1.0,
            show: Show::Logo,
            reconnect_cap: 2,
            ..Default::default()
        };
        let start = Instant::now();
        let mut track = Track::default();
        track.restart(start);
        let mut seen_states = Vec::new();
        let mut capped_after = None;
        while start.elapsed() < Duration::from_secs(8) && capped_after.is_none() {
            let now = Instant::now();
            let s = link.seen.lock_ok().clone();
            let attempts = link
                .input
                .lock_ok()
                .as_ref()
                .map_or(0, |i| i.stats().retries as u64);
            if track.update(s.connected, s.last_picture, attempts, &f, now) {
                capped_after = Some((start.elapsed(), attempts));
            }
            let (state, showing) = decide(&f, &track.seen(true, false, now));
            if seen_states.last() != Some(&(state, showing)) {
                seen_states.push((state, showing));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = t.join();
        assert_eq!(
            seen_states[..2],
            [
                (State::Connecting, Showing::Black),
                (State::Fallback, Showing::Logo)
            ],
            "{seen_states:?}"
        );
        let (when, attempts) = capped_after.expect("the cap reached");
        assert!(attempts >= 2, "{attempts}");
        assert!(when < Duration::from_secs(8), "{when:?}");
        assert!(track.gave_up);
        assert!(!link.seen.lock_ok().connected);
        // Given up: the fallback stays, whatever the time.
        let later = Instant::now() + Duration::from_secs(60);
        assert_eq!(
            decide(&f, &track.seen(true, false, later)),
            (State::Fallback, Showing::Logo)
        );
    }
}
