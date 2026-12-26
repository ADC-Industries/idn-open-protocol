//! Users, roles and the audit (N4, idn-site-manager.md §SM.3): the site password is the built-in
//! administrator (`admin`); further users each have a name, a password (an Argon2id hash)
//! and a role (idn-site-manager.md §SM.3.1, §SM.10.1). Every change
//! made on the panel is written to an append-only audit, with who made it and from where.

use idn_common::sync::LockOk as _;
use idn_web as web;
pub use idn_web::Role;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The users' file in the Site Manager's folder (`{"users": {name: {hash, role}}}`).
pub const USERS_FILE: &str = "users.json";
/// The audit's file when the link component doesn't run (a JSON object a line, oldest
/// first: `web::audit`, shared with the engines); with it, the store's `audit` table
/// (§SM.3.3, `link::server`).
pub const AUDIT_FILE: &str = idn_web::audit::FILE;
/// The built-in administrator: the site password.
pub const ADMIN: &str = "admin";

/// `v` with secret fields replaced and long strings cut, at any depth (the engines'
/// audits use the same).
pub use idn_web::audit::redact;

fn err(kind: io::ErrorKind, m: &str) -> io::Error {
    io::Error::new(kind, m.to_owned())
}

/// A hash of a random password no one knows, made as a user's is: a login under a name
/// that isn't a user's is checked against it, so it takes the time a user's does.
fn unknown_hash() -> Option<&'static str> {
    static HASH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HASH.get_or_init(|| web::hash_password(&idn_open_protocol::random::token_hex(16)).ok())
        .as_deref()
}

/// The site's users and audit, kept in `dir`.
/// The users file as last read: its change time, its size, and the users.
type UsersRead = (std::time::SystemTime, u64, serde_json::Map<String, Value>);

pub struct Users {
    dir: PathBuf,
    /// One writer at a time (the file is read, changed and written whole).
    lock: Mutex<()>,
    /// The users as last read, with the file's change time and size then: the file is read
    /// again only when it changed (every request checks a role).
    cache: Mutex<Option<UsersRead>>,
    /// The audit (`web::audit`: the same lines as the engines'); into the store while the
    /// link component runs (its sink).
    log: std::sync::Arc<idn_web::audit::Audit>,
    /// The name its log lines start with (the link server's `Config::log_name`), when it
    /// has one.
    log_name: Option<String>,
    /// The most audit lines one read gives (`IDN_AUDIT_PAGE`), as set when it started.
    audit_page: usize,
}

impl std::fmt::Debug for Users {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Users({})", self.dir.display())
    }
}

impl Users {
    /// The users and audit kept in the Site Manager's folder `dir`; its log lines start
    /// with `log_name` when there is one (the link server's `Config::log_name`).
    pub fn new(dir: &Path, log_name: Option<String>) -> Users {
        Users {
            dir: dir.to_owned(),
            lock: Mutex::new(()),
            cache: Mutex::new(None),
            log: idn_web::audit::Audit::new(Some(dir)),
            log_name,
            audit_page: crate::site_api::audit_page(),
        }
    }

    /// The most audit lines one read gives.
    pub(crate) fn audit_page(&self) -> usize {
        self.audit_page
    }

    /// The name its log lines start with ([`Users::new`]), when it has one.
    pub(crate) fn log_name(&self) -> Option<&str> {
        self.log_name.as_deref()
    }

