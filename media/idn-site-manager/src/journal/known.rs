//! What the journal knows of the machines from what was told: the outages not over, the refusals,
//! the versions; and the alerts the machines pass on.

use super::*;

/// The events of a machine that the Site Manager tells itself: the machine's own word of
/// the same thing stays on the machine.
const TOLD_BY_THE_SITE: &[&str] = &[
    "join_denied",
    "join_code_expired",
    "join_code_burned",
    "join_code_wrong",
    "join_passphrase_wrong",
];

/// The events of a machine whose fields are kept exactly as the machine gave them.
const AS_GIVEN: &[&str] = &["site_switched", "too_many_sites", "site_revoked"];

/// Where [`STREAM_META`] keeps the machine versions the Site Manager works with: the oldest
/// version and the newest series, `0.4.0 0.4`.
pub(super) const COMPAT_RANGE: &str = "compat_range";

/// The range as [`COMPAT_RANGE`] keeps it.
fn range_text(r: &compat::Range) -> String {
    format!(
        "{} {}.{}",
        r.min_text(),
        r.newest_series.0,
        r.newest_series.1
    )
}

/// The range [`range_text`] wrote; `None`: not one.
pub(super) fn range_of(text: &str) -> Option<compat::Range> {
    let (min, newest) = text.split_once(' ')?;
    let (major, minor, _) = compat::parse(newest)?;
    Some(compat::Range {
        min: compat::parse(min)?,
        newest_series: (major, minor),
    })
}

impl Journal {
    /// The start of an outage, or its end (`over: true`), that more than one side tells
    /// (the machine and site monitoring): the first start is kept, and the first end after
    /// it; the others say the same thing. Known by its `event` and `fingerprint`, across a
    /// restart too. Whether it was kept.
    pub(crate) fn outage(&self, ev: Value) -> bool {
        let over = ev["over"] == true;
        let key = format!(
            "{}/{}",
            ev["event"].as_str().unwrap_or(""),
            ev["fingerprint"].as_str().unwrap_or("")
        );
        let mut known = self.0.known.lock_ok();
        if known.outages.contains_key(&key) != over {
            return false;
        }
        let now = idn_common::epoch::secs();
        let kept_as = format!("outage/{key}");
        self.add_with(ev, vec![(kept_as, (!over).then(|| now.to_string()))]);
        if over {
            known.outages.remove(&key);
        } else {
            known.outages.insert(key, now);
        }
        true
    }

    /// `ev`, the refusal ([`JOIN_REFUSED`]) of a denied machine that asked to join: the first
    /// is kept, across a restart too, those after it aren't (a machine left switched on asks
    /// every few seconds) until it is denied no more ([`let_in`](Self::let_in)) or
    /// [`REFUSED_AGAIN_S`] passed. Whether it was kept.
    pub(crate) fn refused(&self, ev: Value) -> bool {
        let key = format!(
            "{JOIN_REFUSED}/{}",
            ev["fingerprint"].as_str().unwrap_or("")
        );
        let now = idn_common::epoch::secs();
        let mut known = self.0.known.lock_ok();
        let told = known.outages.get(&key);
        if told.is_some_and(|at| now.saturating_sub(*at) < REFUSED_AGAIN_S) {
            return false;
        }
        let kept_as = format!("outage/{key}");
        self.add_with(ev, vec![(kept_as, Some(now.to_string()))]);
        known.outages.insert(key, now);
        true
    }

    /// The machines `denied` no more (cleared, and so free to join) are let go of: a refusal
    /// after this is told again.
    pub(crate) fn let_in(&self, denied: impl Fn(&str) -> bool) {
        let mut known = self.0.known.lock_ok();
        let mut over = Vec::new();
        known.outages.retain(|k, _| {
            let of = k
                .strip_prefix(JOIN_REFUSED)
                .and_then(|k| k.strip_prefix('/'));
            let keep = of.is_none_or(&denied);
            if !keep {
                over.push(format!("outage/{k}"));
            }
            keep
        });
        self.forget(over);
    }

    /// The machines (fingerprints) whose outage `event` was told at least `secs` ago and
    /// isn't over.
    pub(crate) fn out_for(&self, event: &str, secs: u64) -> Vec<String> {
        let now = idn_common::epoch::secs();
        self.0
            .known
            .lock_ok()
            .outages
            .iter()
            .filter(|(_, at)| now.saturating_sub(**at) >= secs)
            .filter_map(|(k, _)| k.strip_prefix(event)?.strip_prefix('/'))
            .map(str::to_owned)
            .collect()
    }

