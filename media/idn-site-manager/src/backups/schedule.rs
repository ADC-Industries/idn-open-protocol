//! The schedule as it is kept (its passphrase in a file of its own), read, and set by
//! `backup_schedule`.

use super::*;
use crate::saved::{Kept, read_kept, unread};
use idn_common::code::said_as;

/// The passphrase kept in `dir`: none when there is none, or when it was sealed on another
/// machine (it is given again).
fn load_passphrase(dir: &Path) -> Passphrase {
    let Ok(sealed) = std::fs::read_to_string(dir.join(PASSPHRASE_FILE)) else {
        return Passphrase::default();
    };
    Passphrase(
        idn_cloud::Sealed::new(dir)
            .and_then(|k| k.open(&sealed))
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
            .into(),
    )
}

/// `passphrase` kept in `dir`, sealed.
pub(crate) fn store_passphrase(dir: &Path, passphrase: &str) -> io::Result<()> {
    let sealed = idn_cloud::Sealed::new(dir)?.seal(passphrase.as_bytes());
    idn_common::fsutil::write_private(&dir.join(PASSPHRASE_FILE), sealed.as_bytes())
}

/// The schedule as kept.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Schedule {
    #[serde(default)]
    pub on: bool,
    #[serde(default = "day")]
    pub every_hours: u32,
    #[serde(default = "week")]
    pub keep: u32,
    /// The storage location they are sent to, by its id; empty: none, they stay here.
    #[serde(default)]
    pub location: String,
    /// The folder in it; empty: its top.
    #[serde(default)]
    pub folder: String,
    /// Kept in its own file ([`load_passphrase`]).
    #[serde(skip)]
    pub passphrase: Passphrase,
    /// The last backup made (seconds since 1970; 0 none).
    #[serde(default)]
    pub last_ok: u64,
    /// The runs that failed since.
    #[serde(default)]
    pub tries: u32,
    /// The last run, made or failed: when, its file, why it failed.
    #[serde(default)]
    pub last_at: u64,
    #[serde(default)]
    pub last_file: String,
    #[serde(default)]
    pub last_error: String,
    /// Backups here may not be in the location yet.
    #[serde(default)]
    pub unsent: bool,
    /// When all of them last were, the last try, and the tries that failed since.
    #[serde(default)]
    pub sent_at: u64,
    #[serde(default)]
    pub send_tried_at: u64,
    #[serde(default)]
    pub send_tries: u32,
}

fn day() -> u32 {
    24
}

fn week() -> u32 {
    7
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule {
            on: false,
            every_hours: day(),
            keep: week(),
            location: String::new(),
            folder: String::new(),
            passphrase: Passphrase::default(),
            last_ok: 0,
            tries: 0,
            last_at: 0,
            last_file: String::new(),
            last_error: String::new(),
            unsent: false,
            sent_at: 0,
            send_tried_at: 0,
            send_tries: 0,
        }
    }
}

/// The schedule kept in `dir`, or the default when there is none.
fn load(dir: &Path) -> Kept<Schedule> {
    let read = read_kept(&dir.join(SCHEDULE_FILE), |b| {
        serde_json::from_slice::<Schedule>(b).ok()
    });
    match read {
        Kept::Read(s) => Kept::Read(Some(with_passphrase(dir, s.unwrap_or_default()))),
        other => other,
    }
}

/// `s` as read from its file, with the passphrase kept in `dir`.
fn with_passphrase(dir: &Path, mut s: Schedule) -> Schedule {
    s.passphrase = load_passphrase(dir);
    if s.location.is_empty() {
        // (A folder is one in the location: kept without, it would be used in the next.)
        s.folder.clear();
    }
    s
}

fn store(dir: &Path, s: &Schedule) -> io::Result<()> {
    let b = serde_json::to_vec_pretty(s).map_err(io::Error::other)?;
    idn_common::fsutil::write_private(&dir.join(SCHEDULE_FILE), &b)?;
    crate::files::changed(dir);
    Ok(())
}

/// What the runs so far left in the schedule `run` (made, failed, sent), laid over `s`, as
/// read from its file: what a person sets stays as `s` has it.
fn lay_run(s: &mut Schedule, run: &Schedule) {
    s.last_ok = run.last_ok;
    s.tries = run.tries;
    s.last_at = run.last_at;
    s.last_file.clone_from(&run.last_file);
    s.last_error.clone_from(&run.last_error);
    s.unsent = run.unsent;
    s.sent_at = run.sent_at;
    s.send_tried_at = run.send_tried_at;
    s.send_tries = run.send_tries;
}

/// Whether `v`, a `backup_schedule`'s body, has none of the fields it sets: it only asks how
/// the schedule is ([`State::backups_state`]).
pub(crate) fn sets_nothing(v: &serde_json::Value) -> bool {
    // (A field it doesn't have is no question: refused as a change.)
    v.as_object().is_none_or(|o| {
        o.iter()
            .all(|(k, v)| v.is_null() && SCHEDULE_FIELDS.contains(&k.as_str()))
    })
}

