//! The folders of its own a program has for the machine's cloud backup
//! ([`Node::tell_folders`], idn-site-manager.md §SM.8.2): its recordings, the daily copies
//! of its settings. Only the program knows where they are (its settings say), so it tells
//! the Node, which keeps them and copies them when the site's backup is to
//! (`idn_cloud::folders`): also while the program doesn't run.
//!
//! The request (approved programs): `<folders><folder name path><leave_out>RULE</leave_out>…
//! </folder>…</folders>`.
//!
//! And restores of them, and of the media library, from a backup's destination onto this
//! machine ([`Node::restore`]).
//!
//! On the machine that runs its site's Site Manager the Node hands the folders to that one
//! ([`hand_over`]), which copies them with its own: it sends its own machine no plan.

use super::Node;
use crate::xml::Element;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// A program's folders are told again this long after the Node didn't take them (not
/// allowed yet, just gone)…
const AGAIN: Duration = Duration::from_secs(60);
/// …and this long after it did: a Node whose state was cleared since learns them too.
const STILL: Duration = Duration::from_secs(3600);

/// A restore's answer is waited for this long: the Node lists for 2 s before it answers.
const RESTORE_WAIT: Duration = Duration::from_secs(15);

/// A folder a program has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnFolder {
    /// `recordings-PROGRAM` or `settings-PROGRAM` (small letters, digits, `-`): its folder's
    /// name in the backup.
    pub name: String,
    /// Its full path, there yet or not.
    pub path: PathBuf,
    /// What in it isn't copied, beside files being written (`*.part`, `*.tmp`): rclone's
    /// filter rules.
    pub leave_out: Vec<String>,
}

impl OwnFolder {
    /// The recordings of `program`, in `path`.
    pub fn recordings(program: &str, path: impl Into<PathBuf>) -> OwnFolder {
        OwnFolder {
            name: format!("recordings-{program}"),
            path: path.into(),
            leave_out: Vec::new(),
        }
    }

    /// The daily copies of the settings `program` keeps in `dir`
    /// ([`idn_common::fsutil::keep_daily_settings_copies`]).
    pub fn settings(program: &str, dir: &Path) -> OwnFolder {
        OwnFolder {
            name: format!("settings-{program}"),
            path: dir.join(idn_common::fsutil::SETTINGS_BACKUPS),
            leave_out: Vec::new(),
        }
    }

    /// With `rules` left out too.
    pub fn without(mut self, rules: &[&str]) -> OwnFolder {
        self.leave_out.extend(rules.iter().map(|r| (*r).to_owned()));
        self
    }
}

/// The request that tells `folders`.
pub fn element(folders: &[OwnFolder]) -> Element {
    folders.iter().fold(Element::new("folders"), |e, f| {
        let one = Element::new("folder")
            .with_attr("name", &f.name)
            .with_attr("path", &f.path.to_string_lossy());
        e.with_child(f.leave_out.iter().fold(one, |one, rule| {
            one.with_child(Element::new("leave_out").with_text(rule))
        }))
    })
}

/// The folders a request tells.
pub fn from_element(e: &Element) -> Vec<OwnFolder> {
    e.children_named("folder")
        .map(|f| OwnFolder {
            name: f.attr("name").unwrap_or("").to_owned(),
            path: PathBuf::from(f.attr("path").unwrap_or("")),
            leave_out: f
                .children_named("leave_out")
                .map(|r| r.text.clone())
                .collect(),
        })
        .collect()
}

/// In a Site Manager's folder: the folders of the machine it runs on, as that machine's
/// Node hands them over ([`hand_over`]). None there: no program has told of any, or the
/// Node copies them itself.
pub const HOST_FOLDERS: &str = "host-folders.json";

/// `folders`, each under the name its copy has, handed to the Site Manager whose folder is
/// `dir`; none: what was handed over taken back. Whether that changed anything (a folder
/// `dir` that isn't there yet takes nothing).
pub fn hand_over(dir: &Path, folders: &[OwnFolder]) -> io::Result<bool> {
    let file = dir.join(HOST_FOLDERS);
    if folders.is_empty() {
        return match std::fs::remove_file(&file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        };
    }
    if !dir.is_dir() {
        return Ok(false);
    }
    // (A path that isn't text can't be told either.)
    let list: Vec<Value> = folders
        .iter()
        .filter_map(|f| {
            Some(json!({"name": f.name, "path": f.path.to_str()?, "leave_out": f.leave_out}))
        })
        .collect();
    let body = json!(list).to_string();
    if std::fs::read(&file).is_ok_and(|b| b == body.as_bytes()) {
        return Ok(false);
    }
    idn_common::fsutil::write_private(&file, body.as_bytes())?;
    Ok(true)
}

