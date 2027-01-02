//! The Site Manager's commands (`POST /api/v1/<command>`), by name: run for a user with
//! a role, through the shared API front (`crate::front`: the change header, sequence
//! numbers, the role and the audit checked there), the push channel and a host's typed
//! calls alike; and the rows of the operation table (`crate::ops`), by group. What needs the request itself (logging in and out, a backup's file, a
//! restore, a release's pieces) is in requests.rs.

use super::*;
use crate::ops::{Ask, LinkDoor, Op, by_request, command, no_command};
use crate::site_api::{ApiError, Why};
use crate::users::Role;
use idn_common::code::Code;
use idn_open_protocol::node::command::Command as MachineCommand;
use serde_json::{Value, json};

mod changes;

/// The storage locations (`crate::storage`): the list, one added, changed, removed or
/// tested, the recovery file, transfers paused or slowed while live, a Google Drive sign-in
/// (its consent page, then the address pasted back). On the link component's API they are
/// the locations of a Site Manager an application embeds or runs beside it, this machine's
/// alone (`link/http/storage.rs`).
pub(crate) const STORAGE: &[Op] = &[
    command("storage.locations", Role::Viewer, |s, _| {
        Ok(s.storage_state())
    })
    .on_link(&[LinkDoor("GET", "/api/storage", Role::Viewer)]),
    command("storage.location_add", Role::Admin, |s, a| {
        s.storage_add(a.body).map_err(not_done)
    })
    .on_link(&[LinkDoor("POST", "/api/storage", Role::Admin)]),
    command("storage.location_change", Role::Admin, |s, a| {
        s.storage_change(a.body).map_err(not_done)
    })
    .on_link(&[LinkDoor("PUT", "/api/storage/{id}", Role::Admin)]),
    command("storage.location_remove", Role::Admin, |s, a| {
        s.storage_remove(a.body).map_err(not_done)
    })
    .on_link(&[LinkDoor("DELETE", "/api/storage/{id}", Role::Admin)]),
    command("storage.location_test", Role::Admin, |s, a| {
        s.storage_test(a.body).map_err(not_done)
    })
    .on_link(&[LinkDoor("POST", "/api/storage/{id}/test", Role::Admin)]),
    command("storage.recovery_export", Role::Admin, |s, a| {
        s.storage_recovery(a.body).map_err(not_done)
    }),
    command("storage.live", Role::Operator, |s, a| {
        s.storage_live(a.body).map_err(not_done)
    }),
    command("storage.drive_start", Role::Admin, |s, a| {
        s.storage_drive_start(a.body).map_err(not_done)
    }),
    command("storage.drive_finish", Role::Admin, |s, a| {
        s.storage_drive_finish(a.body).map_err(not_done)
    }),
];

/// Backups and restores: the site's own as a file, the schedule and one now (§N.42), the
/// copies in the cloud (§SM.8.2: the settings, a copy now, a check of the copies read back,
/// a restore of one), and a restore onto a new machine in the order it is made: what a
/// destination holds, a look at one copy, the lost Site Manager's site staged here, the
/// items of a library that come first, a lost machine's folder given to the one in its place.
pub(crate) const BACKUPS: &[Op] = &[
    by_request("backup", Role::Admin),
    by_request("restore", Role::Admin),
    command("backup_schedule", Role::Admin, |s, a| {
        s.backup_schedule(a.body).map_err(not_done)?;
        Ok(done())
    }),
    command("backup_now", Role::Admin, |s, _| {
        let name = s.backup_now().map_err(not_done)?;
        Ok(json!({"ok": true, "file": name}))
    }),
    command("cloud_backup", Role::Admin, |s, a| {
        s.cloud_backup(a.body).map_err(not_done)?;
        Ok(done())
    }),
    command("cloud_backup_now", Role::Admin, |s, _| {
        s.cloud_backup_now().map_err(not_done)?;
        Ok(done())
    }),
    command("cloud_backup_verify", Role::Admin, |s, a| {
        s.cloud_backup_verify(a.body).map_err(not_done)
    }),
    command("cloud_backup_restore", Role::Admin, |s, a| {
        s.cloud_backup_restore(a.body).map_err(not_done)
    }),
    // (Read: what a destination holds as last listed, asked again while the list is made;
    // so not in the audit each time.)
    command("restore/sources", Role::Admin, |s, a| {
        s.restore_sources(a.body).map_err(not_done)
    })
    .read_at("restore/sources", Role::Admin, |s, _| {
        Response::json(s.restore_sources_state().to_string())
    }),
    command("restore/preview", Role::Admin, |s, a| {
        s.restore_preview(a.body).map_err(not_done)
    }),
    command("restore/take_place", Role::Admin, |s, a| {
        s.restore_take_place(a.body).map_err(not_done)
    }),
    command("restore/first", Role::Admin, |s, a| {
        s.restore_first(a.body).map_err(not_done)
    }),
    command("restore/adopt_machine", Role::Admin, |s, a| {
        s.restore_adopt_machine(a.body).map_err(not_done)
    }),
    no_command("snapshot").on_link(&[LinkDoor("POST", "/api/snapshot", Role::Admin)]),
];

