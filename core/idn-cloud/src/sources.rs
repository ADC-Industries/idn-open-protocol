//! What a destination holds, for a machine that has nothing yet ([`list`]): each copy of
//! each job and machine, read from the destination alone (no site, no plan, no program
//! running here), and the newest backup of a site brought out of it ([`site_backup`]).
//!
//! Where to look is given with the call ([`Where`]: a storage location of this machine's by
//! its id, a place with its sign-in, or a recovery file, and the copies' folder there).
//!
//! Nothing is changed in the destination. Every call ends promptly once told to stop.

use crate::backup::{LIBRARY_JOB, READABLE_INDEX};
use crate::folders::{Part, SITE_JOB};
use crate::restore::{self, days, list_files, with_place};
use crate::site_names::{SUFFIX as SITE_BACKUP, made, stamp_secs};
use crate::verify::{Only, find_copies};
use crate::{Location, Plan, Remote, Rules, Storage};
use idn_common::code::{Code, Refusal};
use idn_rclone::path::{join, under};
use idn_rclone::place::{Place, stopped, wait_unless_stopped};
use idn_storage::{Allowed, Scope, THIS_MACHINE, recovery};
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Where copies are, given with a call.
#[derive(Debug, Clone, PartialEq)]
pub struct Where {
    pub location: Location,
    /// The copies' folder in it.
    pub rules: Rules,
    /// The recovery file the location came from.
    pub recovery: Option<Recovery>,
}

/// A recovery file given with a call, opened.
#[derive(Clone, PartialEq)]
pub struct Recovery {
    /// All its locations.
    pub locations: Vec<Location>,
    /// Its passphrase, which is also the site backup's.
    pub passphrase: String,
}

impl std::fmt::Debug for Recovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.locations.iter().map(|l| l.name.as_str()).collect();
        write!(f, "Recovery({names:?})")
    }
}

impl Recovery {
    /// Its locations put into `storage`'s list, each under its own id (in the place of one
    /// with that id), so that the settings naming them find them.
    pub fn keep(&self, storage: &Storage) -> Result<(), Refusal> {
        for l in &self.locations {
            let kept = storage.locations().put(l.clone());
            kept.map_err(|e| idn_storage::code_of(&e).why(format!("{}: {e}", l.name)))?;
        }
        Ok(())
    }
}

/// `remote` as a location that is in no list, for one use, with an id of its own.
pub fn unlisted(remote: Remote, limit: &str) -> Location {
    Location {
        id: format!("given-{}", idn_open_protocol::random::token_hex(16)),
        name: "the place given".into(),
        remote,
        scope: Scope::Machine(THIS_MACHINE.into()),
        limit: limit.trim().to_owned(),
    }
}

impl Where {
    /// Where the copies are, in one of three ways, with `"folder"?` (theirs in it: `IDN`;
    /// "" its top):
    /// - `{"location": id}`: a storage location of `storage`'s list;
    /// - `{"remote": {"kind", …, with its sign-in}, "limit"?}`: a place typed in;
    /// - `{"recovery": a recovery file as base64, "passphrase", "name" or "id": which of its
    ///   locations (its only one needn't be said), "keep"?: true}`: with `keep`, all its
    ///   locations are put into the list ([`Recovery::keep`]).
    ///
    /// No sign-in and no passphrase is in any error.
    pub fn parse(v: &Value, storage: &Storage) -> Result<Where, Refusal> {
        Where::parse_allowed(v, storage, &Allowed::ANY)
    }

    /// [`Where::parse`] for a caller that may name only the places `by` allows, typed in or
    /// in a recovery file (with `keep`, all in it). A location of the list is one that was let
    /// into it.
    pub fn parse_allowed(v: &Value, storage: &Storage, by: &Allowed<'_>) -> Result<Where, Refusal> {
        Where::given_allowed(v, storage, by)?
            .ok_or_else(|| "location: where the copies are (location, remote or recovery)".into())
    }

    /// [`Where::parse`]; `None` when none is given.
    pub fn given(v: &Value, storage: &Storage) -> Result<Option<Where>, Refusal> {
        Where::given_allowed(v, storage, &Allowed::ANY)
    }

