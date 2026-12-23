//! Whether a share a folder is on is mounted now. A share that dropped leaves its plain
//! folder behind: what is written there lands on this machine's own disk, hidden again
//! when the share is back, and what is read there isn't the share's.

use crate::place::{Trouble, told};
use std::io;
use std::path::Path;

/// Whether `mount` is a mounted filesystem now (not the plain folder a share leaves
/// behind when it drops). On Linux by the kernel's list of mounts; on other Unix
/// systems by its disk differing from its parent's; on Windows a drive or a share that
/// isn't there can't be opened at all, so being there is the check.
pub fn mounted(mount: &Path) -> bool {
    std::fs::canonicalize(mount).is_ok_and(|real| is_mount(&real))
}

#[cfg(target_os = "linux")]
fn is_mount(real: &Path) -> bool {
    let Ok(list) = std::fs::read_to_string("/proc/self/mountinfo") else {
        return false;
    };
    list.lines().any(|l| {
        // (Field 5 is the mount point; a space in it is written `\040`.)
        l.split(' ')
            .nth(4)
            .is_some_and(|p| Path::new(&p.replace("\\040", " ")) == real)
    })
}

#[cfg(all(unix, not(target_os = "linux")))]
fn is_mount(real: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let Some(parent) = real.parent() else {
        return true;
    };
    match (std::fs::metadata(real), std::fs::metadata(parent)) {
        (Ok(a), Ok(b)) => a.dev() != b.dev(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_mount(real: &Path) -> bool {
    real.is_dir()
}

/// An error unless `mount` is mounted now ([`mounted`]).
pub fn check(mount: &str) -> io::Result<()> {
    if mounted(Path::new(mount)) {
        return Ok(());
    }
    Err(told(
        Trouble::NotMounted,
        format!("the share at {mount} isn't mounted: nothing is written or read until it is back"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_folder_is_not_a_mount() {
        let dir = std::env::temp_dir().join(format!("idn-rclone-mount-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!mounted(&dir));
        assert!(!mounted(&dir.join("missing")));
        assert_eq!(
            check(&dir.display().to_string()).unwrap_err().kind(),
            io::ErrorKind::NotConnected
        );
        #[cfg(target_os = "linux")]
        assert!(mounted(Path::new("/proc")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
