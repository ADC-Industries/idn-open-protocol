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

use crate::asker::Asker;
use crate::refused::{Code, Refusal};
use idn_cloud::{Folder, Job};
use idn_common::fsutil::{Unread, read_or_busy};
use idn_common::offlimits::{OffLimits, followed, off_limits};
use idn_common::sync::LockOk as _;
use idn_open_protocol::diag::Owner;
use idn_open_protocol::node::folders::OwnFolder;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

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
    /// Whose program told it: another account's folder must be that account's. One kept with
    /// no word of whose it was, or one that isn't understood, is `Other(None)`: known by its
    /// name, but not used until a program tells it again. (It was taken for the Node's own.)
    teller: Asker,
}

/// Said in [`FOLDERS_FILE`] of a folder the Node's own account told (another account: its
/// [`Owner::to_text`]).
const OWN: &str = "own";

/// Who told a folder, as kept.
fn teller_of(kept: &Value) -> Asker {
    match kept.as_str() {
        Some(OWN) => Asker::Own,
        Some(text) => Asker::Other(Owner::parse(text)),
        None => Asker::Other(None),
    }
}

impl One {
    /// Whether it is passed over at `now`: not there, and not told for long.
    fn left(&self, now: u64, state: &Path) -> bool {
        now.saturating_sub(self.told_at) >= UNTOLD_AFTER && !here(self, state).is_there()
    }

    /// Whether the folder is still one the Node may read and write for the program that told
    /// it. (Its program's account may have put a link in its place since, which led the Node
    /// to files of another's.)
    fn may_be_used(&self, state: &Path) -> Result<(), Refusal> {
        may_be_used(&self.folder.path, state)?;
        if self.teller == Asker::Other(None) {
            return Err(Code::NotAllowed.why(NOT_KNOWN_WHOSE));
        }
        if !self.teller.may_name(&self.folder.path) {
            return Err(Code::NotAllowed.why(NOT_ITS_OWN));
        }
        Ok(())
    }
}

/// Said of a folder that a program of another account than the Node's named.
const NOT_ITS_OWN: &str = "not a folder of the account the program runs as (the Node runs as \
                           another, and reads and writes no other folder for it)";

/// Said of a folder kept with no word of whose program told it.
const NOT_KNOWN_WHOSE: &str = "not known whose program told of it: start the program it is of \
                               once, with this Node";

/// The folders told.
pub(super) struct Told {
    state: PathBuf,
    list: Mutex<Vec<One>>,
    /// Whether [`FOLDERS_FILE`] couldn't be read: those kept aren't known, and none is taken
    /// until they are. Locked after `list`.
    unread: Mutex<Unread>,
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

/// Whether the Node may read or write the folder `p` for a program, looked at as it is named
/// and as it really is (a link leads elsewhere): never its own state folder `state`, nor one
/// of the system's. The one check, asked when a folder is told, when a restore names one, and
/// again just before a told one is copied or restored into.
fn may_be_used(p: &Path, state: &Path) -> Result<(), Refusal> {
    match off_limits(p, &[state.to_owned()]) {
        Some(OffLimits::KeptOut) => Err(Code::NotAllowed
            .why("the Node's own folder, or one in or around it, is never copied or restored")),
        Some(OffLimits::System) => {
            Err("a folder of the system: name the program's own folder in it".into())
        }
        None => Ok(()),
    }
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
        may_be_used(to, &self.state)?;
        let real = followed(to);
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
            .any(|o| around(&o.folder.path) && here(o, &self.state).is_there())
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
        let (list, unread) = Unread::start(Told::read(state));
        Told {
            state: state.to_owned(),
            list: Mutex::new(list),
            unread: Mutex::new(unread),
        }
    }

