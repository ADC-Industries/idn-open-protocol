//! Feedback detection's thread (idn-mixer.md §M.31): every half frame (43 ms at 48 kHz)
//! each watched bus's newest frame is copied out, the desk taken a bus at a time, analysed
//! with it let go ([`crate::feedback::Watch`]), and the notches that changed handed back. A ring
//! found is a `feedback` event (warning); a ring gone, or cleared, the same event with
//! level `ok` and `over: true`. The state's `feedback` lists each watched bus's rings and
//! notches.

use super::*;
use crate::feedback::{Change, FeedbackView};

/// Runs the rounds until the desk stops.
pub(super) fn run(sh: &Arc<Shared>) {
    let rate = sh.rate;
    let hop = Duration::from_secs_f64(crate::feedback::hop(rate) as f64 / f64::from(rate));
    let mut next = Instant::now();
    while !sh.stop.load(Ordering::Relaxed) {
        next += hop;
        match next.checked_duration_since(Instant::now()) {
            Some(d) => std::thread::sleep(d),
            // Behind (a stall): on from now, not rushing to catch up.
            None => next = Instant::now(),
        }
        round(sh);
    }
}

/// One round: the frames taken, analysed, the notches handed to the desk, what changed
/// told.
pub(super) fn round(sh: &Shared) {
    let (s, changes, moved) = {
        let mut slot = sh.feedback.lock_ok();
        // (Nothing asked of the desk while no bus is watched.)
        if (slot.as_ref()).is_some_and(|w| w.idle(&sh.said.settings())) {
            return;
        }
        // The watch lent to the desk for the frames (copied between two blocks), ...
        asks::with_watch(sh, &mut slot, Ask::Buses);
        let s = sh.said.settings();
        // ... analysed here, where the clock's thread waits for nothing, ...
        let (changes, pending) = match slot.as_mut() {
            Some(w) => (w.analyse(&s), w.pending()),
            None => (Vec::new(), false),
        };
        // ... and lent once more for the notches that changed.
        let moved = pending
            && asks::with_watch(sh, &mut slot, |watch| Ask::Notches {
                watch,
                moved: false,
            });
        (s, changes, moved)
    };
    tell(sh, &s, &changes);
    if moved || !changes.is_empty() {
        sh.version.bump();
    }
}

/// Each change an event on the push channels and in the site's log.
fn tell(sh: &Shared, s: &Settings, changes: &[(usize, Change)]) {
    let r = |v: f32| (f64::from(v) * 10.0).round() / 10.0;
    for (k, c) in changes {
        let name = crate::feedback::bus_label(s, *k);
        let bus = bus_strip_name(*k);
        match c {
            Change::Ring {
                hz,
                level_db,
                notch_db,
            } => {
                let text = match notch_db {
                    Some(d) => format!(
                        "feedback at {} on {name}: notched {} dB",
                        crate::feedback::hz_text(*hz),
                        r(*d)
                    ),
                    None => format!("feedback at {} on {name}", crate::feedback::hz_text(*hz)),
                };
                sh.events.emit(
                    "feedback",
                    "warning",
                    &text,
                    json!({"bus": bus, "strip": k, "name": name, "hz": r(*hz),
                           "level_db": r(*level_db), "notch_db": notch_db.map(r)}),
                );
            }
            Change::Over { hz } => {
                sh.events.emit(
                    "feedback",
                    "ok",
                    &format!(
                        "no more feedback at {} on {name}",
                        crate::feedback::hz_text(*hz)
                    ),
                    json!({"bus": bus, "strip": k, "name": name, "hz": r(*hz), "over": true}),
                );
            }
        }
    }
}

impl Console {
    /// The rings found and the notches placed on each watched bus (§M.31): the state's
    /// `feedback` (and `GET /api/v1/feedback`), typed.
    pub fn feedback(&self) -> FeedbackView {
        let s = self.shared.said.settings();
        let slot = self.shared.feedback.lock_ok();
        slot.as_ref().map(|w| w.view(&s)).unwrap_or_default()
    }

    /// Clears the feedback notches of bus strip `strip` (its place among the state's
    /// `bus_names`; [`crate::desk::named_bus`] gives it from a command's address), or of
    /// every bus with `None`: they glide out, and the rings reported there end (`feedback`
    /// events with `over`). A ring still sounding is found again.
    pub fn clear_feedback(&self, strip: Option<usize>) -> Result<(), String> {
        if strip.is_some_and(|k| k >= BUS_STRIPS) {
            return Err("no such bus".into());
        }
        let s = self.shared.said.settings();
        let changes = {
            let mut slot = self.shared.feedback.lock_ok();
            let changes = slot.as_mut().map(|w| w.clear(strip)).unwrap_or_default();
            asks::with_watch(&self.shared, &mut slot, |watch| Ask::Notches {
                watch,
                moved: false,
            });
            changes
        };
        tell(&self.shared, &s, &changes);
        self.changed();
        Ok(())
    }

    /// `feedback_clear {bus? | group? | matrix? | fx?}`: one bus strip named as the
    /// `insert` command names it, or every bus with none named.
    pub(super) fn feedback_clear(&self, v: &Value) -> Result<(), String> {
        let named = ["bus", "group", "matrix", "fx"]
            .iter()
            .any(|k| !v[*k].is_null());
        let strip = if named { Some(named_bus(v)?) } else { None };
        self.clear_feedback(strip)
    }

