//! What one machine may take of the Site Manager: its requests waiting, its audit lines, its
//! values retained and the files it promises, each limited by machine, so that one machine
//! (faulty, or taken over) never takes the disk, the memory or the audit from the others.
//! The limits an administrator sets are in [`InboxLimits`] and [`FileLimits`]; the rest are
//! here.
//!
//! A machine at a limit is a problem the operator sees ([`Limit::event`]): told once, over
//! once nothing of the machine's was refused for [`CALM`]; it shows in the machine's
//! `attention` meanwhile.

use super::*;
use idn_mqtt::topic;
use std::time::Instant;

/// Requests of all machines waiting for the application's answer at most.
pub(super) const REQUESTS_WAITING: usize = 256;
/// Requests one machine may send at once, and a second after that.
const REQUESTS_BURST: f64 = 100.0;
const REQUESTS_A_SECOND: f64 = 10.0;
/// The largest request taken (each waiting one is held by whoever answers it).
pub(super) const REQUEST_MOST: usize = 4 << 20;
/// The largest payload of a request put into its event; a larger one is on MQTT alone. (The
/// journal keeps its events long after they were answered.)
pub(super) const REQUEST_IN_EVENT: usize = 64 << 10;

/// Audit lines one machine may write at once, and a second after that.
const AUDIT_BURST: f64 = 60.0;
const AUDIT_A_SECOND: f64 = 1.0;
/// How often the audit says how many of a machine's lines were left out.
const DROPPED_EVERY: Duration = Duration::from_secs(60);

/// The largest value retained for a machine, its topic and payload.
const VALUE_MOST: usize = 64 << 10;
/// All of one machine's retained values at most.
const VALUES_MOST: u64 = 64 << 20;
/// What a machine has retained is read from the broker again at most this often, when a value
/// wouldn't fit (some may have expired).
const VALUES_READ_AGAIN: Duration = Duration::from_secs(60);

/// Offered files of one machine, and of all, waiting to be fetched at most.
pub(super) const OFFERS_EACH: usize = 1_000;
pub(super) const OFFERS_ALL: usize = 10_000;

/// How long nothing of a machine's is refused before its problem is over.
const CALM: Duration = Duration::from_millis(if cfg!(test) { 1000 } else { 300_000 });

/// A limit a machine is held to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Limit {
    Requests,
    Audit,
    Values,
    Files,
}

impl Limit {
    const ALL: [Limit; 4] = [Limit::Requests, Limit::Audit, Limit::Values, Limit::Files];

    /// Its problem's name, and its event's.
    pub(super) fn event(self) -> &'static str {
        match self {
            Limit::Requests => "requests_limit",
            Limit::Audit => "audit_limit",
            Limit::Values => "values_limit",
            Limit::Files => "files_limit",
        }
    }
}

/// The text of the problem `event` ([`Limit::event`]), after the machine's name.
pub(crate) fn limit_text(event: &str) -> &'static str {
    match event {
        "requests_limit" => "sends more requests than are taken from one machine; some are refused",
        "audit_limit" => {
            "sends more audit messages than are written for one machine; those left out are counted"
        }
        "values_limit" => {
            "has more or larger values than are kept for one machine; some aren't kept"
        }
        _ => "offers more files than one machine may; some are refused",
    }
}

/// So many at once, then so many a second.
#[derive(Default)]
struct Bucket {
    /// How many it was short of full, and when (`None`: full).
    short: Option<(f64, Instant)>,
}

impl Bucket {
    fn take(&mut self, burst: f64, a_second: f64, now: Instant) -> bool {
        let short = self.short.map_or(0.0, |(n, at)| {
            (n - now.saturating_duration_since(at).as_secs_f64() * a_second).max(0.0)
        });
        let ok = short + 1.0 <= burst;
        self.short = Some((if ok { short + 1.0 } else { short }, now));
        ok
    }
}

