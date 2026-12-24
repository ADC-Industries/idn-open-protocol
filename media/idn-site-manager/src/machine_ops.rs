//! The site's commands to a machine, each written once (E9, idn-site-manager.md §SM.7.6):
//! identify it on its screens, restart one of its services, fetch its logs. One handler a
//! command ([`run`]) takes the way the one rule says (`crate::reach`, the trust connection
//! first) and sends the command in that way's encoding (`idn_open_protocol::node::command`:
//! `idn_node_set` on the trust connection, a request item on the link); the Node reads
//! either back into the same command for its one handler. Both HTTP APIs (`/api/v1` and
//! `/api`) call [`run`].

use crate::reach::{LinkSeen, Purpose, Way};
use crate::site_api::{ApiError, Why};
use idn_authority::Authority;
use idn_common::code::{Code, Refusal, code_of};
use idn_open_protocol::node::command::Command;
use serde_json::{Value, json};
use std::io;
use std::sync::Arc;
use std::time::Duration;

/// How long a machine has to answer a command, seconds (`IDN_COMMAND_WAIT_S`).
pub const COMMAND_WAIT_DEFAULT_S: u64 = 5;
/// How long a machine has to send its logs, seconds (`IDN_LOGS_WAIT_S`).
pub const LOGS_WAIT_DEFAULT_S: u64 = 20;

/// How long `c` waits for its answer: the setting, else its default.
pub fn wait_for(c: &Command) -> Duration {
    let (name, default) = match c {
        Command::Logs => ("IDN_LOGS_WAIT_S", LOGS_WAIT_DEFAULT_S),
        _ => ("IDN_COMMAND_WAIT_S", COMMAND_WAIT_DEFAULT_S),
    };
    let secs = idn_common::switches::value(name)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(default);
    Duration::from_secs(secs)
}

/// The link's side of the machines, for the commands: who it reaches now, and a request
/// to one of them with its answer (status, payload). Blocking: called from the LAN API's
/// threads, or from a blocking task of the link's API.
pub(crate) trait LinkSide: Send + Sync {
    /// Connected on the link now.
    fn online(&self, fp: &str) -> bool;
    /// Whether it has a record of `fp`, connected or not.
    fn knows(&self, fp: &str) -> bool {
        self.online(fp)
    }
    /// A request item to machine `fp`, its answer (status, payload) within `timeout`.
    fn request(
        &self,
        fp: &str,
        kind: &str,
        payload: Vec<u8>,
        timeout: Duration,
    ) -> io::Result<(u8, Vec<u8>)>;
    /// The library the hosting program serves the machines over the link, while it is open.
    fn served_library(&self) -> Option<Arc<idn_library::server::LibraryServer>> {
        None
    }
    /// Starts a link test of machine `fp` (idn-link.md §L.4.9; `body` may carry
    /// `need_up_kbps`, `need_down_kbps`), answered at once.
    fn link_test(&self, _fp: &str, _body: &Value) -> Result<Value, ApiError> {
        Err(no_link())
    }
    /// Changes what the site needs of a machine's link (those of `up_kbps`, `down_kbps`,
    /// `rtt_ms`, `loss_pct` given); answers it as it now is.
    fn link_need(&self, _change: &Value) -> Result<Value, ApiError> {
        Err(no_link())
    }
    /// The undecided requests made with enrolment tokens
    /// ([`SiteManager::waiting`](crate::link::server::SiteManager::waiting)).
    fn waiting(&self) -> io::Result<Vec<crate::link::server::TokenRecord>> {
        Ok(Vec::new())
    }
    /// The machine waiting on enrolment token `id` admitted or refused; whether one was.
    fn decide_waiting(&self, _id: &str, _admit: bool) -> io::Result<bool> {
        Ok(false)
    }
}

/// The link component doesn't run.
pub(crate) fn no_link() -> ApiError {
    ApiError::Unavailable(Why::new(Code::NoLink, "the link isn't running"))
}

/// A machine's refusal over the link, read from its answer `body`: its JSON (`{"error",
/// "code"}`), or its plain text (an older machine's), [`Code::MachineRefused`] when it
/// gives no code.
pub(crate) fn machine_refusal(body: &[u8]) -> Refusal {
    let mut no = Refusal::read(body, Code::MachineRefused);
    if no.text.is_empty() {
        no.text = "the machine refused".into();
    }
    no
}

/// A Node's refusal on its trust connection (`error`, and `code` when it gives one);
/// `or`: what is said when it gives no words.
pub(crate) fn node_refusal(reply: &idn_open_protocol::xml::Element, or: &str) -> Refusal {
    Code::sent(reply.attr("code"), Code::MachineRefused).why(reply.attr("error").unwrap_or(or))
}

