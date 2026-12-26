//! The Site Manager's operations, each written once (consolidation E5,
//! idn-site-manager.md §SM.11.1). The Site Manager has two HTTP APIs over the same site:
//! the LAN API (`/api/v1/…`, HTTPS on 29202, a session or a host's typed call, §SM.3) and
//! the link component's (`/api/…`, HTTP on 8080, the API key, a named key or an access
//! token, §SM.11). Every operation both offer is one function here, with typed inputs and
//! a typed answer or an [`ApiError`]. The routers are adapters: each checks its caller its
//! own way, reads its own body shape, calls the operation and writes the answer, an error
//! in the one format (`{"ok": false, "error", "code"}`) with [`ApiError::status`]: the same status
//! for the same refusal on both.
//!
//! What a side keeps of its own (the LAN API's sessions, the link's revoke rule) it gives
//! through [`SiteSide`].
//!
//! The operations only the link's API offers so far are written once here too, in
//! [`messages`] (the inbox, requests, dead letters, commands, the down queue),
//! [`machine_admin`] (tags, pins, offers, remote access), [`support`] (chat, the screen
//! sessions: their start, list and end), [`site_admin`] (enrolment tokens, module
//! settings, the site's settings) and [`files`] (large files: uploads, the list, a file
//! opened, deleted, offered to a machine): each of its handlers checks the caller's role,
//! reads its request and calls one. What is HTTP's alone stays
//! in the handler: an upload's body as a stream and its length, a file served with its
//! ranges, a screen session's one-time ticket and the shape of a machine's refusal.

pub(crate) mod files;
pub(crate) mod machine_admin;
pub(crate) mod messages;
pub(crate) mod site_admin;
pub(crate) mod support;

use crate::status::MachineStatus;
use crate::users::{Role, Users};
use idn_authority::Authority;
use idn_common::code::{Code, Refusal};
use std::io;
use std::path::Path;

/// The words of an [`ApiError`], with the [`Code`] a program acts on where it isn't the one
/// the kind says by itself ([`ApiError::code`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Why {
    code: Option<Code>,
    text: String,
}

impl Why {
    /// `text` with its own `code`.
    pub fn new(code: Code, text: impl std::fmt::Display) -> Why {
        code.why(text).into()
    }
}

impl From<String> for Why {
    fn from(text: String) -> Why {
        Why { code: None, text }
    }
}

impl From<&str> for Why {
    fn from(text: &str) -> Why {
        text.to_owned().into()
    }
}

impl From<Refusal> for Why {
    fn from(e: Refusal) -> Why {
        Why {
            code: Some(e.code),
            text: e.text,
        }
    }
}

/// Why an operation wasn't done. Each kind is one HTTP status on both APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// 400: the request is wrong (a field, a value).
    BadRequest(Why),
    /// 403: the caller may not (its role, the token it presented).
    Forbidden(Why),
    /// 404: no such machine, user, release.
    NotFound(Why),
    /// 409: the name asked for is another's (a file id a machine's file has). No I/O
    /// error kind is read as it: an operation says it.
    Conflict(Why),
    /// 413: what was sent is too large (a chat message over remote support's cap). No I/O
    /// error kind is read as it: an operation says it.
    TooLarge(Why),
    /// 507: no room left to keep it (the file store full). No I/O error kind is read as
    /// it: an operation says it.
    InsufficientStorage(Why),
    /// 503: what it needs isn't there now (the link, a store).
    Unavailable(Why),
    /// 504: a machine didn't answer in time.
    Timeout(Why),
    /// 500: the Site Manager's own failure.
    Internal(Why),
}

impl ApiError {
    /// The HTTP status.
    pub fn status(&self) -> u16 {
        match self {
            ApiError::BadRequest(_) => 400,
            ApiError::Forbidden(_) => 403,
            ApiError::NotFound(_) => 404,
            ApiError::Conflict(_) => 409,
            ApiError::TooLarge(_) => 413,
            ApiError::InsufficientStorage(_) => 507,
            ApiError::Unavailable(_) => 503,
            ApiError::Timeout(_) => 504,
            ApiError::Internal(_) => 500,
        }
    }

