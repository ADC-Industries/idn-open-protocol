//! The Site Manager's commands (`POST /api/v1/<command>`), by name: run for a user with
//! a role, through the shared API front (`crate::front`: the change header, sequence
//! numbers, the role and the audit checked there), the push channel and a host's typed
//! calls alike. What needs the request itself (logging in and out, a backup's file, a
//! restore, a release's pieces) is in requests.rs.

use super::*;
use idn_common::code::Code;

mod changes;

impl State {
    /// Command `cmd` with its JSON `body` for `user` (with `role`): the answer, as
    /// over HTTP.
    pub(super) fn command(
        &self,
        cmd: &str,
        body: &[u8],
        user: &str,
        role: Option<users::Role>,
    ) -> Response {
        match cmd {
            "release/done" => self.cmd_release_done(user),
            "release/delete" => match crate::site_api::release_delete(
                &self.updates,
                &field(body, "product").unwrap_or_default(),
                &field(body, "version").unwrap_or_default(),
                user,
            ) {
                Ok(()) => ok(),
                Err(e) => e.lan(),
            },
            "update" => self.cmd_update(body, user),
            "update/stop" => {
                if self.updates.stop() {
                    ok()
                } else {
                    Response::json_err("409 Conflict", "no staged update is under way")
                }
            }
            "rollback" => self.cmd_rollback(body, user),
            // The one revoke rule (§SM.4.5, crate::site_api::revoke), by this user.
            "revoke" => {
                let fp = field(body, "fingerprint").unwrap_or_default();
                match crate::site_api::revoke(self, &fp, user) {
                    Ok(()) => ok(),
                    Err(e) => e.lan(),
                }
            }
            "apply" => match self.apply(body) {
                Ok(v) => Response::json(v.to_string()),
                Err(e) => refused(&e),
            },
            "apply_template" => match self.apply_template(body) {
                Ok(v) => Response::json(v.to_string()),
                Err(e) => refused(&e),
            },
            "copy_settings" => match self.copy_settings(body) {
                Ok(v) => Response::json(v.to_string()),
                Err(e) => refused(&e),
            },
            // One cell of the matrix (crate::matrix): the change it means, made.
            "route_cell" => match self.route_cell(body) {
                Ok(v) => Response::json(v.to_string()),
                Err(e) => refused(&e),
            },
            // A change to a network device answered with what was done: for a setting
            // (R.32 stage 2), the value the device reads back (K.14).
            "network-devices/do" => self.cmd_network_do(body),
            // The site's MQTT broker (idn-site-manager.md §SM.6): on or off, its address; logins.
            "mqtt" => self.cmd_mqtt(body),
            // The broker's logins (§SM.6.1): the one way to change them, with the link or
            // without (`--no-link`); listed in the status's `mqtt.users` (admins).
            "mqtt_user" => self.cmd_mqtt_user(body),
            // The metrics token (N5): a new one (shown once, kept as its hash) or none.
            "metrics_token" => self.cmd_metrics_token(body),
            // Routing presets (N3, idn-routing.md §A.11).
            "routing_preset" => self.cmd_routing_preset(body),
            "template" => self.cmd_template(body),
            // A join code for one machine (extensions §E.10.10): shown this once, then
            // listed in the status by its expiry and tries only. `{"cancel": id}` takes a
            // waiting one back.
            "join_code" => self.cmd_join_code(body, user),
            // Named, long-lived API keys (admins).
            "api_key" => self.cmd_api_key(body, user),
            "api_key_revoke" => self.cmd_api_key_revoke(body),
            "api_key_rename" => self.cmd_api_key_rename(body),
            // Scheduled backups (§N.42): the schedule, and one now.
            "backup_schedule" => self.cmd_backup_schedule(body),
            // Backup to the cloud (§SM.8.2): the settings, a copy now, a check of the
            // copies (read back, not restored), a restore of one.
            "cloud_backup"
            | "cloud_backup_now"
            | "cloud_backup_verify"
            | "cloud_backup_restore" => self.cmd_cloud_backup(cmd, body),
            // The storage locations (crate::storage): the list, one added, changed, removed
            // or tested, the recovery file, transfers paused or slowed while live, a Google
            // Drive sign-in (its consent page, then the address pasted back).
            "storage.locations"
            | "storage.location_add"
            | "storage.location_change"
            | "storage.location_remove"
            | "storage.location_test"
            | "storage.recovery_export"
            | "storage.live"
            | "storage.drive_start"
            | "storage.drive_finish" => {
                let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
                match self.storage_command(cmd, &v) {
                    Ok(v) => Response::json(v.to_string()),
                    Err(e) => refused(&e),
                }
            }
            // A restore onto a new machine (§SM.8.2), in the order it is made: what a
            // destination holds, a look at one copy, the lost Site Manager's site staged
            // here, the items of a library that come first, a lost machine's folder given
            // to the one in its place.
            "restore/sources" => self.cmd_restore(self.restore_sources(&json_of(body))),
            "restore/preview" => self.cmd_restore(self.restore_preview(&json_of(body))),
            "restore/take_place" => self.cmd_restore(self.restore_take_place(&json_of(body))),
            "restore/first" => self.cmd_restore(self.restore_first(&json_of(body))),
            "restore/adopt_machine" => self.cmd_restore(self.restore_adopt_machine(&json_of(body))),
            // A link test of a machine, answered at once, and what the site needs of a
            // machine's link (idn-link.md §L.4.9): the link component's.
            "link_test" | "link_need" => self.cmd_link(cmd, body),
            "backup_now" => match self.backup_now() {
                Ok(name) => {
                    Response::json(serde_json::json!({"ok": true, "file": name}).to_string())
                }
                Err(e) => refused(&e),
            },
            // A token for an engine (idn-site-manager.md §SM.3.5), for this user, as their role allows.
            "token" => self.token_request(body, user, role.unwrap_or(users::Role::Viewer)),
            // Users (idn-site-manager.md §SM.3): added, changed or removed; their sessions
            // end (crate::site_api, as `/api/users` does it).
            "user" => self.cmd_user(body, user),
            _ => match self.change(cmd, body) {
                Ok(()) => ok(),
                Err(e) if e.code == Code::NotFound && self.no_such_machine(cmd, body) => {
                    Response::json_coded("404 Not Found", &e)
                }
                Err(e) => refused(&e),
            },
        }
    }

