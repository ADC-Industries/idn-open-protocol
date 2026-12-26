//! A program's storage locations and all that goes with them ([`Storage`]).

use crate::health::{Event, Health, Registry, State, of_error, worst};
use crate::live::{Live, LiveNow, LiveRule, Order};
use crate::locations::{Listed, Locations, UsedBy, Uses};
use crate::machine::Machine;
use crate::open::{Opened, Programs, Starter};
use crate::{Allowed, Location, Space, Speed, WORK_DIR};
use idn_common::code::Code;
use idn_common::sync::LockOk as _;
use idn_rclone::Remote;
use idn_rclone::place::{PutAs, Trouble, sign_in_refused, told};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::time::Duration;

/// The longest a test takes, and how long after that it has to come to its end.
const TEST_WAIT: Duration = Duration::from_secs(60);
const TEST_END: Duration = Duration::from_secs(10);
/// The room of a location in use is asked for again after this (seconds).
const SPACE_EVERY: u64 = 900;
/// What the file a test writes is named, before its random end: hidden in a folder, and
/// told from a file of anybody's.
pub const TEST_FILE: &str = ".idn-test.";

/// The order to pause or slow transfers it follows, in the work folder: it holds for the
/// program started again too.
const LIVE_FILE: &str = "live.json";

type Sink = Arc<dyn Fn(&Event) + Send + Sync>;

/// A program's storage locations: the list, opening and testing them, their health, their
/// users, their speeds, and whether transfers are paused. One for each state folder in a
/// program ([`Storage::at`]), so all the features of the part that keeps its state there
/// share what is to be shared. Parts with folders of their own in one program (a Site Manager
/// and a Node) share only a location's speed, as the machine's other programs do.
pub struct Storage {
    /// Where work files go ([`WORK_DIR`] in the state folder).
    work: PathBuf,
    locations: Locations,
    health: Registry,
    /// Where each location is and how it is signed in to, by its id, as `health` speaks of it
    /// (`None`: its sign-in can't be opened).
    remotes: Mutex<HashMap<String, Option<Remote>>>,
    /// Who uses what.
    uses: Uses,
    speeds: Mutex<HashMap<String, Arc<Speed>>>,
    programs: Programs,
    live: Arc<Live>,
    /// The order it follows, kept in [`LIVE_FILE`].
    order: Mutex<Option<Order>>,
    machine: Option<Arc<Machine>>,
    sink: Mutex<Option<Sink>>,
    /// The locations being tested now.
    testing: Mutex<HashSet<String>>,
    /// Those that refuse the sign-in while removals are owed there, by their ids: said.
    owed_refused: Mutex<BTreeSet<String>>,
}

/// The features that use the location `id`, each name once.
fn users_of(uses: &UsedBy, id: &str) -> Vec<String> {
    let mut names: Vec<String> = uses
        .iter()
        .filter(|(_, i)| *i == id)
        .map(|((f, _), _)| f.clone())
        .collect();
    // (In the names' order already.)
    names.dedup();
    names
}

/// Whether the change `v` says that the files were moved, or may be left behind.
fn moved(v: &Value) -> io::Result<bool> {
    match &v["moved"] {
        Value::Null => Ok(false),
        m => m
            .as_bool()
            .ok_or_else(|| idn_common::err::invalid_input("moved: true or false")),
    }
}

/// An error where `change` makes the location `l` another place while `users` or `others` use
/// it, and it isn't said that this is meant (`moved`).
fn stays_for(
    l: &Listed,
    change: &Value,
    moved: bool,
    mut users: Vec<String>,
    others: &[String],
) -> io::Result<()> {
    users.extend_from_slice(others);
    if users.is_empty() || moved || !l.moves(change).map_err(idn_common::err::invalid_input)? {
        return Ok(());
    }
    Err(Code::InUse.io_as(
        io::ErrorKind::InvalidInput,
        format_args!(
            "remote: {} is in use by: {}, and this is another place (\"moved\": true: the \
             files were moved there, or may be left behind)",
            l.name,
            users.join(", ")
        ),
    ))
}

