//! The folders this machine's programs have for the cloud backup, as they told the Node
//! (the `folders` request, [`idn_open_protocol::node::folders`]): kept in the Node's state
//! folder ([`FOLDERS_FILE`]), so they are copied while the program doesn't run too.
//!
//! A folder keeps its name for good: a program that says another one under a name it (or
//! another of its kind: a second desk) has used gets the next (`recordings-desk-2`), and
//! the one before goes on being copied. Else two folders would take turns in one copy, each
//! moving the other's files away.
//!
//! A folder that isn't there and that no program has told for [`UNTOLD_AFTER`] (the programs
//! tell theirs as they start and every hour) is passed over: else its job would stay in the
//! status for good, saying the folder isn't there. It is still known by its name, which no
//! other folder gets: told again, or there again, it goes on where it was.

use crate::refused::{Code, Refusal};
use idn_cloud::{Folder, Job};
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::folders::OwnFolder;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// The file they are kept in, in the Node's state folder.
pub(crate) const FOLDERS_FILE: &str = "cloud-folders.json";
/// The most folders kept: to take one more, one that isn't there any more is forgotten.
const FOLDERS_MOST: usize = 32;
/// A folder that isn't there is passed over once no program has told it for this long
/// (seconds): two weeks, so that one whose program runs on Sundays only isn't.
const UNTOLD_AFTER: u64 = 14 * 86_400;
/// When a folder was last told is kept again after this long (seconds), not at every word.
const TOLD_STEP: u64 = 86_400;
/// A folder's name and its rules, at most.
const NAME_MOST: usize = 40;
const RULES_MOST: usize = 32;
const RULE_MOST: usize = 200;

/// A folder told: the name its copy goes under, and what the program said.
#[derive(Debug, Clone, PartialEq, Eq)]
struct One {
    name: String,
    folder: OwnFolder,
    /// When a program last told it (Unix seconds, to [`TOLD_STEP`]).
    told_at: u64,
}

impl One {
    /// Whether it is passed over at `now`: not there, and not told for long.
    fn left(&self, now: u64) -> bool {
        now.saturating_sub(self.told_at) >= UNTOLD_AFTER && !here(self).is_there()
    }
}

/// The folders told.
pub(super) struct Told {
    state: PathBuf,
    list: Mutex<Vec<One>>,
}

/// Why `f` isn't taken: what isn't a program's own folder to copy, with this Node's rights
/// (a program is only as trusted as the operator's yes made it).
fn refused(f: &OwnFolder, state: &Path) -> Option<&'static str> {
    let letters = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
    if f.name.len() > NAME_MOST
        || !f.name.chars().all(letters)
        || Folder::of_program(&f.name, PathBuf::new(), &[]).is_none()
    {
        return Some("the name is recordings-… or settings-… (a-z, 0-9, -)");
    }
    let rule_ok =
        |r: &String| !r.is_empty() && r.len() <= RULE_MOST && !r.contains(char::is_control);
    if f.leave_out.len() > RULES_MOST || !f.leave_out.iter().all(rule_ok) {
        return Some("too many or too long rules of what to leave out");
    }
    let plain = f.path.is_absolute()
        && f.path.file_name().is_some()
        && !f.path.components().any(|c| c == Component::ParentDir);
    if !plain {
        return Some("a folder's full path is needed");
    }
    if idn_common::fsutil::on_network(&f.path) {
        return Some("a folder on another computer isn't this machine's to copy");
    }
    if f.path.starts_with(state) || state.starts_with(&f.path) {
        return Some("the Node's own folder, or one in or around it, is never copied");
    }
    None
}

/// Folders the system keeps its own files in, and those in them, which no program's own
/// folder is.
#[cfg(not(windows))]
const SYSTEM: &[&str] = &[
    "/bin",
    "/boot",
    "/dev",
    "/etc",
    "/lib",
    "/lib32",
    "/lib64",
    "/proc",
    "/run",
    "/sbin",
    "/sys",
    "/usr",
    "/System",
    "/Applications",
    "/private/etc",
];
/// Folders that others' folders lie in: one in them is a program's, they themselves not.
#[cfg(not(windows))]
const SHARED: &[&str] = &[
    "/home",
    "/media",
    "/mnt",
    "/opt",
    "/root",
    "/srv",
    "/tmp",
    "/var",
    "/var/lib",
    "/Library",
    "/Users",
    "/Volumes",
    "/private",
    "/private/var",
];

