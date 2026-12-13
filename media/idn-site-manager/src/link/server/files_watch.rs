//! The file store's folder watched by the operating system (`IDN_FILE_INDEX_WATCH`), so
//! its index ([`super::files`]) hears of a name made, removed, renamed or written at once,
//! not from the folder's time or its next full walk (which stays, as a safety net).
//!
//! Linux: inotify, its descriptor non-blocking, read at each ask of the index (no thread;
//! closed, and the watch with it, when the index goes). Elsewhere none yet: Windows keeps
//! the folder's time and the full walk, as with the watch off.

use std::ffi::OsString;
use std::io;
use std::path::Path;

/// What a watch heard.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) enum Heard {
    /// A name in the folder made, removed, renamed (each of its two names), or written and
    /// closed.
    Name(OsString),
    /// Some were lost (the system's queue overflowed): the folder is walked whole.
    Lost,
    /// The watch ended: the folder removed, moved away, or its file system unmounted.
    Ended,
}

/// Whether this system has a folder watch here.
pub(super) const AVAILABLE: bool = cfg!(target_os = "linux");

/// A watch on one folder's names (not its subfolders').
#[cfg(target_os = "linux")]
pub(super) struct Watch {
    file: std::fs::File,
    /// Where the events are read into.
    buf: Vec<u8>,
}

/// None here: [`Watch::new`] says so.
#[cfg(not(target_os = "linux"))]
pub(super) struct Watch;

// inotify's bits (linux/inotify.h; the same on every architecture).
#[cfg(target_os = "linux")]
const IN_CLOSE_WRITE: u32 = 0x0000_0008;
#[cfg(target_os = "linux")]
const IN_MOVED_FROM: u32 = 0x0000_0040;
#[cfg(target_os = "linux")]
const IN_MOVED_TO: u32 = 0x0000_0080;
#[cfg(target_os = "linux")]
const IN_CREATE: u32 = 0x0000_0100;
#[cfg(target_os = "linux")]
const IN_DELETE: u32 = 0x0000_0200;
#[cfg(target_os = "linux")]
const IN_DELETE_SELF: u32 = 0x0000_0400;
#[cfg(target_os = "linux")]
const IN_MOVE_SELF: u32 = 0x0000_0800;
#[cfg(target_os = "linux")]
const IN_UNMOUNT: u32 = 0x0000_2000;
#[cfg(target_os = "linux")]
const IN_Q_OVERFLOW: u32 = 0x0000_4000;
#[cfg(target_os = "linux")]
const IN_IGNORED: u32 = 0x0000_8000;
#[cfg(target_os = "linux")]
const IN_ONLYDIR: u32 = 0x0100_0000;
#[cfg(target_os = "linux")]
const IN_EXCL_UNLINK: u32 = 0x0400_0000;

/// An event's fixed part: `wd`, `mask`, `cookie`, `len`, 4 bytes each in the machine's
/// byte order; its name (`len` bytes, NUL-padded) follows.
#[cfg(target_os = "linux")]
const HEAD: usize = 16;

/// Reads of the events waiting at one ask at most (more than the system queues by
/// default, 16384); what waits past them is read at the next.
#[cfg(target_os = "linux")]
const READS: usize = 64;

#[cfg(target_os = "linux")]
impl Watch {
    /// A watch on folder `dir`. `NotFound` when there is no folder there (yet); any other
    /// error says why it can't be watched.
    pub(super) fn new(dir: &Path) -> io::Result<Watch> {
        use std::os::fd::{FromRawFd as _, OwnedFd};
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| idn_common::err::invalid_input("a folder name with a NUL in it"))?;
        // (`IN_NONBLOCK` and `IN_CLOEXEC` are `O_NONBLOCK` and `O_CLOEXEC`.)
        // SAFETY: no pointers; the descriptor returned is owned here from now on.
        let fd = unsafe { libc::inotify_init1(libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(why(io::Error::last_os_error()));
        }
        // SAFETY: `fd` is a new descriptor nothing else owns; closed when the file is.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        // Written: told when closed (not at every write, which a fetch's part makes
        // thousands of; the index looks at those at every ask anyway).
        let mask = IN_CREATE
            | IN_DELETE
            | IN_MOVED_FROM
            | IN_MOVED_TO
            | IN_CLOSE_WRITE
            | IN_DELETE_SELF
            | IN_MOVE_SELF
            | IN_ONLYDIR
            | IN_EXCL_UNLINK;
        // SAFETY: `path` is NUL-ended and outlives the call; `fd` is open.
        let wd = unsafe { libc::inotify_add_watch(fd, path.as_ptr(), mask) };
        if wd < 0 {
            return Err(why(io::Error::last_os_error()));
        }
        Ok(Watch {
            file,
            buf: vec![0u8; 16 << 10],
        })
    }

