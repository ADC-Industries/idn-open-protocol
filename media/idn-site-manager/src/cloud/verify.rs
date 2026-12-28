//! A restore rehearsal of the cloud backup (idn-site-manager.md §SM.8.2):
//! `cloud_backup_verify {job?, machine?}` reads the copies in the location back without
//! restoring them ([`idn_cloud::verify`]: every file read whole, a library's copy against
//! the index it carries), as the runner's one job at a time ([`idn_cloud::Runner::check`]).
//! The status's `cloud.verify` says how far it is and the last one's report; one that finds
//! a copy not whole is the event `cloud_backup_verify_failed`, one that finds all whole
//! `cloud_backup_verified`. Nothing is written there.

use super::*;
use idn_cloud::verify::{Only, Report};

/// What a check's event says of `rep`.
fn summary(rep: &Report) -> String {
    let j = rep.to_json();
    if !rep.error.is_empty() {
        return format!("cloud backup check failed: {}", rep.error);
    }
    if rep.ok() {
        return format!(
            "cloud backup check: {} copies whole and readable ({} files)",
            j["copies"], j["checked"]
        );
    }
    format!(
        "cloud backup check: {} of {} copies not whole ({} files missing, {} changed, {} with \
         no SHA-256 noted, {} unreadable)",
        j["failed"], j["copies"], j["missing"], j["mismatched"], j["unnoted"], j["unreadable"]
    )
}

/// The event for a check's report `rep` that ran to its end (`only`: what it was asked
/// to check): its name, level, text and fields.
fn event_of(rep: &Report, only: &Only) -> (&'static str, &'static str, String, Value) {
    let j = rep.to_json();
    let mut f = json!({});
    for k in [
        "copies",
        "failed",
        "files",
        "checked",
        "bytes",
        "missing",
        "mismatched",
        "unnoted",
        "unreadable",
        "took_ms",
        "error",
    ] {
        f[k] = j[k].clone();
    }
    f["only"] = json!({"job": only.job, "machine": only.machine});
    // (The copies not whole, by their folder.)
    f["folders"] = json!(
        rep.copies
            .iter()
            .filter(|c| !c.ok())
            .map(|c| c.folder.clone())
            .collect::<Vec<_>>()
    );
    if rep.ok() {
        ("cloud_backup_verified", "info", summary(rep), f)
    } else {
        ("cloud_backup_verify_failed", "error", summary(rep), f)
    }
}

impl State {
    /// `cloud_backup_verify {job?, machine?}` (admins): the copies in the location read back
    /// (those of one job's folder, `library`; of one machine, its folder's name or its
    /// fingerprint), on a thread of its own: `{"ok": true, "started"}`. Refused while a
    /// check or a restore runs here, or with no location set, or one
    /// only another machine reaches.
    pub(crate) fn cloud_backup_verify(&self, v: &Value) -> Result<Value, SiteError> {
        let s = self.cloud_settings();
        let location = self.location_of(&s)?.ok_or_else(settings::no_location)?;
        self.reached_here(&location)?;
        let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let mut only = Only {
            job: text("job"),
            machine: text("machine"),
        };
        // (A machine named by its fingerprint: its folder.)
        if let Some(f) = s.machines.get(&only.machine) {
            only.machine.clone_from(f);
        }
        let plan = s.plan(location, self.own_folder(&s));
        let started = self.cloud.runner.check(&plan, only)?;
        self.log("cloud backup: a check of the copies began");
        Ok(json!({"ok": true, "started": started}))
    }

    /// An error when `l` is another machine's own (a folder of its disk): it isn't here.
    pub(super) fn reached_here(&self, l: &Location) -> Result<(), SiteError> {
        match l.is_for(SITE_MANAGER) {
            true => Ok(()),
            false => Err(Code::Conflict.why(format!(
                "location: {} is on another machine: it can't be read here",
                l.name
            ))),
        }
    }

    /// The event for a check of `only` that ran to its end.
    pub(super) fn verify_said(&self, rep: &Report, only: &Only) {
        let (name, level, text, fields) = event_of(rep, only);
        self.watch.events.emit(name, level, &text, fields);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_cloud::verify::CopyCheck;

    fn copy(folder: &str, missing: &[&str]) -> CopyCheck {
        CopyCheck {
            job: "library".into(),
            machine: "Stage PC (3fa9c1)".into(),
            folder: folder.into(),
            index: true,
            files: 3,
            listed: 2,
            checked: 3,
            bytes: 30,
            missing: missing.iter().map(|m| (*m).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_check_said_as_its_result() {
        let only = Only::default();
        let mut rep = Report {
            copies: vec![copy("IDN/library/Stage PC (3fa9c1)", &[])],
            ..Default::default()
        };
        let (name, level, text, f) = event_of(&rep, &only);
        assert_eq!((name, level), ("cloud_backup_verified", "info"));
        assert!(text.contains("1 copies whole"), "{text}");
        assert_eq!(f["checked"], 3);
        rep.copies
            .push(copy("IDN/library/Lobby (cc11dd)", &["a.mp4"]));
        let (name, level, text, f) = event_of(&rep, &only);
        assert_eq!((name, level), ("cloud_backup_verify_failed", "error"));
        assert!(
            text.contains("1 of 2 copies not whole (1 files missing"),
            "{text}"
        );
        assert_eq!(f["folders"], json!(["IDN/library/Lobby (cc11dd)"]));
        assert_eq!(f["missing"], 1);
        // One that couldn't be done: why.
        let rep = Report {
            error: "the location: 403 Forbidden".into(),
            ..Default::default()
        };
        let (name, _, text, _) = event_of(&rep, &only);
        assert_eq!(name, "cloud_backup_verify_failed");
        assert!(text.ends_with("403 Forbidden"), "{text}");
    }
}