/// Whether the folder `p` is the system's, a person's whole home folder, or one many
/// programs' folders lie in.
fn of_the_system(p: &Path) -> bool {
    let env = |k: &str| {
        std::env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    #[cfg(not(windows))]
    {
        SYSTEM.iter().any(|s| p.starts_with(s))
            || SHARED.iter().any(|s| p == Path::new(s))
            || env("HOME").is_some_and(|h| p == h)
            || p.parent()
                .is_some_and(|up| up == Path::new("/home") || up == Path::new("/Users"))
    }
    #[cfg(windows)]
    {
        // (Names are the same in any case there.)
        let low = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        let p = low(p);
        let whole = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)"];
        let itself = ["ProgramData", "USERPROFILE", "APPDATA", "LOCALAPPDATA"];
        whole
            .iter()
            .filter_map(|k| env(k))
            .any(|s| p.starts_with(low(&s)))
            || itself.iter().filter_map(|k| env(k)).any(|s| p == low(&s))
            || env("USERPROFILE")
                .and_then(|h| h.parent().map(low))
                .is_some_and(|users| p == users || p.parent() == Some(users.as_path()))
    }
}

/// `p` with every link in the part of it that is there followed.
fn followed(p: &Path) -> PathBuf {
    for up in p.ancestors() {
        if let (Ok(real), Ok(rest)) = (up.canonicalize(), p.strip_prefix(up)) {
            return if rest.as_os_str().is_empty() {
                real
            } else {
                real.join(rest)
            };
        }
    }
    p.to_owned()
}

impl Told {
    /// The copy of a folder no program has told of here yet, the job `name`, to be restored
    /// into `to`: refused as a told one is, and for a folder of the system, one in or around
    /// the media folder `library`, or one in or around another program's.
    pub(super) fn not_told_yet(
        &self,
        name: &str,
        to: &Path,
        library: &Path,
    ) -> Result<Job, Refusal> {
        let one = OwnFolder {
            name: name.to_owned(),
            path: to.to_owned(),
            leave_out: Vec::new(),
        };
        if let Some(why) = refused(&one, &self.state) {
            return Err(why.into());
        }
        // (As named and as it really is: a link leads elsewhere.)
        let real = followed(to);
        let state = followed(&self.state);
        if real.starts_with(&state) || state.starts_with(&real) {
            return Err(Code::NotAllowed
                .why("the Node's own folder, or one in or around it, is never restored"));
        }
        if of_the_system(to) || of_the_system(&real) {
            return Err("a folder of the system: name the program's own folder in it".into());
        }
        let around = |other: &Path| {
            let other = followed(other);
            real.starts_with(&other) || other.starts_with(&real)
        };
        if around(library) {
            return Err("the media library is there: name another folder".into());
        }
        if self
            .list
            .lock_ok()
            .iter()
            .any(|o| around(&o.folder.path) && here(o).is_there())
        {
            return Err(Code::InUse.why("another program's folder is there: name another folder"));
        }
        if real.exists() && !real.is_dir() {
            return Err("a file is there, not a folder".into());
        }
        Folder::of_program(name, to.to_owned(), &[])
            .map(|f| f.job)
            .ok_or_else(|| "not a program's folder".into())
    }

