//! The Site Manager's operations, one list: each has one name, and says on which doors it
//! is answered, what it needs there and what does it. The doors look it up here and only
//! turn a request into its [`Ask`] and its answer into theirs:
//!
//! - a **command**: `POST /api/v1/<name>`, `{"cmd": <name>}` on the push channel, and a host's
//!   [`SiteCommand`](crate::typed::SiteCommand) ([`State::command`](crate::State::command));
//! - a **read** of the LAN API: `GET /api/v1/<path>` ([`Read`]), for a signed-in user;
//! - the **link component's API**: a route under `/api` ([`LinkDoor`]), whose handlers
//!   (`link/http`) read their own request shapes.
//!
//! The rows are in commands.rs, by group. The link component reads its routes from a table of
//! their own ([`LINK_ROWS`]), made from the rows as this is compiled: an application that
//! carries the link component alone holds no command and no read.
//!
//! Not in the table, each with an access of its own: signing in, the site CA's certificate,
//! the schema, the metrics, a machine's package and where Voice is, on the LAN API
//! (requests.rs), the state and the push channel (`idn_web::engine`); the sockets of the link
//! component's API and a machine's display API passed on (`link/http`).

use crate::State;
use crate::site_api::ApiError;
use crate::users::Role;
use idn_web::{Request, Response};
use serde_json::Value;

/// One operation.
pub(crate) struct Op {
    /// Its one name: a command's as it is sent.
    pub name: &'static str,
    /// As a command, where it is one.
    pub command: Option<Command>,
    /// As a read of the LAN API, where it is one.
    pub read: Option<Read>,
    /// Its routes on the link component's API, one a method.
    pub links: &'static [LinkDoor],
}

/// An operation as a command.
pub(crate) struct Command {
    /// The least role that may run it.
    pub needs: Needs,
    /// What does it; `None`: it takes or answers a file, or is a session's own, so the
    /// request itself answers it (requests.rs), on `POST /api/v1/<name>` alone.
    pub run: Option<Run>,
}

/// An operation as a read of the LAN API.
pub(crate) struct Read {
    /// Its path under `/api/v1/`.
    pub path: &'static str,
    /// The least role that may read it.
    pub needs: Role,
    /// What answers it.
    pub run: fn(&State, &Reader<'_>) -> Response,
}

/// A read as asked: the request, the user signed in and their role.
pub(crate) struct Reader<'a> {
    pub request: &'a Request,
    pub user: &'a str,
    pub role: Option<Role>,
}

/// What does a command: its JSON answer, or why not.
pub(crate) type Run = fn(&State, &Ask<'_>) -> Result<Value, ApiError>;

/// The least role that may run a command.
#[derive(Clone, Copy)]
pub(crate) enum Needs {
    /// Always this one.
    Least(Role),
    /// As its body says.
    ByBody(fn(&Value) -> Role),
}

impl Needs {
    /// The least role for the body `body`.
    pub fn role(self, body: &Value) -> Role {
        match self {
            Needs::Least(r) => r,
            Needs::ByBody(f) => f(body),
        }
    }
}

/// A route of the link component's API: its method, its path, the least role its caller has.
pub(crate) struct LinkDoor(pub &'static str, pub &'static str, pub Role);

/// A command as asked, whichever door it came by.
pub(crate) struct Ask<'a> {
    /// Its JSON body (`null`: none).
    pub body: &'a Value,
    /// Who asks: a user of the site's, or the name a host gave.
    pub user: &'a str,
    /// Their role now.
    pub role: Option<Role>,
}

impl Ask<'_> {
    /// The body's text or number `k`, as text; none: empty.
    pub fn text(&self, k: &str) -> String {
        crate::text_in(self.body, k).unwrap_or_default()
    }
}

/// Every operation, by group, with what does it: code that goes through it (`all`,
/// `command_named`, `read_named`) links every command and every read, so the link component
/// (`crate::link`) never does.
const OPS: &[&[Op]] = &[
    crate::commands::STORAGE,
    crate::commands::BACKUPS,
    crate::commands::PEOPLE,
    crate::commands::MACHINES,
    crate::commands::ONE_MACHINE,
    crate::commands::UPDATES,
    crate::commands::ROUTING,
    crate::commands::SITE,
    crate::commands::MESSAGES,
];

