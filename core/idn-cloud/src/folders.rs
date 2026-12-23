//! The folders a program has for the cloud copy ([`Folder`]), as it says them itself, and
//! which kinds of them the settings copy ([`Parts`]). A folder's kind is told by its job's
//! name ([`Part::of`]): `site`, `library`, `recordings-…`, `settings-…`.

use crate::Job;
use crate::backup::LIBRARY_JOB;
use crate::restore::REPLACED_DIR;
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;

/// The job of a site's backups.
pub const SITE_JOB: &str = "site";

/// A kind of folder, turned on and off in the settings by its name ([`Part::name`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// The site's backups.
    Site,
    /// A media library.
    Library,
    /// Recordings a program keeps in a folder of its own.
    Recordings,
    /// The daily copies a program keeps of its settings: they may hold sign-ins of its own
    /// (a stream's key), so they are copied only when asked for.
    Settings,
}

impl Part {
    pub const ALL: [Part; 4] = [Part::Site, Part::Library, Part::Recordings, Part::Settings];

    /// Its name in the settings.
    pub fn name(self) -> &'static str {
        match self {
            Part::Site => SITE_JOB,
            Part::Library => LIBRARY_JOB,
            Part::Recordings => "recordings",
            Part::Settings => "settings",
        }
    }

    /// The kind of the job named `job`; `None` for a name no kind has.
    pub fn of(job: &str) -> Option<Part> {
        Part::ALL.into_iter().find(|p| match p {
            Part::Site | Part::Library => job == p.name(),
            // (One per folder: `recordings-desk`.)
            Part::Recordings | Part::Settings => job
                .strip_prefix(p.name())
                .and_then(|r| r.strip_prefix('-'))
                .is_some_and(|r| !r.is_empty()),
        })
    }
}

/// Which kinds of folder are copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Parts {
    pub site: bool,
    pub library: bool,
    pub recordings: bool,
    pub settings: bool,
}

impl Default for Parts {
    /// All but the programs' settings ([`Part::Settings`]).
    fn default() -> Self {
        Parts {
            site: true,
            library: true,
            recordings: true,
            settings: false,
        }
    }
}

impl Parts {
    pub fn has(&self, part: Part) -> bool {
        match part {
            Part::Site => self.site,
            Part::Library => self.library,
            Part::Recordings => self.recordings,
            Part::Settings => self.settings,
        }
    }

    fn at(&mut self, part: Part) -> &mut bool {
        match part {
            Part::Site => &mut self.site,
            Part::Library => &mut self.library,
            Part::Recordings => &mut self.recordings,
            Part::Settings => &mut self.settings,
        }
    }

    /// The kinds `v` gives turned on or off (one not given, or `null`, stays); an error
    /// changes nothing.
    pub fn change(&mut self, v: &Value) -> Result<(), String> {
        let mut parts = *self;
        for p in Part::ALL {
            match &v[p.name()] {
                Value::Null => {}
                Value::Bool(on) => *parts.at(p) = *on,
                _ => return Err(format!("{}: true or false", p.name())),
            }
        }
        *self = parts;
        Ok(())
    }

    /// As kept, or as sent to a machine ([`Parts::put`]): one missing, or not a yes or no,
    /// is the default.
    pub fn kept(v: &Value) -> Parts {
        let mut parts = Parts::default();
        for p in Part::ALL {
            if let Some(on) = v[p.name()].as_bool() {
                *parts.at(p) = on;
            }
        }
        parts
    }

    /// Put into the object `v`.
    pub fn put(&self, v: &mut Value) {
        for p in Part::ALL {
            v[p.name()] = json!(self.has(p));
        }
    }
}

/// A folder a program has for the cloud copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub part: Part,
    pub job: Job,
    /// Why there is nothing to copy from it ("" there is): said in the status in place of a
    /// copy that would fail every night.
    pub note: String,
}

fn rules(l: &[&str]) -> Vec<String> {
    l.iter().map(|s| (*s).to_owned()).collect()
}

impl Folder {
    fn new(part: Part, name: &str, source: PathBuf, exclude: Vec<String>) -> Folder {
        Folder {
            part,
            job: Job {
                name: name.to_owned(),
                source,
                exclude,
            },
            note: String::new(),
        }
    }

    /// The folder of a site's backups, but one being written and what a restore put aside.
    pub fn site(source: PathBuf) -> Folder {
        let aside = format!("/{REPLACED_DIR}/**");
        Folder::new(Part::Site, SITE_JOB, source, rules(&["*.part", &aside]))
    }