impl Storage {
    /// The locations kept in the state folder `dir`: the same one for every caller in this
    /// program while any holds it. Nothing is made there, and nothing started, before it is
    /// needed; with no list there [`Storage::open_location`] works all the same (a restore
    /// on a machine that has none yet).
    pub fn at(dir: &Path) -> Arc<Storage> {
        static ALL: OnceLock<Mutex<HashMap<PathBuf, Weak<Storage>>>> = OnceLock::new();
        let mut all = ALL.get_or_init(Mutex::default).lock_ok();
        all.retain(|_, s| s.strong_count() > 0);
        if let Some(s) = all.get(dir).and_then(Weak::upgrade) {
            return s;
        }
        let s = Storage::with(dir, None, Live::new(), Machine::this());
        all.insert(dir.to_owned(), Arc::downgrade(&s));
        s
    }

    /// One of its own, for a test: its programs started by `start` (`None`: rclone), paused
    /// by `live`, its transfers counted with `machine`'s.
    #[doc(hidden)]
    pub fn with(
        dir: &Path,
        start: Option<Starter>,
        live: Arc<Live>,
        machine: Option<Arc<Machine>>,
    ) -> Arc<Storage> {
        let work = dir.join(WORK_DIR);
        let locations = Locations::load(dir);
        let s = Arc::new(Storage {
            remotes: Mutex::new(remotes(&locations.list())),
            locations,
            health: Registry::load(&work.join("health.json")),
            uses: Mutex::default(),
            speeds: Mutex::default(),
            programs: Programs::new(&work, start),
            live,
            order: Mutex::new(None),
            machine,
            sink: Mutex::new(None),
            testing: Mutex::default(),
            owed_refused: Mutex::default(),
            work,
        });
        let me = Arc::downgrade(&s);
        s.locations.on_change(move || {
            if let Some(s) = me.upgrade() {
                s.settle();
            }
        });
        s.keep_order();
        s
    }

    /// The list: to look at and to change. What is under way keeps to a change of a limit at
    /// once; a user of a location sees any other by [`Opened::stale`].
    pub fn locations(&self) -> &Locations {
        &self.locations
    }

    /// The list changed: the limits given to what is under way, what is gone forgotten, and
    /// the failures of those with another sign-in or address now.
    fn settle(&self) {
        let list = {
            // (Held while the list is read: of two changes at once the later is seen last.)
            let mut before = self.remotes.lock_ok();
            let list = self.locations.list();
            let now = remotes(&list);
            let other = |id: &&String| before.get(*id).is_some_and(|b| *b != now[*id]);
            let changed: Vec<String> = now.keys().filter(other).cloned().collect();
            self.health.changed(&changed);
            *before = now;
            list
        };
        let limits: HashMap<&str, Option<&str>> = list
            .iter()
            .map(|l| {
                let limit = l.location.as_ref().ok().map(|x| x.limit.as_str());
                (l.id.as_str(), limit)
            })
            .collect();
        self.speeds.lock_ok().retain(|id, s| {
            if let Some(Some(limit)) = limits.get(id.as_str()) {
                s.set_limit(limit);
            }
            limits.contains_key(id.as_str()) || Arc::strong_count(s) > 1
        });
        self.health.keep(|id| limits.contains_key(id));
        self.owed_refused
            .lock_ok()
            .retain(|id| limits.contains_key(id.as_str()));
    }

    // -----------------------------------------------------------------------------------
    // Opening.