    /// [`Where::parse_allowed`]; `None` when none is given.
    pub fn given_allowed(
        v: &Value,
        storage: &Storage,
        by: &Allowed<'_>,
    ) -> Result<Option<Where>, Refusal> {
        let keep = v["keep"] == true;
        let given = ["location", "remote", "recovery"]
            .iter()
            .filter(|k| !v[**k].is_null())
            .count();
        if given > 1 {
            return Err("location, remote or recovery: one of them".into());
        }
        let mut opened = None;
        let mut location = if !v["location"].is_null() {
            let id = v["location"].as_str().ok_or("location: its id")?;
            let found = storage.locations().get(id);
            found.map_err(|e| idn_storage::code_of(&e).why(format!("location: {e}")))?
        } else if !v["recovery"].is_null() {
            let r = Recovery::read(v)?;
            let l = r.pick(v)?;
            for one in r.locations.iter().filter(|o| keep || o.id == l.id) {
                let allowed = one.remote.allowed(by);
                allowed.map_err(|e| {
                    let why = format!("recovery: {}: {e}", one.name);
                    idn_storage::code_of(&e).why(why)
                })?;
            }
            opened = Some(r);
            l
        } else if !v["remote"].is_null() {
            let remote = Remote::from_json(&v["remote"]).map_err(|e| format!("remote: {e}"))?;
            let allowed = remote.allowed(by);
            allowed.map_err(|e| idn_storage::code_of(&e).why(format!("remote: {e}")))?;
            if let Remote::Folder { path, .. } = &remote
                && !Path::new(path).is_absolute()
            {
                return Err("remote: a folder's full path".into());
            }
            let limit = v["limit"].as_str().unwrap_or("").trim();
            if !idn_rclone::rc::limit_ok(limit) {
                return Err("limit: as rclone writes it (5M, 500k), or empty".into());
            }
            unlisted(remote, limit)
        } else {
            return Ok(None);
        };
        if let Remote::Folder { create, .. } = &mut location.remote {
            // (Read only: one that isn't there is said, not made.)
            *create = false;
        }
        let mut rules = Rules::default();
        rules.change(&json!({"folder": v["folder"]}))?;
        if let Some(r) = opened.as_ref().filter(|_| keep) {
            r.keep(storage)?;
        }
        Ok(Some(Where {
            location,
            rules,
            recovery: opened,
        }))
    }

    /// The plan to read the copy of the machine whose folder is `machine`.
    pub fn plan(&self, machine: String) -> Plan {
        Plan::of(&self.rules, self.location.clone(), machine)
    }
}

impl Recovery {
    /// The one `v` gives, opened.
    fn read(v: &Value) -> Result<Recovery, Refusal> {
        let passphrase = v["passphrase"].as_str().unwrap_or("");
        if passphrase.is_empty() {
            return Err("passphrase: the recovery file's".into());
        }
        let sealed = v["recovery"].as_str().unwrap_or("").trim();
        let sealed = idn_common::text::unbase64(sealed)
            .filter(|b| !b.is_empty())
            .ok_or("recovery: a recovery file's content, as base64")?;
        let locations = recovery::open(&sealed, passphrase).map_err(|e| {
            // (What is wrong with it otherwise is the file given.)
            let code = match idn_storage::code_of(&e) {
                Code::CodeWrong => Code::CodeWrong,
                _ => Code::BadRequest,
            };
            code.why(format!("recovery: {e}"))
        })?;
        Ok(Recovery {
            locations,
            passphrase: passphrase.to_owned(),
        })
    }

    /// The location of it that `v` names.
    fn pick(&self, v: &Value) -> Result<Location, String> {
        let (id, name) = (v["id"].as_str(), v["name"].as_str());
        let found = match (id, name) {
            (Some(id), _) => self.locations.iter().find(|l| l.id == id),
            (None, Some(n)) => {
                let n = n.trim().to_lowercase();
                self.locations.iter().find(|l| l.name.to_lowercase() == n)
            }
            (None, None) if self.locations.len() == 1 => self.locations.first(),
            (None, None) => None,
        };
        found.cloned().ok_or_else(|| {
            let names: Vec<&str> = self.locations.iter().map(|l| l.name.as_str()).collect();
            format!(
                "name: which location of the recovery file: {}",
                names.join(", ")
            )
        })
    }
}

/// One copy a destination holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceCopy {
    /// Its job's folder's name (`library`, `site`, `recordings-desk`).
    pub job: String,
    /// Its machine's folder's name (`Stage PC (3fa9c1)`): what a restore names it by.
    pub machine: String,
    /// The machine's name, as that folder's name has it (`Stage PC`).
    pub name: String,
    /// `site`, `library`, `recordings`, `settings` (a program's own folder), or `other`.
    pub kind: &'static str,
    /// The files of the copy as it is now, their bytes, and the newest's time (Unix
    /// seconds; 0: none).
    pub files: u64,
    pub bytes: u64,
    pub newest: u64,
    /// The days it can be restored as of besides now (`YYYY-MM-DD`, oldest first).
    pub days: Vec<String>,
}

