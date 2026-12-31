//! A change of the settings while others wait for a later sample: it begins at its own, and
//! they still at theirs.
//!
//! Every change is made on what is said of the settings, which has those that wait in it
//! already. Put in force whole it would bring them on early, whatever it was itself (a
//! channel placed by its route, a plugin's state stored). So only what it changes is put on
//! the settings as they are at its sample, and on each of those that come after.

use super::late_settings::merged_by;
use super::*;
use crate::desk::{Later, Timeline};

/// The settings from the change's own sample `at` on (`None`: from now), and the changes for
/// later samples with it in them, the last of them `s` itself.
type Carried = (Arc<Settings>, Vec<Later>);

/// The change from `before` (what was said of the settings) to `s`, put in at `at` among
/// what waits on `timeline`. `None`: nothing waits for a later sample, so `s` is what is in
/// force from `at` on.
///
/// A value it doesn't change stays as it was at every sample: also one it was asked to set to
/// what is said already, which then comes at the sample it waits for.
pub(super) fn carried(
    at: Option<i64>,
    before: &Settings,
    s: &Arc<Settings>,
    timeline: &Timeline,
) -> Result<Option<Carried>, String> {
    let waiting = &timeline.waiting;
    let earlier = at.map_or(0, |n| waiting.partition_point(|w| w.at <= n));
    let base = match earlier.checked_sub(1) {
        Some(k) => Some(&waiting[k].s),
        None => timeline.now.as_ref(),
    };
    let (Some(base), Some((_, later))) = (base, waiting[earlier..].split_last()) else {
        return Ok(None);
    };
    let (was, is) = (value(before)?, value(s)?);
    let onto = |to: &Settings| onto(&was, &is, to);
    let first = onto(base)?;
    let mut after = Vec::with_capacity(later.len() + 1);
    for w in later {
        after.push(Later {
            s: onto(&w.s)?,
            ..w.clone()
        });
    }
    if let Some(w) = waiting.last() {
        after.push(Later {
            s: s.clone(),
            ..w.clone()
        });
    }
    Ok(Some((first, after)))
}

/// `s` as a value, for [`onto`].
fn value(s: &Settings) -> Result<Value, String> {
    serde_json::to_value(s).map_err(|e| e.to_string())
}

/// What changed from `was` to `is`, put on the settings `to`.
fn onto(was: &Value, is: &Value, to: &Settings) -> Result<Arc<Settings>, String> {
    let now = value(to)?;
    let all = merged_by(Some(was), Some(is), Some(&now), "", &mut |_, _| true);
    let all: Settings = serde_json::from_value(all.unwrap_or(now)).map_err(|e| e.to_string())?;
    Ok(Arc::new(
        all.normalised(to.channels.len(), to.outputs.len()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(s: &Settings, f: impl Fn(&mut Settings)) -> Arc<Settings> {
        let mut s = s.clone();
        f(&mut s);
        Arc::new(s.normalised(4, crate::desk::OUTPUTS))
    }

    /// Two changes wait. One made at once, one between them, one at the sample of the first
    /// and one after both: each is in all that comes from its sample on, the two that wait
    /// keep theirs, and nothing of them is in what comes before.
    #[test]
    fn a_change_is_in_what_comes_after_it_and_nothing_else_moves() {
        let now = with(&Settings::new(4), |_| {});
        let one = with(&now, |s| s.channels[0].fader = -9.0);
        let two = with(&one, |s| s.channels[1].mute = true);
        let later = |at, s: &Arc<Settings>, over| Later {
            at,
            s: s.clone(),
            over,
        };
        let timeline = Timeline {
            now: Some(now.clone()),
            waiting: vec![later(100, &one, None), later(200, &two, Some(3.0))],
        };
        // (A channel shown, as its route does it, is parked again by hand.)
        let new = |s: &mut Settings| {
            s.channels[2].shown = Some(false);
            s.channels[0].pan = 0.5;
        };
        let s = with(&two, new);
        let of = |at| carried(at, &two, &s, &timeline).expect("carried");

        let (first, after) = of(None).expect("two wait");
        assert_eq!(*first, *with(&now, new));
        assert_eq!(after.iter().map(|l| l.at).collect::<Vec<_>>(), [100, 200]);
        assert_eq!(*after[0].s, *with(&one, new));
        assert!(Arc::ptr_eq(&after[1].s, &s));
        assert_eq!((after[0].over, after[1].over), (None, Some(3.0)));

        for at in [100, 150] {
            let (first, after) = of(Some(at)).expect("one waits");
            assert_eq!(*first, *with(&one, new), "at {at}");
            assert_eq!(after.len(), 1);
            assert!(after[0].at == 200 && Arc::ptr_eq(&after[0].s, &s));
        }
        assert!(of(Some(200)).is_none() && of(Some(300)).is_none());
        let alone = Timeline {
            now: Some(two.clone()),
            waiting: Vec::new(),
        };
        assert!(carried(None, &two, &s, &alone).expect("alone").is_none());
    }

    /// A value that waits, set anew at once: the newest wins, now and at the sample.
    #[test]
    fn a_value_set_anew_wins_over_the_one_that_waits() {
        let now = with(&Settings::new(4), |_| {});
        let one = with(&now, |s| s.channels[0].fader = -9.0);
        let two = with(&one, |s| s.main.fader = -2.0);
        let timeline = Timeline {
            now: Some(now.clone()),
            waiting: [(100, &one), (200, &two)]
                .map(|(at, s)| Later {
                    at,
                    s: s.clone(),
                    over: None,
                })
                .into(),
        };
        let s = with(&two, |s| s.channels[0].fader = -4.0);
        let (first, after) = carried(None, &two, &s, &timeline)
            .expect("carried")
            .expect("two wait");
        let faders = |s: &Settings| (s.channels[0].fader, s.main.fader);
        assert_eq!(faders(&first), (-4.0, 0.0));
        assert_eq!(faders(&after[0].s), (-4.0, 0.0));
        assert_eq!(faders(&after[1].s), (-4.0, -2.0));
    }
}