    /// The folder `folder` ("" its top; made at the first write) of the location `id`,
    /// opened. `stop`, once set, ends what is under way in it promptly. A kind reached
    /// through rclone may take some seconds (its program is started). The error:
    /// [`Locations::get`]'s, settings that can't be used, or rclone not started.
    pub fn open(
        self: &Arc<Self>,
        id: &str,
        folder: &str,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Opened> {
        let l = self.locations.get(id)?;
        self.open_location(&l, folder, stop)
    }

    /// [`Storage::open`] of a location given whole, in the list or not (one just typed in, or
    /// read from a recovery file). One in the list keeps to the list's limit.
    pub fn open_location(
        self: &Arc<Self>,
        location: &Location,
        folder: &str,
        stop: Arc<AtomicBool>,
    ) -> io::Result<Opened> {
        let listed = self.locations.listed(&location.id).is_some();
        let speed = self.speed_at(&location.id, &location.limit);
        if !listed {
            speed.set_limit(&location.limit);
        }
        let (me, own) = (Arc::downgrade(self), location.clone());
        let now = move || match (listed, me.upgrade()) {
            (true, Some(s)) => s.locations.get(&own.id).ok(),
            _ => Some(own.clone()),
        };
        crate::open::open(
            &self.programs,
            location,
            folder,
            &speed,
            stop,
            Box::new(now),
        )
    }

    /// The speed of the location `id`: one on this machine, shared by every use of it, kept
    /// to its limit in the list. (For a feature that moves bytes by an engine of its own;
    /// [`Opened`] has joined it.)
    pub fn speed_of(&self, id: &str) -> Arc<Speed> {
        let limit = self.locations.get(id).map(|l| l.limit).unwrap_or_default();
        self.speed_at(id, &limit)
    }

    fn speed_at(&self, id: &str, limit: &str) -> Arc<Speed> {
        self.speeds
            .lock_ok()
            .entry(id.to_owned())
            .or_insert_with(|| Speed::with(id, limit, self.machine.clone(), self.live.clone()))
            .clone()
    }

    // -----------------------------------------------------------------------------------
    // Who uses what.

    /// The feature `feature` (its name for people: `media library`) uses the location `id`
    /// from now on in place of the one before; `None`: none. To be said at every start.
    pub fn set_use(&self, feature: &str, id: Option<&str>) {
        self.set_use_of(feature, "", id);
    }

    /// [`Storage::set_use`] for one of several features that may have the same name (two
    /// libraries called alike): `which` tells them apart, and is shown nowhere.
    pub fn set_use_of(&self, feature: &str, which: &str, id: Option<&str>) {
        let mut u = self.uses.lock_ok();
        let one = (feature.to_owned(), which.to_owned());
        match id.filter(|i| !i.is_empty()) {
            Some(id) => u.insert(one, id.to_owned()),
            None => u.remove(&one),
        };
    }

    /// The features that use the location `id` in this program, each name once.
    pub fn used_by(&self, id: &str) -> Vec<String> {
        users_of(&self.uses.lock_ok(), id)
    }

    /// The ids of the locations the features of this program use, each once: also of those
    /// that aren't in the list (yet).
    pub fn wants(&self) -> Vec<String> {
        let ids: BTreeSet<String> = self.uses.lock_ok().values().cloned().collect();
        ids.into_iter().collect()
    }

    /// The location `id` changed ([`Locations::change`]) for a caller that may name only the
    /// places `by` allows. To another place while a feature uses it, or while `others` (other
    /// machines' uses) names anybody: refused ([`Code::InUse`]) unless `change` has `moved`:
    /// true (the files are there already, or may be left behind). A new sign-in alone is no
    /// such change. No feature begins to use it between that look and the change. (It could,
    /// and its files were then looked for in the new place.)
    pub fn change(
        &self,
        id: &str,
        change: &Value,
        by: &Allowed<'_>,
        others: &[String],
    ) -> io::Result<Location> {
        let moved = moved(change)?;
        self.locations
            .change_kept(id, change, by, &self.uses, |l, uses| {
                stays_for(l, change, moved, users_of(uses, id), others)
            })
    }

    /// Whether [`Storage::change`] would refuse `change` now because something uses the
    /// location: for a caller with something to do before it.
    pub fn may_change(&self, id: &str, change: &Value, others: &[String]) -> io::Result<()> {
        let l = self.locations.known(id)?;
        stays_for(&l, change, moved(change)?, self.used_by(id), others)
    }

    /// The location `id` removed from the list; refused while a feature uses it, or while
    /// `others` (other machines' uses) names anybody.
    pub fn remove(&self, id: &str, others: &[String]) -> io::Result<()> {
        self.locations.remove_kept(id, &self.uses, |uses| {
            let mut used = users_of(uses, id);
            used.extend_from_slice(others);
            used
        })
    }

    /// The location `id` removed from the list though features of this program use it: who
    /// does ([`Storage::used_by`]). They go on naming it: what they keep for it waits here, and
    /// goes there once a location with that id is entered again. Nothing in the place itself is
    /// touched. Refused ([`Code::Busy`]) while this program sends or fetches something there: a
    /// feature's transfer isn't this one's to end.
    pub fn remove_in_use(&self, id: &str) -> io::Result<Vec<String>> {
        let name = self.locations.known(id)?.name;
        let speed = self.speeds.lock_ok().get(id).cloned();
        if speed.is_some_and(|s| s.is_busy()) {
            return Err(Code::Busy.io_as(
                io::ErrorKind::InvalidInput,
                format_args!(
                    "{name}: a transfer to or from it is under way; remove it once that has ended"
                ),
            ));
        }
        let mut used = Vec::new();
        self.locations.remove_kept(id, &self.uses, |uses| {
            used = users_of(uses, id);
            Vec::new()
        })?;
        if !used.is_empty() {
            idn_open_protocol::log::log(&format!(
                "storage locations: {name} removed, though in use by: {}",
                used.join(", ")
            ));
        }
        Ok(used)
    }

    // -----------------------------------------------------------------------------------
    // Whether they work.

    /// `f` told of every outage's beginning and end from now on (the program's own way of
    /// telling events). Without one, [`Storage::report_ok`] and
    /// [`Storage::report_failed`] return what is to be told.
    pub fn set_sink(&self, f: impl Fn(&Event) + Send + Sync + 'static) {
        *self.sink.lock_ok() = Some(Arc::new(f));
    }

    /// `e` told to the sink; given back when there is none.
    fn tell(&self, e: Event) -> Option<Event> {
        let sink = self.sink.lock_ok().clone();
        match sink {
            Some(f) => {
                f(&e);
                None
            }
            None => Some(e),
        }
    }

    /// The health of the location `id` on this machine, with who uses it here.
    pub fn health(&self, id: &str) -> Health {
        let listed = self.locations.listed(id);
        self.health_of(id, listed.as_ref())
    }

    fn health_of(&self, id: &str, listed: Option<&Listed>) -> Health {
        let mut h = self.health.of(id);
        match listed.map(|l| &l.location) {
            Some(Ok(_)) => {}
            Some(Err(why)) => {
                h.since = 0;
                h.state = State::Refused;
                h.code = "sign_in_unreadable".into();
                h.error = why.clone();
            }
            // (Asked anew each time: over as soon as one with that id is added.)
            None => {
                h.forget_failure();
                h.since = 0;
                h.state = State::NoLocation;
            }
        }
        h.used_by = self.used_by(id);
        h
    }

    /// A use of the location `id` worked. The end of an outage that was told of, when that
    /// is one and no sink is set. (One not in the list has no health.)
    pub fn report_ok(self: &Arc<Self>, id: &str) -> Option<Event> {
        let l = self.locations.listed(id)?;
        let e = self.worked(&l);
        self.refresh_space(&l);
        e
    }

    /// A removal `feature` owes in the location `id` failed with `e`: where the location
    /// refuses the sign-in, that is said in the log once, and once more when it works again
    /// ([`Storage::report_ok`]); not at each try. Whether it was said now.
    pub fn removal_failed(&self, feature: &str, id: &str, e: &io::Error) -> bool {
        if !sign_in_refused(e) {
            return false;
        }
        let Some(l) = self.locations.listed(id) else {
            return false;
        };
        if !self.owed_refused.lock_ok().insert(id.to_owned()) {
            return false;
        }
        idn_open_protocol::log::log(&format!(
            "storage locations: {} refuses the sign-in: what {feature} has still to delete there waits until it has the right one",
            l.name
        ));
        true
    }

    fn worked(&self, l: &Listed) -> Option<Event> {
        if self.owed_refused.lock_ok().remove(&l.id) {
            idn_open_protocol::log::log(&format!(
                "storage locations: {} takes the sign-in again: what is still to be deleted there goes on",
                l.name
            ));
        }
        let began = self.health.ok(&l.id)?;
        let h = self.health_of(&l.id, Some(l));
        self.tell(Event::of(&l.id, &l.name, &l.kind, &h, Some(began)))
    }

    /// A use of the location `id` failed with `e` (a use its caller stopped says nothing).
    /// The beginning of an outage, when that is one and no sink is set.
    pub fn report_failed(&self, id: &str, e: &io::Error) -> Option<Event> {
        let l = self.locations.listed(id)?;
        self.failed(&l, e, false)
    }

    fn failed(&self, l: &Listed, e: &io::Error, quiet: bool) -> Option<Event> {
        let what = of_error(e)?;
        let text = match &l.location {
            Ok(x) => x.remote.hide(&e.to_string()),
            Err(_) => idn_rclone::rc::hidden(&e.to_string()),
        };
        if !self.health.failed(&l.id, what, &text, quiet) {
            return None;
        }
        let h = self.health_of(&l.id, Some(l));
        self.tell(Event::of(&l.id, &l.name, &l.kind, &h, None))
    }

    /// When the feature that found the location `id` failing tries again (Unix seconds).
    pub fn retry_at(&self, id: &str, at: Option<u64>) {
        if self.locations.listed(id).is_some() {
            self.health.retry_at(id, at);
        }
    }

    /// The one sign for all locations ([`worst`]).
    pub fn worst(&self) -> State {
        let list = self.locations.list();
        worst(list.iter().map(|l| self.health_of(&l.id, Some(l)).state))
    }

    /// The room asked for again, off this thread, when that is due and costs little (a
    /// folder's disk, an rclone that runs anyway).
    fn refresh_space(self: &Arc<Self>, l: &Listed) {
        let Ok(location) = l.location.clone() else {
            return;
        };
        let cheap = l.kind == "folder" || (l.kind != "s3" && self.programs.runs(&l.id));
        if !cheap || !self.health.space_due(&l.id, SPACE_EVERY) {
            return;
        }
        let me = self.clone();
        // (Not asked then: at the next use after a while.)
        let _ = std::thread::Builder::new()
            .name("idn-storage-space".into())
            .spawn(move || {
                let space = me
                    .open_location(&location, "", Arc::default())
                    .and_then(|o| o.space());
                if let Ok(s) = space {
                    me.health.space(&location.id, s);
                }
            });
    }

    /// The location `id` tested: a small file written, read back and removed at its top, its
    /// room asked for. Its health after that; a failed test is there, not in the error,
    /// which is for one that couldn't be made (no such location, one under way). It takes a
    /// minute at most. A location that never worked and that nothing uses yet is not told of
    /// as an event when it fails: whoever tries it out sees the answer.
    pub fn test(self: &Arc<Self>, id: &str) -> io::Result<Health> {
        // (Its error for one that isn't there.)
        let Some(l) = self.locations.listed(id) else {
            return Err(self
                .locations
                .get(id)
                .err()
                .unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
        };
        let Ok(location) = l.location.clone() else {
            return Ok(self.health(id));
        };
        if !self.testing.lock_ok().insert(id.to_owned()) {
            return Err(Code::Busy.io(format_args!("{}: a test is under way", l.name)));
        }
        let under_way = Testing(self.clone(), id.to_owned());
        let stop = Arc::new(AtomicBool::new(false));
        let (done, ended) = mpsc::channel();
        let (me, tested, its_stop) = (self.clone(), location.clone(), stop.clone());
        // (On a thread of its own: a disk that doesn't answer holds a call for ever, and
        // the test counts as under way until it lets go.)
        std::thread::Builder::new()
            .name("idn-storage-test".into())
            .spawn(move || {
                let r = me
                    .open_location(&tested, "", its_stop)
                    .and_then(|o| probe(&me.work, &o));
                drop(under_way);
                let _ = done.send(r);
            })?;
        let result = ended.recv_timeout(TEST_WAIT).unwrap_or_else(|_| {
            stop.store(true, Ordering::SeqCst);
            let late = ended.recv_timeout(TEST_END).ok();
            late.filter(Result::is_ok).unwrap_or_else(|| {
                Err(told(
                    Trouble::NotReached,
                    format!("no answer within {} s", TEST_WAIT.as_secs()),
                ))
            })
        });
        if self.locations.get(id).ok().map(|l| l.remote) != Some(location.remote) {
            return Err(Code::Conflict.io(format_args!("{}: changed while it was tested", l.name)));
        }
        match result {
            Ok(space) => {
                self.health.space(id, space);
                self.worked(&l);
            }
            Err(e) => {
                let h = self.health(id);
                let quiet = h.last_ok.is_none() && h.used_by.is_empty();
                self.failed(&l, &e, quiet);
            }
        }
        Ok(self.health(id))
    }

    // -----------------------------------------------------------------------------------
    // While the site is live.

    /// Transfers paused or slowed from now on (`None`: neither), all that are opened here:
    /// those under way too, and those to places that are no location. Those of another state
    /// folder in the same program go on as their own order says. Kept over a restart.
    pub fn set_live(&self, rule: Option<LiveRule>) -> io::Result<()> {
        if let Some(r) = &rule {
            r.check()?;
        }
        self.follow_live(rule.as_ref().map(Order::new))
    }

    /// [`Storage::set_live`] by an order passed on (a site's): one followed already, by its
    /// id, changes nothing, whatever became of it since.
    pub fn follow_live(&self, order: Option<Order>) -> io::Result<()> {
        let mut now = self.order.lock_ok();
        if now.as_ref().map(|o| &o.id) == order.as_ref().map(|o| &o.id) {
            return Ok(());
        }
        self.live.set(order.as_ref().and_then(Order::rule))?;
        *now = order;
        let file = self.work.join(LIVE_FILE);
        let kept = match &*now {
            Some(o) => std::fs::create_dir_all(&self.work)
                .and_then(|()| idn_common::fsutil::write_quick(&file, o.to_json().to_string())),
            None => match std::fs::remove_file(&file) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        if let Err(e) = kept {
            // (It holds; only a restart would forget it.)
            idn_open_protocol::log::log(&format!("storage locations: {}: {e}", file.display()));
        }
        Ok(())
    }

    /// The order followed here before the start, followed on.
    fn keep_order(&self) {
        let v = match idn_common::fsutil::load_json::<Value>(&self.work.join(LIVE_FILE)) {
            Ok(Some(v)) => v,
            Ok(None) => return,
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "storage locations: {e}: transfers go on until they are paused again"
                ));
                return;
            }
        };
        if let Ok(o) = Order::from_json(&v)
            && o.holds()
        {
            let _ = self.live.set(o.rule());
            *self.order.lock_ok() = Some(o);
        }
    }

