//! The machines' part of the cloud backup: each told the plan when it changes and every
//! [`ASK_EVERY`], which also asks how its copies do; a "now" goes to each online machine
//! with the plan, and to a machine that comes online within [`NOW_LATE`] after; machines
//! are asked again [`ASK_AFTER_NOW`] after a "now", then every [`ASK_WHILE_RUNNING`] while
//! one says a copy runs, and every [`ASK_IN_HOURS`] in the plan's hours (a copy may start
//! there without a "now"), and once [`ASK_AFTER_HOURS`] after they end (the copies stopped
//! there). A machine also tells by itself how its copies do as a try begins or ends
//! ([`idn_cloud::LINK_CLOUD_TOLD`], [`State::cloud_told`]). The asking has a thread of its own
//! and asks several at once: a slow machine holds up nothing else.

use super::*;
use std::collections::BTreeSet;

/// A machine is told the plan again, and asked how its copy is doing, this often (s).
const ASK_EVERY: u64 = 300;
/// Machines are asked how their copies do this long after a "now" (s)…
const ASK_AFTER_NOW: u64 = 15;
/// …then this often while one says a copy runs (s).
const ASK_WHILE_RUNNING: u64 = 30;
/// How soon (seconds) machines are asked again while one says a look or a restore runs
/// there: a program waits for a look's answer with a person in front of it.
const ASK_WHILE_RESTORING: u64 = 3;
/// …and this often in the plan's hours, where a copy starts by itself (s)…
const ASK_IN_HOURS: u64 = 60;
/// …and once this long after they end, where the copies stop (s).
const ASK_AFTER_HOURS: u64 = 15;
/// A machine that comes online this long after a "now" is sent it too (s).
pub(super) const NOW_LATE: u64 = 300;

/// What runs beside the copy here: what each machine said.
#[derive(Default)]
pub(super) struct Running {
    /// The Site Manager stopped ([`State::cloud_stop`]).
    pub(super) stopped: bool,
    pub(super) machines: BTreeMap<String, Machine>,
    /// The last "now" (Unix seconds; 0 none).
    pub(super) now_at: u64,
    /// When the machines are asked again out of turn (Unix seconds; 0 not).
    ask_at: u64,
    /// The machines are being asked (on a thread of its own: [`Asking`]).
    asking: bool,
    /// The plan's hours held at the last look ([`Running::hours_now`]).
    in_hours: bool,
    /// What each copy last did, and what was said of it ([`watch::Record`]): read from
    /// [`watch::WATCH_FILE`] at the first look ([`State::cloud_record`]).
    pub(super) record: Option<watch::Record>,
    /// The backup is on with no storage location to copy to, as logged since this start.
    pub(super) no_location: bool,
    /// When this Site Manager started (Unix seconds): a machine's restore that ended
    /// before it, first heard of since, is not said.
    pub(super) since: u64,
}

/// What a machine was sent and said.
#[derive(Default)]
pub(super) struct Machine {
    /// The item it was last sent (without `now`), when, and its answer.
    pub(super) sent: String,
    pub(super) at: u64,
    pub(super) answer: Value,
    /// When it last told by itself how its copies do (Unix seconds; 0 not): the `backup` of
    /// its answer is of then, if that is later.
    pub(super) told_at: u64,
    /// The "now" it was last sent ([`Running::now_at`]).
    pub(super) now: u64,
    /// What it holds that the plan copies, as it last said (`null`: not known).
    pub(super) has: Value,
    /// The end of the last restore it said (`restore.last.ended`; `None`: no answer yet).
    pub(super) restore_seen: Option<u64>,
}

impl Running {
    /// Of a Site Manager starting now.
    pub(super) fn new() -> Running {
        Running {
            since: idn_common::epoch::secs(),
            ..Default::default()
        }
    }

    /// A "now", at `now`.
    pub(super) fn asked_now(&mut self, now: u64) {
        self.now_at = now;
        self.ask_at = now + ASK_AFTER_NOW;
    }