    /// The HTTP status line (the LAN API's engine writes it whole).
    pub fn status_line(&self) -> &'static str {
        match self {
            ApiError::BadRequest(_) => "400 Bad Request",
            ApiError::Forbidden(_) => "403 Forbidden",
            ApiError::NotFound(_) => "404 Not Found",
            ApiError::Conflict(_) => "409 Conflict",
            ApiError::TooLarge(_) => "413 Payload Too Large",
            ApiError::InsufficientStorage(_) => "507 Insufficient Storage",
            ApiError::Unavailable(_) => "503 Service Unavailable",
            ApiError::Timeout(_) => "504 Gateway Timeout",
            ApiError::Internal(_) => "500 Internal Server Error",
        }
    }

    /// The refusal's code, as the answer's `code` says it: its own, else its kind's.
    pub fn code(&self) -> Code {
        let why = self.why();
        why.code
            .unwrap_or_else(|| Code::of_answer(self.status(), &why.text))
    }

    /// Why, as the answer's `error` says it.
    pub fn message(&self) -> &str {
        &self.why().text
    }

    fn why(&self) -> &Why {
        match self {
            ApiError::BadRequest(m)
            | ApiError::Forbidden(m)
            | ApiError::NotFound(m)
            | ApiError::Conflict(m)
            | ApiError::TooLarge(m)
            | ApiError::InsufficientStorage(m)
            | ApiError::Unavailable(m)
            | ApiError::Timeout(m)
            | ApiError::Internal(m) => m,
        }
    }

    /// The LAN API's answer for it.
    pub(crate) fn lan(&self) -> idn_web::Response {
        idn_web::Response::json_refused(self.status_line(), self.code(), self.message())
    }

    /// As an I/O error (for the Rust methods that answer `io::Result`): the kind its
    /// status means.
    pub fn into_io(self) -> io::Error {
        let kind = match &self {
            ApiError::BadRequest(_) => io::ErrorKind::InvalidInput,
            ApiError::Forbidden(_) => io::ErrorKind::PermissionDenied,
            ApiError::NotFound(_) => io::ErrorKind::NotFound,
            ApiError::Conflict(_) => io::ErrorKind::AlreadyExists,
            ApiError::InsufficientStorage(_) => io::ErrorKind::StorageFull,
            // (The kind the machine's own refusal of a chat message's size comes as.)
            ApiError::TooLarge(_) => io::ErrorKind::InvalidInput,
            ApiError::Unavailable(_) => io::ErrorKind::NotConnected,
            ApiError::Timeout(_) => io::ErrorKind::TimedOut,
            ApiError::Internal(_) => io::ErrorKind::Other,
        };
        self.code().io_as(kind, self.message())
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ApiError {}

/// The refusal as the Rust methods and the host's commands give it: its code and its text.
impl From<ApiError> for Refusal {
    fn from(e: ApiError) -> Refusal {
        e.code().why(e.message())
    }
}

/// An I/O error by its kind: invalid input 400, not found 404, permission denied 403,
/// not connected 503, timed out 504, anything else 500; its code kept
/// ([`code_of`]).
impl From<io::Error> for ApiError {
    fn from(e: io::Error) -> Self {
        let m = Why::from(Refusal::from(&e));
        match e.kind() {
            io::ErrorKind::InvalidInput => ApiError::BadRequest(m),
            io::ErrorKind::NotFound => ApiError::NotFound(m),
            io::ErrorKind::PermissionDenied => ApiError::Forbidden(m),
            io::ErrorKind::NotConnected => ApiError::Unavailable(m),
            io::ErrorKind::TimedOut => ApiError::Timeout(m),
            _ => ApiError::Internal(m),
        }
    }
}

/// What an operation needs of the side that runs it: the LAN API's state, or the link
/// component's Site Manager. Both hold the same site (authority, folder, users).
pub(crate) trait SiteSide {
    /// The site authority.
    fn authority(&self) -> &Authority;
    /// The Site Manager's folder.
    fn dir(&self) -> &Path;
    /// The site's users (one list, §SM.3.1).
    fn users(&self) -> &Users;
    /// A user changed or removed: their sessions on the LAN API end (§SM.3.1).
    fn user_changed(&self, name: &str);
    /// Where the site's Voice is, once it runs (§SM.12).
    fn voice(&self) -> Option<crate::voice::Found>;
    /// The one revoke rule (§SM.4.5): `Ok(false)` for no such machine.
    fn revoke(&self, fp: &str, by: &str) -> io::Result<bool>;
    /// The folder's files written: what changed sent to the store at once (Postgres).
    fn files_changed(&self);
}

/// The LAN API's side: its sessions end on a user's change; its revoke is the link's when
/// that runs ([`crate::machines::Revoker`]), else the site authority's.
impl SiteSide for crate::State {
    fn authority(&self) -> &Authority {
        &self.authority
    }

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn users(&self) -> &Users {
        &self.users
    }

    fn user_changed(&self, name: &str) {
        self.sessions.end_user(name);
    }

    fn voice(&self) -> Option<crate::voice::Found> {
        use idn_common::sync::LockOk as _;
        self.voice.lock_ok().clone()
    }

    fn revoke(&self, fp: &str, by: &str) -> io::Result<bool> {
        use idn_common::sync::LockOk as _;
        let revoker = self.revoker.lock_ok().clone();
        match revoker {
            Some(r) => r(fp, by),
            None => crate::machines::revoke_on_authority(&self.authority, &self.dir, fp),
        }
    }

    fn files_changed(&self) {
        crate::files::changed(&self.dir);
    }
}

/// The link component's side: a user's change told to the LAN API (its hook); its revoke
/// lists the machine for good.
impl SiteSide for crate::link::server::SiteManager {
    fn authority(&self) -> &Authority {
        crate::link::server::SiteManager::authority(self)
    }

    fn dir(&self) -> &Path {
        self.data_dir()
    }

    fn users(&self) -> &Users {
        self.site_users()
    }

    fn user_changed(&self, name: &str) {
        crate::link::server::SiteManager::user_changed(self, name);
    }

    fn voice(&self) -> Option<crate::voice::Found> {
        self.voice_found()
    }

    fn revoke(&self, fp: &str, by: &str) -> io::Result<bool> {
        self.revoke_machine(fp, by)
    }

    fn files_changed(&self) {
        crate::link::server::SiteManager::files_changed(self);
    }
}

// --- Machines -----------------------------------------------------------------------

/// Every machine and the site's roll-up (`attention`, `versions`, `rollout`,
/// §SM.7.4) from the authority's devices and reports, what the link knows (`linked`) and
/// the update manager's job (`rollout`: `Updates::state()["job"]`); `lan_tags`: the tags of
/// the machines with no link record.
pub(crate) fn machines_with_rollup(
    devices: &[idn_authority::EnrolledDevice],
    reports: &[idn_authority::NodeReport],
    linked: &crate::machines::LinkSides,
    lan_tags: &crate::machines::LanTags,
    rollout: &serde_json::Value,
) -> (Vec<MachineStatus>, serde_json::Value) {
    let roll = crate::attention::rollup(
        devices,
        reports,
        linked,
        &crate::attention::own_version(),
        rollout,
    );
    let list = crate::status::machine_list(devices, reports, linked, lan_tags, &roll["attention"]);
    (list, roll)
}

/// `GET /api/v1/machines` and `GET /api/machines` (§SM.7): every machine, however it is
/// connected, each with its part of the roll-up (a rollout's too, on both).
pub(crate) fn machines(
    authority: &Authority,
    linked: &crate::machines::LinkSides,
    lan_tags: &crate::machines::LanTags,
    rollout: &serde_json::Value,
) -> Vec<MachineStatus> {
    let (devices, reports) = (authority.devices(), authority.node_reports());
    machines_with_rollup(&devices, &reports, linked, lan_tags, rollout).0
}

// --- Users (§SM.3.1) --------------------------------------------------------------------

/// A user as listed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UserEntry {
    /// The name they sign in with.
    pub name: String,
    /// `viewer`, `operator` or `admin`.
    pub role: &'static str,
}