/// What a machine has retained on the broker, by topic: its size there.
struct Retained {
    /// The machine's topic level these are under.
    level: String,
    sizes: HashMap<String, u64>,
    bytes: u64,
    read: Instant,
}

/// One machine's use of what is limited.
#[derive(Default)]
struct Use {
    requests: Bucket,
    audit: Bucket,
    /// Audit lines left out and not said yet; when it was last said.
    dropped: u64,
    dropped_said: Option<Instant>,
    retained: Option<Retained>,
    /// The limits it is over, each with when something was last refused for it.
    over: BTreeMap<Limit, Instant>,
}

/// Every machine's use, by fingerprint.
#[derive(Default)]
pub(super) struct State(Mutex<HashMap<String, Use>>);

/// What a line of a machine's audit comes to.
enum Line {
    Written,
    /// Left out; how many to say now (0: said a moment ago).
    LeftOut(u64),
}

impl State {
    fn of<R>(&self, fp: &str, f: impl FnOnce(&mut Use) -> R) -> R {
        let mut all = self.0.lock_ok();
        match all.get_mut(fp) {
            Some(u) => f(u),
            None => f(all.entry(fp.to_owned()).or_default()),
        }
    }

    fn request(&self, fp: &str) -> bool {
        self.of(fp, |u| {
            u.requests
                .take(REQUESTS_BURST, REQUESTS_A_SECOND, Instant::now())
        })
    }

    fn audit_line(&self, fp: &str) -> Line {
        let now = Instant::now();
        self.of(fp, |u| {
            if u.audit.take(AUDIT_BURST, AUDIT_A_SECOND, now) {
                return Line::Written;
            }
            u.dropped += 1;
            let said = u.dropped_said;
            if said.is_some_and(|t| now.duration_since(t) < DROPPED_EVERY) {
                return Line::LeftOut(0);
            }
            u.dropped_said = Some(now);
            Line::LeftOut(std::mem::take(&mut u.dropped))
        })
    }

    /// Whether a message of `size` to retain on `topic` fits, counted then; `None`: what the
    /// machine has is to be read first (`last`: it was just read).
    fn retain(
        &self,
        fp: &str,
        level: &str,
        topic: &str,
        size: u64,
        names: usize,
        last: bool,
    ) -> Option<bool> {
        self.of(fp, |u| {
            let r = u.retained.as_mut().filter(|r| r.level == level)?;
            let old = r.sizes.get(topic).copied();
            if size == 0 {
                r.sizes.remove(topic);
                r.bytes -= old.unwrap_or(0);
                return Some(true);
            }
            let bytes = r.bytes - old.unwrap_or(0) + size;
            // (A topic it has, with no more than it had, always goes in.)
            if (old.is_none() && r.sizes.len() >= names)
                || (bytes > VALUES_MOST && size > old.unwrap_or(0))
            {
                let again = !last && r.read.elapsed() >= VALUES_READ_AGAIN;
                return (!again).then_some(false);
            }
            r.sizes.insert(topic.to_owned(), size);
            r.bytes = bytes;
            Some(true)
        })
    }

    /// Something refused for `what`; true when the machine wasn't over it yet.
    fn hit(&self, fp: &str, what: Limit) -> bool {
        self.of(fp, |u| u.over.insert(what, Instant::now()).is_none())
    }

    fn last_hit(&self, fp: &str, what: Limit) -> Option<Instant> {
        self.0.lock_ok().get(fp)?.over.get(&what).copied()
    }

    /// The machine isn't over `what` any more, unless something was refused after `last`.
    fn settle(&self, fp: &str, what: Limit, last: Instant) -> bool {
        let mut all = self.0.lock_ok();
        let Some(u) = all.get_mut(fp) else {
            return true;
        };
        let same = u.over.get(&what).is_none_or(|t| *t == last);
        if same {
            u.over.remove(&what);
        }
        same
    }