    /// The users in the file (none when there is no file yet). A file that can't be read
    /// is an error, never read as "no users": a change then made would write only that
    /// user, every other one gone. One that reads but doesn't parse
    /// is set aside and said; one that can't be read at all (a passing failure: out of
    /// file handles, a disk error) is left where it is, the request failing.
    fn load(&self) -> io::Result<serde_json::Map<String, Value>> {
        let path = self.dir.join(USERS_FILE);
        // Taken before the file is read: a change made meanwhile gives a newer stamp, and
        // the next call reads the file again.
        let stamp = std::fs::metadata(&path)
            .ok()
            .and_then(|m| Some((m.modified().ok()?, m.len())));
        if let Some((t, n)) = stamp
            && let Some((kept_t, kept_n, kept)) = &*self.cache.lock_ok()
            && (*kept_t, *kept_n) == (t, n)
        {
            return Ok(kept.clone());
        }
        match idn_common::fsutil::load_saved_in_place(&path, |b| {
            serde_json::from_slice::<Value>(b)
                .ok()
                .and_then(|v| v.get("users").and_then(Value::as_object).cloned())
        }) {
            Ok(m) => {
                idn_common::log::file_trouble(&path, None);
                let m = m.unwrap_or_default();
                if let Some((t, n)) = stamp {
                    *self.cache.lock_ok() = Some((t, n, m.clone()));
                }
                Ok(m)
            }
            Err(why) => {
                // (Read for every request: said once.)
                if idn_common::log::file_trouble(&path, Some(&why)) {
                    crate::link::server::log_as(
                        self.log_name(),
                        &format!("site manager: users: {why}"),
                    );
                }
                Err(io::Error::other(format!("the users can't be read: {why}")))
            }
        }
    }

    fn save(&self, users: serde_json::Map<String, Value>) -> io::Result<()> {
        let text = json!({ "users": users }).to_string();
        *self.cache.lock_ok() = None;
        idn_common::fsutil::write_private(&self.dir.join(USERS_FILE), text.as_bytes())?;
        crate::files::changed(&self.dir);
        Ok(())
    }

    /// A user's role now; the built-in administrator is always one.
    pub fn role(&self, name: &str) -> Option<Role> {
        self.try_role(name).ok().flatten()
    }

    /// [`role`](Self::role), telling "no such user" (`Ok(None)`) from "the users can't be
    /// read" (the error): for a check where no user means something other than refusal.
    pub fn try_role(&self, name: &str) -> io::Result<Option<Role>> {
        if name == ADMIN {
            return Ok(Some(Role::Admin));
        }
        Ok(self
            .load()?
            .get(name)
            .and_then(|u| u.get("role"))
            .and_then(Value::as_str)
            .and_then(Role::parse))
    }

    /// A user's stored password hash (not the built-in administrator's: the site
    /// password's file), for IDN Voice's password stamp: its logins and sessions end when
    /// it changes.
    /// `Ok(None)`: no such user; `Err`: the users can't be read, so nobody can tell now.
    pub(crate) fn password_hash(&self, name: &str) -> io::Result<Option<String>> {
        Ok(self
            .load()?
            .get(name)
            .and_then(|u| u.get("hash"))
            .and_then(Value::as_str)
            .map(str::to_owned))
    }

    /// Checks a login (`name` empty or `admin`: the site password, whose hash is given).
    /// A name that isn't a user's is checked against [`unknown_hash`].
    /// Returns the session's user and role; `Ok(None)`: a wrong name or password. `Err`:
    /// the users can't be read, so the password wasn't checked (answered as "wrong" it
    /// counted towards the lock-out).
    pub fn verify(
        &self,
        name: &str,
        password: &str,
        site_hash: Option<&str>,
    ) -> io::Result<Option<(String, Role)>> {
        let name = name.trim();
        if name.is_empty() || name == ADMIN {
            return Ok(site_hash
                .filter(|h| web::verify_password(h, password))
                .map(|_| (ADMIN.to_owned(), Role::Admin)));
        }
        let users = self.load()?;
        let found = users
            .get(name)
            .and_then(|u| Some((u, u.get("hash")?.as_str()?)));
        let Some((u, hash)) = found else {
            // Checked all the same, against a hash of nothing: refused as slowly as a wrong
            // password, the time doesn't tell which names are users.
            let _ = unknown_hash().is_some_and(|h| web::verify_password(h, password));
            return Ok(None);
        };
        if !web::verify_password(hash, password) {
            return Ok(None);
        }
        Ok(u.get("role")
            .and_then(Value::as_str)
            .and_then(Role::parse)
            .map(|role| (name.to_owned(), role)))
    }