/// `GET /api/v1/users` and `GET /api/users` (admins): the users, the built-in
/// administrator not listed. Unreadable: 500, never an empty list.
pub(crate) fn users(users: &Users) -> Result<Vec<UserEntry>, ApiError> {
    Ok(users
        .try_list()?
        .into_iter()
        .map(|(name, r)| UserEntry {
            name,
            role: r.as_str(),
        })
        .collect())
}

/// A role as a request gives it: empty or left out is none (a user's own kept, a new
/// user a viewer); anything but the three is 400.
pub(crate) fn role_of(given: Option<&str>) -> Result<Option<Role>, ApiError> {
    match given.map(str::trim).filter(|r| !r.is_empty()) {
        None => Ok(None),
        Some(r) => Role::parse(r)
            .map(Some)
            .ok_or_else(|| ApiError::BadRequest("role: viewer, operator or admin".into())),
    }
}

/// `POST /api/v1/user {"action": "set"}` and `POST /api/users` (admins): a user added or
/// changed ([`crate::users::set_user`]: their tokens withdrawn first). No password (or an
/// empty one) keeps theirs; no role keeps theirs (a new user: a viewer). Their LAN
/// sessions end; the folder sent to the store at once. Whether they existed. A new user's
/// name is forgotten by Voice first, for a removal it wasn't told of; not done, an error and
/// no user made. On a thread that may wait (Voice's store).
pub(crate) fn user_set(
    side: &dyn SiteSide,
    name: &str,
    password: Option<&str>,
    role: Option<Role>,
) -> Result<bool, ApiError> {
    let password = password.filter(|p| !p.is_empty());
    let (trimmed, users) = (name.trim(), side.users());
    if trimmed != crate::users::ADMIN && users.try_role(trimmed)?.is_none() {
        // (A change the users refuse is refused before anything is forgotten.)
        users.check_set(trimmed, password)?;
        voice_forgets(side, trimmed).map_err(|e| {
            io::Error::other(format!(
                "what Voice kept under the name {trimmed} not removed ({e}): not added"
            ))
        })?;
    }
    let existed =
        crate::users::set_user(side.authority(), side.dir(), users, name, password, role)?;
    side.user_changed(name.trim());
    side.files_changed();
    Ok(existed)
}