    /// The list; a file that couldn't be read is tried again now and then.
    fn look(&self) -> MutexGuard<'_, Vec<One>> {
        let mut list = self.list.lock_ok();
        if let Some(kept) = self.unread.lock_ok().look(|| Told::read(&self.state)) {
            *list = kept;
        }
        list
    }

    /// Whether those kept can't be read now.
    pub(super) fn unread(&self) -> bool {
        let _list = self.look();
        self.unread.lock_ok().is()
    }

    /// Those kept in the Node's folder `state`; `Err` ([`Code::Busy`]): they can't be read
    /// now, and the file stays.
    fn read(state: &Path) -> Result<Option<Vec<One>>, Refusal> {
        let v = read_or_busy(
            &state.join(FOLDERS_FILE),
            |why| idn_open_protocol::log::log(&format!("cloud backup: {FOLDERS_FILE}: {why}")),
            |b| serde_json::from_slice::<Value>(b).ok(),
        )?;
        let v = v.unwrap_or_default();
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
                teller: teller_of(&o["owner"]),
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
        Ok(Some(list))
    }

    fn save(&self, list: &[One]) -> std::io::Result<()> {
        let v: Vec<Value> = list
            .iter()
            .map(|o| {
                let mut v = json!({"name": o.name, "told_as": o.folder.name,
                    "path": o.folder.path.to_string_lossy(), "leave_out": o.folder.leave_out,
                    "told_at": o.told_at});
                match &o.teller {
                    Asker::Own => v["owner"] = json!(OWN),
                    Asker::Other(Some(owner)) => v["owner"] = json!(owner.to_text()),
                    Asker::Other(None) => {}
                }
                v
            })
            .collect();
        idn_common::fsutil::write_private(
            &self.state.join(FOLDERS_FILE),
            json!(v).to_string().as_bytes(),
        )
    }

    /// `folders`, told by a program of `asker`, taken in and kept: whether what is kept
    /// changed. An error (none of them is taken then) says why.
    pub(super) fn take(&self, folders: Vec<OwnFolder>, asker: &Asker) -> Result<bool, Refusal> {
        self.take_at(folders, asker, idn_common::epoch::secs())
    }

    /// Whether a restore may write into the folder told whose copy is the job `name` (any
    /// other job: yes), looked at just before it does.
    pub(super) fn may_restore(&self, name: &str) -> Result<(), Refusal> {
        let list = self.look();
        let one = list.iter().find(|o| o.name == name).cloned();
        drop(list);
        one.map_or(Ok(()), |o| o.may_be_used(&self.state))
    }

    /// [`Told::take`] at `now`.
    fn take_at(&self, folders: Vec<OwnFolder>, asker: &Asker, now: u64) -> Result<bool, Refusal> {
        for f in &folders {
            if let Some(why) = refused(f, &self.state) {
                return Err(format!("{}: {why}", f.name).into());
            }
            let named = |r: Refusal| r.said(|why| format!("{}: {why}", f.name));
            may_be_used(&f.path, &self.state).map_err(named)?;
            if !asker.may_name(&f.path) {
                return Err(named(Code::NotAllowed.why(NOT_ITS_OWN)));
            }
        }
        let mut kept = self.list.lock_ok();
        if let Some(read) = self.unread.lock_ok().again(|| Told::read(&self.state))? {
            *kept = read;
        }
        let mut list = kept.clone();
        for f in folders {
            let known = list
                .iter_mut()
                .find(|o| o.folder.name == f.name && o.folder.path == f.path);
            if let Some(o) = known {
                o.folder = f;
                o.teller.clone_from(asker);
                // (Also when the clock was set back since.)
                if now.abs_diff(o.told_at) >= TOLD_STEP {
                    o.told_at = now;
                }
                continue;
            }
            if list.len() >= FOLDERS_MOST {
                let gone = list.iter().position(|o| !here(o, &self.state).is_there());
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
                teller: asker.clone(),
            });
        }
        if list == *kept {
            return Ok(false);
        }
        self.save(&list)?;
        *kept = list;
        Ok(true)
    }

    /// Those [`Told::folders`] gives, as a program tells them, each under the name its copy
    /// has.
    pub(super) fn as_told(&self) -> Vec<OwnFolder> {
        let now = idn_common::epoch::secs();
        let list = self.look();
        list.iter()
            .filter(|o| !o.left(now, &self.state) && barred(o, &self.state).is_none())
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
        let list = self.look();
        list.iter()
            .filter(|o| !o.left(now, &self.state))
            .map(|o| here(o, &self.state))
            .collect()
    }
}

/// Why the folder `o`, there now, isn't copied ([`One::may_be_used`]).
fn barred(o: &One, state: &Path) -> Option<String> {
    let why = o.may_be_used(state).err()?;
    o.folder.path.exists().then_some(why.text)
}

