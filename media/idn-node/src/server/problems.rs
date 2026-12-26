//! What is wrong with this machine's place in the site (idn-node.md §N.41.3): the
//! problems now (in the status, `problems`, and in the report to the Site Manager), and a
//! typed event when one starts or ends (on the Node's push channel; to the Site Manager's
//! log when it can be reached).

use super::*;
use idn_web::problems::problem;
use serde_json::{Value, json};

/// The Site Manager not reachable for this long is a problem (a restart of either isn't).
pub const UNREACHABLE_AFTER: Duration = Duration::from_secs(15);

/// The site removed this machine. A problem in the status like the others; its event, with
/// `site` and `server`, comes once a revocation from the remembered sites
/// (`NodeCore::say_revoked`), not from here.
pub const SITE_REVOKED: &str = "site_revoked";

/// The Node started without its settings, which are there and can't be read; over once they
/// are read.
pub const SETTINGS_UNREAD: &str = "settings_unread";

/// The Node's settings were damaged, or gone, at its start; over once a site is chosen or
/// left, or at the next start.
pub const SETTINGS_LOST: &str = "settings_lost";

/// Settings in `node.toml` that say who may do something can't be read: they allow nobody
/// until they are set again.
pub const SETTINGS_NOT_TAKEN: &str = "settings_not_taken";

/// The machine link couldn't start; over once it has.
pub const LINK_NOT_STARTED: &str = "link_not_started";

/// The outbox was damaged at the start and set aside; for as long as the Node runs.
pub const OUTBOX_DAMAGED: &str = "outbox_damaged";

/// The local MQTT endpoint couldn't start; over once it has.
pub const MQTT_NOT_STARTED: &str = "mqtt_not_started";