/// Voice forgets site user `name` (removed, or about to be made): now where it runs, else
/// at its next start, before anyone reaches it ([`crate::voice::owe_forget`]). The name is
/// owed first, so a Voice that stops or fails half way leaves nothing of it readable.
fn voice_forgets(side: &dyn SiteSide, name: &str) -> io::Result<()> {
    crate::voice::owe_forget(side.dir(), name)?;
    match side.voice().map(|v| v.forget_user(name)) {
        Some(Ok(true)) => crate::voice::forget_done(side.dir(), name),
        Some(Err(e)) => Err(e),
        Some(Ok(false)) | None => Ok(()),
    }
}

/// user removed ([`crate::users::remove_user`]: their tokens withdrawn first), their LAN
/// sessions ended, and Voice told: their sessions there end, their messages and settings go.
/// (Whoever was given the name next had them.) None so named: 404. On a thread that may wait
/// (Voice's store).
pub(crate) fn user_remove(side: &dyn SiteSide, name: &str) -> Result<(), ApiError> {
    if !crate::users::remove_user(side.authority(), side.dir(), side.users(), name)? {
        return Err(ApiError::NotFound("no such user".into()));
    }
    side.user_changed(name.trim());
    side.files_changed();
    if let Err(e) = voice_forgets(side, name.trim()) {
        // (The user is gone all the same: done when the name is given again.)
        crate::link::server::log_as(
            side.users().log_name(),
            &format!(
                "site manager: what Voice kept of removed user {} not removed: {e}",
                name.trim()
            ),
        );
    }
    Ok(())
}

// --- The audit (§SM.3.3) -----------------------------------------------------------------

/// Audit lines one read gives when the caller doesn't say (`n`).
pub const AUDIT_DEFAULT: usize = 200;