    /// The machine `fp` runs `version` now: the one it had before when that is another
    /// (empty: none seen yet), else `None`. Remembered, across a restart too.
    pub(crate) fn machine_version(&self, fp: &str, version: &str) -> Option<String> {
        let mut known = self.0.known.lock_ok();
        if known.versions.get(fp).is_some_and(|v| v == version) {
            return None;
        }
        self.remember(format!("version/{fp}"), version.to_owned());
        let was = known.versions.insert(fp.to_owned(), version.to_owned());
        Some(was.unwrap_or_default())
    }

    /// The version the machine `fp` was last seen with ([`Self::machine_version`]).
    pub(crate) fn version_of(&self, fp: &str) -> Option<String> {
        self.0.known.lock_ok().versions.get(fp).cloned()
    }

    /// The machine versions the Site Manager worked with when it last ran, when they aren't
    /// `now`'s: it was updated, and a machine's compatibility may be another though the
    /// machine is as it was. `None`: the same, or none kept yet (a first start).
    pub(crate) fn range_before(&self, now: &compat::Range) -> Option<compat::Range> {
        self.0.known.lock_ok().range.filter(|r| r != now)
    }

    /// The machine versions the Site Manager works with now, remembered for its next
    /// starts: called once what changed since [`Self::range_before`] is told.
    pub(crate) fn range_seen(&self, now: &compat::Range) {
        let mut known = self.0.known.lock_ok();
        if known.range.as_ref() == Some(now) {
            return;
        }
        self.remember(COMPAT_RANGE.to_owned(), range_text(now));
        known.range = Some(*now);
    }

    /// A machine's alert as its Node passed it on: its typed event with the `fingerprint`,
    /// the `app` that raised it and the machine's `name` (unless the event has a `name` of
    /// its own, a storage location's); one without a name is a `note`.
    pub(crate) fn machine_alert(&self, a: idn_authority::MachineAlert, name: &str) {
        if TOLD_BY_THE_SITE.contains(&a.event.as_str()) {
            return;
        }
        let what = if a.event.is_empty() {
            "note"
        } else {
            a.event.as_str()
        };
        let mut f = a.detail;
        f["fingerprint"] = a.fingerprint.as_str().into();
        f["app"] = a.app.as_str().into();
        if a.at > 0 {
            f["at"] = a.at.into();
        }
        if !name.is_empty() && f.get("name").is_none() && !AS_GIVEN.contains(&what) {
            f["name"] = name.into();
        }
        let level = if a.level.is_empty() {
            "info"
        } else {
            a.level.as_str()
        };
        let ev = idn_web::problems::event(what, level, &a.text, f);
        if what == CLOCK_UNLOCKED {
            self.outage(ev);
        } else {
            self.add(ev);
        }
    }

