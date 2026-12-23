//! The folders this machine's programs have for the cloud backup, as they told the Node
//! (the `folders` request, [`idn_open_protocol::node::folders`]): kept in the Node's state
//! folder ([`FOLDERS_FILE`]), so they are copied while the program doesn't run too.
//!
//! A folder keeps its name for good: a program that says another one under a name it (or
//! another of its kind: a second desk) has used gets the next (`recordings-desk-2`), and
//! the one before goes on being copied. Else two folders would take turns in one copy, each
//! moving the other's files away.

use idn_cloud::Folder;
use idn_common::sync::LockOk as _;
use idn_open_protocol::node::folders::OwnFolder;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// The file they are kept in, in the Node's state folder.
pub(crate) const FOLDERS_FILE: &str = "cloud-folders.json";
/// The most folders kept: to take one more, one that isn't there any more is forgotten.
const FOLDERS_MOST: usize = 32;
/// A folder's name and its rules, at most.
const NAME_MOST: usize = 40;
const RULES_MOST: usize = 32;
const RULE_MOST: usize = 200;

/// A folder told: the name its copy goes under, and what the program said.
#[derive(Debug, Clone, PartialEq, Eq)]
struct One {
    name: String,
    folder: OwnFolder,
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

impl Told {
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
            })
            .filter(|o| {
                let named = OwnFolder {
                    name: o.name.clone(),
                    ..o.folder.clone()
                };
                refused(&o.folder, state).is_none() && refused(&named, state).is_none()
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
                    "path": o.folder.path.to_string_lossy(), "leave_out": o.folder.leave_out})
            })
            .collect();
        idn_common::fsutil::write_private(
            &self.state.join(FOLDERS_FILE),
            json!(v).to_string().as_bytes(),
        )
    }

    /// `folders` taken in and kept: whether any is new or changed. An error (none of them
    /// is taken then) says why.
    pub(super) fn take(&self, folders: Vec<OwnFolder>) -> Result<bool, String> {
        for f in &folders {
            if let Some(why) = refused(f, &self.state) {
                return Err(format!("{}: {why}", f.name));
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
                continue;
            }
            if list.len() >= FOLDERS_MOST {
                let gone = list.iter().position(|o| !here(o).is_there());
                list.remove(gone.ok_or("too many folders told already")?);
            }
            let taken = |n: &str| list.iter().any(|o| o.name == n);
            let mut name = f.name.clone();
            let mut n = 2;
            while taken(&name) {
                name = format!("{}-{n}", f.name);
                n += 1;
            }
            list.push(One { name, folder: f });
        }
        if list == *kept {
            return Ok(false);
        }
        self.save(&list).map_err(|e| e.to_string())?;
        *kept = list;
        Ok(true)
    }

    /// Each as the runner takes it.
    pub(super) fn folders(&self) -> Vec<Folder> {
        self.list.lock_ok().iter().map(here).collect()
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
        assert!(t.take(more()).unwrap_err().contains("too many"));
        std::fs::remove_dir(d.join("rec3")).unwrap();
        t.take(more()).unwrap();
        let names: Vec<String> = names(&t).into_iter().map(|n| n.0).collect();
        assert_eq!(names.len(), FOLDERS_MOST);
        assert!(!names.contains(&"recordings-p3".to_owned()));
    }
}