/// A command's answer that has nothing more to say.
fn done() -> Value {
    json!({"ok": true})
}

/// Who may do what: the site's users (§SM.3.1: their sessions end when they are changed) and
/// its password, tokens for the engines (§SM.3.5, as the user's role allows), the named,
/// long-lived API keys, the logins of the site's MQTT broker and the broker itself (§SM.6),
/// the metrics token (N5: shown once, kept as its hash).
pub(crate) const PEOPLE: &[Op] = &[
    by_request("logout", Role::Viewer),
    no_command("users")
        .read_at("users", Role::Admin, |s, _| {
            match crate::site_api::users(&s.users) {
                Ok(v) => Response::json(serde_json::to_string(&v).unwrap_or_default()),
                Err(e) => e.lan(),
            }
        })
        .on_link(&[LinkDoor("GET", "/api/users", Role::Admin)]),
    command("user", Role::Admin, |s, a| s.cmd_user(a.body, a.user)).on_link(&[
        LinkDoor("POST", "/api/users", Role::Admin),
        LinkDoor("DELETE", "/api/users/{name}", Role::Admin),
    ]),
    command("password", Role::Admin, |s, a| {
        s.cmd_password(&a.text("password"))
    }),
    // (Which token is checked by role as it is made. On the link component's API: only for a
    // site user's own access token.)
    command("token", Role::Viewer, |s, a| {
        s.token_request(a.body, a.user, a.role.unwrap_or(Role::Viewer))
    })
    .on_link(&[LinkDoor("POST", "/api/token", Role::Viewer)]),
    // (Administrators', as the users are: who holds which program's key, for what. The
    // link's own key first, when there is one: every key, in one list.)
    no_command("api_keys").read_at("api_keys", Role::Admin, |s, _| {
        let list: Vec<Value> = s.link_key_entry().into_iter().chain(s.api_keys()).collect();
        Response::json(Value::Array(list).to_string())
    }),
    command("api_key", Role::Admin, |s, a| {
        s.api_key_new(a.body, a.user).map_err(not_done)
    }),
    command("api_key_revoke", Role::Admin, |s, a| {
        s.api_key_revoke(a.body).map_err(not_done)?;
        Ok(done())
    }),
    command("api_key_rename", Role::Admin, |s, a| {
        s.api_key_rename(a.body).map_err(not_done)?;
        Ok(done())
    }),
    command("mqtt", Role::Admin, |s, a| s.cmd_mqtt(a.body)),
    // (The one way to change the broker's logins, with the link or without; listed in the
    // status's `mqtt.users`, to administrators.)
    command("mqtt_user", Role::Admin, |s, a| s.cmd_mqtt_user(a.body)),
    command("metrics_token", Role::Admin, |s, a| {
        s.cmd_metrics_token(a.body)
    }),
];

/// The machines of the site: how they join it (the window, what waits, a join code for one
/// machine, shown this once, enrolment tokens for the link), the list, who is taken out
/// (the one revoke rule, §SM.4.5) or may ask again, a pairing relay, their tags.
pub(crate) const MACHINES: &[Op] = &[
    command("pairing", Role::Admin, |s, a| {
        s.cmd_pairing(&a.text("seconds"))
    }),
    command("close", Role::Admin, |s, _| {
        s.authority.close_pairing();
        Ok(done())
    }),
    command("approve", Role::Admin, |s, a| {
        s.change_approve(a.body).map_err(not_done)?;
        Ok(done())
    }),
    command("deny", Role::Admin, |s, a| {
        s.change_deny(a.body).map_err(not_done)?;
        Ok(done())
    }),
    command("join_code", Role::Admin, |s, a| {
        s.cmd_join_code(a.body, a.user)
    }),
    no_command("tokens").on_link(&[
        LinkDoor("POST", "/api/tokens", Role::Admin),
        LinkDoor("GET", "/api/tokens", Role::Admin),
        LinkDoor("DELETE", "/api/tokens/{id}", Role::Admin),
    ]),
    // (Which `approve` and `deny` do too, given a token's id.)
    no_command("token_admit").on_link(&[LinkDoor("POST", "/api/tokens/{id}/admit", Role::Admin)]),
    no_command("token_refuse").on_link(&[LinkDoor("POST", "/api/tokens/{id}/refuse", Role::Admin)]),
    no_command("waiting")
        .read_at("waiting", Role::Admin, |s, _| {
            let link = s.link_side.lock_ok().clone();
            match crate::waiting::list(&s.authority, link.as_deref()) {
                Ok(v) => {
                    Response::json(Value::Array(v).to_string()).with("Cache-Control", "no-store")
                }
                Err(e) => Response::json_coded("500 Internal Server Error", &e),
            }
        })
        .on_link(&[LinkDoor("GET", "/api/waiting", Role::Admin)]),
    // (Every machine, however it is connected, §SM.7: the status's `machines`.)
    no_command("machines")
        .read_at("machines", Role::Viewer, |s, _| {
            Response::json(s.machines_json().to_string()).with("Cache-Control", "no-store")
        })
        .on_link(&[LinkDoor("GET", "/api/machines", Role::Viewer)]),
    command("revoke", Role::Admin, |s, a| {
        crate::site_api::revoke(s, &a.text("fingerprint"), a.user)?;
        Ok(done())
    })
    .on_link(&[LinkDoor("POST", "/api/machines/{fp}/revoke", Role::Admin)]),
    command("clear", Role::Admin, |s, a| {
        s.authority
            .clear_denied(&a.text("fingerprint"))
            .map_err(|e| not_done(e.into()))?;
        s.lists_changed();
        Ok(done())
    }),
    no_command("revocations").on_link(&[LinkDoor("GET", "/api/revocations", Role::Viewer)]),
    no_command("revocations_apply").on_link(&[LinkDoor(
        "POST",
        "/api/revocations/apply",
        Role::Admin,
    )]),
    command("relay", Role::Admin, |s, a| {
        let on = crate::flag_in(a.body, "on").unwrap_or(false);
        s.authority
            .set_relay(&a.text("fingerprint"), on)
            // (Nothing else it could miss than the machine.)
            .map_err(|e| no_machine_or(true, e.into()))?;
        Ok(done())
    }),
    no_command("tags").on_link(&[LinkDoor("PUT", "/api/machines/{fp}/tags", Role::Admin)]),
];