    /// [`verify`](Self::verify) as every sign-in is counted: a wrong name or password is
    /// [`Wrong`](web::LoginRefused::Wrong); users or a site password that can't be read
    /// now are [`Busy`](web::LoginRefused::Busy), not counted. `site` reads the site
    /// password's hash, asked for the built-in administrator only.
    pub(crate) fn check_login(
        &self,
        name: &str,
        password: &str,
        site: impl FnOnce() -> io::Result<Option<String>>,
    ) -> Result<(String, Role), web::LoginRefused> {
        let site = match name.trim() {
            "" | ADMIN => site().map_err(|e| {
                crate::link::server::log_as(
                    self.log_name(),
                    &format!("site manager: the site password can't be read: {e}"),
                );
                web::LoginRefused::Busy
            })?,
            _ => None,
        };
        match self.verify(name, password, site.as_deref()) {
            Ok(Some(who)) => Ok(who),
            Ok(None) => Err(web::LoginRefused::Wrong),
            // (Said by `load`.)
            Err(_) => Err(web::LoginRefused::Busy),
        }
    }

    /// Adds a user or changes one: a new password (8 characters or more; needed for a
    /// new user), a role, or both. No role: the user's own kept (a password reset doesn't
    /// demote), a new user a viewer.
    pub fn set(&self, name: &str, password: Option<&str>, role: Option<Role>) -> io::Result<()> {
        let name = name.trim();
        let _one = self.lock.lock_ok();
        let mut users = self.load()?;
        set_refused(&users, name, password)?;
        let hash = match password.filter(|p| !p.is_empty()) {
            Some(p) => web::hash_password(p)?,
            None => users
                .get(name)
                .and_then(|u| u.get("hash"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| err(io::ErrorKind::InvalidInput, "a new user needs a password"))?,
        };
        let role = role
            .or_else(|| {
                users
                    .get(name)
                    .and_then(|u| u.get("role"))
                    .and_then(Value::as_str)
                    .and_then(Role::parse)
            })
            .unwrap_or(Role::Viewer);
        users.insert(
            name.to_owned(),
            json!({ "hash": hash, "role": role.as_str() }),
        );
        self.save(users)
    }

    /// What [`set`](Self::set) would refuse, nothing changed: asked before anything is
    /// done for the change (a refused one withdraws no one's tokens).
    pub(crate) fn check_set(&self, name: &str, password: Option<&str>) -> io::Result<()> {
        set_refused(&self.load()?, name.trim(), password)
    }

    /// Removes a user; `false` if there was none.
    pub fn remove(&self, name: &str) -> io::Result<bool> {
        let _one = self.lock.lock_ok();
        let mut users = self.load()?;
        let gone = users.remove(name.trim()).is_some();
        if gone {
            self.save(users)?;
            // Its password's hash gone from any copy of the file set aside as damaged too.
            idn_common::fsutil::remove_set_asides(&self.dir.join(USERS_FILE));
        }
        Ok(gone)
    }

    /// The users (name, role), by name; the built-in administrator isn't listed.
    pub fn list(&self) -> Vec<(String, Role)> {
        self.try_list().unwrap_or_default()
    }

    /// [`list`](Self::list), or the error when the users can't be read (for a request that
    /// shows them: an error rather than an empty list).
    pub fn try_list(&self) -> io::Result<Vec<(String, Role)>> {
        Ok(self
            .load()?
            .into_iter()
            .filter_map(|(k, v)| Some((k, Role::parse(v.get("role")?.as_str()?)?)))
            .collect())
    }

    /// Writes an audit entry: when, who, from where, what (`action`), whether it was done
    /// (`error` if not), and its details with secrets left out.
    pub fn audit(&self, user: &str, peer: &str, action: &str, detail: &Value, error: Option<&str>) {
        self.log.write(user, peer, "", action, detail, error);
    }

    /// The audit itself (for the shared API front).
    pub(crate) fn audit_store(&self) -> &idn_web::audit::Audit {
        &self.log
    }

    /// The audit's file in the folder ([`AUDIT_FILE`]): where lines go that a sink didn't
    /// take.
    pub(crate) fn audit_file(&self) -> PathBuf {
        self.dir.join(AUDIT_FILE)
    }

    /// The newest `n` audit entries, newest first.
    pub fn audit_log(&self, n: usize) -> Vec<Value> {
        self.log.newest(n)
    }
}

/// Why [`Users::set`] refuses `name` (trimmed) with `password`, given the users as loaded;
/// `Ok`: it doesn't.
fn set_refused(
    users: &serde_json::Map<String, Value>,
    name: &str,
    password: Option<&str>,
) -> io::Result<()> {
    if name.is_empty() || name == ADMIN {
        return Err(err(
            io::ErrorKind::InvalidInput,
            "pick a name (not the built-in \"admin\")",
        ));
    }
    // `key:` names the API keys' subjects (§N.42): a user so named would share a
    // key's revocation and audit.
    if name.starts_with("key:") {
        return Err(err(
            io::ErrorKind::InvalidInput,
            "a name not starting with \"key:\" (the API keys' own)",
        ));
    }
    if name.chars().count() > 64 || name.chars().any(char::is_control) {
        return Err(err(
            io::ErrorKind::InvalidInput,
            "a name of up to 64 characters",
        ));
    }
    // A new user's name: letters, digits and `. _ - @` (no spaces or slashes: it goes
    // into the audit, tokens' subjects and URLs as it is). Users made before keep theirs.
    if users.get(name).is_none() && !name_ok(name) {
        return Err(err(
            io::ErrorKind::InvalidInput,
            "a name of letters, digits and . _ - @ only (no spaces or slashes)",
        ));
    }
    let has_hash = users
        .get(name)
        .and_then(|u| u.get("hash"))
        .and_then(Value::as_str)
        .is_some();
    match password.filter(|p| !p.is_empty()) {
        // The one minimum for a new password.
        Some(p) => web::PasswordGate::check_password_rules(p)
            .map_err(|e| err(io::ErrorKind::InvalidInput, &e)),
        None if !has_hash => Err(err(
            io::ErrorKind::InvalidInput,
            "a new user needs a password",
        )),
        None => Ok(()),
    }
}

/// A user name as a new user may have it: letters, digits and `. _ - @`.
pub(crate) fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
}

