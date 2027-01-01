//! Where IDN programs keep their state: `IDN_STATE_DIR`, else `$XDG_STATE_HOME`
//! `/idn-open-protocol`, else `~/.local/state/idn-open-protocol`, else (Windows)
//! `%LOCALAPPDATA%\idn-open-protocol`. Each program has a folder of its own in it.
//!
//! And where IDN's programs are: [`programs_dir`] (next to this program, unless a program
//! hosting IDN set it), and [`find_program`] for one of them, the one rule every program
//! uses to find its helpers (`idn-codec`, `idn-display`, `idn`).
//!
//! And where a user's sockets and locks go: [`runtime_dir`] (`$XDG_RUNTIME_DIR`, else
//! `/run/user/<uid>`), the one rule for the Node's user socket, the session lock and the
//! LED locks.

use std::path::PathBuf;

/// The state folder from the Unix-style variables only (`IDN_STATE_DIR`,
/// `XDG_STATE_HOME`, `HOME`): `None` where none is set (Windows, usually). The first
/// part of [`state_dir_or_temp`], the one rule for the state folder.
fn state_dir_from_vars() -> Option<PathBuf> {
    env_dir("IDN_STATE_DIR").or_else(|| state_base().map(|d| d.join("idn-open-protocol")))
}

/// The user's state base (Unix-style): `$XDG_STATE_HOME`, else `~/.local/state`; `None`
/// without either. IDN's state folder is in it, and the Node's own user folder
/// (`idn-node`).
pub fn state_base() -> Option<PathBuf> {
    env_dir("XDG_STATE_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".local/state")))
}

/// A folder named by environment variable `k` (unset or empty: `None`).
fn env_dir(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// The state folder, with `%LOCALAPPDATA%` on Windows and a folder of this user's own in
/// the temporary folder at the last ([`temp_state`]): always somewhere. Every program's
/// state and the library's link keys are kept by this one rule.
///
/// The first time a process asks for a folder, the temporary files a write there left
/// behind (its process died mid-write) are cleared from it, on a thread of their own
/// ([`crate::fsutil::remove_stale_temps_once`]).
pub fn state_dir_or_temp() -> PathBuf {
    let dir = state_dir_from_vars()
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(|d| PathBuf::from(d).join("idn-open-protocol"))
        })
        .unwrap_or_else(|| temp_state(&std::env::temp_dir()));
    crate::fsutil::remove_stale_temps_once(&dir);
    dir
}

/// The state folder of last resort, in the temporary folder `tmp` (a service started
/// with no `HOME`): `idn-open-protocol-<uid>`, made for this user alone (mode 0700) and
/// used only when it is that: a real folder, this user's, closed to others. The temporary
/// folder is shared: a program's state went straight into `/tmp/<program>`, a name anyone
/// on the machine could make first and so read or plant keys and password hashes in.
/// When the folder is someone else's (or a link), a new one with a name of its own is made
/// for this run of the program (state then lasts for the run only), the same one each time
/// it is asked for. Where none can be made either, the answer is a path at which nothing
/// can be read or made, with a line on stderr: state that isn't this user's alone is never
/// used. (The second folder had a name anyone could foretell, the process's id in it, and
/// was used even when it was someone else's.)
#[cfg(unix)]
pub fn temp_state(tmp: &std::path::Path) -> PathBuf {
    use std::collections::BTreeMap;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    static OWN: std::sync::Mutex<BTreeMap<PathBuf, PathBuf>> =
        std::sync::Mutex::new(BTreeMap::new());
    // SAFETY: getuid takes nothing and can't fail.
    let uid = unsafe { libc::getuid() };
    let ours = |d: &std::path::Path| {
        std::fs::symlink_metadata(d)
            .is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
    };
    let shared = tmp.join(format!("idn-open-protocol-{uid}"));
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&shared);
    if ours(&shared) {
        return shared;
    }
    let mut own = OWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(d) = own.get(tmp).filter(|d| ours(d)) {
        return d.clone();
    }
    let template = tmp.join(format!("idn-open-protocol-{uid}-XXXXXX"));
    let mut name = template.as_os_str().as_bytes().to_vec();
    name.push(0);
    // SAFETY: a NUL-ended name of ours ending in six X, which mkdtemp writes over; it makes
    // the folder new, with mode 0700, or fails.
    let made = unsafe { !libc::mkdtemp(name.as_mut_ptr().cast()).is_null() };
    name.pop();
    let dir = PathBuf::from(std::ffi::OsString::from_vec(name));
    if made && ours(&dir) {
        own.insert(tmp.to_owned(), dir.clone());
        return dir;
    }
    crate::err_line!(
        "idn: no state folder of this user's own could be made in {}: nothing is kept (set \
         IDN_STATE_DIR)",
        tmp.display()
    );
    // (Under a file that is no folder: no one can make it.)
    PathBuf::from("/dev/null/idn-open-protocol")
}