impl SourceCopy {
    /// `{"job", "machine", "name", "kind", "files", "bytes", "newest", "days"}`.
    pub fn to_json(&self) -> Value {
        json!({"job": self.job, "machine": self.machine, "name": self.name,
            "kind": self.kind, "files": self.files, "bytes": self.bytes,
            "newest": self.newest, "days": self.days})
    }
}

/// The machine's name in its folder's name `folder` ([`crate::backup::machine_folder`]).
pub fn machine_name(folder: &str) -> &str {
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    folder
        .rsplit_once(" (")
        .filter(|(name, fp)| !name.is_empty() && fp.strip_suffix(')').is_some_and(hex))
        .map_or(folder, |(name, _)| name)
}

/// The copies `only` names at `at`, by job then machine; `found` is told each copy before
/// it is looked through (how many are done, how many there are, its folder).
pub fn list(
    storage: &Arc<Storage>,
    at: &Where,
    only: &Only,
    stop: &Arc<AtomicBool>,
    found: &mut dyn FnMut(usize, usize, &str),
) -> io::Result<Vec<SourceCopy>> {
    with_place(
        storage,
        &at.location,
        stop,
        |_| None,
        |place, _| {
            // (One that isn't there is an error, not a destination with no copies.)
            place.reach("")?;
            let copies = match find_copies(place, at.rules.folder.trim_matches('/'), only, stop) {
                // (The folder isn't there: no copies.)
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                other => other?,
            };
            let mut out = Vec::with_capacity(copies.len());
            for (n, c) in copies.iter().enumerate() {
                found(n, copies.len(), &c.folder);
                out.push(look(place, &c.folder, &c.job, &c.machine, stop)?);
            }
            out.sort_by(|a, b| (&a.job, &a.machine).cmp(&(&b.job, &b.machine)));
            Ok(out)
        },
    )
}

/// The copy in `folder`.
fn look(
    place: &dyn Place,
    folder: &str,
    job: &str,
    machine: &str,
    stop: &AtomicBool,
) -> io::Result<SourceCopy> {
    let mut c = SourceCopy {
        job: job.to_owned(),
        machine: machine.to_owned(),
        name: machine_name(machine).to_owned(),
        ..Default::default()
    };
    let (mut index, mut backups) = (false, false);
    for e in list_files(place, &join(folder, "current"), &|| {
        stop.load(Ordering::Relaxed)
    })? {
        c.files += 1;
        c.bytes += e.size;
        // (The index is written again before each run: it says nothing of what was
        // copied last.)
        if e.path == READABLE_INDEX {
            index = true;
        } else {
            c.newest = c.newest.max(e.modified);
        }
        backups |= e.path.ends_with(SITE_BACKUP);
    }
    c.kind = match Part::of(job) {
        Some(p) => p.name(),
        None if index => LIBRARY_JOB,
        None if backups => SITE_JOB,
        None => "other",
    };
    if stop.load(Ordering::Relaxed) {
        return Err(stopped());
    }
    c.days = days(place, folder)?;
    Ok(c)
}

/// Whether a backup's name says it was made further ahead of now (`now_s`, seconds from
/// 1970) than any local time can be: the clock of the machine that made it was wrong then.
/// Such a one is taken only when there is no other. (The name's time is the maker's local
/// time: up to 14 h ahead of this clock's, and a day and two hours allowed on top, as the
/// Site Manager allows when it names and removes its backups.)
fn far_ahead(stamp: &str, now_s: i64) -> bool {
    stamp_secs(stamp) - now_s > 40 * 3600
}

/// The room left free on the disk of the folder a site's backup is fetched into (bytes).
const BACKUP_KEEPS_FREE: u64 = 256 << 20;