    /// Whether what command `cmd`, refused as `not_found`, didn't find is the machine its
    /// `body` names (a 404, as `revoke` answers), not something on that machine.
    fn no_such_machine(&self, cmd: &str, body: &[u8]) -> bool {
        match cmd {
            // (Nothing else it could miss.)
            "relay" => true,
            "restart" | "identify" | "logs" | "node" | "route" | "receiver_latency" => {
                let fp = field(body, "fingerprint").unwrap_or_default();
                !self.ways().known(&fp)
            }
            _ => false,
        }
    }

    /// `release/done`: the release just uploaded kept.
    fn cmd_release_done(&self, user: &str) -> Response {
        match self.updates.upload_done(user) {
            Ok(m) => {
                let s = |k: &str| m[k].as_str().unwrap_or("").to_owned();
                self.log(&format!(
                    "panel: release {} {} kept",
                    s("product"),
                    s("version")
                ));
                Response::json(
                    serde_json::json!({"ok": true, "product": m["product"], "version": m["version"]})
                        .to_string(),
                )
            }
            Err(e) => refused(&e.into()),
        }
    }

    /// `update`: an update sent to the machines named (`to`: a list of fingerprints, `all`,
    /// `machine:<fingerprint>` or `tag:<key>=<value>`), now or when asked, one machine first
    /// unless `staged` is false. Another field is refused.
    fn cmd_update(&self, body: &[u8], user: &str) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let to = only_fields(&v, &["product", "version", "to", "when", "staged"])
            .and_then(|()| crate::updates::To::from_json(&v["to"]));
        let sent = to.and_then(|to| {
            self.updates.send(
                v["product"].as_str().unwrap_or(""),
                v["version"].as_str().unwrap_or(""),
                &to,
                v["when"].as_str().unwrap_or("now"),
                v["staged"].as_bool().unwrap_or(true),
                user,
            )
        });
        match sent {
            Ok((_, j)) => {
                self.log(&format!(
                    "panel: update {} sent ({})",
                    v["version"].as_str().unwrap_or(""),
                    j["state"].as_str().unwrap_or("")
                ));
                Response::json(j.to_string())
            }
            Err(e) => refused(&e),
        }
    }

    /// `rollback`: a machine asked to go back to its release before.
    fn cmd_rollback(&self, body: &[u8], user: &str) -> Response {
        let fp = field(body, "fingerprint").unwrap_or_default();
        match crate::site_api::rollback(&self.updates, &fp, user) {
            Ok(()) => {
                self.log(&format!(
                    "panel: rollback asked of {}",
                    fp.get(..16).unwrap_or(&fp)
                ));
                ok()
            }
            Err(e) => e.lan(),
        }
    }

    /// `network-devices/do`: a change to a network device, answered with what was done.
    fn cmd_network_do(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        match netaudio::do_request(&self.authority, &v) {
            Ok(did) => {
                self.log(&format!("panel: network audio: {did}"));
                Response::json(serde_json::json!({"ok": true, "did": did}).to_string())
            }
            Err(e) => refused(&e),
        }
    }

    /// `mqtt`: the site's MQTT broker on or off, and its address.
    fn cmd_mqtt(&self, body: &[u8]) -> Response {
        let Some(m) = &self.mqtt else {
            return no_broker();
        };
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        // Either left out: as it is now (only `listen` sent turned the broker off:
        // a bug run).
        let now = m.settings();
        let on = v["on"]
            .as_bool()
            .unwrap_or_else(|| now["on"].as_bool().unwrap_or(false));
        let listen = v["listen"]
            .as_str()
            .or_else(|| now["listen"].as_str())
            .unwrap_or("")
            .to_owned();
        match m.set(on, &listen) {
            Ok(()) => {
                self.log(&format!(
                    "panel: site MQTT {}",
                    if on { "on" } else { "off" }
                ));
                ok()
            }
            Err(e) => refused(&e.into()),
        }
    }

    /// `mqtt_user`: one of the broker's logins set or removed.
    fn cmd_mqtt_user(&self, body: &[u8]) -> Response {
        let Some(m) = &self.mqtt else {
            return no_broker();
        };
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        // As the broker matches logins: without spaces around it, never empty.
        let name = v["username"].as_str().unwrap_or("").trim();
        if name.is_empty() {
            return Response::json_err("400 Bad Request", "username: a name");
        }
        if v["remove"].as_bool() == Some(true) {
            return match m.remove_user(name) {
                Ok(true) => ok(),
                Ok(false) => Response::json_err("404 Not Found", "no such MQTT user"),
                Err(e) => Response::json_coded("500 Internal Server Error", &e.into()),
            };
        }
        let Some(password) = v["password"].as_str() else {
            return Response::json_err("400 Bad Request", "password, or remove: true");
        };
        match m.set_user(name, password) {
            Ok(()) => ok(),
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => refused(&e.into()),
            Err(e) => Response::json_coded("500 Internal Server Error", &e.into()),
        }
    }

    /// `metrics_token`: a new metrics token, or none.
    fn cmd_metrics_token(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let path = self.dir.join(METRICS_TOKEN);
        match v["action"].as_str().unwrap_or("") {
            "new" => {
                let token = idn_open_protocol::random::token_hex(24);
                let hash = idn_open_protocol::hash::sha256_hex(token.as_bytes());
                match idn_common::fsutil::write_private(&path, hash.as_bytes()) {
                    Ok(()) => {
                        crate::files::changed(&self.dir);
                        self.log("panel: a new metrics token");
                        Response::json(serde_json::json!({"ok": true, "token": token}).to_string())
                    }
                    Err(e) => Response::json_coded("500 Internal Server Error", &e.into()),
                }
            }
            // (Said off only once it is: with its file still there the token goes on
            // opening the metrics.)
            "off" => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    self.log(&format!("panel: metrics not turned off: {e}"));
                    Response::json_err(
                        "500 Internal Server Error",
                        &format!("the metrics token can't be removed: {e}"),
                    )
                }
                _ => {
                    crate::files::changed(&self.dir);
                    self.log("panel: metrics off");
                    ok()
                }
            },
            _ => Response::json_err("400 Bad Request", "action: new or off"),
        }
    }

    /// `routing_preset`: a routing preset saved, recalled or deleted.
    fn cmd_routing_preset(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let name = v["name"].as_str().unwrap_or("").trim().to_owned();
        match v["action"].as_str().unwrap_or("") {
            "save" => match self.save_preset(&name) {
                Ok(n) => {
                    Response::json(serde_json::json!({"ok": true, "receivers": n}).to_string())
                }
                Err(e) => refused(&e),
            },
            "recall" => match self.recall_preset(&name) {
                Ok(v) => Response::json(v.to_string()),
                Err(e) => refused(&e),
            },
            "delete" => match self.delete_preset(&name) {
                Ok(()) => ok(),
                Err(e) => refused(&e),
            },
            _ => Response::json_err("400 Bad Request", "action: save, recall or delete"),
        }
    }

    /// `template`: a settings template saved or deleted.
    fn cmd_template(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let settings = (!v["delete"].as_bool().unwrap_or(false)).then(|| v["settings"].clone());
        match self.save_template(v["name"].as_str().unwrap_or(""), settings) {
            Ok(()) => ok(),
            Err(e) => refused(&e),
        }
    }

    /// `join_code`: a join code issued, or a waiting one taken back.
    fn cmd_join_code(&self, body: &[u8], user: &str) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        if let Some(id) = v["cancel"].as_u64() {
            return match self.authority.cancel_join_code(id) {
                Ok(()) => ok(),
                Err(e) => refused(&e.into()),
            };
        }
        match self.authority.issue_join_code(user) {
            Ok(c) => {
                self.log(&format!(
                    "panel: join code {} issued by {user}, good for 10 minutes",
                    c.id
                ));
                Response::json(
                    serde_json::json!({"ok": true, "id": c.id, "code": c.code,
                        "shown": idn_open_protocol::trust::show_code(&c.code),
                        "expires": c.expires})
                    .to_string(),
                )
            }
            Err(e) => Response::json_coded("500 Internal Server Error", &e.into()),
        }
    }

    /// `api_key`: a new named API key.
    fn cmd_api_key(&self, body: &[u8], user: &str) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        match self.api_key_new(&v, user) {
            Ok(a) => Response::json(a.to_string()),
            Err(e) => refused(&e),
        }
    }

    /// `api_key_revoke`: an API key revoked.
    fn cmd_api_key_revoke(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        match self.api_key_revoke(&v) {
            Ok(()) => ok(),
            Err(e) => refused(&e),
        }
    }

    /// `api_key_rename`: an API key renamed.
    fn cmd_api_key_rename(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        match self.api_key_rename(&v) {
            Ok(()) => ok(),
            Err(e) => refused(&e),
        }
    }

    /// `backup_schedule`: the schedule of backups set.
    fn cmd_backup_schedule(&self, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        match self.backup_schedule(&v) {
            Ok(()) => ok(),
            Err(e) => refused(&e),
        }
    }

    /// The cloud backup's commands (`cloud_backup`, `cloud_backup_now`, `cloud_backup_verify`,
    /// `cloud_backup_restore`), by `cmd`.
    fn cmd_cloud_backup(&self, cmd: &str, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let r = match cmd {
            "cloud_backup" => self
                .cloud_backup(&v)
                .map(|()| serde_json::json!({"ok": true})),
            "cloud_backup_now" => self
                .cloud_backup_now()
                .map(|()| serde_json::json!({"ok": true})),
            "cloud_backup_verify" => self.cloud_backup_verify(&v),
            _ => self.cloud_backup_restore(&v),
        };
        match r {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => refused(&e),
        }
    }

    /// What a call of a restore onto a new machine answered.
    fn cmd_restore(&self, r: Result<serde_json::Value, SiteError>) -> Response {
        match r {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => refused(&e),
        }
    }

    /// `link_test` or `link_need` (by `cmd`): asked of the link component.
    fn cmd_link(&self, cmd: &str, body: &[u8]) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let Some(l) = self.link_side.lock_ok().clone() else {
            return crate::machine_ops::no_link().lan();
        };
        let r = if cmd == "link_test" {
            l.link_test(v["fingerprint"].as_str().unwrap_or(""), &v)
        } else {
            l.link_need(&v)
        };
        match r {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => e.lan(),
        }
    }

    /// `user`: a user set or removed by `user`.
    fn cmd_user(&self, body: &[u8], user: &str) -> Response {
        let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
        let name = v["name"].as_str().unwrap_or("").trim().to_owned();
        let res = match v["action"].as_str().unwrap_or("") {
            "set" => crate::site_api::role_of(v["role"].as_str()).and_then(|role| {
                crate::site_api::user_set(self, &name, v["password"].as_str(), role).map(|_| ())
            }),
            "remove" => crate::site_api::user_remove(self, &name),
            _ => Err(crate::site_api::ApiError::BadRequest(
                "action: set or remove".into(),
            )),
        };
        match res {
            Ok(()) => {
                self.log(&format!("panel: user {name} changed by {user}"));
                ok()
            }
            Err(e) => e.lan(),
        }
    }

    /// `POST /api/v1/route_cell`: what a click on the cell means ([`crate::matrix::cell_action`]),
    /// made through the change it maps to: `{"ok": true, "did": path, "body"}`, or `{"ok":
    /// true, "did": "nothing", "why"}` when it is so already.
    pub(super) fn route_cell(&self, b: &[u8]) -> Result<serde_json::Value, SiteError> {
        let v: serde_json::Value = serde_json::from_slice(b).map_err(|e| e.to_string())?;
        let m = crate::matrix::build(&self.authority.node_reports(), &self.ds_sources());
        match crate::matrix::cell_action(&m, &v)? {
            crate::matrix::CellAction::Nothing(why) => {
                Ok(serde_json::json!({"ok": true, "did": "nothing", "why": why}))
            }
            crate::matrix::CellAction::Post(path, body) => {
                self.change(path, body.to_string().as_bytes())?;
                Ok(serde_json::json!({
                    "ok": true,
                    "did": path.trim_start_matches("/api/v1/"),
                    "body": body,
                }))
            }
        }
    }

    /// The ways to the site's machines for a command ([`crate::machine_ops`]): the trust
    /// connection, and the link when it runs.
    pub(super) fn ways(&self) -> crate::machine_ops::Ways<'_> {
        crate::machine_ops::Ways {
            authority: &self.authority,
            link: self.link_side.lock_ok().clone(),
        }
    }

    /// The site CA's lists (devices, revocations, denials) sent to the store's copy of the
    /// folder at once: a container replaced within the 30 s sync must not trust a machine
    /// revoked here.
    fn lists_changed(&self) {
        crate::files::changed(&self.dir);
    }

    /// A change from the panel, by its command's name (`route`; a path, `/api/v1/route`, as
    /// the matrix's cells give it, is taken too).
    pub(super) fn change(&self, cmd: &str, b: &[u8]) -> Result<(), SiteError> {
        let cmd = crate::requests::action_of(cmd);
        let a = &self.authority;
        let s = |k: &str| field(b, k).unwrap_or_default();
        let r: io::Result<()> = match cmd {
            "pairing" => {
                let secs = s("seconds").parse::<u64>().unwrap_or(600).clamp(10, 3600);
                a.open_pairing(Duration::from_secs(secs));
                self.log(&format!("panel: pairing window open for {secs} s"));
                Ok(())
            }
            "close" => {
                a.close_pairing();
                Ok(())
            }
            "approve" => return self.change_approve(b),
            "deny" => return self.change_deny(b),
            // A pairing relay, or not.
            "relay" => a.set_relay(&s("fingerprint"), field_bool(b, "on").unwrap_or(false)),
            // A service on a machine restarted, the machine identified on its screens, or its
            // logs asked for now (idn-node.md §N.16): the site's one handler each
            // (`crate::machine_ops`), on the LAN or over the link.
            "restart" | "identify" | "logs" => {
                use idn_open_protocol::node::command::Command;
                let fp = s("fingerprint");
                let c = match cmd {
                    "restart" => {
                        Command::restart(&s("service")).ok_or("service: the service to restart")?
                    }
                    "identify" => Command::identify(
                        field(b, "seconds").and_then(|v| v.trim().parse::<u64>().ok()),
                    ),
                    _ => Command::Logs,
                };
                crate::machine_ops::run(&self.ways(), &fp, &c)
                    .map(|v| {
                        if let Some(snap) = v["snapshot"].as_str() {
                            self.log(&format!("panel: logs collected from {fp} ({snap})"));
                        }
                    })
                    .map_err(crate::site_api::ApiError::into_io)
            }
            "clear" => a.clear_denied(&s("fingerprint")),
            "node" => return self.change_node(b),
            // A receiver's latency on one machine (idn-routing.md §A.12).
            "receiver_latency" => return self.change_receiver_latency(b),
            // Audio routes on one machine (idn-routing.md §A.4, §A.6).
            // A change to the network's devices (roadmap R.32 stage 1b): a subscription set
            // or cleared, a device or channel renamed; made by the Node of a machine that
            // reads that device (or the one asked), audited as every change here.
            // The pool (R.32 stage 1c): a route between a network device and IDN.
            "network-devices/pool" => {
                let v: serde_json::Value = serde_json::from_slice(b).map_err(|e| e.to_string())?;
                let did = netaudio_pool::request(a, &v)?;
                self.log(&format!("panel: network audio: {did}"));
                Ok(())
            }
            "network-devices/do" => {
                let v: serde_json::Value = serde_json::from_slice(b).map_err(|e| e.to_string())?;
                let did = netaudio::do_request(a, &v)?;
                self.log(&format!("panel: network audio: {did}"));
                Ok(())
            }
            "route" => return self.change_route(b),
            "option" | "unset" => {
                let scope = match s("scope").as_str() {
                    "" | "site" => OptionScope::Site,
                    "device" => OptionScope::Device(s("target")),
                    "output" => OptionScope::Output(s("target")),
                    "input" => OptionScope::Input(s("target")),
                    other => return Err(format!("no scope {other:?}").into()),
                };
                if cmd == "option" {
                    a.set_option(&scope, &s("key"), &s("value")).map(|_| ())
                } else {
                    a.unset_option(&scope, &s("key")).map(|_| ())
                }
            }
            "password" => {
                // (One way: users::set_site_password, the administrator's tokens
                // withdrawn too.)
                let r = users::set_site_password(
                    &self.authority,
                    &self.dir,
                    self.settings.store(),
                    &s("password"),
                    self.log_name.as_deref(),
                );
                if r.is_ok() {
                    self.sessions.end_all();
                    self.log("panel: site password changed; everyone logs in again");
                }
                r
            }
            _ => Err(Code::NotFound.io_as(io::ErrorKind::Other, "unknown request")),
        };
        if r.is_ok() && cmd == "clear" {
            self.lists_changed();
        }
        r.map_err(SiteError::from)
    }
}