    /// Those kept in the Node's folder `state`.
    pub(super) fn load(state: &Path) -> Told {
        let v: Value = idn_common::fsutil::load_json(&state.join(FOLDERS_FILE))
            .unwrap_or_else(|e| {
                idn_open_protocol::log::log(&format!("cloud backup: {FOLDERS_FILE}: {e}"));
                None
            })
            .unwrap_or_default();
        let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
        let list = v
            .as_array()
            .into_iter()
            .flatten()
            .map(|o| One {
                name: text(&o["name"]),
                folder: OwnFolder {
                    name: text(&o["told_as"]),
                    path: PathBuf::from(text(&o["path"])),
                    leave_out: o["leave_out"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(text)
                        .collect(),
                },
                told_at: o["told_at"].as_u64().unwrap_or(0),
            })
            .filter(|o| {
                let named = OwnFolder {
                    name: o.name.clone(),
                    ..o.folder.clone()
                };
                let why = refused(&o.folder, state).or_else(|| refused(&named, state));
                if let Some(why) = why {
                    idn_open_protocol::log::log(&format!(
                        "cloud backup: the folder {} ({:?}) is no longer copied until its program tells it again: {why}",
                        o.folder.path.display(),
                        o.name
                    ));
                }
                why.is_none()
            })
            .collect();
        Told {
            state: state.to_owned(),
            list: Mutex::new(list),
        }
    }

    fn save(&self, list: &[One]) -> std::io::Result<()> {
        let v: Vec<Value> = list
            .iter()
            .map(|o| {
                json!({"name": o.name, "told_as": o.folder.name,
                    "path": o.folder.path.to_string_lossy(), "leave_out": o.folder.leave_out,
                    "told_at": o.told_at})
            })
            .collect();
        idn_common::fsutil::write_private(
            &self.state.join(FOLDERS_FILE),
            json!(v).to_string().as_bytes(),
        )
    }

    /// `folders` taken in and kept: whether what is kept changed. An error (none of them is
    /// taken then) says why.
    pub(super) fn take(&self, folders: Vec<OwnFolder>) -> Result<bool, Refusal> {
        self.take_at(folders, idn_common::epoch::secs())
    }

    /// [`Told::take`] at `now`.
    fn take_at(&self, folders: Vec<OwnFolder>, now: u64) -> Result<bool, Refusal> {
        for f in &folders {
            if let Some(why) = refused(f, &self.state) {
                return Err(format!("{}: {why}", f.name).into());
            }
        }
        let mut kept = self.list.lock_ok();
        let mut list = kept.clone();
        for f in folders {
            let known = list
                .iter_mut()
                .find(|o| o.folder.name == f.name && o.folder.path == f.path);
            if let Some(o) = known {
                o.folder = f;
                // (Also when the clock was set back since.)
                if now.abs_diff(o.told_at) >= TOLD_STEP {
                    o.told_at = now;
                }
                continue;
            }
            if list.len() >= FOLDERS_MOST {
                let gone = list.iter().position(|o| !here(o).is_there());
                list.remove(
                    gone.ok_or_else(|| Code::TooMany.why("too many folders told already"))?,
                );
            }
            let taken = |n: &str| list.iter().any(|o| o.name == n);
            let mut name = f.name.clone();
            let mut n = 2;
            while taken(&name) {
                // (Within the length a name may have, or it is refused when it is read
                // again at the next start.)
                let end = format!("-{n}");
                let room = NAME_MOST - end.len();
                let base = f.name.get(..room).unwrap_or(&f.name);
                name = format!("{}{end}", base.trim_end_matches('-'));
                n += 1;
            }
            list.push(One {
                name,
                folder: f,
                told_at: now,
            });
        }
        if list == *kept {
            return Ok(false);
        }
        self.save(&list).map_err(|e| e.to_string())?;
        *kept = list;
        Ok(true)
    }

    /// Those [`Told::folders`] gives, as a program tells them, each under the name its copy
    /// has.
    pub(super) fn as_told(&self) -> Vec<OwnFolder> {
        let now = idn_common::epoch::secs();
        let list = self.list.lock_ok();
        list.iter()
            .filter(|o| !o.left(now))
            .map(|o| OwnFolder {
                name: o.name.clone(),
                ..o.folder.clone()
            })
            .collect()
    }

    /// Each as the runner takes it, but those passed over ([`UNTOLD_AFTER`]).
    pub(super) fn folders(&self) -> Vec<Folder> {
        self.folders_at(idn_common::epoch::secs())
    }

    /// [`Told::folders`] at `now`.
    fn folders_at(&self, now: u64) -> Vec<Folder> {
        let list = self.list.lock_ok();
        list.iter().filter(|o| !o.left(now)).map(here).collect()
    }
}

/// `o` as the runner takes it.
fn here(o: &One) -> Folder {
    Folder::of_program(&o.name, o.folder.path.clone(), &o.folder.leave_out)
        // (Checked when it was taken in.)
        .unwrap_or_else(|| Folder::none(idn_cloud::Part::Recordings, "not a folder to copy"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(t: &Told) -> Vec<(String, PathBuf)> {
        t.folders()
            .into_iter()
            .map(|f| (f.job.name, f.job.source))
            .collect()
    }

    #[test]
    fn each_folder_keeps_the_name_it_got() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-told");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let t = Told::load(&state);
        let (one, two) = (d.join("one"), d.join("two"));
        let desk = |p: &Path| OwnFolder::recordings("desk", p).without(&["edit.*.lock"]);
        assert_eq!(t.take(vec![desk(&one)]), Ok(true));
        assert_eq!(t.take(vec![desk(&one)]), Ok(false));
        // Another folder of the same name (moved in the settings, or a second desk): both.
        assert_eq!(t.take(vec![desk(&two)]), Ok(true));
        let all = [
            ("recordings-desk".to_owned(), one.clone()),
            ("recordings-desk-2".to_owned(), two.clone()),
        ];
        assert_eq!(names(&t), all);
        assert_eq!(t.take(vec![desk(&two), desk(&one)]), Ok(false));
        // Kept, with what is left out.
        let again = Told::load(&state);
        assert_eq!(names(&again), all);
        let rules = &again.folders()[0].job.exclude;
        assert!(rules.iter().any(|r| r == "edit.*.lock"), "{rules:?}");
        assert!(rules.iter().any(|r| r == "*.part"), "{rules:?}");
    }

    /// Folders told under one name as long as a name may be: each keeps the name it got over
    /// a restart.
    #[test]
    fn a_long_name_told_twice_is_kept() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-long");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let t = Told::load(&state);
        let long = format!("recordings-{}", "a".repeat(NAME_MOST - "recordings-".len()));
        let told = |folder: &str| OwnFolder {
            name: long.clone(),
            path: d.join(folder),
            leave_out: Vec::new(),
        };
        for folder in ["one", "two", "three"] {
            assert_eq!(t.take(vec![told(folder)]), Ok(true));
        }
        let all = names(&t);
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].0, long);
        assert!(
            all[1].0.ends_with("a-2") && all[2].0.ends_with("a-3"),
            "{all:?}"
        );
        assert!(all.iter().all(|(n, _)| n.len() == NAME_MOST), "{all:?}");
        assert_eq!(names(&Told::load(&state)), all);
        assert_eq!(t.take(vec![told("two")]), Ok(false), "known by its path");
    }

    #[test]
    fn what_isnt_a_programs_own_folder_is_refused() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-refused");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let t = Told::load(&state);
        let named = |name: &str, path: PathBuf| OwnFolder {
            name: name.into(),
            path,
            leave_out: Vec::new(),
        };
        let ok = d.join("rec");
        for bad in [
            named("library", ok.clone()),
            named("site", ok.clone()),
            named("recordings-", ok.clone()),
            named("recordings-../x", ok.clone()),
            named("recordings-desk", PathBuf::from("rec")),
            named("recordings-desk", d.join("a/../node")),
            named("recordings-desk", state.clone()),
            named("recordings-desk", state.join("sites")),
            named("recordings-desk", d.path().to_owned()),
        ] {
            // (With a good one beside it: none is taken.)
            let e = t.take(vec![named("recordings-desk", ok.clone()), bad.clone()]);
            assert!(e.is_err(), "{bad:?}");
        }
        assert!(t.folders().is_empty());
        assert!(!state.join(FOLDERS_FILE).exists());
    }

    #[test]
    fn a_folder_named_for_a_restore_is_a_programs_own() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-not-told");
        let (state, media) = (d.join("node"), d.join("media"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        let t = Told::load(&state);
        let desk = d.join("desk");
        std::fs::create_dir_all(&desk).unwrap();
        t.take(vec![OwnFolder::recordings("desk", &desk)]).unwrap();
        let to = |p: &Path| t.not_told_yet("settings-desk", p, &media);
        let ok = d.join("new/settings");
        assert_eq!(to(&ok).unwrap().source, ok);
        for bad in [
            state.join("x"),
            d.path().to_owned(),
            media.join("sub"),
            desk.join("sub"),
            PathBuf::from("settings"),
        ] {
            assert!(to(&bad).is_err(), "{bad:?}");
        }
        assert!(t.not_told_yet("library", &ok, &media).is_err());
        #[cfg(unix)]
        {
            for bad in ["/etc/desk", "/usr/share", "/home", "/home/ann", "/var/lib"] {
                assert!(to(Path::new(bad)).is_err(), "{bad}");
            }
            // A link to one that isn't.
            let link = d.join("link");
            std::os::unix::fs::symlink(&state, &link).unwrap();
            assert!(to(&link.join("x")).is_err());
        }
        assert_eq!(t.folders().len(), 1, "none is told by it");
    }

    /// A folder that isn't there leaves the list once no program tells it any more, and
    /// comes back under its name when told, or there, again.
    #[test]
    fn a_folder_gone_and_told_no_more_is_passed_over() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-untold");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let t = Told::load(&state);
        let (gone, there) = (d.join("gone"), d.join("there"));
        std::fs::create_dir_all(&there).unwrap();
        let desk = |p: &Path| vec![OwnFolder::recordings("desk", p)];
        let start = 1_000 * 86_400;
        t.take_at([desk(&gone), desk(&there)].concat(), start)
            .unwrap();
        let names = |t: &Told, now: u64| -> Vec<String> {
            t.folders_at(now).into_iter().map(|f| f.job.name).collect()
        };
        let (one, two) = ("recordings-desk", "recordings-desk-2");
        assert_eq!(names(&t, start + UNTOLD_AFTER - 1), [one, two]);
        // (The one that is there is copied, told or not.)
        assert_eq!(names(&t, start + UNTOLD_AFTER), [two]);
        // Told within the day: not kept again. Later: kept, over a restart too.
        assert_eq!(t.take_at(desk(&gone), start + 3600), Ok(false));
        assert_eq!(t.take_at(desk(&gone), start + TOLD_STEP), Ok(true));
        let t = Told::load(&state);
        assert_eq!(names(&t, start + UNTOLD_AFTER), [one, two]);
        let late = start + 2 * UNTOLD_AFTER;
        assert_eq!(names(&t, late), [two]);
        // Its name stays its own.
        t.take_at(desk(&d.join("new")), late).unwrap();
        assert_eq!(names(&t, late), [two, "recordings-desk-3"]);
        std::fs::create_dir_all(&gone).unwrap();
        assert_eq!(names(&t, late), [one, two, "recordings-desk-3"]);
    }

    #[test]
    fn a_folder_gone_makes_room() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-room");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let t = Told::load(&state);
        for n in 0..FOLDERS_MOST {
            let p = d.join(format!("rec{n}"));
            std::fs::create_dir_all(&p).unwrap();
            t.take(vec![OwnFolder::recordings(&format!("p{n}"), p)])
                .unwrap();
        }
        let more = || vec![OwnFolder::recordings("more", d.join("more"))];
        assert!(t.take(more()).unwrap_err().text.contains("too many"));
        std::fs::remove_dir(d.join("rec3")).unwrap();
        t.take(more()).unwrap();
        let names: Vec<String> = names(&t).into_iter().map(|n| n.0).collect();
        assert_eq!(names.len(), FOLDERS_MOST);
        assert!(!names.contains(&"recordings-p3".to_owned()));
    }
}