/// One machine: a service of it restarted, itself shown on its screens, its logs now
/// (idn-node.md §N.16), its link tested and what the site needs of one (idn-link.md
/// §L.4.9), its settings, an application's command to it, its values, and what it reported.
pub(crate) const ONE_MACHINE: &[Op] = &[
    command("restart", Role::Admin, |s, a| {
        let c = MachineCommand::restart(&a.text("service"))
            .ok_or_else(|| ApiError::BadRequest("service: the service to restart".into()))?;
        s.cmd_machine(&a.text("fingerprint"), &c)
    })
    .on_link(&[LinkDoor("POST", "/api/machines/{fp}/restart", Role::Admin)]),
    command("identify", Role::Operator, |s, a| {
        let c = MachineCommand::identify(a.text("seconds").trim().parse::<u64>().ok());
        s.cmd_machine(&a.text("fingerprint"), &c)
    })
    .on_link(&[LinkDoor(
        "POST",
        "/api/machines/{fp}/identify",
        Role::Operator,
    )]),
    command("logs", Role::Operator, |s, a| {
        s.cmd_machine(&a.text("fingerprint"), &MachineCommand::Logs)
    })
    .on_link(&[LinkDoor("POST", "/api/machines/{fp}/logs", Role::Operator)]),
    command("link_test", Role::Operator, |s, a| {
        let fp = a.body["fingerprint"].as_str().unwrap_or("");
        s.link_for_command()?.link_test(fp, a.body)
    })
    .on_link(&[LinkDoor(
        "POST",
        "/api/machines/{fp}/link-test",
        Role::Operator,
    )]),
    command("link_need", Role::Admin, |s, a| {
        s.link_for_command()?.link_need(a.body)
    }),
    // (Its report on the trust connection, else asked over the link.)
    no_command("machine_settings").read_at("machine_settings", Role::Viewer, |s, r| {
        s.get_machine_settings(r.request)
    }),
    command("node", Role::Admin, |s, a| {
        s.change_node(a.body).map_err(|e| s.not_done_on(a, e))?;
        Ok(done())
    }),
    command("apply", Role::Admin, |s, a| {
        s.apply(a.body).map_err(not_done)
    })
    .needs_by(|body| match crate::users::routers_only(body) {
        // Switching routers (§N.29): `routers.route` alone, to machines.
        true => Role::Operator,
        false => Role::Admin,
    }),
    command("copy_settings", Role::Admin, |s, a| {
        s.copy_settings(a.body).map_err(not_done)
    }),
    command("apply_template", Role::Admin, |s, a| {
        s.apply_template(a.body).map_err(not_done)
    }),
    command("template", Role::Admin, |s, a| s.cmd_template(a.body)),
    no_command("command").on_link(&[LinkDoor(
        "POST",
        "/api/machines/{fp}/command",
        Role::Operator,
    )]),
    no_command("values").on_link(&[LinkDoor("GET", "/api/machines/{fp}/values", Role::Operator)]),
    no_command("chat").on_link(&[LinkDoor("POST", "/api/machines/{fp}/chat", Role::Operator)]),
    no_command("streams").on_link(&[LinkDoor(
        "GET",
        "/api/machines/{fp}/streams/{service}",
        Role::Operator,
    )]),
    no_command("reports").read_at("reports", Role::Viewer, |s, _| {
        Response::json(s.reports().to_string())
    }),
    no_command("report").read_at("report", Role::Viewer, |s, r| s.get_report_file(r.request)),
    no_command("logfile").read_at("logfile", Role::Viewer, |s, r| s.get_report_file(r.request)),
];