/// The newest backup of a site in the copy of the Site Manager whose folder is `machine`
/// (as of the end of the day `as_of`; `None`: now) fetched into the folder `into`: its
/// file there. One already there as it is in the copy isn't fetched again. The file is
/// sealed with the site backup's passphrase as it was made.
pub fn site_backup(
    storage: &Arc<Storage>,
    at: &Where,
    machine: &str,
    as_of: Option<&str>,
    into: &Path,
    stop: &Arc<AtomicBool>,
) -> io::Result<PathBuf> {
    let halted = || stop.load(Ordering::Relaxed);
    let base = at.plan(machine.to_owned()).job_path(SITE_JOB);
    let now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    with_place(
        storage,
        &at.location,
        stop,
        |_| None,
        |place, limit| {
            let newest = restore::copy_as_of(place, &base, as_of, &halted)?
                .into_iter()
                .filter(|(p, _)| !p.contains('/') && p.ends_with(SITE_BACKUP))
                .max_by_key(|(p, v)| {
                    let made = made(p);
                    (!far_ahead(&made.0, now_s), made, v.modified, p.clone())
                });
            let Some((name, v)) = newest else {
                return Err(Code::NotFound.io(format_args!("no site backup at {base}")));
            };
            idn_rclone::path::check_here(&name)?;
            std::fs::create_dir_all(into)?;
            let mut to = under(into, &name);
            if let Ok(m) = std::fs::metadata(&to) {
                if m.len() == v.size {
                    return Ok(to);
                }
                to = under(into, &restore::beside(into, &name));
            }
            let room = |need: u64| {
                restore::room_for(into, need, BACKUP_KEEPS_FREE)
                    .map_err(|e| io::Error::new(io::ErrorKind::StorageFull, e))
            };
            room(v.size)?;
            let mut beyond = restore::Beyond::new(v.size);
            let mut here = 0;
            restore::fetch(
                place,
                &join(&base, &v.at),
                into,
                &to,
                v.size,
                v.modified,
                &mut |n| {
                    here += n as u64;
                    beyond.came(here, &room)?;
                    if wait_unless_stopped(limit.owe(n as u64), stop) {
                        Ok(())
                    } else {
                        Err(stopped())
                    }
                },
            )?;
            Ok(to)
        },
    )
}

/// Whether what a restore brings fits here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// Bytes the restore fetches.
    pub need: u64,
    /// Bytes free on the disk of its folder; `None`: not known.
    pub free: Option<u64>,
    /// Bytes left free there.
    pub keep_free: u64,
}

impl Room {
    /// Of a restore of `need` bytes into `target`.
    pub fn of(target: &Path, need: u64, keep_free: u64) -> Room {
        Room {
            need,
            free: restore::free_for(target),
            keep_free,
        }
    }

    /// Whether it fits (also when what is free isn't known).
    pub fn fits(&self) -> bool {
        self.need == 0
            || self
                .free
                .is_none_or(|f| f >= self.need.saturating_add(self.keep_free))
    }