    /// What it heard since last asked, added to `out` (nothing waiting: nothing added).
    pub(super) fn heard(&mut self, out: &mut Vec<Heard>) {
        use std::io::Read as _;
        for _ in 0..READS {
            match (&self.file).read(&mut self.buf) {
                Ok(0) => break,
                Ok(n) => parse(&self.buf[..n], out),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // (Not expected: the watch dropped, the folder walked and watched again.)
                Err(_) => {
                    out.push(Heard::Ended);
                    break;
                }
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
impl Watch {
    /// None here.
    pub(super) fn new(_dir: &Path) -> io::Result<Watch> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "this system has no folder watch here (Linux only so far)",
        ))
    }

    pub(super) fn heard(&mut self, _out: &mut Vec<Heard>) {}
}

/// The system's error said plainly where its own words mislead (`ENOSPC` is about watches,
/// not the disk).
#[cfg(target_os = "linux")]
fn why(e: io::Error) -> io::Error {
    match e.raw_os_error() {
        Some(libc::ENOSPC) => io::Error::other(
            "the machine's folder watches are all taken (fs.inotify.max_user_watches)",
        ),
        Some(libc::EMFILE) => io::Error::other(
            "the machine's inotify instances are all taken (fs.inotify.max_user_instances), \
             or the program's open files",
        ),
        _ => e,
    }
}

/// The events in `buf`, as a read of inotify gives them (whole events only).
#[cfg(target_os = "linux")]
fn parse(buf: &[u8], out: &mut Vec<Heard>) {
    use std::os::unix::ffi::OsStrExt as _;
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
    };
    let mut at = 0usize;
    while at + HEAD <= buf.len() {
        let (Some(mask), Some(len)) = (word(at + 4), word(at + 12)) else {
            break;
        };
        let end = at + HEAD + len as usize;
        let Some(name) = buf.get(at + HEAD..end) else {
            // (Not as inotify gives them: taken as some lost.)
            out.push(Heard::Lost);
            break;
        };
        at = end;
        if mask & IN_Q_OVERFLOW != 0 {
            out.push(Heard::Lost);
        } else if mask & (IN_IGNORED | IN_DELETE_SELF | IN_MOVE_SELF | IN_UNMOUNT) != 0 {
            out.push(Heard::Ended);
        } else {
            let name = name.split(|b| *b == 0).next().unwrap_or_default();
            // (No name: the folder itself.)
            if !name.is_empty() {
                out.push(Heard::Name(std::ffi::OsStr::from_bytes(name).to_owned()));
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    /// One event as inotify gives it, its name NUL-padded to `pad` bytes.
    fn event(mask: u32, name: &str, pad: usize) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&1i32.to_ne_bytes());
        b.extend_from_slice(&mask.to_ne_bytes());
        b.extend_from_slice(&0u32.to_ne_bytes());
        b.extend_from_slice(&(pad as u32).to_ne_bytes());
        let mut n = name.as_bytes().to_vec();
        n.resize(pad, 0);
        b.extend_from_slice(&n);
        b
    }

    /// Names, an overflow and the watch's end read from inotify's events; one cut short
    /// taken as some lost.
    #[test]
    fn events_are_read() {
        let mut buf = event(IN_CREATE, "f1.json", 16);
        buf.extend(event(IN_Q_OVERFLOW, "", 0));
        buf.extend(event(IN_MOVED_TO, "a-much-longer-name.offer.json", 32));
        buf.extend(event(IN_DELETE_SELF, "", 0));
        buf.extend(event(IN_IGNORED, "", 0));
        let mut out = Vec::new();
        parse(&buf, &mut out);
        assert_eq!(
            out,
            [
                Heard::Name("f1.json".into()),
                Heard::Lost,
                Heard::Name("a-much-longer-name.offer.json".into()),
                Heard::Ended,
                Heard::Ended,
            ]
        );
        let cut = event(IN_CREATE, "f2", 16);
        let mut out = Vec::new();
        parse(&cut[..20], &mut out);
        assert_eq!(out, [Heard::Lost]);
    }

    /// A folder that isn't there yet: `NotFound` (watched once it is).
    #[test]
    fn no_folder_is_not_found() {
        let d = idn_common::testing::TempDir::new("idn-sm-files-watch-none");
        let e = Watch::new(&d.path().join("not-yet"))
            .err()
            .expect("no folder");
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