/// What the watch knows of the machine each second.
#[derive(Debug, Clone, Default)]
pub struct Seen {
    /// The site membership's state (`state_name`), the code's tries left, its error.
    pub state: String,
    pub code_left: Option<u32>,
    pub error: String,
    /// The active site this machine is or was a member of: its id and its address as set
    /// (`None`: not a member yet).
    pub member: Option<(String, String)>,
    /// Enrolled and not reaching the Site Manager, for so long.
    pub unreachable_for: Option<Duration>,
    /// Sites found on the network while no server is set.
    pub sites_found: usize,
    pub server_set: bool,
    /// The site clock's state and lock.
    pub clock_state: String,
    pub clock_locked: bool,
    /// Why the Node's settings (`node.toml`) can't be read, since its start.
    pub settings_unread: Option<String>,
    /// What became of them, when they were damaged or gone at its start.
    pub settings_lost: Option<String>,
    /// The settings that can't be read as `node.toml` has them, each with why.
    pub settings_not_taken: Vec<(&'static str, String)>,
    /// What of the machine link couldn't start.
    pub link: crate::link::service::Troubles,
}

/// The problems in `s`, by name.
pub fn problems_of(s: &Seen) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let mut put = |name: &str, level: &str, text: String, f: Value| {
        out.insert(name.to_owned(), problem(name, level, &text, f));
    };
    if let Some(why) = &s.settings_unread {
        put(
            SETTINGS_UNREAD,
            "error",
            format!(
                "this machine's settings can't be read: it runs on the defaults, joins no site \
                 and changes no setting until they can: {why}"
            ),
            json!({"error": why}),
        );
    }
    if let Some(why) = &s.settings_lost {
        put(
            SETTINGS_LOST,
            "error",
            format!(
                "this machine's settings were lost, and its modules' with them: put a good copy \
                 back, or set them again (and choose its site, if it is in none): {why}"
            ),
            json!({"error": why}),
        );
    }
    if !s.settings_not_taken.is_empty() {
        let names: Vec<_> = s.settings_not_taken.iter().map(|(k, _)| *k).collect();
        let why = s
            .settings_not_taken
            .iter()
            .map(|(k, why)| format!("{k}: {}", why.trim_start_matches(&format!("{k} "))))
            .collect::<Vec<_>>()
            .join("; ");
        put(
            SETTINGS_NOT_TAKEN,
            "warning",
            format!("settings that can't be read allow nobody until they are set again: {why}"),
            json!({"settings": names, "error": why}),
        );
    }
    if let Some(why) = &s.link.not_started {
        put(
            LINK_NOT_STARTED,
            "error",
            format!(
                "the machine link, its modules and the local API couldn't start; tried again \
                 until they do: {why}"
            ),
            json!({"error": why}),
        );
    }
    if let Some((file, why)) = &s.link.outbox_damaged {
        put(
            OUTBOX_DAMAGED,
            "error",
            format!(
                "the outbox was damaged: what was waiting in it isn't sent (kept in {file}), and \
                 a new one is in use: {why}"
            ),
            json!({"file": file, "error": why}),
        );
    }
    if let Some(why) = &s.link.mqtt_down {
        put(
            MQTT_NOT_STARTED,
            "warning",
            format!("the local MQTT endpoint couldn't start; tried again until it does: {why}"),
            json!({"error": why}),
        );
    }
    match s.state.as_str() {
        // (Refused once it was a member: removed, by another word. Its event is the sites'
        // own: `transitions`.)
        "revoked" | "denied" if s.state == "revoked" || s.member.is_some() => {
            let (site, server) = s.member.clone().unwrap_or_default();
            put(
                SITE_REVOKED,
                "error",
                "the site removed this machine".into(),
                json!({"site": site, "server": server}),
            )
        }
        "denied" => put(
            "join_denied",
            "error",
            "the site denied this machine".into(),
            json!({}),
        ),
        "code_expired" => put(
            "join_code_expired",
            "warning",
            "the join code expired or was used: ask the Site Manager for a new one".into(),
            json!({}),
        ),
        "wrong_code" if s.code_left == Some(0) => put(
            "join_code_burned",
            "warning",
            "the join code was used up by wrong tries: ask for a new one".into(),
            json!({}),
        ),
        // A wrong code with tries left (§N.11.8): said again at each wrong try.
        "wrong_code" => put(
            "join_code_wrong",
            "warning",
            format!(
                "the site doesn't know that join code{}",
                s.code_left
                    .map_or(String::new(), |n| format!(": {n} tries left"))
            ),
            json!({"tries_left": s.code_left}),
        ),
        "error" if !s.error.is_empty() => put(
            "site_error",
            "warning",
            format!("site: {}", s.error),
            json!({"error": s.error}),
        ),
        _ => {}
    }
    if let Some(d) = s.unreachable_for.filter(|d| *d >= UNREACHABLE_AFTER) {
        put(
            "site_manager_unreachable",
            "warning",
            match s.error.as_str() {
                "" => format!("the Site Manager hasn't answered for {} s", d.as_secs()),
                why => format!(
                    "the Site Manager hasn't been reached for {} s: {why}",
                    d.as_secs()
                ),
            },
            json!({"for_s": d.as_secs()}),
        );
    }
    if !s.server_set && s.sites_found > 1 {
        put(
            "two_sites",
            "warning",
            format!(
                "{} sites on the network: choose one in the panel",
                s.sites_found
            ),
            json!({"sites": s.sites_found}),
        );
    }
    if idn_open_protocol::node::clock::runs_unlocked(&s.clock_state, s.clock_locked) {
        put(
            "clock_unlocked",
            "warning",
            "the site clock isn't locked".into(),
            json!({"state": s.clock_state}),
        );
    }
    out
}