    /// `{"need", "free", "keep_free", "fits"}`.
    pub fn to_json(&self) -> Value {
        json!({"need": self.need, "free": self.free, "keep_free": self.keep_free,
            "fits": self.fits()})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_common::testing::TempDir;

    fn put(dir: &Path, rel: &str, body: &[u8]) {
        idn_common::testing::put_file(dir, rel, body, None);
    }

    fn at(dest: &Path, storage: &Storage) -> Where {
        let v = json!({"remote": {"kind": "folder", "path": dest.to_string_lossy()}});
        Where::parse(&v, storage).unwrap()
    }

    #[test]
    fn the_copies_of_a_destination_are_listed_with_nothing_here() {
        let d = TempDir::new("idn-cloud-sources");
        let dest = d.join("dest");
        put(
            &dest,
            "IDN/site/Office (aa11bb)/current/site-backup-o-1-20300102-030405.idnsite",
            b"12345",
        );
        put(
            &dest,
            "IDN/library/Stage PC (3fa9c1)/current/a/film.mp4",
            b"1234",
        );
        put(
            &dest,
            "IDN/library/Stage PC (3fa9c1)/current/.library/index-readable.json",
            b"{\"items\": []}",
        );
        put(
            &dest,
            "IDN/library/Stage PC (3fa9c1)/removed/2030-01-04/030405/a/old.mp4",
            b"1",
        );
        put(
            &dest,
            "IDN/settings-desk/Stage PC (3fa9c1)/current/x.json",
            b"{}",
        );
        // What older versions kept beside the copies, and a machine with no copy yet.
        put(&dest, "IDN/sync/x/current/a", b"1");
        std::fs::create_dir_all(dest.join("IDN/library/Lobby")).unwrap();
        let (stop, storage) = (Arc::<AtomicBool>::default(), Storage::at(&d.join("state")));
        let mut told = 0;
        let l = list(
            &storage,
            &at(&dest, &storage),
            &Only::default(),
            &stop,
            &mut |_, of, _| told = of,
        )
        .unwrap();
        assert_eq!(told, 3);
        let kinds: Vec<_> = l
            .iter()
            .map(|c| (c.job.as_str(), c.name.as_str(), c.kind))
            .collect();
        assert_eq!(
            kinds,
            [
                ("library", "Stage PC", "library"),
                ("settings-desk", "Stage PC", "settings"),
                ("site", "Office", "site"),
            ]
        );
        assert_eq!((l[0].files, l[0].bytes), (2, 4 + 13));
        assert_eq!(l[0].days, ["2030-01-03"]);
        assert!(l[0].newest > 0);
        assert_eq!(l[0].to_json()["machine"], "Stage PC (3fa9c1)");
        // A destination that isn't there is said.
        assert!(
            list(
                &storage,
                &at(&d.join("elsewhere"), &storage),
                &Only::default(),
                &stop,
                &mut |_, _, _| {}
            )
            .is_err()
        );
        // Told to stop: nothing said to be all there is.
        stop.store(true, Ordering::Relaxed);
        assert!(
            list(
                &storage,
                &at(&dest, &storage),
                &Only::default(),
                &stop,
                &mut |_, _, _| {}
            )
            .is_err()
        );
    }

    #[test]
    fn the_newest_backup_of_a_site_is_fetched() {
        let d = TempDir::new("idn-cloud-sources-site");
        let dest = d.join("dest");
        let of = |n: &str| format!("IDN/site/Office (aa11bb)/current/{n}");
        put(
            &dest,
            &of("site-backup-o-1-20300102-030405.idnsite"),
            b"newest",
        );
        put(
            &dest,
            &of("site-backup-o-1-20300101-030405.idnsite"),
            b"old",
        );
        put(
            &dest,
            &of("site-backup-o-1-20300101-030405-2.idnsite"),
            b"x",
        );
        put(&dest, &of("notes.txt"), b"x");
        let (stop, storage) = (Arc::<AtomicBool>::default(), Storage::at(&d.join("state")));
        let get = |from: &str| {
            site_backup(
                &storage,
                &at(&dest, &storage),
                from,
                None,
                &d.join("backups"),
                &stop,
            )
        };
        let f = get("Office (aa11bb)").unwrap();
        assert!(f.ends_with("site-backup-o-1-20300102-030405.idnsite"));
        assert_eq!(std::fs::read(&f).unwrap(), b"newest");
        assert_eq!(get("Office (aa11bb)").unwrap(), f, "not fetched twice");
        assert_eq!(
            get("Lobby (aa11bb)").unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn a_backup_from_a_clock_far_ahead_is_not_the_newest() {
        let now_s = 20_000 * 86_400;
        assert!(!far_ahead("20241004-000000", now_s));
        assert!(
            !far_ahead("20241005-150000", now_s),
            "a day ahead: time zones"
        );
        assert!(far_ahead("20241006-000000", now_s));
        assert!(far_ahead("20310101-000000", now_s));
        assert!(!far_ahead("", now_s), "a name without a time");
    }

    #[test]
    fn a_machines_name_is_read_from_its_folder() {
        assert_eq!(machine_name("Stage PC (3fa9c1)"), "Stage PC");
        assert_eq!(machine_name("Hall (left) (3fa9c1)"), "Hall (left)");
        assert_eq!(machine_name("Hall (left)"), "Hall (left)");
        assert_eq!(machine_name("box"), "box");
    }

    /// The sign-in is in no debug line and no error.
    #[test]
    fn a_sign_in_given_with_a_call_is_not_shown() {
        let d = TempDir::new("idn-cloud-where");
        let storage = Storage::at(&d);
        let v = json!({"remote": {"kind": "s3", "provider": "Minio",
            "endpoint": "http://s3.example.invalid:9000", "region": "us-east-1",
            "bucket": "copies", "path": "", "access_key": "AKIAEXAMPLEKEY7890",
            "secret_key": "s3-secret-example-0123456789"}, "folder": "Copies"});
        let w = Where::parse(&v, &storage).unwrap();
        assert_eq!(w.rules.folder, "Copies");
        assert!(!format!("{w:?}").contains("s3-secret-example"));
        assert!(
            Where::parse(&json!({}), &storage)
                .unwrap_err()
                .text
                .starts_with("location:")
        );
        let mut bad = v.clone();
        bad["folder"] = json!("../x");
        assert!(
            !Where::parse(&bad, &storage)
                .unwrap_err()
                .text
                .contains("secret")
        );
    }

    /// A location of the list by its id; a recovery file's, kept only when asked.
    #[test]
    fn a_location_and_a_recovery_file_name_the_place() {
        let d = TempDir::new("idn-cloud-where-recovery");
        let (old, new) = (Storage::at(&d.join("old")), Storage::at(&d.join("new")));
        let store = |name: &str| {
            Location::new(
                name,
                Remote::from_json(&json!({"kind": "s3", "endpoint": "https://s3.lan",
                    "access_key": "AKIAEXAMPLEKEY7890", "secret_key": "s3-secret-example",
                    "bucket": "copies"}))
                .unwrap(),
                Scope::Site,
                "5M",
            )
            .unwrap()
        };
        let (a, b) = (store("Store"), store("Other"));
        old.locations().add(a.clone()).unwrap();
        old.locations().add(b.clone()).unwrap();
        let w = Where::parse(&json!({"location": a.id, "folder": "Copies"}), &old).unwrap();
        assert_eq!((&w.location, w.rules.folder.as_str()), (&a, "Copies"));
        let unknown = Where::parse(&json!({"location": a.id}), &new);
        assert_eq!(unknown.unwrap_err().code, Code::NotFound);
        let file = recovery::export(old.locations(), "a long passphrase").unwrap();
        let mut v = json!({"recovery": idn_common::text::base64(&file),
            "passphrase": "a long passphrase"});
        // Which one must be said; then it is the one, with its id.
        let e = Where::parse(&v, &new).unwrap_err();
        assert!(e.text.contains("Store") && e.text.contains("Other"), "{e}");
        v["name"] = json!("store");
        let w = Where::parse(&v, &new).unwrap();
        assert_eq!(w.location, a);
        let shown = format!("{w:?}");
        assert!(!shown.contains("a long passphrase") && !shown.contains("s3-secret-example"));
        assert!(new.locations().is_empty(), "not kept unless asked");
        v["keep"] = json!(true);
        Where::parse(&v, &new).unwrap();
        assert_eq!(new.locations().get(&b.id).unwrap(), b);
        v["passphrase"] = json!("another passphrase");
        let e = Where::parse(&v, &new).unwrap_err();
        assert!(!e.text.contains("another passphrase"), "{e}");
        assert_eq!(e.code, Code::CodeWrong);
        assert!(Where::parse(&json!({"location": a.id, "remote": {}}), &new).is_err());
    }

    /// A raw rclone remote is refused to a caller that may not name one, typed in or out of a
    /// recovery file.
    #[test]
    fn a_caller_names_only_the_places_it_may() {
        let d = TempDir::new("idn-cloud-where-allowed");
        let (old, new) = (Storage::at(&d.join("old")), Storage::at(&d.join("new")));
        let remote = |v: Value| Remote::from_json(&v).unwrap();
        let raw = json!({"kind": "rclone", "fs": ":sftp,host=h,user=u,pass=raw-pass-1:x"});
        let folder = json!({"kind": "folder", "path": d.join("dest").to_string_lossy()});
        let at = |v: &Value| Where::parse_allowed(v, &new, &Allowed::NO_RAW);
        let e = at(&json!({ "remote": raw })).unwrap_err();
        assert!(
            e.text.starts_with("remote:") && !e.text.contains("raw-pass-1"),
            "{e}"
        );
        assert_eq!(e.code, Code::NotAllowed);
        assert!(Where::parse(&json!({ "remote": raw }), &new).is_ok());
        at(&json!({ "remote": folder })).unwrap();
        for (name, r) in [("Raw", raw), ("Disk", folder)] {
            let here = Scope::Machine(THIS_MACHINE.into());
            let l = Location::new(name, remote(r), here, "").unwrap();
            old.locations().add(l).unwrap();
        }
        let file = recovery::export(old.locations(), "a long passphrase").unwrap();
        let mut v = json!({"recovery": idn_common::text::base64(&file),
            "passphrase": "a long passphrase", "name": "Raw"});
        assert!(at(&v).is_err());
        v["name"] = json!("Disk");
        at(&v).unwrap();
        v["keep"] = json!(true);
        assert!(at(&v).is_err());
        assert!(new.locations().is_empty());
    }

    #[test]
    fn what_doesnt_fit_is_known_before() {
        let room = |need, free| Room {
            need,
            free,
            keep_free: 10,
        };
        assert!(room(5, Some(15)).fits() && !room(6, Some(15)).fits());
        assert!(room(0, Some(0)).fits() && room(6, None).fits());
    }
}
