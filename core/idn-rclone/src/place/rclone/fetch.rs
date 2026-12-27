//! A file fetched from the remote to this machine, and what a fetch cut short left here.

use super::*;
use std::io::Read;

impl RclonePlace<'_> {
    /// The file `path` of the remote copied by rclone to the file `name` in the folder
    /// `to` of this machine; `false`: it isn't in the remote.
    pub(super) fn copy_here(
        &self,
        path: &str,
        to: &str,
        name: &str,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<bool> {
        let (dir, file) = split(path);
        // (`Inplace`: written under the name given, not under one rclone makes up beside it
        // and would leave there if it ended half way.)
        match self.job_watched(
            "operations/copyfile",
            json!({"srcFs": self.remote.fs(dir), "srcRemote": file,
                "dstFs": to, "dstRemote": name, "_config": {"Inplace": true}}),
            look,
        ) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The file `here` streamed into `sink` a piece at a time: its length.
    pub(super) fn stream(
        &self,
        here: &Path,
        sink: &mut dyn FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<u64> {
        let mut f = File::open(here)?;
        let mut buf = vec![0u8; CHUNK];
        let mut done = 0u64;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Err(stopped());
            }
            let n = f.read(&mut buf)?;
            if n == 0 {
                return Ok(done);
            }
            sink(&buf[..n])?;
            done += n as u64;
        }
    }
}

/// The name of a file rclone fetches into the folder it is for ([`Place::read_into`]):
/// `idn-<16 hex digits>.part`.
pub(super) const PART_PREFIX: &str = "idn-";
pub(super) const PART_END: &str = ".part";

/// How long nothing came to such a file before it counts as left behind.
const PART_LEFT: Duration = Duration::from_secs(3600);

/// The files in the folder `dir` itself that a program ended in the middle of a fetch left
/// there, removed: those named as rclone is told to fetch into it, untouched for an hour
/// (another program may be fetching into the same folder). Whatever can't be removed is left.
pub fn clear_parts(dir: &Path) {
    let before = idn_common::epoch::secs().saturating_sub(PART_LEFT.as_secs());
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let digits = name
            .to_str()
            .and_then(|n| n.strip_prefix(PART_PREFIX)?.strip_suffix(PART_END));
        let ours =
            digits.is_some_and(|d| d.len() == 16 && d.bytes().all(|b| b.is_ascii_hexdigit()));
        if ours
            && e.metadata()
                .is_ok_and(|m| m.is_file() && crate::place::folder::last_touched(&m) < before)
        {
            let _ = std::fs::remove_file(e.path());
        }
    }
}
