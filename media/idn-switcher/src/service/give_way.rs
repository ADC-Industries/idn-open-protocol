//! The inputs' own recordings give way first: while the program's outputs, streams and
//! recordings (and the mixes') show that the machine can't keep up, the inputs' own take
//! fewer pictures, a step at a time ([`TapLevel`]: every second one, then none), and take
//! them again a step at a time once all has been well for a while. Their files keep their
//! sound and their timing. Looked at each second; events `iso_reduced` and `iso_restored`,
//! and the problem `iso_reduced` while it lasts.

use super::*;
use crate::TapLevel;

/// A trouble that comes back within this time never went (one second without a skipped
/// picture between two with).
const SAME_TROUBLE: Duration = Duration::from_millis(2500);

/// A recording of the program that waits for its disk with this much or more is in trouble.
const DISK_BEHIND_MS: u32 = 1000;

/// After the recordings took no pictures, one without sound shows nothing written for this
/// long: its rate is measured every 2 s, over what came before too.
const WRITES_AGAIN: Duration = Duration::from_secs(5);

/// An input's own recording whose input has had no picture for this long says so.
const NO_PICTURE: Duration = Duration::from_secs(3);

/// What the inputs' own recordings do now, and since when all was well or not.
#[derive(Default)]
pub(super) struct GiveWay {
    level: TapLevel,
    /// The trouble (or its last step) began, and was last seen.
    trouble: Option<(Instant, Instant)>,
    /// All well (or the last step back) since.
    calm: Option<Instant>,
    /// They took no pictures at the last look, or last did then.
    none_at: Option<Instant>,
    /// What the trouble is, or was last.
    why: &'static str,
    /// The program's late frames, and each destination's skipped pictures, at the last look.
    late: Option<u64>,
    skipped: std::collections::BTreeMap<u64, u64>,
}

/// One of the program's (or a mix's) destinations at a look.
struct Seen {
    id: u64,
    skipped: u64,
    /// A recording: what it waits for its disk with, ms.
    disk_ms: u32,
}

impl GiveWay {
    /// What shows that the machine can't keep up, against the last look: the program's
    /// `late` frames, or `all` its destinations.
    fn trouble(&mut self, late: u64, all: &[Seen]) -> Option<&'static str> {
        let was = self.late.replace(late).unwrap_or(late);
        let mut skips = false;
        let mut now = std::collections::BTreeMap::new();
        for d in all {
            skips |= self.skipped.get(&d.id).is_some_and(|w| d.skipped > *w);
            now.insert(d.id, d.skipped);
        }
        self.skipped = now;
        if late.saturating_sub(was) >= problems::LATE_PER_ROUND {
            Some("late_frames")
        } else if skips {
            Some("pictures_skipped")
        } else if all.iter().any(|d| d.disk_ms >= DISK_BEHIND_MS) {
            Some("disk_behind")
        } else {
            None
        }
    }

    /// One look: the new level when it is time for a step, one down once the `trouble` has
    /// lasted `after`, one back once all was well for `back`.
    fn step(
        &mut self,
        trouble: Option<&'static str>,
        after: Duration,
        back: Duration,
        now: Instant,
    ) -> Option<TapLevel> {
        if let Some(why) = trouble {
            self.why = why;
            self.calm = None;
            let began = self.trouble.map_or(now, |t| t.0);
            self.trouble = Some((began, now));
            let lower = match self.level {
                TapLevel::Full => TapLevel::Half,
                TapLevel::Half => TapLevel::Paused,
                TapLevel::Paused => return None,
            };
            if now.saturating_duration_since(began) < after {
                return None;
            }
            self.trouble = Some((now, now));
            self.level = lower;
            return Some(lower);
        }
        let gone = |t: &(Instant, Instant)| now.saturating_duration_since(t.1) >= SAME_TROUBLE;
        if self.trouble.as_ref().is_some_and(gone) {
            self.trouble = None;
        }
        let calm = *self.calm.get_or_insert(now);
        let higher = match self.level {
            TapLevel::Full => return None,
            TapLevel::Half => TapLevel::Full,
            TapLevel::Paused => TapLevel::Half,
        };
        if now.saturating_duration_since(calm) < back {
            return None;
        }
        self.calm = Some(now);
        self.level = higher;
        Some(higher)
    }

    /// No recording gives way (any more): whether one did.
    fn end(&mut self) -> bool {
        self.trouble = None;
        self.calm = None;
        std::mem::take(&mut self.level) != TapLevel::Full
    }

    /// A look `now`, before its step: whether they take no pictures until then.
    fn note_none(&mut self, now: Instant) {
        if self.level == TapLevel::Paused {
            self.none_at = Some(now);
        }
    }

    /// Whether they take no pictures `now`, or did until a moment ago ([`WRITES_AGAIN`]).
    fn takes_none(&self, now: Instant) -> bool {
        let lately = |t: Instant| now.saturating_duration_since(t) < WRITES_AGAIN;
        self.level == TapLevel::Paused || self.none_at.is_some_and(lately)
    }

    /// Its level while it is less than all.
    fn reduced(&self) -> Option<&'static str> {
        (self.level != TapLevel::Full).then(|| self.level.name())
    }
}