/// Releases and updates (§SM.9), all through the site's one update manager
/// (`crate::updates`): a release kept, whole (the link component's API) or in pieces, the
/// keys they are signed with, one sent to machines, a staged one stopped, a machine back to
/// its release before or kept at its own.
pub(crate) const UPDATES: &[Op] = &[
    command("update", Role::Admin, |s, a| s.cmd_update(a.body, a.user)).on_link(&[LinkDoor(
        "POST",
        "/api/updates",
        Role::Admin,
    )]),
    command("update/stop", Role::Admin, |s, _| match s.updates.stop() {
        true => Ok(done()),
        false => Err(ApiError::Conflict("no staged update is under way".into())),
    })
    .on_link(&[LinkDoor("POST", "/api/updates/stop", Role::Admin)]),
    no_command("updates").on_link(&[LinkDoor("GET", "/api/updates", Role::Viewer)]),
    command("rollback", Role::Admin, |s, a| {
        s.cmd_rollback(&a.text("fingerprint"), a.user)
    })
    .on_link(&[LinkDoor("POST", "/api/machines/{fp}/rollback", Role::Admin)]),
    no_command("pin").on_link(&[LinkDoor("POST", "/api/machines/{fp}/pin", Role::Admin)]),
    no_command("releases").on_link(&[
        LinkDoor("GET", "/api/releases", Role::Viewer),
        // (A file of tens of MB, streamed to disk once the role is checked.)
        LinkDoor("PUT", "/api/releases", Role::Admin),
    ]),
    by_request("release/piece", Role::Admin),
    command("release/done", Role::Admin, |s, a| {
        s.cmd_release_done(a.user)
    }),
    command("release/delete", Role::Admin, |s, a| {
        let (product, version) = (a.text("product"), a.text("version"));
        crate::site_api::release_delete(&s.updates, &product, &version, a.user)?;
        Ok(done())
    })
    .on_link(&[LinkDoor(
        "DELETE",
        "/api/releases/{product}/{version}",
        Role::Admin,
    )]),
    // (The carrying applications' own.)
    no_command("release_keys").on_link(&[
        LinkDoor("GET", "/api/releases/keys", Role::Admin),
        LinkDoor("PUT", "/api/releases/keys", Role::Admin),
    ]),
];

/// Audio routes: the matrix with the network's devices, what a click on a cell of it means,
/// a machine's routes and a receiver's latency, the routing presets, the network's
/// Dante-compatible devices as each machine's idn-aoip read them and changes to them.
pub(crate) const ROUTING: &[Op] = &[
    no_command("matrix").read_at("matrix", Role::Viewer, |s, _| {
        fresh(crate::matrix::build(&s.named_reports(), &s.ds_sources()).to_string())
    }),
    // (The matrix's meters, §A.15: the levels of every machine with transmitters, asked of
    // each at once, 0.4 s at most, `{"tx": {name: [dB, …]}}`; a transmitter's name holds its
    // machine's.)
    no_command("levels").read_at("levels", Role::Viewer, |s, _| {
        fresh(crate::requests::site_levels(&s.authority, &s.dir))
    }),
    // (Each transmitter's receivers, §A.16: the matrix's `received_by`, by itself.)
    no_command("audio_receivers").read_at("audio_receivers", Role::Viewer, |s, _| {
        let m = crate::matrix::build(&s.named_reports(), &s.ds_sources());
        fresh(crate::matrix::receivers_of_outputs(&m).to_string())
    }),
    command("route", Role::Operator, |s, a| {
        s.change_route(a.body).map_err(|e| s.not_done_on(a, e))?;
        Ok(done())
    }),
    command("route_cell", Role::Operator, |s, a| s.route_cell(a)),
    command("receiver_latency", Role::Operator, |s, a| {
        s.change_receiver_latency(a.body)
            .map_err(|e| s.not_done_on(a, e))?;
        Ok(done())
    }),
    command("routing_preset", Role::Admin, |s, a| {
        s.cmd_routing_preset(a.body)
    })
    .needs_by(|body| match body["action"] == "delete" {
        true => Role::Admin,
        false => Role::Operator,
    }),
    no_command("network-devices").read_at("network-devices", Role::Viewer, |s, _| {
        fresh(netaudio::devices_json(&s.named_reports()).to_string())
    }),
    // (One device's settings as it says them now, its choices and the ops offered for it,
    // K.14: asked of a machine's Node.)
    no_command("network-devices/settings").read_at(
        "network-devices/settings",
        Role::Viewer,
        |s, r| s.get_network_device_settings(r.request),
    ),
    command("network-devices/do", Role::Operator, |s, a| {
        s.cmd_network_do(a.body)
    }),
    command("network-devices/pool", Role::Operator, |s, a| {
        s.cmd_network_pool(a.body)
    }),
];

