//! Sending the backups to their storage location: a round of it, and what is told of the
//! location meanwhile.

use super::due::{next_send, send_again_at};
use super::names::to_place;
use super::*;
use idn_cloud::site_names::own_made;
use std::time::Instant;

/// How long a round of sending may get no further before its location is said to fail (a
/// place that never answers holds it for as long as that lasts).
const STUCK_AFTER: Duration = Duration::from_secs(600);

/// A round of sending under way.
pub(super) struct Sending {
    /// Ends it.
    stop: Arc<AtomicBool>,
    /// When it last got further.
    moved: Arc<Mutex<Instant>>,
    /// Its location was said to fail, as it got no further.
    said: bool,
}

impl Sending {
    /// What is to be said of it at `now`: `Some(true)` it is stuck, `Some(false)` it goes on
    /// again. While transfers are paused (`held`) it isn't expected to get further.
    fn look(&mut self, now: Instant, held: bool) -> Option<bool> {
        let mut moved = self.moved.lock_ok();
        if held && !self.said {
            *moved = now;
        }
        let stuck = now.saturating_duration_since(*moved) >= STUCK_AFTER;
        if stuck == self.said || self.stop.load(Ordering::SeqCst) {
            return None;
        }
        self.said = stuck;
        Some(stuck)
    }
}

/// When a location is tried again, told to its health.
pub(super) struct Told {
    storage: Arc<idn_storage::Storage>,
    location: String,
    at: u64,
}

impl Told {
    /// No longer so (another feature's time since is left).
    fn end(self) {
        let mut said = Some(self.at);
        idn_cloud::backup::say_retry(&self.storage, &self.location, &mut said, None);
    }
}

impl Backups {
    /// What is being sent to the location ends, and nothing more is.
    pub(crate) fn tell_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.let_go();
        if let Some(t) = self.told.lock_ok().take() {
            t.end();
        }
    }

    /// The health of `location` told when it is tried again (`None`: a try begins, or none
    /// comes by itself), in place of what was told before, of whichever location. Another
    /// feature's time there is left as it is.
    pub(super) fn say_next(
        &self,
        storage: &Arc<idn_storage::Storage>,
        location: &str,
        next: Option<u64>,
    ) {
        let mut told = self.told.lock_ok();
        let same = |t: &Told| t.location == location && Some(t.at) == next;
        if told.as_ref().is_some_and(same) && storage.health(location).next_retry == next {
            return;
        }
        if let Some(t) = told.take() {
            t.end();
        }
        let Some(at) = next.filter(|_| !self.stop.load(Ordering::SeqCst)) else {
            return;
        };
        idn_cloud::backup::say_retry(storage, location, &mut None, next);
        // (Not taken, for another's time or a location that doesn't fail: said again at the
        // next look.)
        if storage.health(location).next_retry == next {
            *told = Some(Told {
                storage: storage.clone(),
                location: location.to_owned(),
                at,
            });
        }
    }

    /// Whether the time told has come: the try begins now, not at the next look.
    pub(super) fn told_is_over(&self, now: u64) -> bool {
        self.told.lock_ok().as_ref().is_some_and(|t| t.at <= now)
    }

    /// The round of sending under way ends.
    pub(super) fn let_go(&self) {
        if let Some(s) = &*self.sending.lock_ok() {
            s.stop.store(true, Ordering::SeqCst);
        }
    }
}

/// A round of sending: all it needs, as it was when it began.
pub(super) struct Round {
    schedule: Schedule,
    storage: Arc<idn_storage::Storage>,
    /// The backups' folder here.
    folder: PathBuf,
    /// The site's id.
    site: String,
    stop: Arc<AtomicBool>,
    /// When it last got further ([`Sending`]).
    moved: Arc<Mutex<Instant>>,
    /// The location was set anew before the round failed.
    changed: AtomicBool,
}

/// What a round of sending did.
pub(super) struct Sent {
    /// The backups sent.
    n: usize,
    /// Why the oldest there beyond `keep` stay: the location won't have them removed.
    kept: Option<String>,
}

impl Round {
    /// The location brought up to date with the backups here; `None`: a pause began before it
    /// was done, the rest goes there after it.
    pub(super) fn run(&self) -> io::Result<Option<Sent>> {
        let s = &self.schedule;
        // (Opened for each round: always as the location is now.)
        let place = self
            .storage
            .open(&s.location, &s.folder, self.stop.clone())?;
        self.bring_up(&place).map_err(|e| {
            // (Set anew meanwhile: that says nothing of the location as it is now, which the
            // next round finds.)
            self.changed.store(place.changed(), Ordering::SeqCst);
            let text = place.location().remote.hide(&e.to_string());
            idn_rclone::place::reworded(e, text)
        })
    }

