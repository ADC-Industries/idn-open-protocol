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
/// on the machine could make first and so read or plant keys and password hashes in
/// (code review 2026-12). When the folder is someone else's (or a link), one more is
/// tried, with this process's id in its name (state then lasts for this run only); if
/// that isn't ours either, it is still returned and a line on stderr says so.
#[cfg(unix)]
pub fn temp_state(tmp: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: getuid takes nothing and can't fail.
    let uid = unsafe { libc::getuid() };
    let ours = |d: &std::path::Path| {
        let _ = std::fs::DirBuilder::new().mode(0o700).create(d);
        std::fs::symlink_metadata(d)
            .is_ok_and(|m| m.file_type().is_dir() && m.uid() == uid && m.mode() & 0o077 == 0)
    };
    let shared = tmp.join(format!("idn-open-protocol-{uid}"));
    if ours(&shared) {
        return shared;
    }
    let own = tmp.join(format!("idn-open-protocol-{uid}-{}", std::process::id()));
    if !ours(&own) {
        eprintln!(
            "idn: no state folder of this user's own could be made in {} (set IDN_STATE_DIR)",
            tmp.display()
        );
    }
    own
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

/// Sets IDN's programs folder for this process (once; `false` when it was set already).
pub fn set_programs_dir(dir: PathBuf) -> bool {
    PROGRAMS_DIR.set(dir).is_ok()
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