/// Refuses the request `v` when it has a field not among `known`, by its name: one left
/// unread would change something else than was asked.
pub(crate) fn only_fields(v: &serde_json::Value, known: &[&str]) -> Result<(), SiteError> {
    let mut fields = v.as_object().into_iter().flat_map(|o| o.keys());
    match fields.find(|k| !known.contains(&k.as_str())) {
        Some(k) => Err(Code::BadRequest.why(format!(
            "unknown field `{k}`, expected one of: {}",
            known.join(", ")
        ))),
        None => Ok(()),
    }
}

/// A change not made: 400 with why and its code (whatever the code: the statuses by door
/// are in docs/MEDIA-API.md).
fn refused(e: &SiteError) -> Response {
    Response::json_coded("400 Bad Request", e)
}

/// The site's MQTT broker doesn't run.
fn no_broker() -> Response {
    Response::json_refused(
        "503 Service Unavailable",
        Code::Internal,
        "the MQTT broker couldn't open its store",
    )
}

/// The keys of the `node` command (`SiteCommand::Node`) besides `video_<key>`.
const NODE_KEYS: &[&str] = &[
    "fingerprint",
    "name",
    "interface",
    "require",
    "site_lock",
    "clock",
    "clock_protocol",
    "clock_domain",
    "clock_priority",
    "audio_rate",
    "pin",
    "pin_off",
    "pin_site_only",
    "lan_password",
    "lan_off",
];

/// A command's body as JSON (`null` when it isn't).
fn json_of(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).unwrap_or_default()
}

/// Whether `k` is a key of the `node` command.
fn node_key(k: &str) -> bool {
    NODE_KEYS.contains(&k)
        || k.strip_prefix("video_")
            .is_some_and(|v| idn_open_protocol::node::video::KEYS.contains(&v))
}

#[cfg(test)]
mod tests {
    use super::node_key;

    /// The `node` command's keys: its settings and `video_<key>`; anything else not.
    #[test]
    fn node_keys_are_its_settings() {
        for k in [
            "fingerprint",
            "name",
            "audio_rate",
            "pin_site_only",
            "video_threads",
        ] {
            assert!(node_key(k), "{k}");
        }
        for k in ["nonsense_key", "video_", "video_nonsense", "audio.rate"] {
            assert!(!node_key(k), "{k}");
        }
    }
}
