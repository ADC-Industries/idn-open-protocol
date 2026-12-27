//! A file sent to the remote, and what a send cut short left there removed.

use super::jobs::remove_left;
use super::*;
use std::time::UNIX_EPOCH;

/// What a file sent by way of the temporary folder is named there, before its number.
const SENDING: &str = "sending";

impl RclonePlace<'_> {
    /// What a job that failed or was stopped (`begun`, when it got that far) left of a file at
    /// `path`, where none was before it, removed: a short file under a real name would be
    /// taken for the whole one. After a stop too. One that can't be removed is logged, and is
    /// the next copy's to replace.
    pub(super) fn remove_short(&self, path: &str, begun: Option<u64>) {
        // (rclone may still be ending the job: what it leaves is there only then.)
        if let Some(id) = begun {
            let ending = || {
                let status = self.r.call("job/status", &json!({ "jobid": id }));
                status.is_ok_and(|s| s["finished"] != true)
            };
            let since = Instant::now();
            while since.elapsed() < MOVE_GRACE && ending() {
                std::thread::sleep(STOP_STEP);
            }
        }
        let params = json!({"fs": self.remote.fs(""), "remote": path});
        match self.job_through("operations/deletefile", params, &mut None) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                idn_open_protocol::log::log(&format!(
                    "copies: {path}: cut short, and what came of it can't be removed: {e}"
                ));
            }
            _ => {}
        }
    }

    /// The file `from` sent to `path` as it is, not by way of another name: one cut short
    /// may leave part of itself there. `begun` as [`RclonePlace::job_known`]'s.
    pub(super) fn send(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        begun: &mut Option<u64>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let size = std::fs::metadata(from)?.len();
        let plain = as_rclone_takes(from).is_some();
        let here = if plain {
            from.to_owned()
        } else {
            self.stand_in(from, with.modified)?
        };
        let (dir, name) = (here.parent(), here.file_name());
        let params = json!({
            "srcFs": dir.unwrap_or(Path::new("")).to_string_lossy(),
            "srcRemote": name.unwrap_or_default().to_string_lossy(),
            // (The remote's top and the whole path, as everywhere a file is written: rclone
            // keeps one view of the remote's folders for all of them.)
            "dstFs": self.remote.fs(""), "dstRemote": path,
            "_config": {"Inplace": true}});
        let method = "operations/copyfile";
        let sent = self.job_known(&self.stop, method, params, begun, &mut |group| {
            // (What it has so far; not known now: as none, and asked at the next look.)
            let bytes = self
                .r
                .call("core/stats", &json!({ "group": group }))
                .ok()
                .and_then(|s| s["bytes"].as_u64())
                .unwrap_or(0);
            if moved(bytes.min(size), size) {
                Ok(())
            } else {
                Err(stopped())
            }
        });
        if !plain {
            remove_left(&here);
        }
        sent?;
        if moved(size, size) {
            Ok(())
        } else {
            Err(stopped())
        }
    }

    /// The file `from`, whose path rclone would take for another, under a plain name in the
    /// temporary folder: a second name of it, or else a copy.
    fn stand_in(&self, from: &Path, modified: Option<u64>) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.temp)?;
        let n = self.next.fetch_add(1, Ordering::Relaxed);
        let here = self.temp.join(format!("{SENDING}-{n}"));
        // (One left by a program that was killed.)
        let _ = std::fs::remove_file(&here);
        if std::fs::hard_link(from, &here).is_err() {
            std::fs::copy(from, &here)?;
            if let Some(m) = modified {
                let f = File::options().write(true).open(&here)?;
                f.set_modified(UNIX_EPOCH + Duration::from_secs(m))?;
            }
        }
        Ok(here)
    }

    /// The file `from` sent under the name `new`, which is removed again when that fails
    /// (not after a stop: it is the next copy's to remove).
    pub(super) fn send_as(
        &self,
        new: &str,
        from: &Path,
        with: PutAs<'_>,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let sent = self.send(new, from, with, &mut None, moved);
        sent.inspect_err(|e| {
            if crate::place::trouble(e) != Trouble::Stopped {
                let _ = self.remove(new);
            }
        })
    }
}
