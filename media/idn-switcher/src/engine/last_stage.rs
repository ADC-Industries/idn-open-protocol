//! The last stage of the switcher's outputs with sound (the program, the mixes, the preview
//! and the monitor): nothing leaves above the ceiling (`idn_sound::last`). As a mixing desk's `last_stage`, with the same values.

use super::*;
use serde::{Deserialize, Serialize};

/// The last stage of every output with sound: neither a sample nor the sound between two
/// samples leaves above the ceiling. Both sides are turned down together.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastStage {
    pub on: bool,
    /// The highest level that leaves, dBFS (−24 to 0).
    pub ceiling: f32,
    /// How far it looks ahead, ms (0 to 10): the sound leaves later by that much, with the
    /// numbers and stamps it has anyway, and the gain is down before a peak arrives. 0: no
    /// delay, and a peak over the ceiling is bent.
    pub look_ahead_ms: f32,
    /// How fast the gain comes back after a peak, ms (10 to 2000).
    pub release: f32,
}

impl Default for LastStage {
    fn default() -> Self {
        LastStage {
            on: true,
            ceiling: -1.0,
            look_ahead_ms: 1.0,
            release: 120.0,
        }
    }
}

impl LastStage {
    /// The values, or why one of them is refused, with its range.
    pub(super) fn checked(self) -> Result<LastStage, String> {
        let of = |name: &str, v: f32, lo: f32, hi: f32, unit: &str| {
            if (lo..=hi).contains(&v) {
                Ok(())
            } else {
                Err(format!("{name}: {lo} to {hi}{unit}"))
            }
        };
        of("ceiling", self.ceiling, -24.0, 0.0, " dBFS")?;
        of("look_ahead_ms", self.look_ahead_ms, 0.0, 10.0, " ms")?;
        of("release", self.release, 10.0, 2000.0, " ms")?;
        Ok(self)
    }

    /// As the sound engine's stage takes them.
    pub(super) fn settings(self) -> idn_sound::last::LastSettings {
        idn_sound::last::LastSettings {
            ceiling_db: self.ceiling,
            look_ahead_ns: (f64::from(self.look_ahead_ms) * 1e6).round() as i64,
            release_ms: self.release,
            bits: None,
        }
    }
}

impl Switcher {
    /// The last stage of the outputs with sound: on or off, its ceiling, look-ahead and
    /// release; a value outside its range is refused, and nothing changes. A change is taken
    /// while the sound goes on: no sample is left out or given twice.
    pub fn last_stage(&self, last: LastStage) -> Result<(), String> {
        self.change_last_stage(|l| *l = last)
    }

    /// The last stage as set.
    pub(crate) fn last_stage_set(&self) -> LastStage {
        self.shared.state.lock_ok().last_stage
    }

    /// Changes some of the last stage's values, the others staying as they are.
    pub(crate) fn change_last_stage(
        &self,
        change: impl FnOnce(&mut LastStage),
    ) -> Result<(), String> {
        self.edit(|s| {
            let mut last = s.last_stage;
            change(&mut last);
            s.last_stage = last.checked()?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_out_of_range_is_refused_with_the_range() {
        let d = LastStage::default();
        assert_eq!(d.checked(), Ok(d));
        for (bad, why) in [
            (LastStage { ceiling: 0.5, ..d }, "ceiling: -24 to 0 dBFS"),
            (
                LastStage {
                    ceiling: -25.0,
                    ..d
                },
                "ceiling: -24 to 0 dBFS",
            ),
            (
                LastStage {
                    look_ahead_ms: f32::NAN,
                    ..d
                },
                "look_ahead_ms: 0 to 10 ms",
            ),
            (LastStage { release: 9.0, ..d }, "release: 10 to 2000 ms"),
        ] {
            assert_eq!(bad.checked(), Err(why.to_owned()));
        }
        assert_eq!(d.settings().look_ahead_ns, 1_000_000);
    }
}
