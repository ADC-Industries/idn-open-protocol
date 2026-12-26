//! A service's status (the Node's, the Site Manager's) as its API hands it out: made again at
//! most every [`FRESH`], by one caller at a time with nothing held, the others waiting for
//! that one; and its version, which moves when something in it changed. Numbers that move with
//! nothing having happened ([`Running`]: an uptime, a clock's offset) are no change, and are
//! sent anew every [`LIVE_EVERY`].

use idn_common::sync::{CondvarOk as _, LockOk as _};
use serde_json::Value;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a status made is given again (every push channel and long poll asks).
pub const FRESH: Duration = Duration::from_millis(250);

/// How often the version also moves when only the running numbers changed: a push then
/// carries fresh ones, and a long poll (`?after=`) ends, at least this often.
pub const LIVE_EVERY: Duration = Duration::from_secs(10);

/// A status, shared by those who look at it: a look copies nothing.
pub type Shared = Arc<Value>;

/// A place in the status: the key of the object an object is in, and its own (a list's
/// items are at the list's place).
pub type Place<'a> = (&'a str, &'a str);

/// What of a status is left out of the hash its version follows (it still goes in the
/// status).
#[derive(Debug, Clone, Copy)]
pub struct Running {
    /// The numbers that move at every read, wherever they are.
    pub numbers: &'static [&'static str],
    /// More of them, by the place they are at (elsewhere these names say something that is a
    /// change).
    pub at: &'static [(Place<'static>, &'static [&'static str])],
    /// The status's own keys that aren't part of what it says (who asks); its `version` is
    /// always left out.
    pub apart: &'static [&'static str],
}

impl Running {
    /// Whether `key` of the object at `place` is a running number.
    fn has(&self, place: Place<'_>, key: &str) -> bool {
        self.numbers.contains(&key)
            || self
                .at
                .iter()
                .any(|(at, keys)| *at == place && keys.contains(&key))
    }

    /// Hashes `v`, at `place`, without its running numbers.
    fn hash_changes(&self, v: &Value, place: Place<'_>, h: &mut impl std::hash::Hasher) {
        use std::hash::Hash as _;
        // (Each kind by a number, a list with its length and an object with its end: two
        // values that differ never give the same bytes.)
        match v {
            Value::Null => h.write_u8(0),
            Value::Bool(b) => {
                h.write_u8(1);
                b.hash(h);
            }
            Value::Number(n) => {
                h.write_u8(2);
                n.hash(h);
            }
            Value::String(s) => {
                h.write_u8(3);
                s.hash(h);
            }
            Value::Array(a) => {
                h.write_u8(4);
                h.write_usize(a.len());
                for x in a {
                    self.hash_changes(x, place, h);
                }
            }
            Value::Object(m) => {
                h.write_u8(5);
                for (k, x) in m.iter().filter(|(k, _)| !self.has(place, k)) {
                    h.write_u8(6);
                    k.hash(h);
                    self.hash_changes(x, (place.1, k.as_str()), h);
                }
                h.write_u8(7);
            }
        }
    }

    /// The hash of a part of the status by itself (one machine's entry) without its running
    /// numbers: the same while nothing but those moved.
    pub fn part_hash(&self, v: &Value) -> u64 {
        use std::hash::Hasher as _;
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.hash_changes(v, ("", ""), &mut h);
        h.finish()
    }

    /// The hash the status's version follows: of `v` without its `version`, what is kept
    /// [`apart`](Self::apart) and the running numbers.
    pub fn version_hash(&self, v: &Value) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (k, x) in v.as_object().into_iter().flatten() {
            let k = k.as_str();
            if k != "version" && !self.apart.contains(&k) && !self.has(("", ""), k) {
                k.hash(&mut h);
                self.hash_changes(x, ("", k), &mut h);
            }
        }
        h.finish()
    }
}

/// Whether the status's version moves: something but the running numbers changed (`hash`
/// differs from the last move's), or only they did and [`LIVE_EVERY`] passed since the
/// last move.
fn version_moves(
    last_hash: u64,
    hash: u64,
    since_move: Duration,
    numbers_moved: impl FnOnce() -> bool,
) -> bool {
    last_hash != hash || (since_move >= LIVE_EVERY && numbers_moved())
}