    /// The limits machine `fp` is over, by their problems' names.
    pub(super) fn over(&self, fp: &str) -> Vec<&'static str> {
        let all = self.0.lock_ok();
        let over = all.get(fp).into_iter().flat_map(|u| u.over.keys());
        over.map(|l| l.event()).collect()
    }
}

/// What `m` takes retained: its topic, payload and user properties.
fn size_of(m: &Msg) -> usize {
    let props = m.props.user.iter().map(|(k, v)| k.len() + v.len());
    let kind = m.props.content_type.as_ref().map_or(0, String::len);
    m.topic.len() + m.payload.len() + props.sum::<usize>() + kind
}

/// The topics a machine's own retained messages are under.
fn retained_prefixes(level: &str) -> [String; 2] {
    [topic::value(level, ""), topic::local(level, "")]
}

impl SiteManager {
    /// Whether machine `fp` may send a request now (its rate); one over it is refused.
    pub(super) fn request_allowed(&self, fp: &str) -> bool {
        self.0.limits.request(fp)
    }

    /// Whether `msg`, one of machine `fp`'s to be retained under its topic `level`, is kept:
    /// at most [`InboxLimits::values_max`] topics a machine, [`VALUE_MOST`] each and
    /// [`VALUES_MOST`] together; past one, the machine's problem. What is there already goes
    /// on changing.
    pub(super) fn retained_fits(&self, fp: &str, level: &str, msg: &Msg) -> bool {
        let size = size_of(msg);
        let fits = size <= VALUE_MOST && {
            let size = if msg.payload.is_empty() {
                0
            } else {
                size as u64
            };
            let names = self.0.cfg.inbox.values_max;
            let ask = |last| {
                self.0
                    .limits
                    .retain(fp, level, &msg.topic, size, names, last)
            };
            ask(false).unwrap_or_else(|| {
                self.read_retained(fp, level);
                ask(true).unwrap_or(false)
            })
        };
        if !fits {
            self.limit_hit(fp, Limit::Values);
        }
        fits
    }

    /// What machine `fp` has retained, read from the broker (its lock not held meanwhile).
    fn read_retained(&self, fp: &str, level: &str) {
        let sizes: HashMap<String, u64> = self
            .0
            .broker
            .retained_under(&retained_prefixes(level))
            .into_iter()
            .map(|m| {
                let size = size_of(&m) as u64;
                (m.topic, size)
            })
            .collect();
        self.0.limits.of(fp, |u| {
            u.retained = Some(Retained {
                level: level.to_owned(),
                bytes: sizes.values().sum(),
                sizes,
                read: Instant::now(),
            });
        });
    }

    /// An audit message of machine `fp` (its topic `machine`), `audit.<rest>` with `detail`,
    /// into the site's audit, whichever way it came: as the machine's. Who did it is the Site
    /// Manager's own word, never the message's (a machine wrote lines in any user's name):
    /// a session's event is its user's while it runs here, else the station's, as a chat
    /// reply is; anything else the machine's. The user the message names is kept beside it,
    /// as `said_user`. A type a Node doesn't send is `machine.<rest>`, never one of the Site
    /// Manager's own actions. So many a machine: past it the lines are counted
    /// (`audit.dropped`, once a minute).
    pub(super) fn machine_audit(
        &self,
        fp: &str,
        machine: &str,
        rest: &str,
        mut detail: serde_json::Value,
    ) {
        match self.0.limits.audit_line(fp) {
            Line::Written => {}
            Line::LeftOut(n) => {
                self.say_dropped(machine, n);
                self.limit_hit(fp, Limit::Audit);
                return;
            }
        }
        let user = match rest {
            "remote" => {
                let session = detail["session"].as_str().unwrap_or("");
                let screens = self.0.screens.lock_ok();
                let known = screens.get(session).filter(|s| s.fp == fp);
                known.map_or_else(|| "station".to_owned(), |s| s.user.clone())
            }
            "chat" => "station".to_owned(),
            _ => "machine".to_owned(),
        };
        let action = match rest {
            "remote" | "chat" | "sql" | "modbus" | "action" => rest.to_owned(),
            other => format!("machine.{other}"),
        };
        if let Some(o) = detail.as_object_mut()
            && let Some(said) = o.remove("user")
        {
            o.insert("said_user".into(), said);
        }
        self.audit(&user, machine, &action, detail);
    }