    /// The machines asked `wait` seconds after `now`, one still to come sooner kept.
    fn ask_in(&mut self, now: u64, wait: u64) {
        let at = now + wait;
        if self.ask_at <= now || self.ask_at > at {
            self.ask_at = at;
        }
    }

    /// The machines asked again soon: one says a restore, or a look, runs there.
    pub(super) fn follow_restore(&mut self) {
        self.ask_in(idn_common::epoch::secs(), ASK_WHILE_RESTORING);
    }

    /// The plan's hours as seen at `now` (`in_hours`): when they have just ended, the
    /// machines are asked [`ASK_AFTER_HOURS`] later (a copy stopped there, its `warning`),
    /// not only at the next round.
    fn hours_now(&mut self, in_hours: bool, now: u64) {
        if self.in_hours && !in_hours {
            self.ask_in(now, ASK_AFTER_HOURS);
        }
        self.in_hours = in_hours;
    }
}

impl Machine {
    /// Its `answer` to what it was asked at `asked` (Unix seconds). What it told by itself
    /// since is not older: a change after that it tells too.
    fn answered(&mut self, mut answer: Value, asked: u64) {
        self.at = idn_common::epoch::secs();
        if self.told_at >= asked
            && answer["backup"].is_object()
            && self.answer["backup"].is_object()
        {
            answer["backup"] = self.answer["backup"].take();
        }
        self.answer = answer;
    }
}

/// Whether a machine's answer says one of its copies runs.
fn copy_running(answer: &Value) -> bool {
    answer["backup"]["jobs"]
        .as_array()
        .is_some_and(|j| j.iter().any(|j| j["running"] == true))
}

/// The kinds of folder a machine may have.
const MACHINE_PARTS: [Part; 3] = [Part::Library, Part::Recordings, Part::Settings];

/// Whether a machine holding `has` (as its answer says) needs the plan: it holds
/// something the settings copy. `None` while not known (no answer saying it yet).
pub(super) fn needs_plan(has: &Value, s: &Settings) -> Option<bool> {
    has.is_object().then(|| {
        MACHINE_PARTS
            .iter()
            .any(|p| s.parts.has(*p) && has[p.name()] == true)
    })
}

/// What a machine holding `has` is sent (without `now`): the plan with its folder when it
/// needs it ([`needs_plan`]); `null` when the backup is off or it holds nothing (a plan it
/// was given is dropped), or copies to a storage location it doesn't have (`its` false: a
/// folder of another machine's disk); only asked how it does (`status`: a plan it
/// holds is kept) while what it holds isn't known, or the location can't be used here. The location goes by
/// its id: the machine is sent it, with its sign-in, by the storage locations' own item.
fn machine_item(plan: &Planned, its: bool, folder: &str, s: &Settings, has: &Value) -> String {
    let plan = match (plan, needs_plan(has, s)) {
        (Planned::Broken(_), _) | (Planned::On(_), None) => {
            return json!({ "status": true }).to_string();
        }
        (Planned::On(p), Some(true)) if its => {
            let mut p = p.as_ref().clone();
            p.machine = folder.to_owned();
            Some(p.to_json())
        }
        _ => None,
    };
    let mut item = json!({ "plan": plan });
    for p in MACHINE_PARTS {
        item[p.name()] = json!(s.parts.has(p));
    }
    item.to_string()
}

/// A machine due an item.
struct Due {
    fingerprint: String,
    /// Its folder in the location.
    folder: String,
    item: String,
    /// The "now" sent with it.
    now_for: Option<u64>,
}

/// The machines being asked, until dropped: also when the thread couldn't start, or ended
/// on a panic, so that they are asked again.
struct Asking(Arc<State>);

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.cloud.running.lock_ok().asking = false;
    }
}

impl State {
    /// The storage location the cloud backup's plan names ("": none, or the backup is off),
    /// and the machines the plan goes to: those that hold something it copies
    /// ([`needs_plan`]). They are sent the location with its sign-in; no other is for the
    /// backup's sake.
    pub(crate) fn cloud_plan_goes(&self) -> (String, BTreeSet<String>) {
        let s = self.cloud_settings();
        if !s.on || s.location.is_empty() {
            return Default::default();
        }
        let c = self.cloud.running.lock_ok();
        let to = c
            .machines
            .iter()
            .filter(|(_, m)| needs_plan(&m.has, &s) == Some(true))
            .map(|(fp, _)| fp.clone())
            .collect();
        (s.location, to)
    }

