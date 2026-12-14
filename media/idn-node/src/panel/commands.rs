//! The panel's changes (`POST /api/v1/<command>`), by name, run through the shared API
//! front (`web::engine`: the change header, per-control sequence numbers, a read-only
//! caller refused, the audit); see panel/front.rs.

use super::*;

/// The commands this panel takes (its schema; a test checks each has its branch).
pub(super) const COMMANDS: &[&str] = &[
    "settings",
    "route",
    "receiver_latency",
    "service",
    "vscreens",
    "drivers/install",
    "update/check",
    "apps/find",
    "aes67/find",
    "sites/search",
    "retry",
    "pairs/find",
    "pairs/request",
    "pairs/confirm",
    "pairs/answer",
    "site/create",
    "site/join",
    "site/leave",
    "site/switch",
    "site/forget",
    "site/confirm",
    "pairs/remove",
];

/// The commands a session opened by a program (`limited`) is refused: they change the
/// site, which such a panel can't do otherwise (it set the site and the site password;
/// a bug run). `site/confirm` stays open to it (by design).
pub(super) const NOT_FROM_PROGRAMS: &[&str] = &[
    "site/create",
    "site/join",
    "site/leave",
    "site/switch",
    "site/forget",
];

/// The longest a computer's typed name may take to be looked up (the system's lookup has
/// no limit of its own, and held the panel's request; bug run 2026-12).
const LOOKUP_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// `host` (`name[:port]`, the link's port when none) looked up on a thread of its own, for
/// at most [`LOOKUP_WAIT`]: its first IPv4 address.
fn lookup_v4(host: &str) -> Option<std::net::SocketAddr> {
    let host = idn_common::net::with_default_port(host, crate::pairs::LINK_PORT);
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("idn-lookup".into())
        .spawn(move || {
            use std::net::ToSocketAddrs;
            let a = host
                .to_socket_addrs()
                .ok()
                .and_then(|mut a| a.find(|x| x.is_ipv4()));
            let _ = tx.send(a);
        });
    rx.recv_timeout(LOOKUP_WAIT).ok().flatten()
}