/// The site itself: its status, options and settings, how it is reached, the module
/// settings pushed to machines (idn-node.md §N.44), the audit, the events, its health.
pub(crate) const SITE: &[Op] = &[
    // (Who is signed in is in it, so a page offers what they may do. Also the shared
    // front's `GET /api/v1/state`, with `?after=VERSION`.)
    no_command("status").read_at("status", Role::Viewer, |s, r| {
        fresh(s.status_for(r.user, r.role).to_string())
    }),
    no_command("status_schema").read_at("status_schema", Role::Viewer, |_, _| {
        Response::json(crate::status::status_schema().to_string())
    }),
    // (A machine's settings form, §SM.5.1: the groups and keys.)
    no_command("settings_schema").read_at("settings_schema", Role::Viewer, |_, _| {
        Response::json(crate::settings::schema().to_string())
    }),
    command("option", Role::Admin, |s, a| {
        s.cmd_option(a, Some(&a.text("value")))
    }),
    command("unset", Role::Admin, |s, a| s.cmd_option(a, None)),
    no_command("site").on_link(&[
        LinkDoor("GET", "/api/site", Role::Viewer),
        LinkDoor("PUT", "/api/site", Role::Admin),
    ]),
    no_command("remote_access").on_link(&[
        LinkDoor("GET", "/api/remote-access", Role::Admin),
        LinkDoor("PUT", "/api/remote-access", Role::Admin),
    ]),
    no_command("reach").on_link(&[LinkDoor("GET", "/api/reach", Role::Viewer)]),
    // (A phone's token for Voice opens it too.)
    no_command("voice").on_link(&[LinkDoor("GET", "/api/voice", Role::Viewer)]),
    no_command("modules").on_link(&[
        LinkDoor("GET", "/api/modules", Role::Admin),
        LinkDoor("PUT", "/api/modules/{scope}/{name}", Role::Admin),
        LinkDoor("DELETE", "/api/modules/{scope}/{name}", Role::Admin),
    ]),
    // (`?after=&n=` on both, §SM.3.3.)
    no_command("audit")
        .read_at("audit", Role::Viewer, |s, r| s.get_audit(r.request))
        .on_link(&[LinkDoor("GET", "/api/audit", Role::Viewer)]),
    // (Typed events, §N.41. A payload only to an operator, on both.)
    no_command("events")
        .read_at("events/recent", Role::Viewer, |s, r| {
            s.get_recent_events(r.request, r.role)
        })
        .on_link(&[LinkDoor("GET", "/api/events", Role::Viewer)]),
    no_command("health").on_link(&[LinkDoor("GET", "/api/health", Role::Viewer)]),
];

/// Messages, files and remote support, the link component's alone: the
/// inbox and requests, dead letters, commands held for a machine, what waits to go down to
/// one, large files (idn-link.md §L.9.2), screen sessions (§SM.10), app data on Voice's
/// connection (an application's endpoint's, sidecar §SC.3.4).
pub(crate) const MESSAGES: &[Op] = &[
    no_command("inbox").on_link(&[LinkDoor("GET", "/api/inbox", Role::Operator)]),
    no_command("inbox_done").on_link(&[LinkDoor("POST", "/api/inbox/{seq}/done", Role::Admin)]),
    no_command("inbox_reject").on_link(&[LinkDoor(
        "POST",
        "/api/inbox/{seq}/reject",
        Role::Operator,
    )]),
    no_command("request_answer").on_link(&[LinkDoor(
        "POST",
        "/api/requests/{id}/answer",
        Role::Operator,
    )]),
    no_command("dead_letters").on_link(&[
        LinkDoor("GET", "/api/dead-letters", Role::Viewer),
        LinkDoor("POST", "/api/dead-letters", Role::Operator),
    ]),
    no_command("dead_letter").on_link(&[LinkDoor("GET", "/api/dead-letters/{n}", Role::Viewer)]),
    no_command("dead_letter_retry").on_link(&[LinkDoor(
        "POST",
        "/api/dead-letters/{n}/retry",
        Role::Operator,
    )]),
    no_command("dead_letter_resolve").on_link(&[LinkDoor(
        "POST",
        "/api/dead-letters/{n}/resolve",
        Role::Operator,
    )]),
    no_command("commands").on_link(&[
        LinkDoor("GET", "/api/commands", Role::Viewer),
        LinkDoor("DELETE", "/api/commands/{id}", Role::Admin),
    ]),
    no_command("to_machine").on_link(&[
        LinkDoor("GET", "/api/machines/{fp}/to", Role::Operator),
        LinkDoor("POST", "/api/machines/{fp}/to", Role::Operator),
        LinkDoor("DELETE", "/api/machines/{fp}/to/{id}", Role::Admin),
    ]),
    no_command("files").on_link(&[LinkDoor("GET", "/api/files", Role::Operator)]),
    no_command("file").on_link(&[
        LinkDoor("GET", "/api/files/{id}", Role::Operator),
        LinkDoor("PUT", "/api/files/{id}", Role::Operator),
        LinkDoor("DELETE", "/api/files/{id}", Role::Operator),
    ]),
    no_command("file_offer").on_link(&[LinkDoor(
        "POST",
        "/api/machines/{fp}/files",
        Role::Operator,
    )]),
    no_command("screens").on_link(&[LinkDoor("GET", "/api/screens", Role::Viewer)]),
    // (To watch; to control, an operator.)
    no_command("screen").on_link(&[LinkDoor("POST", "/api/machines/{fp}/screen", Role::Viewer)]),
    no_command("monitors").on_link(&[LinkDoor("GET", "/api/machines/{fp}/monitors", Role::Viewer)]),
    // (One's own; another's, an operator.)
    no_command("screen_stop").on_link(&[LinkDoor(
        "POST",
        "/api/screen/{session}/stop",
        Role::Viewer,
    )]),
    // (The site's program speaking: an administrator's, as its API key is.)
    no_command("voice_sessions").on_link(&[LinkDoor("GET", "/api/voice/sessions", Role::Admin)]),
    no_command("voice_data").on_link(&[LinkDoor("POST", "/api/voice/data", Role::Admin)]),
    no_command("voice_push").on_link(&[LinkDoor("GET", "/api/voice/push/{push}", Role::Admin)]),
    no_command("voice_data_answer").on_link(&[LinkDoor(
        "POST",
        "/api/voice/data/{request}/answer",
        Role::Admin,
    )]),
];

