//! Backup to cloud storage (idn-extensions.md §E.12.11, "Backup"): copies of folders (a
//! site's backups, the media library, recordings) kept in a cloud store, readable without
//! IDN (files under their real names), through **rclone**, which IDN ships: one pinned
//! version per platform ([`RCLONE_VERSION`], [`PINNED`]), its SHA-256 checked before each
//! start, run as its own program (`rclone rcd`, its remote-control API on this machine
//! only, with a password made for each start) and started again when it stops: a hung
//! upload can't stop the program that uses it.
//!
//! - [`Remote`]: where copies go (Google Drive, an S3 store, a folder, any rclone remote),
//!   with its sign-in; [`Sealed`]: sign-ins kept encrypted with a key of this machine.
//! - [`Backup`]: the nightly copy of some folders to a remote, in the hours it may run,
//!   at the speed it may take, each machine's in folders of its own; files deleted or
//!   replaced here kept in the remote's dated `removed` folder for a number of days.
//! - [`Speed`]: a plan's speed shared by the backup's copy and the library's sync on one
//!   machine (together within it; a change holds for transfers under way).
//! - [`drive`]: a Google Drive sign-in from a page whose browser isn't on this machine
//!   (the address Google sends the browser to, pasted back).
//! - [`Place`]: a shared place in a remote, files put, got, listed, uploaded and
//!   downloaded (for sync between sites and items kept in the cloud).
//! - [`verify`]: a restore rehearsal: the copies in a remote read back without restoring
//!   them (every file read whole, a library's copy against the index it carries), nothing
//!   written there.
//! - [`Rclone`]: rclone itself, for other uses.

pub mod backup;
pub mod drive;
pub mod machine;
pub mod place;
pub mod rc;
pub mod remote;
pub mod sealed;
pub mod speed;
pub mod sync_place;
pub mod verify;

pub use backup::{Backup, Job, Plan};
pub use place::{Entry, Place};
pub use rc::Rclone;
pub use remote::Remote;
pub use sealed::Sealed;
pub use speed::Speed;
pub use sync_place::{SyncKeeper, SyncPlace};

use std::io;
use std::path::{Path, PathBuf};

/// The rclone version IDN ships.
pub const RCLONE_VERSION: &str = "v1.76.1";

/// The SHA-256 of the rclone program IDN ships, per platform (`OS-ARCH` as Rust names
/// them): checked when packaging and before each start.
pub const PINNED: &[(&str, &str)] = &[
    (
        "linux-x86_64",
        "61cf690cecc327eb3d9cfa0fcb2555f1a068c580ab59ae2bbd87f15ddd9c2192",
    ),
    (
        "linux-aarch64",
        "80f1eda994a7488173c699743d6cfdb03b163ebd7ca39bb782cf0bd2bec889c0",
    ),
    (
        "windows-x86_64",
        "a85e45ea173c71fba29698c784a2af6173a3baafc522e67b409c3de6c4ad80c7",
    ),
];

/// The link item a Site Manager sends a machine its part of the site's backup with:
/// `{"plan": Plan's JSON (with the sign-in and the machine's folder) | null, "library":
/// bool, "recordings": bool, "now"?: true}` (`null`: none; `now`: copy now, with the plan
/// it comes with), or `{"status": true}`; answered with the machine's backup status and
/// what it holds that a plan would copy or sync (`{"backup": Backup::status | null,
/// "has": {"library", "recordings", "sync"}}`): the plan goes only to a machine holding
/// something it copies or syncs, `{"status": true}` while that isn't known yet.
pub const LINK_CLOUD: &str = "idn.cloud";

/// What a library's copy leaves out (rclone's filter rules, from the library's folder):
/// its trash, uploads arriving (sent to it, or put in its uploads folder by a program on
/// its machine for an import: `idn_library::server::UPLOADS_DIR`), files the sync is
/// still fetching from another campus, versions waiting for a choice, rclone's own files
/// and this machine's key; anywhere,
/// files still being written (a send from another machine, a download, a preview copy
/// being made: the endings the library doesn't list as items).
///
/// `.library/sync.json` (the library's campus id for the sync) stays in the copy: a
/// restore at the same campus needs it. A copy restored at another campus must have it
/// removed first, so that the library there gets a campus id of its own.
pub const LIBRARY_EXCLUDE: &[&str] = &[
    "/.library/trash/**",
    "/.library/incoming/**",
    "/.library/uploads/**",
    "/.library/sync-incoming/**",
    "/.library/versions/**",
    "/.library/cloud/**",
    "/.library/cloud.key",
    "*.part",
    "*.part.version",
    "*.tmp",
    "*.crdownload",
    "*.ytdl",
    // (A desk's hold on an open edit list of a recording: empty, and held while open.)
    "/Recordings/*/edit.*.lock",
    "/Recordings/*/edit.*.held",
    "/Recordings/*/edit.*.ask",
];

/// What is said when rclone isn't where IDN puts it.
pub const NOT_INSTALLED: &str = "backup program not installed (rclone, shipped with IDN)";

/// This platform's pinned SHA-256, if IDN ships rclone for it.
pub fn pinned_sha() -> Option<&'static str> {
    let me = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    PINNED.iter().find(|(p, _)| *p == me).map(|(_, s)| *s)
}

/// Where rclone is: `IDN_RCLONE` if set, else beside IDN's programs
/// ([`idn_common::paths::programs_dir`]).
pub fn rclone_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("IDN_RCLONE").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(p));
    }
    Some(idn_common::paths::programs_dir()?.join(idn_common::paths::exe_name("rclone")))
}

/// rclone at `path`, checked: there, and the version IDN ships (its SHA-256). The error
/// says which.
pub fn checked(path: &Path) -> io::Result<()> {
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{NOT_INSTALLED}: not at {}", path.display()),
        ));
    }
    let want = pinned_sha().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "IDN doesn't ship rclone for this platform",
        )
    })?;
    let got = sha256_file(path)?;
    if got != want {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} isn't the rclone {RCLONE_VERSION} IDN ships (SHA-256 {got})",
                path.display()
            ),
        ));
    }
    Ok(())
}

/// The SHA-256 of the file at `path`, hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(idn_common::hex::hex(&h.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_isnt_the_pinned_rclone_is_refused() {
        let d = std::env::temp_dir().join(format!("idn-cloud-pin-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("rclone");
        assert_eq!(checked(&f).unwrap_err().kind(), io::ErrorKind::NotFound);
        std::fs::write(&f, b"not rclone").unwrap();
        let e = checked(&f).unwrap_err();
        if pinned_sha().is_some() {
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_librarys_copy_leaves_out_what_is_on_its_way() {
        let rule = |dir: &str| format!("/{}/{dir}/**", idn_library::META_DIR);
        for dir in [
            idn_library::server::UPLOADS_DIR,
            idn_library::index::TRASH_DIR,
            "incoming",
        ] {
            assert!(LIBRARY_EXCLUDE.contains(&rule(dir).as_str()), "{dir}");
        }
    }

    #[test]
    fn pins_are_hex() {
        for (_, s) in PINNED {
            assert!(s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}