    /// The machine `fp` tells by itself how its copies do ([`idn_cloud::LINK_CLOUD_TOLD`]'s
    /// `v`): shown from now on; what is to be said of it is at the next look.
    pub(crate) fn cloud_told(&self, fp: &str, v: &Value) {
        let now = idn_common::epoch::secs();
        self.cloud.running.lock_ok().told(fp, &v["backup"], now);
        let location = v["backup"]["location"].as_str().unwrap_or("");
        self.storage.told(fp, location, &v["health"]);
    }

    /// Every few seconds: what the copies said is looked at, and the machines due (a
    /// changed plan, a "now", their status) asked on a thread of its own. (The copy here
    /// follows the settings on the runner's.)
    pub(crate) fn cloud_poll(self: &Arc<Self>) {
        let link = self.link_side.lock_ok().clone();
        let online: Vec<(String, String)> = match &link {
            Some(l) => self
                .authority
                .devices()
                .into_iter()
                .filter(|d| !d.revoked && l.online(&d.fingerprint))
                .map(|d| (d.fingerprint, d.name))
                .collect(),
            None => Vec::new(),
        };
        // (Each machine's folder, given once and kept.)
        let s = self.cloud_settings_with(&online);
        // (Whether it is on, and where to, can't be read now: looked at again.)
        if s.unread.is_some() {
            return;
        }
        let plan = self.plan_of(&s);
        // What the copies said, looked at (a failure, a copy overdue, one finished again).
        self.cloud_watch(&s, plan.broken());
        let Some(link) = link.filter(|_| !online.is_empty()) else {
            return;
        };
        let theirs = |fp: &str| self.copies_to(&s, fp);
        let work = {
            let mut c = self.cloud.running.lock_ok();
            if c.asking || c.stopped {
                return;
            }
            let work = c.due(&online, &s, &plan, &theirs, idn_common::epoch::secs());
            if work.is_empty() {
                return;
            }
            c.asking = true;
            work
        };
        let me = Asking(self.clone());
        let _ = std::thread::Builder::new()
            .name("idn-cloud-ask".into())
            .spawn(move || {
                let me = me;
                me.0.ask_machines(link.as_ref(), work);
            });
    }

    /// Each machine in `work` sent its item, several at once
    /// ([`crate::updates::sends_at_once`]); asked again soon while one says a copy or a
    /// restore runs.
    fn ask_machines(&self, link: &dyn crate::machine_ops::LinkSide, work: Vec<Due>) {
        let at_once = crate::updates::sends_at_once().min(work.len());
        let queue = Mutex::new(work.into_iter());
        let next = || queue.lock_ok().next();
        let ask = || {
            while let Some(due) = next() {
                self.ask_machine(link, due);
            }
        };
        std::thread::scope(|threads| {
            for _ in 1..at_once {
                // (One that can't start: the others ask its machines.)
                let _ = std::thread::Builder::new()
                    .name("idn-cloud-ask".into())
                    .spawn_scoped(threads, ask);
            }
            ask();
        });
        self.cloud
            .running
            .lock_ok()
            .asked(idn_common::epoch::secs());
    }