/// The least role that may run command `cmd` (`POST /api/v1/<cmd>`) with `body`
/// (idn-site-manager.md §SM.3.2): operators route, recall and save presets, switch routers and fetch logs;
/// everything else is the administrators' (`crate::ops`, each command's own row).
pub fn needs(cmd: &str, body: &Value) -> Role {
    // (A path, `/api/v1/route`, is taken too.)
    let cmd = cmd.strip_prefix("/api/v1/").unwrap_or(cmd);
    crate::ops::command_named(cmd).map_or(Role::Admin, |c| c.needs.role(body))
}

/// Every change the API takes (`POST /api/v1/<path>`), but the login.
pub const POST_PATHS: &[&str] = &[
    "logout",
    "pairing",
    "close",
    "approve",
    "deny",
    "revoke",
    "clear",
    "relay",
    "logs",
    "identify",
    "restart",
    "link_test",
    "link_need",
    "api_key",
    "api_key_revoke",
    "api_key_rename",
    "node",
    "apply",
    "apply_template",
    "copy_settings",
    "receiver_latency",
    "route",
    "route_cell",
    "network-devices/do",
    "network-devices/pool",
    "option",
    "unset",
    "password",
    "update",
    "update/stop",
    "release/piece",
    "release/done",
    "release/delete",
    "rollback",
    "backup",
    "backup_schedule",
    "backup_now",
    "cloud_backup",
    "cloud_backup_now",
    "cloud_backup_verify",
    "cloud_backup_restore",
    "storage.locations",
    "storage.location_add",
    "storage.location_change",
    "storage.location_remove",
    "storage.location_test",
    "storage.recovery_export",
    "storage.live",
    "storage.drive_start",
    "storage.drive_finish",
    "restore",
    "restore/sources",
    "restore/preview",
    "restore/take_place",
    "restore/first",
    "restore/adopt_machine",
    "mqtt",
    "mqtt_user",
    "metrics_token",
    "join_code",
    "routing_preset",
    "template",
    "token",
    "user",
];

