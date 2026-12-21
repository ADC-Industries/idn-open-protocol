//! A restore rehearsal of the cloud backup (idn-site-manager.md §SM.8.2):
//! `cloud_backup_verify {job?, machine?}` reads the copies in the remote back without
//! restoring them ([`idn_cloud::verify`]: every file read whole, a library's copy against
//! the index it carries), on a thread of its own, one at a time. The status's
//! `cloud.verify` says how far it is and the last one's report, kept in [`VERIFY_FILE`];
//! one that finds a copy not whole is the event `cloud_backup_verify_failed`, one that
//! finds all whole `cloud_backup_verified`. Nothing is written in the remote; its rclone
//! works in [`VERIFY_WORK`], removed after. The Site Manager's stop stops it.

use super::*;
use idn_cloud::verify::{Only, Report};

/// The last check's report, in the Site Manager's folder.
pub(super) const VERIFY_FILE: &str = "cloud-backup-verify.json";
/// The check's rclone's working folder in the Site Manager's folder: made for each check
/// and removed after it; left out of site backups (and, by its ending, of the store).
pub(crate) const VERIFY_WORK: &str = "cloud-verify.tmp";

/// A check running, and the last one's report.
#[derive(Default)]
pub(super) struct Verifying {
    run: Option<Run>,
    /// The last check's report ([`Report::to_json`]), once read or made.
    last: Option<Value>,
}

/// A check running.
struct Run {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    started: u64,
    only: Only,
    /// Copies done, copies found, the copy now.
    progress: Arc<Mutex<(usize, usize, String)>>,
    /// Its report, once done.
    done: Arc<Mutex<Option<Value>>>,
}

/// A check told to stop ([`Verifying::stop`]), still ending.
pub(super) struct VerifyStopping(Option<std::thread::JoinHandle<()>>);