/// The events between two rounds' problems: each new one as itself; each gone as itself
/// with level `ok` and `over: true`. The clock's only once it had been locked (a clock
/// starting up isn't a lock lost), and its end only after its start was said
/// (`clock_said`, kept between rounds). Never [`SITE_REVOKED`]: the remembered sites say it.
pub fn transitions(
    before: &BTreeMap<String, Value>,
    now: &BTreeMap<String, Value>,
    clock_was_locked: bool,
    clock_said: &mut bool,
) -> Vec<(String, String, String, Value)> {
    let mut out = Vec::new();
    for (k, p) in now.iter().filter(|(k, _)| *k != SITE_REVOKED) {
        // (A wrong join code: each try said, its tries left being new.)
        let again = k == "join_code_wrong" && before.get(k).is_some_and(|b| b != p);
        if (before.contains_key(k) && !again) || (k == "clock_unlocked" && !clock_was_locked) {
            continue;
        }
        if k == "clock_unlocked" {
            *clock_said = true;
        }
        let mut f = p.clone();
        if let Some(o) = f.as_object_mut() {
            for x in ["problem", "level", "text"] {
                o.remove(x);
            }
        }
        out.push((
            k.clone(),
            p["level"].as_str().unwrap_or("warning").to_owned(),
            p["text"].as_str().unwrap_or("").to_owned(),
            f,
        ));
    }
    for k in before
        .keys()
        .filter(|k| !now.contains_key(*k) && *k != SITE_REVOKED)
    {
        if k == "clock_unlocked" && !std::mem::take(clock_said) {
            continue;
        }
        let text = match k.as_str() {
            "clock_unlocked" => "the site clock is locked again".to_owned(),
            "site_manager_unreachable" => "the Site Manager answers again".to_owned(),
            SETTINGS_UNREAD => "this machine's settings are read, and in force".to_owned(),
            SETTINGS_LOST => "this machine's site is known again".to_owned(),
            SETTINGS_NOT_TAKEN => "every setting of this machine can be read again".to_owned(),
            LINK_NOT_STARTED => "the machine link has started".to_owned(),
            MQTT_NOT_STARTED => "the local MQTT endpoint has started, or is off".to_owned(),
            k => format!("{k}: over"),
        };
        out.push((k.clone(), "ok".into(), text, json!({"over": true})));
    }
    out
}

impl NodeCore {
    /// The problems now (§N.41.3), as the status lists them.
    pub fn problems(&self) -> Vec<Value> {
        self.problems_now.lock_ok().values().cloned().collect()
    }

    /// `<problems><problem name level text/>…</problems>` for the report (idn-site-manager.md §SM.7.4).
    pub(super) fn problems_element(&self) -> Element {
        let mut e = Element::new("problems");
        for (k, p) in self.problems_now.lock_ok().iter() {
            e = e.with_child(
                Element::new("problem")
                    .with_attr("name", k)
                    .with_attr("level", p["level"].as_str().unwrap_or(""))
                    .with_attr("text", p["text"].as_str().unwrap_or("")),
            );
        }
        e
    }

