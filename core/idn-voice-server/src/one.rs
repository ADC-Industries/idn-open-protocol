//! One Voice server a folder: the one that runs holds [`FILE`] locked. The lock goes with the
//! program, however it ends; the file stays, and says nothing by being there.

use idn_common::code::Code;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

/// The file in Voice's folder.
pub const FILE: &str = "server.lock";

/// How long a start waits for one that is just stopping.
const LET_GO: Duration = Duration::from_secs(1);

/// The lock on Voice's folder `dir` taken, before anything in it is written; `in_use` while
/// another Voice server has it, in this process or another. (`None`: a disk without locks.)
pub(crate) fn take(dir: &Path) -> io::Result<Option<File>> {
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(FILE))?;
    let until = Instant::now() + LET_GO;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(TryLockError::Error(_)) => return Ok(None),
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(Code::InUse.io_as(
                    io::ErrorKind::AddrInUse,
                    format_args!(
                        "another Voice server runs on {}: stop that one first",
                        dir.display()
                    ),
                ));
            }
        }
    }
}

/// Whether a Voice server runs beside the Site Manager whose folder is `dir`, with its store
/// open or not.
pub fn runs_on(dir: &Path) -> bool {
    let file = OpenOptions::new()
        .write(true)
        .open(dir.join("voice").join(FILE));
    // (Shared: two that look at once don't take each other for one that runs.)
    file.is_ok_and(|f| matches!(f.try_lock_shared(), Err(TryLockError::WouldBlock)))
}