/// The state folder of last resort, in the temporary folder `tmp`. (On Windows the
/// temporary folder is the user's own.)
#[cfg(not(unix))]
pub fn temp_state(tmp: &std::path::Path) -> PathBuf {
    tmp.join("idn-open-protocol")
}

/// Program `name`'s own folder in the state folder (`switcher`, `mixer`).
pub fn program_dir(name: &str) -> PathBuf {
    state_dir_or_temp().join(name)
}

/// IDN's programs folder, set by an embedder whose own program isn't in it (the Node hosted
/// in another program, `idn_node::host::start`).
static PROGRAMS_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Sets IDN's programs folder for this process, once: `false` when another is set already
/// (which stays); the same one again is no change, and `true`.
pub fn set_programs_dir(dir: PathBuf) -> bool {
    PROGRAMS_DIR.get_or_init(|| dir.clone()) == &dir
}

/// [`set_programs_dir`] for a part hosted in a program that was given the folder (a Site
/// Manager, a Node: each may be the first to start): refused with why when the process has
/// another already, or when there is no such folder. (A mistyped one was taken, and the
/// right one refused until the process was started again.)
pub fn take_programs_dir(dir: &std::path::Path) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Err(crate::err::invalid_input(format_args!(
            "IDN's programs folder {} isn't there",
            dir.display()
        )));
    }
    if set_programs_dir(dir.to_owned()) {
        return Ok(());
    }
    Err(crate::err::invalid_input(format_args!(
        "IDN's programs folder is {} in this process already: one folder a process, not {} too",
        programs_dir().unwrap_or_default().display(),
        dir.display()
    )))
}

/// IDN's programs folder: the one set ([`set_programs_dir`]), else this program's own.
pub fn programs_dir() -> Option<PathBuf> {
    PROGRAMS_DIR.get().cloned().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(PathBuf::from))
    })
}

/// A program's file name here: `name`, with `.exe` on Windows.
pub fn exe_name(name: &str) -> String {
    if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_owned()
    }
}

/// IDN's program `name` (`idn-codec`, without `.exe`): in IDN's programs folder
/// ([`programs_dir`]) if it is there, else (with `also_path`) the first on the `PATH`.
/// `None` when it is nowhere: the caller says so ("needs idn-codec beside …") rather than
/// failing later on a bare name.
pub fn find_program(name: &str, also_path: bool) -> Option<PathBuf> {
    let file = exe_name(name);
    let path = also_path.then(|| std::env::var_os("PATH")).flatten();
    find_in(programs_dir(), path, &file)
}

/// [`find_program`] with the folder and `PATH` given (the tests').
fn find_in(dir: Option<PathBuf>, path: Option<std::ffi::OsString>, file: &str) -> Option<PathBuf> {
    dir.map(|d| d.join(file))
        .into_iter()
        .chain(path.iter().flat_map(|p| {
            std::env::split_paths(p)
                .map(|d| d.join(file))
                .collect::<Vec<_>>()
        }))
        .find(|p| p.is_file())
}

