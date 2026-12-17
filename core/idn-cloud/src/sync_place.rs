//! The media library's sync of chosen sets ([`idn_library::sync`]) through a shared place
//! in the site's cloud remote: [`SyncPlace`] (the place, over a running rclone) and
//! [`SyncKeeper`] (a library's place kept to the site's backup plan: `<folder>/sync` of
//! its remote, in its hours and at its speed, shared with the backup's copy ([`Speed`]),
//! through an rclone of its own started only while the library syncs a set).

use crate::speed::Member;
use crate::{Plan, Rclone, Speed};
use idn_common::sync::LockOk as _;
use idn_library::server::LibraryServer;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// The working folder of the rclone the library's sync goes through (in the program's
/// folder), left out of site backups.
pub const SYNC_WORK: &str = "sync-rclone";
/// The sync's folder under the plan's in the remote.
pub const SYNC_FOLDER: &str = "sync";

/// The library's sync ([`idn_library::sync::Place`]) over a shared place in a remote
/// ([`crate::Place`]), used inside the hours it is given (the plan's) or at any time.
///
/// A folder is read only once it is known to be there (made, listed, or looked for from
/// its parent): rclone logs a read of what isn't there as an error, and the sync looks at
/// folders other campuses haven't made yet every few seconds.
pub struct SyncPlace {
    place: crate::Place,
    /// The local hours it may be used in (from, to; the same: all day); `None`: any time.
    hours: Mutex<Option<(u8, u8)>>,
    /// Folders known to be there ("" the place's own).
    known: Mutex<BTreeSet<String>>,
    /// Its rclone's share of the plan's speed ([`SyncPlace::sharing`]): busy while a file
    /// is sent or fetched.
    member: Option<Member>,
}

impl SyncPlace {
    /// `place` for the sync, its folder made, used inside `hours` (from, to) or at any
    /// time.
    pub fn new(place: crate::Place, hours: Option<(u8, u8)>) -> io::Result<SyncPlace> {
        place.mkdir("")?;
        Ok(SyncPlace {
            place,
            hours: Mutex::new(hours),
            known: Mutex::new(BTreeSet::from([String::new()])),
            member: None,
        })
    }

    /// Its rclone sharing a speed as `member` ([`Speed::join`]): marked busy while a file
    /// is sent or fetched.
    pub fn sharing(mut self, member: Member) -> SyncPlace {
        self.member = Some(member);
        self
    }

    /// The hours it may be used in changed (`None`: any time).
    pub fn set_hours(&self, hours: Option<(u8, u8)>) {
        *self.hours.lock_ok() = hours;
    }

    /// The folder `folder` (under the plan's own) of `plan`'s remote, reached through
    /// `rc` (started with the plan's speed: `Rclone::start_with`, or sharing it:
    /// [`SyncPlace::sharing`]), in the plan's hours.
    pub fn for_plan(rc: Arc<Rclone>, plan: &Plan, folder: &str) -> io::Result<SyncPlace> {
        SyncPlace::new(
            crate::Place::new(rc, plan.remote.clone(), &under(&plan.folder, folder)),
            Some((plan.from_hour, plan.to_hour)),
        )
    }

    /// Whether folder `dir` is there: known, else looked for once its parent is.
    fn dir_there(&self, dir: &str) -> io::Result<bool> {
        let dir = dir.trim_matches('/');
        if self.known.lock_ok().contains(dir) {
            return Ok(true);
        }
        if !self.dir_there(parent(dir))? {
            return Ok(false);
        }
        let there = self.place.stat(dir)?.is_some_and(|e| e.is_dir);
        if there {
            self.known.lock_ok().insert(dir.to_owned());
        }
        Ok(there)
    }

    /// The folders above `path` known to be there (a file was just written in them).
    fn made(&self, path: &str) {
        let mut k = self.known.lock_ok();
        let mut d = parent(path.trim_matches('/'));
        while !d.is_empty() {
            k.insert(d.to_owned());
            d = parent(d);
        }
    }
}

/// `folder` under `top` in a remote (either may be "").
fn under(top: &str, folder: &str) -> String {
    [top.trim_matches('/'), folder.trim_matches('/')]
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/")
}

/// The folder `path` is in ("" the top).
fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// Whether a name in a listing is one the sync reads: not a file on its way (a hidden
/// one, or rclone's `.partial`).
fn listed(name: &str) -> bool {
    !name.starts_with('.') && !name.ends_with(".partial")
}

