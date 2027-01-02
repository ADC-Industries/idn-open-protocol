//! The screen's fallback (idn-display.md §D.8.4) follows `idn_display_proto::fallback`,
//! the rule the Android display follows too. Here: that rule driven by a real receiver.

/// A feed that isn't there, received for real (no window): connecting with the screen
/// black, the fallback once `after_s` has passed, the receiver's failed attempts counted
/// (`InputStats::retries`) and the cap reached.
mod absent {
    use crate::proto::{Fallback, Show, Showing, SoundCardState, State};
    use crate::receive::{self, Latest, Link};
    use idn_common::sync::LockOk as _;
    use idn_display_proto::fallback::{Track, decide};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    /// A sound card that isn't there (not yet: an HDMI output, a USB card) is said in what
    /// was seen, with why; the feed goes on being received.
    #[test]
    fn a_sound_card_that_isnt_there_is_said() {
        let (link, stop) = (Arc::new(Link::default()), Arc::new(AtomicBool::new(false)));
        let t = receive::run(
            receive::Config {
                source: "127.0.0.1:9".into(),
                receiver_name: "test".into(),
                audio: Some("no such sound card".into()),
                secure: None,
                discovery_server: None,
                mdns_fallback: Default::default(),
                gpu: None,
                gpu_software: false,
                gpu_errors: Default::default(),
                game: false,
                sync: None,
                lead: None,
            },
            Arc::new(Latest::default()),
            link.clone(),
            stop.clone(),
            || {},
        );
        let start = Instant::now();
        let mut card = None;
        while start.elapsed() < Duration::from_secs(30) && card.is_none() {
            card = link.seen.lock_ok().sound_card.clone();
            std::thread::sleep(Duration::from_millis(20));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = t.join();
        let card = card.expect("the card said");
        assert_eq!(card.device, "no such sound card");
        assert_eq!(card.state, SoundCardState::Missing);
        assert!(card.error.is_some_and(|e| !e.is_empty()));
    }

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
                mdns_fallback: Default::default(),
                gpu: None,
                gpu_software: false,
                gpu_errors: Default::default(),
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