/// Whether `a` and `b` differ in anything but their `version`.
fn differ_but_version(a: &Value, b: &Value) -> bool {
    let (Some(x), Some(y)) = (a.as_object(), b.as_object()) else {
        return a != b;
    };
    let same = x.iter().all(|(k, v)| k == "version" || y.get(k) == Some(v))
        && y.keys().all(|k| k == "version" || x.contains_key(k));
    !same
}

/// The status as last made, and as it was when its version last moved (this module's text).
pub struct StatusCache {
    running: Running,
    now: Mutex<Cached>,
    /// Told when a status was made, a making ended, or a change was made.
    news: Condvar,
    moved: Mutex<Moved>,
}

#[derive(Default)]
struct Cached {
    /// When the last status was made, it, and its version.
    made: Option<(Instant, Shared, u64)>,
    /// A caller is making it now: the others wait for it.
    making: bool,
    /// Goes up with every change told of: a status begun before one isn't given again.
    changes: u64,
    /// Goes up with every status made and every change: what a long poll waits on.
    told: u64,
}

/// The status as it was when its version last moved.
struct Moved {
    version: u64,
    /// [`Running::version_hash`] of it.
    hash: u64,
    status: Shared,
    at: Instant,
}

/// Ends a making however it ends (a panic in it included: the others don't wait for good).
struct Making<'a>(&'a StatusCache);

impl Drop for Making<'_> {
    fn drop(&mut self) {
        self.0.now.lock_ok().making = false;
        self.0.news.notify_all();
    }
}

impl StatusCache {
    pub fn new(running: Running) -> StatusCache {
        StatusCache {
            running,
            now: Mutex::default(),
            news: Condvar::new(),
            moved: Mutex::new(Moved {
                version: 0,
                hash: 0,
                status: Shared::default(),
                at: Instant::now(),
            }),
        }
    }

    /// The status, its `version` in it and beside it: the last made, if made less than
    /// [`FRESH`] ago and no change was told of since ([`changed`](Self::changed)); else made
    /// now by `make` (or by the caller making it already, waited for). Nothing is held
    /// meanwhile: whoever tells of a change never waits for a status being made.
    pub fn get(&self, make: impl FnOnce() -> Value) -> (Shared, u64) {
        self.get_at(&Instant::now, make)
    }

    /// [`get`](Self::get) by the clock `now`.
    fn get_at(&self, now: &dyn Fn() -> Instant, make: impl FnOnce() -> Value) -> (Shared, u64) {
        let mut g = self.now.lock_ok();
        loop {
            if let Some((at, v, ver)) = g.made.as_ref()
                && now().saturating_duration_since(*at) < FRESH
            {
                return (v.clone(), *ver);
            }
            if !g.making {
                break;
            }
            g = self.news.wait_ok(g);
        }
        g.making = true;
        let changes = g.changes;
        drop(g);
        let making = Making(self);
        let (v, ver) = self.versioned(make(), now());
        {
            let mut g = self.now.lock_ok();
            // A change made meanwhile: this status may be from before it.
            if g.changes == changes {
                g.made = Some((now(), v.clone(), ver));
            }
            g.told += 1;
        }
        drop(making);
        (v, ver)
    }

    /// `v` with its version: moved on when `v` (without its running numbers) differs from
    /// the last move's, or when only its running numbers changed and [`LIVE_EVERY`] passed
    /// since; `v` is then kept as it is at this move.
    fn versioned(&self, mut v: Value, now: Instant) -> (Shared, u64) {
        let hash = self.running.version_hash(&v);
        let mut g = self.moved.lock_ok();
        let since = now.saturating_duration_since(g.at);
        let moves = version_moves(g.hash, hash, since, || differ_but_version(&g.status, &v));
        let version = g.version + u64::from(moves);
        v["version"] = version.into();
        let status = Arc::new(v);
        if moves {
            *g = Moved {
                version,
                hash,
                status: status.clone(),
                at: now,
            };
        }
        (status, version)
    }

    /// The status as it was when its version last moved (null: none made yet): what a push
    /// channel compares and sends, so that an uptime ticking sends nothing until
    /// [`LIVE_EVERY`] passed; a push always carries the numbers of its change.
    pub fn as_moved(&self) -> Shared {
        self.moved.lock_ok().status.clone()
    }

    /// Something changed: the next status is made afresh, and a long poll waiting
    /// ([`wait_past`](Self::wait_past)) looks at once.
    pub fn changed(&self) {
        {
            let mut g = self.now.lock_ok();
            g.made = None;
            g.changes += 1;
            g.told += 1;
        }
        self.news.notify_all();
    }