/// The ways to the site's machines: the trust connection (the site authority) and, when
/// the link component runs, the link.
pub(crate) struct Ways<'a> {
    /// The site authority (its Nodes' trust connections).
    pub authority: &'a Authority,
    /// The link, when it runs.
    pub link: Option<Arc<dyn LinkSide>>,
}

impl Ways<'_> {
    /// Machine `fp` as the site reaches it now (the one presence list, `crate::reach`).
    fn reach(&self, fp: &str) -> Option<crate::reach::Reach> {
        let a = self.authority;
        let seen: Vec<LinkSeen> = self
            .link
            .iter()
            .filter(|l| l.online(fp))
            .map(|_| LinkSeen {
                fingerprint: fp.to_owned(),
                online: true,
                ..Default::default()
            })
            .collect();
        // (A Node silent on its trust connection for long doesn't count: a lab check.)
        crate::reach::presence(&a.devices(), |f| crate::reach::node_reporting(a, f), &seen)
            .into_iter()
            .find(|r| r.fingerprint == fp)
    }

    /// Whether the site knows machine `fp`: the site CA enrolled it at some time, or the
    /// link has a record of it.
    pub(crate) fn known(&self, fp: &str) -> bool {
        self.authority.ever_enrolled(fp) || self.link.as_ref().is_some_and(|l| l.knows(fp))
    }

    /// `e`, why a call to machine `fp` failed: `not_found` in place of `machine_offline`
    /// for a machine the site doesn't know (it was said to be offline).
    pub(crate) fn not_reached(&self, fp: &str, e: io::Error) -> io::Error {
        if code_of(&e) == Code::MachineOffline && !self.known(fp) {
            Code::NotFound.io("no such machine")
        } else {
            e
        }
    }
}

/// Runs command `c` on machine `fp` the way the one rule says ([`Purpose::Command`],
/// [`Purpose::Logs`]: the trust connection first, else the link): `{}` once it is done
/// (identify, restart), or its logs, one shape whichever way they came: `{"via": "lan" |
/// "link", "at_ms", "files": {name: {"text", "cut"}}}`, with `snapshot` (the name the Site
/// Manager keeps them under) on the LAN and `machine` (its host name) on the link. A machine
/// the site doesn't know is `not_found`, one it knows and doesn't reach `machine_offline`.
pub(crate) fn run(ways: &Ways, fp: &str, c: &Command) -> Result<Value, ApiError> {
    let away = |why: &str| ApiError::from(ways.not_reached(fp, Code::MachineOffline.io(why)));
    let r = ways
        .reach(fp)
        .ok_or_else(|| away("the machine isn't connected (neither on the LAN nor on the link)"))?;
    let purpose = match c {
        Command::Logs => Purpose::Logs,
        _ => Purpose::Command,
    };
    let wait = wait_for(c);
    match r.way_for(purpose) {
        Some(Way::Trust) => on_trust(ways.authority, fp, c, wait),
        Some(Way::Link) => match &ways.link {
            Some(l) => on_link(l.as_ref(), fp, c, wait),
            None => Err(no_link()),
        },
        None => Err(away("the machine isn't connected")),
    }
}

/// On the trust connection: the command as `idn_node_set`; the logs kept as a snapshot
/// (`Authority::collect_logs`) and read back for the answer.
fn on_trust(a: &Authority, fp: &str, c: &Command, wait: Duration) -> Result<Value, ApiError> {
    if *c == Command::Logs {
        let stamp = a.collect_logs(fp, wait).map_err(refused)?;
        let names: Vec<String> = a
            .log_snapshots()
            .into_iter()
            .find(|(f, s, _)| f == fp && *s == stamp)
            .map(|(_, _, files)| files.into_iter().map(|(name, _)| name).collect())
            .unwrap_or_default();
        let mut files = serde_json::Map::new();
        for name in names {
            if let Ok(text) = a.log_file(fp, &stamp, &name) {
                files.insert(name, json!({ "text": text, "cut": false }));
            }
        }
        return Ok(json!({
            "via": "lan",
            "snapshot": stamp,
            "at_ms": idn_common::epoch::millis(),
            "files": files,
        }));
    }
    let reply = a.command_node(fp, c, wait).map_err(refused)?;
    if reply.attr("ok") == Some("true") {
        Ok(json!({}))
    } else {
        Err(ApiError::BadRequest(
            node_refusal(&reply, "the machine refused").into(),
        ))
    }
}

/// On the link: the command as its request item; the logs as the machine sends them.
fn on_link(l: &dyn LinkSide, fp: &str, c: &Command, wait: Duration) -> Result<Value, ApiError> {
    let (kind, payload) = c.link_item();
    match l.request(fp, kind, payload, wait) {
        Ok((st, body)) if st == idn_link::wire::ST_OK => {
            if *c != Command::Logs {
                return Ok(json!({}));
            }
            let mut v: Value = serde_json::from_slice(&body).unwrap_or_default();
            if let Some(o) = v.as_object_mut() {
                o.insert("via".into(), "link".into());
            }
            Ok(v)
        }
        Ok((_, body)) => Err(ApiError::BadRequest(machine_refusal(&body).into())),
        Err(e) => Err(refused(e)),
    }
}