/// `o` as the runner takes it: with why in place of a copy when it may not be used (looked at
/// at each of the runner's looks).
fn here(o: &One, state: &Path) -> Folder {
    let mut f = Folder::of_program(&o.name, o.folder.path.clone(), &o.folder.leave_out)
        // (Checked when it was taken in.)
        .unwrap_or_else(|| Folder::none(idn_cloud::Part::Recordings, "not a folder to copy"));
    if let Some(why) = barred(o, state) {
        f.note = why;
    }
    f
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
        assert_eq!(t.take(vec![desk(&one)], &Asker::Own), Ok(true));
        assert_eq!(t.take(vec![desk(&one)], &Asker::Own), Ok(false));
        // Another folder of the same name (moved in the settings, or a second desk): both.
        assert_eq!(t.take(vec![desk(&two)], &Asker::Own), Ok(true));
        let all = [
            ("recordings-desk".to_owned(), one.clone()),
            ("recordings-desk-2".to_owned(), two.clone()),
        ];
        assert_eq!(names(&t), all);
        assert_eq!(t.take(vec![desk(&two), desk(&one)], &Asker::Own), Ok(false));
        // Kept, with what is left out.
        let again = Told::load(&state);
        assert_eq!(names(&again), all);
        let rules = &again.folders()[0].job.exclude;
        assert!(rules.iter().any(|r| r == "edit.*.lock"), "{rules:?}");
        assert!(rules.iter().any(|r| r == "*.part"), "{rules:?}");
    }

    /// While the folders kept can't be read (a folder where the file is) none is taken and
    /// the file stays; readable again, they are known.
    #[test]
    fn no_folder_is_taken_while_those_kept_cant_be_read() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-unread");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let (one, two) = (d.join("one"), d.join("two"));
        let desk = |p: &Path| OwnFolder::recordings("desk", p);
        assert_eq!(
            Told::load(&state).take(vec![desk(&one)], &Asker::Own),
            Ok(true)
        );
        let file = state.join(FOLDERS_FILE);
        let bytes = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        let t = Told::load(&state);
        assert_eq!(
            t.take(vec![desk(&two)], &Asker::Own).unwrap_err().code,
            Code::Busy
        );
        assert!(t.unread() && file.is_dir());
        std::fs::remove_dir(&file).unwrap();
        std::fs::write(&file, bytes).unwrap();
        assert_eq!(t.take(vec![desk(&two)], &Asker::Own), Ok(true));
        assert_eq!(names(&t).len(), 2);
    }

    /// A folder kept with no word of whose program told it, or one that can't be read, isn't
    /// taken for the Node's own: neither copied nor restored into until it is told again. Its
    /// name stays its own.
    #[test]
    fn a_folder_kept_without_its_owner_waits_to_be_told_again() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-no-owner");
        let (state, rec) = (d.join("node"), d.join("rec"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&rec).unwrap();
        let desk = || vec![OwnFolder::recordings("desk", &rec)];
        assert_eq!(Told::load(&state).take(desk(), &Asker::Own), Ok(true));
        let file = state.join(FOLDERS_FILE);
        let kept: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(kept[0]["owner"], OWN);
        assert!(Told::load(&state).folders()[0].is_there());
        for owner in [Value::Null, json!(""), json!("someone"), json!(7)] {
            let mut v = kept.clone();
            v[0]["owner"] = owner.clone();
            if owner.is_null() {
                v[0].as_object_mut().unwrap().remove("owner");
            }
            std::fs::write(&file, v.to_string()).unwrap();
            let t = Told::load(&state);
            let f = t.folders();
            assert!(!f[0].is_there() && !f[0].note.is_empty(), "{owner}");
            assert!(t.as_told().is_empty() && t.may_restore("recordings-desk").is_err());
            assert_eq!(t.take(desk(), &Asker::Own), Ok(true));
            assert_eq!(names(&t), [("recordings-desk".to_owned(), rec.clone())]);
            assert!(t.folders()[0].is_there() && t.may_restore("recordings-desk").is_ok());
        }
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
            assert_eq!(t.take(vec![told(folder)], &Asker::Own), Ok(true));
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
        assert_eq!(
            t.take(vec![told("two")], &Asker::Own),
            Ok(false),
            "known by its path"
        );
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
            let e = t.take(
                vec![named("recordings-desk", ok.clone()), bad.clone()],
                &Asker::Own,
            );
            assert!(e.is_err(), "{bad:?}");
        }
        assert!(t.folders().is_empty());
        assert!(!state.join(FOLDERS_FILE).exists());
    }

    /// A link to the Node's own folder or the system's is refused as they are; one put in the
    /// folder's place later stops its copy. Another account tells only folders of its own.
    #[cfg(unix)]
    #[test]
    fn a_link_out_of_a_told_folder_isnt_followed() {
        let d = idn_common::testing::TempDir::new("idn-node-cloud-told-links");
        let state = d.join("node");
        std::fs::create_dir_all(&state).unwrap();
        let t = Told::load(&state);
        let desk = |p: &Path| vec![OwnFolder::recordings("desk", p)];
        let link = |to: &Path, at: &str| {
            let at = d.join(at);
            std::os::unix::fs::symlink(to, &at).unwrap();
            at
        };
        assert!(t.take(desk(Path::new("/etc/desk")), &Asker::Own).is_err());
        let own = link(&state, "own");
        let e = t.take(desk(&own), &Asker::Own).unwrap_err();
        assert_eq!(e.code, Code::NotAllowed, "{e}");
        let etc = link(Path::new("/etc"), "etc");
        assert!(t.take(desk(&etc.join("desk")), &Asker::Own).is_err());
        assert!(t.folders().is_empty());

        let mine = crate::asker::tests::this_account(d.path());
        let rec = d.join("rec");
        std::fs::create_dir_all(&rec).unwrap();
        let e = t.take(desk(&rec), &Asker::Other(None)).unwrap_err();
        assert_eq!(e.code, Code::NotAllowed, "{e}");
        assert_eq!(t.take(desk(&rec), &mine), Ok(true));
        assert!(t.folders()[0].is_there() && t.may_restore("recordings-desk").is_ok());
        // Kept with whose it is.
        let t = Told::load(&state);
        std::fs::remove_dir(&rec).unwrap();
        link(&state, "rec");
        assert!(!t.folders()[0].is_there() && !t.folders()[0].note.is_empty());
        assert!(t.as_told().is_empty() && t.may_restore("recordings-desk").is_err());
        if let Asker::Other(Some(Owner::Uid(1..))) = mine {
            std::fs::remove_file(&rec).unwrap();
            link(Path::new("/var/log"), "rec");
            assert!(!t.folders()[0].is_there());
            assert!(t.may_restore("recordings-desk").is_err());
        }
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
        t.take(vec![OwnFolder::recordings("desk", &desk)], &Asker::Own)
            .unwrap();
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
        t.take_at([desk(&gone), desk(&there)].concat(), &Asker::Own, start)
            .unwrap();
        let names = |t: &Told, now: u64| -> Vec<String> {
            t.folders_at(now).into_iter().map(|f| f.job.name).collect()
        };
        let (one, two) = ("recordings-desk", "recordings-desk-2");
        assert_eq!(names(&t, start + UNTOLD_AFTER - 1), [one, two]);
        // (The one that is there is copied, told or not.)
        assert_eq!(names(&t, start + UNTOLD_AFTER), [two]);
        // Told within the day: not kept again. Later: kept, over a restart too.
        assert_eq!(t.take_at(desk(&gone), &Asker::Own, start + 3600), Ok(false));
        assert_eq!(
            t.take_at(desk(&gone), &Asker::Own, start + TOLD_STEP),
            Ok(true)
        );
        let t = Told::load(&state);
        assert_eq!(names(&t, start + UNTOLD_AFTER), [one, two]);
        let late = start + 2 * UNTOLD_AFTER;
        assert_eq!(names(&t, late), [two]);
        // Its name stays its own.
        t.take_at(desk(&d.join("new")), &Asker::Own, late).unwrap();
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
            t.take(
                vec![OwnFolder::recordings(&format!("p{n}"), p)],
                &Asker::Own,
            )
            .unwrap();
        }
        let more = || vec![OwnFolder::recordings("more", d.join("more"))];
        assert!(
            t.take(more(), &Asker::Own)
                .unwrap_err()
                .text
                .contains("too many")
        );
        std::fs::remove_dir(d.join("rec3")).unwrap();
        t.take(more(), &Asker::Own).unwrap();
        let names: Vec<String> = names(&t).into_iter().map(|n| n.0).collect();
        assert_eq!(names.len(), FOLDERS_MOST);
        assert!(!names.contains(&"recordings-p3".to_owned()));
    }
}