    /// The machines' alerts that reach `a` go into this journal from now on (those that
    /// came before too), as long as it is open.
    pub(crate) fn take_alerts(&self, a: &idn_authority::Authority) {
        let (journal, site) = (self.downgrade(), a.downgrade());
        a.set_alerts(move |alert| {
            if let (Some(j), Some(a)) = (journal.upgrade(), site.upgrade()) {
                let name = crate::machines::name_on_site(&a, &alert.fingerprint, None);
                j.machine_alert(alert, &name);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{BACK_WITHIN, journal, names};
    use super::*;
    use serde_json::json;

    fn alert(event: &str, detail: Value) -> idn_authority::MachineAlert {
        idn_authority::MachineAlert {
            at: 1_700_000_000,
            fingerprint: "ab".into(),
            app: "idn-node".into(),
            level: "warning".into(),
            text: "t".into(),
            event: event.into(),
            detail,
        }
    }

    /// A machine's alerts: typed ones under their name, one without a name as a `note`,
    /// each with the program and the machine; what the site tells itself not again.
    #[test]
    fn a_machines_alerts_are_events() {
        let (_d, j) = journal(KEPT_DEFAULT, PAGE_DEFAULT);
        j.machine_alert(alert("", json!({})), "Lobby");
        j.machine_alert(alert("lost", json!({"input": 3, "id": 7})), "Lobby");
        j.machine_alert(
            alert("storage_location_failed", json!({"name": "NAS"})),
            "Lobby",
        );
        j.machine_alert(alert("site_switched", json!({"from": "x"})), "Lobby");
        for own in TOLD_BY_THE_SITE {
            j.machine_alert(alert(own, json!({"over": true})), "Lobby");
        }
        let all = j.after(0, 100).unwrap();
        assert_eq!(
            names(&j),
            ["note", "lost", "storage_location_failed", "site_switched"]
        );
        for e in &all {
            assert_eq!(
                (&e["fingerprint"], &e["app"]),
                (&json!("ab"), &json!("idn-node"))
            );
            assert_eq!(
                (&e["at"], &e["level"]),
                (&json!(1_700_000_000u64), &json!("warning"))
            );
            assert_eq!(e["text"], "t");
        }
        assert_eq!(all[0]["name"], "Lobby");
        assert_eq!(
            (&all[1]["name"], &all[1]["ref"]),
            (&json!("Lobby"), &json!(7))
        );
        assert_eq!(all[2]["name"], "NAS", "the location's own");
        assert!(all[3].get("name").is_none(), "as the machine gave it");
    }

    /// One outage told by the machine and by site monitoring: its first start and its first
    /// end, across a restart too; a machine gone from the site has none open.
    #[test]
    fn one_outage_is_one_entry() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-outage");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let j = open();
        let mine = |over: bool| {
            let mut e = json!({"event": CLOCK_UNLOCKED, "fingerprint": "ab"});
            if over {
                e["over"] = json!(true);
            }
            e
        };
        j.machine_alert(
            alert(CLOCK_UNLOCKED, json!({"state": "listening"})),
            "Lobby",
        );
        assert!(!j.outage(mine(false)));
        assert_eq!(j.out_for(CLOCK_UNLOCKED, 0), ["ab"]);
        assert!(j.out_for(CLOCK_UNLOCKED, 3600).is_empty());
        let j = open();
        assert!(!j.outage(mine(false)), "told before the restart");
        assert!(j.outage(mine(true)));
        j.machine_alert(alert(CLOCK_UNLOCKED, json!({"over": true})), "Lobby");
        assert_eq!(names(&j), [CLOCK_UNLOCKED, CLOCK_UNLOCKED]);
        assert!(j.outage(mine(false)));
        j.gone("ab");
        assert!(j.out_for(CLOCK_UNLOCKED, 0).is_empty());
        assert!(open().out_for(CLOCK_UNLOCKED, 0).is_empty());
    }

    /// A denied machine that goes on asking to join is one entry, across a restart too, until
    /// it is cleared or a day passed; another machine has its own.
    #[test]
    fn a_denied_machine_that_keeps_asking_is_one_entry() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-refused");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let asks = |fp: &str| json!({"event": JOIN_REFUSED, "fingerprint": fp});
        let j = open();
        assert!(j.refused(asks("ab")));
        assert!(!j.refused(asks("ab")));
        assert!(j.refused(asks("cd")));
        j.let_in(|_| true);
        let j = open();
        assert!(!j.refused(asks("ab")), "told before the restart");
        assert_eq!(names(&j), [JOIN_REFUSED, JOIN_REFUSED]);
        // Cleared: told again, the other isn't.
        j.let_in(|fp| fp != "ab");
        assert!(j.refused(asks("ab")));
        assert!(!j.refused(asks("cd")));
        // A day later.
        let then = idn_common::epoch::secs() - REFUSED_AGAIN_S;
        let key = format!("{JOIN_REFUSED}/cd");
        j.0.known.lock_ok().outages.insert(key, then);
        assert!(j.refused(asks("cd")));
        assert!(!j.refused(asks("cd")));
        assert_eq!(j.last(), 4);
        // Let go of in the store too.
        j.let_in(|_| false);
        assert!(open().refused(asks("ab")));
    }

    /// A machine's version is new once, across a restart too.
    #[test]
    fn a_machines_version_is_new_once() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-version");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let j = open();
        assert_eq!(j.machine_version("ab", "0.4.1").as_deref(), Some(""));
        assert_eq!(j.machine_version("ab", "0.4.1"), None);
        let j = open();
        assert_eq!(j.machine_version("ab", "0.4.1"), None);
        assert_eq!(j.machine_version("ab", "0.5.0").as_deref(), Some("0.4.1"));
        j.gone("ab");
        assert_eq!(open().machine_version("ab", "0.5.0").as_deref(), Some(""));
    }

    /// The machine versions the Site Manager works with are remembered across a restart:
    /// told apart only when they are others, and not at a first start.
    #[test]
    fn the_range_of_the_last_run_is_remembered() {
        let dir = idn_common::testing::TempDir::new("idn-sm-journal-range");
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        let open =
            || Journal::open_with(&store, KEPT_DEFAULT, PAGE_DEFAULT, BACK_WITHIN, None).unwrap();
        let range = |minor: u64| compat::Range {
            min: (0, minor, 2),
            newest_series: (0, minor),
        };
        let j = open();
        assert_eq!(j.range_before(&range(3)), None);
        j.range_seen(&range(3));
        assert_eq!(j.range_before(&range(3)), None);
        let j = open();
        assert_eq!(j.range_before(&range(3)), None);
        assert_eq!(j.range_before(&range(4)), Some(range(3)));
        j.range_seen(&range(4));
        assert_eq!(open().range_before(&range(4)), None);
        for bad in ["", "0.4.0", "0.4.0 x", "x 0.4"] {
            assert_eq!(range_of(bad), None, "{bad}");
        }
    }
}
