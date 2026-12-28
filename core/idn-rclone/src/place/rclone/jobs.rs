//! rclone's calls run as its jobs, looked at until they end or are stopped, and its listings.

use super::*;
use idn_common::backoff::Backoff;

/// The first wait before a job is looked at; each wait after is twice the one before.
const LOOK_FIRST: Duration = Duration::from_millis(20);
/// The longest wait between looks at a job running.
const LOOK_MOST: Duration = Duration::from_millis(500);

/// The least a call to rclone has to be answered in, also about a job at its end (or past it:
/// to stop it).
const CALL_LEAST: Duration = Duration::from_secs(2);

impl RclonePlace<'_> {
    /// `e` with no secret of the remote's in what it says, and its [`Trouble`] told.
    pub(super) fn said(&self, e: io::Error) -> io::Error {
        if e.kind() == io::ErrorKind::Interrupted {
            return e;
        }
        let text = self.remote.hide(&e.to_string());
        if rc::refused(&text) {
            told(Trouble::Refused, text)
        } else if e.kind() == io::ErrorKind::Other && unreached(&text) {
            told(Trouble::NotReached, text)
        } else {
            reworded(e, text)
        }
    }

    /// `method` run as rclone's job, looked at until it ends (its output, or its error)
    /// or `stop` is set (the job told to stop).
    pub(super) fn job(&self, method: &str, params: Value) -> io::Result<Value> {
        self.job_watched(method, params, &mut |_| Ok(()))
    }

    /// [`RclonePlace::job`], `look` called with the job's stats group at each look: an
    /// error from it stops the job and is returned.
    pub(super) fn job_watched(
        &self,
        method: &str,
        params: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        self.job_until(&self.stop, method, params, look)
    }

    /// [`RclonePlace::job_watched`], stopped by `stop` instead of the place's own.
    fn job_until(
        &self,
        stop: &AtomicBool,
        method: &str,
        params: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        self.job_known(stop, method, params, &mut None, look)
    }

    /// `method` run as a job a stop doesn't end before [`MOVE_GRACE`] has passed since it was
    /// seen; `begun` as [`RclonePlace::job_known`]'s.
    pub(super) fn job_through(
        &self,
        method: &str,
        params: Value,
        begun: &mut Option<u64>,
    ) -> io::Result<Value> {
        let mut since: Option<Instant> = None;
        self.job_known(&NEVER, method, params, begun, &mut |_| {
            if self.stop.load(Ordering::Relaxed)
                && since.get_or_insert_with(Instant::now).elapsed() >= MOVE_GRACE
            {
                return Err(stopped());
            }
            Ok(())
        })
    }

    /// [`RclonePlace::job_until`], `begun` given the job's number once it has one.
    pub(super) fn job_known(
        &self,
        stop: &AtomicBool,
        method: &str,
        params: Value,
        begun: &mut Option<u64>,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        self.job_by(None, stop, method, params, begun, look)
    }

    /// [`RclonePlace::job_known`], no call to rclone waited for past `until` when given (`look`
    /// ends the job then).
    fn job_by(
        &self,
        until: Option<Instant>,
        stop: &AtomicBool,
        method: &str,
        mut params: Value,
        begun: &mut Option<u64>,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Value> {
        let left = || until.map(|u| u.saturating_duration_since(Instant::now()));
        // (rclone runs on this machine: a call near the end still has the time to be answered.)
        let ask = |method: &str, params: &Value| match left() {
            Some(left) => self.r.call_within(method, params, left.max(CALL_LEAST)),
            None => self.r.call(method, params),
        };
        if stop.load(Ordering::Relaxed) {
            return Err(stopped());
        }
        params["_async"] = json!(true);
        let started = ask(method, &params).map_err(|e| self.said(e))?;
        let id = started["jobid"].as_u64().ok_or_else(|| {
            io::Error::other(
                self.remote
                    .hide(&format!("rclone {method}: no job: {started}")),
            )
        })?;
        *begun = Some(id);
        let group = format!("job/{id}");
        let forget = || {
            let group = json!({ "group": group.as_str() });
            let _ = ask("core/stats-delete", &group);
        };
        let mut waits = Backoff::new(LOOK_FIRST, LOOK_MOST);
        loop {
            let wait = left().map_or(LOOK_MOST, |l| l.max(LOOK_FIRST));
            let looked = if wait_unless_stopped(waits.next().min(wait), stop) {
                look(&group)
            } else {
                Err(stopped())
            };
            if let Err(e) = looked {
                let _ = ask("job/stop", &json!({ "jobid": id }));
                return Err(e);
            }

            let s = ask("job/status", &json!({ "jobid": id })).map_err(|e| self.said(e))?;
            if s["finished"] == true {
                forget();
                return rc::job_result(method, &s).map_err(|e| self.said(e));
            }
        }
    }

    /// rclone's listing of the folder `dir` with the options `opt`: its entries; `None`
    /// when it isn't there.
    pub(super) fn list(&self, dir: &str, opt: Value) -> io::Result<Option<Vec<Value>>> {
        self.list_at(&self.remote.fs(folder(dir)?), opt, &mut |_| Ok(()))
    }

    /// The folders of the folder rclone takes as `fs` listed, to see whether it answers: an
    /// error when it doesn't by `until`, the end of the reach this look is part of.
    pub(super) fn answers(&self, fs: &str, until: Instant) -> io::Result<()> {
        let most = self.reach_most.as_secs().max(1);
        let late = || {
            told(
                Trouble::NotReached,
                format!(
                    "rclone operations/list: no answer within {most} s (the remote can't be \
                     reached: check its address and the network)"
                ),
            )
        };
        if Instant::now() >= until {
            return Err(late());
        }
        let mut in_time = |_: &str| {
            if Instant::now() < until {
                Ok(())
            } else {
                Err(late())
            }
        };
        let params = json!({"fs": fs, "remote": "", "opt": folders_only()});
        let method = "operations/list";
        match self.job_by(
            Some(until),
            &self.stop,
            method,
            params,
            &mut None,
            &mut in_time,
        ) {
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            // (rclone itself gave no answer to the call in the time left.)
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                Err(late())
            }
            Err(e) => Err(e),
        }
    }

    /// [`RclonePlace::list`] of the folder rclone takes as `fs`, `look` as
    /// [`RclonePlace::job_watched`] calls it.
    fn list_at(
        &self,
        fs: &str,
        opt: Value,
        look: &mut dyn FnMut(&str) -> io::Result<()>,
    ) -> io::Result<Option<Vec<Value>>> {
        let params = json!({"fs": fs, "remote": "", "opt": opt});
        match self.job_watched("operations/list", params, look) {
            Ok(v) => Ok(Some(v["list"].as_array().cloned().unwrap_or_default())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The file `at` of a job that was stopped removed: tried for a second, while rclone lets
/// go of it (some systems don't remove a file that is open).
pub(super) fn remove_left(at: &Path) {
    for _ in 0..10 {
        match std::fs::remove_file(at) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => std::thread::sleep(STOP_STEP),
            _ => return,
        }
    }
}

/// Whether rclone's error `text` says that no connection was made or that it broke off.
fn unreached(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "connection refused",
        "actively refused",
        "connection reset",
        "forcibly closed",
        "i/o timeout",
        "no route to host",
        "network is unreachable",
        "no such host",
    ]
    .iter()
    .any(|s| text.contains(s))
}

/// Waits `d`, or until `stop` is set: whether the whole wait passed without a stop.
pub fn wait_unless_stopped(d: Duration, stop: &AtomicBool) -> bool {
    let end = Instant::now() + d;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(STOP_STEP));
    }
}