    /// [`Round::run`], with the location open.
    fn bring_up(&self, place: &idn_storage::Opened) -> io::Result<Option<Sent>> {
        let s = &self.schedule;
        let further = || {
            *self.moved.lock_ok() = Instant::now();
        };
        place.reach("")?;
        let mut there = Vec::new();
        place.files("", &mut |e| {
            further();
            if own_made(&e.path, &self.site).is_some() {
                there.push(e.path);
            }
            Ok(())
        })?;
        let local = files_in(&self.folder);
        let here: Vec<String> = local.iter().map(|(name, _, _)| name.clone()).collect();
        let (send, gone) = to_place(&here, &there, &self.site, s.keep as usize, &stamp_now());
        let mut sent = 0;
        for name in &send {
            // (A file under way waits where it is; no other is begun.)
            if paused(&self.storage) {
                return Ok(None);
            }
            let from = self.folder.join(name);
            let at = local.iter().find(|l| l.0 == *name).map(|l| l.2);
            let with = idn_rclone::place::PutAs {
                modified: at,
                ..Default::default()
            };
            further();
            let mut before = 0;
            let mut told = |done: u64, _: u64| {
                if done != before {
                    before = done;
                    further();
                }
                true
            };
            match place.send(name, &from, with, &|| true, &mut told) {
                Ok(()) => sent += 1,
                // (Pruned here meanwhile, a newer one made.)
                Err(_) if !from.exists() => {}
                Err(e) => return Err(e),
            }
        }
        for name in &gone {
            further();
            match place.remove(name) {
                // (An object lock, or a key that may write and not delete: the backups are
                // there all the same, and an old one stays. It failed every round from the
                // first backup past `keep` on, said not to be sent, for ever.)
                Err(e) if idn_storage::kept::removal_only(&e) => {
                    return Ok(Some(Sent {
                        n: sent,
                        kept: Some(e.to_string()),
                    }));
                }
                r => r?,
            }
        }
        Ok(Some(Sent {
            n: sent,
            kept: None,
        }))
    }
}

/// Whether the transfers of `storage`'s program are paused now.
fn paused(storage: &idn_storage::Storage) -> bool {
    storage
        .live()
        .is_some_and(|l| l.mode == idn_storage::LiveMode::Pause)
}

