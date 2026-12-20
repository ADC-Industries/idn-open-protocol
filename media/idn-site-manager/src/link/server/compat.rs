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

/// Whether a machine's status changed with its hello: `(from, to)` when it did, `was`
/// the version it had before (empty: none yet, shown as `unknown`) and `now` the one its
/// hello gave. A first version that is `ok` is no change worth telling: a machine just
/// joined, of a version this Site Manager works with.
pub(crate) fn status_change(was: &str, now: &str) -> Option<(Status, Status)> {
    let (from, to) = (status(was), status(now));
    if from == to || (was.is_empty() && to == Status::Ok) {
        return None;
    }
    Some((from, to))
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
    /// link after joining (`was` empty) is a change only if not `ok`. A status that
    /// changed ([`status_change`]) is journalled once more as a `compat_changed` event,
    /// with the status before and after: never at a link whose status is the same.
    pub(super) fn version_linked(&self, m: &Machine, was: &str) {
        if self.sidecar().is_some()
            && let Some((from, to)) = status_change(was, &m.version)
        {
            self.journal(compat_changed(m, was, from, to));
        }
        let now = status(&m.version);
        let before = (!was.is_empty()).then(|| status(was));
        if now == Status::Ok && before.is_none_or(|b| b == Status::Ok) {
            return;
        }
        let compat = compat_json(&m.version);
        // Logged once per change, not at every reconnect of a machine left as it is.
        if before != Some(now) || was != m.version {
            self.log(&format!(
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

/// The `compat_changed` event of machine `m` (its record with the version just given),
/// whose status went from `from` (at version `was`) to `to`.
fn compat_changed(m: &Machine, was: &str, from: Status, to: Status) -> serde_json::Value {
    let who = if m.name.is_empty() {
        m.fingerprint.as_str()
    } else {
        m.name.as_str()
    };
    let level = if to == Status::Ok { "info" } else { "warning" };
    serde_json::json!({
        "event": "compat_changed",
        "fingerprint": m.fingerprint,
        "machine": m.topic,
        "name": m.name,
        "tags": m.tags,
        "from": from.as_str(),
        "to": to.as_str(),
        "version": (!m.version.is_empty()).then_some(m.version.as_str()),
        "previous_version": (!was.is_empty()).then_some(was),
        "reason": reason(to, &m.version),
        "level": level,
        "text": format!(
            "{who}: version compatibility {} (was {})",
            to.as_str(),
            from.as_str()
        ),
    })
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
    fn a_status_change_is_told_once() {
        // The same status at the next link: nothing.
        assert_eq!(status_change(ENGINE, ENGINE), None);
        assert_eq!(status_change("0.3.1", "0.3.2"), None);
        assert_eq!(status_change("", ""), None);
        // A first version that works: nothing; one that doesn't: from `unknown`.
        assert_eq!(status_change("", ENGINE), None);
        assert_eq!(
            status_change("", "0.3.1"),
            Some((Status::Unknown, Status::TooOld))
        );
        // Updated into the range, or out of it.
        assert_eq!(
            status_change("0.3.1", ENGINE),
            Some((Status::TooOld, Status::Ok))
        );
        assert_eq!(
            status_change(ENGINE, "0.5.0"),
            Some((Status::Ok, Status::TooNew))
        );
        assert_eq!(
            status_change("not a version", ENGINE),
            Some((Status::Unknown, Status::Ok))
        );
    }

    /// As a sidecar, a change is journalled once with both statuses; a link with the
    /// same status adds no `compat_changed`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_status_change_is_journalled() {
        let d = idn_common::testing::TempDir::new("idn-sm-compat-changed");
        let sm = SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            endpoint: Some(SidecarOptions::default()),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .unwrap();
        let from = sm.journal_last().unwrap();
        let mut m = Machine {
            fingerprint: "cd".repeat(32),
            name: "old-one".into(),
            topic: "old-one".into(),
            tags: Default::default(),
            enrolled_ms: 1,
            last_seen_ms: 1,
            version: ENGINE.into(),
            carrier: String::new(),
            revoked: false,
            left: false,
            online: None,
        };
        // Updated from a version too old into the range.
        let me = sm.clone();
        let m2 = m.clone();
        tokio::task::spawn_blocking(move || me.version_linked(&m2, "0.3.1"))
            .await
            .unwrap();
        // Linked again as it is: no change.
        let (me, m2) = (sm.clone(), m.clone());
        tokio::task::spawn_blocking(move || me.version_linked(&m2, ENGINE))
            .await
            .unwrap();
        m.version = "0.5.0".into();
        let (me, m2) = (sm.clone(), m.clone());
        tokio::task::spawn_blocking(move || me.version_linked(&m2, ENGINE))
            .await
            .unwrap();
        let changes: Vec<serde_json::Value> = sm
            .journal_after(from, 100)
            .unwrap()
            .into_iter()
            .filter(|e| e["event"] == "compat_changed")
            .collect();
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(changes[0]["fingerprint"], m.fingerprint.as_str());
        assert_eq!(changes[0]["from"], "too_old");
        assert_eq!(changes[0]["to"], "ok");
        assert_eq!(changes[0]["previous_version"], "0.3.1");
        assert_eq!(changes[0]["level"], "info");
        assert_eq!(changes[1]["from"], "ok");
        assert_eq!(changes[1]["to"], "too_new");
        assert_eq!(changes[1]["version"], "0.5.0");
        assert_eq!(changes[1]["level"], "warning");
        sm.shutdown().await;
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