/// A read's answer that is not kept by a browser.
fn fresh(json: String) -> Response {
    Response::json(json).with("Cache-Control", "no-store")
}

/// A command refused: 400 with its own code, whatever the refusal is (the statuses by door
/// are in docs/MEDIA-API.md).
fn not_done(e: SiteError) -> ApiError {
    ApiError::BadRequest(e.into())
}

/// A command about one machine refused: 404 when what it didn't find (`not_found`) is the
/// machine itself (`unknown`), as `revoke` answers; 400 otherwise.
fn no_machine_or(unknown: bool, e: SiteError) -> ApiError {
    match e.code == Code::NotFound && unknown {
        true => ApiError::NotFound(e.into()),
        false => not_done(e),
    }
}

impl State {
    /// Command `cmd` with its JSON `body` for `user` (with `role`): the answer, as
    /// over HTTP.
    pub(super) fn command(
        &self,
        cmd: &str,
        body: &serde_json::Value,
        user: &str,
        role: Option<users::Role>,
    ) -> Response {
        match self.run_command(cmd, &Ask { body, user, role }) {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => e.lan(),
        }
    }

    /// The command `cmd` of the table (`crate::ops`) as `ask` says: what it answers, or why
    /// not.
    fn run_command(&self, cmd: &str, ask: &Ask<'_>) -> Result<Value, ApiError> {
        let run = crate::ops::command_named(cmd).and_then(|c| c.run);
        let run =
            run.ok_or_else(|| ApiError::BadRequest(Why::new(Code::NotFound, "unknown request")))?;
        run(self, ask)
    }

    /// `release/done`: the release just uploaded kept.
    fn cmd_release_done(&self, user: &str) -> Result<Value, ApiError> {
        let m = self
            .updates
            .upload_done(user)
            .map_err(|e| not_done(e.into()))?;
        let s = |k: &str| m[k].as_str().unwrap_or("").to_owned();
        self.log(&format!(
            "panel: release {} {} kept",
            s("product"),
            s("version")
        ));
        Ok(json!({"ok": true, "product": m["product"], "version": m["version"]}))
    }

    /// `update`: an update sent to the machines named (`to`: a list of fingerprints, `all`,
    /// `machine:<fingerprint>` or `tag:<key>=<value>`), now or when asked, one machine first
    /// unless `staged` is false; `downgrade`: also to one with a newer version installed.
    /// Another field is refused.
    fn cmd_update(&self, v: &Value, user: &str) -> Result<Value, ApiError> {
        let to = only_fields(
            v,
            &["product", "version", "to", "when", "staged", "downgrade"],
        )
        .and_then(|()| crate::updates::To::from_json(&v["to"]))
        .map_err(not_done)?;
        let (_, job) = self
            .updates
            .send(
                v["product"].as_str().unwrap_or(""),
                v["version"].as_str().unwrap_or(""),
                &to,
                v["when"].as_str().unwrap_or("now"),
                v["staged"].as_bool().unwrap_or(true),
                v["downgrade"].as_bool().unwrap_or(false),
                user,
            )
            .map_err(not_done)?;
        self.log(&format!(
            "panel: update {} sent ({})",
            v["version"].as_str().unwrap_or(""),
            job["state"].as_str().unwrap_or("")
        ));
        Ok(job)
    }

    /// `rollback`: a machine asked to go back to its release before.
    fn cmd_rollback(&self, fp: &str, user: &str) -> Result<Value, ApiError> {
        crate::site_api::rollback(&self.updates, fp, user)?;
        self.log(&format!(
            "panel: rollback asked of {}",
            fp.get(..16).unwrap_or(fp)
        ));
        Ok(done())
    }

    /// `network-devices/do`: a change to a network device (roadmap R.32: a subscription set
    /// or cleared, a device or channel renamed, a setting), made by the Node of a machine
    /// that reads that device (or the one asked), answered with what was done: for a
    /// setting, the value the device reads back (K.14).
    fn cmd_network_do(&self, v: &Value) -> Result<Value, ApiError> {
        let did = netaudio::do_request(&self.authority, v).map_err(not_done)?;
        self.log(&format!("panel: network audio: {did}"));
        Ok(json!({"ok": true, "did": did}))
    }

