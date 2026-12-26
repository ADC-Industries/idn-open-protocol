//! The folders a Node or a library never reads or writes because somebody named them
//! ([`off_limits`]): the program's own state folder and the system's. One list for a
//! program's folders in the cloud backup, a restore's target and a library's indexed folders.

use std::path::{Path, PathBuf};

/// Why a folder is off limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffLimits {
    /// It is, is in, or holds a folder kept out (the program's own state folder).
    KeptOut,
    /// It is the system's, a person's whole home folder, or one many programs' folders lie in.
    System,
}

/// Folders the system keeps its own files in: neither they nor any in them.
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
/// Where disks plugged in are mounted, though it is in one of [`SYSTEM`].
#[cfg(not(windows))]
const DISKS: &str = "/run/media";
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

/// `p` with every link in the part of it that is there followed.
pub fn followed(p: &Path) -> PathBuf {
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

/// Why the folder `p` is off limits, looked at as it is named and as it really is (a link
/// leads elsewhere); `None`: it isn't. `kept_out`: the folders kept out, with those in and
/// around them. Not for a path on another computer: looking at one connects to it
/// ([`crate::fsutil::on_network`] first).
pub fn off_limits(p: &Path, kept_out: &[PathBuf]) -> Option<OffLimits> {
    let ways = [plain(p), plain(&followed(p))];
    let kept = kept_out
        .iter()
        .flat_map(|k| [plain(k), plain(&followed(k))])
        .any(|k| ways.iter().any(|w| w.starts_with(&k) || k.starts_with(w)));
    if kept {
        return Some(OffLimits::KeptOut);
    }
    ways.iter()
        .any(|w| of_the_system(w))
        .then_some(OffLimits::System)
}

/// Whether the folder `p`, as named or as it really is, is one programs keep their own files
/// in (settings, keys, what starts with the session): no folder of media.
pub fn of_programs(p: &Path) -> bool {
    [plain(p), plain(&followed(p))]
        .iter()
        .any(|w| in_programs(w))
}

#[cfg(not(windows))]
fn plain(p: &Path) -> PathBuf {
    p.to_owned()
}

/// (Names are the same in any case there, and a path followed begins with `\\?\`.)
#[cfg(windows)]
fn plain(p: &Path) -> PathBuf {
    let low = p.to_string_lossy().to_lowercase();
    let drive = low
        .strip_prefix(r"\\?\")
        .filter(|r| r.as_bytes().get(1) == Some(&b':'));
    PathBuf::from(drive.unwrap_or(&low))
}

#[cfg(not(windows))]
fn of_the_system(p: &Path) -> bool {
    let on_a_disk = p.starts_with(DISKS) && p != Path::new(DISKS);
    // (One around them too: the top of the disk.)
    let system = SYSTEM
        .iter()
        .any(|s| p.starts_with(s) || Path::new(s).starts_with(p));
    (system && !on_a_disk)
        || SHARED.iter().any(|s| p == Path::new(s))
        || std::env::var_os("HOME").is_some_and(|h| p == Path::new(&h))
        || p.parent()
            .is_some_and(|up| up == Path::new("/home") || up == Path::new("/Users"))
}

/// The folder people's profiles are in, as Windows says (the service's own `USERPROFILE` is
/// the system's profile, in another place).
#[cfg(windows)]
fn profiles() -> Option<PathBuf> {
    crate::win::reg_sz(
        windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE,
        r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList",
        "ProfilesDirectory",
    )
    .map(PathBuf::from)
    .or_else(|| {
        Some(
            PathBuf::from(std::env::var_os("PUBLIC")?)
                .parent()?
                .to_owned(),
        )
    })
    .map(|p| plain(&p))
}

#[cfg(windows)]
fn env_folder(k: &str) -> Option<PathBuf> {
    std::env::var_os(k)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|p| plain(&p))
}

#[cfg(windows)]
fn of_the_system(p: &Path) -> bool {
    let mut whole: Vec<PathBuf> = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
    ]
    .iter()
    .filter_map(|k| env_folder(k))
    .collect();
    let data = env_folder("ProgramData");
    whole.extend(data.iter().map(|d| d.join("microsoft")));
    let itself = ["USERPROFILE", "APPDATA", "LOCALAPPDATA"];
    // (One around them too: the drive's top.)
    whole.iter().any(|s| p.starts_with(s) || s.starts_with(p))
        || itself.iter().filter_map(|k| env_folder(k)).any(|s| p == s)
        // (What starts with a person's session.)
        || p.components().any(|c| c.as_os_str() == "start menu")
        || profiles().is_some_and(|users| {
            // The folder of them all, a person's, and their programs' three.
            let below = p.strip_prefix(&users).ok().map(|r| r.components().count());
            match below {
                Some(0 | 1) => true,
                Some(n) => {
                    let ends = |t: &str| p.ends_with(t);
                    (n == 2 && ends("appdata"))
                        || (n == 3 && (ends(r"appdata\roaming") || ends(r"appdata\local")))
                }
                None => users.starts_with(p),
            }
        })
}

/// (Folders whose name begins with a dot are programs' there.)
#[cfg(not(windows))]
fn in_programs(p: &Path) -> bool {
    p.starts_with("/Library")
        || p.components().any(|c| match c {
            std::path::Component::Normal(n) => n.to_string_lossy().starts_with('.'),
            _ => false,
        })
}

#[cfg(windows)]
fn in_programs(p: &Path) -> bool {
    env_folder("ProgramData").is_some_and(|d| p.starts_with(d))
        || p.components().any(|c| c.as_os_str() == "appdata")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn the_systems_folders_and_those_kept_out_are_off_limits() {
        let d = TempDir::new("idn-off-limits");
        let (state, media) = (d.join("node"), d.join("media"));
        std::fs::create_dir_all(state.join("sites")).unwrap();
        std::fs::create_dir_all(&media).unwrap();
        let kept = [state.clone()];
        let look = |p: &Path| off_limits(p, &kept);
        assert_eq!(look(&media), None);
        assert_eq!(look(&media.join("not/yet")), None);
        for bad in [&state, &state.join("sites"), &state.join("new"), d.path()] {
            assert_eq!(look(bad), Some(OffLimits::KeptOut), "{bad:?}");
        }
        for bad in [
            "/etc/desk",
            "/usr",
            "/home",
            "/home/ann",
            "/var/lib",
            "/run/x",
        ] {
            assert_eq!(look(Path::new(bad)), Some(OffLimits::System), "{bad}");
        }
        // (The top of the disk is around both kinds.)
        assert!(look(Path::new("/")).is_some());
        assert_eq!(look(Path::new("/run/media/ann/DISK/takes")), None);
        // Through a link: as what it leads to, also for a folder not there yet.
        let link = |name: &str, to: &Path| {
            let at = media.join(name);
            std::os::unix::fs::symlink(to, &at).unwrap();
            at
        };
        let (own, etc) = (link("own", &state), link("etc", Path::new("/etc")));
        assert_eq!(look(&own), Some(OffLimits::KeptOut));
        assert_eq!(look(&own.join("new")), Some(OffLimits::KeptOut));
        assert_eq!(look(&etc.join("desk")), Some(OffLimits::System));
    }

    #[test]
    fn hidden_folders_are_programs() {
        assert!(of_programs(Path::new("/home/ann/.config/autostart")));
        assert!(of_programs(Path::new("/srv/x/.ssh")));
        assert!(!of_programs(Path::new("/srv/video.2024/takes")));
    }
}