/// The fields of a `backup_schedule`'s body.
const SCHEDULE_FIELDS: &[&str] = &[
    "on",
    "every_hours",
    "keep",
    "location",
    "folder",
    "passphrase",
];

impl State {
    /// The schedule as kept now. A damaged file is set aside and said: none is set from then
    /// on. The error: it can't be read now (logged once): nothing is saved over it, and what
    /// was to be done waits for a later look. (It was taken as "no backups", for good.)
    pub(super) fn schedule(&self) -> Result<Schedule, SiteError> {
        let say = |why: &str| self.log_named(&format!("backups: {why}"));
        let last = || self.backups.last.lock_ok();
        let mut s = match load(&self.dir) {
            Kept::Read(s) => s.unwrap_or_default(),
            Kept::Damaged(why) => {
                last().damaged = true;
                say(&why);
                with_passphrase(&self.dir, Schedule::default())
            }
            Kept::Unread(why) => {
                let before = last().unread.replace(why.clone());
                if before.is_none() {
                    say(&why);
                }
                return Err(unread(&why));
            }
        };
        let was_unread = {
            let mut last = last();
            if let Some(run) = &last.run {
                lay_run(&mut s, run);
            }
            last.schedule = s.clone();
            last.unread.take().is_some()
        };
        if was_unread {
            // (Not known at the start, perhaps.)
            self.backups_use(&s);
        }
        Ok(s)
    }

    /// `s` kept after a run. While its file can't be written (a full disk), what the runs left
    /// is kept in memory, until a write works: a failed backup then counts as one, is said
    /// once and shown, and its wait grows. (With the file alone, each look found the run
    /// before it undone: a backup tried and its failure said again every minute.)
    pub(super) fn schedule_keep(&self, s: &Schedule) {
        let kept = store(&self.dir, s);
        let had = {
            let mut last = self.backups.last.lock_ok();
            let run = kept.is_err().then(|| s.clone());
            std::mem::replace(&mut last.run, run).is_some()
        };
        if let Err(e) = kept
            && !had
        {
            self.log(&format!("backups: {SCHEDULE_FILE}: {e}"));
        }
    }

    /// `backup_schedule {on?, every_hours?, keep?, location?, folder?, passphrase?}`
    /// (admins): the fields given; a passphrase is needed (at least 8 characters) to turn it
    /// on. `location`: a storage location's id ("" none: the backups stay here), `folder` a
    /// path in it ("" its top). (One with nothing to set doesn't come here: [`sets_nothing`].)
    pub(crate) fn backup_schedule(&self, v: &serde_json::Value) -> Result<(), SiteError> {
        let (s, moved) = {
            let _one = self.backups.schedule.lock_ok();
            let mut s = self.schedule()?;
            let before = (s.location.clone(), s.folder.clone());
            self.schedule_change(&mut s, v)?;
            let moved = before != (s.location.clone(), s.folder.clone());
            if moved {
                // (Those made before go to the new place too.)
                s.unsent = !s.location.is_empty();
                (s.sent_at, s.send_tried_at, s.send_tries) = (0, 0, 0);
                self.backups.say_next(&self.storage.here, &s.location, None);
            }
            if v["passphrase"].is_string() {
                store_passphrase(&self.dir, &s.passphrase)
                    .map_err(|e| said_as(&e, format_args!("{PASSPHRASE_FILE}: {e}")))?;
            }
            store(&self.dir, &s)?;
            // (With what the runs left, read into it above.)
            self.backups.last.lock_ok().run = None;
            self.backups_use(&s);
            (s, moved)
        };
        // (What goes to the old place still isn't waited for.)
        if moved {
            self.backups.let_go();
        }
        self.backups.send.store(true, Ordering::Relaxed);
        let to = self.storage.here.locations().listed(&s.location);
        self.log(&format!(
            "backups: {} every {} h, keeping {}{}",
            if s.on { "on" } else { "off" },
            s.every_hours,
            s.keep,
            to.map(|l| format!(", sent to {}", l.name))
                .unwrap_or_default()
        ));
        Ok(())
    }

