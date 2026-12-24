//! Whether a machine's version works with this Site Manager (sidecar §SC.3.5): `ok`,
//! `too_old`, `too_new` or `unknown`, from the version in its hello. The status is
//! shown, never acted on: a machine of any version stays linked, because its update
//! arrives over that same link (`idn.update`, idn-site-manager.md §SM.9) and refusing it would leave no way
//! to fix it but a visit. The application sees the status on the machine's record, on
//! its `online` event and, when it changes, as a `compat_changed` event, and decides what
//! to do.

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
pub(crate) const RANGE: compat::Range = compat::Range {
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
    status_change_since(&RANGE, was, now)
}

/// [`status_change`], the version it had before judged by `before`, the range it was told
/// by: this Site Manager's own, or the one it had before it was updated.
fn status_change_since(before: &compat::Range, was: &str, now: &str) -> Option<(Status, Status)> {
    let (from, to) = (before.status(was), status(now));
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

    /// After a machine's hello was taken (`m` its record with the version just given, `was`
    /// the version it had before): a status that changed ([`status_change`]) is logged and,
    /// as a sidecar, journalled as a `compat_changed` event with the status before and
    /// after; never at a link whose status is the same. (In a full Site Manager site
    /// monitoring tells it, for the machines on the LAN too.)
    pub(super) fn version_linked(&self, m: &Machine, was: &str) {
        let Some((from, to)) = status_change(was, &m.version) else {
            return;
        };
        self.log(&format!(
            "site manager: {} ({}): version {}{}",
            m.name,
            if m.version.is_empty() {
                "none given"
            } else {
                m.version.as_str()
            },
            to.as_str(),
            reason(to, &m.version)
                .map(|r| format!(": {r}"))
                .unwrap_or_default()
        ));
        if self.sidecar().is_some() {
            let who = Versioned {
                fingerprint: &m.fingerprint,
                topic: Some(&m.topic),
                name: &m.name,
                tags: &m.tags,
                was,
                version: &m.version,
            };
            self.journal(who.compat_changed(from, to));
        }
    }

    /// At a sidecar's start, before any machine links: its machines whose status is another
    /// because this Site Manager was updated (it works with other versions than when it last
    /// ran) are told, each by one `compat_changed`. (Only a machine's own update was told:
    /// the application kept a warning that was over, or never had one.) In a full Site
    /// Manager site monitoring does it.
    pub(super) fn compat_at_start(&self) {
        let journal = &self.0.journal;
        if let Some(before) = journal.range_before(&RANGE) {
            let machines = match self.machines() {
                Ok(m) => m,
                Err(e) => {
                    // (Told at the next start: the range stays as it was.)
                    self.log(&format!(
                        "site manager: the machines' compatibility not looked at: {e}"
                    ));
                    return;
                }
            };
            for m in machines.iter().filter(|m| !m.revoked && !m.left) {
                let who = Versioned {
                    fingerprint: &m.fingerprint,
                    topic: Some(&m.topic),
                    name: &m.name,
                    tags: &m.tags,
                    was: &m.version,
                    version: &m.version,
                };
                if let Some(ev) = who.event(&before) {
                    self.log(&format!(
                        "site manager: {}",
                        ev["text"].as_str().unwrap_or("")
                    ));
                    self.journal(ev);
                }
            }
        }
        journal.range_seen(&RANGE);
    }
}

/// A machine whose version was looked at: what its `compat_changed` event says of it.
pub(crate) struct Versioned<'a> {
    pub fingerprint: &'a str,
    /// Its level as an MQTT topic.
    pub topic: Option<&'a str>,
    pub name: &'a str,
    pub tags: &'a BTreeMap<String, String>,
    /// The version it had before ("": none yet), and has now.
    pub was: &'a str,
    pub version: &'a str,
}

impl Versioned<'_> {
    /// Its `compat_changed` event when its status changed, the one before by the range
    /// `before`.
    pub(crate) fn event(&self, before: &compat::Range) -> Option<serde_json::Value> {
        let (from, to) = status_change_since(before, self.was, self.version)?;
        Some(self.compat_changed(from, to))
    }

    fn compat_changed(&self, from: Status, to: Status) -> serde_json::Value {
        let who = if self.name.is_empty() {
            self.fingerprint
        } else {
            self.name
        };
        let level = if to == Status::Ok { "info" } else { "warning" };
        serde_json::json!({
            "event": "compat_changed",
            "fingerprint": self.fingerprint,
            "machine": self.topic,
            "name": self.name,
            "tags": self.tags,
            "from": from.as_str(),
            "to": to.as_str(),
            "version": (!self.version.is_empty()).then_some(self.version),
            "previous_version": (!self.was.is_empty()).then_some(self.was),
            "engine": ENGINE,
            "min": min_text(),
            "max": max_text(),
            "reason": reason(to, self.version),
            "level": level,
            "text": format!(
                "{who}: version compatibility {} (was {})",
                to.as_str(),
                from.as_str()
            ),
        })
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
        assert_eq!(changes[1]["engine"], ENGINE);
        assert!(changes[1]["min"].is_string() && changes[1]["max"].is_string());
        sm.shutdown().await;
    }

    /// The Site Manager updated while its machines stay as they are: each whose status is
    /// another by the new range is told once; one gone from the site isn't, nor anything at
    /// a first start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_site_managers_own_update_is_told() {
        let d = idn_common::testing::TempDir::new("idn-sm-compat-own-update");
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
        let machine = |id: &str, version: &str, revoked: bool| Machine {
            fingerprint: id.repeat(32),
            name: id.into(),
            topic: id.into(),
            tags: Default::default(),
            enrolled_ms: 1,
            last_seen_ms: 1,
            version: version.into(),
            carrier: String::new(),
            revoked,
            left: false,
            online: None,
        };
        let all = [
            machine("a1", ENGINE, false),
            machine("a2", "0.3.5", false),
            machine("a3", "0.5.0", false),
            machine("a4", ENGINE, true),
            machine("a5", "", false),
        ];
        sm.0.store
            .write(|w| {
                for m in &all {
                    let b = serde_json::to_vec(m).map_err(idn_common::err::other)?;
                    w.insert(MACHINES, m.fingerprint.as_str(), b.as_slice())?;
                }
                Ok(())
            })
            .unwrap();
        let from = sm.journal_last().unwrap();
        let told = || -> Vec<serde_json::Value> {
            sm.journal_after(from, 100)
                .unwrap()
                .into_iter()
                .filter(|e| e["event"] == "compat_changed")
                .collect()
        };
        // Its start remembered its range: the same one now.
        sm.compat_at_start();
        assert!(told().is_empty());
        // As one of the series before would have left it.
        sm.0.journal.range_seen(&compat::Range {
            min: (0, 3, 0),
            newest_series: (0, 3),
        });
        sm.compat_at_start();
        sm.compat_at_start();
        let changes = told();
        assert_eq!(changes.len(), 2, "{changes:?}");
        let of = |name: &str| changes.iter().find(|e| e["name"] == name).unwrap();
        assert_eq!(
            (&of("a1")["from"], &of("a1")["to"]),
            (&"too_new".into(), &"ok".into())
        );
        assert_eq!(of("a1")["previous_version"], ENGINE);
        assert_eq!(of("a1")["version"], ENGINE);
        assert_eq!(
            (&of("a2")["from"], &of("a2")["to"]),
            (&"ok".into(), &"too_old".into())
        );
        assert_eq!(of("a2")["level"], "warning");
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
