//! What is wrong on this machine now, in one list (idn-node.md §N.41.3): the problems of
//! every program connected here (the desk, the switcher, the display service) and the
//! Node's own, in the status's `faults` and at `GET /api/v1/faults`.
//!
//! Each program gives its whole list (`<faults program>`) over the connection it has to its
//! Node anyway, when it changes and every few seconds besides. The Node keeps the last one
//! with the connection, so what a program said goes with it, and a Node started again has
//! all of them within seconds. (Not gathered from the programs' events, which are held back
//! and don't cover every problem; nor asked at the programs' own ports, which are settings
//! and want tokens.)

use super::requests::Req;
use super::*;
use crate::panel_state::{Fault, Faults};
use serde_json::Value;

/// The faults kept of one program at most, and a text's characters.
const MOST: usize = 64;
const TEXT_MOST: usize = 1000;
/// The programs one connection may give lists of (a host runs a desk and a switcher).
const PROGRAMS_MOST: usize = 8;
/// A program's or a problem's name, characters.
const NAME_MOST: usize = 64;

/// The name the Node's own go by.
pub(super) const NODE: &str = "node";

/// A level's place in the list.
fn rank(level: &str) -> u8 {
    match level {
        "error" => 0,
        "warning" => 1,
        _ => 2,
    }
}

/// All of `faults` in one list: errors, then warnings, then what is only to know; of a
/// level the oldest first; with how many there are of each.
pub(super) fn merged(faults: impl IntoIterator<Item = Fault>) -> Faults {
    let mut list: Vec<Fault> = faults.into_iter().collect();
    list.sort_by(|a, b| {
        let key = |f: &Fault| (rank(&f.level), f.since);
        key(a)
            .cmp(&key(b))
            .then_with(|| a.program.cmp(&b.program))
            .then_with(|| a.problem.cmp(&b.problem))
            .then_with(|| a.text.cmp(&b.text))
    });
    let count = |r: u8| list.iter().filter(|f| rank(&f.level) == r).count() as u32;
    Faults {
        errors: count(0),
        warnings: count(1),
        infos: count(2),
        list,
    }
}

/// The faults `text` (a JSON list) gives of `program` in the connected program `app`, at
/// `now` (Unix seconds). What isn't one is left out; `None`: no list at all.
fn given(program: &str, app: &str, text: &str, now: u64) -> Option<Vec<Fault>> {
    let Ok(Value::Array(list)) = serde_json::from_str(text) else {
        return None;
    };
    let one = |v: &Value| {
        let problem = v["problem"].as_str().filter(|p| !p.is_empty())?;
        let level = match v["level"].as_str()? {
            l @ ("error" | "warning" | "info") => l,
            "ok" => return None,
            _ => "warning",
        };
        Some(Fault {
            program: program.to_owned(),
            app: app.to_owned(),
            problem: problem.chars().take(NAME_MOST).collect(),
            level: level.to_owned(),
            text: v["text"].as_str()?.chars().take(TEXT_MOST).collect(),
            since: v["since"].as_u64().map_or(now, |s| s.min(now)),
        })
    };
    Some(list.iter().filter_map(one).take(MOST).collect())
}

/// The Node's own at `now` (Unix seconds), by what each is about: its `problems` by name,
/// and its services that can't run or crashed lately. One there `before` keeps its time.
pub(super) fn own(
    before: &BTreeMap<String, Fault>,
    problems: &BTreeMap<String, Value>,
    services: &[ServiceNow],
    now: u64,
) -> BTreeMap<String, Fault> {
    let mut out = BTreeMap::new();
    let mut put = |key: String, problem: &str, level: &str, text: String| {
        let since = before.get(&key).map_or(now, |f| f.since);
        out.insert(
            key,
            Fault {
                program: NODE.to_owned(),
                app: String::new(),
                problem: problem.to_owned(),
                level: level.to_owned(),
                text,
                since,
            },
        );
    };
    for (name, p) in problems {
        let level = p["level"].as_str().unwrap_or("warning");
        let text = p["text"].as_str().unwrap_or("").to_owned();
        put(name.clone(), name, level, text);
    }
    for s in services {
        let (id, title) = (&s.id, &s.title);
        if s.state == "failed" {
            let text = format!("{title} can't run: {}", s.line.as_deref().unwrap_or(""));
            put(format!("failed {id}"), "service_failed", "error", text);
        }
        if let Some(l) = s.lately.as_ref().filter(|l| l.crashes_in_window > 0) {
            let times = match l.crashes_in_window {
                1 => "once".to_owned(),
                n => format!("{n} times"),
            };
            let last = l.last_exit.as_deref().unwrap_or("not known");
            let min = l.window_s.div_ceil(60);
            let text =
                format!("{title} crashed {times} in the last {min} min (it last ended: {last})");
            put(format!("crashed {id}"), "service_crashed", "warning", text);
        }
    }
    out
}