    /// The audit's line for `n` lines of `machine`'s left out (none for 0).
    fn say_dropped(&self, machine: &str, n: u64) {
        if n > 0 {
            let detail = serde_json::json!({ "lines": n });
            self.audit("site manager", machine, "audit.dropped", detail);
        }
    }

    /// Something of machine `fp`'s was refused for `what`: its problem told if it wasn't yet,
    /// and over once nothing was for a while.
    pub(super) fn limit_hit(&self, fp: &str, what: Limit) {
        if self.0.limits.hit(fp, what) {
            let watch = watch_limit(self.downgrade(), fp.to_owned(), what, true);
            self.0.rt.spawn(watch);
        }
    }

    /// The problems not over when the Site Manager last stopped: over once nothing is refused
    /// for a while.
    pub(super) fn limits_at_start(&self) {
        for what in Limit::ALL {
            for fp in self.0.journal.out_for(what.event(), 0) {
                if self.0.limits.hit(&fp, what) {
                    let watch = watch_limit(self.downgrade(), fp, what, false);
                    self.0.rt.spawn(watch);
                }
            }
        }
    }

    /// Machine `fp`'s problem `what` told, or its end (`over`).
    fn tell_limit(&self, fp: &str, what: Limit, over: bool) {
        let name = self
            .name_of(fp)
            .unwrap_or_else(|| fp.get(..16).unwrap_or(fp).to_owned());
        let machine = self.topic_of(fp).unwrap_or_default();
        if over && what == Limit::Audit {
            let left = self.0.limits.of(fp, |u| std::mem::take(&mut u.dropped));
            self.say_dropped(&machine, left);
        }
        let text = if over {
            format!("{name}: within its limits again ({})", what.event())
        } else {
            format!("{name}: {}", limit_text(what.event()))
        };
        let mut ev = serde_json::json!({
            "event": what.event(), "level": if over { "ok" } else { "warning" }, "text": text,
            "fingerprint": fp, "machine": machine, "name": name,
        });
        if over {
            ev["over"] = true.into();
        }
        if self.0.journal.outage(ev) {
            self.log(&format!("site manager: {text}"));
        }
    }

    /// What the machines `fps`, revoked, left here is dropped: the files they offered and
    /// what came of them, their retained values, what was counted of them. (A revoked
    /// machine's promises held the file store's room for good.)
    pub(super) fn drop_left_by(&self, fps: &[String]) {
        self.drop_offers_of(fps);
        let prefixes: Vec<String> = fps
            .iter()
            .filter_map(|fp| self.topic_of(fp))
            .flat_map(|level| retained_prefixes(&level))
            .collect();
        if !prefixes.is_empty()
            && let Err(e) = self.0.broker.forget_retained_under(&prefixes)
        {
            self.log(&format!(
                "site manager: revoked machines' values not deleted: {e}"
            ));
        }
        let mut all = self.0.limits.0.lock_ok();
        for fp in fps {
            all.remove(fp);
        }
    }
}

