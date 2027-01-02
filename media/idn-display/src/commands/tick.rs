//! The screen's tick, step by step: what the feed's receiver has seen, the state and
//! what is shown, the renderer's still and mode, the status to the service.

use super::*;
use crate::still::Look;

/// What the followed feed's receiver has seen, put in the fallback's track: its
/// attempts, why it last failed, and whether the reconnect cap was reached.
pub(super) fn feed_seen(ch: &mut Child, now: Instant) -> (u64, String, bool) {
    let newest = ch.followed();
    let seen = newest.map(|r| r.link.seen.lock_ok().clone());
    let st = newest.and_then(|r| r.input_stats());
    let attempts = st.as_ref().map_or(0, |s| s.retries as u64);
    let capped = match &seen {
        Some(s) => ch.track.update(
            s.connected,
            s.last_picture,
            attempts,
            &ch.settings.fallback,
            now,
        ),
        None => false,
    };
    (attempts, seen.map(|s| s.reason).unwrap_or_default(), capped)
}

/// The state and what is shown, kept with when they began; the fallback's start, and
/// the new feed taking the old one's place once the fallback is up.
pub(super) fn decide_showing(ch: &mut Child, has_picture: bool, now: Instant) -> (State, Showing) {
    let seen = ch.track.seen(!ch.feed.is_empty(), has_picture, now);
    let (state, mut showing) = fallback::decide(&ch.settings.fallback, &seen);
    // No feed, and the fallback asked for then (`idle`): the logo or the slideshow.
    if ch.feed.is_empty() && ch.settings.idle == crate::proto::Idle::Fallback {
        showing = match ch.settings.fallback.show {
            crate::proto::Show::Logo => Showing::Logo,
            crate::proto::Show::Slideshow => Showing::Slideshow,
            _ => Showing::Black,
        };
    }
    if (state, showing) != ch.state {
        ch.state = (state, showing);
        ch.state_since = now;
    }
    // A new feed that never came: the one shown stops too once the fallback is up.
    if state == State::Fallback
        && let Some(n) = ch.next.take()
        && let Some(old) = ch.shown.replace(n)
    {
        old.stop();
    }
    if state == State::Fallback || matches!(showing, Showing::Logo | Showing::Slideshow) {
        ch.fallback_since.get_or_insert(now);
    } else {
        ch.fallback_since = None;
    }
    (state, showing)
}

/// The still to draw (the logo, the slide due, the test pattern), the renderer's mode,
/// and what is shown with the test pattern counted.
pub(super) fn to_draw(
    ch: &mut Child,
    mut showing: Showing,
    now: Instant,
) -> (Option<PathBuf>, Mode, Showing) {
    let f = &ch.settings.fallback;
    let still = match showing {
        Showing::Logo => Some(PathBuf::from(&f.logo)).filter(|p| !p.as_os_str().is_empty()),
        Showing::Slideshow => {
            // Listed after new settings; an empty folder again every
            // [`EMPTY_SLIDES_EVERY`] (pictures put in it are seen then), not at every tick.
            let dir = std::path::Path::new(&f.slideshow);
            if ch
                .slides_at
                .is_none_or(|t| ch.slides.is_empty() && now.duration_since(t) >= EMPTY_SLIDES_EVERY)
                && ch.stills.list(dir)
            {
                // (Listed for the first time: not black yet.)
                if ch.slides_at.is_none() && ch.slides.is_empty() {
                    ch.still_wait.get_or_insert(now);
                }
                ch.slides_at = Some(now);
            }
            if let Some(l) = ch.stills.slides(dir, now) {
                ch.slides = l;
            }
            let at = ch
                .fallback_since
                .map_or(Duration::ZERO, |t| now.duration_since(t));
            fallback::slide(ch.slides.len(), f.slide_s, at).map(|k| ch.slides[k].clone())
        }
        _ => None,
    };
    let mut mode = match showing {
        Showing::Feed | Showing::Last => Mode::Feed,
        Showing::Black | Showing::TestPattern => Mode::Black,
        Showing::Logo | Showing::Slideshow => Mode::Still,
    };
    // The test pattern over everything (the feed still received, its picture back
    // once the pattern is off).
    let still = if ch.test {
        mode = Mode::Still;
        showing = Showing::TestPattern;
        Some(PathBuf::from(TEST_PATTERN))
    } else {
        still
    };
    (still, mode, showing)
}