impl NodeCore {
    /// What is wrong on this machine now: the Node's own and every connected program's.
    pub(crate) fn faults(&self) -> Faults {
        let mut all: Vec<Fault> = self.own_faults.lock_ok().values().cloned().collect();
        all.extend(self.programs_faults());
        merged(all)
    }

    /// The connected programs' alone.
    fn programs_faults(&self) -> Vec<Fault> {
        let clients = self.clients.lock_ok();
        let lists = clients.values().flat_map(|c| c.faults.values());
        lists.flatten().cloned().collect()
    }

    /// `<faults errors warnings/>` for the report (idn-site-manager.md §SM.7.4): how many
    /// its programs have; `None` without any. (The Node's own are in its `problems` and
    /// its services there.)
    pub(super) fn faults_element(&self) -> Option<Element> {
        let f = merged(self.programs_faults());
        (f.errors + f.warnings > 0).then(|| {
            Element::new("faults")
                .with_attr("errors", &f.errors.to_string())
                .with_attr("warnings", &f.warnings.to_string())
        })
    }

    /// The Node's own faults brought up to date (each round of its watch).
    pub(super) fn watch_own_faults(&self) {
        let services = self.services_now();
        let problems = self.problems_now.lock_ok().clone();
        let mut f = self.own_faults.lock_ok();
        *f = own(&f, &problems, &services, idn_common::epoch::secs());
    }