impl idn_library::sync::Place for SyncPlace {
    fn put(&self, path: &str, data: &[u8]) -> io::Result<()> {
        self.place.put(path, data)?;
        self.made(path);
        Ok(())
    }

    fn get(&self, path: &str) -> io::Result<Option<Vec<u8>>> {
        if !idn_library::sync::Place::exists(self, path)? {
            return Ok(None);
        }
        self.place.get(path)
    }

    fn list(&self, dir: &str) -> io::Result<Vec<String>> {
        if !self.dir_there(dir)? {
            return Ok(Vec::new());
        }
        let entries = self.place.list(dir)?;
        let mut names = Vec::with_capacity(entries.len());
        {
            let mut k = self.known.lock_ok();
            for e in entries {
                if !listed(&e.name) {
                    continue;
                }
                if e.is_dir {
                    k.insert(e.path.clone());
                }
                names.push(e.name);
            }
        }
        names.sort();
        Ok(names)
    }

    fn exists(&self, path: &str) -> io::Result<bool> {
        if !self.dir_there(parent(path.trim_matches('/')))? {
            return Ok(false);
        }
        Ok(self.place.stat(path)?.is_some_and(|e| !e.is_dir))
    }

    fn upload(&self, local: &Path, path: &str) -> io::Result<()> {
        let _busy = self.member.as_ref().map(Member::busy);
        self.place.upload(local, path, |_, _| {})?;
        self.made(path);
        Ok(())
    }

    fn download(&self, path: &str, local: &Path) -> io::Result<()> {
        let _busy = self.member.as_ref().map(Member::busy);
        self.place.download(path, local, |_, _| {})
    }

    fn in_hours(&self) -> bool {
        self.hours
            .lock_ok()
            .is_none_or(|(from, to)| crate::backup::in_hours(from, to))
    }
}

/// What a library's sync place is made from: the plan's remote and folder (its hours and
/// speed are changed in the place and its rclone as they are: [`SyncKeeper::follow`]).
/// `None`: no place (no plan, or the library syncs nothing through one).
fn sync_key(plan: Option<&Plan>, syncs: bool) -> Option<String> {
    let p = plan.filter(|_| syncs)?;
    Some(format!("{:?}", (p.remote.to_json(), &p.folder)))
}

/// A place given.
struct Given {
    /// What it was made from ([`sync_key`]).
    key: String,
    rc: Arc<Rclone>,
    place: Arc<SyncPlace>,
    /// The library it was given to.
    library: Weak<LibraryServer>,
}

impl Given {
    /// Taken back from the library, and its rclone stopped: a sync under way holds the
    /// place, and through it the rclone, until its file is sent; it fails now instead,
    /// and is tried again through the next place.
    fn take_back(self) {
        if let Some(l) = self.library.upgrade() {
            l.set_sync_place(None);
        }
        self.rc.halt();
    }
}

/// A library's sync place kept to the site's plan ([`SyncKeeper::follow`]): a
/// [`SyncPlace`] in `<folder>/sync` of the plan's remote, through an rclone of its own
/// (working folder [`SyncKeeper::new`]'s; the plan's speed shared with the backup's copy:
/// [`SyncKeeper::speed`]), while there is a plan and the library syncs a set through a
/// place (`LibraryServer::syncs_anything`); none, and that rclone stopped, otherwise. A
/// change of the plan's hours or speed is made in the place and its rclone as they run
/// (a file under way takes the new speed); another remote or folder makes a new place,
/// the old one's rclone stopped. Stopped ([`SyncKeeper::stop`]) or dropped, the place is
/// taken back from the library and its rclone stopped.
pub struct SyncKeeper {
    work: PathBuf,
    /// The plan's speed, shared by this place's rclone and the backup's copy here.
    speed: Arc<Speed>,
    /// The place given: what it was made from, its rclone, the library it was given to.
    running: Mutex<Option<Given>>,
    /// The last failure said (said once until another).
    said: Mutex<String>,
    /// What [`SyncKeeper::follow_soon`] was last asked to follow, not followed yet, and
    /// whether its thread runs.
    wanted: Mutex<(Option<Wanted>, bool)>,
    /// [`SyncKeeper::stop`] was called: no place is given again.
    stopped: AtomicBool,
}

