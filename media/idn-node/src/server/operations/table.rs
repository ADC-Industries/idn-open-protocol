//! The one list of the Node's operations: each with its name, the doors that answer it and
//! who may ask at each. The panel's commands and their rules, the local API's routes and
//! the programs' requests are all read from here, so what isn't listed isn't answered.
//!
//! Its order is the order of the commands in the panel's schema.

use super::LocalAccess::{ApiToken, OwnToken};
use super::PanelAccess::{Full, Session, Unlocked, Without};
use super::ProgramAccess::{AdminWhileApproving, Approved, ApprovedLinking, ApprovedPanel, Open};
use super::*;
use crate::link::{files_api as files, local_api as api};
use axum::extract::DefaultBodyLimit;
use axum::routing::on;
use idn_link::wire::MAX_PAYLOAD;

const GET: MethodFilter = MethodFilter::GET;
const POST: MethodFilter = MethodFilter::POST;
const PUT: MethodFilter = MethodFilter::PUT;
const DELETE: MethodFilter = MethodFilter::DELETE;

/// An operation no door answers: what each entry starts from.
const NONE: Operation = Operation {
    name: "",
    panel: &[],
    local: &[],
    program: &[],
};

#[rustfmt::skip]
pub(crate) const OPERATIONS: &[Operation] = &[
    // The status, the settings and the machine's routes.
    Operation {
        name: "status",
        panel: &[call("GET", "/api/v1/status", Session), call("GET", "/api/v1/state", Session)],
        local: &[local(GET, "/status", ApiToken, |m| on(m, api::status))],
        program: &[program("status", Open, NodeCore::req_status)],
    },
    // (The settings as JSON files, a backup and its restore, the secrets by name:
    // idn-node.md §N.45.)
    Operation {
        name: "settings",
        panel: &[command("settings", Session)],
        local: &[
            local(GET, "/settings", ApiToken, |m| on(m, api::settings_get)),
            local(PUT, "/settings/node", ApiToken, |m| on(m, api::settings_node)),
        ],
        program: &[program("set", Approved, NodeCore::req_set)],
    },
    Operation {
        name: "route",
        panel: &[command("route", Session)],
        program: &[program("route", Approved, asked::<SetRoutes>)],
        ..NONE
    },
    // (Another program's receivers slowed by up to half a second.)
    Operation {
        name: "receiver_latency",
        panel: &[command("receiver_latency", Session)],
        program: &[program("receiver_latency", Approved, asked::<ReceiverLatency>)],
        ..NONE
    },
    // (Every program's levels, and their metering kept on by asking: `levels` gives a
    // program's own, `get_levels` reads them.)
    Operation {
        name: "levels",
        panel: &[call("GET", "/api/v1/levels", Session)],
        program: &[
            program("levels", Open, NodeCore::req_levels),
            program("get_levels", Approved, NodeCore::req_get_levels),
        ],
        ..NONE
    },
    // The computer itself, from the panel.
    Operation { name: "service", panel: &[command("service", Session)], ..NONE },
    Operation { name: "vscreens", panel: &[command("vscreens", Unlocked)], ..NONE },
    Operation { name: "drivers_install", panel: &[command("drivers/install", Unlocked)], ..NONE },
    Operation {
        name: "update_check",
        panel: &[command("update/check", Session)],
        program: &[program("update_check", Open, asked::<CheckUpdates>)],
        ..NONE
    },
    // The programs with sound open: the panel asks for them, the session's helper gives
    // the list.
    Operation {
        name: "audio_apps",
        panel: &[command("apps/find", Session)],
        program: &[program("audio_apps", Approved, NodeCore::req_audio_apps)],
        ..NONE
    },
    Operation { name: "aes67_find", panel: &[command("aes67/find", Session)], ..NONE },
    Operation { name: "sites_search", panel: &[command("sites/search", Session)], ..NONE },
    Operation {
        name: "retry",
        panel: &[command("retry", Session)],
        program: &[program("retry", Open, asked::<Retry>)],
        ..NONE
    },

    // Linked computers (§N.32; links.rs). (The links' codes, incoming ones too; a
    // one-time link kept from lapsing.)
    Operation {
        name: "pair_find",
        panel: &[command("pairs/find", Session)],
        program: &[program("pair_find", Open, asked::<FindPairs>)],
        ..NONE
    },
    Operation {
        name: "pair_request",
        panel: &[command("pairs/request", Session)],
        program: &[program("pair_request", ApprovedLinking, asked::<AskPair>)],
        ..NONE
    },
    Operation {
        name: "pair_confirm",
        panel: &[command("pairs/confirm", Session)],
        program: &[program("pair_confirm", ApprovedLinking, asked::<ConfirmPair>)],
        ..NONE
    },
    Operation {
        name: "pair_answer",
        panel: &[command("pairs/answer", Session)],
        program: &[program("pair_answer", ApprovedLinking, asked::<AnswerPair>)],
        ..NONE
    },
    Operation { name: "pairs", program: &[program("pairs", ApprovedLinking, NodeCore::req_pairs)], ..NONE },
    Operation { name: "pair_use", program: &[program("pair_use", ApprovedLinking, NodeCore::req_pair_use)], ..NONE },

    // Joining and leaving sites (§N.11, §N.42), and the remembered ones (§N.43).
    Operation { name: "site_create", panel: &[command("site/create", Full)], ..NONE },
    Operation {
        name: "site_join",
        panel: &[command("site/join", Full)],
        local: &[local(POST, "/join", ApiToken, |m| on(m, api::join))],
        program: &[program("site_join", ApprovedLinking, asked::<Join>)],
    },
    Operation {
        name: "site_leave",
        panel: &[command("site/leave", Full)],
        local: &[local(POST, "/leave", ApiToken, |m| on(m, api::leave))],
        program: &[program("site_leave", AdminWhileApproving, asked::<LeaveSite>)],
    },
    Operation {
        name: "site_switch",
        panel: &[command("site/switch", Full)],
        program: &[program("site_switch", AdminWhileApproving, asked::<SwitchSite>)],
        ..NONE
    },
    Operation {
        name: "site_forget",
        panel: &[command("site/forget", Full)],
        program: &[program("site_forget", AdminWhileApproving, asked::<ForgetSite>)],
        ..NONE
    },
    // (As joining for a program: "the codes match" is the join's last step. Open to a
    // session a program opened, by design.)
    Operation {
        name: "site_confirm",
        panel: &[command("site/confirm", Session)],
        program: &[program("site_confirm", ApprovedLinking, asked::<ConfirmSite>)],
        ..NONE
    },
    Operation {
        name: "pair_remove",
        panel: &[command("pairs/remove", Session)],
        program: &[program("pair_remove", ApprovedLinking, asked::<RemovePair>)],
        ..NONE
    },
    // (The sites this machine is in, their addresses.)
    Operation { name: "sites", program: &[program("sites", Approved, NodeCore::req_sites)], ..NONE },
    Operation { name: "site_hold", program: &[program("site_hold", Approved, NodeCore::req_site_hold)], ..NONE },

    // Logs, reports and events (log_files.rs, crash_reports.rs). (A pending program could
    // have the Node read any file and pass it on; reports written and passed on to the
    // site, the real ones pushed out; every program's and the Node's events, the site's
    // problems.)
    Operation {
        name: "logs",
        panel: &[call("GET", "/api/v1/logs", Session)],
        program: &[
            program("log", Approved, NodeCore::req_log),
            program("log_file", Approved, NodeCore::req_log_file),
        ],
        ..NONE
    },
    Operation { name: "alert", program: &[program("alert", Open, NodeCore::req_alert)], ..NONE },
    // (What is wrong now on the machine, in one list; each program gives its own.)
    Operation {
        name: "faults",
        panel: &[call("GET", "/api/v1/faults", Session)],
        program: &[program("faults", Open, NodeCore::req_faults)],
        ..NONE
    },
    Operation { name: "crash", program: &[program("crash", Approved, NodeCore::req_crash)], ..NONE },
    Operation {
        name: "events",
        panel: &[call("GET", "/api/v1/events", Session)],
        program: &[program("notices", Approved, NodeCore::req_notices)],
        ..NONE
    },

    // The panel's sessions (on this machine by a one-time token, on the network by the LAN
    // password), its audit and its schemas.
    Operation { name: "session", panel: &[call("GET", "/api/v1/session", Without)], ..NONE },
    Operation { name: "login", panel: &[call("POST", "/api/v1/login", Without)], ..NONE },
    Operation { name: "logout", panel: &[call("POST", "/api/v1/logout", Without)], ..NONE },
    Operation { name: "audit", panel: &[call("GET", "/api/v1/audit", Session)], ..NONE },
    Operation { name: "schema", panel: &[call("GET", "/api/v1/schema", Session)], ..NONE },
    Operation { name: "state_schema", panel: &[call("GET", "/api/v1/state_schema", Session)], ..NONE },

    // The application's messages, values and requests to the Site Manager, and its commands.
    Operation { name: "messages", local: &[local(POST, "/messages", ApiToken, |m| on(m, api::message))], ..NONE },
    Operation { name: "values", local: &[local(POST, "/values", ApiToken, |m| on(m, api::values))], ..NONE },
    Operation { name: "requests", local: &[local(POST, "/requests", ApiToken, |m| on(m, api::request))], ..NONE },
    Operation {
        name: "commands",
        local: &[
            local(GET, "/commands", ApiToken, |m| on(m, api::next_command)),
            local(POST, "/commands/{id}", ApiToken, |m| on(m, api::answer)),
        ],
        ..NONE
    },
    // Files (idn-link.md §L.9.2): the body streamed to disk, up to `[files] max_gb`; the
    // files the Site Manager sent, listed, read (with ranges) and deleted.
    Operation {
        name: "files",
        local: &[
            local(POST, "/files", ApiToken, |m| on(m, files::api_post).layer(DefaultBodyLimit::disable())),
            local(GET, "/files", ApiToken, |m| on(m, files::api_list)),
            local(GET, "/files/{id}", ApiToken, |m| on(m, files::api_get)),
            local(DELETE, "/files/{id}", ApiToken, |m| on(m, files::api_delete)),
        ],
        ..NONE
    },
    // For a session helper (idn-site-manager.md §SM.10.5): the chat waiting for the
    // operator, and the screen sessions now running.
    Operation { name: "remote_chat", local: &[local(GET, "/remote/chat", ApiToken, |m| on(m, api::remote_chat))], ..NONE },
    Operation { name: "remote_sessions", local: &[local(GET, "/remote/sessions", ApiToken, |m| on(m, api::remote_sessions))], ..NONE },
    // A live stream to a site service (idn-link.md §L.9.3), as a WebSocket.
    Operation { name: "streams", local: &[local(GET, "/streams/{service}", ApiToken, |m| on(m, api::stream_ws))], ..NONE },
    Operation {
        name: "settings_files",
        local: &[
            local(PUT, "/settings/files/{name}", ApiToken, |m| on(m, api::settings_put)),
            local(DELETE, "/settings/files/{name}", ApiToken, |m| on(m, api::settings_delete)),
            local(PUT, "/settings/files/{name}/enabled", ApiToken, |m| on(m, api::settings_enabled)),
        ],
        ..NONE
    },
    Operation {
        name: "settings_backup",
        local: &[
            local(GET, "/settings/backup", ApiToken, |m| on(m, api::settings_backup)),
            local(POST, "/settings/restore", ApiToken, |m| on(m, api::settings_restore)),
        ],
        ..NONE
    },
    Operation {
        name: "secrets",
        local: &[
            local(PUT, "/secrets/{name}", ApiToken, |m| on(m, api::secret_put)),
            local(DELETE, "/secrets/{name}", ApiToken, |m| on(m, api::secret_delete)),
        ],
        ..NONE
    },
    // The storage locations (crate::storage).
    Operation {
        name: "storage_locations",
        local: &[
            local(GET, "/storage/locations", ApiToken, |m| on(m, api::storage_list)),
            local(POST, "/storage/locations", ApiToken, |m| on(m, api::storage_add)),
            local(PUT, "/storage/locations/{id}", ApiToken, |m| on(m, api::storage_change)),
            local(DELETE, "/storage/locations/{id}", ApiToken, |m| on(m, api::storage_remove)),
            local(POST, "/storage/locations/{id}/test", ApiToken, |m| on(m, api::storage_test)),
        ],
        ..NONE
    },
    Operation { name: "storage_recovery_export", local: &[local(POST, "/storage/recovery_export", ApiToken, |m| on(m, api::storage_recovery))], ..NONE },
    Operation { name: "storage_live", local: &[local(POST, "/storage/live", ApiToken, |m| on(m, api::storage_live))], ..NONE },
    // The application carrying IDN here (idn-node.md §N.12.4), read only: its command runs
    // as the Node's account, so it is registered by root / an administrator with `idn-node
    // update carrier` (the file), never through this API.
    Operation { name: "update_carrier", local: &[local(GET, "/update/carrier", ApiToken, |m| on(m, api::carrier_get))], ..NONE },
    // A webhook's own token, and the desktop worker's (its channel, idn-node.md §N.48.2: it
    // captures and injects on the interactive desktop, and the Node relays): each checks
    // its own.
    Operation {
        name: "webhooks",
        local: &[local(POST, "/webhooks/{name}", OwnToken, |m| on(m, api::webhook).layer(DefaultBodyLimit::max(MAX_PAYLOAD)))],
        ..NONE
    },
    Operation { name: "remote_worker", local: &[local(GET, "/remote/worker", OwnToken, |m| on(m, api::remote_worker))], ..NONE },

    // The media folder, the files to and from other machines, and the site's machines a
    // file can go to (§N.25).
    Operation { name: "media", program: &[program("media", Open, NodeCore::req_media)], ..NONE },
    Operation { name: "media_send", program: &[program("media_send", Approved, NodeCore::req_media_send)], ..NONE },
    // The media folder's index changed by a program here (IDN Data: titles, moves,
    // deletes into the trash, uploads; §N.26).
    Operation { name: "library", program: &[program("library", Approved, NodeCore::req_library)], ..NONE },
    // A program's own folders for the machine's cloud backup (idn-site-manager.md
    // §SM.8.2). (Copied with the Node's rights, to where the site's backup goes.)
    Operation { name: "folders", program: &[program("folders", Approved, NodeCore::req_folders)], ..NONE },
    // What a backup's destination holds, and a restore from it onto this machine, with no
    // site needed (idn-site-manager.md §SM.8.2). (Into folders the Node may write.)
    Operation { name: "restore", program: &[program("restore", Approved, NodeCore::req_restore)], ..NONE },
    // The offline desk on a recording, here or on a machine of the site (§N.49).
    Operation { name: "offline_desk", program: &[program("offline_desk", Approved, NodeCore::req_offline_desk)], ..NONE },
    // The machine, its identity and its site.
    Operation { name: "identity", program: &[program("identity", Open, NodeCore::req_identity)], ..NONE },
    Operation { name: "clock", program: &[program("clock", Open, NodeCore::req_clock)], ..NONE },
    Operation { name: "sign", program: &[program("sign", Approved, NodeCore::req_sign)], ..NONE },
    Operation { name: "options", program: &[program("options", Open, NodeCore::req_options)], ..NONE },
    // The site's remote.unattended for this machine, either way it reaches it (§N.48.3):
    // the screen sharer's check before control without asking.
    Operation { name: "remote_unattended", program: &[program("remote_unattended", Open, NodeCore::req_remote_unattended)], ..NONE },
    // A direct link to a source on another machine of the site (idn-link.md §L.4.6): the
    // site link's remote end, for full quality when a hole can be punched.
    Operation { name: "direct_path", program: &[program("direct_path", Approved, NodeCore::req_direct_path)], ..NONE },
    Operation { name: "site_transmitters", program: &[program("site_transmitters", Open, NodeCore::req_site_transmitters)], ..NONE },
    Operation { name: "directory", program: &[program("directory", Approved, NodeCore::req_directory)], ..NONE },
    Operation { name: "endpoint", program: &[program("endpoint", Approved, NodeCore::req_endpoint)], ..NONE },
    Operation { name: "sas", program: &[program("sas", Approved, NodeCore::req_sas)], ..NONE },
    // A program's registrations (§N.4.3), and its receivers' routes (routes_of.rs).
    Operation { name: "register", program: &[program("register", Open, NodeCore::req_register)], ..NONE },
    Operation { name: "unregister", program: &[program("unregister", Open, NodeCore::req_unregister)], ..NONE },
    Operation { name: "route_state", program: &[program("route_state", Open, NodeCore::req_route_state)], ..NONE },
    Operation { name: "routes", program: &[program("routes", Approved, NodeCore::req_routes)], ..NONE },
    Operation { name: "receiver_floor", program: &[program("receiver_floor", Approved, NodeCore::req_receiver_floor)], ..NONE },
    // Displays' sync groups: what a sending program's displays need, and each group's floor.
    Operation { name: "sync_needs", program: &[program("sync_needs", Open, NodeCore::req_sync_needs)], ..NONE },
    Operation { name: "sync_floors", program: &[program("sync_floors", Open, NodeCore::req_sync_floors)], ..NONE },
    // Relayed pairings (§N.42.3; pairing.rs). (A site key asked for, a pairing code read,
    // another's key taken, a key's use made up.)
    Operation { name: "key_request", program: &[program("key_request", Approved, NodeCore::req_key_request)], ..NONE },
    Operation { name: "pairing_code", program: &[program("pairing_code", Approved, NodeCore::req_pairing_code)], ..NONE },
    Operation { name: "key_answer", program: &[program("key_answer", Approved, NodeCore::req_key_answer)], ..NONE },
    Operation { name: "key_withdraw", program: &[program("key_withdraw", Approved, NodeCore::req_key_withdraw)], ..NONE },
    Operation { name: "key_used", program: &[program("key_used", Approved, NodeCore::req_key_used)], ..NONE },
    // The panels (pairing.rs). (A pending program could clear the simple-mode PIN, or try
    // PINs.)
    Operation { name: "panel_lock", program: &[program("panel_lock", Open, NodeCore::req_panel_lock)], ..NONE },
    Operation { name: "panel_unlock", program: &[program("panel_unlock", Approved, NodeCore::req_panel_unlock)], ..NONE },
    Operation { name: "panel_pin", program: &[program("panel_pin", Approved, NodeCore::req_panel_pin)], ..NONE },
    Operation { name: "panel_token", program: &[program("panel_token", ApprovedPanel, NodeCore::req_panel_token)], ..NONE },
    Operation { name: "data_panel", program: &[program("data_panel", Approved, NodeCore::req_data_panel)], ..NONE },
    // What the desktop session tells the Node (session_lists.rs).
    Operation { name: "displays", program: &[program("displays", Approved, NodeCore::req_displays)], ..NONE },
    Operation { name: "encoders", program: &[program("encoders", Approved, NodeCore::req_encoders)], ..NONE },
    Operation { name: "services_state", program: &[program("services_state", Approved, NodeCore::req_services_state)], ..NONE },
];