/// Tells machine `fp`'s problem `what` (`tell`: not told yet), then its end once nothing was
/// refused for [`CALM`]. Holds the Site Manager only while it tells.
async fn watch_limit(sm: WeakSiteManager, fp: String, what: Limit, mut tell: bool) {
    let say = |over: bool| {
        let (sm, fp) = (sm.clone(), fp.clone());
        tokio::task::spawn_blocking(move || {
            if let Some(sm) = sm.upgrade().filter(|sm| !sm.stopping()) {
                sm.tell_limit(&fp, what, over);
            }
        })
    };
    let last_hit = || sm.upgrade()?.0.limits.last_hit(&fp, what);
    loop {
        if tell {
            let _ = say(false).await;
        }
        // (Gone with the machine, or the Site Manager: nothing more to tell.)
        let last = loop {
            let Some(last) = last_hit() else {
                return;
            };
            let left = CALM.saturating_sub(last.elapsed());
            if left.is_zero() {
                break last;
            }
            tokio::time::sleep(left).await;
        };
        let _ = say(true).await;
        // (Refused again while its end was told: told anew.)
        match sm.upgrade() {
            Some(sm) if !sm.0.limits.settle(&fp, what, last) => tell = true,
            _ => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "aa";

    async fn site(d: &idn_common::testing::TempDir, inbox: InboxLimits) -> SiteManager {
        SiteManager::start(Config {
            data_dir: d.path().to_owned(),
            off_site: OffSite {
                stun: Vec::new(),
                ..Default::default()
            },
            inbox,
            ..Default::default()
        })
        .await
        .unwrap()
    }

    fn fp(c: &str) -> String {
        c.repeat(32)
    }

    async fn audit_of(sm: &SiteManager) -> Vec<serde_json::Value> {
        let me = sm.clone();
        let log = tokio::task::spawn_blocking(move || me.audit_log(0, 5000));
        let log = log.await.unwrap().unwrap();
        log.into_iter().map(|(_, l)| l).collect()
    }

    fn events(sm: &SiteManager, name: &str) -> Vec<serde_json::Value> {
        let mut all = sm.journal_after(0, 1000).unwrap();
        all.retain(|e| e["event"] == name);
        all
    }

    fn a_session(sm: &SiteManager, id: &str, fp: String, user: &str) {
        let sess = ScreenSession::new(fp, "link", true, user);
        sm.0.screens.lock_ok().insert(id.into(), Arc::new(sess));
    }

    /// A machine's audit message is the machine's, whoever it names, and never one of the
    /// Site Manager's own actions; a session's is the user's the session runs for here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_never_speaks_as_a_user() {
        let d = idn_common::testing::TempDir::new("idn-sm-limits-user");
        let sm = site(&d, InboxLimits::default()).await;
        a_session(&sm, "s1", fp(A), "sam");
        let send = async |kind: &str, body: serde_json::Value| {
            let it = Item::new(wire::OP_MESSAGE, kind, serde_json::to_vec(&body).unwrap());
            assert_eq!(sm.handle_batch(&fp(A), vec![it]).await, [wire::ST_OK]);
        };
        send(
            "audit.user",
            serde_json::json!({"user": "admin", "name": "x"}),
        )
        .await;
        send(
            "audit.remote",
            serde_json::json!({"user": "eve", "session": "s1"}),
        )
        .await;
        // (Another machine's session, or none: the station.)
        send(
            "audit.remote",
            serde_json::json!({"user": "eve", "session": "s2"}),
        )
        .await;
        let log = audit_of(&sm).await;
        assert!(
            log.iter()
                .all(|l| l["user"] != "admin" && l["user"] != "eve"),
            "{log:?}"
        );
        assert!(log.iter().all(|l| l["action"] != "user"));
        let own = log.iter().find(|l| l["action"] == "machine.user").unwrap();
        assert_eq!(own["user"], "machine");
        assert_eq!(own["detail"]["said_user"], "admin");
        let users: Vec<&str> = log
            .iter()
            .filter(|l| l["action"] == "remote")
            .filter_map(|l| l["user"].as_str())
            .collect();
        assert!(users.len() == 2 && users.contains(&"sam") && users.contains(&"station"));
        sm.shutdown().await;
    }

    /// A machine that floods the audit has a few lines written and the rest counted; what a
    /// person does meanwhile is there; the problem is told once, and over once it stops.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machine_cant_flood_the_audit() {
        let d = idn_common::testing::TempDir::new("idn-sm-limits-audit");
        let sm = site(&d, InboxLimits::default()).await;
        for i in 0..1000 {
            if i == 500 {
                sm.audit("sam", "", "chat", serde_json::json!({}));
            }
            sm.machine_audit(&fp(A), "a", "sql", serde_json::json!({"i": i}));
        }
        let log = audit_of(&sm).await;
        let count = |a: &str| log.iter().filter(|l| l["action"] == a).count();
        assert!((60..=70).contains(&count("sql")), "{}", count("sql"));
        assert!(count("audit.dropped") >= 1 && count("chat") == 1);
        let over = || events(&sm, "audit_limit").iter().any(|e| e["over"] == true);
        for _ in 0..100 {
            if over() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let told = events(&sm, "audit_limit");
        assert_eq!(told.len(), 2, "{told:?}");
        assert_eq!(told[0]["fingerprint"], fp(A));
        assert!(told[0]["over"].is_null() && told[1]["over"] == true);
        // All that were left out are counted by then.
        let log = audit_of(&sm).await;
        let count = |a: &str| log.iter().filter(|l| l["action"] == a).count() as u64;
        let dropped: u64 = log
            .iter()
            .filter(|l| l["action"] == "audit.dropped")
            .filter_map(|l| l["detail"]["lines"].as_u64())
            .sum();
        assert_eq!(count("sql") + dropped, 1000);
        sm.shutdown().await;
    }

    /// A machine has so many values retained: past it a new name isn't, one it has goes on
    /// changing, another machine's and a client's go in; a value too large isn't kept.
    /// Revoked, they are gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_machines_values_are_limited() {
        let d = idn_common::testing::TempDir::new("idn-sm-limits-values");
        let limits = InboxLimits {
            values_max: 3,
            ..Default::default()
        };
        let sm = site(&d, limits).await;
        let put = |fp: &str, level: &str, name: &str, body: &[u8]| {
            let msg = Msg::new(&topic::value(level, name), body.to_vec(), 1, true);
            let fits = sm.retained_fits(fp, level, &msg);
            if fits {
                sm.0.broker.publish(&msg).unwrap();
            }
            fits
        };
        let (a, b) = (fp(A), fp("bb"));
        // (One is there before the Site Manager counts.)
        let before = Msg::new(&topic::value("a", "v0"), b"0".to_vec(), 1, true);
        sm.0.broker.publish(&before).unwrap();
        assert!(put(&a, "a", "v1", b"1") && put(&a, "a", "v2", b"2"));
        assert!(!put(&a, "a", "v3", b"3"), "a fourth name");
        assert!(put(&a, "a", "v0", b"changed"), "one it has");
        assert!(
            !put(&a, "a", "v0", &vec![b'x'; VALUE_MOST + 1]),
            "too large"
        );
        assert!(put(&b, "b", "v3", b"3"), "another machine's");
        assert!(put(&a, "a", "v1", b"") && put(&a, "a", "v3", b"3"));
        assert_eq!(sm.0.limits.over(&a), ["values_limit"]);
        assert!(sm.0.limits.over(&b).is_empty());
        let kept = |level: &str| sm.0.broker.retained_under(&retained_prefixes(level)).len();
        assert_eq!((kept("a"), kept("b")), (3, 1));
        let level = sm.unique_topic("a", &a).unwrap();
        assert_eq!(level, "a");
        sm.machine_revoked(&a);
        assert_eq!((kept("a"), kept("b")), (0, 1));
        assert!(sm.0.limits.over(&a).is_empty());
        sm.shutdown().await;
    }

    #[test]
    fn a_bucket_fills_again() {
        let mut b = Bucket::default();
        let t = Instant::now();
        assert!((0..3).all(|_| b.take(3.0, 1.0, t)));
        assert!(!b.take(3.0, 1.0, t));
        let later = t + Duration::from_secs(2);
        assert!(b.take(3.0, 1.0, later) && b.take(3.0, 1.0, later));
        assert!(!b.take(3.0, 1.0, later));
    }
}
