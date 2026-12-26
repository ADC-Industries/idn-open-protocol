//! The panel's changes (`POST /api/v1/<command>`), by name, run through the shared API
//! front (`web::engine`: the change header, per-control sequence numbers, a read-only
//! caller refused, the audit); see panel/front.rs.

use super::*;
use crate::server::operations::{
    AnswerPair, Ask, AskPair, CheckUpdates, ConfirmPair, ConfirmSite, FindPairs, ForgetSite, Join,
    LeaveSite, PanelAccess, ReceiverLatency, RemovePair, Retry, SetRoutes, SwitchSite,
    asked_by_panel, command_access, commands, count_commands,
};

/// The commands this panel takes, from the table of operations (its schema; a test checks
/// each has its branch).
pub(super) const COMMANDS: &[&str] = &commands::<{ count_commands() }>();

/// The commands a session opened by a program is refused ([`PanelAccess::Full`]).
#[cfg(test)]
pub(super) const NOT_FROM_PROGRAMS: &[&str] = &[
    "site/create",
    "site/join",
    "site/leave",
    "site/switch",
    "site/forget",
];

/// Why the table's rule `access` for a command doesn't let it, if it doesn't: from a session
/// a program opened (`limited`), or on a machine its site `locked`.
fn not_let(
    access: Option<PanelAccess>,
    limited: bool,
    locked: impl FnOnce() -> bool,
) -> Option<refused::Refusal> {
    match access {
        Some(PanelAccess::Full) if limited => Some(Code::NotAllowed.why(
            "this panel was opened by a program: the site is changed from the IDN Node's own panel",
        )),
        Some(PanelAccess::Unlocked) if locked() => Some(
            Code::SiteLocked
                .why("this machine is locked by the site: change it from the Site Manager"),
        ),
        _ => None,
    }
}

impl State {
    /// Operation `O` of the Node, asked with the JSON `body`.
    fn ask<O: Ask>(&self, body: &[u8]) -> Response {
        match asked_by_panel::<O>(&self.core, body) {
            Ok(done) => Response::json(done.to_string()),
            Err(e) => refused::http("400 Bad Request", e),
        }
    }

    /// Whether a command's `fingerprint` is this machine's, or it names none.
    fn named_here(&self, body: &[u8]) -> bool {
        let v: Value = serde_json::from_slice(body).unwrap_or_default();
        match v.get("fingerprint") {
            None | Some(Value::Null) => true,
            Some(f) => f.as_str().is_some_and(|f| {
                let f = f.trim();
                f.is_empty() || f.eq_ignore_ascii_case(&self.core.fingerprint())
            }),
        }
    }