    /// One machine sent its item (with `now` when one is given), its answer kept. A restore
    /// that ended since its last answer is said ([`restore`]).
    fn ask_machine(&self, link: &dyn crate::machine_ops::LinkSide, due: Due) {
        let Due {
            fingerprint: fp,
            folder,
            item,
            now_for,
        } = due;
        let body = match now_for {
            Some(_) => {
                let mut v: Value = serde_json::from_str(&item).unwrap_or_default();
                v["now"] = json!(true);
                v.to_string()
            }
            None => item.clone(),
        };
        // (The "now" counts as sent once the machine answered, or may have had it: no
        // answer in time. Not when it never reached the machine: sent again while the
        // "now" lasts.)
        let asked = idn_common::epoch::secs();
        let (answer, reached) =
            match link.request(&fp, idn_cloud::LINK_CLOUD, body.into_bytes(), MACHINE_WAIT) {
                Ok((st, body)) if st == idn_link::wire::ST_OK => {
                    (serde_json::from_slice(&body).unwrap_or(Value::Null), true)
                }
                Ok((_, body)) => (failed(&crate::machine_ops::machine_refusal(&body)), true),
                Err(e) => (failed(&(&e).into()), e.kind() == io::ErrorKind::TimedOut),
            };
        let news = {
            let mut c = self.cloud.running.lock_ok();
            let since = c.since;
            let m = c.machines.entry(fp.clone()).or_default();
            m.sent = item;
            // (An answer without it, an error, leaves what was known.)
            if answer["has"].is_object() {
                m.has = answer["has"].clone();
            }
            m.answered(answer, asked);
            if let Some(n) = now_for
                && reached
            {
                m.now = n;
            }
            restore::restore_news(&mut m.restore_seen, since, &m.answer)
        };
        if let Some(last) = news {
            self.restore_said(&last, &folder, &fp);
        }
    }
}

/// What is kept as the answer of a machine that refused, or gave none: why, and its code.
fn failed(no: &SiteError) -> Value {
    json!({ "error": no.text, "code": no.code })
}

impl Running {
    /// The machine `fp` says at `now`, unasked, that its copies do as in `backup`
    /// (`idn_cloud::Runner::status`).
    fn told(&mut self, fp: &str, backup: &Value, now: u64) {
        // (One not asked yet is at the next look.)
        let Some(m) = self.machines.get_mut(fp).filter(|_| backup.is_object()) else {
            return;
        };
        if m.answer["backup"].is_object() {
            m.answer["backup"] = backup.clone();
            m.told_at = now;
        } else {
            // (Its last answer had no copy, or was a refusal: the whole of it asked for anew.)
            m.sent.clear();
        }
        // (How far it is isn't told.)
        if copy_running(&json!({ "backup": backup })) {
            self.ask_in(now, ASK_WHILE_RUNNING);
        }
    }

    /// What each machine of `online` is due at `now` (`theirs`: whether a machine has the
    /// storage location copies go to).
    fn due(
        &mut self,
        online: &[(String, String)],
        s: &Settings,
        plan: &Planned,
        theirs: &dyn Fn(&str) -> bool,
        now: u64,
    ) -> Vec<Due> {
        // (Machines go on in the hours with the plan they hold when the location can't be
        // used here.)
        let in_hours = s.on && idn_cloud::backup::in_hours(s.rules.from_hour, s.rules.to_hour);
        self.hours_now(in_hours, now);
        let now_open =
            plan.plan().is_some() && self.now_at > 0 && now.saturating_sub(self.now_at) <= NOW_LATE;
        let out_of_turn = self.ask_at > 0 && now >= self.ask_at;
        let mut work = Vec::new();
        for (fp, _) in online {
            let folder = s.machines.get(fp).cloned().unwrap_or_default();
            let m = self.machines.get(fp);
            let has = m.map_or(&Value::Null, |m| &m.has);
            let its = theirs(fp);
            let item = machine_item(plan, its, &folder, s, has);
            // (A "now" goes only with the plan: one sent with a mere asking would count as
            // had.)
            let send_now = now_open
                && its
                && needs_plan(has, s) == Some(true)
                && m.is_none_or(|m| m.now != self.now_at);
            let due = send_now
                || m.is_none_or(|m| {
                    m.sent != item
                        || now.saturating_sub(m.at) >= ASK_EVERY
                        || (out_of_turn && m.at < self.ask_at)
                        || (in_hours && now.saturating_sub(m.at) >= ASK_IN_HOURS)
                });
            if due {
                work.push(Due {
                    fingerprint: fp.clone(),
                    folder,
                    item,
                    now_for: send_now.then_some(self.now_at),
                });
            }
        }
        if work.is_empty() && out_of_turn {
            self.ask_at = 0;
        }
        work
    }

