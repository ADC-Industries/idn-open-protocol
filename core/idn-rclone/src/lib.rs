//! **rclone** as IDN uses it. IDN ships one pinned version per platform
//! ([`RCLONE_VERSION`], [`PINNED`]), its SHA-256 checked before each start, run as its
//! own program and started again when it stops. Every use of rclone in IDN goes through
//! this crate:
//!
//! - [`Remote`]: a destination (Google Drive, an S3 store, an SMB share, a folder, any
//!   rclone remote), with its sign-in; [`mount`]: whether a share a folder is on is
//!   mounted now.
//! - [`Place`]: a place files go, whatever kind it is: a folder ([`FolderPlace`]) and an S3
//!   store ([`S3Place`]) by IDN's own code, with no rclone program, the other kinds through
//!   a running rclone ([`RclonePlace`]). [`path`](mod@path): the rules for a file's path in
//!   one; [`walk`](mod@walk): the one walk of a folder here.
//! - [`Rclone`]: rclone's remote-control API (`rclone rcd`, on this machine only, with a
//!   password made for each start): copies, listings, reads.
//! - [`ServeS3`]: a Google Drive or an SMB share offered as an S3 store on this machine,
//!   for the parts of IDN that keep files in a bucket.
//! - [`drive`]: a Google Drive sign-in from a page whose browser isn't on this machine
//!   (the address Google sends the browser to, pasted back).
//! - [`obscure`]: a password as rclone keeps one in its settings.

pub mod drive;
pub mod mount;
pub mod obscure;
pub mod path;
pub mod place;
pub mod rc;
pub mod remote;
pub mod serve_s3;
#[doc(hidden)]
pub mod testing;
pub mod walk;

pub use place::{FolderPlace, Place, RclonePlace, S3Place};
pub use rc::Rclone;
pub use remote::Remote;
pub use serve_s3::ServeS3;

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
pub use idn_open_protocol::hash::sha256_file;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_isnt_the_pinned_rclone_is_refused() {
        let d = std::env::temp_dir().join(format!("idn-rclone-pin-{}", std::process::id()));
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
    fn pins_are_hex() {
        for (_, s) in PINNED {
            assert!(s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}