    /// Command `cmd` with its JSON `body`, from a session opened by a program (`limited`)
    /// or another, once the table's rule for it lets it.
    pub(super) fn command(&self, cmd: &str, body: &[u8], limited: bool) -> Response {
        if let Some(why) = not_let(command_access(cmd), limited, || self.core.site_locked()) {
            return refused::http("403 Forbidden", why);
        }
        // (Before a route is kept: the Site Manager's commands of the same names go to the
        // machine named, this Node's are its own.)
        if matches!(cmd, "route" | "receiver_latency") && !self.named_here(body) {
            return refused::http(
                "404 Not Found",
                Code::NotFound.why("no such machine here: a Node routes its own receivers only"),
            );
        }
        match cmd {
            "settings" => match self.settings(body, limited) {
                Ok(()) => Response::json(r#"{"ok":true}"#),
                Err(e) => refused::http("400 Bad Request", e),
            },
            // Routes of this machine's receivers (idn-routing.md §A.3).
            "route" => self.ask::<SetRoutes>(body),
            // A receiver's latency (idn-routing.md §A.12): `ms` a number, or null for the
            // program's own.
            "receiver_latency" => self.ask::<ReceiverLatency>(body),
            // A service switched on or off, keeping its settings (§N.14.4).
            "service" => {
                // `on`: running now (until the Node starts again); `auto`: whether it
                // starts by itself.
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                let id = v.get("id").and_then(Value::as_str).unwrap_or("");
                let (on, auto) = (
                    v.get("on").and_then(Value::as_bool),
                    v.get("auto").and_then(Value::as_bool),
                );
                if id.is_empty() || (on.is_none() && auto.is_none()) {
                    return refused::http("400 Bad Request", "give id, and on or auto");
                }
                match self.core.set(Change {
                    service_now: on.map(|on| (id.to_owned(), on)),
                    service_auto: auto.map(|a| (id.to_owned(), a)),
                    ..Default::default()
                }) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => refused::http("400 Bad Request", e),
                }
            }
            // A virtual screen added or removed (§N.36): on Windows here and now (the
            // service is LocalSystem); on Linux left for the root helper, done at the next
            // start of the computer.
            "vscreens" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty());
                let changed = vscreens_change(s("action").unwrap_or(""), s("mode"), s("connector"));
                self.devices_changed();
                match changed {
                    Ok(msg) => Response::json(json!({ "ok": true, "message": msg }).to_string()),
                    Err(e) => refused::http("400 Bad Request", e),
                }
            }
            // A bundled driver installed (Windows: IDN's virtual sound card).
            "drivers/install" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                let key = v.get("driver").and_then(Value::as_str).unwrap_or("");
                let Some(d) = crate::drivers::by_key(key) else {
                    return refused::http("400 Bad Request", "driver: display or audio");
                };
                let installed = crate::drivers::win::install(d);
                self.devices_changed();
                match installed {
                    Ok(reboot) => {
                        Response::json(json!({ "ok": true, "reboot": reboot }).to_string())
                    }
                    Err(e) => refused::http("400 Bad Request", e),
                }
            }
            "update/check" => self.ask::<CheckUpdates>(body),
            // The programs with sound open, asked of the session runner for the next minute.
            "apps/find" => {
                self.core.want_audio_apps();
                Response::json(r#"{"ok":true}"#)
            }
            "aes67/find" => {
                self.find_aes67();
                Response::json(r#"{"ok":true}"#)
            }
            // Look for sites on the network again now (§N.22).
            "sites/search" => {
                self.core.search_sites_now();
                Response::json(r#"{"ok":true}"#)
            }
            "retry" => self.ask::<Retry>(body),
            // Linked computers (§N.32): a window showing a PIN, linking to a machine that
            // shows one, and forgetting a link.
            "pairs/find" => self.ask::<FindPairs>(body),
            // Asks another computer to link: the code both show; its answer comes in the
            // status (`pairs.outgoing`).
            "pairs/request" => self.ask::<AskPair>(body),
            // This computer's word on the request it made: `{"ok": true}` the codes match,
            // `false` cancel.
            "pairs/confirm" => self.ask::<ConfirmPair>(body),
            // This computer's answer to a request waiting: accept (remembered or this time
            // only) or reject.
            "pairs/answer" => self.ask::<AnswerPair>(body),
            // A new site on this machine (§N.11.7):
            // `{"password"}`, its Site Manager's site password.
            "site/create" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match self.core.create_site(v["password"].as_str().unwrap_or("")) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => refused::http("400 Bad Request", e),
                }
            }
            // The one join (§N.46): a join code from the site's Site Manager (§N.11.8),
            // `{"code": "482 913"}`, or a token, `{"token": "IDNJ1-…"}`.
            "site/join" => self.ask::<Join>(body),
            // Leaves the site (§N.42): its certificates forgotten, no site after.
            "site/leave" => self.ask::<LeaveSite>(body),
            // Remembered sites (§N.43): one made active, or one not active forgotten.
            "site/switch" => self.ask::<SwitchSite>(body),
            "site/forget" => self.ask::<ForgetSite>(body),
            // Joining a site by code: the Site Manager shows the same code, or not.
            "site/confirm" => self.ask::<ConfirmSite>(body),
            "pairs/remove" => self.ask::<RemovePair>(body),
            _ => refused::http(
                "404 Not Found",
                Code::NotFound.why(format!("no command {cmd:?}")),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session a program opened can't change the site, and a locked machine's screens and
    /// drivers aren't changed by any session; the rest is let through.
    #[test]
    fn programs_and_a_locked_machine_are_refused_what_the_table_says() {
        for cmd in COMMANDS {
            let code = |limited, locked| {
                not_let(command_access(cmd), limited, || locked).map(|no| no.code)
            };
            let site = NOT_FROM_PROGRAMS.contains(cmd);
            let computer = matches!(*cmd, "vscreens" | "drivers/install");
            assert_eq!(code(false, false), None, "{cmd}");
            let from_program = site.then_some(Code::NotAllowed);
            assert_eq!(code(true, false), from_program, "{cmd}");
            let on_locked = computer.then_some(Code::SiteLocked);
            assert_eq!(code(false, true), on_locked, "{cmd}");
        }
    }
}
