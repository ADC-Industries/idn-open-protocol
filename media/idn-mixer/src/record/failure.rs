//! What ended a recording, or went wrong with it while it goes on: a word a program can go
//! by ([`Cause`]) beside the text a person reads.

use std::io;

/// Why a recording failed: `code` in the state's `record`, in `record_stop`'s answer and in
/// the event and problem `recorder_failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// No room left on the disk, or in the user's share of it.
    DiskFull,
    /// The disk isn't there (any more), doesn't answer, or answers with errors.
    DiskGone,
    /// The desk may not write there, or nothing may (a disk that takes only reading).
    NoPermission,
    /// The largest file the system or the program's own limit allows.
    FileTooLarge,
    /// More sound lost in one go than is written as silence.
    GapTooLong,
    Other,
}

/// The system's own errors of a disk pulled out or failing that have no kind of their own.
#[cfg(target_os = "linux")]
const GONE: &[i32] = &[
    errno::EIO,
    errno::ENXIO,
    errno::ENODEV,
    errno::ESHUTDOWN,
    errno::EHOSTDOWN,
    errno::EREMOTEIO,
    errno::ENOMEDIUM,
];
#[cfg(all(unix, not(target_os = "linux")))]
const GONE: &[i32] = &[errno::EIO, errno::ENXIO, errno::ENODEV];
/// (Not ready, the wrong disk, no network path, no such device there, network name gone,
/// unexpected network error, no such device, an I/O device error, not connected.)
#[cfg(windows)]
const GONE: &[i32] = &[21, 34, 53, 55, 59, 64, 433, 1117, 1167];
#[cfg(not(any(unix, windows)))]
const GONE: &[i32] = &[];

/// The numbers of errno(3) used here.
#[cfg(unix)]
mod errno {
    pub const EIO: i32 = 5;
    pub const ENXIO: i32 = 6;
    pub const ENODEV: i32 = 19;
    #[cfg(target_os = "linux")]
    pub const ESHUTDOWN: i32 = 108;
    #[cfg(target_os = "linux")]
    pub const EHOSTDOWN: i32 = 112;
    #[cfg(target_os = "linux")]
    pub const EREMOTEIO: i32 = 121;
    #[cfg(target_os = "linux")]
    pub const ENOMEDIUM: i32 = 123;
}

impl Cause {
    /// As it is sent.
    pub const fn as_str(self) -> &'static str {
        match self {
            Cause::DiskFull => "disk_full",
            Cause::DiskGone => "disk_gone",
            Cause::NoPermission => "no_permission",
            Cause::FileTooLarge => "file_too_large",
            Cause::GapTooLong => "gap_too_long",
            Cause::Other => "other",
        }
    }

    /// The cause of a file's error `e`.
    pub fn of(e: &io::Error) -> Cause {
        use io::ErrorKind as K;
        match e.kind() {
            K::StorageFull | K::QuotaExceeded => Cause::DiskFull,
            K::FileTooLarge => Cause::FileTooLarge,
            K::PermissionDenied | K::ReadOnlyFilesystem => Cause::NoPermission,
            K::NotFound
            | K::NotConnected
            | K::TimedOut
            | K::HostUnreachable
            | K::NetworkUnreachable
            | K::NetworkDown
            | K::StaleNetworkFileHandle => Cause::DiskGone,
            _ if e.raw_os_error().is_some_and(|n| GONE.contains(&n)) => Cause::DiskGone,
            _ => Cause::Other,
        }
    }
}

/// What went wrong with a recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub code: Cause,
    pub text: String,
}

impl Failure {
    pub(super) fn new(code: Cause, text: impl Into<String>) -> Failure {
        Failure {
            code,
            text: text.into(),
        }
    }

    /// This one, the one `before` it said with it.
    pub(super) fn after(self, before: Option<Failure>) -> Failure {
        match before {
            Some(b) => Failure::new(self.code, format!("{}; before that: {}", self.text, b.text)),
            None => self,
        }
    }
}

impl From<&io::Error> for Failure {
    fn from(e: &io::Error) -> Failure {
        Failure::new(Cause::of(e), e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_files_error_has_its_cause() {
        use io::ErrorKind as K;
        for (kind, code) in [
            (K::StorageFull, "disk_full"),
            (K::QuotaExceeded, "disk_full"),
            (K::FileTooLarge, "file_too_large"),
            (K::PermissionDenied, "no_permission"),
            (K::ReadOnlyFilesystem, "no_permission"),
            (K::NotFound, "disk_gone"),
            (K::InvalidData, "other"),
        ] {
            assert_eq!(Cause::of(&io::Error::from(kind)).as_str(), code, "{kind:?}");
        }
        for &n in GONE {
            assert_eq!(Cause::of(&io::Error::from_raw_os_error(n)), Cause::DiskGone);
        }
    }

    /// The system's own numbers, as a write gives them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_write_has_its_cause() {
        for (errno, code) in [
            (28, Cause::DiskFull),
            (122, Cause::DiskFull),
            (27, Cause::FileTooLarge),
            (30, Cause::NoPermission),
            (13, Cause::NoPermission),
            (5, Cause::DiskGone),
            (9, Cause::Other),
        ] {
            let e = io::Error::from_raw_os_error(errno);
            assert_eq!(Cause::of(&e), code, "{e}");
        }
    }

    #[test]
    fn the_last_failure_gives_the_code() {
        let full = Failure::new(Cause::DiskFull, "no room");
        let gap = Failure::new(Cause::GapTooLong, "it slept");
        assert_eq!(gap.clone().after(None), gap);
        let both = gap.after(Some(full));
        assert_eq!(both.code, Cause::GapTooLong);
        assert_eq!(both.text, "it slept; before that: no room");
    }
}