    /// Whether they are paused or slowed now.
    pub fn live(&self) -> Option<LiveNow> {
        self.live.now()
    }

    // -----------------------------------------------------------------------------------

    /// `{"locations": [Location::public_json and "health", "of_site": bool, …], "worst",
    /// "live"}`: no secret in it.
    pub fn list_json(&self) -> Value {
        let list = self.locations.list();
        let healths: Vec<Health> = list
            .iter()
            .map(|l| self.health_of(&l.id, Some(l)))
            .collect();
        let locations: Vec<Value> = list
            .iter()
            .zip(&healths)
            .map(|(l, h)| {
                let mut v = l.public.clone();
                v["health"] = h.to_json();
                v["of_site"] = json!(l.site.is_some());
                v
            })
            .collect();
        json!({"locations": locations, "live": self.live.to_json(),
            "worst": worst(healths.iter().map(|h| h.state)).as_str()})
    }

    /// The programs it runs now ended, and what they do with them (the program is ending,
    /// its features told to stop).
    pub fn stop(&self) {
        self.programs.stop();
    }
}

/// [`Storage`]'s `remotes` of `list`.
fn remotes(list: &[Listed]) -> HashMap<String, Option<Remote>> {
    let remote = |l: &Listed| l.location.as_ref().ok().map(|x| x.remote.clone());
    list.iter().map(|l| (l.id.clone(), remote(l))).collect()
}