    /// The machines were asked, it is `now`: when they are again out of turn.
    fn asked(&mut self, now: u64) {
        // (An answer older than a round of asking, from a machine gone since, says nothing
        // of now.)
        let says = |which: fn(&Value) -> bool| {
            self.machines
                .values()
                .any(|m| now.saturating_sub(m.at) < ASK_EVERY && which(&m.answer))
        };
        if says(restore::restore_running) {
            self.ask_at = now + ASK_WHILE_RESTORING;
        } else if says(copy_running) {
            self.ask_at = now + ASK_WHILE_RUNNING;
        } else if self.ask_at <= now {
            // (One asked for after a "now" and still to come is kept.)
            self.ask_at = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nas() -> Location {
        Location::from_call(
            &json!({"id": "loc-nas", "name": "NAS",
                "remote": {"kind": "smb", "host": "nas.lan", "user": "idn", "share": "idn"}}),
            SITE_MANAGER,
        )
        .unwrap()
    }

    #[test]
    fn a_machine_is_sent_its_folder_with_the_plan() {
        let s = Settings {
            parts: Parts {
                recordings: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = Plan {
            location: nas(),
            folder: "IDN".into(),
            machine: "Site Manager (aaaaaa)".into(),
            hold_back_percent: 80,
            ..Default::default()
        };
        let has = json!({"library": true, "recordings": false});
        let item = |plan: &Planned, has: &Value| -> Value {
            serde_json::from_str(&machine_item(plan, true, "Stage PC (3fa9c1)", &s, has)).unwrap()
        };
        let v = item(&Planned::On(Box::new(plan)), &has);
        assert_eq!(v["plan"]["location"], "loc-nas", "by its id alone");
        assert!(!v.to_string().contains("nas.lan"), "{v}");
        let d = idn_common::testing::TempDir::new("idn-sm-cloud-item");
        let theirs = idn_storage::Storage::at(d.path());
        theirs.locations().put(nas()).unwrap();
        let p = Plan::from_json(&v["plan"], &theirs).unwrap();
        assert_eq!(p.machine, "Stage PC (3fa9c1)");
        assert_eq!(v["library"], true);
        assert_eq!(v["recordings"], false);
        assert_eq!(v["settings"], false);
        assert_eq!(p.hold_back_percent, 80);
        let none = item(&Planned::Off, &has);
        assert!(none.get("plan").is_some_and(Value::is_null));
        // Off: dropped, even by one not asked yet.
        assert!(
            item(&Planned::Off, &Value::Null)
                .get("plan")
                .is_some_and(Value::is_null)
        );
    }

    #[test]
    fn the_plan_goes_only_where_something_is_copied() {
        let s = Settings {
            parts: Parts {
                recordings: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let plan = Plan {
            location: nas(),
            folder: "IDN".into(),
            ..Default::default()
        };
        let plan = Planned::On(Box::new(plan));
        let item_of = |its: bool, has: Value| -> Value {
            serde_json::from_str(&machine_item(&plan, its, "Lobby (aaaaaa)", &s, &has)).unwrap()
        };
        let item = |has: Value| item_of(true, has);
        // Not known yet: only asked; a plan it holds is kept (no "plan" at all).
        let v = item(Value::Null);
        assert_eq!(v["status"], true);
        assert!(v.get("plan").is_none());
        // Nothing to copy (an empty library, recordings not copied): told none.
        let v = item(json!({"library": false, "recordings": true}));
        assert!(v.get("plan").is_some_and(Value::is_null));
        // A library with files: the plan.
        assert!(item(json!({"library": true, "recordings": false}))["plan"].is_object());
        // The location is a folder of another machine's disk: none.
        let v = item_of(false, json!({"library": true, "recordings": false}));
        assert!(v.get("plan").is_some_and(Value::is_null));
        assert_eq!(needs_plan(&Value::Null, &s), None);
    }

    /// A location that can't be used here is not a backup turned off: no machine is told to
    /// drop the plan it holds, whatever it holds.
    #[test]
    fn a_location_that_cant_be_used_takes_no_plan_back() {
        let s = Settings::default();
        let broken = Planned::Broken("sealed with another machine's key".into());
        for has in [
            Value::Null,
            json!({"library": true, "recordings": false}),
            json!({"library": false, "recordings": false}),
        ] {
            let v: Value =
                serde_json::from_str(&machine_item(&broken, true, "Lobby (aaaaaa)", &s, &has))
                    .unwrap();
            assert_eq!(v, json!({ "status": true }), "{has}");
        }
    }

    #[test]
    fn machines_asked_soon_after_the_hours_end() {
        let mut c = Running::default();
        c.hours_now(true, 100);
        assert_eq!(c.ask_at, 0);
        c.hours_now(false, 200);
        assert_eq!(c.ask_at, 200 + ASK_AFTER_HOURS);
        // Once: out of the hours, no more.
        c.ask_at = 0;
        c.hours_now(false, 260);
        assert_eq!(c.ask_at, 0);
        // An ask still to come sooner is kept.
        c.hours_now(true, 300);
        c.ask_at = 305;
        c.hours_now(false, 301);
        assert_eq!(c.ask_at, 305);
    }

    #[test]
    fn running_copies_seen_in_answers() {
        assert!(copy_running(
            &json!({"backup": {"jobs": [{"name": "library", "running": true}]}})
        ));
        assert!(!copy_running(
            &json!({"backup": {"jobs": [{"name": "library", "running": false}]}})
        ));
        assert!(!copy_running(&json!({"backup": null})));
        assert!(!copy_running(&json!({"error": "no answer"})));
    }

    #[test]
    fn what_a_machine_tells_by_itself_is_kept_beside_its_answer() {
        let job = |running: bool, retry_at: u64| {
            json!({"location": "loc-a", "jobs": [{"name": "library", "running": running,
                "retry_at": retry_at}]})
        };
        let mut c = Running::default();
        // One never asked: left to the first asking.
        c.told("aa", &job(true, 0), 100);
        assert!(c.machines.is_empty() && c.ask_at == 0);
        let m = Machine {
            sent: "item".into(),
            at: 90,
            answer: json!({"backup": job(false, 95), "has": {"library": true}}),
            ..Default::default()
        };
        c.machines.insert("aa".into(), m);
        c.told("aa", &job(true, 0), 100);
        let m = &c.machines["aa"];
        assert_eq!(m.answer["backup"], job(true, 0));
        assert_eq!(m.answer["has"]["library"], true);
        assert_eq!((m.at, m.told_at), (90, 100));
        assert_eq!(c.ask_at, 100 + ASK_WHILE_RUNNING);
        // An answer asked for before that doesn't bring the older word back; a later one is
        // taken whole.
        let m = c.machines.get_mut("aa").unwrap();
        let answer = json!({"backup": job(false, 95), "has": {"library": false}});
        m.answered(answer.clone(), 99);
        assert_eq!(m.answer["backup"], job(true, 0));
        assert_eq!(m.answer["has"]["library"], false);
        m.answered(answer.clone(), 101);
        assert_eq!(m.answer, answer);
        // After a refusal, or with nothing in place of a status: asked anew, or left.
        m.answered(json!({"error": "no", "code": "offline"}), 102);
        c.told("aa", &Value::Null, 103);
        assert_eq!(c.machines["aa"].sent, "item");
        c.told("aa", &job(false, 0), 103);
        let m = &c.machines["aa"];
        assert_eq!((m.sent.as_str(), &m.answer["error"]), ("", &json!("no")));
    }

    /// A machine holding only its programs' settings has the plan once those are copied.
    #[test]
    fn a_programs_settings_are_copied_only_when_asked_for() {
        let has = json!({"library": false, "recordings": false, "settings": true});
        let mut s = Settings::default();
        assert_eq!(needs_plan(&has, &s), Some(false));
        s.parts.settings = true;
        assert_eq!(needs_plan(&has, &s), Some(true));
    }
}