    /// `network-devices/pool`: a route between a network device and IDN.
    fn cmd_network_pool(&self, v: &Value) -> Result<Value, ApiError> {
        let did = netaudio_pool::request(&self.authority, v).map_err(not_done)?;
        self.log(&format!("panel: network audio: {did}"));
        Ok(done())
    }

    /// `mqtt`: the site's MQTT broker on or off, and its address.
    fn cmd_mqtt(&self, v: &Value) -> Result<Value, ApiError> {
        let m = self.mqtt.as_ref().ok_or_else(no_broker)?;
        // Either left out: as it is now (only `listen` sent turned the broker off).
        let now = m.settings();
        let on = v["on"]
            .as_bool()
            .unwrap_or_else(|| now["on"].as_bool().unwrap_or(false));
        let listen = v["listen"]
            .as_str()
            .or_else(|| now["listen"].as_str())
            .unwrap_or("")
            .to_owned();
        m.set(on, &listen).map_err(|e| not_done(e.into()))?;
        self.log(&format!(
            "panel: site MQTT {}",
            if on { "on" } else { "off" }
        ));
        Ok(done())
    }

    /// `mqtt_user`: one of the broker's logins set or removed.
    fn cmd_mqtt_user(&self, v: &Value) -> Result<Value, ApiError> {
        let m = self.mqtt.as_ref().ok_or_else(no_broker)?;
        // As the broker matches logins: without spaces around it, never empty.
        let name = v["username"].as_str().unwrap_or("").trim();
        if name.is_empty() {
            return Err(ApiError::BadRequest("username: a name".into()));
        }
        if v["remove"].as_bool() == Some(true) {
            return match m.remove_user(name) {
                Ok(true) => Ok(done()),
                Ok(false) => Err(ApiError::NotFound("no such MQTT user".into())),
                Err(e) => Err(own_fault(e)),
            };
        }
        let Some(password) = v["password"].as_str() else {
            return Err(ApiError::BadRequest("password, or remove: true".into()));
        };
        match m.set_user(name, password) {
            Ok(()) => Ok(done()),
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Err(not_done(e.into())),
            Err(e) => Err(own_fault(e)),
        }
    }

    /// `metrics_token`: a new metrics token, or none.
    fn cmd_metrics_token(&self, v: &Value) -> Result<Value, ApiError> {
        let path = self.dir.join(METRICS_TOKEN);
        match v["action"].as_str().unwrap_or("") {
            "new" => {
                let token = idn_open_protocol::random::token_hex(24);
                let hash = idn_open_protocol::hash::sha256_hex(token.as_bytes());
                idn_common::fsutil::write_private(&path, hash.as_bytes()).map_err(own_fault)?;
                crate::files::changed(&self.dir);
                self.log("panel: a new metrics token");
                Ok(json!({"ok": true, "token": token}))
            }
            // (Said off only once it is: with its file still there the token goes on
            // opening the metrics.)
            "off" => match crate::files::end(&self.dir, METRICS_TOKEN) {
                Err(e) => {
                    self.log(&format!("panel: metrics not turned off: {e}"));
                    Err(ApiError::Internal(
                        format!("the metrics token can't be removed: {e}").into(),
                    ))
                }
                Ok(()) => {
                    self.log("panel: metrics off");
                    Ok(done())
                }
            },
            _ => Err(ApiError::BadRequest("action: new or off".into())),
        }
    }

    /// `routing_preset`: a routing preset saved, recalled or deleted.
    fn cmd_routing_preset(&self, v: &Value) -> Result<Value, ApiError> {
        let name = v["name"].as_str().unwrap_or("").trim();
        match v["action"].as_str().unwrap_or("") {
            "save" => {
                let n = self.save_preset(name).map_err(not_done)?;
                Ok(json!({"ok": true, "receivers": n}))
            }
            "recall" => self.recall_preset(name).map_err(not_done),
            "delete" => {
                self.delete_preset(name).map_err(not_done)?;
                Ok(done())
            }
            _ => Err(ApiError::BadRequest(
                "action: save, recall or delete".into(),
            )),
        }
    }

    /// `option` or `unset` (no `value`): a site option set or unset, by its scope.
    fn cmd_option(&self, a: &Ask<'_>, value: Option<&str>) -> Result<Value, ApiError> {
        let scope = match a.text("scope").as_str() {
            "" | "site" => OptionScope::Site,
            "device" => OptionScope::Device(a.text("target")),
            "output" => OptionScope::Output(a.text("target")),
            "input" => OptionScope::Input(a.text("target")),
            other => return Err(ApiError::BadRequest(format!("no scope {other:?}").into())),
        };
        let key = a.text("key");
        let done_so = match value {
            Some(v) => self.authority.set_option(&scope, &key, v).map(|_| ()),
            None => self.authority.unset_option(&scope, &key).map(|_| ()),
        };
        done_so.map_err(|e| not_done(e.into()))?;
        Ok(done())
    }

    /// `template`: a settings template saved or deleted.
    fn cmd_template(&self, v: &Value) -> Result<Value, ApiError> {
        let settings = (!v["delete"].as_bool().unwrap_or(false)).then(|| v["settings"].clone());
        self.save_template(v["name"].as_str().unwrap_or(""), settings)
            .map_err(not_done)?;
        Ok(done())
    }