/// How many operations are on the link component's API.
const LINKED: usize = {
    let (mut n, mut group) = (0, 0);
    while group < OPS.len() {
        let mut k = 0;
        while k < OPS[group].len() {
            if !OPS[group][k].links.is_empty() {
                n += 1;
            }
            k += 1;
        }
        group += 1;
    }
    n
};

/// The operations on the link component's API, each one's name and routes, copied out of
/// [`OPS`] at compile time: it refers to none of what does them (reading the routes from the
/// rows linked every command into an application that can run none of them).
static LINK_ROWS: [(&str, &[LinkDoor]); LINKED] = {
    let mut rows: [(&str, &[LinkDoor]); LINKED] = [("", &[]); LINKED];
    let (mut n, mut group) = (0, 0);
    while group < OPS.len() {
        let mut k = 0;
        while k < OPS[group].len() {
            let op = &OPS[group][k];
            if !op.links.is_empty() {
                rows[n] = (op.name, op.links);
                n += 1;
            }
            k += 1;
        }
        group += 1;
    }
    rows
};

/// The command `name`, done by `run` for `needs` and above.
pub(crate) const fn command(name: &'static str, needs: Role, run: Run) -> Op {
    Op {
        name,
        command: Some(Command {
            needs: Needs::Least(needs),
            run: Some(run),
        }),
        read: None,
        links: &[],
    }
}

/// The command `name` for `needs` and above, answered with its request (requests.rs).
pub(crate) const fn by_request(name: &'static str, needs: Role) -> Op {
    Op {
        name,
        command: Some(Command {
            needs: Needs::Least(needs),
            run: None,
        }),
        read: None,
        links: &[],
    }
}

/// The operation `name`, no command: its doors are given with [`Op::on_link`] and
/// [`Op::read_at`].
pub(crate) const fn no_command(name: &'static str) -> Op {
    Op {
        name,
        command: None,
        read: None,
        links: &[],
    }
}

impl Op {
    /// The command for the role its body says.
    pub(crate) const fn needs_by(mut self, needs: fn(&Value) -> Role) -> Op {
        if let Some(c) = &self.command {
            self.command = Some(Command {
                needs: Needs::ByBody(needs),
                run: c.run,
            });
        }
        self
    }

    /// The operation on the link component's API too.
    pub(crate) const fn on_link(mut self, links: &'static [LinkDoor]) -> Op {
        self.links = links;
        self
    }

    /// The operation read at `GET /api/v1/<path>` too, by `needs` and above.
    pub(crate) const fn read_at(
        mut self,
        path: &'static str,
        needs: Role,
        run: fn(&State, &Reader<'_>) -> Response,
    ) -> Op {
        self.read = Some(Read { path, needs, run });
        self
    }
}

fn all() -> impl Iterator<Item = &'static Op> {
    OPS.iter().copied().flatten()
}

/// The command `name`.
pub(crate) fn command_named(name: &str) -> Option<&'static Command> {
    all()
        .find(|o| o.name == name)
        .and_then(|o| o.command.as_ref())
}

/// The read at `GET <path>` of the LAN API.
pub(crate) fn read_named(path: &str) -> Option<&'static Read> {
    let path = path.strip_prefix("/api/v1/")?;
    all()
        .filter_map(|o| o.read.as_ref())
        .find(|r| r.path == path)
}

/// Every route of the link component's API, with its operation's name ([`LINK_ROWS`]).
pub(crate) fn link_doors() -> impl Iterator<Item = (&'static str, &'static LinkDoor)> {
    LINK_ROWS
        .iter()
        .flat_map(|(name, links)| links.iter().map(move |d| (*name, d)))
}