/// An error on the way: a machine that didn't answer in time said so (504), one gone
/// (503), anything else by its kind.
fn refused(e: io::Error) -> ApiError {
    match e.kind() {
        io::ErrorKind::TimedOut => ApiError::Timeout(
            "no answer in time: the machine may have just gone (it shows as offline within a minute)"
                .into(),
        ),
        io::ErrorKind::NotConnected => ApiError::Unavailable(Refusal::from(&e).into()),
        _ => e.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// A link standing in for the real one: the machines it reaches, what it was sent.
    #[derive(Default)]
    struct FakeLink {
        online: Vec<String>,
        sent: Mutex<Vec<(String, String, Value)>>,
    }

    impl LinkSide for FakeLink {
        fn online(&self, fp: &str) -> bool {
            self.online.iter().any(|f| f == fp)
        }
        fn request(
            &self,
            fp: &str,
            kind: &str,
            payload: Vec<u8>,
            _timeout: Duration,
        ) -> io::Result<(u8, Vec<u8>)> {
            let body: Value = serde_json::from_slice(&payload).unwrap_or_default();
            self.sent
                .lock()
                .unwrap()
                .push((fp.to_owned(), kind.to_owned(), body));
            let answer = if kind == idn_open_protocol::node::command::LINK_LOGS {
                json!({"machine": "booth", "at_ms": 1, "files": {"idn-node.log": {"text": "hi", "cut": false}}})
            } else {
                json!({"ok": true})
            };
            Ok((idn_link::wire::ST_OK, serde_json::to_vec(&answer).unwrap()))
        }
    }

    /// One handler, the way chosen once: a machine only on the link is sent each command
    /// as the link's item, the logs come back in the one shape; a machine reached neither
    /// way is said to be unreachable, one the site doesn't know not to be there.
    #[test]
    fn one_handler_takes_the_way_the_rule_says() {
        let dir = idn_common::testing::TempDir::new("idn-sm-machine-ops");
        let a = Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.path().to_owned(),
            passphrase: None,
        })
        .unwrap();
        let link = Arc::new(FakeLink {
            online: vec!["linked".into()],
            ..Default::default()
        });
        let ways = Ways {
            authority: &a,
            link: Some(link.clone()),
        };
        assert_eq!(
            run(&ways, "linked", &Command::identify(Some(3))).unwrap(),
            json!({})
        );
        assert_eq!(
            run(&ways, "linked", &Command::restart("display").unwrap()).unwrap(),
            json!({})
        );
        let logs = run(&ways, "linked", &Command::Logs).unwrap();
        assert_eq!(logs["via"], "link");
        assert_eq!(logs["files"]["idn-node.log"]["text"], "hi");
        let sent: Vec<(String, Value)> = link
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, k, b)| (k.clone(), b.clone()))
            .collect();
        assert_eq!(
            sent,
            [
                ("idn.identify".to_owned(), json!({"seconds": 3})),
                ("idn.restart".to_owned(), json!({"service": "display"})),
                ("idn.logs".to_owned(), json!({})),
            ]
        );
        // Not reached: 503, nothing sent.
        let key = idn_open_protocol::trust::pki::KeyFile::generate().unwrap();
        let (_, away) = a.enrol_approved(&key.spki(), "Booth", "app").unwrap();
        let away = away.fingerprint.as_str();
        let e = run(&ways, away, &Command::Logs).unwrap_err();
        assert_eq!((e.status(), e.code()), (503, Code::MachineOffline));
        // Not known: 404, nothing sent.
        let e = run(&ways, "nobody", &Command::Logs).unwrap_err();
        assert_eq!((e.status(), e.code()), (404, Code::NotFound));
        assert_eq!(link.sent.lock().unwrap().len(), 3);
        let no_link = Ways {
            authority: &a,
            link: None,
        };
        assert_eq!(
            run(&no_link, away, &Command::Logs).unwrap_err().status(),
            503
        );
        // Another refusal is left as it is.
        let e = ways.not_reached("nobody", Code::NotRunning.io("stopping"));
        assert_eq!(code_of(&e), Code::NotRunning);
    }

    /// A machine's refusal: its own code when it gives one, in words alone still read.
    #[test]
    fn a_machines_refusal_keeps_its_code() {
        let e = machine_refusal(br#"{"error": "no such service", "code": "not_found"}"#);
        assert_eq!(e, Code::NotFound.why("no such service"));
        let e = machine_refusal(b"no such service");
        assert_eq!(e, Code::MachineRefused.why("no such service"));
        let e = machine_refusal(br#"{"error": "later", "code": "a_new_one"}"#);
        assert_eq!(e.code, Code::MachineRefused);
    }
}