    /// `pairing`: the site open to new machines for a while.
    fn cmd_pairing(&self, seconds: &str) -> Result<Value, ApiError> {
        let secs = seconds.parse::<u64>().unwrap_or(600).clamp(10, 3600);
        self.authority.open_pairing(Duration::from_secs(secs));
        self.log(&format!("panel: pairing window open for {secs} s"));
        Ok(done())
    }

    /// `join_code`: a join code issued, or a waiting one taken back.
    fn cmd_join_code(&self, v: &Value, user: &str) -> Result<Value, ApiError> {
        if let Some(id) = v["cancel"].as_u64() {
            self.authority
                .cancel_join_code(id)
                .map_err(|e| not_done(e.into()))?;
            return Ok(done());
        }
        let c = self.authority.issue_join_code(user).map_err(own_fault)?;
        self.log(&format!(
            "panel: join code {} issued by {user}, good for 10 minutes",
            c.id
        ));
        Ok(json!({"ok": true, "id": c.id, "code": c.code,
            "shown": idn_open_protocol::trust::show_code(&c.code),
            "expires": c.expires}))
    }

    /// What `ask` was refused with (`e`): 404 when the machine it names isn't known here.
    fn not_done_on(&self, ask: &Ask<'_>, e: SiteError) -> ApiError {
        no_machine_or(!self.ways().known(&ask.text("fingerprint")), e)
    }

    /// `c` run on machine `fp`, on the LAN or over the link: the site's one handler
    /// (`crate::machine_ops`). A failure is 400 here, but 404 for a machine not known.
    fn cmd_machine(&self, fp: &str, c: &MachineCommand) -> Result<Value, ApiError> {
        let ways = self.ways();
        let v = crate::machine_ops::run(&ways, fp, c)
            .map_err(|e| no_machine_or(!ways.known(fp), e.into()))?;
        if let Some(snap) = v["snapshot"].as_str() {
            self.log(&format!("panel: logs collected from {fp} ({snap})"));
        }
        Ok(done())
    }

    /// The link component's side of the machines, for a command only it can do.
    fn link_for_command(&self) -> Result<Arc<dyn crate::machine_ops::LinkSide>, ApiError> {
        let link = self.link_side.lock_ok().clone();
        link.ok_or_else(crate::machine_ops::no_link)
    }

    /// `user`: a user set or removed by `user`.
    fn cmd_user(&self, v: &Value, user: &str) -> Result<Value, ApiError> {
        let name = v["name"].as_str().unwrap_or("").trim().to_owned();
        match v["action"].as_str().unwrap_or("") {
            "set" => {
                let role = crate::site_api::role_of(v["role"].as_str())?;
                crate::site_api::user_set(self, &name, v["password"].as_str(), role)?;
            }
            "remove" => crate::site_api::user_remove(self, &name)?,
            _ => return Err(ApiError::BadRequest("action: set or remove".into())),
        }
        self.log(&format!("panel: user {name} changed by {user}"));
        Ok(done())
    }

    /// `password`: the site password set (one way: [`users::set_site_password`], the
    /// administrator's tokens withdrawn too); every session ends.
    fn cmd_password(&self, password: &str) -> Result<Value, ApiError> {
        users::set_site_password(
            &self.authority,
            &self.dir,
            self.settings.store(),
            password,
            self.log_name.as_deref(),
        )
        .map_err(|e| not_done(e.into()))?;
        self.sessions.end_all();
        self.log("panel: site password changed; everyone logs in again");
        Ok(done())
    }

    /// `POST /api/v1/route_cell`: what a click on the cell means ([`crate::matrix::cell_action`]),
    /// made through the command it maps to: `{"ok": true, "did": path, "body"}`, or `{"ok":
    /// true, "did": "nothing", "why"}` when it is so already.
    fn route_cell(&self, a: &Ask<'_>) -> Result<Value, ApiError> {
        let m = crate::matrix::build(&self.named_reports(), &self.ds_sources());
        match crate::matrix::cell_action(&m, a.body).map_err(not_done)? {
            crate::matrix::CellAction::Nothing(why) => {
                Ok(json!({"ok": true, "did": "nothing", "why": why}))
            }
            crate::matrix::CellAction::Post(path, body) => {
                let cmd = crate::requests::action_of(path);
                self.run_command(
                    cmd,
                    &Ask {
                        body: &body,
                        user: a.user,
                        role: a.role,
                    },
                )?;
                Ok(json!({"ok": true, "did": cmd, "body": body}))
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

/// The Site Manager's own failure: 500 with the error's code.
fn own_fault(e: io::Error) -> ApiError {
    ApiError::Internal(SiteError::from(e).into())
}

/// The site's MQTT broker doesn't run.
fn no_broker() -> ApiError {
    ApiError::Unavailable(Why::new(
        Code::Internal,
        "the MQTT broker couldn't open its store",
    ))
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
    "clock_leader",
    "audio_rate",
    "pin",
    "pin_off",
    "pin_site_only",
    "lan_password",
    "lan_off",
];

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
            "clock_leader",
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