/// A plan and a library to follow later (the library not kept alive by it).
type Wanted = (Option<Plan>, Weak<LibraryServer>);

impl SyncKeeper {
    /// A keeper whose rclone keeps its files in `work`.
    pub fn new(work: PathBuf) -> SyncKeeper {
        SyncKeeper {
            work,
            speed: Speed::new(""),
            running: Mutex::new(None),
            said: Mutex::new(String::new()),
            wanted: Mutex::new((None, false)),
            stopped: AtomicBool::new(false),
        }
    }

    /// The plan's speed its place's rclone takes a share of: the backup's copy on this
    /// machine is to share it too ([`crate::Backup::start_sharing`]), so that together they
    /// stay within it.
    pub fn speed(&self) -> Arc<Speed> {
        self.speed.clone()
    }

    /// [`SyncKeeper::follow`] on a thread of its own: starting rclone may take seconds,
    /// which the caller (a program's tick, a link's request) doesn't wait for. Asked
    /// again meanwhile, the last asked for is followed after.
    pub fn follow_soon(
        self: &Arc<Self>,
        plan: Option<&Plan>,
        library: Option<&Arc<LibraryServer>>,
    ) {
        let mut w = self.wanted.lock_ok();
        if w.1 {
            // (Its thread runs: this one followed after what it does now.)
            w.0 = Some((
                plan.cloned(),
                library.map_or_else(Weak::new, Arc::downgrade),
            ));
            return;
        }
        // (Nothing to change, as most calls, or only the hours or speed: no thread.)
        let want = self.want(plan, library);
        {
            let r = self.running.lock_ok();
            if same_place(r.as_ref(), want.as_deref(), library) {
                self.retune(r.as_ref(), plan);
                return;
            }
        }
        w.0 = Some((
            plan.cloned(),
            library.map_or_else(Weak::new, Arc::downgrade),
        ));
        w.1 = true;
        drop(w);
        let me = self.clone();
        let spawned = std::thread::Builder::new()
            .name("idn-cloud-sync-follow".into())
            .spawn(move || {
                loop {
                    let next = {
                        let mut w = me.wanted.lock_ok();
                        let next = w.0.take();
                        if next.is_none() {
                            w.1 = false;
                        }
                        next
                    };
                    let Some((plan, library)) = next else { return };
                    me.follow(plan.as_ref(), library.upgrade().as_ref());
                }
            });
        if spawned.is_err() {
            // (Followed at the next call.)
            self.wanted.lock_ok().1 = false;
        }
    }

    /// The place taken back from the library and its rclone stopped, for good: the
    /// program that kept it is stopping.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.wanted.lock_ok().0 = None;
        self.follow(None, None);
    }

    /// The place made to follow `plan` (the site's, with its remote; `None`: none) for
    /// `library` (`None`: none open): given, changed or taken away. Cheap when nothing
    /// changed; called when the plan changes and every minute or so (a set newly synced).
    pub fn follow(&self, plan: Option<&Plan>, library: Option<&Arc<LibraryServer>>) {
        let want = self.want(plan, library);
        let plan = plan.filter(|_| !self.stopped.load(Ordering::Relaxed));
        let mut r = self.running.lock_ok();
        if same_place(r.as_ref(), want.as_deref(), library) {
            self.retune(r.as_ref(), plan);
            return;
        }
        // (The old place taken away first, its rclone stopped with what it sends.)
        if let Some(g) = r.take() {
            g.take_back();
        }
        let (Some(key), Some(plan), Some(l)) = (want, plan, library) else {
            return;
        };
        self.speed.set_limit(&plan.limit);
        let made = Rclone::start_with(&self.work, &self.speed.limit()).and_then(|rc| {
            let rc = Arc::new(rc);
            let member = self.speed.join(&rc);
            SyncPlace::for_plan(rc.clone(), plan, SYNC_FOLDER).map(|p| (rc, p.sharing(member)))
        });
        match made {
            Ok((rc, place)) => {
                let place = Arc::new(place);
                l.set_sync_place(Some(place.clone()));
                *r = Some(Given {
                    key,
                    rc,
                    place,
                    library: Arc::downgrade(l),
                });
                self.said.lock_ok().clear();
            }
            Err(e) => {
                // (Tried again at the next look; said once.)
                let why = e.to_string();
                let mut said = self.said.lock_ok();
                if *said != why {
                    idn_open_protocol::log::log(&format!("library sync through the cloud: {why}"));
                    *said = why;
                }
            }
        }
    }
}