/// What was handed to the Site Manager whose folder is `dir` ([`hand_over`]); `None`:
/// nothing.
pub fn handed_over(dir: &Path) -> io::Result<Option<Vec<OwnFolder>>> {
    // (The Node's file: one that can't be read is left for it to write again.)
    let Some(v) = idn_common::fsutil::load_json_readonly::<Value>(&dir.join(HOST_FOLDERS))? else {
        return Ok(None);
    };
    let text = |v: &Value| v.as_str().unwrap_or("").to_owned();
    let list = v.as_array().into_iter().flatten().map(|f| OwnFolder {
        name: text(&f["name"]),
        path: PathBuf::from(text(&f["path"])),
        leave_out: f["leave_out"]
            .as_array()
            .into_iter()
            .flatten()
            .map(text)
            .collect(),
    });
    Ok(Some(list.collect()))
}

impl Node {
    /// What a backup's destination holds and a restore from it onto this machine, with no
    /// site needed (approved programs): `ask` has `"op"` (`sources`, `preview`, `start`,
    /// `first`, `stop`, `state`) and its fields (docs/MEDIA-API.md, "Restore onto a new
    /// machine"); the answer, `{"sources", "restore"}`, how each is going. A list that takes
    /// longer is told by `state`.
    pub fn restore(&self, ask: &serde_json::Value) -> io::Result<serde_json::Value> {
        let r = self.request_for(
            Element::new("restore").with_attr("json", &ask.to_string()),
            RESTORE_WAIT,
        )?;
        serde_json::from_str(r.attr("json").unwrap_or(""))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Tells the Node the folders this program has for the machine's cloud backup.
    pub fn tell_folders(&self, folders: &[OwnFolder]) -> io::Result<()> {
        self.request(element(folders)).map(drop)
    }

    /// [`Node::tell_folders`] on a thread of its own, now and as long as the connection is
    /// kept: a program waiting to be allowed is heard once it is. (A path that isn't text
    /// can't be told: left out.)
    pub fn keep_telling_folders(self: &Arc<Self>, folders: Vec<OwnFolder>) {
        let folders: Vec<OwnFolder> = folders
            .into_iter()
            .filter(|f| f.path.to_str().is_some())
            .collect();
        let me = Arc::downgrade(self);
        let told = std::thread::Builder::new()
            .name("idn-node-folders".into())
            .spawn(move || {
                let mut said = String::new();
                while let Some(node) = me.upgrade() {
                    let told = node.tell_folders(&folders);
                    drop(node);
                    // (Why not, said once: it is tried again.)
                    if let Err(e) = &told
                        && said != e.to_string()
                    {
                        said = e.to_string();
                        crate::log::log(&format!(
                            "the IDN Node wasn't told this program's folders to back up: {said}"
                        ));
                    }
                    std::thread::sleep(if told.is_ok() { STILL } else { AGAIN });
                }
            });
        if let Err(e) = told {
            crate::log::log(&format!("this program's folders to back up: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_are_read_back_as_told() {
        let folders = [
            OwnFolder::recordings("desk", "/srv/a & b/recordings").without(&["edit.*.lock"]),
            OwnFolder::settings("desk", Path::new("/srv/desk")),
        ];
        assert_eq!(folders[1].name, "settings-desk");
        assert!(folders[1].path.starts_with("/srv/desk"));
        let sent = crate::xml::parse(&element(&folders).to_xml()).unwrap();
        assert_eq!(from_element(&sent), folders);
        assert!(from_element(&Element::new("folders")).is_empty());
    }

    #[test]
    fn folders_handed_to_the_site_manager_are_read_back() {
        let d = idn_common::testing::TempDir::new("idn-host-folders");
        let folders = [
            OwnFolder::recordings("desk", "/srv/desk/recordings").without(&["edit.*.lock"]),
            OwnFolder::settings("desk", Path::new("/srv/desk")),
        ];
        // (Its folder not made yet: nothing is.)
        assert!(!hand_over(&d.join("site"), &folders).unwrap());
        assert!(!d.join("site").exists());
        assert_eq!(handed_over(&d).unwrap(), None);
        assert!(hand_over(&d, &folders).unwrap());
        assert!(!hand_over(&d, &folders).unwrap(), "the same again");
        assert_eq!(handed_over(&d).unwrap().unwrap(), folders);
        assert!(hand_over(&d, &[]).unwrap());
        assert!(!hand_over(&d, &[]).unwrap());
        assert_eq!(handed_over(&d).unwrap(), None);
    }
}
