//! The panel on the shared API front ([`web::engine`]), as the engines and the Site
//! Manager have it: a change `POST /api/v1/<command>` (the change header, per-control
//! sequence numbers, a read-only token's change refused, every change in the audit),
//! `GET /api/v1/state` (the status, `?after=VERSION` waiting up to 20 s for a newer one),
//! the commands' list (`GET /api/v1/schema`) and the audit. The caller: the loopback
//! session's (`local`, or a session a program opened), the LAN password's or a token's.
//!
//! What stays the API's own (panel.rs, panel/api.rs): the loopback's
//! sessions, the other GETs (`status`, `levels`, `logs`, …). The push channel is the shared one
//! (`{"type": "state", "version", "state"}` when the status changes, the Node's typed
//! events, commands answered in order, `denied`).

use super::*;
use web::engine::{Engine, Refusal};
use web::events::Sequencer;
use web::{Who, audit};

/// GETs the shared front answers.
const SHARED_GETS: &[&str] = &[
    "/api/v1/state",
    "/api/v1/state_schema",
    "/api/v1/schema",
    "/api/v1/audit",
    "/api/v1/events",
];

/// What of the status its version doesn't follow (an uptime or a clock offset moving is no
/// change to send).
pub(super) const RUNNING: web::status::Running = web::status::Running {
    numbers: crate::server::RUNNING_NUMBERS,
    at: &[],
    apart: &[],
};

impl State {
    /// The status as it is now, and its version (moved on when something other than its
    /// running numbers changed since the last look): made again after any change made
    /// through the panel ([`web::status::StatusCache`]).
    fn versioned_status(&self) -> (web::status::Shared, u64) {
        self.status_cache.get(|| self.status())
    }
}

impl Engine for State {
    fn change_header(&self) -> &'static str {
        idn_web::guard::NODE.header
    }

    fn audit(&self) -> &audit::Audit {
        &self.audit
    }

    fn http_sequencer(&self) -> &Mutex<Sequencer> {
        &self.seq
    }

    fn version(&self) -> u64 {
        self.versioned_status().1
    }

    fn wait_change(&self, after: u64, timeout: Duration) {
        let (version, closing) = (|| self.version(), || self.closing());
        self.status_cache
            .wait_past(after, timeout, version, closing);
    }

    /// Once the panel stops. (A long poll went on for up to 20 s after that, and kept the
    /// Node's state with it.)
    fn closing(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The push channel's state (`GET /api/v1/state` is answered in [`Engine::route`]
    /// below, with the numbers as they are now).
    fn state_for(&self, who: &Who) -> Value {
        // (Made first: the version may move with it.)
        self.versioned_status();
        let mut v = Value::clone(&self.status_cache.as_moved());
        v["lan"] = Value::Bool(who.via != web::Via::Local);
        v
    }

    fn schema(&self) -> Value {
        json!({
            "title": "IDN Node panel commands",
            "description": "POST /api/v1/<cmd> with a JSON body (idn-node.md); over the push channel {\"cmd\", \"body\"}.",
            "type": "object",
            "properties": {
                "cmd": {"enum": commands::COMMANDS},
                "body": {"type": "object"},
            },
            "required": ["cmd"],
        })
    }

    fn state_schema(&self) -> Option<Value> {
        Some(crate::panel_state::state_schema())
    }

    /// The Node's typed events (§N.41) as they happen.
    fn pushed_events(&self, _who: &Who, seen: &mut u64) -> Vec<String> {
        self.core.problem_events.pushed(seen)
    }

    fn event_seq(&self) -> u64 {
        self.core.problem_events.seq()
    }

    fn run_for(&self, who: &Who, cmd: &str, body: &Value) -> Result<Value, Refusal> {
        let limited = who.via == web::Via::Local && who.user == LIMITED;
        let resp = self.command(cmd, body.to_string().as_bytes(), limited);
        self.status_cache.changed();
        let answer = Refusal::answer_of(&resp);
        let error = answer.as_ref().err().map(|no| no.why.as_str());
        self.audit.record(who, cmd, body, error);
        answer
    }

    fn route(this: &Arc<Self>, r: &Request, who: &Who) -> Option<Response> {
        let path = r.path.as_str();
        // The state as the shared front gives it, its running numbers (the uptime, the
        // clock's offset) as they are now rather than as at the last change.
        if r.method == "GET" && path == "/api/v1/state" {
            if let Some(after) = r.param("after").and_then(|v| v.parse::<u64>().ok()) {
                this.wait_change(after, Duration::from_secs(20));
            }
            let mut v = Value::clone(&this.versioned_status().0);
            v["lan"] = Value::Bool(who.via != web::Via::Local);
            return Some(Response::json(v.to_string()).with("Cache-Control", "no-store"));
        }
        let shared = match r.method.as_str() {
            "GET" => SHARED_GETS.contains(&path),
            "POST" => path.starts_with("/api/v1/"),
            _ => false,
        };
        if shared {
            return None;
        }
        Some(this.route(r.clone(), true, who.via != web::Via::Local))
    }
}

#[cfg(test)]
mod tests {
    /// An uptime, a clock's offset and a service's time running moving don't move the
    /// status's version; anything else does.
    #[test]
    fn the_version_ignores_the_running_numbers() {
        use super::RUNNING;
        let a = serde_json::json!({
            "version": 3,
            "name": "BOOTH",
            "uptime_s": 61,
            "clock": {"state": "slave", "locked": true, "offset_ns": 120.0, "delay_ns": 40.0,
                      "rate_ppm": 12.3},
            "services": [{"id": "display", "state": "running", "for_s": 11}],
        });
        let mut b = a.clone();
        b["version"] = 4.into();
        b["uptime_s"] = 62.into();
        b["clock"]["offset_ns"] = (-85.0).into();
        b["clock"]["delay_ns"] = 41.0.into();
        b["clock"]["rate_ppm"] = 12.4.into();
        b["services"][0]["for_s"] = 12.into();
        assert_eq!(RUNNING.version_hash(&a), RUNNING.version_hash(&b));
        b["clock"]["locked"] = false.into();
        assert_ne!(RUNNING.version_hash(&a), RUNNING.version_hash(&b));
        let mut c = a.clone();
        c["services"][0]["state"] = "stopped".into();
        assert_ne!(RUNNING.version_hash(&a), RUNNING.version_hash(&c));
    }

    /// The commands refused to a session a program opened are commands (a name misspelt
    /// there refused nothing).
    #[test]
    fn the_commands_refused_to_programs_are_commands() {
        for c in super::commands::NOT_FROM_PROGRAMS {
            assert!(super::commands::COMMANDS.contains(c), "{c} isn't a command");
        }
        assert!(!super::commands::NOT_FROM_PROGRAMS.contains(&"site/confirm"));
    }

    /// Every command listed has its branch, and every branch is listed.
    #[test]
    fn the_commands_listed_are_the_branches() {
        let src = include_str!("commands.rs");
        let body = &src[src.find("match cmd {").unwrap()..];
        for c in super::commands::COMMANDS {
            assert!(body.contains(&format!("\"{c}\"")), "{c} has no branch");
        }
        for line in body.lines() {
            let t = line.trim_start();
            if line.starts_with("            \"") {
                for name in t
                    .split(" =>")
                    .next()
                    .unwrap()
                    .split(" if ")
                    .next()
                    .unwrap()
                    .split(" | ")
                {
                    let name = name.trim().trim_matches('"');
                    assert!(
                        super::commands::COMMANDS.contains(&name),
                        "{name} isn't listed"
                    );
                }
            }
        }
    }
}
