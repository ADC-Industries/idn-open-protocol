//! A location opened ([`Opened`]): a [`Place`] of one shape whatever kind the location is,
//! that its user owns. A folder and an S3 store are reached by IDN's own code; for the
//! other kinds an rclone is started when the first use needs one, shared by all uses of
//! that location in this program, and ended with the last ([`Programs`]).

use crate::Location;
use crate::limit::Limiter;
use crate::speed::{Busy, Limited, Member, Speed};
use idn_common::sync::LockOk as _;
use idn_rclone::place::{
    Calls, FolderPlace, Found, Place, PutAs, RclonePlace, S3Place, Sent, Trouble, told,
};
use idn_rclone::{Rclone, Remote};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// How long after a stop it is seen while a transfer waits for its limit.
const STOP_STEP: Duration = Duration::from_millis(100);

/// The folder in the programs' work files that places are read by way of ([`Temp`]).
const READING: &str = "reading";
/// How long nothing came to a folder there before it counts as left behind.
const READING_LEFT: Duration = Duration::from_secs(3600);

/// The program that reaches a location for us: rclone, or a stand-in in a test.
pub trait Program: Calls + Limited {
    /// It ended for good and isn't started again, or can't be reached any more.
    fn ended(&self) -> bool;
    /// Ended now, with all it does; every call after fails.
    fn halt(&self);
}

impl Program for Rclone {
    fn ended(&self) -> bool {
        self.gave_up() || self.is_deaf()
    }
    fn halt(&self) {
        Rclone::halt(self);
    }
}

/// What starts a [`Program`], its work files in the folder given, with a limit.
pub type Starter = Arc<dyn Fn(&Path, &str) -> io::Result<Arc<dyn Program>> + Send + Sync>;

/// A program running for a location, ended with its last user.
pub(crate) struct Running {
    program: Arc<dyn Program>,
    member: Member,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.program.halt();
    }
}

/// The programs running for locations, one for each that needs one.
pub(crate) struct Programs {
    work: PathBuf,
    start: Starter,
    running: Mutex<HashMap<String, Slot>>,
}

/// A location's program. (Held while one is started: a second user waits for that one.)
type Slot = Arc<Mutex<Weak<Running>>>;

impl Programs {
    /// Their work files in `work`; `None`: rclone.
    pub(crate) fn new(work: &Path, start: Option<Starter>) -> Programs {
        clear_reading(&work.join(READING), READING_LEFT);
        Programs {
            work: work.to_owned(),
            start: start.unwrap_or_else(|| {
                Arc::new(|work: &Path, limit: &str| {
                    let r: Arc<dyn Program> = Arc::new(Rclone::start_with(work, limit)?);
                    Ok(r)
                })
            }),
            running: Mutex::new(HashMap::new()),
        }
    }

    fn slot(&self, id: &str) -> Slot {
        self.running
            .lock_ok()
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    /// The location `id`'s, started if it isn't running.
    fn get(&self, id: &str, speed: &Arc<Speed>) -> io::Result<Arc<Running>> {
        let kept = self.slot(id);
        let mut slot = kept.lock_ok();
        if let Some(r) = slot.upgrade().filter(|r| !r.program.ended()) {
            return Ok(r);
        }
        // (What fails here is this machine's, never "the location isn't there".)
        let program = (self.start)(&self.work.join("rclone").join(id), &speed.limit())
            .map_err(not_started)?;
        let r = Arc::new(Running {
            member: speed.join_any(program.clone()),
            program,
        });
        *slot = Arc::downgrade(&r);
        Ok(r)
    }

    /// Whether the location `id`'s runs now.
    pub(crate) fn runs(&self, id: &str) -> bool {
        // (One being started now doesn't yet.)
        let slot = self.slot(id);
        slot.try_lock().is_ok_and(|s| s.strong_count() > 0)
    }

    /// All that run now ended.
    pub(crate) fn stop(&self) {
        let slots: Vec<Slot> = self.running.lock_ok().values().cloned().collect();
        for s in slots {
            let r = s.lock_ok().upgrade();
            if let Some(r) = r {
                r.program.halt();
            }
        }
    }
}

/// An rclone that couldn't be started ([`not_started`]): why.
#[derive(Debug)]
pub(crate) struct NotStarted(io::Error);

impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for NotStarted {}

fn not_started(e: io::Error) -> io::Error {
    io::Error::other(NotStarted(e))
}

/// The code of an error that says the program reaching the location couldn't be started
/// here: `not_installed`, `not_started`; `None` for any other error.
pub(crate) fn start_code(e: &io::Error) -> Option<&'static str> {
    let why = e.get_ref()?.downcast_ref::<NotStarted>()?;
    Some(match why.0.kind() {
        io::ErrorKind::NotFound => "not_installed",
        _ => "not_started",
    })
}