/// The least role for the operation `name` by `method` on the link component's API (one not
/// in the table: an administrator).
pub(crate) fn link_needs(method: &str, name: &str) -> Role {
    link_doors()
        .find(|(n, d)| *n == name && d.0 == method)
        .map_or(Role::Admin, |(_, d)| d.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The commands and who may run them.
    const COMMANDS: &[(&str, Role)] = &[
        ("storage.locations", Role::Viewer),
        ("storage.location_add", Role::Admin),
        ("storage.location_change", Role::Admin),
        ("storage.location_remove", Role::Admin),
        ("storage.location_test", Role::Admin),
        ("storage.recovery_export", Role::Admin),
        ("storage.live", Role::Operator),
        ("storage.drive_start", Role::Admin),
        ("storage.drive_finish", Role::Admin),
        ("backup", Role::Admin),
        ("restore", Role::Admin),
        ("backup_schedule", Role::Admin),
        ("backup_now", Role::Admin),
        ("cloud_backup", Role::Admin),
        ("cloud_backup_now", Role::Admin),
        ("cloud_backup_verify", Role::Admin),
        ("cloud_backup_restore", Role::Admin),
        ("restore/sources", Role::Admin),
        ("restore/preview", Role::Admin),
        ("restore/take_place", Role::Admin),
        ("restore/first", Role::Admin),
        ("restore/adopt_machine", Role::Admin),
        ("logout", Role::Viewer),
        ("token", Role::Viewer),
        ("user", Role::Admin),
        ("password", Role::Admin),
        ("api_key", Role::Admin),
        ("api_key_revoke", Role::Admin),
        ("api_key_rename", Role::Admin),
        ("mqtt", Role::Admin),
        ("mqtt_user", Role::Admin),
        ("metrics_token", Role::Admin),
        ("pairing", Role::Admin),
        ("close", Role::Admin),
        ("approve", Role::Admin),
        ("deny", Role::Admin),
        ("join_code", Role::Admin),
        ("revoke", Role::Admin),
        ("clear", Role::Admin),
        ("relay", Role::Admin),
        ("restart", Role::Admin),
        ("link_need", Role::Admin),
        ("node", Role::Admin),
        ("apply", Role::Admin),
        ("copy_settings", Role::Admin),
        ("apply_template", Role::Admin),
        ("template", Role::Admin),
        ("identify", Role::Operator),
        ("logs", Role::Operator),
        ("link_test", Role::Operator),
        ("update", Role::Admin),
        ("update/stop", Role::Admin),
        ("rollback", Role::Admin),
        ("release/piece", Role::Admin),
        ("release/done", Role::Admin),
        ("release/delete", Role::Admin),
        ("route", Role::Operator),
        ("route_cell", Role::Operator),
        ("receiver_latency", Role::Operator),
        ("routing_preset", Role::Operator),
        ("network-devices/do", Role::Operator),
        ("network-devices/pool", Role::Operator),
        ("option", Role::Admin),
        ("unset", Role::Admin),
    ];

    /// The LAN API's reads: the operation, the path under `/api/v1/`, the role.
    const READS: &[(&str, &str, Role)] = &[
        ("restore/sources", "restore/sources", Role::Admin),
        ("users", "users", Role::Admin),
        ("api_keys", "api_keys", Role::Admin),
        ("waiting", "waiting", Role::Admin),
        ("machines", "machines", Role::Viewer),
        ("machine_settings", "machine_settings", Role::Viewer),
        ("reports", "reports", Role::Viewer),
        ("report", "report", Role::Viewer),
        ("logfile", "logfile", Role::Viewer),
        ("matrix", "matrix", Role::Viewer),
        ("levels", "levels", Role::Viewer),
        ("audio_receivers", "audio_receivers", Role::Viewer),
        ("network-devices", "network-devices", Role::Viewer),
        (
            "network-devices/settings",
            "network-devices/settings",
            Role::Viewer,
        ),
        ("status", "status", Role::Viewer),
        ("status_schema", "status_schema", Role::Viewer),
        ("settings_schema", "settings_schema", Role::Viewer),
        ("audit", "audit", Role::Viewer),
        ("events", "events/recent", Role::Viewer),
    ];

    /// The routes of the link component's API: the operation, `METHOD /path`, the role.
    const LINK: &[(&str, &str, Role)] = &[
        ("storage.locations", "GET /api/storage", Role::Viewer),
        ("storage.location_add", "POST /api/storage", Role::Admin),
        (
            "storage.location_change",
            "PUT /api/storage/{id}",
            Role::Admin,
        ),
        (
            "storage.location_remove",
            "DELETE /api/storage/{id}",
            Role::Admin,
        ),
        (
            "storage.location_test",
            "POST /api/storage/{id}/test",
            Role::Admin,
        ),
        ("snapshot", "POST /api/snapshot", Role::Admin),
        ("users", "GET /api/users", Role::Admin),
        ("user", "POST /api/users", Role::Admin),
        ("user", "DELETE /api/users/{name}", Role::Admin),
        ("token", "POST /api/token", Role::Viewer),
        ("tokens", "POST /api/tokens", Role::Admin),
        ("tokens", "GET /api/tokens", Role::Admin),
        ("tokens", "DELETE /api/tokens/{id}", Role::Admin),
        ("token_admit", "POST /api/tokens/{id}/admit", Role::Admin),
        ("token_refuse", "POST /api/tokens/{id}/refuse", Role::Admin),
        ("waiting", "GET /api/waiting", Role::Admin),
        ("machines", "GET /api/machines", Role::Viewer),
        ("revoke", "POST /api/machines/{fp}/revoke", Role::Admin),
        ("revocations", "GET /api/revocations", Role::Viewer),
        (
            "revocations_apply",
            "POST /api/revocations/apply",
            Role::Admin,
        ),
        ("tags", "PUT /api/machines/{fp}/tags", Role::Admin),
        ("restart", "POST /api/machines/{fp}/restart", Role::Admin),
        (
            "identify",
            "POST /api/machines/{fp}/identify",
            Role::Operator,
        ),
        ("logs", "POST /api/machines/{fp}/logs", Role::Operator),
        (
            "link_test",
            "POST /api/machines/{fp}/link-test",
            Role::Operator,
        ),
        ("command", "POST /api/machines/{fp}/command", Role::Operator),
        ("values", "GET /api/machines/{fp}/values", Role::Operator),
        ("chat", "POST /api/machines/{fp}/chat", Role::Operator),
        (
            "streams",
            "GET /api/machines/{fp}/streams/{service}",
            Role::Operator,
        ),
        ("update", "POST /api/updates", Role::Admin),
        ("update/stop", "POST /api/updates/stop", Role::Admin),
        ("updates", "GET /api/updates", Role::Viewer),
        ("rollback", "POST /api/machines/{fp}/rollback", Role::Admin),
        ("pin", "POST /api/machines/{fp}/pin", Role::Admin),
        ("releases", "GET /api/releases", Role::Viewer),
        ("releases", "PUT /api/releases", Role::Admin),
        (
            "release/delete",
            "DELETE /api/releases/{product}/{version}",
            Role::Admin,
        ),
        ("release_keys", "GET /api/releases/keys", Role::Admin),
        ("release_keys", "PUT /api/releases/keys", Role::Admin),
        ("site", "GET /api/site", Role::Viewer),
        ("site", "PUT /api/site", Role::Admin),
        ("remote_access", "GET /api/remote-access", Role::Admin),
        ("remote_access", "PUT /api/remote-access", Role::Admin),
        ("reach", "GET /api/reach", Role::Viewer),
        ("voice", "GET /api/voice", Role::Viewer),
        ("modules", "GET /api/modules", Role::Admin),
        ("modules", "PUT /api/modules/{scope}/{name}", Role::Admin),
        ("modules", "DELETE /api/modules/{scope}/{name}", Role::Admin),
        ("audit", "GET /api/audit", Role::Viewer),
        ("events", "GET /api/events", Role::Viewer),
        ("health", "GET /api/health", Role::Viewer),
        ("inbox", "GET /api/inbox", Role::Operator),
        ("inbox_done", "POST /api/inbox/{seq}/done", Role::Admin),
        (
            "inbox_reject",
            "POST /api/inbox/{seq}/reject",
            Role::Operator,
        ),
        (
            "request_answer",
            "POST /api/requests/{id}/answer",
            Role::Operator,
        ),
        ("dead_letters", "GET /api/dead-letters", Role::Viewer),
        ("dead_letters", "POST /api/dead-letters", Role::Operator),
        ("dead_letter", "GET /api/dead-letters/{n}", Role::Viewer),
        (
            "dead_letter_retry",
            "POST /api/dead-letters/{n}/retry",
            Role::Operator,
        ),
        (
            "dead_letter_resolve",
            "POST /api/dead-letters/{n}/resolve",
            Role::Operator,
        ),
        ("commands", "GET /api/commands", Role::Viewer),
        ("commands", "DELETE /api/commands/{id}", Role::Admin),
        ("to_machine", "GET /api/machines/{fp}/to", Role::Operator),
        ("to_machine", "POST /api/machines/{fp}/to", Role::Operator),
        (
            "to_machine",
            "DELETE /api/machines/{fp}/to/{id}",
            Role::Admin,
        ),
        ("files", "GET /api/files", Role::Operator),
        ("file", "GET /api/files/{id}", Role::Operator),
        ("file", "PUT /api/files/{id}", Role::Operator),
        ("file", "DELETE /api/files/{id}", Role::Operator),
        (
            "file_offer",
            "POST /api/machines/{fp}/files",
            Role::Operator,
        ),
        ("screens", "GET /api/screens", Role::Viewer),
        ("screen", "POST /api/machines/{fp}/screen", Role::Viewer),
        ("monitors", "GET /api/machines/{fp}/monitors", Role::Viewer),
        (
            "screen_stop",
            "POST /api/screen/{session}/stop",
            Role::Viewer,
        ),
        ("voice_sessions", "GET /api/voice/sessions", Role::Admin),
        ("voice_data", "POST /api/voice/data", Role::Admin),
        ("voice_push", "GET /api/voice/push/{push}", Role::Admin),
        (
            "voice_data_answer",
            "POST /api/voice/data/{request}/answer",
            Role::Admin,
        ),
    ];

    /// Every operation is on each of its doors, for the role it has there, and on no other.
    #[test]
    fn every_operation_has_its_doors() {
        for (name, role) in COMMANDS {
            let c = command_named(name).unwrap_or_else(|| panic!("no command {name}"));
            assert!(c.needs.role(&Value::Null) == *role, "{name}");
        }
        for o in all().filter(|o| o.command.is_some()) {
            assert!(COMMANDS.iter().any(|(n, _)| *n == o.name), "{}", o.name);
        }
        for (name, path, role) in READS {
            let r = all()
                .find(|o| o.name == *name)
                .and_then(|o| o.read.as_ref());
            let r = r.unwrap_or_else(|| panic!("{name} is no read"));
            assert!(r.path == *path && r.needs == *role, "{name}");
        }
        assert_eq!(all().filter(|o| o.read.is_some()).count(), READS.len());
        for (name, route, role) in LINK {
            let d = link_doors().find(|(n, d)| n == name && format!("{} {}", d.0, d.1) == *route);
            let (_, d) = d.unwrap_or_else(|| panic!("{name} has no {route}"));
            assert!(d.2 == *role, "{name}: {route}");
        }
        assert_eq!(link_doors().count(), LINK.len());
    }

    /// The link component's own table has every row's routes, in the rows' order.
    #[test]
    fn the_link_components_table_is_the_rows() {
        let rows: Vec<_> = all()
            .flat_map(|o| o.links.iter().map(move |d| (o.name, d.0, d.1)))
            .collect();
        let doors: Vec<_> = link_doors().map(|(n, d)| (n, d.0, d.1)).collect();
        assert_eq!(doors, rows);
        let roles = all().flat_map(|o| o.links).map(|d| d.2);
        assert!(link_doors().map(|(_, d)| d.2).eq(roles));
        assert!(LINK_ROWS.iter().all(|(_, links)| !links.is_empty()));
    }

    /// The changes listed (`crate::users::POST_PATHS`, as the status gives them) are the
    /// table's commands.
    #[test]
    fn the_changes_listed_are_the_commands() {
        for p in crate::users::POST_PATHS {
            assert!(command_named(p).is_some(), "{p}");
        }
        let commands = all().filter(|o| o.command.is_some()).count();
        assert_eq!(commands, crate::users::POST_PATHS.len());
    }

    /// A name is one operation's.
    #[test]
    fn a_name_is_one_operations() {
        let mut names: Vec<&str> = all().map(|o| o.name).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count);
    }
}