    /// One round of the watch: the problems now, their events.
    pub(super) fn watch_problems(
        &self,
        seen: &Seen,
        clock_was_locked: bool,
        clock_said: &mut bool,
    ) {
        let now = problems_of(seen);
        let evs = {
            let mut p = self.problems_now.lock_ok();
            let evs = transitions(&p, &now, clock_was_locked, clock_said);
            *p = now;
            evs
        };
        for (name, level, text, f) in evs {
            self.log(&format!("{level}: {text}"));
            self.problem_events.emit(&name, &level, &text, f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of the Node's problems from what it sees, and the events as they come and go:
    /// a clock starting up is no lock lost; one losing its lock is, and locking again ends
    /// it.
    #[test]
    fn the_nodes_problems_and_their_events() {
        let mut s = Seen {
            state: "enrolled".into(),
            server_set: true,
            clock_state: "slave".into(),
            clock_locked: false,
            ..Default::default()
        };
        let mut said = false;
        let p0 = problems_of(&s);
        assert_eq!(p0.keys().collect::<Vec<_>>(), ["clock_unlocked"]);
        assert!(transitions(&BTreeMap::new(), &p0, false, &mut said).is_empty());
        s.clock_locked = true;
        let p1 = problems_of(&s);
        assert!(
            transitions(&p0, &p1, false, &mut said).is_empty(),
            "first lock: nothing"
        );
        s.clock_locked = false;
        s.unreachable_for = Some(Duration::from_secs(20));
        let p2 = problems_of(&s);
        let ev = transitions(&p1, &p2, true, &mut said);
        let names: Vec<_> = ev.iter().map(|e| e.0.as_str()).collect();
        assert_eq!(names, ["clock_unlocked", "site_manager_unreachable"]);
        assert_eq!(ev[1].3["for_s"], 20);
        s.clock_locked = true;
        let ev = transitions(&p2, &problems_of(&s), true, &mut said);
        assert_eq!(
            (ev[0].0.as_str(), ev[0].1.as_str()),
            ("clock_unlocked", "ok")
        );
        s.clock_locked = false;
        // Short gaps aren't problems.
        s.unreachable_for = Some(Duration::from_secs(3));
        assert!(!problems_of(&s).contains_key("site_manager_unreachable"));
        // Join states.
        for (st, left, want) in [
            ("denied", None, "join_denied"),
            ("code_expired", None, "join_code_expired"),
            ("wrong_code", Some(0), "join_code_burned"),
            ("revoked", None, SITE_REVOKED),
        ] {
            let p = problems_of(&Seen {
                state: st.into(),
                code_left: left,
                ..Default::default()
            });
            assert!(p.contains_key(want), "{st}");
        }
        // Removed by the site it was a member of, or refused by it since: one problem, with
        // the site; its event isn't the watch's.
        for st in ["revoked", "denied"] {
            let p = problems_of(&Seen {
                state: st.into(),
                member: Some(("abcd".into(), "10.0.0.5".into())),
                ..Default::default()
            });
            assert_eq!(p.keys().collect::<Vec<_>>(), [SITE_REVOKED], "{st}");
            assert_eq!(p[SITE_REVOKED]["site"], "abcd");
            assert_eq!(p[SITE_REVOKED]["server"], "10.0.0.5");
            let mut said = false;
            assert!(transitions(&BTreeMap::new(), &p, true, &mut said).is_empty());
            assert!(transitions(&p, &BTreeMap::new(), true, &mut said).is_empty());
        }
        // A wrong code with tries left: `join_code_wrong`, with them (2026-11-19).
        let p = problems_of(&Seen {
            state: "wrong_code".into(),
            code_left: Some(3),
            ..Default::default()
        });
        assert_eq!(p["join_code_wrong"]["tries_left"], 3);
        let two = problems_of(&Seen {
            sites_found: 2,
            ..Default::default()
        });
        assert_eq!(two["two_sites"]["sites"], 2);
    }

    /// The Node's settings not readable: one problem that says why, its event once, and one
    /// more when they are read.
    #[test]
    fn unreadable_settings_are_a_problem_said_once() {
        let (mut said, none) = (false, BTreeMap::new());
        let p = problems_of(&Seen {
            settings_unread: Some("node.toml: no access".into()),
            ..Default::default()
        });
        assert_eq!(p.keys().collect::<Vec<_>>(), [SETTINGS_UNREAD]);
        assert_eq!(p[SETTINGS_UNREAD]["level"], "error");
        assert_eq!(p[SETTINGS_UNREAD]["error"], "node.toml: no access");
        assert_eq!(transitions(&none, &p, false, &mut said).len(), 1);
        assert!(transitions(&p, &p, false, &mut said).is_empty());
        let over = transitions(&p, &none, false, &mut said);
        assert_eq!((over.len(), over[0].1.as_str()), (1, "ok"));
    }

    /// Lists of who may do something that can't be read: one problem naming each, over once
    /// they are set.
    #[test]
    fn unreadable_lists_are_a_problem() {
        let (mut said, none) = (false, BTreeMap::new());
        let p = problems_of(&Seen {
            settings_not_taken: vec![
                ("clock.leader", "\"desk\" is not a clock identity".into()),
                (
                    "netaudio.controllers",
                    "netaudio.controllers \"x\": no".into(),
                ),
            ],
            ..Default::default()
        });
        assert_eq!(p.keys().collect::<Vec<_>>(), [SETTINGS_NOT_TAKEN]);
        let f = &p[SETTINGS_NOT_TAKEN];
        assert_eq!(
            f["settings"],
            json!(["clock.leader", "netaudio.controllers"])
        );
        assert_eq!(
            f["error"],
            "clock.leader: \"desk\" is not a clock identity; netaudio.controllers: \"x\": no"
        );
        assert_eq!(transitions(&none, &p, false, &mut said).len(), 1);
        assert!(transitions(&p, &p, false, &mut said).is_empty());
        assert_eq!(transitions(&p, &none, false, &mut said)[0].1, "ok");
    }

    /// What of the link couldn't start, and settings that were lost: each a problem that says
    /// why, over once it is right again.
    #[test]
    fn what_could_not_start_is_a_problem_until_it_does() {
        let (mut said, none) = (false, BTreeMap::new());
        let p = problems_of(&Seen {
            settings_lost: Some("node.toml: damaged".into()),
            link: crate::link::service::Troubles {
                not_started: Some("no space".into()),
                outbox_damaged: Some(("/s/outbox.redb.bad-1".into(), "not a database".into())),
                mqtt_down: Some("127.0.0.1:1883: in use".into()),
            },
            ..Default::default()
        });
        assert_eq!(
            p.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                LINK_NOT_STARTED,
                MQTT_NOT_STARTED,
                OUTBOX_DAMAGED,
                SETTINGS_LOST
            ]
        );
        assert_eq!(p[LINK_NOT_STARTED]["error"], "no space");
        assert_eq!(p[OUTBOX_DAMAGED]["file"], "/s/outbox.redb.bad-1");
        assert_eq!(p[MQTT_NOT_STARTED]["level"], "warning");
        assert_eq!(transitions(&none, &p, false, &mut said).len(), 4);
        let over = transitions(&p, &none, false, &mut said);
        assert!(over.iter().all(|e| e.1 == "ok" && e.3["over"] == true));
        assert_eq!(over.len(), 4);
    }

    /// The Site Manager's name can't be looked up: said with the outage.
    #[test]
    fn an_outage_says_why() {
        let p = problems_of(&Seen {
            state: "enrolled".into(),
            error: "no such name".into(),
            unreachable_for: Some(Duration::from_secs(20)),
            ..Default::default()
        });
        assert_eq!(p.keys().collect::<Vec<_>>(), ["site_manager_unreachable"]);
        let text = p["site_manager_unreachable"]["text"].as_str().unwrap();
        assert!(text.contains("no such name"), "{text}");
    }

    /// A wrong join code (§N.11.8): an event with the tries left at each wrong try, the code
    /// used up its own; a right one ends it.
    #[test]
    fn each_wrong_join_code_is_said() {
        let mut said = false;
        let seen = |left| Seen {
            state: "wrong_code".into(),
            server_set: true,
            code_left: Some(left),
            ..Default::default()
        };
        let p2 = problems_of(&seen(2));
        let e = transitions(&BTreeMap::new(), &p2, false, &mut said);
        assert_eq!(e[0].0, "join_code_wrong");
        assert_eq!(e[0].3["tries_left"], 2);
        let p1 = problems_of(&seen(1));
        let e = transitions(&p2, &p1, false, &mut said);
        assert_eq!(
            (e[0].0.as_str(), e[0].3["tries_left"].as_u64()),
            ("join_code_wrong", Some(1))
        );
        let p0 = problems_of(&seen(0));
        let evs = transitions(&p1, &p0, false, &mut said);
        let names: Vec<&str> = evs.iter().map(|e| e.0.as_str()).collect();
        assert!(names.contains(&"join_code_burned"), "{names:?}");
    }
}
