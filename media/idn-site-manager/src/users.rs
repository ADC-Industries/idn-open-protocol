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
}

impl std::fmt::Debug for Users {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Users({})", self.dir.display())
    }
}

impl Users {
    /// The users and audit kept in the Site Manager's folder `dir`.
    pub fn new(dir: &Path) -> Users {
        Users {
            dir: dir.to_owned(),
            lock: Mutex::new(()),
            cache: Mutex::new(None),
            log: idn_web::audit::Audit::new(Some(dir)),
        }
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
                let m = m.unwrap_or_default();
                if let Some((t, n)) = stamp {
                    *self.cache.lock_ok() = Some((t, n, m.clone()));
                }
                Ok(m)
            }
            Err(why) => {
                idn_open_protocol::log::log(&format!("site manager: users: {why}"));
                Err(io::Error::other(format!("the users can't be read: {why}")))
            }
        }
    }

    /// The users for a check that only reads: none when they can't be read (logged by
    /// [`load`](Self::load)), so the check refuses rather than allows.
    fn load_or_none(&self) -> serde_json::Map<String, Value> {
        self.load().unwrap_or_default()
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
    pub(crate) fn password_hash(&self, name: &str) -> Option<String> {
        Some(
            self.load_or_none()
                .get(name)?
                .get("hash")?
                .as_str()?
                .to_owned(),
        )
    }

    /// Checks a login (`name` empty or `admin`: the site password, whose hash is given).
    /// A name that isn't a user's is checked against [`unknown_hash`].
    /// Returns the session's user and role.
    pub fn verify(
        &self,
        name: &str,
        password: &str,
        site_hash: Option<&str>,
    ) -> Option<(String, Role)> {
        let name = name.trim();
        if name.is_empty() || name == ADMIN {
            return site_hash
                .filter(|h| web::verify_password(h, password))
                .map(|_| (ADMIN.to_owned(), Role::Admin));
        }
        let users = self.load_or_none();
        let found = users
            .get(name)
            .and_then(|u| Some((u, u.get("hash")?.as_str()?)));
        let Some((u, hash)) = found else {
            // Checked all the same, against a hash of nothing: refused as slowly as a wrong
            // password, the time doesn't tell which names are users.
            let _ = unknown_hash().is_some_and(|h| web::verify_password(h, password));
            return None;
        };
        if !web::verify_password(hash, password) {
            return None;
        }
        Some((name.to_owned(), Role::parse(u.get("role")?.as_str()?)?))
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
/// everything else is the administrators'.
pub fn needs(cmd: &str, body: &Value) -> Role {
    // (A path, `/api/v1/route`, is taken too.)
    match cmd.strip_prefix("/api/v1/").unwrap_or(cmd) {
        // A token for the engines (idn-site-manager.md §SM.3.5): what it may be is checked by role there.
        "logout" | "token" => Role::Viewer,
        "route"
        | "route_cell"
        | "receiver_latency"
        | "logs"
        | "identify"
        | "link_test"
        | "network-devices/do"
        | "network-devices/pool" => Role::Operator,
        "routing_preset" if body["action"] != "delete" => Role::Operator,
        // Switching routers (§N.29): `routers.route` alone, to machines.
        "apply" if routers_only(body) => Role::Operator,
        _ => Role::Admin,
    }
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
    "cloud_drive_start",
    "cloud_drive_finish",
    "restore",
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
/// start withdraws them). Ending the sessions is the caller's.
pub(crate) fn set_site_password(
    a: &idn_authority::Authority,
    dir: &Path,
    store: &idn_store::Store,
    password: &str,
) -> io::Result<()> {
    // The tokens end exactly when the password changed: IDN_SITE_PASSWORD given again at
    // each start isn't a change. (The hash is salted: the password is checked against the
    // stored one, not the files compared.)
    if crate::site_password_hash(dir).is_some_and(|h| web::verify_password(&h, password)) {
        return Ok(());
    }
    crate::set_password(dir, password)?;
    crate::tokens::withdraw_on(a, dir, ADMIN).map_err(|e| {
        io::Error::other(format!(
            "the site password is changed, but the administrator's tokens weren't withdrawn: {e}"
        ))
    })?;
    // (Remembered only once withdrawn: the next start doesn't withdraw them again.)
    remember_site_password(store, dir);
    Ok(())
}

/// Whether a site password is stored in `dir` and it isn't `password`: setting `password`
/// replaces another one. For the start's line when `IDN_SITE_PASSWORD` does so (lab
/// a lab round: a password reset with `admin-password` was gone at the next start, and
/// nothing said why).
pub fn replaces_another(dir: &Path, password: &str) -> bool {
    crate::site_password_hash(dir).is_some_and(|h| !web::verify_password(&h, password))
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

/// The site password's hash in `dir` as it is remembered: the hash's SHA-256 (hex);
/// `none` when no password is set.
fn password_stamp(dir: &Path) -> String {
    crate::site_password_hash(dir).map_or_else(
        || "none".to_owned(),
        |h| idn_open_protocol::hash::sha256_hex(h.as_bytes()),
    )
}

/// The site password's hash in `dir` remembered in the site's store `store` as the one
/// last seen ([`follow_site_password`]). Not written: said in the log (the next start then
/// withdraws the administrator's tokens once more, nothing worse).
pub(crate) fn remember_site_password(store: &idn_store::Store, dir: &Path) {
    if let Err(e) = crate::site_state::save(store, PASSWORD_SEEN, &password_stamp(dir)) {
        idn_open_protocol::log::log(&format!(
            "site manager: the site password's hash not remembered: {e}"
        ));
    }
}

/// At each start, before anything is served: the site password's hash in `dir` compared
/// with the one the site's store `store` last saw. Changed while the Site Manager was
/// stopped (the `admin-password` command, a file put in place): the built-in
/// administrator's tokens withdrawn (§SM.3.5), as after a change made the one way
/// ([`set_site_password`]), then the new one remembered. None remembered yet (the first
/// start with this check, or a backup from before it put back): remembered only.
/// `Ok(true)`: withdrawn. `Err`: nothing remembered, so the next start tries again (bug
/// run 2026-12: a reset from the command line left the old tokens working).
pub(crate) fn follow_site_password(
    a: &idn_authority::Authority,
    dir: &Path,
    store: &idn_store::Store,
) -> io::Result<bool> {
    let now = password_stamp(dir);
    let seen: Option<String> = crate::site_state::load(store, dir, PASSWORD_SEEN)?;
    if seen.as_deref() == Some(now.as_str()) {
        return Ok(false);
    }
    let changed = seen.is_some();
    // (The choice is read, and so taken away, at a first start too: it must not wait for
    // a later change made another way.)
    let kept = crate::admin_tokens_kept(dir);
    if changed && kept {
        // (Said too: a change that keeps the tokens otherwise leaves no line; lab round
        // 2026-12.)
        idn_open_protocol::log::log(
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
fn routers_only(body: &Value) -> bool {
    body["settings"]
        .as_object()
        .is_some_and(|s| !s.is_empty() && s.keys().all(|k| k == "routers.route"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> idn_common::testing::TempDir {
        idn_common::testing::TempDir::new(&format!("idn-sm-users-{name}"))
    }

    /// A name that isn't a user's is refused about as slowly as a user's wrong password:
    /// the time doesn't tell which names are users (it came back at once).
    #[test]
    fn an_unknown_name_takes_as_long_as_a_wrong_password() {
        let d = dir("timing");
        let u = Users::new(&d);
        u.set("sam", Some("password1"), Some(Role::Operator))
            .unwrap();
        // (The first unknown name makes the hash it is checked against.)
        assert_eq!(u.verify("nosuchuser", "password1", None), None);
        let fastest = |name: &str| {
            (0..3)
                .map(|_| {
                    let t = std::time::Instant::now();
                    assert_eq!(u.verify(name, "wrong-password", None), None);
                    t.elapsed()
                })
                .min()
                .unwrap()
        };
        let (known, unknown) = (fastest("sam"), fastest("nosuchuser"));
        assert!(unknown * 4 >= known, "{unknown:?} against {known:?}");
    }

    #[test]
    fn users_log_in_with_their_role_and_the_site_password_is_the_admin() {
        let d = dir("login");
        let u = Users::new(&d);
        let site = web::hash_password("site-pass").unwrap();
        u.set("sam", Some("password1"), Some(Role::Operator))
            .unwrap();
        u.set("viv", Some("password2"), Some(Role::Viewer)).unwrap();
        assert_eq!(
            u.verify("sam", "password1", Some(&site)),
            Some(("sam".into(), Role::Operator))
        );
        assert_eq!(u.verify("sam", "password2", Some(&site)), None);
        assert_eq!(
            u.verify("", "site-pass", Some(&site)),
            Some((ADMIN.into(), Role::Admin))
        );
        assert_eq!(u.verify("admin", "site-pass", None), None);
        assert!(u.set("tim", Some("short"), Some(Role::Viewer)).is_err());
        assert!(
            u.set("admin", Some("password3"), Some(Role::Viewer))
                .is_err()
        );
        assert!(
            u.set("new", None, Some(Role::Viewer)).is_err(),
            "a new user needs a password"
        );
        // A role change keeps the password.
        u.set("viv", None, Some(Role::Admin)).unwrap();
        assert_eq!(u.role("viv"), Some(Role::Admin));
        assert!(u.verify("viv", "password2", None).is_some());
        // A password reset with no role keeps the role; a new user: a viewer.
        u.set("viv", Some("password4"), None).unwrap();
        assert_eq!(u.role("viv"), Some(Role::Admin));
        u.set("ned", Some("password5"), None).unwrap();
        assert_eq!(u.role("ned"), Some(Role::Viewer));
        assert!(u.remove("ned").unwrap());
        assert_eq!(
            u.list(),
            vec![("sam".into(), Role::Operator), ("viv".into(), Role::Admin)]
        );
        assert!(u.remove("sam").unwrap());
        assert_eq!(u.verify("sam", "password1", None), None);
        assert_eq!(u.role("sam"), None);
        assert_eq!(u.try_role("sam").unwrap(), None);
    }

    /// Users that can't be read fail a change instead of reading as none, and the file is
    /// never moved for it.
    #[test]
    fn unreadable_users_fail_the_change() {
        let d = dir("unreadable");
        let u = Users::new(&d);
        // Can't be read at all (a folder where the file goes).
        std::fs::create_dir(d.join(USERS_FILE)).unwrap();
        assert!(u.set("sam", Some("password1"), None).is_err());
        assert!(u.remove("sam").is_err());
        assert!(u.try_list().is_err());
        assert_eq!(u.role("sam"), None);
        // Told apart from "no such user" where that matters (a token's caller).
        assert!(u.try_role("sam").is_err());
        assert_eq!(u.try_role(ADMIN).unwrap(), Some(Role::Admin));
        assert!(d.join(USERS_FILE).is_dir(), "left where it is");
    }

    /// A new user's name: letters, digits and `. _ - @`; the site password 8 characters,
    /// as a user's.
    #[test]
    fn names_and_the_site_password_are_checked() {
        let d = dir("names");
        let u = Users::new(&d);
        for bad in ["a b", "a/b", "a b/c", "x\\y", "who?"] {
            assert!(u.set(bad, Some("password1"), None).is_err(), "{bad:?}");
        }
        for good in ["sam", "Sam.Jones", "sam_j-2", "sam@church", "Zoë"] {
            u.set(good, Some("password1"), None)
                .unwrap_or_else(|e| panic!("{good:?}: {e}"));
        }
        assert!(crate::set_password(&d, "six666").is_err());
        assert!(crate::set_password(&d, "seven77").is_err());
        crate::set_password(&d, "eight888").unwrap();
    }

    /// A user change the users refuse withdraws no one's tokens; one they take does (bug
    /// run 2026-12).
    #[test]
    fn a_refused_user_change_withdraws_no_tokens() {
        use idn_open_protocol::trust::token;
        let d = dir("refused-change");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: d.join("authority"),
            passphrase: Some("refused".into()),
        })
        .unwrap();
        let u = Users::new(&d);
        u.set("sam", Some("password1"), Some(Role::Operator))
            .unwrap();
        let nb = |name: &str| token::not_before(&a.options(), "", name);
        assert!(set_user(&a, &d, &u, "sam", Some("short"), None).is_err());
        assert_eq!(nb("sam"), None, "a short password: sam's tokens kept");
        for bad in ["key:ci", "a b"] {
            assert!(set_user(&a, &d, &u, bad, Some("password2"), None).is_err());
            assert_eq!(nb(bad), None, "{bad:?} refused: nothing withdrawn");
        }
        assert!(set_user(&a, &d, &u, "new", None, None).is_err());
        assert_eq!(nb("new"), None, "a new user without a password");
        assert!(u.verify("sam", "password1", None).is_some());
        assert!(set_user(&a, &d, &u, "sam", Some("password2"), None).unwrap());
        assert!(nb("sam").is_some(), "taken: sam's tokens withdrawn");
        assert!(u.verify("sam", "password2", None).is_some());
    }

    /// The site password set again unchanged withdraws nothing; changed, the
    /// administrator's tokens (a sidecar's IDN_SITE_PASSWORD at each start).
    #[test]
    fn the_same_site_password_again_withdraws_nothing() {
        use idn_open_protocol::trust::{OptionScope, token};
        let d = dir("same-site-password");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: d.join("authority"),
            passphrase: Some("same".into()),
        })
        .unwrap();
        let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
        let nb = || token::not_before(&a.options(), "", ADMIN);
        set_site_password(&a, &d, &store, "password-one").unwrap();
        assert!(nb().is_some(), "the first one set");
        a.unset_option(&OptionScope::Site, &token::not_before_key(ADMIN))
            .unwrap();
        let before = std::fs::read(d.join(crate::PASSWORD_FILE)).unwrap();
        set_site_password(&a, &d, &store, "password-one").unwrap();
        assert_eq!(nb(), None, "unchanged: nothing withdrawn");
        assert_eq!(
            std::fs::read(d.join(crate::PASSWORD_FILE)).unwrap(),
            before,
            "nothing written"
        );
        set_site_password(&a, &d, &store, "password-two").unwrap();
        assert!(nb().is_some(), "changed: withdrawn");
    }

    /// The site password set another way while the Site Manager was stopped (the
    /// `admin-password` command's own call, `crate::set_password`) withdraws the
    /// administrator's tokens at the next start, once; nothing remembered yet (the first
    /// start), nothing; a change the one way, not again at the next start. Only a digest of
    /// the hash is kept.
    #[test]
    fn a_site_password_set_while_stopped_withdraws_the_admins_tokens_at_the_start() {
        use idn_open_protocol::trust::{OptionScope, token};
        let d = dir("password-seen");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: d.join("authority"),
            passphrase: Some("seen".into()),
        })
        .unwrap();
        let store = idn_store::Store::open_redb(&d.join("site.redb")).unwrap();
        let nb = || token::not_before(&a.options(), "", ADMIN);
        let clear = || {
            a.unset_option(&OptionScope::Site, &token::not_before_key(ADMIN))
                .unwrap();
        };
        // The first start, nothing remembered yet: remembered, nothing withdrawn.
        crate::set_password(&d, "password-one").unwrap();
        assert!(!follow_site_password(&a, &d, &store).unwrap());
        assert_eq!(nb(), None, "nothing remembered yet: nothing withdrawn");
        assert!(!follow_site_password(&a, &d, &store).unwrap(), "unchanged");
        assert_eq!(nb(), None);
        // Reset as the command does, then a start: withdrawn; the start after: not again.
        crate::set_password(&d, "password-two").unwrap();
        assert!(follow_site_password(&a, &d, &store).unwrap());
        assert!(nb().is_some(), "reset while stopped: withdrawn");
        clear();
        assert!(!follow_site_password(&a, &d, &store).unwrap());
        assert_eq!(nb(), None, "not withdrawn a second time");
        // Changed the one way: withdrawn there, and not again at the next start.
        set_site_password(&a, &d, &store, "password-three").unwrap();
        assert!(nb().is_some());
        clear();
        assert!(!follow_site_password(&a, &d, &store).unwrap());
        assert_eq!(nb(), None, "the one way's change isn't withdrawn twice");
        // Reset from the command line keeping the tokens: nothing withdrawn, at this start
        // or the next; the choice is used once.
        crate::set_password_choosing(&d, "password-four", true).unwrap();
        assert!(!follow_site_password(&a, &d, &store).unwrap());
        assert_eq!(nb(), None, "kept");
        assert!(!d.join(crate::ADMIN_TOKENS_CHOICE).exists(), "used once");
        assert!(!follow_site_password(&a, &d, &store).unwrap());
        // Reset saying to remove them: withdrawn.
        crate::set_password_choosing(&d, "password-five", false).unwrap();
        assert!(follow_site_password(&a, &d, &store).unwrap());
        assert!(nb().is_some(), "removed");
        clear();
        // The password file gone while stopped is a change too.
        std::fs::remove_file(d.join(crate::PASSWORD_FILE)).unwrap();
        assert!(follow_site_password(&a, &d, &store).unwrap());
        // What is kept: the hash's digest, never the hash.
        crate::set_password(&d, "password-four").unwrap();
        follow_site_password(&a, &d, &store).unwrap();
        let hash = crate::site_password_hash(&d).unwrap();
        let kept: String = crate::site_state::load(&store, &d, PASSWORD_SEEN)
            .unwrap()
            .unwrap();
        assert_eq!(kept, idn_open_protocol::hash::sha256_hex(hash.as_bytes()));
        assert!(!kept.contains("argon2"));
    }

    #[test]
    fn the_audit_keeps_who_did_what_without_secrets_newest_first() {
        let d = dir("audit");
        let u = Users::new(&d);
        u.audit(
            "sam",
            "10.0.0.5",
            "/api/v1/route",
            &json!({"receiver": "Stage", "changes": [{"ch": 0, "tx": "FOH (Desk)", "tx_ch": 3}]}),
            None,
        );
        u.audit(
            "admin",
            "10.0.0.6",
            "/api/v1/node",
            &json!({"fingerprint": "ab", "lan_password": "door", "pin": "2468"}),
            Some("the machine refused"),
        );
        let log = u.audit_log(10);
        assert_eq!(log.len(), 2);
        assert_eq!(log[0]["user"], "admin");
        assert_eq!(log[0]["ok"], false);
        assert_eq!(log[0]["error"], "the machine refused");
        assert_eq!(log[0]["detail"]["lan_password"], "…");
        assert_eq!(log[0]["detail"]["pin"], "…");
        assert!(!log[0].to_string().contains("door"));
        assert_eq!(log[1]["detail"]["changes"][0]["tx"], "FOH (Desk)");
        assert_eq!(u.audit_log(1).len(), 1);
    }

    #[test]
    fn operators_route_and_switch_routers_administrators_do_the_rest() {
        assert_eq!(needs("/api/v1/route", &json!({})), Role::Operator);
        assert_eq!(
            needs("/api/v1/receiver_latency", &json!({})),
            Role::Operator
        );
        assert_eq!(
            needs("/api/v1/routing_preset", &json!({"action": "recall"})),
            Role::Operator
        );
        assert_eq!(
            needs("/api/v1/routing_preset", &json!({"action": "delete"})),
            Role::Admin
        );
        assert_eq!(
            needs(
                "/api/v1/apply",
                &json!({"to": ["ab"], "settings": {"routers.route": "Stage=Cam 2"}})
            ),
            Role::Operator
        );
        assert_eq!(
            needs(
                "/api/v1/apply",
                &json!({"to": ["ab"], "settings": {"routers.route": "x", "video.threads": "4"}})
            ),
            Role::Admin
        );
        assert_eq!(needs("/api/v1/node", &json!({})), Role::Admin);
        assert_eq!(needs("/api/v1/user", &json!({})), Role::Admin);
        assert_eq!(needs("/api/v1/logout", &json!({})), Role::Viewer);
        assert_eq!(needs("/api/v1/token", &json!({})), Role::Viewer);
        assert_eq!(needs("/api/v1/route_cell", &json!({})), Role::Operator);
    }

    #[test]
    fn what_each_role_may_change() {
        let (v, vl) = capabilities(Role::Viewer);
        // (A token: every role asks; what it may be is the role's, idn-site-manager.md §SM.3.5.)
        assert_eq!((v, vl), (vec!["logout", "token"], json!({})));
        let (o, ol) = capabilities(Role::Operator);
        for p in ["route", "route_cell", "network-devices/pool", "logs"] {
            assert!(o.contains(&p), "{p}");
        }
        assert!(!o.contains(&"user") && !o.contains(&"apply") && !o.contains(&"copy_settings"));
        assert_eq!(
            ol,
            json!({"routing_preset": "save and recall, not delete", "apply": "routers.route only"})
        );
        let (a, al) = capabilities(Role::Admin);
        assert_eq!((a.len(), al), (POST_PATHS.len(), json!({})));
    }

    /// A request's added costs (a profile): `cargo test --release -p idn-site-manager
    /// request_costs -- --ignored --nocapture`.
    #[test]
    #[ignore = "a profile"]
    fn request_costs() {
        let d = dir("bench");
        let u = Users::new(&d);
        u.set("sam", Some("password1"), Some(Role::Operator))
            .unwrap();
        let t = std::time::Instant::now();
        for _ in 0..2000 {
            std::hint::black_box(u.role("sam"));
        }
        eprintln!(
            "role lookup (each request): {:.1} us",
            t.elapsed().as_secs_f64() * 1e6 / 2000.0
        );
        let body = json!({"fingerprint": "ab", "receiver": "Stage", "changes": [{"ch": 0, "tx": "FOH (Desk)", "tx_ch": 3}]});
        let t = std::time::Instant::now();
        for _ in 0..2000 {
            u.audit("sam", "10.0.0.5", "/api/v1/route", &body, None);
        }
        eprintln!(
            "audit write (each change): {:.1} us",
            t.elapsed().as_secs_f64() * 1e6 / 2000.0
        );
        let t = std::time::Instant::now();
        std::hint::black_box(u.audit_log(200));
        eprintln!(
            "audit read, 200 of 2000: {:.2} ms",
            t.elapsed().as_secs_f64() * 1e3
        );
        let t = std::time::Instant::now();
        assert!(u.verify("sam", "password1", None).is_some());
        eprintln!(
            "login (Argon2id): {:.0} ms",
            t.elapsed().as_secs_f64() * 1e3
        );
    }
}