/// What is said of a reason.
fn text_of(why: &str) -> &'static str {
    match why {
        "late_frames" => "the program's frames are late",
        "disk_behind" => "the program's recording waits for its disk",
        _ => "pictures of the program or its streams are skipped",
    }
}

/// The write buffer of an input's own recording that gives way, MB, of `mb` for any other: a
/// quarter, so that on a disk that can't keep up it is the one with a gap.
pub(super) fn iso_buffer_mb(mb: u32) -> u32 {
    (mb / 4).max(16).min(mb)
}

impl Service {
    /// One look at the load, with the engine's state `st` (each second).
    pub(super) fn share_load(&self, st: &Value, now: Instant) {
        let late = st["late_frames"].as_u64().unwrap_or(0);
        if let Some((name, level, text, f)) = self.streams.share_load(late, now) {
            *self.streams.version.lock_ok() += 1;
            self.events.emit(name, level, &text, f);
        }
        self.streams.learn_labels(&self.sw);
    }
}

impl Streams {
    /// The load shared out for this second (`late`: the program's late frames so far): each
    /// input's own recording told its level; a step's event.
    fn share_load(&self, late: u64, now: Instant) -> Option<problems::Ev> {
        let set = self.settings.lock_ok().clone();
        let all: Vec<Seen> = self
            .statuses()
            .into_iter()
            .filter(|(_, iso, _)| iso.is_none())
            .map(|(d, ..)| Seen {
                id: d.id,
                skipped: d.skipped_pictures,
                // (A stream waits for its connection, which this doesn't help; one stopped or
                // paused waits for nothing.)
                disk_ms: if !super::rules::is_stream_target(&d.target)
                    && !d.paused
                    && matches!(d.state, idn_ffmpeg::gateway::State::Live)
                {
                    d.lag_ms
                } else {
                    0
                },
            })
            .collect();
        let ids = self.iso_ids();
        let mut g = self.give_way.lock_ok();
        // (Looked at always: the counters are the last second's when one begins.)
        let trouble = g.trouble(late, &all);
        let why = g.why;
        g.note_none(now);
        let (event, why, text) = if ids.is_empty() {
            // (Nothing to say: the last one was stopped.)
            g.end();
            return None;
        } else if !set.iso_gives_way {
            if !g.end() {
                return None;
            }
            ("iso_restored", "setting", "they no longer give way")
        } else {
            let (after, back) = (set.iso_gives_way_after_s, set.iso_back_after_s);
            let (after, back) = (seconds(after), seconds(back));
            // (Told each time: one begun since takes the level too.)
            let was = g.level;
            let step = g.step(trouble, after, back, now);
            self.set_iso_level(g.level);
            match step? {
                to if to as u8 > was as u8 => ("iso_reduced", g.why, text_of(g.why)),
                _ => ("iso_restored", why, "the program is well"),
            }
        };
        let level = g.level;
        drop(g);
        self.set_iso_level(level);
        let takes = match level {
            TapLevel::Full => "every picture again",
            TapLevel::Half => "every second picture",
            TapLevel::Paused => "no pictures, only sound",
        };
        let mut f = json!({"level": level.name(), "why": why, "ids": ids});
        if level == TapLevel::Full {
            f["over"] = json!(true);
        }
        Some((
            event,
            if event == "iso_reduced" {
                "warning"
            } else {
                "ok"
            },
            format!("the inputs' own recordings take {takes}: {text}"),
            f,
        ))
    }