    /// The long poll: waits up to `timeout` for `version` (which makes the status when that is
    /// due) to pass `after`. Looks again whenever a status was made (a push channel's look
    /// made it), a change was told of (at once), and otherwise every [`FRESH`] (a change
    /// nobody told of). Not waited out once the service is `closing`: it would keep the
    /// service's files open.
    pub fn wait_past(
        &self,
        after: u64,
        timeout: Duration,
        version: impl Fn() -> u64,
        closing: impl Fn() -> bool,
    ) {
        let end = Instant::now() + timeout;
        while !closing() {
            let seen = self.now.lock_ok().told;
            if version() > after {
                return;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            self.wait_news(seen, left.min(FRESH));
        }
    }

    /// Waits up to `d` for a status made (by anyone) or a change since `told` was `seen`.
    fn wait_news(&self, seen: u64, d: Duration) {
        let g = self.now.lock_ok();
        let _ = self.news.wait_timeout_while_ok(g, d, |c| c.told == seen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    const RUNNING: Running = Running {
        numbers: &["uptime_s"],
        at: &[(("streams", "receivers"), &["fps"])],
        apart: &["me"],
    };

    fn cache() -> StatusCache {
        StatusCache::new(RUNNING)
    }

    /// A status whose `n` says how often one was made.
    fn counted(made: &AtomicU64) -> Value {
        json!({ "n": made.fetch_add(1, Ordering::SeqCst) + 1 })
    }

    /// The running numbers where they are, the version and what is kept apart are no change;
    /// anything else is.
    #[test]
    fn the_hash_leaves_out_what_is_no_change() {
        let a = json!({"version": 1, "me": "a", "uptime_s": 1, "fps": 1,
            "streams": {"receivers": [{"name": "Stage", "fps": 60, "uptime_s": 5}]}});
        let same = json!({"version": 2, "me": "b", "uptime_s": 2, "fps": 1,
            "streams": {"receivers": [{"name": "Stage", "fps": 59, "uptime_s": 6}]}});
        let h = |v: &Value| RUNNING.version_hash(v);
        assert_eq!(h(&a), h(&same));
        let mut b = a.clone();
        b["fps"] = 2.into();
        assert_ne!(h(&a), h(&b));
        let mut b = a.clone();
        b["streams"]["receivers"][0]["name"] = "Booth".into();
        assert_ne!(h(&a), h(&b));
        // (A part by itself has no version of the status's.)
        assert_ne!(RUNNING.part_hash(&a), RUNNING.part_hash(&same));
    }

    /// Two statuses laid out differently never hash the same for their text run together.
    #[test]
    fn the_hash_tells_the_layout() {
        let h = |v: Value| RUNNING.version_hash(&json!({ "x": v }));
        assert_ne!(h(json!([["a"], "b"])), h(json!([["a", "b"]])));
        assert_ne!(h(json!([{"a": 1}, {}])), h(json!([{}, {"a": 1}])));
        assert_ne!(h(json!(null)), h(json!(false)));
        assert_ne!(h(json!("1")), h(json!(1)));
    }

    /// The running numbers alone move the version only once [`LIVE_EVERY`] passed since the
    /// last move (and only if they changed); anything else moves it at once.
    #[test]
    fn the_running_numbers_move_the_version_every_ten_seconds() {
        let a = json!({"version": 3, "machines": [{"node": {"uptime_s": 61}}]});
        let b = json!({"version": 0, "machines": [{"node": {"uptime_s": 70}}]});
        let near = LIVE_EVERY - Duration::from_secs(1);
        let differ = |x: &Value, y: &Value| differ_but_version(x, y);
        assert!(!version_moves(1, 1, near, || differ(&a, &b)));
        assert!(version_moves(1, 1, LIVE_EVERY, || differ(&a, &b)));
        assert!(!version_moves(1, 1, LIVE_EVERY, || differ(&a, &a)));
        assert!(version_moves(1, 2, Duration::ZERO, || false));
    }

    /// A minute of a page's looks (20 a second) with nothing but the running numbers moving:
    /// a status made at most 4 times a second, none copied for a look, and 6 versions, one
    /// each 10 s. A change is seen at the first look after it is told, else with the next
    /// status made.
    #[test]
    fn a_look_at_the_status_copies_nothing() {
        use std::cell::Cell;
        let cache = cache();
        let (now, made, online) = (Cell::new(Instant::now()), Cell::new(0u64), Cell::new(true));
        let clock = || now.get();
        let look = || {
            cache.get_at(&clock, || {
                made.set(made.get() + 1);
                json!({"version": 0, "machines": [{"online": online.get(),
                    "node": {"uptime_s": made.get()}}]})
            })
        };
        let (mut last, first) = look();
        assert_eq!((first, last["version"].as_u64()), (1, Some(1)));
        for _ in 0..1200 {
            now.set(now.get() + Duration::from_millis(50));
            let before = made.get();
            let (v, _) = look();
            if made.get() == before {
                assert!(Arc::ptr_eq(&v, &last), "the same status, not a copy");
            }
            last = v;
        }
        assert!(made.get() <= 241, "{}", made.get());
        let quiet = look().1;
        assert!((6..=7).contains(&quiet), "{quiet}");
        // What the push channel sends: as at the last move.
        assert_eq!(cache.as_moved()["version"], quiet);
        // Told of: at once.
        online.set(false);
        cache.changed();
        assert_eq!(look().1, quiet + 1);
        assert_eq!(cache.as_moved()["machines"][0]["online"], false);
        // Not told of: within 250 ms.
        online.set(true);
        now.set(now.get() + FRESH);
        assert_eq!(look().1, quiet + 2);
    }

    /// Callers at once while it is being made: made once, all given that one.
    #[test]
    fn callers_at_once_wait_for_the_one_making_it() {
        let (c, made) = (cache(), AtomicU64::new(0));
        // (One moment for all of them, however late a thread runs.)
        let at = Instant::now();
        let got: Vec<u64> = std::thread::scope(|s| {
            let look = || {
                let make = || {
                    std::thread::sleep(Duration::from_millis(200));
                    counted(&made)
                };
                c.get_at(&|| at, make).1
            };
            let all: Vec<_> = (0..8).map(|_| s.spawn(look)).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(made.load(Ordering::SeqCst), 1, "{got:?}");
        assert!(got.iter().all(|v| *v == 1), "{got:?}");
    }

    /// Telling of a change doesn't wait for a status being made (a command's answer waited
    /// for one another caller was making), and that status isn't given again.
    #[test]
    fn a_change_is_told_while_a_status_is_made() {
        let c = cache();
        let at = Instant::now();
        let look = |n: u64| c.get_at(&|| at, || json!({ "n": n })).0["n"].clone();
        let v = c.get_at(&|| at, || {
            // (On another thread, as a command's: it ends though this one is still making.)
            std::thread::scope(|s| s.spawn(|| c.changed()).join().unwrap());
            json!({"n": 7})
        });
        assert_eq!(v.0["n"], 7);
        assert_eq!(look(8), 8);
        assert_eq!(look(9), 8);
    }

    /// A making that panics leaves no one waiting: the next caller makes it.
    #[test]
    fn a_failed_making_lets_the_next_caller_make_it() {
        let c = cache();
        let failed = std::thread::scope(|s| {
            s.spawn(|| c.get(|| panic!("making failed on purpose")).1)
                .join()
        });
        assert!(failed.is_err());
        assert_eq!(c.get(|| json!({"n": 1})).1, 1);
    }

    /// A long poll ends at a change told of, at the end of its time, and as soon as the
    /// service is closing.
    #[test]
    fn a_long_poll_ends_at_a_change_and_at_a_stop() {
        const LONG: Duration = Duration::from_secs(60);
        let (c, n, closing) = (cache(), AtomicU64::new(1), AtomicBool::new(false));
        let version = || c.get(|| json!({ "n": n.load(Ordering::SeqCst) })).1;
        let stop = || closing.load(Ordering::SeqCst);
        assert_eq!(version(), 1);
        c.wait_past(1, Duration::from_millis(50), version, stop);
        assert_eq!(version(), 1, "nothing new: its time waited out");
        let soon = |f: &(dyn Fn() + Sync)| {
            let began = Instant::now();
            std::thread::scope(|s| {
                s.spawn(|| {
                    std::thread::sleep(Duration::from_millis(100));
                    f();
                });
                c.wait_past(version(), LONG, version, stop);
            });
            assert!(began.elapsed() < LONG / 2);
        };
        soon(&|| {
            n.store(2, Ordering::SeqCst);
            c.changed();
        });
        assert_eq!(version(), 2);
        soon(&|| closing.store(true, Ordering::SeqCst));
        assert_eq!(version(), 2);
    }
}