/// The most audit lines one read gives by default (`IDN_AUDIT_PAGE`).
pub const AUDIT_PAGE_DEFAULT: u64 = 5000;

/// The most audit lines one read gives (`IDN_AUDIT_PAGE`, at least 10), read at each start
/// of a Site Manager ([`Users::new`]).
pub(crate) fn audit_page() -> usize {
    crate::journal::count_setting("IDN_AUDIT_PAGE", AUDIT_PAGE_DEFAULT, 10) as usize
}

/// `GET /api/v1/audit` and `GET /api/audit` (any role): the site's one audit, newest
/// first, numbered after `after` (each line's `seq`), at most `n` ([`AUDIT_DEFAULT`]
/// when not given, at most `IDN_AUDIT_PAGE`).
pub(crate) fn audit(users: &Users, after: u64, n: Option<usize>) -> Vec<serde_json::Value> {
    let n = n.unwrap_or(AUDIT_DEFAULT).min(users.audit_page());
    users.audit_store().newest_after(after, n)
}

// --- Machines' lifecycle ---------------------------------------------------------------

/// `POST /api/v1/revoke {"fingerprint"}` and `POST /api/machines/{fp}/revoke` (admins):
/// the one rule (§SM.4.5), by `by`. Never enrolled here: 404.
pub(crate) fn revoke(side: &dyn SiteSide, fp: &str, by: &str) -> Result<(), ApiError> {
    if side.revoke(fp, by)? {
        Ok(())
    } else {
        Err(ApiError::NotFound("no such machine".into()))
    }
}

// --- Updates (§SM.9) -------------------------------------------------------------------

/// `POST /api/v1/rollback {"fingerprint"}` and `POST /api/machines/{fp}/rollback`
/// (admins): the machine asked to go back to its previous version, whichever way it is
/// reached. No such machine: 404; refused: 400; not reached: 503; no answer in time: 504
pub(crate) fn rollback(
    updates: &crate::updates::Updates,
    fp: &str,
    by: &str,
) -> Result<(), ApiError> {
    updates.rollback(fp, by).map_err(ApiError::from)
}

/// `POST /api/v1/release/delete {"product", "version"}` and
/// `DELETE /api/releases/{product}/{version}` (admins): a kept release removed. None so:
/// 404; refused: 400.
pub(crate) fn release_delete(
    updates: &crate::updates::Updates,
    product: &str,
    version: &str,
    by: &str,
) -> Result<(), ApiError> {
    match updates.remove_release(product, version, by) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::NotFound("no such release".into())),
        // (Refused: 400; the files not removed: 500.)
        Err(e) => Err(e.into()),
    }
}

// --- Engine tokens (§SM.3.5) -------------------------------------------------------------

/// Who asks for an engine token.
pub(crate) struct TokenCaller<'a> {
    /// The site user (a session's, or the access token's subject).
    pub sub: &'a str,
    /// Their role now.
    pub role: Role,
    /// Seconds left of the access token presented (the link's API); `None`: a session
    /// (the LAN API), which may ask for an access token for the API itself.
    pub token_left: Option<u64>,
}