/// The renderer given the still and the mode, and the identify overlay ended when due:
/// whether anything changed (the screen is drawn again then).
pub(super) fn set_renderer(
    ch: &mut Child,
    renderer: &mut Option<crate::render::Renderer>,
    still: Option<PathBuf>,
    mode: Mode,
    now: Instant,
) -> bool {
    let mut changed = false;
    if let Some(r) = renderer {
        if ch.stills.read_again(now) {
            ch.still_again = true;
        }
        if still != ch.still || ch.still_again || ch.still_wait.is_some() {
            let size = r.size();
            let test = std::path::Path::new(TEST_PATTERN);
            let pattern;
            let look = match still.as_deref() {
                None => Look::Failed,
                Some(p) if p == test => {
                    pattern = crate::still::test_pattern(size.0, size.1);
                    Look::Here(&pattern)
                }
                // Read once, then kept (a slideshow going round again, the logo coming
                // back).
                Some(p) => ch.stills.get(p, now),
            };
            match look {
                Look::Here(pic) => {
                    r.set_still(Some(pic));
                    ch.still = still;
                    (ch.still_ok, ch.still_again) = (true, false);
                    ch.still_wait = None;
                    changed = true;
                }
                // The still before it stays until it is read (the test pattern doesn't).
                Look::Coming => {
                    if ch.still.as_deref() == Some(test) {
                        ch.still = None;
                        ch.still_ok = false;
                    }
                    if !ch.still_ok {
                        ch.still_wait.get_or_insert(now);
                    }
                }
                // None, or one that can't be read (asked again at each tick: tried again
                // after a while): black.
                Look::Failed => {
                    // (A slideshow whose folder is being listed.)
                    if mode != Mode::Still || still.is_some() || !ch.stills.listing() {
                        ch.still_wait = None;
                    }
                    if ch.still_ok {
                        r.set_still(None);
                        changed = true;
                    }
                    ch.still = None;
                    ch.still_ok = false;
                    ch.still_again = false;
                }
            }
        }
        // A logo that can't be read: black. One being read: what was shown, for a moment.
        let mode = match mode {
            Mode::Still if !ch.still_ok && ch.still_coming(now) => r.mode,
            Mode::Still if !ch.still_ok => Mode::Black,
            m => m,
        };
        if r.mode != mode {
            r.mode = mode;
            changed = true;
        }
        if ch.identify_until.is_some_and(|t| now >= t) {
            ch.identify_until = None;
            r.set_overlay(None);
            changed = true;
        }
    }
    changed
}

/// The status as it stands: the state, what is shown and why, with the figures (the
/// rates worked out again each second).
pub(super) fn status_now(
    ch: &mut Child,
    (state, showing): (State, Showing),
    attempts: u64,
    retry_reason: String,
    paced: &Option<Arc<timing::ScreenClock>>,
    renderer: &Option<crate::render::Renderer>,
    now: Instant,
) -> Status {
    let newest = ch.followed();
    let st = newest.and_then(|r| r.input_stats());
    let seen = newest
        .map(|r| r.link.seen.lock_ok().clone())
        .unwrap_or_default();
    let pictures = newest.filter(|r| r.with.2.is_some() || r.by_time).map(|r| {
        let (repeated, skipped) = r.latest.repeated_and_skipped();
        crate::proto::PictureStats {
            by_time: r.by_time,
            refresh_ms: paced
                .as_ref()
                .and_then(|c| c.period(now))
                .map_or(0.0, |p| (p.as_secs_f64() * 1e6).round() / 1e3),
            early: r.timing.early,
            on_time: r.timing.on_time,
            late: r.timing.late,
            skipped,
            repeated,
            mean_ms: (r.timing.mean_ms() * 10.0).round() / 10.0,
            worst_ms: (r.timing.worst_ms * 10.0).round() / 10.0,
        }
    });
    let dt = now.duration_since(ch.rate_at.0).as_secs_f64();
    if dt >= 1.0 {
        let bytes = st.as_ref().map_or(0, |s| s.video_bytes + s.audio_bytes);
        ch.rates = (
            bytes.saturating_sub(ch.rate_at.1) as f64 * 8.0 / 1000.0 / dt,
            seen.pictures.saturating_sub(ch.rate_at.2) as f64 / dt,
        );
        ch.rate_at = (now, bytes, seen.pictures);
    }
    let reason = match state {
        State::Fallback if ch.track.gave_up => format!(
            "gave up after {} attempts{}",
            ch.settings.fallback.reconnect_cap,
            if retry_reason.is_empty() {
                String::new()
            } else {
                format!(" ({retry_reason})")
            }
        ),
        State::Lost | State::Connecting | State::Fallback => retry_reason,
        _ => String::new(),
    };
    // A logo or slide that can't be read is black on the screen: said so.
    let showing = match showing {
        Showing::Logo | Showing::Slideshow if !ch.still_ok && !ch.still_coming(now) => {
            Showing::Black
        }
        s => s,
    };
    Status {
        state,
        showing,
        reason,
        routed_to: seen.routed_to.clone(),
        attempts: if ch.track.out_since.is_some() {
            attempts
        } else {
            0
        },
        gave_up: ch.track.gave_up,
        for_s: (now.duration_since(ch.state_since).as_secs_f64() * 10.0).round() / 10.0,
        stats: status_stats(ch, &st, &seen, renderer, pictures),
    }
}