/// A folder of a location, open for use: a [`Place`] (all its calls), and the location's
/// limit. Cheap to open for a folder and an S3 store; the other kinds start an rclone when
/// no use of the location runs one.
///
/// The limit is kept by whoever moves the bytes: [`Opened::send`] and [`Opened::bring`] do;
/// a caller with a loop of its own asks [`Opened::limiter`] (or
/// [`Opened::limiter_down`]) how long to wait after each piece, with [`Opened::sending`] (or
/// [`Opened::fetching`]) kept meanwhile. For a kind reached through rclone those have
/// nothing to say, as rclone keeps the limit itself: a caller needn't ask which it is.
pub struct Opened {
    place: Box<dyn Place>,
    location: Location,
    folder: String,
    stop: Arc<AtomicBool>,
    up: (Arc<Limiter>, Option<Member>),
    down: (Arc<Limiter>, Option<Member>),
    /// (Dropped after the place that calls it, and then what it left.)
    running: Option<Arc<Running>>,
    _temp: Option<Temp>,
    /// The location in the list now, to see a change.
    now: Box<dyn Fn() -> Option<Location> + Send + Sync>,
}

impl std::ops::Deref for Opened {
    type Target = dyn Place;
    fn deref(&self) -> &Self::Target {
        &*self.place
    }
}

/// Opens `folder` of `location` ([`crate::Storage::open_location`]).
pub(crate) fn open(
    programs: &Programs,
    location: &Location,
    folder: &str,
    speed: &Arc<Speed>,
    stop: Arc<AtomicBool>,
    now: Box<dyn Fn() -> Option<Location> + Send + Sync>,
) -> io::Result<Opened> {
    location.check()?;
    let folder = folder.trim_matches('/').to_owned();
    if !folder.is_empty() && !idn_rclone::path::is_path(&folder) {
        return Err(told(
            Trouble::BadPath,
            format!("{folder}: not a folder in a location"),
        ));
    }
    let remote = &location.remote;
    let (mut running, mut own_temp) = (None, None);
    let place: Box<dyn Place> = match remote {
        Remote::Folder { .. } => {
            Box::new(FolderPlace::under(remote, &folder)?.noted_in(&programs.work))
        }
        Remote::S3 { .. } => {
            Box::new(S3Place::new(&remote.under(&folder))?.stopped_by(stop.clone()))
        }
        _ => {
            let r = programs.get(&location.id, speed)?;
            // (Read by way of a folder of its own: two uses never share a file there.)
            let temp = programs
                .work
                .join(READING)
                .join(idn_open_protocol::random::token_hex(16));
            let calls: Arc<dyn Calls> = r.program.clone();
            let place = RclonePlace::shared(calls, &remote.under(&folder), &temp, stop.clone());
            (running, own_temp) = (Some(r), Some(Temp(temp)));
            Box::new(place)
        }
    };
    let limited = |l: Limiter| {
        let l = Arc::new(l);
        let m = speed.join(&l);
        (l, Some(m))
    };
    let (up, down) = match running {
        Some(_) => Default::default(),
        None => (
            limited(Limiter::new(&speed.limit())),
            limited(Limiter::down(&speed.limit())),
        ),
    };
    Ok(Opened {
        place,
        location: location.clone(),
        folder,
        stop,
        up,
        down,
        running,
        _temp: own_temp,
        now,
    })
}

impl Opened {
    /// The location, as it was when this was opened.
    pub fn location(&self) -> &Location {
        &self.location
    }

    /// The folder in it that is this place's top.
    pub fn folder(&self) -> &str {
        &self.folder
    }

    /// Whether this is to be opened again: the location [changed](Opened::changed), or the
    /// program that reaches it for this ended for good (one kept open long went on with it,
    /// every call failing).
    pub fn stale(&self) -> bool {
        self.changed() || self.running.as_ref().is_some_and(|r| r.program.ended())
    }

    /// Whether the location is another now, or gone: what fails here says nothing of the one
    /// in the list. (A new name, or a new limit, which this has already, isn't such a change. A
    /// location that was never in the list doesn't change.)
    pub fn changed(&self) -> bool {
        match (self.now)() {
            Some(l) => l.remote != self.location.remote || l.scope != self.location.scope,
            None => true,
        }
    }