/// `POST /api/v1/token` and `POST /api/token`: an engine token as `ask` says
/// (`{aud: {engine, machine?}, scope, ttl_s?}`), the scopes the caller's role allows
/// ([`crate::tokens::allowed`]). Asked with a token: never one for this API itself (it
/// would outlive the one presented), never living past it, and none once it is at its
/// end. A wrong ask: 400; refused: 403. Recorded in the site's `store` (the live tokens
/// the command line lists, [`crate::tokens::record_issue`]); its log lines after `log_name`
/// when there is one.
pub(crate) fn engine_token(
    authority: &Authority,
    store: &idn_store::Store,
    who: &TokenCaller,
    ask: &serde_json::Value,
    log_name: Option<&str>,
) -> Result<serde_json::Value, ApiError> {
    let mut a = crate::tokens::Ask::parse(ask).map_err(|e| ApiError::BadRequest(e.into()))?;
    if let Some(left) = who.token_left {
        if left == 0 {
            return Err(ApiError::Forbidden(Why::new(
                Code::NotSignedIn,
                "the token presented is at its end: sign in again",
            )));
        }
        if a.engine == crate::tokens::SITE_API {
            return Err(ApiError::Forbidden(Why::new(
                Code::NotSignedIn,
                format!(
                    "no token for {} from a token (it would outlive this one): sign in \
                     (POST /api/v1/token on the Site Manager's API) for a new one",
                    crate::tokens::SITE_API
                ),
            )));
        }
        a.ttl = a.ttl.min(left);
    }
    if let Some(why) = crate::tokens::refusal(who.role, &a) {
        return Err(ApiError::Forbidden(why.into()));
    }
    crate::tokens::issue_on(authority, store, who.sub, &a, log_name)
        .map_err(|e| ApiError::BadRequest(e.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One status per kind, the I/O kinds mapped onto them and back.
    #[test]
    fn an_error_is_one_status_on_both_apis() {
        let cases = [
            (io::ErrorKind::InvalidInput, 400, "400 Bad Request"),
            (io::ErrorKind::NotFound, 404, "404 Not Found"),
            (io::ErrorKind::PermissionDenied, 403, "403 Forbidden"),
            (io::ErrorKind::NotConnected, 503, "503 Service Unavailable"),
            (io::ErrorKind::TimedOut, 504, "504 Gateway Timeout"),
            (io::ErrorKind::Other, 500, "500 Internal Server Error"),
        ];
        for (kind, status, line) in cases {
            let e = ApiError::from(io::Error::new(kind, "why"));
            assert_eq!((e.status(), e.status_line()), (status, line), "{kind:?}");
            assert_eq!(e.message(), "why");
            assert!(line.starts_with(&status.to_string()));
            if kind != io::ErrorKind::Other {
                assert_eq!(e.clone().into_io().kind(), kind);
            }
        }
        // Too large: said by an operation only, never read from an I/O kind.
        let big = ApiError::TooLarge("too large".into());
        assert_eq!(
            (big.status(), big.status_line()),
            (413, "413 Payload Too Large")
        );
        assert_eq!(big.into_io().kind(), io::ErrorKind::InvalidInput);
        // A conflict and a full store: said by an operation only too (the file store's).
        let taken = ApiError::Conflict("taken".into());
        assert_eq!((taken.status(), taken.status_line()), (409, "409 Conflict"));
        assert_eq!(taken.into_io().kind(), io::ErrorKind::AlreadyExists);
        let full = ApiError::InsufficientStorage("full".into());
        assert_eq!(
            (full.status(), full.status_line()),
            (507, "507 Insufficient Storage")
        );
        assert_eq!(full.into_io().kind(), io::ErrorKind::StorageFull);
        assert_eq!(
            ApiError::from(io::Error::new(io::ErrorKind::AlreadyExists, "x")).status(),
            500
        );
        let lan = ApiError::NotFound("no such user".into()).lan();
        assert_eq!(lan.status, "404 Not Found");
        let body: serde_json::Value = serde_json::from_slice(&lan.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"ok": false, "error": "no such user", "code": "not_found"})
        );
        // Its own code where the kind's isn't it: kept through an I/O error and back.
        let gone = ApiError::Unavailable(Why::new(Code::NoLink, "the link isn't running"));
        assert_eq!((gone.status(), gone.code()), (503, Code::NoLink));
        let back = ApiError::from(gone.clone().into_io());
        assert_eq!(back, gone);
        assert_eq!(Refusal::from(back).code, Code::NoLink);
        assert_eq!(
            ApiError::from(io::Error::new(io::ErrorKind::NotConnected, "gone")).code(),
            Code::MachineOffline
        );
    }

    /// A role given as text: empty or none keeps theirs; one of the three; else 400.
    #[test]
    fn a_role_as_given() {
        assert_eq!(role_of(None), Ok(None));
        assert_eq!(role_of(Some(" ")), Ok(None));
        assert_eq!(role_of(Some("operator")), Ok(Some(Role::Operator)));
        assert_eq!(role_of(Some("boss")).unwrap_err().status(), 400);
    }
}
