//! A copy's settings but its storage location ([`Rules`]): its folder there, when it runs,
//! what it keeps. (How fast it goes is the location's.)
//! Their defaults and ranges are here alone: a program's API ([`Rules::change`]), its kept
//! settings ([`Rules::kept`]) and a plan sent to a machine ([`crate::Plan::from_json`]) are
//! all read with them.

use serde_json::{Value, json};

/// The share of a copy's files (percent) that may be gone here at once before a run is
/// held back, unless the plan says another ([`Rules::hold_back_percent`]).
pub const HOLD_BACK_PERCENT: u32 = 50;
/// The most days what was deleted or replaced here is kept.
pub const KEEP_DAYS_MOST: u32 = 3650;

/// The most hours a half-sent file is left alone ([`Rules::leftover_hours`]).
pub const LEFTOVER_HOURS_MOST: u32 = 8760;

/// Its folder in the location, when a copy runs, and what it keeps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rules {
    /// The folder in the location everything goes under ("" its top): a plain path
    /// there, with no `..` and no `:`. `IDN` by default.
    pub folder: String,
    /// Local hours it may run: from (0–23, 1 by default) to (0–23, not included, 5 by
    /// default); the same: all day.
    pub from_hour: u8,
    pub to_hour: u8,
    /// Days what was deleted or replaced here is kept in the location's `removed` (1 to
    /// [`KEEP_DAYS_MOST`], 30 by default).
    pub keep_days: u32,
    /// See [`crate::Plan::hold_back_percent`] (0 to 100, [`HOLD_BACK_PERCENT`] by default).
    pub hold_back_percent: u32,
    /// Hours a half-sent file of any machine's in the location is left alone after the last
    /// of it came, as another machine's copy may still be sending it; then it is taken for
    /// one a run cut short left, and removed (each copy's next run removes its own at once;
    /// where rclone does the work, the Site Manager alone clears the others') (1 to [`LEFTOVER_HOURS_MOST`], 24
    /// by default).
    pub leftover_hours: u32,
}

impl Default for Rules {
    fn default() -> Self {
        Rules {
            folder: "IDN".into(),
            from_hour: 1,
            to_hour: 5,
            keep_days: 30,
            hold_back_percent: HOLD_BACK_PERCENT,
            leftover_hours: 24,
        }
    }
}

/// The fields of [`Rules`], as they are named in JSON.
const FIELDS: [&str; 6] = [
    "folder",
    "from_hour",
    "to_hour",
    "keep_days",
    "hold_back_percent",
    "leftover_hours",
];

/// Field `k` of `v`: a whole number `from` to `to`, `None` when it isn't given (or
/// `null`); anything else is refused, saying the range.
pub fn number(v: &Value, k: &str, from: u32, to: u32) -> Result<Option<u32>, String> {
    if v[k].is_null() {
        return Ok(None);
    }
    v[k].as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| (from..=to).contains(n))
        .map(Some)
        .ok_or_else(|| format!("{k}: {from} to {to}"))
}

impl Rules {
    /// The fields `v` gives changed (one not given, or `null`, stays), each checked; an
    /// error changes nothing.
    pub fn change(&mut self, v: &Value) -> Result<(), String> {
        let mut r = self.clone();
        if !v["folder"].is_null() {
            const PLAIN: &str = "folder: a plain folder name in the location";
            let f = v["folder"].as_str().ok_or(PLAIN)?;
            let f = f.trim().trim_matches('/');
            if f.contains("..") || f.contains(':') {
                return Err(PLAIN.into());
            }
            r.folder = f.to_owned();
        }
        for (k, h) in [("from_hour", &mut r.from_hour), ("to_hour", &mut r.to_hour)] {
            if let Some(n) = number(v, k, 0, 23)? {
                *h = n as u8;
            }
        }
        if let Some(n) = number(v, "keep_days", 1, KEEP_DAYS_MOST)? {
            r.keep_days = n;
        }
        if let Some(n) = number(v, "hold_back_percent", 0, 100)? {
            r.hold_back_percent = n;
        }
        if let Some(n) = number(v, "leftover_hours", 1, LEFTOVER_HOURS_MOST)? {
            r.leftover_hours = n;
        }
        *self = r;
        Ok(())
    }

    /// As kept in a file ([`Rules::put`]): a field missing there, or one out of its range,
    /// is the default.
    pub fn kept(v: &Value) -> Rules {
        let mut r = Rules::default();
        for k in FIELDS {
            let _ = r.change(&json!({ k: v[k] }));
        }
        r
    }

    /// Its fields put into the object `v`.
    pub fn put(&self, v: &mut Value) {
        v["folder"] = json!(self.folder);
        v["from_hour"] = json!(self.from_hour);
        v["to_hour"] = json!(self.to_hour);
        v["keep_days"] = json!(self.keep_days);
        v["hold_back_percent"] = json!(self.hold_back_percent);
        v["leftover_hours"] = json!(self.leftover_hours);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_setting_has_one_range() {
        let mut r = Rules::default();
        r.change(
            &json!({"folder": " /Church/ ", "from_hour": 22, "to_hour": 0,
            "keep_days": 3650, "hold_back_percent": 0, "leftover_hours": 48}),
        )
        .unwrap();
        assert_eq!(
            r,
            Rules {
                folder: "Church".into(),
                from_hour: 22,
                to_hour: 0,
                keep_days: 3650,
                hold_back_percent: 0,
                leftover_hours: 48,
            }
        );
        let before = r.clone();
        for (bad, says) in [
            (json!({"from_hour": 24}), "from_hour: 0 to 23"),
            (json!({"to_hour": "five"}), "to_hour: 0 to 23"),
            (json!({"keep_days": 0}), "keep_days: 1 to 3650"),
            (json!({"keep_days": 3651}), "keep_days: 1 to 3650"),
            (json!({"keep_days": -1}), "keep_days: 1 to 3650"),
            (json!({"keep_days": 4294967297u64}), "keep_days: 1 to 3650"),
            (
                json!({"hold_back_percent": 101}),
                "hold_back_percent: 0 to 100",
            ),
            (json!({"leftover_hours": 0}), "leftover_hours: 1 to 8760"),
            (json!({"folder": "a/../b"}), "folder:"),
            (json!({"folder": "C:"}), "folder:"),
        ] {
            // (A good field beside a bad one isn't taken either.)
            let mut v = bad.clone();
            if v["to_hour"].is_null() {
                v["to_hour"] = json!(7);
            }
            let e = r.change(&v).unwrap_err();
            assert!(e.starts_with(says), "{bad}: {e}");
            assert_eq!(r, before, "{bad}");
        }
        // Nothing given, nothing changed.
        r.change(&json!({"keep_days": null})).unwrap();
        assert_eq!(r, before);
    }

    #[test]
    fn kept_settings_are_read_back_and_a_bad_one_is_the_default() {
        let r = Rules {
            folder: String::new(),
            from_hour: 3,
            keep_days: 7,
            ..Default::default()
        };
        let mut v = json!({"on": true});
        r.put(&mut v);
        assert_eq!(Rules::kept(&v), r);
        assert_eq!(Rules::kept(&json!({})), Rules::default());
        v["keep_days"] = json!(9999);
        assert_eq!(Rules::kept(&v), Rules { keep_days: 30, ..r });
    }
}