/// IDN's program `name` to run: [`find_program`] (`PATH` included), else its bare name,
/// so that starting it fails naming it.
pub fn program_or_name(name: &str) -> PathBuf {
    find_program(name, true).unwrap_or_else(|| exe_name(name).into())
}

/// The one program that runs every IDN helper, with the arguments put before the
/// helper's name: set by a host program that carries the helpers in its own executable
/// ([`set_helper_program`]).
static HELPER_PROGRAM: std::sync::OnceLock<(PathBuf, Vec<String>)> = std::sync::OnceLock::new();

/// Every IDN helper (`idn`, `idn-node`, `idn-plugin-host`, `idn-session`,
/// `idn-switcher`, `idn-display`, `idn-aoip`) is from now started as `program before…
/// NAME ARGUMENTS…` in place of the program `NAME` in IDN's programs folder: for a host
/// program that has the helpers' mains in its own executable (each helper's crate has its
/// `main` as a call) and runs the one named when it is started so. Always a process of its
/// own: a helper is never run inside the process that needs it. Once; `false` when it was
/// set already. The helpers started hand it on to those they start (`IDN_HELPER_PROGRAM`,
/// `IDN_HELPER_ARGS`).
pub fn set_helper_program(program: PathBuf, before: Vec<String>) -> bool {
    HELPER_PROGRAM.set((program, before)).is_ok()
}

/// How IDN's helper program `name` is started ([`helper`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Helper {
    /// The program to run.
    pub program: PathBuf,
    /// The arguments before the helper's own (none for a program of its own).
    pub before: Vec<String>,
    /// What its environment gets, so the helpers it starts are found the same way.
    pub env: Vec<(String, String)>,
}

impl Helper {
    /// The command, ready for the helper's own arguments.
    pub fn command(&self) -> std::process::Command {
        let mut c = std::process::Command::new(&self.program);
        c.args(&self.before);
        c.envs(self.env.iter().map(|(k, v)| (k, v)));
        c
    }

    /// Whether the program is there to run (one given by its bare name is looked for by
    /// the system when it is started).
    pub fn found(&self) -> bool {
        self.program.is_file() || self.program.components().count() == 1
    }
}

/// How IDN's helper program `name` (`idn-plugin-host`, without `.exe`) is started: by
/// the one program a host set ([`set_helper_program`], or `IDN_HELPER_PROGRAM` with
/// `IDN_HELPER_ARGS`, a JSON list, from the process that started this one), with `name`
/// as the argument after its own; else the program `name` itself
/// ([`program_or_name`]). A program a host doesn't carry (not one of [`HOSTED`]) is
/// always the program itself, with the same environment handed on.
pub fn helper(name: &str) -> Helper {
    let set = HELPER_PROGRAM.get().cloned().or_else(|| {
        let program = crate::switches::value("IDN_HELPER_PROGRAM")?;
        let before = crate::switches::value("IDN_HELPER_ARGS")
            .and_then(|a| serde_json::from_str::<Vec<String>>(&a).ok())
            .unwrap_or_default();
        Some((PathBuf::from(program), before))
    });
    helper_from(set, name)
}

/// The helpers a host program can carry in its own executable; every other program of
/// IDN's (`idn-codec`) stays a program of its own.
pub const HOSTED: &[&str] = &[
    "idn",
    "idn-aoip",
    "idn-display",
    "idn-node",
    "idn-plugin-host",
    "idn-session",
    "idn-switcher",
];

/// [`helper`] with what was set given (the tests').
fn helper_from(set: Option<(PathBuf, Vec<String>)>, name: &str) -> Helper {
    match set {
        Some((program, before)) => {
            let env = vec![
                (
                    "IDN_HELPER_PROGRAM".to_owned(),
                    program.to_string_lossy().into_owned(),
                ),
                (
                    "IDN_HELPER_ARGS".to_owned(),
                    serde_json::Value::from(before.clone()).to_string(),
                ),
            ];
            if !HOSTED.contains(&name) {
                return Helper {
                    program: program_or_name(name),
                    before: Vec::new(),
                    env,
                };
            }
            let mut before = before;
            before.push(name.to_owned());
            Helper {
                program,
                before,
                env,
            }
        }
        None => Helper {
            program: program_or_name(name),
            before: Vec::new(),
            env: Vec::new(),
        },
    }
}