/// What `role` may change: the paths (under `/api/v1/`) it may use whole, and those it may
/// use in part, with what (`{"routing_preset": "save and recall, not delete", "apply":
/// "routers.route only"}` for an operator).
pub fn capabilities(role: Role) -> (Vec<&'static str>, Value) {
    // The bodies a path's role depends on, and what the part is.
    let parts: &[(&str, Value, Value, &str)] = &[
        (
            "routing_preset",
            json!({"action": "save"}),
            json!({"action": "delete"}),
            "save and recall, not delete",
        ),
        (
            "apply",
            json!({"settings": {"routers.route": "x"}}),
            json!({"settings": {"audio.mic": "true"}}),
            "routers.route only",
        ),
    ];
    let mut all = Vec::new();
    let mut limited = serde_json::Map::new();
    for p in POST_PATHS {
        let path = format!("/api/v1/{p}");
        match parts.iter().find(|x| x.0 == *p) {
            Some((_, some, every, what)) => {
                if role >= needs(&path, every) {
                    all.push(*p);
                } else if role >= needs(&path, some) {
                    limited.insert((*p).into(), (*what).into());
                }
            }
            None if role >= needs(&path, &Value::Null) => all.push(*p),
            None => {}
        }
    }
    (all, Value::Object(limited))
}

/// Adds or changes a site user (§SM.3.1), the one way every path does it (the LAN API,
/// the link API, a host): the tokens issued until now under the name withdrawn first, on
/// every machine (§SM.3.5; a new user's too: tokens a host issued earlier under that name
/// would otherwise sign in as the new user), then the user saved. No password, or an empty
/// one, keeps theirs; no role keeps theirs (a new user: a viewer). A change the users
/// refuse: refused before, nothing withdrawn. The withdrawal not written: an error,
/// nothing changed. `Ok(true)`: the user existed (their sessions are the caller's to end).
pub(crate) fn set_user(
    a: &idn_authority::Authority,
    dir: &Path,
    users: &Users,
    name: &str,
    password: Option<&str>,
    role: Option<Role>,
) -> io::Result<bool> {
    let name = name.trim();
    if name.is_empty() || name == ADMIN {
        // (As the users' own check says it, before anyone's tokens are touched.)
        return users.set(name, password, role).map(|()| false);
    }
    // A change the users refuse (a short password, a `key:` name) refused before anyone's
    // tokens are touched.
    users.check_set(name, password)?;
    let existed = users.try_role(name)?.is_some();
    let withdrawn = if existed {
        crate::tokens::withdraw_on(a, dir, name)
    } else {
        crate::tokens::withdraw_for_new_user(a, dir, name)
    };
    withdrawn.map_err(|e| {
        io::Error::other(format!("{name}'s tokens not withdrawn ({e}): not changed"))
    })?;
    users.set(name, password, role)?;
    Ok(existed)
}

/// Removes a site user; `false` if there was none (or the built-in administrator, no
/// listed user). Their tokens are withdrawn first: when that can't be written, an error
/// and the user kept (else their tokens would go on as a host's name's, §SM.3.5).
pub(crate) fn remove_user(
    a: &idn_authority::Authority,
    dir: &Path,
    users: &Users,
    name: &str,
) -> io::Result<bool> {
    let name = name.trim();
    if name == ADMIN || users.try_role(name)?.is_none() {
        return Ok(false);
    }
    crate::tokens::withdraw_on(a, dir, name).map_err(|e| {
        io::Error::other(format!("{name}'s tokens not withdrawn ({e}): not removed"))
    })?;
    users.remove(name)
}