impl SyncKeeper {
    /// The place given (`running`, the one wanted) kept to `plan`'s hours and speed: the
    /// speed given to its rclone at once (its transfers under way take it), shared with
    /// the backup's copy.
    fn retune(&self, running: Option<&Given>, plan: Option<&Plan>) {
        let (Some(g), Some(p)) = (running, plan) else {
            return;
        };
        g.place.set_hours(Some((p.from_hour, p.to_hour)));
        self.speed.set_limit(&p.limit);
    }

    /// What the place for `plan` and `library` is made from ([`sync_key`]); none once
    /// stopped.
    fn want(&self, plan: Option<&Plan>, library: Option<&Arc<LibraryServer>>) -> Option<String> {
        let plan = plan.filter(|_| !self.stopped.load(Ordering::Relaxed));
        library.and_then(|l| sync_key(plan, l.syncs_anything()))
    }
}

/// Whether the place given (`running`) is the one wanted (`want` for `library`).
fn same_place(
    running: Option<&Given>,
    want: Option<&str>,
    library: Option<&Arc<LibraryServer>>,
) -> bool {
    match (running, want, library) {
        (Some(g), Some(key), Some(l)) => {
            g.key == key && std::ptr::eq(g.library.as_ptr(), Arc::as_ptr(l))
        }
        (None, None, _) => true,
        _ => false,
    }
}

impl Drop for SyncKeeper {
    fn drop(&mut self) {
        // (The library holds the place, and through it the rclone: let go of here and
        // stopped, not left running for the life of the library.)
        let given = self.running.lock_ok().take();
        if let Some(g) = given {
            g.take_back();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Remote;

    #[test]
    fn a_sync_place_only_with_a_plan_and_a_set_synced() {
        let plan = Plan {
            remote: Remote::Folder {
                path: "/mnt/nas".into(),
            },
            folder: "IDN".into(),
            machine: "Stage PC (3fa9c1)".into(),
            limit: "5M".into(),
            ..Default::default()
        };
        assert_eq!(sync_key(None, true), None);
        assert_eq!(sync_key(Some(&plan), false), None);
        let k = sync_key(Some(&plan), true).unwrap();
        // The same plan for another machine: the same place.
        let other = Plan {
            machine: "Lobby (aa11bb)".into(),
            ..plan.clone()
        };
        assert_eq!(sync_key(Some(&other), true).unwrap(), k);
        // Only another speed or hours: the same place, changed as it runs (its rclone
        // told the speed), not made again.
        let slower = Plan {
            limit: "1M".into(),
            ..plan.clone()
        };
        assert_eq!(sync_key(Some(&slower), true).unwrap(), k);
        let unlimited = Plan {
            limit: String::new(),
            to_hour: 6,
            ..plan.clone()
        };
        assert_eq!(sync_key(Some(&unlimited), true).unwrap(), k);
        // Another remote or folder: made again.
        let elsewhere = Plan {
            remote: Remote::Folder {
                path: "/mnt/other".into(),
            },
            ..plan.clone()
        };
        assert_ne!(sync_key(Some(&elsewhere), true).unwrap(), k);
        let folder = Plan {
            folder: "IDN2".into(),
            ..plan.clone()
        };
        assert_ne!(sync_key(Some(&folder), true).unwrap(), k);
        // No plan, no library: nothing kept, nothing started.
        let keeper = SyncKeeper::new(std::env::temp_dir().join("idn-sm-sync-none"));
        keeper.follow(None, None);
        keeper.follow(Some(&plan), None);
        assert!(keeper.running.lock_ok().is_none());
    }

    #[test]
    fn paths_in_a_shared_place() {
        assert_eq!(under("IDN", SYNC_FOLDER), "IDN/sync");
        assert_eq!(under("/", "sync"), "sync");
        assert_eq!(parent("set/c/campus/000000000001"), "set/c/campus");
        assert_eq!(parent("set"), "");
        assert_eq!(parent(""), "");
        assert!(listed("000000000001"));
        assert!(listed("about"));
        assert!(!listed(".about.part"));
        assert!(!listed("about.a1b2c3.partial"));
    }
}