/// A test under way, until dropped.
struct Testing(Arc<Storage>, String);

impl Drop for Testing {
    fn drop(&mut self) {
        self.0.testing.lock_ok().remove(&self.1);
    }
}

/// A small file written to `place`, read back and removed; the room there.
fn probe(work: &Path, place: &Opened) -> io::Result<Option<Space>> {
    place.reach("")?;
    let name = format!("{TEST_FILE}{}", idn_open_protocol::random::token_hex(16));
    let text = format!(
        "IDN storage test {}\n",
        idn_open_protocol::random::token_hex(16)
    );
    // (What goes wrong here is this machine's own disk, not the location.)
    let own = |e: io::Error| idn_common::err::other(format!("this machine's work folder: {e}"));
    let from = work.join("test").join(&name[1..]);
    std::fs::create_dir_all(work.join("test")).map_err(own)?;
    std::fs::write(&from, &text).map_err(own)?;
    let there = place
        .send(&name, &from, PutAs::default(), &|| true, &mut |_, _| true)
        .and_then(|()| {
            let mut got = Vec::new();
            place.read(&name, &mut |b| {
                got.extend_from_slice(b);
                Ok(())
            })?;
            if got == text.as_bytes() {
                Ok(())
            } else {
                Err(Code::OutsideFailed.io("a file written there didn't read back the same"))
            }
        });
    let _ = std::fs::remove_file(&from);
    // (Tried whatever went wrong: it may be there.)
    let removed = place.remove(&name);
    there?;
    removed?;
    Ok(place.space().unwrap_or(None))
}

#[cfg(test)]
mod tests;