    /// One round of feedback detection now (it runs by itself every half frame).
    pub fn feedback_round(&self) {
        round(&self.shared);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn console(name: &str) -> Console {
        Console::start(ConsoleConfig {
            name: name.into(),
            channels: 2,
            inputs: 2,
            mdns: Some(false),
            iem: crate::iem::IemConfig {
                port: Some(0),
                ..Default::default()
            },
            ..Default::default()
        })
        .unwrap()
    }

    /// The aux buses are watched from the start (reported only), the main bus and the
    /// others not; the state lists the watched ones.
    #[test]
    fn the_aux_buses_are_watched_by_default() {
        let c = console("Feedback defaults");
        let s = c.settings();
        assert_eq!(s.main.feedback, crate::feedback::FeedbackMode::Off);
        assert!(
            s.aux
                .iter()
                .all(|b| b.feedback == crate::feedback::FeedbackMode::Detect)
        );
        assert_eq!(s.monitor.feedback, crate::feedback::FeedbackMode::Off);
        let v = c.feedback();
        assert_eq!(v.buses.len(), crate::desk::AUX);
        assert_eq!(v.buses[0].bus, "aux 1");
        assert_eq!(v.buses[0].strip, 1);
        assert!(
            v.buses
                .iter()
                .all(|b| b.rings.is_empty() && b.notches.is_empty())
        );
        let st = c.state();
        assert_eq!(st["feedback"]["buses"].as_array().map(Vec::len), Some(16));
    }

    /// Nothing is asked of the desk for feedback while no bus is watched, once those that were
    /// are let go; and again as soon as one is.
    #[test]
    fn no_bus_watched_asks_nothing_of_the_desk() {
        let c = pretend::desk("Feedback off", 2, 128);
        let clock = pretend::Clock::begin(&c);
        let watch = |mode| {
            change_settings(&c.shared, false, |s| {
                for k in 0..BUS_STRIPS {
                    if let Some(b) = s.bus_mut(k) {
                        b.feedback = mode;
                    }
                }
                Ok(())
            })
            .unwrap();
        };
        let asks_a_round = || {
            let before = clock.asks();
            c.feedback_round();
            clock.asks() - before
        };
        assert_eq!(asks_a_round(), 1, "the aux buses are watched");
        watch(crate::feedback::FeedbackMode::Off);
        asks_a_round();
        assert_eq!(asks_a_round(), 0);
        watch(crate::feedback::FeedbackMode::Detect);
        assert_eq!(asks_a_round(), 1);
    }

    /// The mode is a bus setting (`bus`, `group`, `matrix`, `fx`); the thresholds and
    /// notches are the desk's (`desk {feedback}`), held to their ranges.
    #[test]
    fn feedback_settings_are_set_and_held_to_their_ranges() {
        let c = console("Feedback settings");
        c.command("bus", &json!({"bus": "main", "feedback": "notch"}))
            .unwrap();
        c.command("matrix", &json!({"matrix": 2, "feedback": "detect"}))
            .unwrap();
        assert!(
            c.command("bus", &json!({"bus": 3, "feedback": "loud"}))
                .is_err()
        );
        c.command(
            "desk",
            &json!({"feedback": {"notch_db": 100, "notch_q": 2, "notches": 9, "persist_ms": 400}}),
        )
        .unwrap();
        let s = c.settings();
        assert_eq!(s.main.feedback, crate::feedback::FeedbackMode::Notch);
        assert_eq!(s.matrix[1].feedback, crate::feedback::FeedbackMode::Detect);
        assert_eq!(s.feedback.notch_db, 30.0);
        assert_eq!(s.feedback.notch_q, 5.0);
        assert_eq!(s.feedback.notches, crate::feedback::MAX_NOTCHES);
        assert_eq!(s.feedback.persist_ms, 400.0);
        // The rest as they were.
        assert_eq!(s.feedback.min_level_db, -50.0);
        let v = c.feedback();
        assert_eq!(v.buses[0].bus, "main");
        assert_eq!(v.buses[0].mode, crate::feedback::FeedbackMode::Notch);
    }

    /// A snapshot's recall leaves the buses' feedback detection as the desk has it, and
    /// changing it doesn't show the snapshot changed.
    #[test]
    fn a_recall_keeps_the_desks_feedback_detection() {
        let c = console("Feedback recall");
        c.snapshot_save("A").unwrap();
        c.command("bus", &json!({"bus": 2, "feedback": "notch"}))
            .unwrap();
        c.command("desk", &json!({"feedback": {"notch_db": 6}}))
            .unwrap();
        assert_eq!(c.state()["snapshot"]["changed"], false);
        c.snapshot_recall("A").unwrap();
        let s = c.settings();
        assert_eq!(s.aux[1].feedback, crate::feedback::FeedbackMode::Notch);
        assert_eq!(s.feedback.notch_db, 6.0);
    }

    /// `feedback_clear` names a bus as `insert` does, or none (every bus); a bus that
    /// isn't one is refused.
    #[test]
    fn feedback_clear_takes_a_bus_or_none() {
        let c = console("Feedback clear");
        c.command("feedback_clear", &json!({})).unwrap();
        c.command("feedback_clear", &json!({"bus": 2})).unwrap();
        c.command("feedback_clear", &json!({"bus": "main"}))
            .unwrap();
        c.command("feedback_clear", &json!({"matrix": 1})).unwrap();
        assert!(c.command("feedback_clear", &json!({"bus": 99})).is_err());
        assert!(c.command("feedback_clear", &json!({"group": 0})).is_err());
        assert!(c.clear_feedback(Some(crate::desk::BUS_STRIPS)).is_err());
        c.feedback_round();
    }
}