impl State {
    /// Command `cmd` with its JSON `body`, from a session opened by a program (`limited`:
    /// [`NOT_FROM_PROGRAMS`] refused).
    pub(super) fn command(&self, cmd: &str, body: &[u8], limited: bool) -> Response {
        if limited && NOT_FROM_PROGRAMS.contains(&cmd) {
            return Response::json_err(
                "403 Forbidden",
                "this panel was opened by a program: the site is changed from the IDN Node's own panel",
            );
        }
        match cmd {
            "settings" => match self.settings(body, limited) {
                Ok(()) => Response::json(r#"{"ok":true}"#),
                Err(e) => Response::json_err("400 Bad Request", &e),
            },
            // Routes of this machine's receivers (idn-routing.md §A.3).
            "route" => match self.set_routes(body) {
                Ok(()) => Response::json(r#"{"ok":true}"#),
                Err(e) => Response::json_err("400 Bad Request", &e),
            },
            // A receiver's latency (idn-routing.md §A.12): `ms` a number, or null for the
            // program's own.
            "receiver_latency" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match latency_of(&v) {
                    Ok(ms) => match self.core.set_receiver_latency(
                        v["receiver"].as_str().unwrap_or(""),
                        ms,
                        false,
                    ) {
                        Ok(()) => Response::json(r#"{"ok":true}"#),
                        Err(e) => Response::json_err("400 Bad Request", &e.to_string()),
                    },
                    Err(e) => Response::json_err("400 Bad Request", e),
                }
            }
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
                    return Response::json_err("400 Bad Request", "give id, and on or auto");
                }
                match self.core.set(Change {
                    service_now: on.map(|on| (id.to_owned(), on)),
                    service_auto: auto.map(|a| (id.to_owned(), a)),
                    ..Default::default()
                }) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e.to_string()),
                }
            }
            // (These two change the computer itself: refused on a machine the site has
            // locked, idn-site-manager.md §SM.3.4, as every other change made here.)
            "vscreens" | "drivers/install" if self.core.site_locked() => Response::json_err(
                "403 Forbidden",
                "this machine is locked by the site: change it from the Site Manager",
            ),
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
                    Err(e) => Response::json_err("400 Bad Request", &e.to_string()),
                }
            }
            // A bundled driver installed (Windows: IDN's virtual sound card).
            "drivers/install" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                let key = v.get("driver").and_then(Value::as_str).unwrap_or("");
                let Some(d) = crate::drivers::by_key(key) else {
                    return Response::json_err("400 Bad Request", "driver: display or audio");
                };
                let installed = crate::drivers::win::install(d);
                self.devices_changed();
                match installed {
                    Ok(reboot) => {
                        Response::json(json!({ "ok": true, "reboot": reboot }).to_string())
                    }
                    Err(e) => Response::json_err("400 Bad Request", &e.to_string()),
                }
            }
            "update/check" => match self.core.check_updates() {
                Ok(()) => Response::json(r#"{"ok":true}"#),
                Err(e) => Response::json_err("400 Bad Request", &e),
            },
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
            "retry" => {
                self.core.retry();
                Response::json(r#"{"ok":true}"#)
            }
            // Linked computers (§N.32): a window showing a PIN, linking to a machine that
            // shows one, and forgetting a link.
            "pairs/find" => {
                let found: Vec<Value> = self
                    .core
                    .pair_find()
                    .iter()
                    .map(
                        |f| json!({"name": f.instance, "addr": f.addr.to_string(), "port": f.port}),
                    )
                    .collect();
                Response::json(json!({"ok": true, "machines": found}).to_string())
            }
            // Asks another computer to link: the code both show; its answer comes in the
            // status (`pairs.outgoing`).
            "pairs/request" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                // An address and port (found on the network), or `host` typed in: a name
                // or an address, `:port` only when not the usual one.
                let addr = match (v["addr"].as_str(), v["port"].as_u64(), v["host"].as_str()) {
                    (Some(a), Some(p), _) => format!("{a}:{p}").parse().ok(),
                    (_, _, Some(h)) => lookup_v4(h),
                    _ => None,
                };
                match addr {
                    Some(a) => match self.core.pair_ask(a) {
                        Ok((name, code)) => Response::json(
                            json!({"ok": true, "name": name, "code": code}).to_string(),
                        ),
                        Err(e) => Response::json_err("400 Bad Request", &e),
                    },
                    None => Response::json_err(
                        "400 Bad Request",
                        "the computer to ask: its name or address (not found)",
                    ),
                }
            }
            // This computer's word on the request it made: `{"ok": true}` the codes match,
            // `false` cancel.
            "pairs/confirm" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match self
                    .core
                    .pair_confirm(v["ok"].as_bool().unwrap_or(false), v["code"].as_str())
                {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            // This computer's answer to a request waiting: accept (remembered or this time
            // only) or reject.
            "pairs/answer" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match self.core.pair_answer(
                    v["accept"].as_bool().unwrap_or(false),
                    v["remember"].as_bool().unwrap_or(false),
                    v["code"].as_str(),
                ) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            // A new site on this machine (§N.11.7):
            // `{"password"}`, its Site Manager's site password.
            "site/create" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match self.core.create_site(v["password"].as_str().unwrap_or("")) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e.to_string()),
                }
            }
            // The one join (§N.46): a join code from the site's Site Manager (§N.11.8),
            // `{"code": "482 913"}`, or a token, `{"token": "IDNJ1-…"}`.
            "site/join" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                let what = v["token"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .or(v["code"].as_str())
                    .unwrap_or("");
                match self.core.join_any(what) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            // Leaves the site (§N.42): its certificates forgotten, no site after.
            "site/leave" => match self.core.leave_site() {
                Ok(()) => Response::json(r#"{"ok":true}"#),
                Err(e) => Response::json_err("400 Bad Request", &e),
            },
            // Remembered sites (§N.43): one made active, or one not active forgotten.
            "site/switch" | "site/forget" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                let which = v["site"].as_str().unwrap_or("");
                let r = if cmd == "site/switch" {
                    self.core.switch_site(which, false)
                } else {
                    self.core.forget_site(which)
                };
                match r {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            // Joining a site by code: the Site Manager shows the same code, or not.
            "site/confirm" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match self.core.enrollment() {
                    Some(e) => {
                        e.confirm_code(v["matches"].as_bool().unwrap_or(false));
                        Response::json(r#"{"ok":true}"#)
                    }
                    None => Response::json_err("400 Bad Request", "no site being joined"),
                }
            }
            "pairs/remove" => {
                let v: Value = serde_json::from_slice(body).unwrap_or_default();
                match self.core.pair_remove(v["fp"].as_str().unwrap_or("")) {
                    Ok(()) => Response::json(r#"{"ok":true}"#),
                    Err(e) => Response::json_err("400 Bad Request", &e),
                }
            }
            _ => Response::json_err("404 Not Found", &format!("no command {cmd:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::lookup_v4;

    /// A typed computer looked up off the request: its IPv4 address, the link's port
    /// unless one is given; an IPv6 address only is none.
    #[test]
    fn a_typed_computer_is_looked_up() {
        let at = |s: &str| lookup_v4(s).map(|a| a.to_string());
        let port = crate::pairs::LINK_PORT;
        assert_eq!(at("192.0.2.7"), Some(format!("192.0.2.7:{port}")));
        assert_eq!(at("192.0.2.7:4000").as_deref(), Some("192.0.2.7:4000"));
        assert_eq!(at("[::1]:4000"), None);
    }
}