/// This user's runtime folder (sockets, locks): `$XDG_RUNTIME_DIR` when it names an
/// absolute folder that is there, else `/run/user/<uid>` when that is there (Unix);
/// `None` where neither is (Windows, a bare container).
pub fn runtime_dir() -> Option<PathBuf> {
    runtime_dir_from(std::env::var_os("XDG_RUNTIME_DIR"), user_run_dir())
}

/// [`runtime_dir`], else the temporary folder: always somewhere.
pub fn runtime_dir_or_temp() -> PathBuf {
    runtime_dir().unwrap_or_else(std::env::temp_dir)
}

/// [`runtime_dir`] with the variable and `/run/user/<uid>` given (the tests').
fn runtime_dir_from(xdg: Option<std::ffi::OsString>, user_run: Option<PathBuf>) -> Option<PathBuf> {
    xdg.map(PathBuf::from)
        .filter(|d| d.is_absolute() && d.is_dir())
        .or(user_run)
}

/// `/run/user/<uid>`, if there.
#[cfg(unix)]
fn user_run_dir() -> Option<PathBuf> {
    // SAFETY: getuid takes nothing and can't fail.
    let uid = unsafe { libc::getuid() };
    Some(PathBuf::from(format!("/run/user/{uid}"))).filter(|d| d.is_dir())
}