    /// What is wrong now in a program (`<faults program>`, a JSON list), in place of what
    /// it said before; an empty list: nothing is.
    pub(super) fn req_faults(&self, rq: &Req<'_>) -> Element {
        let mut clients = self.clients.lock_ok();
        let Some(c) = clients.get_mut(&rq.cid) else {
            return rq.ok();
        };
        // (Its own name for want of one, or for the Node's.)
        let program: String =
            rq.m.attr("program")
                .filter(|p| !p.is_empty() && *p != NODE)
                .unwrap_or(&c.app)
                .chars()
                .filter(|c| !c.is_control())
                .take(NAME_MOST)
                .collect();
        let Some(list) = given(&program, &c.app, &rq.m.text, idn_common::epoch::secs()) else {
            return rq.error(Code::BadRequest, "faults: not a list");
        };
        if c.faults.len() >= PROGRAMS_MOST && !c.faults.contains_key(&program) {
            return rq.error(Code::TooMany, "faults: too many programs on one connection");
        }
        c.faults.insert(program, list);
        rq.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::super::status_parts::RestartsNow;
    use super::*;
    use serde_json::json;

    /// A connected program with the name `app`.
    fn client(app: &str) -> Client {
        Client {
            app: app.into(),
            pid: 1,
            user: String::new(),
            admin: false,
            uid: None,
            owner: None,
            exe: String::new(),
            since: SystemTime::now(),
            regs: BTreeMap::new(),
            out: None,
            services: None,
            faults: BTreeMap::new(),
        }
    }

    /// `<faults program>` with `list`.
    fn told(program: &str, list: &Value) -> Element {
        Element::new("faults")
            .with_attr("id", "7")
            .with_attr("program", program)
            .with_text(&list.to_string())
    }

    /// Each fault's program, problem and time.
    fn short(f: &Faults) -> Vec<(&str, &str, u64)> {
        f.list
            .iter()
            .map(|x| (x.program.as_str(), x.problem.as_str(), x.since))
            .collect()
    }

    /// Two programs' problems are one list, errors first and of a level the oldest first,
    /// counted by level; one that is over goes with its program's next list, the other
    /// program's stay; and a program's go when it disconnects.
    #[test]
    fn two_programs_problems_are_one_list() {
        let dir = idn_common::testing::TempDir::new("idn-node-faults");
        let core = NodeCore::start(dir.path()).unwrap();
        for (cid, app) in [(9_001, "Mixer"), (9_002, "Switcher")] {
            core.clients.lock_ok().insert(cid, client(app));
        }
        // (The Node's own come from its watch, with their own test.)
        let programs = || merged(core.programs_faults());
        let desk = json!([
            {"problem": "sound_missing", "level": "warning", "text": "Mics", "since": 300},
            {"problem": "recorder_failed", "level": "error", "text": "the disk is full", "since": 400},
        ]);
        let r = core.handle(9_001, &told("desk", &desk));
        assert_eq!((r.name.as_str(), r.attr("id")), ("ok", Some("7")));
        let video = json!([
            {"problem": "stream_failed", "level": "error", "text": "Web", "since": 200},
            {"problem": "stream_input_lost", "level": "info", "text": "Guest", "since": 100},
            {"problem": "lost", "level": "warning", "text": "Cam 1", "since": 250},
        ]);
        assert_eq!(core.handle(9_002, &told("switcher", &video)).name, "ok");
        let f = programs();
        assert_eq!(
            short(&f),
            [
                ("switcher", "stream_failed", 200),
                ("desk", "recorder_failed", 400),
                ("switcher", "lost", 250),
                ("desk", "sound_missing", 300),
                ("switcher", "stream_input_lost", 100),
            ]
        );
        assert_eq!((f.errors, f.warnings, f.infos), (2, 2, 1));
        assert_eq!(f.list[1].app, "Mixer");
        let e = core.faults_element().unwrap();
        assert_eq!(
            (e.attr("errors"), e.attr("warnings")),
            (Some("2"), Some("2"))
        );
        // The desk's are over but one.
        let left = json!([desk[0]]);
        core.handle(9_001, &told("desk", &left));
        assert_eq!((programs().errors, programs().warnings), (1, 2));
        core.clients.lock_ok().remove(&9_002);
        assert_eq!(short(&programs()), [("desk", "sound_missing", 300)]);
        core.handle(9_001, &told("desk", &json!([])));
        assert!(programs().list.is_empty());
        assert!(core.faults_element().is_none());
    }

    /// What a program gives is bounded: its texts cut, its times not to come, no more than
    /// so many of them; what is no fault is left out, what is no list refused, and the
    /// Node's name isn't given away.
    #[test]
    fn a_programs_list_is_bounded() {
        let one = |v: Value| given("desk", "Mixer", &json!([v]).to_string(), 1000).unwrap();
        let f = one(
            json!({"problem": "p", "level": "loud", "text": "x".repeat(5000),
                           "since": 9999}),
        );
        assert_eq!(
            (f[0].level.as_str(), f[0].text.len(), f[0].since),
            ("warning", TEXT_MOST, 1000)
        );
        assert!(one(json!({"problem": "p", "level": "ok", "text": "over"})).is_empty());
        assert!(one(json!({"level": "error", "text": "of what?"})).is_empty());
        assert!(one(json!("words")).is_empty());
        let p = json!({"problem": "p", "level": "error", "text": "t"});
        let many = Value::from(vec![p; 500]).to_string();
        assert_eq!(given("desk", "Mixer", &many, 1000).unwrap().len(), MOST);
        assert!(given("desk", "Mixer", "{}", 1000).is_none());
        let dir = idn_common::testing::TempDir::new("idn-node-faults-bounds");
        let core = NodeCore::start(dir.path()).unwrap();
        core.clients.lock_ok().insert(9_001, client("Player"));
        let no = core.handle(9_001, &told("desk", &json!({"a": 1})));
        assert_eq!(no.name, "error");
        let p = json!([{"problem": "p", "level": "error", "text": "t"}]);
        assert_eq!(core.handle(9_001, &told(NODE, &p)).name, "ok");
        assert_eq!(core.programs_faults()[0].program, "Player");
        for n in 0..PROGRAMS_MOST - 1 {
            assert_eq!(core.handle(9_001, &told(&format!("p{n}"), &p)).name, "ok");
        }
        assert_eq!(core.handle(9_001, &told("more", &p)).name, "error");
    }

    /// The Node's own: its problems, a service that can't run, one that crashed lately
    /// (none that didn't); each since it was first seen, whatever its text is now.
    #[test]
    fn the_nodes_own_keep_their_time() {
        let service = |id: &str, state: &'static str, crashes: u32| ServiceNow {
            id: id.into(),
            kind: "mic",
            title: id.to_uppercase(),
            runs: Runs::Node,
            on: true,
            auto: true,
            state,
            restarts: Some(crashes),
            lately: Some(RestartsNow {
                crashes,
                in_window: crashes,
                crashes_in_window: crashes,
                window_s: 3600,
                last_exit: Some("signal 11".into()),
                last_ran_s: Some(5),
            }),
            for_s: Some(1),
            line: Some("no such device".into()),
            by: None,
        };
        let p = BTreeMap::from([(
            "clock_unlocked".to_owned(),
            json!({"problem": "clock_unlocked", "level": "warning", "text": "no lock"}),
        )]);
        let services = [
            service("mic", "running", 1),
            service("captions", "failed", 0),
            service("display", "running", 0),
        ];
        let first = own(&BTreeMap::new(), &p, &services, 100);
        let f = merged(first.values().cloned());
        assert_eq!(
            short(&f),
            [
                (NODE, "service_failed", 100),
                (NODE, "clock_unlocked", 100),
                (NODE, "service_crashed", 100),
            ]
        );
        assert!(
            f.list[0]
                .text
                .contains("CAPTIONS can't run: no such device")
        );
        assert!(
            f.list[2]
                .text
                .contains("MIC crashed once in the last 60 min")
        );
        assert!(f.list[2].text.contains("signal 11"));
        let again = own(
            &first,
            &BTreeMap::new(),
            &[service("mic", "running", 2)],
            200,
        );
        let f = merged(again.into_values());
        assert_eq!(short(&f), [(NODE, "service_crashed", 100)]);
        assert!(f.list[0].text.contains("2 times"));
    }
}