impl State {
    /// A round that sends the backups not in the location yet there, and removes the oldest
    /// there beyond `keep`: when there may be some and, unless `asked`, when that is due
    /// after a try that failed. None while one is under way, nor while transfers are paused:
    /// a later look begins it. The location's health is told when that is, and nothing once it
    /// begins.
    pub(super) fn backups_due(&self, asked: bool) -> Option<Round> {
        // (A change of the place comes before this, or finds the round to end.)
        let _one = self.backups.schedule.lock_ok();
        let s = self.schedule().ok()?;
        let now = idn_common::epoch::secs();
        // (Tried ahead of its time in the future: the clock was ahead then.)
        let due = asked || s.send_tried_at > now || now >= send_again_at(&s);
        let storage = self.storage.here.clone();
        let held = paused(&storage);
        if s.location.is_empty() || !s.unsent || !due || held {
            // (Held by a pause, when it is tried isn't known.)
            let next = next_send(&s, now).filter(|_| !held);
            self.backups.say_next(&storage, &s.location, next);
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let moved = Arc::new(Mutex::new(Instant::now()));
        {
            let mut sending = self.backups.sending.lock_ok();
            if sending.is_some() {
                return None;
            }
            *sending = Some(Sending {
                stop: stop.clone(),
                moved: moved.clone(),
                said: false,
            });
        }
        self.backups.say_next(&storage, &s.location, None);
        // (Told to stop just before: whoever comes later finds this round.)
        if self.backups.stop.load(Ordering::SeqCst) {
            stop.store(true, Ordering::SeqCst);
        }
        Some(Round {
            schedule: s,
            storage,
            folder: self.backups_folder(),
            site: self.authority.site_id(),
            stop,
            moved,
            changed: AtomicBool::new(false),
        })
    }

    /// Once a minute ([`begin`]): the location of a round of sending that gets no further is
    /// said to fail, and to work once the round goes on. (A share that never answers held the
    /// backups here with nothing said.)
    pub(super) fn backups_look_at_sending(&self) {
        let storage = &self.storage.here;
        let held = paused(storage);
        let stuck = match &mut *self.backups.sending.lock_ok() {
            Some(s) => s.look(Instant::now(), held),
            None => None,
        };
        let (Some(stuck), Ok(s)) = (stuck, self.schedule()) else {
            return;
        };
        if stuck {
            let why = format!(
                "the place hasn't answered for {} minutes",
                STUCK_AFTER.as_secs() / 60
            );
            self.log(&format!(
                "backups: not sent to the storage location yet: {why}"
            ));
            storage.report_failed(&s.location, &io::Error::new(io::ErrorKind::TimedOut, why));
        } else {
            storage.report_ok(&s.location);
        }
    }

    /// The round `r` ended with `sent`: noted. A failure is the location's to tell of.
    pub(super) fn backups_sent(&self, r: &Round, sent: io::Result<Option<Sent>>) {
        *self.backups.sending.lock_ok() = None;
        let s = &r.schedule;
        // (Ended by us, or by a pause: what is owed stays owed.)
        if r.stop.load(Ordering::SeqCst) || matches!(sent, Ok(None)) {
            return;
        }
        // (Told with nothing locked: whoever hears of it may look at the schedule.)
        let storage = &self.storage.here;
        match &sent {
            Ok(_) => storage.report_ok(&s.location),
            Err(_) if r.changed.load(Ordering::SeqCst) => None,
            Err(e) => storage.report_failed(&s.location, e),
        };
        let _one = self.backups.schedule.lock_ok();
        // (Not readable now: what was sent is found there at the next round.)
        let Ok(mut n) = self.schedule() else { return };
        // (Another place meanwhile: this says nothing of it.)
        if (&n.location, &n.folder) != (&s.location, &s.folder) {
            return;
        }
        n.send_tried_at = idn_common::epoch::secs();
        match sent {
            Ok(sent) => {
                let (sent, kept) = sent.map_or((0, None), |s| (s.n, s.kept));
                (n.send_tries, n.sent_at) = (0, n.send_tried_at);
                // (One made meanwhile is still to be sent.)
                n.unsent = n.last_file != s.last_file;
                if sent > 0 {
                    self.log(&format!("backups: {sent} sent to the storage location"));
                }
                // (Once, not at each backup.)
                let said = self
                    .backups
                    .said_kept
                    .swap(kept.is_some(), Ordering::Relaxed);
                if let Some(why) = kept.filter(|_| !said) {
                    self.log(&format!(
                        "backups: the oldest in the storage location stay there, more than are \
                         to be kept: it doesn't let them be removed ({why})"
                    ));
                }
            }
            Err(e) => {
                n.send_tries = n.send_tries.saturating_add(1);
                let next = next_send(&n, n.send_tried_at);
                self.backups.say_next(storage, &s.location, next);
                self.log(&format!("backups: not sent to the storage location: {e}"));
            }
        }
        self.schedule_keep(&n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use idn_cloud::site_names::SUFFIX;

    /// A round that gets no further is said once to be stuck, and once to go on; one held by
    /// a pause, or told to end, isn't.
    #[test]
    fn a_round_that_is_stuck_is_said_once() {
        let began = Instant::now();
        let moved = Arc::new(Mutex::new(began));
        let mut s = Sending {
            stop: Arc::new(AtomicBool::new(false)),
            moved: moved.clone(),
            said: false,
        };
        let later = began + STUCK_AFTER;
        assert_eq!(s.look(later - Duration::from_secs(1), false), None);
        assert_eq!(s.look(later, false), Some(true));
        assert_eq!(s.look(later + STUCK_AFTER, false), None);
        *moved.lock_ok() = later + STUCK_AFTER;
        assert_eq!(s.look(later + STUCK_AFTER, false), Some(false));
        let paused = later + STUCK_AFTER * 3;
        assert_eq!(s.look(paused, true), None);
        assert_eq!(s.look(paused, false), None);
        s.stop.store(true, Ordering::SeqCst);
        assert_eq!(s.look(paused + STUCK_AFTER, false), None);
    }

    /// A store that holds the backups `there` under `folder` and takes no removal: its address.
    fn keeping(folder: &str, there: &[String]) -> String {
        use std::io::{BufRead as _, Write as _};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", l.local_addr().unwrap());
        let items: String = there
            .iter()
            .map(|n| format!("<Contents><Key>{folder}/{n}</Key><Size>1</Size></Contents>"))
            .collect();
        let list = format!("<ListBucketResult>{items}</ListBucketResult>");
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut r = io::BufReader::new(s.unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                loop {
                    let mut line = String::new();
                    match r.read_line(&mut line) {
                        Ok(n) if n > 0 && line != "\r\n" => {}
                        _ => break,
                    }
                }
                let denied = "<Error><Code>AccessDenied</Code></Error>";
                let (status, body) = match first.split(' ').next().unwrap() {
                    "GET" => ("200 OK", list.as_str()),
                    "HEAD" => ("200 OK", ""),
                    _ => ("403 Forbidden", denied),
                };
                let _ = write!(
                    r.get_mut(),
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        address
    }

    /// Backups that are all there count as sent, though the location won't have the oldest
    /// removed.
    #[test]
    fn a_location_that_keeps_the_oldest_has_the_backups_all_the_same() {
        let d = idn_common::testing::TempDir::new("sm-backups-kept-there");
        let site = "0123456789abcdef";
        let n = |day: u32| format!("{}2026110{day}-000000{SUFFIX}", own_prefix("a", site));
        let folder = d.join("backups");
        std::fs::create_dir_all(&folder).unwrap();
        for day in [2, 3] {
            std::fs::write(folder.join(n(day)), b"b").unwrap();
        }
        let storage = idn_storage::Storage::at(&d.join("state"));
        let remote = idn_rclone::Remote::S3 {
            provider: String::new(),
            endpoint: keeping("site", &[n(1), n(2), n(3)]),
            region: "garage".into(),
            access_key: "AKIAEXAMPLE".into(),
            secret_key: "a-secret-key".into(),
            bucket: "copies".into(),
            path: String::new(),
            path_style: None,
            ca: None,
        };
        let scope = idn_storage::Scope::Machine(idn_storage::SITE_MANAGER.into());
        let l = idn_storage::Location::new("Store", remote, scope, "").unwrap();
        storage.locations().put(l.clone()).unwrap();
        let round = Round {
            schedule: Schedule {
                location: l.id,
                folder: "site".into(),
                keep: 2,
                ..Default::default()
            },
            storage,
            folder,
            site: site.into(),
            stop: Arc::default(),
            moved: Arc::new(Mutex::new(Instant::now())),
            changed: AtomicBool::new(false),
        };
        let sent = round.run().unwrap().unwrap();
        assert_eq!(sent.n, 0);
        assert!(sent.kept.is_some_and(|why| why.contains("AccessDenied")));
        assert!(!round.changed.load(Ordering::SeqCst));
    }

    /// The health's next try is the backups' to change only while it is the one they told.
    #[test]
    fn the_next_try_told_is_the_backups_own() {
        use idn_storage::{Location, SITE_MANAGER};
        let d = idn_common::testing::TempDir::new("idn-sm-backups-next-try");
        let storage = idn_storage::Storage::at(d.path());
        let gone = |e: &str| std::io::Error::new(std::io::ErrorKind::NotConnected, e.to_owned());
        for id in ["loc-a", "loc-b"] {
            let v = serde_json::json!({"id": id, "name": id,
                "remote": {"kind": "folder", "path": d.join(id).display().to_string()}});
            let l = Location::from_call(&v, SITE_MANAGER).unwrap();
            storage.locations().add(l).unwrap();
            storage.report_failed(id, &gone("away"));
        }
        let next = |id: &str| storage.health(id).next_retry;
        let b = Backups::default();
        b.say_next(&storage, "loc-a", Some(50));
        assert_eq!(next("loc-a"), Some(50));
        assert!(!b.told_is_over(49) && b.told_is_over(50));
        b.say_next(&storage, "loc-a", Some(60));
        assert_eq!(next("loc-a"), Some(60));
        // A try begins; another location; the end.
        b.say_next(&storage, "loc-a", None);
        assert_eq!(next("loc-a"), None);
        assert!(!b.told_is_over(u64::MAX));
        b.say_next(&storage, "loc-a", Some(70));
        b.say_next(&storage, "loc-b", Some(80));
        assert_eq!((next("loc-a"), next("loc-b")), (None, Some(80)));
        // Another feature's: neither taken over nor taken away.
        storage.retry_at("loc-b", Some(90));
        b.say_next(&storage, "loc-b", None);
        assert_eq!(next("loc-b"), Some(90));
        b.say_next(&storage, "loc-b", Some(100));
        b.say_next(&storage, "loc-b", None);
        assert_eq!(next("loc-b"), Some(90));
        // It works: nothing waits for it.
        storage.report_ok("loc-b");
        b.say_next(&storage, "loc-b", Some(110));
        assert_eq!(next("loc-b"), None);
        b.say_next(&storage, "loc-a", Some(120));
        b.tell_stop();
        assert_eq!(next("loc-a"), None);
        b.say_next(&storage, "loc-a", Some(130));
        assert_eq!(next("loc-a"), None, "stopped");
    }
}