/// The status's figures: the feed's bitrate and pictures, how it comes, its sync and
/// sound, and a wall's pictures by time.
fn status_stats(
    ch: &Child,
    st: &Option<idn_open_protocol::input::InputStats>,
    seen: &receive::Seen,
    renderer: &Option<crate::render::Renderer>,
    pictures: Option<crate::proto::PictureStats>,
) -> crate::proto::Stats {
    let tenth = |ms: f64| (ms * 10.0).round() / 10.0;
    let clock = idn_open_protocol::node::clock::in_use();
    crate::proto::Stats {
        decode_limit: None,
        // (Put in by the caller, which has it.)
        genlock: None,
        clock_in_use: clock.name().to_owned(),
        clock_held_s: clock.held_s(),
        bitrate_kbps: (ch.rates.0 * 10.0).round() / 10.0,
        received: seen.pictures,
        shown: ch.shown_count,
        dropped: st.as_ref().map_or(0, |s| s.video_dropped as u64),
        late: st.as_ref().map_or(0, |s| s.late as u64) + seen.left_out,
        fps: (ch.rates.1 * 10.0).round() / 10.0,
        decode: if seen.pictures == 0 {
            String::new()
        } else if seen.on_gpu {
            "gpu".into()
        } else {
            "cpu".into()
        },
        source_size: seen.size.map(|(w, h)| [w, h]),
        screen_size: renderer
            .as_ref()
            .map_or([0, 0], |r| [r.size().0, r.size().1]),
        frame_rate: seen.frame_rate.map(|f| (f * 1000.0).round() / 1000.0),
        transport: seen.via.to_owned(),
        encrypted: st.as_ref().is_some_and(|s| s.encrypted),
        site_trust: st.as_ref().is_some_and(|s| s.site_trust),
        found_by: (st.as_ref().and_then(|s| s.found_by)).map(|f| f.name().to_owned()),
        reconnects: st.as_ref().map_or(0, |s| s.reconnects as u64),
        decode_errors: st.as_ref().map_or(0, |s| s.video_errors as u64),
        sync: st
            .as_ref()
            .and_then(|s| s.sync.as_ref())
            .map(|y| crate::proto::SyncStats {
                group: y.group.clone(),
                mode: y.mode.to_owned(),
                delay_ms: y.delay_ms,
                need_ms: y.need_ms.filter(|_| y.mode == "auto").map(tenth),
                late: y.late as u64,
                hold_pictures: ch.settings.audio.hold_pictures,
                sound_adds_ms: y.sound_adds_ms.map(tenth),
                // (Told as the sound engine does: more than 0 is a clock that is behind.)
                source_clock_off_ms: y.source_clock_off_us.map(|us| (-us as f64 / 1e3).round()),
                source_clock_looks_right: y.source_clock_looks_right,
            }),
        sound: seen.sound.clone(),
        sound_card: seen.sound_card.clone(),
        waits: seen.waits.map(|w| {
            let ms = |ns: i64| (ns as f64 / 1e5).round() / 10.0;
            crate::proto::WaitStats {
                asked_ms: ms(w.asked_ns),
                possible_ms: ms(w.possible_ns),
                early: w.early,
                dead_moments: w.dead.count,
                longest_dead_ms: (w.dead.count > 0).then(|| w.dead.longest_ms()),
            }
        }),
        age: ch.shown.as_ref().and_then(|r| r.ages.told(Instant::now())),
        // A wall's pictures: by time or as they come, and how they met their
        // moments (§D.8.7).
        pictures,
    }
}

/// The status line to the service.
pub(super) fn say_status(ch: &mut Child, status: Status, now: Instant) {
    // Said again when what matters changes (not the figures), or each second.
    let key = format!(
        "{:?}{:?}{}{}{}{:?}{:?}{:?}{:?}",
        status.state,
        status.showing,
        status.reason,
        status.attempts,
        status.gave_up,
        status.routed_to,
        status.stats.source_size,
        status.stats.sound_card,
        status.stats.genlock.as_ref().map(|l| l.state)
    );
    if key != ch.said || now.duration_since(ch.said_at) >= Duration::from_secs(1) {
        ch.said = key;
        ch.said_at = now;
        say(&FromChild::Status { status });
    }
}