    /// The inputs' own recordings' ids.
    fn iso_ids(&self) -> Vec<u64> {
        let isos = self.isos.lock_ok();
        let own = isos.iter().filter(|(_, i)| i.input.is_some());
        own.map(|(id, _)| *id).collect()
    }

    fn set_iso_level(&self, level: TapLevel) {
        for i in self.isos.lock_ok().values() {
            if let IsoTaps::Input { tap } = &i.tap {
                tap.set_level(level);
            }
        }
    }

    /// The labels of the inputs recorded on their own, as they are now: said of a recording
    /// when it fails, also once its input is gone.
    fn learn_labels(&self, sw: &Switcher) {
        let inputs: Vec<(u64, u32)> = {
            let isos = self.isos.lock_ok();
            let own = isos.iter().filter_map(|(id, i)| Some((*id, i.input?)));
            own.collect()
        };
        for (id, input) in inputs {
            // (Asked of the engine with nothing locked.)
            if let Some(label) = sw.label_of(input)
                && let Some(i) = self.isos.lock_ok().get_mut(&id)
            {
                i.label = label;
            }
        }
    }

    /// Of an input's own recording `id`: its input, that one's label, and the pictures it
    /// left out before its encoder.
    pub(super) fn iso_of(&self, id: u64) -> Option<(u32, String, u64)> {
        if let Some(i) = self.isos.lock_ok().get(&id) {
            return Some((i.input?, i.label.clone(), i.tap.skipped()));
        }
        let stopped = self.stopped.lock_ok();
        let s = stopped.iter().find(|s| s.dest == id)?;
        Some((s.input?, s.label.clone(), s.skipped))
    }

    /// What feeds the input's own recording `id` now; `None`: not one.
    pub(super) fn iso_feed(&self, id: u64) -> Option<IsoFeed> {
        let own = self.isos.lock_ok().get(&id).and_then(|i| match &i.tap {
            IsoTaps::Input { tap } => {
                let waits = tap.waits_for_picture();
                Some((tap.ended(), waits.is_some_and(|w| w >= NO_PICTURE)))
            }
            _ => None,
        });
        // (Stopped, its file being finished: nothing feeds it, as it should be.)
        let (ended, no_picture) = match own {
            Some(o) => o,
            None => self.iso_of(id).map(|_| (false, false))?,
        };
        Some(IsoFeed {
            ended,
            no_picture,
            takes_none: self.give_way.lock_ok().takes_none(Instant::now()),
        })
    }

    /// The level of the inputs' own recordings while they give way.
    pub(super) fn iso_reduced(&self) -> Option<&'static str> {
        self.give_way.lock_ok().reduced()
    }

    /// The problem while they do.
    pub(super) fn iso_reduced_problem(&self) -> Option<Value> {
        let (level, why) = {
            let g = self.give_way.lock_ok();
            (g.reduced()?, g.why)
        };
        let ids = self.iso_ids();
        let takes = match level {
            "half" => "every second picture",
            _ => "no pictures, only sound",
        };
        let text = format!(
            "the inputs' own recordings take {takes}, to spare the program: {}",
            text_of(why)
        );
        let f = json!({"level": level, "why": why, "ids": ids});
        (!ids.is_empty()).then(|| idn_web::problems::problem("iso_reduced", "warning", &text, f))
    }
}