    /// The folder of a media library ([`crate::library_exclude`] left out).
    pub fn library(source: PathBuf) -> Folder {
        Folder::new(
            Part::Library,
            LIBRARY_JOB,
            source,
            rules(&crate::library_exclude()),
        )
    }

    /// The folder `source` a program has as its job `name` (`recordings-…`, `settings-…`),
    /// but a file being written, what a restore put aside and what the program says itself
    /// (`leave_out`, rclone's filter rules). `None` for a name of neither kind.
    pub fn of_program(name: &str, source: PathBuf, leave_out: &[String]) -> Option<Folder> {
        let part = Part::of(name).filter(|p| matches!(p, Part::Recordings | Part::Settings))?;
        let aside = format!("/{REPLACED_DIR}/**");
        let mut exclude = rules(&["*.part", "*.tmp"]);
        exclude.extend(leave_out.iter().cloned());
        exclude.push(aside);
        Some(Folder::new(part, name, source, exclude))
    }

    /// No folder for `part`, and why: said under the part's name.
    pub fn none(part: Part, why: &str) -> Folder {
        Folder {
            note: why.to_owned(),
            ..Folder::new(part, part.name(), PathBuf::new(), Vec::new())
        }
    }

    /// Whether something may be copied from it now: `Err` why not. A folder that is there
    /// but can't be read is one to copy: its copy fails, and says why.
    fn there(&self) -> Result<(), String> {
        if !self.note.is_empty() {
            return Err(self.note.clone());
        }
        match std::fs::read_dir(&self.job.source) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(format!(
                "nothing to copy: {} isn't there",
                self.job.source.display()
            )),
            _ => Ok(()),
        }
    }

    /// Whether it is there.
    pub fn is_there(&self) -> bool {
        self.there().is_ok()
    }
}

/// What of `folders` is copied when `parts` are: the jobs, and the ones with nothing to
/// copy (each its job's name and why).
pub(crate) fn wanted(folders: Vec<Folder>, parts: &Parts) -> (Vec<Job>, Vec<(String, String)>) {
    let (mut jobs, mut notes) = (Vec::new(), Vec::new());
    for f in folders.into_iter().filter(|f| parts.has(f.part)) {
        match f.there() {
            Ok(()) => jobs.push(f.job),
            Err(why) => notes.push((f.job.name, why)),
        }
    }
    (jobs, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folders_kind_is_told_by_its_jobs_name() {
        assert_eq!(Part::of("site"), Some(Part::Site));
        assert_eq!(Part::of("library"), Some(Part::Library));
        assert_eq!(Part::of("recordings-desk"), Some(Part::Recordings));
        assert_eq!(Part::of("settings-switcher"), Some(Part::Settings));
        for none in ["", "recordings", "recordings-", "library-2", "etc"] {
            assert_eq!(Part::of(none), None, "{none}");
        }
        assert!(Folder::of_program("library", "/x".into(), &[]).is_none());
    }

    #[test]
    fn the_programs_settings_are_copied_only_when_asked_for() {
        let mut p = Parts::kept(&json!({}));
        assert_eq!(p, Parts::default());
        assert!(p.recordings && !p.settings);
        p.change(&json!({"settings": true, "library": false}))
            .unwrap();
        assert!(p.settings && !p.library && p.site);
        let before = p;
        assert!(
            p.change(&json!({"library": true, "site": "no"}))
                .unwrap_err()
                .starts_with("site:")
        );
        assert_eq!(p, before);
        let mut v = json!({});
        p.put(&mut v);
        assert_eq!(Parts::kept(&v), p);
    }

    /// A folder turned on is copied, or it is said why not; one that is there and can't be
    /// read is left to the copy, which fails and says so.
    #[test]
    fn a_folder_turned_on_is_copied_or_said() {
        let d = idn_common::testing::TempDir::new("idn-cloud-folders");
        std::fs::write(d.join("file"), b"x").unwrap();
        let of = |name: &str, dir: PathBuf| Folder::of_program(name, dir, &[]).unwrap();
        let all = vec![
            of("recordings-desk", d.path().to_owned()),
            of("recordings-switcher", d.join("gone")),
            of("recordings-odd", d.join("file")),
            of("settings-desk", d.path().to_owned()),
            Folder::none(Part::Site, "no backups yet"),
        ];
        let (jobs, notes) = wanted(all, &Parts::default());
        let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
        assert_eq!(names, ["recordings-desk", "recordings-odd"]);
        assert_eq!(notes[0].0, "recordings-switcher");
        assert!(notes[0].1.contains("isn't there"), "{notes:?}");
        assert_eq!(notes[1], ("site".to_owned(), "no backups yet".to_owned()));
    }
}