#[cfg(not(unix))]
fn user_run_dir() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_programs_folder_that_isnt_there_is_refused_and_not_taken() {
        let e = take_programs_dir(std::path::Path::new("/nowhere/idn-programs")).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        assert_ne!(
            PROGRAMS_DIR.get(),
            Some(&PathBuf::from("/nowhere/idn-programs"))
        );
    }

    #[test]
    fn a_helper_is_its_own_program_or_the_hosts_with_its_name() {
        // None set: the program of that name, nothing before, nothing handed on.
        let h = helper_from(None, "idn-plugin-host");
        assert!(h.program.to_string_lossy().contains("idn-plugin-host"));
        assert!(h.before.is_empty() && h.env.is_empty());
        // A host's program: its own arguments, then the helper's name; handed on as set.
        let set = Some((
            PathBuf::from("/opt/app/app"),
            vec!["--idn-helper".to_owned()],
        ));
        let h = helper_from(set, "idn-display");
        assert_eq!(h.program, PathBuf::from("/opt/app/app"));
        assert_eq!(h.before, ["--idn-helper", "idn-display"]);
        assert_eq!(
            h.env,
            [
                ("IDN_HELPER_PROGRAM".to_owned(), "/opt/app/app".to_owned()),
                (
                    "IDN_HELPER_ARGS".to_owned(),
                    "[\"--idn-helper\"]".to_owned()
                ),
            ]
        );
        let c = h.command();
        let args: Vec<_> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--idn-helper", "idn-display"]);
        // (No such file here; a bare name is the system's to find.)
        assert!(!h.found());
        assert!(helper_from(Some((PathBuf::from("app"), Vec::new())), "idn").found());
        // A program no host carries: itself, with the host's helpers still handed on.
        let set = Some((PathBuf::from("/opt/app/app"), vec!["--h".to_owned()]));
        let h = helper_from(set.clone(), "idn-codec");
        assert!(h.program.to_string_lossy().contains("idn-codec"));
        assert!(h.before.is_empty());
        assert_eq!(h.env.len(), 2);
        // The Node's program is one a host carries.
        assert_eq!(helper_from(set, "idn-node").before, ["--h", "idn-node"]);
        assert!(HOSTED.is_sorted());
    }

    #[cfg(unix)]
    #[test]
    fn the_last_resort_state_folder_is_this_users_alone() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = crate::testing::TempDir::new("paths-temp-state");
        std::fs::create_dir_all(&d).unwrap();
        let tmp: &std::path::Path = d.as_ref();
        // Made closed to others, and the same one each time.
        let first = temp_state(tmp);
        assert_ne!(first, tmp, "not the temporary folder itself");
        assert_eq!(first.parent(), Some(tmp));
        assert_eq!(std::fs::metadata(&first).unwrap().mode() & 0o777, 0o700);
        assert_eq!(temp_state(tmp), first);
        // Open to others (as one made by someone else first could be): not used.
        std::fs::set_permissions(&first, std::fs::Permissions::from_mode(0o777)).unwrap();
        let second = temp_state(tmp);
        assert_ne!(second, first);
        assert_eq!(std::fs::metadata(&second).unwrap().mode() & 0o777, 0o700);
        // A link in its place: not followed.
        std::fs::remove_dir(&first).unwrap();
        std::os::unix::fs::symlink(tmp, &first).unwrap();
        assert_eq!(temp_state(tmp), second);
        // The second name can't be foretold: not made of the process's id.
        let foretold = format!("-{}", std::process::id());
        assert!(!second.to_string_lossy().ends_with(&foretold));
        // It taken over as well: a new one, ours.
        std::fs::remove_dir(&second).unwrap();
        std::os::unix::fs::symlink(tmp, &second).unwrap();
        let third = temp_state(tmp);
        assert!(third != second && third != first);
        assert_eq!(std::fs::metadata(&third).unwrap().mode() & 0o777, 0o700);
        // Nowhere to make one: a path where nothing can be.
        let nowhere = temp_state(&tmp.join("missing"));
        assert!(std::fs::create_dir_all(&nowhere).is_err());
    }

    /// One programs folder a process: the same one again is taken, another refused, both
    /// named, and the first stays. (This program's own folder: nothing changes for the
    /// other tests.)
    #[test]
    fn the_programs_folder_is_set_once_and_may_be_said_again() {
        let own = programs_dir().expect("this program's folder");
        assert!(set_programs_dir(own.clone()));
        assert!(set_programs_dir(own.clone()));
        take_programs_dir(&own).unwrap();
        let other = own.join("another");
        assert!(!set_programs_dir(other.clone()));
        let e = take_programs_dir(&other).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        let text = e.to_string();
        assert!(text.contains(&own.display().to_string()), "{text}");
        assert!(text.contains(&other.display().to_string()), "{text}");
        assert_eq!(programs_dir(), Some(own));
    }

    #[test]
    fn a_program_is_found_in_the_folder_then_on_the_path() {
        let d = crate::testing::TempDir::new("paths-find");
        let (a, b) = (d.join("a"), d.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("tool"), b"").unwrap();
        let path = std::env::join_paths([&a, &b]).unwrap();
        assert_eq!(
            find_in(Some(a.clone()), Some(path.clone()), "tool"),
            Some(b.join("tool"))
        );
        assert_eq!(find_in(Some(a.clone()), None, "tool"), None);
        std::fs::write(a.join("tool"), b"").unwrap();
        assert_eq!(
            find_in(Some(a.clone()), Some(path), "tool"),
            Some(a.join("tool"))
        );
        assert_eq!(find_in(None, None, "tool"), None);
    }

    #[test]
    fn the_runtime_folder_is_the_variable_else_the_users_run_folder() {
        let d = crate::testing::TempDir::new("paths-runtime");
        let run = Some(PathBuf::from("/run/user/1000"));
        let dir = d.join("rt");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            runtime_dir_from(Some(dir.clone().into()), run.clone()),
            Some(dir.clone())
        );
        // Empty, relative or missing: the user's run folder, else none.
        for bad in ["", "rt", "/nowhere/idn-runtime-test"] {
            assert_eq!(
                runtime_dir_from(Some(bad.into()), run.clone()),
                run,
                "{bad:?}"
            );
        }
        assert_eq!(runtime_dir_from(None, run.clone()), run);
        assert_eq!(runtime_dir_from(None, None), None);
    }
}