    /// The fields of `v` changed in `s`, checked ([`State::backup_schedule`]): a field it
    /// doesn't have, or a value of another kind, is refused. (Both were passed over, and the
    /// answer was that it was done.)
    fn schedule_change(&self, s: &mut Schedule, v: &serde_json::Value) -> Result<(), SiteError> {
        crate::commands::only_fields(v, SCHEDULE_FIELDS)?;
        for k in ["location", "folder", "passphrase"] {
            if !v[k].is_null() && !v[k].is_string() {
                return Err(format!("{k}: a text").into());
            }
        }
        let on = match &v["on"] {
            serde_json::Value::Null => None,
            _ => Some(crate::flag_in(v, "on").ok_or("on: true or false")?),
        };
        if !v["every_hours"].is_null() {
            let h = v["every_hours"].as_u64().filter(|h| (1..=168).contains(h));
            s.every_hours = h.ok_or("every_hours: 1 to 168")? as u32;
        }
        if !v["keep"].is_null() {
            let k = v["keep"].as_u64().filter(|k| (1..=100).contains(k));
            s.keep = k.ok_or("keep: 1 to 100")? as u32;
        }
        if let Some(id) = v["location"].as_str().map(str::trim) {
            if !id.is_empty() {
                let l = self.storage.here.locations().get(id);
                let l = l.map_err(|e| storage::place_error(&e, "location: "))?;
                if !l.is_for(idn_storage::SITE_MANAGER) {
                    return Err(Code::Conflict.why(format!(
                        "location: {} is on another machine: the backups are made here",
                        l.name
                    )));
                }
            } else if v["folder"].is_null() {
                s.folder.clear();
            }
            s.location = id.to_owned();
        }
        if let Some(f) = v["folder"].as_str() {
            let f = f.trim();
            if !f.is_empty() {
                if s.location.is_empty() {
                    return Err("folder: goes with a storage location (location)".into());
                }
                if !idn_rclone::path::is_path(f.trim_end_matches('/')) {
                    return Err("folder: a plain path in the location (empty: its top)".into());
                }
            }
            s.folder = f.trim_end_matches('/').to_owned();
        }
        if let Some(p) = v["passphrase"].as_str() {
            if p.chars().count() < idn_open_protocol::backup::MIN_PASSPHRASE {
                return Err(format!(
                    "passphrase: at least {} characters",
                    idn_open_protocol::backup::MIN_PASSPHRASE
                )
                .into());
            }
            s.passphrase = Passphrase(p.into());
        }
        if let Some(on) = on {
            if on {
                only_on_redb(&self.dir, "scheduled backups")?;
            }
            if on && s.passphrase.is_empty() {
                return Err(
                    Code::Conflict.why("a passphrase first: the backups are encrypted with it")
                );
            }
            s.on = on;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The schedule in `dir`, its file read or none there.
    fn read(dir: &Path) -> Schedule {
        match load(dir) {
            Kept::Read(s) => s.unwrap(),
            Kept::Damaged(why) | Kept::Unread(why) => panic!("{why}"),
        }
    }

    /// A schedule's body with nothing in it, or only nulls, asks; any field given sets (one it
    /// doesn't have too: refused then).
    #[test]
    fn a_body_without_a_field_sets_nothing() {
        use serde_json::json;
        for v in [json!({}), json!(null), json!({"on": null, "folder": null})] {
            assert!(sets_nothing(&v), "{v}");
        }
        for v in [
            json!({"on": false}),
            json!({"every_hours": 24}),
            json!({"keep": 7}),
            json!({"location": ""}),
            json!({"folder": ""}),
            json!({"passphrase": ""}),
            json!({"other": 1}),
            json!({"on": null, "every_hour": null}),
        ] {
            assert!(!sets_nothing(&v), "{v}");
        }
    }

    /// A folder kept without a location is no folder in the one set later.
    #[test]
    fn a_folder_without_a_location_is_not_kept() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule-folder");
        let kept = |v: serde_json::Value| {
            idn_common::fsutil::write_private(&d.join(SCHEDULE_FILE), v.to_string().as_bytes())
                .unwrap();
            read(&d).folder
        };
        assert_eq!(
            kept(serde_json::json!({"on": true, "folder": "/mnt/x"})),
            ""
        );
        assert_eq!(
            kept(serde_json::json!({"location": "loc-1", "folder": "site"})),
            "site"
        );
    }

    /// The passphrase is in no file as it is, not in the schedule's, not in a debug line;
    /// where this machine's key isn't, it is not there.
    #[test]
    fn the_passphrase_is_kept_sealed_and_stays_on_the_machine() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule-passphrase");
        std::fs::create_dir_all(&*d).unwrap();
        let s = Schedule {
            on: true,
            passphrase: Passphrase("a long passphrase".into()),
            ..Schedule::default()
        };
        store_passphrase(&d, &s.passphrase).unwrap();
        store(&d, &s).unwrap();
        assert_eq!(read(&d), s);
        assert!(!format!("{s:?}").contains("a long"), "{s:?}");
        for e in std::fs::read_dir(d.path()).unwrap().flatten() {
            let b = std::fs::read(e.path()).unwrap();
            let text = String::from_utf8_lossy(&b).into_owned();
            assert!(!text.contains("a long"), "{:?}", e.file_name());
        }
        assert!(crate::backup_skip().contains(&PASSPHRASE_FILE));
        assert!(crate::backup_skip().contains(&idn_cloud::sealed::KEY_FILE));
        // On another machine: the schedule, on, without it.
        std::fs::remove_file(d.join(idn_cloud::sealed::KEY_FILE)).unwrap();
        let there = read(&d);
        assert!(there.on && there.passphrase.is_empty());
    }

    #[test]
    fn a_damaged_schedule_is_set_aside_not_saved_over() {
        let d = idn_common::testing::TempDir::new("idn-sm-schedule");
        std::fs::write(d.join(SCHEDULE_FILE), b"{\"on\": tru").unwrap();
        assert!(matches!(load(&d), Kept::Damaged(_)));
        assert!(!d.join(SCHEDULE_FILE).exists());
        let aside = std::fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("backup-schedule.json.bad-")
            })
            .count();
        assert_eq!(aside, 1, "set aside as NAME.bad-SECS");
    }
}