/// Sets the site password (the built-in administrator's, §SM.3.1), the one way every path
/// does it: saved, then the administrator's engine tokens withdrawn (§SM.3.5), then the
/// new hash remembered as seen in the site's store `store` ([`follow_site_password`]).
/// The same password as stored: nothing written, nothing withdrawn. The withdrawal not
/// written: an error (the password is changed; the old tokens still hold until the next
/// start withdraws them). A stored one that can't be read now: refused, nothing changed
/// ([`reset_site_password`] goes over it). Ending the sessions is the caller's. Its log line
/// after `log_name` when there is one.
pub(crate) fn set_site_password(
    a: &idn_authority::Authority,
    dir: &Path,
    store: &idn_store::Store,
    password: &str,
    log_name: Option<&str>,
) -> io::Result<()> {
    let stored = crate::read_site_password_hash(dir).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("the site password can't be read ({e}): not changed"),
        )
    })?;
    save_site_password(a, dir, store, password, stored, log_name)
}

/// The site password given by someone with access to the machine (`IDN_SITE_PASSWORD`, a
/// host's at its start): as [`set_site_password`], but a stored one that can't be read counts
/// as another one: written over, and the administrator's tokens withdrawn. (It was refused:
/// the fault it is there to repair kept it from working.)
pub(crate) fn reset_site_password(
    a: &idn_authority::Authority,
    dir: &Path,
    store: &idn_store::Store,
    password: &str,
    log_name: Option<&str>,
) -> io::Result<()> {
    let (stored, unread) = match crate::read_site_password_hash(dir) {
        Ok(h) => (h, None),
        Err(e) => (None, Some(e)),
    };
    save_site_password(a, dir, store, password, stored, log_name)?;
    if let Some(e) = unread {
        crate::link::server::log_as(
            log_name,
            &format!(
                "site manager: the stored site password couldn't be read ({e}): replaced by \
                 the one given at the start, the administrator's tokens withdrawn"
            ),
        );
    }
    Ok(())
}

/// [`set_site_password`] once the hash `stored` is known.
fn save_site_password(
    a: &idn_authority::Authority,
    dir: &Path,
    store: &idn_store::Store,
    password: &str,
    stored: Option<String>,
    log_name: Option<&str>,
) -> io::Result<()> {
    // The tokens end exactly when the password changed: IDN_SITE_PASSWORD given again at
    // each start isn't a change. (The hash is salted: the password is checked against the
    // stored one, not the files compared.)
    if stored.is_some_and(|h| web::verify_password(&h, password)) {
        return Ok(());
    }
    crate::set_password(dir, password)?;
    crate::tokens::withdraw_on(a, dir, ADMIN).map_err(|e| {
        io::Error::other(format!(
            "the site password is changed, but the administrator's tokens weren't withdrawn: {e}"
        ))
    })?;
    // (Remembered only once withdrawn: the next start doesn't withdraw them again.)
    remember_site_password(store, dir, log_name);
    Ok(())
}

/// Whether a site password is stored in `dir` and it isn't `password`: setting `password`
/// replaces another one. For the start's line when `IDN_SITE_PASSWORD` does so (a password reset with `admin-password` was gone at the next start, and
/// nothing said why).
pub fn replaces_another(dir: &Path, password: &str) -> bool {
    matches!(crate::read_site_password_hash(dir), Ok(Some(h)) if !web::verify_password(&h, password))
}

