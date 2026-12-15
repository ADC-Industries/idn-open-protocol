//! Whether a machine's version works with this Site Manager (sidecar §SC.3.5): `ok`,
//! `too_old`, `too_new` or `unknown`, from the version in its hello. The status is
//! shown, never acted on: a machine of any version stays linked, because its update
//! arrives over that same link (`idn.update`, idn-site-manager.md §SM.9) and refusing it would leave no way
//! to fix it but a visit. The application sees the status on the machine's record, on
//! its `online` event and as a `version` event, and decides what to do.

use super::*;
use idn_common::compat::{self, Status};

/// The oldest machine version this Site Manager works with. A series (major.minor)
/// keeps its link and its items' formats across patch releases; nothing older than
/// this has been kept working (nothing was deployed before it).
pub(crate) const MIN_MACHINE: compat::Version = (0, 4, 0);
/// The newest series this Site Manager knows: a machine of a later one may send what
/// this one reads wrongly. Raised with the engine's own minor version (a test fails
/// until it is).
pub(crate) const NEWEST_SERIES: (u64, u64) = (0, 4);
/// This Site Manager's own version (the application's engine, as a sidecar).
pub(crate) const ENGINE: &str = env!("CARGO_PKG_VERSION");

/// The rule's range, from the two above (`idn_common::compat`).
const RANGE: compat::Range = compat::Range {
    min: MIN_MACHINE,
    newest_series: NEWEST_SERIES,
};

/// A machine's status by `RANGE`.
pub(crate) fn status(machine: &str) -> Status {
    RANGE.status(machine)
}

fn min_text() -> String {
    RANGE.min_text()
}

fn max_text() -> String {
    RANGE.max_text()
}

/// What to show a person for a status other than `ok`.
fn reason(st: Status, machine: &str) -> Option<String> {
    match st {
        Status::Ok => None,
        Status::TooOld => Some(format!(
            "the machine runs {machine}, older than {}, the oldest this Site Manager \
             ({ENGINE}) works with: update the machine",
            min_text()
        )),
        Status::TooNew => Some(format!(
            "the machine runs {machine}, newer than this Site Manager ({ENGINE}) knows \
             ({} at most): update the Site Manager",
            max_text()
        )),
        Status::Unknown => Some(
            "the machine didn't give its version as major.minor.patch: it can't be checked".into(),
        ),
    }
}

/// A machine's compatibility as the API shows it: `status`, the machine's version
/// (`machine`, null if it never said one), this Site Manager's (`engine`), the range it
/// works with (`min`, `max`) and, unless `ok`, a `reason` to show.
pub(crate) fn compat_json(machine: &str) -> serde_json::Value {
    let st = status(machine);
    serde_json::json!({
        "status": st.as_str(),
        "machine": (!machine.is_empty()).then_some(machine),
        "engine": ENGINE,
        "min": min_text(),
        "max": max_text(),
        "reason": reason(st, machine),
    })
}

impl SiteManager {
    /// The machine versions this Site Manager works with, for the stream's hello:
    /// `engine`, `min`, `max`.
    pub fn compat_range(&self) -> serde_json::Value {
        serde_json::json!({ "engine": ENGINE, "min": min_text(), "max": max_text() })
    }

    /// After a machine's hello was taken (`m` its record with the version just
    /// given, `was` the version it had before): a status other than `ok`, or one that
    /// changed, logged and, as a sidecar, journalled as a `version` event. The first
    /// link after joining (`was` empty) is a change only if not `ok`.
    pub(super) fn version_linked(&self, m: &Machine, was: &str) {
        let now = status(&m.version);
        let before = (!was.is_empty()).then(|| status(was));
        if now == Status::Ok && before.is_none_or(|b| b == Status::Ok) {
            return;
        }
        let compat = compat_json(&m.version);
        // Logged once per change, not at every reconnect of a machine left as it is.
        if before != Some(now) || was != m.version {
            idn_open_protocol::log::log(&format!(
                "site manager: {} ({}): version {}{}",
                m.name,
                if m.version.is_empty() {
                    "none given"
                } else {
                    m.version.as_str()
                },
                now.as_str(),
                compat["reason"]
                    .as_str()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            ));
        }
        if self.sidecar().is_none() {
            return;
        }
        let mut ev = serde_json::json!({
            "event": "version",
            "fingerprint": m.fingerprint,
            "machine": m.topic,
            "name": m.name,
            "tags": m.tags,
            "version": compat["machine"],
            "status": compat["status"],
            "engine": compat["engine"],
            "min": compat["min"],
            "max": compat["max"],
            "reason": compat["reason"],
        });
        if let Some(b) = before {
            ev["previous"] = serde_json::json!({ "version": was, "status": b.as_str() });
        }
        self.journal(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule_with_this_range() {
        assert_eq!(status("0.3.12"), Status::TooOld);
        assert_eq!(status(ENGINE), Status::Ok);
        assert_eq!(status("0.5.0"), Status::TooNew);
        assert_eq!(status(""), Status::Unknown);
    }

    #[test]
    fn the_engine_is_inside_its_own_range() {
        // Bumping the engine's minor fails here until NEWEST_SERIES (and, if the link
        // changed, MIN_MACHINE) is looked at again.
        let e = compat::parse(ENGINE).expect("the engine's own version");
        assert!(e >= MIN_MACHINE, "MIN_MACHINE is newer than the engine");
        assert_eq!(
            (e.0, e.1),
            NEWEST_SERIES,
            "NEWEST_SERIES isn't the engine's series"
        );
    }

    #[test]
    fn the_api_shape() {
        let v = compat_json("0.3.5");
        assert_eq!(v["status"], "too_old");
        assert_eq!(v["machine"], "0.3.5");
        assert_eq!(v["engine"], ENGINE);
        assert_eq!(v["min"], "0.4.0");
        assert_eq!(v["max"], "0.4.x");
        assert!(v["reason"].as_str().unwrap().contains("update the machine"));
        let v = compat_json(ENGINE);
        assert_eq!(v["status"], "ok");
        assert!(v["reason"].is_null());
        let v = compat_json("");
        assert_eq!(v["status"], "unknown");
        assert!(v["machine"].is_null());
    }
}