/// A setting's seconds (checked when it was set).
fn seconds(s: f64) -> Duration {
    Duration::try_from_secs_f64(s).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    /// The levels after each second of `looks` (a trouble or not), from `t0` on.
    fn levels(g: &mut GiveWay, t0: Instant, looks: &[bool]) -> Vec<&'static str> {
        let look = |(k, bad): (usize, &bool)| {
            let why = bad.then_some("pictures_skipped");
            g.step(why, S * 2, S * 20, t0 + S * k as u32);
            g.level.name()
        };
        looks.iter().enumerate().map(look).collect()
    }

    #[test]
    fn a_trouble_that_lasts_takes_a_step_at_a_time() {
        let t0 = Instant::now();
        let mut g = GiveWay::default();
        let got = levels(&mut g, t0, &[true; 7]);
        let want = ["full", "full", "half", "half", "paused", "paused", "paused"];
        assert_eq!(got, want);
        // Back as slowly as said: a step for each 20 s without one.
        let got = levels(&mut g, t0 + S * 7, &[false; 42]);
        assert_eq!((got[19], got[20]), ("paused", "half"));
        assert_eq!((got[39], got[40]), ("half", "full"));
        assert!(!g.end());
    }

    #[test]
    fn a_moments_trouble_is_none_and_one_that_flickers_is() {
        let t0 = Instant::now();
        let mut g = GiveWay::default();
        let got = levels(&mut g, t0, &[true, false, false, false, true, false, false]);
        assert_eq!(got, ["full"; 7]);
        let mut g = GiveWay::default();
        let got = levels(&mut g, t0, &[true, false, true]);
        assert_eq!(got, ["full", "full", "half"]);
        // A trouble on the way back starts that wait again.
        let mut looks = [false; 40];
        looks[10] = true;
        let got = levels(&mut g, t0 + S * 3, &looks);
        assert_eq!((got[30], got[31]), ("half", "full"));
        assert_eq!(g.reduced(), None);
    }

    /// Without pictures at the lowest level alone, and for a moment after it, whichever way
    /// it was left.
    #[test]
    fn no_pictures_are_taken_at_the_lowest_level_alone() {
        let t0 = Instant::now();
        let mut g = GiveWay::default();
        levels(&mut g, t0, &[true; 3]);
        assert_eq!((g.level.name(), g.takes_none(t0 + S * 3)), ("half", false));
        levels(&mut g, t0 + S * 3, &[true; 2]);
        assert_eq!((g.level.name(), g.takes_none(t0 + S * 5)), ("paused", true));
        g.note_none(t0 + S * 60);
        assert!(g.end());
        assert!(g.takes_none(t0 + S * 62));
        assert!(!g.takes_none(t0 + S * 65));
    }

    #[test]
    fn the_programs_own_trouble_is_what_counts() {
        let d = |id, skipped, disk_ms| Seen {
            id,
            skipped,
            disk_ms,
        };
        let mut g = GiveWay::default();
        // (What was there at the first look is no news, nor is one just added.)
        assert_eq!(g.trouble(500, &[d(1, 40, 0)]), None);
        assert_eq!(g.trouble(501, &[d(1, 40, 0), d(2, 9, 0)]), None);
        assert_eq!(g.trouble(504, &[d(1, 41, 0)]), Some("late_frames"));
        assert_eq!(g.trouble(504, &[d(1, 42, 0)]), Some("pictures_skipped"));
        assert_eq!(g.trouble(504, &[d(1, 42, 1500)]), Some("disk_behind"));
        assert_eq!(g.trouble(504, &[d(1, 42, 200)]), None);
    }

    #[test]
    fn an_iso_that_gives_way_has_a_smaller_buffer() {
        assert_eq!(iso_buffer_mb(256), 64);
        assert_eq!(iso_buffer_mb(40), 16);
        assert_eq!(iso_buffer_mb(8), 8);
    }
}