/// What the start says once `IDN_SITE_PASSWORD` was set as the site password: plainly
/// that it replaced the one stored, when it did (`replaced`, [`replaces_another`] asked
/// before it was set).
pub fn env_password_set_line(replaced: bool) -> &'static str {
    if replaced {
        "site password set from IDN_SITE_PASSWORD: it replaced the one stored (a password \
         set another way, such as with admin-password, lasts until the next start while \
         IDN_SITE_PASSWORD is set: change or unset the variable to keep it)"
    } else {
        "site password set"
    }
}

/// The row of the site's store ([`crate::site_state::SITE_STATE`]) with the site
/// password's hash as last seen ([`follow_site_password`]): a digest of the hash, never
/// the hash itself.
const PASSWORD_SEEN: &str = "site-password-seen";

/// The site password's hash as it is remembered: the hash's SHA-256 (hex); `none` when
/// no password is set.
fn password_stamp(hash: Option<&str>) -> String {
    hash.map_or_else(
        || "none".to_owned(),
        |h| idn_open_protocol::hash::sha256_hex(h.as_bytes()),
    )
}

/// The site password's hash in `dir` remembered in the site's store `store` as the one
/// last seen ([`follow_site_password`]). Not written: said in the log (the next start then
/// withdraws the administrator's tokens once more, nothing worse), after `log_name` when
/// there is one.
pub(crate) fn remember_site_password(store: &idn_store::Store, dir: &Path, log_name: Option<&str>) {
    let saved = crate::read_site_password_hash(dir)
        .and_then(|h| crate::site_state::save(store, PASSWORD_SEEN, &password_stamp(h.as_deref())));
    if let Err(e) = saved {
        crate::link::server::log_as(
            log_name,
            &format!("site manager: the site password's hash not remembered: {e}"),
        );
    }
}

/// At each start, before anything is served: the site password's hash in `dir` compared
/// with the one the site's store `store` last saw. Changed while the Site Manager was
/// stopped (the `admin-password` command, a file put in place): the built-in
/// administrator's tokens withdrawn (§SM.3.5), as after a change made the one way
/// ([`set_site_password`]), then the new one remembered. None remembered yet (the first
/// start with this check, or a backup from before it put back): remembered only.
/// `Ok(true)`: withdrawn. `Err`: nothing remembered, so the next start tries again (bug
/// run 2026-12: a reset from the command line left the old tokens working). Its log
/// lines after `log_name` when there is one.
pub(crate) fn follow_site_password(
    a: &idn_authority::Authority,
    dir: &Path,
    store: &idn_store::Store,
    log_name: Option<&str>,
) -> io::Result<bool> {
    // (A file that can't be read is not "no password": an error, tried again.)
    let hash = crate::read_site_password_hash(dir)?;
    let now = password_stamp(hash.as_deref());
    let seen: Option<String> = crate::site_state::load(store, dir, PASSWORD_SEEN, log_name)?;
    if seen.as_deref() == Some(now.as_str()) {
        return Ok(false);
    }
    let changed = seen.is_some();
    // (The choice is read, and so taken away, at a first start too: it must not wait for
    // a later change made another way.)
    let kept = crate::admin_tokens_kept(dir, hash.as_deref(), log_name);
    if changed && kept {
        // (Said too: a change that keeps the tokens otherwise leaves no line.)
        crate::link::server::log_as(
            log_name,
            "site manager: the site password was changed at the command line: the \
             administrator's tokens kept, as chosen there",
        );
    }
    let changed = changed && !kept;
    if changed {
        crate::tokens::withdraw_on(a, dir, ADMIN).map_err(|e| {
            io::Error::other(format!("the administrator's tokens not withdrawn: {e}"))
        })?;
    }
    crate::site_state::save(store, PASSWORD_SEEN, &now)?;
    Ok(changed)
}

/// An apply (idn-site-manager.md §SM.5.1) that only switches routers.
pub(crate) fn routers_only(body: &Value) -> bool {
    body["settings"]
        .as_object()
        .is_some_and(|s| !s.is_empty() && s.keys().all(|k| k == "routers.route"))
}

#[cfg(test)]
mod tests;