impl VerifyStopping {
    /// Waits up to `most` for its end: whether it ended.
    pub(super) fn wait_for(mut self, most: Duration) -> bool {
        let end = std::time::Instant::now() + most;
        loop {
            let finished = match self.0.as_ref() {
                None => return true,
                Some(t) => t.is_finished(),
            };
            if finished {
                if let Some(t) = self.0.take() {
                    let _ = t.join();
                }
                return true;
            }
            if std::time::Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Verifying {
    /// A check that ended: its report taken as the last.
    fn settle(&mut self) {
        let ended = self
            .run
            .as_ref()
            .is_some_and(|r| r.thread.as_ref().is_none_or(|t| t.is_finished()));
        if !ended {
            return;
        }
        if let Some(mut r) = self.run.take() {
            if let Some(t) = r.thread.take() {
                let _ = t.join();
            }
            if let Some(rep) = r.done.lock_ok().take() {
                self.last = Some(rep);
            }
        }
    }

    /// The check running told to stop (the Site Manager stopping), not waited for.
    pub(super) fn stop(&mut self) -> Option<VerifyStopping> {
        let mut r = self.run.take()?;
        r.stop.store(true, Ordering::Relaxed);
        Some(VerifyStopping(r.thread.take()))
    }
}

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
        "cloud backup check: {} of {} copies not whole ({} files missing, {} changed, {} \
         unreadable)",
        j["failed"], j["copies"], j["missing"], j["mismatched"], j["unreadable"]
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
    /// `cloud_backup_verify {job?, machine?}` (admins): the copies in the remote read back
    /// (those of one job's folder, `library`; of one machine, its folder's name or its
    /// fingerprint), on a thread of its own: `{"ok": true, "started"}`. Refused while one
    /// runs, or with no remote set.
    pub(crate) fn cloud_backup_verify(&self, v: &Value) -> Result<Value, String> {
        let s = load(&self.dir, self.log_name.as_deref());
        let remote = self
            .remote_of(&s)?
            .ok_or("no remote set (cloud_backup's remote, or a Google Drive sign-in)")?;
        let text = |k: &str| v[k].as_str().unwrap_or("").trim().to_owned();
        let mut only = Only {
            job: text("job"),
            machine: text("machine"),
        };
        // (A machine named by its fingerprint: its folder.)
        if let Some(f) = s.machines.get(&only.machine) {
            only.machine.clone_from(f);
        }
        let mut c = self.cloud.lock_ok();
        if c.stopped {
            return Err("the Site Manager is stopping".into());
        }
        c.verify.settle();
        if c.verify.run.is_some() {
            return Err("a check is running (the status's cloud.verify)".into());
        }
        let started = idn_common::epoch::secs();
        let stop = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(Mutex::new((0, 0, String::new())));
        let done = Arc::new(Mutex::new(None));
        let thread = {
            let (stop, progress, done) = (stop.clone(), progress.clone(), done.clone());
            let dir = self.dir.clone();
            let log_name = self.log_name.clone();
            let events = self.watch.events.clone();
            let (folder, limit, only) = (s.folder.clone(), s.limit.clone(), only.clone());
            std::thread::Builder::new()
                .name("idn-cloud-verify".into())
                .spawn(move || {
                    let rep = idn_cloud::verify::verify(
                        &dir.join(VERIFY_WORK),
                        &remote,
                        &folder,
                        &limit,
                        &only,
                        &stop,
                        &mut |n, of, f| *progress.lock_ok() = (n, of, f.to_owned()),
                    );
                    let j = rep.to_json();
                    // (One stopped is no result: neither kept nor said.)
                    if !rep.stopped {
                        let r = serde_json::to_vec_pretty(&j)
                            .map_err(io::Error::other)
                            .and_then(|b| {
                                idn_common::fsutil::write_private(&dir.join(VERIFY_FILE), &b)
                            });
                        match r {
                            Ok(()) => crate::files::changed(&dir),
                            Err(e) => crate::link::server::log_as(
                                log_name.as_deref(),
                                &format!("cloud backup: {VERIFY_FILE}: {e}"),
                            ),
                        }
                        let (name, level, text, fields) = event_of(&rep, &only);
                        events.emit(name, level, &text, fields);
                    }
                    *done.lock_ok() = Some(j);
                })
                .map_err(|e| format!("the check couldn't start: {e}"))?
        };
        c.verify.run = Some(Run {
            stop,
            thread: Some(thread),
            started,
            only,
            progress,
            done,
        });
        drop(c);
        self.log("cloud backup: a check of the copies began");
        Ok(json!({"ok": true, "started": started}))
    }

    /// For the status: `{running: null | {started, job, machine, done, of, copy}, last:
    /// the last check's report | null}`.
    pub(super) fn verify_state(&self, v: &mut Verifying) -> Value {
        v.settle();
        let last = v
            .last
            .get_or_insert_with(|| {
                idn_common::fsutil::load_json::<Value>(&self.dir.join(VERIFY_FILE))
                    .ok()
                    .flatten()
                    .unwrap_or(Value::Null)
            })
            .clone();
        let running = v.run.as_ref().map(|r| {
            let (n, of, copy) = r.progress.lock_ok().clone();
            json!({"started": r.started, "job": r.only.job, "machine": r.only.machine,
                "done": n, "of": of, "copy": copy})
        });
        json!({ "running": running, "last": last })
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
            error: "the remote: 403 Forbidden".into(),
            ..Default::default()
        };
        let (name, _, text, _) = event_of(&rep, &only);
        assert_eq!(name, "cloud_backup_verify_failed");
        assert!(text.ends_with("403 Forbidden"), "{text}");
    }

    #[test]
    fn a_check_stopped_ends_at_once() {
        let mut v = Verifying::default();
        assert!(v.stop().is_none());
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        // (As the check's thread does: ends once told.)
        let t = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        v.run = Some(Run {
            stop: stop.clone(),
            thread: Some(t),
            started: 1,
            only: Only::default(),
            progress: Default::default(),
            done: Default::default(),
        });
        let st = v.stop().unwrap();
        assert!(stop.load(Ordering::Relaxed));
        assert!(st.wait_for(Duration::from_secs(5)));
        assert!(v.run.is_none());
    }

    #[test]
    fn a_check_that_ended_leaves_its_report() {
        let mut v = Verifying::default();
        let t = std::thread::spawn(|| {});
        let done = Arc::new(Mutex::new(Some(json!({"ok": true}))));
        v.run = Some(Run {
            stop: Default::default(),
            thread: Some(t),
            started: 1,
            only: Only::default(),
            progress: Default::default(),
            done,
        });
        // (Settled once its thread has ended.)
        for _ in 0..500 {
            v.settle();
            if v.run.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(v.run.is_none());
        assert_eq!(v.last, Some(json!({"ok": true})));
    }
}