    /// What says how long to wait after each piece sent.
    pub fn limiter(&self) -> &Arc<Limiter> {
        &self.up.0
    }

    /// What says how long to wait after each piece fetched.
    pub fn limiter_down(&self) -> &Arc<Limiter> {
        &self.down.0
    }

    fn busy(&self, own: &Option<Member>) -> Option<Busy> {
        own.as_ref()
            .or(self.running.as_ref().map(|r| &r.member))
            .map(Member::busy)
    }

    /// Kept while something is sent: the location's limit is shared by those that are.
    pub fn sending(&self) -> Option<Busy> {
        self.busy(&self.up.1)
    }

    /// Kept while something is fetched.
    pub fn fetching(&self) -> Option<Busy> {
        self.busy(&self.down.1)
    }

    /// [`Place::put`] within the location's limit, waiting while transfers are paused. Given
    /// up when `go_on` says no, which is asked while it waits too.
    pub fn send(
        &self,
        path: &str,
        from: &Path,
        with: PutAs<'_>,
        go_on: &dyn Fn() -> bool,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<()> {
        let _busy = self.sending();
        let mut told = 0;
        self.put(path, from, with, &mut |done, size| {
            self.waited(&self.up.0, &mut told, done, go_on) && moved(done, size)
        })
    }

    /// [`Place::fetch`] within the location's limit, as [`Opened::send`]. What an earlier try
    /// left of it (`NAME.part`) isn't fetched again, nor waited for.
    pub fn bring(
        &self,
        path: &str,
        to: &Path,
        go_on: &dyn Fn() -> bool,
        moved: &mut dyn FnMut(u64, u64) -> bool,
    ) -> io::Result<bool> {
        let _busy = self.fetching();
        let part = idn_rclone::place::beside(to, ".part")?;
        let mut told = std::fs::metadata(part).map_or(0, |m| m.len());
        self.fetch(path, to, &mut |done, size| {
            self.waited(&self.down.0, &mut told, done, go_on) && moved(done, size)
        })
    }

    /// [`Place::check_kept`], what is read back for it within the location's limit; given up
    /// when `go_on` says no.
    pub fn check(
        &self,
        path: &str,
        sent: &Sent<'_>,
        go_on: &dyn Fn() -> bool,
    ) -> io::Result<Found> {
        let _busy = self.fetching();
        let mut told = 0;
        self.check_kept(path, sent, &mut |done| {
            self.waited(&self.down.0, &mut told, done, go_on)
        })
    }

    /// What the limit asks for the bytes since `told` waited, `false` when stopped or when
    /// `go_on` says no.
    fn waited(&self, limit: &Limiter, told: &mut u64, done: u64, go_on: &dyn Fn() -> bool) -> bool {
        let mut wait = limit.owe(done.saturating_sub(*told));
        *told = done;
        while go_on() && !self.stop.load(Ordering::Relaxed) {
            if wait.is_zero() {
                return true;
            }
            let step = wait.min(STOP_STEP);
            std::thread::sleep(step);
            wait -= step;
        }
        false
    }
}

/// The folders of [`Temp`] in `dir` that a program ended in the middle of a read left behind,
/// removed: those nothing came to for `left` (another program may read by way of its own there).
fn clear_reading(dir: &Path, left: Duration) {
    let old = |at: &Path| {
        let changed = std::fs::metadata(at).and_then(|m| m.modified());
        changed.is_ok_and(|t| t.elapsed().is_ok_and(|e| e > left))
    };
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let at = e.path();
        let files = std::fs::read_dir(&at).into_iter().flatten().flatten();
        if old(&at) && files.into_iter().all(|f| old(&f.path())) {
            let _ = std::fs::remove_dir_all(&at);
        }
    }
}

/// The folder a place is read by way of, removed with it.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_read_cut_short_left_is_removed_once_old() {
        let d = idn_common::testing::TempDir::new("storage-reading");
        let one = d.join("reading/0123");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(one.join("fetched-0"), b"half").unwrap();
        clear_reading(&d.join("reading"), Duration::from_secs(60));
        assert!(one.join("fetched-0").exists());
        std::thread::sleep(Duration::from_millis(50));
        clear_reading(&d.join("reading"), Duration::from_millis(10));
        assert!(!one.exists() && d.join("reading").exists());
        clear_reading(&d.join("none"), Duration::ZERO);
    }
}
