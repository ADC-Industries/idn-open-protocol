//! Access tokens for the engines (idn-site-manager.md §SM.3.5): the Site Manager signs a token
//! for a logged-in user (`POST /api/v1/token`, the scopes their role allows) or for its
//! host (`host::Handle::issue_token`: the host program's own users), and withdraws a
//! user's tokens (their "not before", a site option every machine gets) when the user is
//! removed or their role or password changes. Each token issued is recorded (never the
//! token itself), so one can be revoked on its own from the command line, the Site
//! Manager stopped, or running with its state in Postgres (`tokens`, `revoke-token`;
//! [`live_tokens_stopped`]).

use super::*;
use idn_open_protocol::trust::token::{self, Scope};
use serde_json::{Value, json};

/// Named API keys a site holds at once (not revoked, not past their life).
pub const MAX_API_KEYS: usize = 500;

/// When a listed key ends (keys made before `expires` was kept: 10 years from `created`).
pub(crate) fn key_expires(k: &Value) -> u64 {
    k["expires"].as_u64().unwrap_or_else(|| {
        k["created"]
            .as_u64()
            .unwrap_or(0)
            .saturating_add(token::MAX_KEY_LIFE)
    })
}

/// Whether a listed key's tokens may still be taken at `now`: until its end and the clock
/// skew a token is taken with past it (`token::verify`). A revoked key's "not before" kept
/// only to its end let it work again for that minute (bug run 2026-12).
fn key_holds(k: &Value, now: u64) -> bool {
    key_expires(k).saturating_add(token::SKEW) > now
}

/// An engine only administrators may control (the Node: the machine's own settings).
const ADMIN_ENGINES: &[&str] = &["node"];

/// The audience of the Site Manager's own `/api/…` API (§SM.3.5, §SM.11): a named API key
/// or an access token made for it (`aud.engine` = this, `aud.machine` `*`) is taken there
/// with the role [`verify_site_token`] gives it.
pub const SITE_API: &str = "app:site-manager";

/// The audience of IDN Voice's sign-in with a site token (§SM.12, idn-voice.md): a token
/// for it (`aud.engine` = this, `aud.machine` `*`) signs its subject in to Voice with the
/// role [`verify_site_token`] gives it (a named key signs nobody in).
/// Every role may have one with `read`; operators and administrators with `control` too
/// (what keeps an operator an operator in Voice).
pub const VOICE_APP: &str = "app:voice";

/// Whether `role` may have a token for `engine` with `scope`: a viewer reads; an operator
/// also controls (a bus, an IEM mix, or everything) but not an administrators' engine,
/// nor a program's (`app:*`) other than Voice's ([`VOICE_APP`]: a `control` token there
/// is the operator's own role, never more); an administrator anything. (A program's
/// engine is admins': a host program takes an `app:<name>` control token as a paired
/// client, which under its default access is its site administrator, and a token can't
/// be revoked as a key can.)
pub fn allowed(role: users::Role, engine: &str, scope: &Scope) -> bool {
    match role {
        users::Role::Admin => true,
        users::Role::Operator => {
            *scope == Scope::Read
                || engine == SITE_API
                || (engine == VOICE_APP && *scope == Scope::Control)
                || (!ADMIN_ENGINES.contains(&engine) && !engine.starts_with("app:"))
        }
        users::Role::Viewer => *scope == Scope::Read,
    }
}

/// Longest name a host program issues tokens for (characters; §SM.3.5).
pub const MAX_HOST_NAME: usize = 64;

/// Starts of names a host program may not issue tokens for: the named API keys' subject
/// (`key:<id>`, whose revocation such a name would share) and IDN Voice's handset keys
/// (`handset:<id>`, `driver:<id>`, idn-voice.md §V.13.3).
pub const RESERVED_NAME_PREFIXES: &[&str] = &["key:", "handset:", "driver:"];

/// Ends of names a host program may not issue tokens for: the names IDN Voice gives its
/// guests (`NAME (guest)`) and its programs (`SOURCE (feed)`, `NAME (source)`).
pub const RESERVED_NAME_SUFFIXES: &[&str] = &[" (guest)", " (feed)", " (source)"];

/// Why a host program may not issue a token for `name` (§SM.3.5), if it may not: 1 to
/// [`MAX_HOST_NAME`] characters, no control characters, no space at either end, not
/// starting with one of [`RESERVED_NAME_PREFIXES`] (the API key's caller `key:link` with
/// the named keys') nor ending with one of [`RESERVED_NAME_SUFFIXES`]. (Such a name was taken as one of Voice's own: a
/// guest's or a handset's recordings and calls were its.) `phone:alice`, `app:pc1`
/// and every site user's name pass.
pub fn host_name_error(name: &str) -> Option<String> {
    let n = name.chars().count();
    if n == 0 || n > MAX_HOST_NAME {
        return Some(format!("a user name of 1 to {MAX_HOST_NAME} characters"));
    }
    if name.chars().any(char::is_control) || name.trim() != name {
        return Some("a user name without control characters or spaces at its ends".into());
    }
    if let Some(p) = RESERVED_NAME_PREFIXES
        .iter()
        .find(|p| name.starts_with(**p))
    {
        return Some(format!("a user name not starting with {p:?}"));
    }
    if let Some(s) = RESERVED_NAME_SUFFIXES.iter().find(|s| name.ends_with(**s)) {
        return Some(format!("a user name not ending with {s:?}"));
    }
    None
}

/// A site token checked ([`verify_site_token`]): its claims (`sub`, `scope`, `exp`, …,
/// also reached through it) and the role its holder has now.
#[derive(Debug, Clone)]
pub struct SiteToken {
    pub claims: token::Claims,
    pub role: users::Role,
}

impl std::ops::Deref for SiteToken {
    type Target = token::Claims;
    fn deref(&self) -> &token::Claims {
        &self.claims
    }
}

/// Why a token wasn't taken.
#[derive(Debug, Clone)]
pub(crate) enum Refused {
    /// Not a token for this audience that holds now (its signature, audience, life, or
    /// withdrawn), or one for a name no host may issue tokens for: why.
    Token(String),
    /// The site's users couldn't be read: nobody can tell now (refused, not taken at the
    /// token's own scope).
    Unreadable(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::Token(e) => f.write_str(e),
            Refused::Unreadable(e) => write!(f, "the site's users can't be read now: {e}"),
        }
    }
}

/// The one rule for a site token (§SM.3.5), for every audience (the Site Manager's API
/// [`SITE_API`], IDN Voice [`VOICE_APP`], a host program's own `app:<name>`): signed by
/// `a`'s CA for `engine` and any machine, within its life, its subject's tokens not
/// withdrawn since (its "not before") and it not revoked by its id (`tokens.revoked.<jti>`,
/// [`revoke_pending`]). Its role:
/// - a named API key (`key:<id>`): its scope's (`read` a viewer, `control` an
///   administrator: an administrator made it);
/// - a user of the site: their role now, at most the token's (`read` a viewer, `control`
///   their own role);
/// - any other name (one a host program issued it for: a PC's, a phone's): a viewer for
///   `read`, an operator for `control`, never an administrator; not a name no host may
///   issue tokens for ([`host_name_error`]: one of Voice's own principals', a guest's, a
///   handset's), which is refused.
pub(crate) fn verify_site_token(
    a: &idn_authority::Authority,
    users: &users::Users,
    tok: &str,
    engine: &str,
) -> Result<SiteToken, Refused> {
    let (public, site) = (a.ca_public(), a.site_id());
    let opts = a.options();
    let claims = token::verify(
        tok,
        &token::Expect {
            ca_public: &public,
            site: &site,
            engine,
            machine: "*",
            now: idn_common::epoch::secs(),
        },
        // (Its subject's "not before", and the tokens revoked by their ids.)
        &opts,
    )
    .map_err(|e| Refused::Token(e.to_string()))?;
    let control = claims.scope == Scope::Control;
    let role = if claims.key {
        if control {
            users::Role::Admin
        } else {
            users::Role::Viewer
        }
    } else {
        match users.try_role(&claims.sub) {
            Ok(Some(r)) => r.min(if control {
                users::Role::Admin
            } else {
                users::Role::Viewer
            }),
            Ok(None) => {
                if let Some(e) = host_name_error(&claims.sub) {
                    return Err(Refused::Token(format!("{:?}: {e}", claims.sub)));
                }
                if control {
                    users::Role::Operator
                } else {
                    users::Role::Viewer
                }
            }
            Err(e) => {
                idn_open_protocol::log::log(&format!(
                    "site manager: a token for {:?} not checked now: {e}",
                    claims.sub
                ));
                return Err(Refused::Unreadable(e.to_string()));
            }
        }
    };
    Ok(SiteToken { claims, role })
}

/// A named API key's use noted (its `last_used`), at most once every [`KEY_USE_EVERY`] a
/// key: one per Site Manager, shared by every place a key is checked.
#[derive(Default)]
pub(crate) struct KeyUse(std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>);

/// A key's use is noted at most this often.
pub(crate) const KEY_USE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

impl KeyUse {
    /// Whether key `id`'s use is to be told now (and from now, not again for a while).
    pub(crate) fn due(&self, id: &str) -> bool {
        use idn_common::sync::LockOk as _;
        let mut noted = self.0.lock_ok();
        let now = std::time::Instant::now();
        if noted
            .get(id)
            .is_some_and(|t| now.duration_since(*t) < KEY_USE_EVERY)
        {
            return false;
        }
        noted.insert(id.to_owned(), now);
        true
    }
}

/// `user`'s tokens issued until now withdrawn on `authority` (whose folder is `dir`):
/// their "not before" set to a second on (a token issued in this same second stopped
/// too, as a revoked key's; bug run 2026-11-24), a site option every machine gets. `Err`:
/// not written, the tokens still good.
pub(crate) fn withdraw_on(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    user: &str,
) -> Result<(), String> {
    withdraw_before(authority, dir, user, idn_common::epoch::secs() + 1)
}

/// The tokens issued under `name` before now withdrawn on `authority`, for a site user
/// just made (§SM.3.5): tokens a host issued earlier under that name would otherwise sign
/// in as the new user. (Now, not a second on: the user's own first token, issued at once,
/// holds.)
pub(crate) fn withdraw_for_new_user(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    name: &str,
) -> Result<(), String> {
    withdraw_before(authority, dir, name, idn_common::epoch::secs())
}

/// The one withdrawal: `user`'s "not before" set to `at` (seconds since 1970), and on the
/// way the options that stop nothing any more dropped: the "not before"s past any
/// token's life, but a revoked API key's while the key would still hold (the keys' file
/// in `dir`; unreadable: none of these dropped); and the marks of tokens revoked by their
/// ids past their value, the token's expiry ([`revoked_mark_stale`]).
fn withdraw_before(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    user: &str,
    at: u64,
) -> Result<(), String> {
    let now = idn_common::epoch::secs();
    // A "not before" older than a token's longest life (and the skew) stops nothing.
    let stale = now.saturating_sub(token::MAX_LIFE + token::SKEW);
    let keep = revoked_key_options(dir).ok();
    for (scope, key, value) in authority.options().entries() {
        if scope != OptionScope::Site {
            continue;
        }
        let gone = if key.starts_with(token::NOT_BEFORE_PREFIX) {
            keep.as_ref().is_some_and(|keep| !keep.contains(&key))
                && value.parse::<u64>().is_ok_and(|t| t < stale)
        } else if key.starts_with(token::REVOKED_PREFIX) {
            value
                .trim()
                .parse::<u64>()
                .is_ok_and(|exp| revoked_mark_stale(exp, now))
        } else {
            false
        };
        if gone {
            let _ = authority.unset_option(&OptionScope::Site, &key);
        }
    }
    authority
        .set_option(
            &idn_open_protocol::trust::OptionScope::Site,
            &token::not_before_key(user),
            &at.to_string(),
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The named API keys in the folder `dir`: `[{id, name, aud, scope, created, by,
/// revoked}]`; none when there is no file yet, an error when it can't be read (left in
/// place: its revoked keys must stay revoked, so nothing is written over it and no "not
/// before" of a revoked key is dropped meanwhile; a bug review).
const API_KEYS_FILE: &str = "api_keys.json";

fn api_keys_in(dir: &std::path::Path) -> Result<Vec<Value>, String> {
    let path = dir.join(API_KEYS_FILE);
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b)
            .map_err(|e| format!("{}: can't be read: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The "not before" options of the revoked keys still within their life (kept).
fn revoked_key_options(
    dir: &std::path::Path,
) -> Result<std::collections::BTreeSet<String>, String> {
    let now = idn_common::epoch::secs();
    Ok(api_keys_in(dir)?
        .iter()
        .filter(|k| k["revoked"] == true && key_holds(k, now))
        .filter_map(|k| k["id"].as_str())
        .map(|id| token::not_before_key(&format!("key:{id}")))
        .collect())
}

/// Whether API key `id` is stopped on `authority`: its "not before" is set there. The
/// list's `revoked` alone stops nothing ([`verify_site_token`] reads only the option).
fn key_stopped(authority: &idn_authority::Authority, id: &str) -> bool {
    token::not_before(&authority.options(), "", &format!("key:{id}")).is_some()
}

/// Every key the list in `dir` calls revoked (and still within its life) stopped on
/// `authority`: one whose "not before" is missing gets it now. The two are written one
/// after the other and kept in two places (the list a file, the option in the store), so
/// a backup taken between the two writes, or a store put back from before the revoke,
/// holds a key listed as revoked that still works (bug run 2026-12). Done at each
/// start. Returns how many were stopped.
pub(crate) fn mend_revoked_keys(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
) -> Result<usize, String> {
    let now = idn_common::epoch::secs();
    let mut mended = 0;
    for k in api_keys_in(dir)? {
        let Some(id) = k["id"].as_str() else { continue };
        if k["revoked"] != true || !key_holds(&k, now) || key_stopped(authority, id) {
            continue;
        }
        authority
            .set_option(
                &OptionScope::Site,
                &token::not_before_key(&format!("key:{id}")),
                &(now + 1).to_string(),
            )
            .map_err(|e| e.to_string())?;
        mended += 1;
    }
    Ok(mended)
}

/// A restore's note ([`idn_open_protocol::backup::mark_renew`]) that says the backup's API
/// keys are kept.
pub const KEEP_API_KEYS: &str = "keep-api-keys";

/// After a restore into the stopped Site Manager's folder `dir`: every named API key the
/// backup lists as working is listed as revoked (the next start stops each,
/// [`mend_revoked_keys`]). A backup knows nothing of the keys revoked after it was made,
/// and those came back working, a leaked administrator key among them (bug run 2026-12);
/// which those were can't be told from the backup, so all go unless the person restoring
/// keeps them ([`KEEP_API_KEYS`]). Paired devices and users aren't keys: nothing is paired
/// again. Returns how many were switched off.
pub fn switch_off_api_keys(dir: &std::path::Path) -> std::io::Result<usize> {
    let mut list = api_keys_in(dir).map_err(std::io::Error::other)?;
    let now = idn_common::epoch::secs();
    let mut off = 0;
    for k in list.iter_mut().filter(|k| k["revoked"] != true) {
        k["revoked"] = json!(true);
        k["revoked_at"] = json!(now);
        k["revoked_by"] = json!("restore");
        off += 1;
    }
    if off > 0 {
        let data = serde_json::to_vec_pretty(&list).map_err(std::io::Error::other)?;
        idn_common::fsutil::write_private(&dir.join(API_KEYS_FILE), &data)?;
        crate::files::changed(dir);
    }
    Ok(off)
}

/// Whether a restore from the command line keeps the backup's API keys: with `keep` (its
/// `--keep-api-keys`) yes; else the person at a terminal is asked, and switching them off
/// is the answer when they just press Enter, or when nobody can be asked.
pub fn keep_api_keys_asked(keep: bool) -> bool {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};
    if keep {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!(
        "Switch off the API keys in this backup? Any revoked since it was made would work \
         again. Paired devices and users stay as they are. [Y/n] "
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    matches!(line.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

/// A restore's note that says the backup's login tokens are kept (beside
/// [`KEEP_API_KEYS`]: a note holds either, both or neither, as words).
pub const KEEP_LOGIN_TOKENS: &str = "keep-login-tokens";

/// Whether a restore's `note` has `word` ([`KEEP_API_KEYS`], [`KEEP_LOGIN_TOKENS`]).
pub(crate) fn note_has(note: &str, word: &str) -> bool {
    note.split_whitespace().any(|w| w == word)
}

/// A restore's note for what the person restoring keeps.
pub fn restore_note(keep_api_keys: bool, keep_login_tokens: bool) -> String {
    let mut words = Vec::new();
    if keep_api_keys {
        words.push(KEEP_API_KEYS);
    }
    if keep_login_tokens {
        words.push(KEEP_LOGIN_TOKENS);
    }
    words.join(" ")
}

/// In the Site Manager's folder while every person's tokens are still to be switched off
/// after a restore ([`mark_logins_off`]).
const LOGINS_OFF_FILE: &str = "logins-off.pending";

/// After a restore into the folder `dir`: every person's tokens issued until the next
/// start are to be switched off then ([`switch_off_logins`]; it needs the site authority,
/// which a stopped Site Manager's folder doesn't have open). A backup knows nothing of the
/// tokens withdrawn after it was made (a user removed, a password changed), and those
/// came back working; which those were can't be told from the backup, so all go unless
/// the person restoring keeps them ([`KEEP_LOGIN_TOKENS`]). People sign in again;
/// machines and API keys are not touched.
pub fn mark_logins_off(dir: &std::path::Path) -> std::io::Result<()> {
    let path = dir.join(LOGINS_OFF_FILE);
    idn_common::fsutil::write_private(&path, b"")?;
    // (Written as root: the service's, so it can take it away.)
    crate::give_dir_owner(dir, &path)?;
    crate::files::changed(dir);
    Ok(())
}

/// At each start, before anything is served: when a restore asked for it
/// ([`mark_logins_off`]), every person's tokens issued until now are withdrawn on
/// `authority` (the site option [`token::NOT_BEFORE_USERS`], which every machine gets),
/// and the mark goes. `Ok(true)`: withdrawn. `Err`: not written, the mark stays and the
/// next start tries again.
pub(crate) fn switch_off_logins(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
) -> Result<bool, String> {
    let mark = dir.join(LOGINS_OFF_FILE);
    if !mark.exists() {
        return Ok(false);
    }
    authority
        .set_option(
            &OptionScope::Site,
            token::NOT_BEFORE_USERS,
            &(idn_common::epoch::secs() + 1).to_string(),
        )
        .map_err(|e| e.to_string())?;
    std::fs::remove_file(&mark).map_err(|e| format!("{}: {e}", mark.display()))?;
    crate::files::changed(dir);
    Ok(true)
}

/// The start's step for [`switch_off_logins`] (every way a Site Manager starts: with the
/// LAN's side, `host::start`, or link-only, a sidecar or tenant), what was done said with
/// `say`.
pub(crate) fn switch_off_logins_at_start(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    say: &(dyn Fn(String) + Send + Sync),
) {
    match switch_off_logins(authority, dir) {
        Ok(false) => {}
        Ok(true) => {
            say("restored: the backup's login tokens switched off (people sign in again)".into())
        }
        Err(e) => say(format!(
            "restored: the backup's login tokens not switched off (tried again at the next \
             start): {e}"
        )),
    }
}

/// Whether a restore from the command line keeps the backup's login tokens: with `keep`
/// (its `--keep-login-tokens`) yes; else the person at a terminal is asked, and switching
/// them off is the answer when they just press Enter, or when nobody can be asked.
pub fn keep_login_tokens_asked(keep: bool) -> bool {
    use std::io::{BufRead as _, IsTerminal as _, Write as _};
    if keep {
        return true;
    }
    if !std::io::stdin().is_terminal() {
        return false;
    }
    print!(
        "Switch off the login tokens in this backup? Any withdrawn since it was made would \
         work again. People sign in again; machines stay as they are. [Y/n] "
    );
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().lock().read_line(&mut line);
    matches!(line.trim().to_ascii_lowercase().as_str(), "n" | "no")
}

// --- Login tokens revoked one by one (§SM.3.5) --------------------------------------------
//
// Every login token the Site Manager signs is recorded in the site's store (its id, user,
// engine, machine, scope and times; never the token), so a person at the command line can
// list the live ones and revoke chosen ones by their ids: each a site option
// `tokens.revoked.<jti>` every machine gets, which every check of a token reads
// (`token::verify`). The command line only marks them, in a private file in the folder
// (the built-in database), or as notes in the database (the state in Postgres); the next
// start sets the options before anything is served (it opens the site authority, which
// the command line doesn't), and with Postgres a running one within 5 seconds (its panel's
// look, else `host::CommandLineFollow`: a sidecar, a tenant, one without its panel).

/// The login tokens issued (§SM.3.5): `<expiry, 20 digits>.<jti>` → the record's JSON
/// ([`IssuedToken`]), in the order they expire. Written at each issue ([`record_issue`]),
/// the expired ones dropped then; at most [`MAX_ISSUED`] rows. Never the token itself.
/// (Named API keys are listed in their own file, not here.)
pub(crate) const ISSUED: idn_store::Table<str, [u8]> = idn_store::Table::new("issued_tokens");

/// The most login tokens the record keeps: past it, the issuing user's own that end
/// soonest go from the record first, and only when they have no other there the ones of
/// anyone's that end soonest (said in the log; they still end at their time and with their
/// user's "not before", but can't be chosen one by one).
pub const MAX_ISSUED: u64 = 10_000;

/// The most login tokens of one user the record keeps (`IDN_TOKENS_PER_USER`, default):
/// past it, that user's own that end soonest go from the record, so one user issuing
/// many can't push other people's out of it (bug run 2026-12b B6).
pub const PER_USER: u64 = 200;

/// `IDN_TOKENS_PER_USER`'s range: at least a few pages' engines for one person, at most
/// the whole record.
const PER_USER_RANGE: std::ops::RangeInclusive<u64> = 10..=MAX_ISSUED;

/// The most login tokens of one user the record keeps: `IDN_TOKENS_PER_USER`, else
/// [`PER_USER`]. A value out of [`PER_USER_RANGE`] is refused (at the start, where the
/// host sees it: `host::start`, `Config::link_from_env`).
pub(crate) fn per_user_from_env() -> std::io::Result<u64> {
    let Some(v) = idn_common::switches::value("IDN_TOKENS_PER_USER") else {
        return Ok(PER_USER);
    };
    match v.trim().parse::<u64>() {
        Ok(n) if PER_USER_RANGE.contains(&n) => Ok(n),
        _ => Err(idn_common::err::invalid_input(format!(
            "IDN_TOKENS_PER_USER: {v}: a number of login tokens, {} to {}",
            PER_USER_RANGE.start(),
            PER_USER_RANGE.end()
        ))),
    }
}

/// A login token as recorded when it was issued: never the token itself.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IssuedToken {
    /// Its id (16 hex digits).
    pub jti: String,
    /// The user it was issued to.
    pub sub: String,
    /// Their name for people.
    #[serde(default)]
    pub name: String,
    /// The engine it is for.
    pub engine: String,
    /// The machine it is for (`*`: any of the site's).
    pub machine: String,
    /// What it allows (`read`, `control`, `bus:…`, `iem:…`).
    pub scope: String,
    /// Issued, Unix seconds.
    pub iat: u64,
    /// Expires, Unix seconds.
    pub exp: u64,
}

impl IssuedToken {
    fn of(c: &token::Claims) -> IssuedToken {
        IssuedToken {
            jti: c.jti.clone(),
            sub: c.sub.clone(),
            name: c.name.clone(),
            engine: c.engine.clone(),
            machine: c.machine.clone(),
            scope: c.scope.as_string(),
            iat: c.iat,
            exp: c.exp,
        }
    }

    /// Whether it is still taken at `now` (its expiry and the clock difference allowed,
    /// as `token::verify` takes it).
    pub fn live_at(&self, now: u64) -> bool {
        self.exp.saturating_add(token::SKEW) >= now
    }
}

/// The record's key: the expiry first (so the expired ones are one range at the start).
fn issued_key(exp: u64, jti: &str) -> String {
    format!("{exp:020}.{jti}")
}

/// Records the token whose claims are `c` in `store` ([`ISSUED`]), dropping on the way the
/// ones expired, and past the user's share or [`MAX_ISSUED`] the ones that end soonest
/// ([`record_issue_within`], the share `IDN_TOKENS_PER_USER`). `Err`: not recorded (the
/// token is then not given out: one that can't be listed can't be revoked by its id).
pub(crate) fn record_issue(store: &idn_store::Store, c: &token::Claims) -> std::io::Result<()> {
    // (Refused at the start when out of range: the default then is never reached.)
    let per_user = per_user_from_env().unwrap_or(PER_USER);
    record_issue_within(store, c, per_user, MAX_ISSUED)
}

/// [`record_issue`] keeping at most `per_user` rows of one user and `max` in all: past
/// either, `c`'s user's own that end soonest go first (never the one just recorded); only
/// when that user has no other row left, and the record is still past `max`, the ones that
/// end soonest of anyone's.
fn record_issue_within(
    store: &idn_store::Store,
    c: &token::Claims,
    per_user: u64,
    max: u64,
) -> std::io::Result<()> {
    /// A row's user alone (the rest of it not read).
    #[derive(serde::Deserialize)]
    struct Sub {
        sub: String,
    }
    let now = idn_common::epoch::secs();
    let row = serde_json::to_vec(&IssuedToken::of(c)).map_err(std::io::Error::other)?;
    let key = issued_key(c.exp, &c.jti);
    let (own_out, others_out) = store.write(|w| {
        // Expired: every key below "expires at now less the skew" (one expiring then is
        // still taken, and kept).
        let cut = format!("{:020}", now.saturating_sub(token::SKEW));
        w.remove_range(ISSUED, ..cut.as_str())?;
        w.insert(ISSUED, key.as_str(), row.as_slice())?;
        // Every row counted, and this user's other ones, the soonest ending first.
        let (mut total, mut own) = (0u64, Vec::new());
        w.scan(ISSUED, .., false, |k, v| {
            total += 1;
            if k != key && serde_json::from_slice::<Sub>(&v).is_ok_and(|s| s.sub == c.sub) {
                own.push(k);
            }
            Ok(true)
        })?;
        let mine = own.len() as u64 + 1;
        let own_over = mine
            .saturating_sub(per_user)
            .max(total.saturating_sub(max))
            .min(own.len() as u64);
        for k in own.iter().take(own_over as usize) {
            w.remove(ISSUED, k.as_str())?;
        }
        total -= own_over;
        let others_over = total.saturating_sub(max);
        for _ in 0..others_over {
            w.pop_first(ISSUED)?;
        }
        Ok((own_over, others_over))
    })?;
    if own_out > 0 {
        idn_open_protocol::log::log(&format!(
            "site manager: the record of login tokens holds at most {per_user} of one user's \
             (IDN_TOKENS_PER_USER) and {max} in all: {own_out} of {}'s ending soonest left \
             out of it (they can't be revoked one by one)",
            c.sub
        ));
    }
    if others_out > 0 {
        idn_open_protocol::log::log(&format!(
            "site manager: the record of login tokens is full ({max}): the {others_out} \
             ending soonest left out of it (they can't be revoked one by one)"
        ));
    }
    Ok(())
}

/// Every token in the record of `store` (expired ones not yet dropped included), in the
/// order they expire.
fn issued_in(store: &idn_store::Store) -> std::io::Result<Vec<IssuedToken>> {
    let mut out = Vec::new();
    store.read(|r| {
        r.scan(ISSUED, .., false, |_, v| {
            // (A row that can't be read is no token anyone can choose.)
            if let Ok(t) = serde_json::from_slice::<IssuedToken>(&v) {
                out.push(t);
            }
            Ok(true)
        })
    })?;
    Ok(out)
}

/// The live tokens among `all` at `now`: not expired, not withdrawn by their user's "not
/// before" in the site's options `opts`, not revoked there by their ids, and not among
/// those waiting to be revoked at the next start (`pending`); of `user` only when given.
pub(crate) fn live_among(
    all: Vec<IssuedToken>,
    opts: &idn_open_protocol::trust::SiteOptions,
    pending: &std::collections::BTreeMap<String, u64>,
    user: Option<&str>,
    now: u64,
) -> Vec<IssuedToken> {
    all.into_iter()
        .filter(|t| user.is_none_or(|u| t.sub == u))
        .filter(|t| t.live_at(now))
        .filter(|t| !token::not_before(opts, "", &t.sub).is_some_and(|nb| t.iat < nb))
        .filter(|t| !token::revoked(opts, "", &t.jti))
        .filter(|t| !pending.contains_key(&t.jti))
        .collect()
}

/// Whether a token's revoke mark with value `exp` (the token's expiry) stops nothing any
/// more at `now`: past the expiry, the clock difference allowed, and that difference once
/// more for a machine whose clock is behind the Site Manager's.
pub(crate) fn revoked_mark_stale(exp: u64, now: u64) -> bool {
    exp.saturating_add(2 * token::SKEW) < now
}

/// Whether `s` is a token's id: 16 lower-case hex digits.
pub fn is_token_id(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// In the Site Manager's folder while tokens chosen at the command line are still to be
/// revoked at the next start: `{"<jti>": <expiry>, …}`, readable by the service only.
const REVOKE_PENDING_FILE: &str = "tokens-revoke.pending";

/// The tokens waiting in the folder `dir` to be revoked ([`REVOKE_PENDING_FILE`]): none
/// when there is no file; an error when it can't be read (left as it is).
fn pending_in(dir: &std::path::Path) -> std::io::Result<std::collections::BTreeMap<String, u64>> {
    let path = dir.join(REVOKE_PENDING_FILE);
    match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| {
            idn_common::err::invalid_data(format!("{}: can't be read: {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        // (Written by another user, such as root, before the command line gave its marks
        // the folder's owner: said what to do, not only tried again.)
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => Err(std::io::Error::new(
            e.kind(),
            format!(
                "{}: can't be read by this Site Manager ({e}): written by another user, such \
                 as root; give it the folder's owner, or remove it and revoke the tokens again",
                path.display()
            ),
        )),
        Err(e) => Err(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", path.display()),
        )),
    }
}

/// With the state in Postgres: the notes of the tokens waiting to be revoked
/// (`tokens.revoke.<jti>` → its expiry; [`idn_store::Store::notes`]), in place of
/// [`REVOKE_PENDING_FILE`].
pub(crate) const REVOKE_NOTE: &str = "tokens.revoke.";

/// With the state in Postgres (`IDN_STORE`): the Site Manager's database opened from the
/// command line beside the Site Manager, running or not, as the Site Manager opens it
/// (the same `IDN_STORE`, `IDN_STORE_SCHEMA`, TLS as its `sslmode` says): reads, and notes
/// it acts on ([`idn_store::Store::open_beside`]). `None` with the built-in database.
/// Refused, saying so, by a build without Postgres.
pub(crate) fn store_beside(
    dir: &std::path::Path,
    cmd: &str,
) -> std::io::Result<Option<idn_store::Store>> {
    if !idn_store::Backend::env_is_postgres() {
        return Ok(None);
    }
    let opened = idn_store::Backend::from_env(&dir.join("site.redb"))
        .map(|b| b.program("idn-site-manager"))
        .and_then(|b| idn_store::Store::open_beside(&b));
    match opened {
        Ok(s) => Ok(Some(s)),
        Err(e) => Err(std::io::Error::new(e.kind(), format!("{cmd}: {e}"))),
    }
}

/// The Site Manager's store opened from the command line: in Postgres beside it
/// ([`store_beside`]), else its built-in database once it is stopped ([`stopped_store`]).
fn cli_store(dir: &std::path::Path, cmd: &str) -> std::io::Result<idn_store::Store> {
    match store_beside(dir, cmd)? {
        Some(s) => Ok(s),
        None => stopped_store(dir, cmd),
    }
}

/// The Site Manager's store in the folder `dir`, opened from the command line: the
/// built-in database (`site.redb`) of a stopped Site Manager only. Refused: a folder
/// without the database, and one a running Site Manager holds open.
fn stopped_store(dir: &std::path::Path, cmd: &str) -> std::io::Result<idn_store::Store> {
    let path = dir.join("site.redb");
    if !path.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "{cmd}: no Site Manager database in {} (set IDN_DATA to its folder)",
                dir.display()
            ),
        ));
    }
    // The server holds its database open while it runs.
    idn_store::snapshot::ensure_closed(&path).map_err(|e| {
        idn_common::err::other(format_args!("{cmd}: stop the Site Manager first ({e})"))
    })?;
    idn_store::Store::open_redb(&path)
}

/// The tokens waiting to be revoked: with the state in Postgres its notes
/// ([`REVOKE_NOTE`]), else the folder's file ([`pending_in`]).
fn pending_of(
    store: &idn_store::Store,
    dir: &std::path::Path,
) -> std::io::Result<std::collections::BTreeMap<String, u64>> {
    if !store.is_postgres() {
        return pending_in(dir);
    }
    Ok(store
        .notes(REVOKE_NOTE)?
        .into_iter()
        .filter_map(|(k, v)| {
            let jti = k.strip_prefix(REVOKE_NOTE)?.to_owned();
            Some((jti, v.trim().parse::<u64>().unwrap_or(0)))
        })
        .collect())
}

/// The live login tokens of the Site Manager in the folder `dir` (§SM.3.5), of `user` only
/// when given, in the order they expire: not expired, not withdrawn, not revoked, not
/// waiting to be revoked ([`live_among`]). For the command line (`idn-site-manager
/// tokens`): the Site Manager stopped, or running with the state in Postgres
/// ([`cli_store`]).
pub fn live_tokens_stopped(
    dir: &std::path::Path,
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    let store = cli_store(dir, "the login tokens")?;
    // A restore's switch-off still to come ([`mark_logins_off`]): every person's tokens
    // issued until then go at the next start.
    if dir.join(LOGINS_OFF_FILE).exists() {
        return Ok(Vec::new());
    }
    let all = issued_in(&store)?;
    // (Beside a Site Manager in Postgres nothing is written: its table is there already.)
    let settings = if store.is_postgres() {
        crate::site_settings::SiteSettings::reading(&store)
    } else {
        crate::site_settings::SiteSettings::open(&store)?
    };
    let opts = settings.options()?;
    let pending = pending_of(&store, dir)?;
    Ok(live_among(
        all,
        &opts,
        &pending,
        user,
        idn_common::epoch::secs(),
    ))
}

/// The recorded tokens of the Site Manager in the folder `dir` named by `ids` (each 16
/// hex digits, upper case taken), checked before anything is written: each must be in the
/// record and not expired (else refused, saying which and why), and, when `user` is
/// given, that user's. Then marked to be revoked ([`revoke_pending`]). Returns the tokens
/// marked. Refused where [`cli_store`] refuses.
pub fn revoke_tokens_stopped(
    dir: &std::path::Path,
    ids: &[String],
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    if ids.is_empty() {
        return Err(idn_common::err::invalid_input("no token ids given"));
    }
    let store = cli_store(dir, "the login tokens")?;
    let picks = chosen_in(&store, ids, user)?;
    let beside = store.is_postgres().then_some(&store);
    mark_pending(beside, dir, &picks)?;
    Ok(picks)
}

/// [`revoke_tokens_stopped`]'s check alone: the tokens `ids` names, nothing written.
pub fn chosen_tokens(
    dir: &std::path::Path,
    ids: &[String],
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    if ids.is_empty() {
        return Err(idn_common::err::invalid_input("no token ids given"));
    }
    chosen_in(&cli_store(dir, "the login tokens")?, ids, user)
}

/// [`chosen_tokens`] in the store `store` (`ids` not empty).
fn chosen_in(
    store: &idn_store::Store,
    ids: &[String],
    user: Option<&str>,
) -> std::io::Result<Vec<IssuedToken>> {
    use idn_common::err::invalid_input as bad;
    let all = issued_in(store)?;
    let now = idn_common::epoch::secs();
    let mut picks: Vec<IssuedToken> = Vec::new();
    for id in ids {
        let id = id.trim().to_ascii_lowercase();
        if !is_token_id(&id) {
            return Err(bad(format!("{id:?}: not a token id (16 hex digits)")));
        }
        let Some(t) = all.iter().find(|t| t.jti == id) else {
            return Err(bad(format!(
                "{id}: no such login token in the record (see `idn-site-manager tokens`)"
            )));
        };
        if !t.live_at(now) {
            return Err(bad(format!("{id}: expired already (nothing to revoke)")));
        }
        if let Some(u) = user
            && t.sub != u
        {
            return Err(bad(format!("{id}: not one of {u}'s tokens")));
        }
        if !picks.iter().any(|p| p.jti == id) {
            picks.push(t.clone());
        }
    }
    Ok(picks)
}

/// Marks `tokens` to be revoked by the Site Manager in the folder `dir`: with the state in
/// Postgres, notes in its database ([`mark_pending`]); else added to those waiting in the
/// folder for its next start ([`apply_pending_revokes`]), in a file readable by the
/// service only. A waiting file that can't be read is left as it is, and nothing is
/// written (refused).
pub fn revoke_pending(dir: &std::path::Path, tokens: &[IssuedToken]) -> std::io::Result<()> {
    if tokens.is_empty() {
        return Ok(());
    }
    mark_pending(store_beside(dir, "the login tokens")?.as_ref(), dir, tokens)
}

/// [`revoke_pending`] with the database opened beside the Site Manager `beside` when the
/// state is in Postgres: one note each ([`REVOKE_NOTE`], its expiry), which the Site
/// Manager acts on ([`apply_revoke_notes`]).
pub(crate) fn mark_pending(
    beside: Option<&idn_store::Store>,
    dir: &std::path::Path,
    tokens: &[IssuedToken],
) -> std::io::Result<()> {
    if tokens.is_empty() {
        return Ok(());
    }
    if let Some(store) = beside {
        for t in tokens {
            store.set_note(&format!("{REVOKE_NOTE}{}", t.jti), &t.exp.to_string())?;
        }
        return Ok(());
    }
    let mut pending = pending_in(dir)?;
    for t in tokens {
        let e = pending.entry(t.jti.clone()).or_insert(t.exp);
        *e = (*e).max(t.exp);
    }
    let data = serde_json::to_vec_pretty(&pending).map_err(std::io::Error::other)?;
    let path = dir.join(REVOKE_PENDING_FILE);
    idn_common::fsutil::write_private(&path, &data)?;
    // (Written as root: the service's, so it can read it.)
    crate::give_dir_owner(dir, &path)?;
    crate::files::changed(dir);
    Ok(())
}

/// The token `jti` revoked on `authority` until `exp`, its site option
/// `tokens.revoked.<jti>` set to it (every machine gets it). `Ok(false)`: none needed, the
/// mark would already stop nothing ([`revoked_mark_stale`]), or it is set already to this
/// expiry or later.
fn revoke_on(
    authority: &idn_authority::Authority,
    jti: &str,
    exp: u64,
    now: u64,
) -> Result<bool, String> {
    if revoked_mark_stale(exp, now) {
        return Ok(false);
    }
    let key = token::revoked_key(jti);
    // (Set already, to this expiry or later: nothing to change.)
    let held = authority
        .options()
        .for_device("")
        .get(&key)
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_some_and(|v| v >= exp);
    if held {
        return Ok(false);
    }
    authority
        .set_option(&OptionScope::Site, &key, &exp.to_string())
        .map(|_| true)
        .map_err(|e| e.to_string())
}

/// At each start, before anything is served, and while it runs at its look every 5
/// seconds: the tokens marked at the command line in the folder ([`revoke_pending`])
/// revoked on `authority` ([`revoke_on`]). The file goes once every one is set; `Err`:
/// one or more not set (or the file can't be read, said why), the file stays and the next
/// look tries again. `Ok(n)`: how many were set. (Nothing but a look for the file when
/// there is none.)
pub(crate) fn apply_pending_revokes(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
) -> Result<usize, String> {
    let path = dir.join(REVOKE_PENDING_FILE);
    if !path.exists() {
        return Ok(0);
    }
    let pending = pending_in(dir).map_err(|e| e.to_string())?;
    let now = idn_common::epoch::secs();
    let mut set = 0;
    let mut failed = Vec::new();
    for (jti, exp) in &pending {
        if !is_token_id(jti) {
            failed.push(format!("{jti:?}: not a token id"));
            continue;
        }
        match revoke_on(authority, jti, *exp, now) {
            Ok(true) => set += 1,
            Ok(false) => {}
            Err(e) => failed.push(format!("{jti}: {e}")),
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "{} of {} not revoked: {}",
            failed.len(),
            pending.len(),
            failed.join("; ")
        ));
    }
    std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    crate::files::changed(dir);
    Ok(set)
}

/// With the state in Postgres: the tokens marked at the command line in the database
/// ([`mark_pending`]) revoked on `authority` ([`revoke_on`]), each note taken once its
/// token is (one that never can be, not a token id with its expiry, taken too and said).
/// At each start before anything is served, and while the Site Manager runs at its look
/// every 5 seconds (any way it runs). `Err`: one or more not set; their notes stay for
/// the next look. `Ok(n)`: how many were set. Nothing with the built-in database.
pub(crate) fn apply_revoke_notes(
    authority: &idn_authority::Authority,
    store: &idn_store::Store,
) -> Result<usize, String> {
    if !store.is_postgres() {
        return Ok(0);
    }
    let notes = store.notes(REVOKE_NOTE).map_err(|e| e.to_string())?;
    let (total, now) = (notes.len(), idn_common::epoch::secs());
    let mut set = 0;
    let mut failed = Vec::new();
    for (key, value) in notes {
        let jti = key.strip_prefix(REVOKE_NOTE).unwrap_or_default();
        let exp = value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|_| is_token_id(jti));
        let Some(exp) = exp else {
            failed.push(format!(
                "{jti:?}: not a token id with its expiry (note dropped)"
            ));
            let _ = store.take_note(&key, &value);
            continue;
        };
        match revoke_on(authority, jti, exp, now) {
            Ok(n) => {
                set += usize::from(n);
                if let Err(e) = store.take_note(&key, &value) {
                    failed.push(format!("{jti}: revoked, its note not taken: {e}"));
                }
            }
            Err(e) => failed.push(format!("{jti}: {e}")),
        }
    }
    if !failed.is_empty() {
        return Err(format!(
            "{} of {total}: {}",
            failed.len(),
            failed.join("; ")
        ));
    }
    Ok(set)
}

/// The start's step for [`apply_pending_revokes`] and, with the state in Postgres
/// (`store`), [`apply_revoke_notes`], what was done said with `say`.
pub(crate) fn revoke_pending_at_start(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    store: &idn_store::Store,
    say: &(dyn Fn(String) + Send + Sync),
) {
    match apply_pending_revokes(authority, dir) {
        Ok(0) => {}
        Ok(n) => say(format!(
            "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
        )),
        Err(e) => say(format!(
            "login tokens chosen at the command line not revoked (tried again at the next \
             start): {e}"
        )),
    }
    say_revoke_notes(apply_revoke_notes(authority, store), say);
}

/// What [`apply_revoke_notes`] did, said with `say`.
pub(crate) fn say_revoke_notes(r: Result<usize, String>, say: &(dyn Fn(String) + Send + Sync)) {
    match r {
        Ok(0) => {}
        Ok(n) => say(format!(
            "{n} login token(s) chosen at the command line revoked (every machine refuses them)"
        )),
        Err(e) => say(format!(
            "login tokens chosen at the command line not all revoked (tried again): {e}"
        )),
    }
}

/// A time for a person at the command line: `2026-12-11 09:14 UTC`.
pub fn utc_text(secs: u64) -> String {
    // Days to a civil date (Howard Hinnant's algorithm).
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02} UTC",
        rem / 3600,
        rem % 3600 / 60
    )
}

/// The tokens as lines for a person (numbered from 1 when `numbered`): id, user, issued,
/// expires, engine, machine, scope.
pub fn token_lines(tokens: &[IssuedToken], numbered: bool) -> Vec<String> {
    tokens
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let n = if numbered {
                format!("{:>3}. ", i + 1)
            } else {
                String::new()
            };
            format!(
                "{n}{}  {:<16}  issued {}  expires {}  {:<12}  {:<16}  {}",
                t.jti,
                t.sub,
                utc_text(t.iat),
                utc_text(t.exp),
                t.engine,
                t.machine,
                t.scope
            )
        })
        .collect()
}

/// A token request's body: `{aud: {engine, machine?}, scope, ttl_s?}`.
pub(crate) struct Ask {
    pub engine: String,
    pub machine: String,
    pub scope: Scope,
    pub ttl: u64,
}

impl Ask {
    pub(crate) fn parse(v: &Value) -> Result<Ask, String> {
        let engine = v["aud"]["engine"].as_str().unwrap_or("").to_owned();
        if !token::engine_ok(&engine) {
            return Err(format!(
                "aud.engine: one of {}, or app:<name> (a-z, 0-9, - _ .)",
                token::ENGINES.join(", ")
            ));
        }
        let machine = v["aud"]["machine"]
            .as_str()
            .filter(|m| !m.is_empty())
            .unwrap_or("*")
            .to_owned();
        // Voice and the Site Manager's own API take tokens for any machine only.
        if machine != "*" && (engine == VOICE_APP || engine == SITE_API) {
            return Err(format!("aud.machine: * for {engine}"));
        }
        let scope = v["scope"]
            .as_str()
            .and_then(Scope::parse)
            .ok_or("scope: read, control, bus:<bus> or iem:<mix>")?;
        let ttl = match &v["ttl_s"] {
            Value::Null => token::MAX_LIFE,
            t => t
                .as_u64()
                .filter(|t| (1..=token::MAX_LIFE).contains(t))
                .ok_or("ttl_s: 1 to 43200 (12 hours)")?,
        };
        Ok(Ask {
            engine,
            machine,
            scope,
            ttl,
        })
    }
}

/// Signs a token on `authority` for `user` as asked (the role already checked): its
/// answer. A named machine must be one of the site's (not revoked). Recorded in the site's
/// `store` ([`record_issue`]: what the command line lists to revoke one by one); one that
/// can't be recorded isn't given out.
pub(crate) fn issue_on(
    authority: &idn_authority::Authority,
    store: &idn_store::Store,
    user: &str,
    ask: &Ask,
) -> Result<Value, String> {
    if ask.machine != "*"
        && !authority
            .devices()
            .iter()
            .any(|d| d.fingerprint == ask.machine && !d.revoked)
    {
        return Err("aud.machine: a machine of the site (its fingerprint), or *".into());
    }
    let (tok, c) = authority
        .issue_token(
            user,
            user,
            &ask.engine,
            &ask.machine,
            ask.scope.clone(),
            ask.ttl,
        )
        .map_err(|e| e.to_string())?;
    record_issue(store, &c).map_err(|e| format!("the token wasn't recorded: {e}"))?;
    Ok(answer(&tok, &c))
}

/// Why `role` may not have the token `ask` names ([`allowed`]): `None` if it may.
pub(crate) fn refusal(role: users::Role, ask: &Ask) -> Option<String> {
    (!allowed(role, &ask.engine, &ask.scope)).then(|| {
        format!(
            "{} {} may not have {} for {}",
            if role == users::Role::Operator {
                "an"
            } else {
                "a"
            },
            role.as_str(),
            ask.scope,
            ask.engine
        )
    })
}

/// A token's answer: `{ok, token, scope, aud, iat, exp, jti}`.
fn answer(tok: &str, c: &token::Claims) -> Value {
    json!({
        "ok": true,
        "token": tok,
        "scope": c.scope.as_string(),
        "aud": {"engine": c.engine, "machine": c.machine},
        "iat": c.iat,
        "exp": c.exp,
        "jti": c.jti,
    })
}

impl State {
    /// `POST /api/v1/token` for `user` with `role` (a session: no token presented),
    /// through the one operation `POST /api/token` takes too
    /// ([`crate::site_api::engine_token`]).
    pub(super) fn token_request(&self, body: &[u8], user: &str, role: users::Role) -> Response {
        let v: Value = serde_json::from_slice(body).unwrap_or_default();
        let who = crate::site_api::TokenCaller {
            sub: user,
            role,
            token_left: None,
        };
        match crate::site_api::engine_token(&self.authority, self.settings.store(), &who, &v) {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => e.lan(),
        }
    }

    /// Signs a token for `user` as asked (the role already checked): its answer.
    pub(super) fn issue(&self, user: &str, ask: &Ask) -> Result<Value, String> {
        issue_on(&self.authority, self.settings.store(), user, ask)
    }

    /// Withdraws `user`'s tokens issued until now ([`withdraw_on`]). `Err` (also logged):
    /// not written, the tokens still good.
    pub(super) fn withdraw_tokens(&self, user: &str) -> Result<(), String> {
        withdraw_on(&self.authority, &self.dir, user).inspect_err(|e| {
            self.log(&format!("panel: {user}'s tokens not withdrawn: {e}"));
        })
    }
}

/// The named API keys' file (beside the users): their ids, names, audiences and scopes,
/// never the keys themselves (shown once, when made).
impl State {
    fn api_keys_path(&self) -> std::path::PathBuf {
        self.dir.join(API_KEYS_FILE)
    }

    /// The named API keys ([`api_keys_in`]).
    fn api_keys_checked(&self) -> Result<Vec<Value>, String> {
        api_keys_in(&self.dir)
    }

    /// The application's link API key (`IDN_API_KEY`, else `<dir>/api.key`, [`crate::link::api_key`])
    /// as the key list shows it beside the named keys, when there is one: `{id: "link",
    /// name: "IDN_API_KEY", kind: "link", aud: {engine: "*"}, scope: "admin", revoked:
    /// false, revocable: false}`. Never the key; it ends when the variable or the file is
    /// changed, not here. Its callers are audited as `key:link`.
    pub(super) fn link_key_entry(&self) -> Option<Value> {
        let from_env =
            idn_common::switches::value("IDN_API_KEY").is_some_and(|k| !k.trim().is_empty());
        let file = self.dir.join("api.key");
        if !from_env && !file.is_file() {
            return None;
        }
        let created = (!from_env)
            .then(|| std::fs::metadata(&file).and_then(|m| m.modified()).ok())
            .flatten()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs());
        Some(json!({
            "id": "link", "name": "IDN_API_KEY", "kind": "link",
            "aud": {"engine": "*", "machine": null}, "scope": "admin",
            "created": created, "expires": null, "by": if from_env { "environment" } else { "api.key" },
            "revoked": false, "revocable": false, "last_used": null,
        }))
    }

    /// [`api_keys_checked`](Self::api_keys_checked) for showing: none when it can't be
    /// read (said in the log).
    pub(super) fn api_keys(&self) -> Vec<Value> {
        self.api_keys_checked().unwrap_or_else(|e| {
            self.log(&format!("panel: the API keys: {e}"));
            Vec::new()
        })
    }

    fn store_api_keys(&self, list: &[Value]) -> Result<(), String> {
        let data = serde_json::to_vec_pretty(list).map_err(|e| e.to_string())?;
        idn_common::fsutil::write_private(&self.api_keys_path(), &data)
            .map_err(|e| format!("saving the API keys: {e}"))?;
        crate::files::changed(&self.dir);
        Ok(())
    }

    /// `POST /api/v1/api_key {name, aud: {engine, machine?}, scope}` (admin): a named,
    /// long-lived key (Stream Deck, Companion); the key in the answer
    /// only.
    pub(super) fn api_key_new(&self, v: &Value, by: &str) -> Result<Value, String> {
        let name = v["name"].as_str().map(str::trim).unwrap_or("");
        if name.is_empty() || name.chars().count() > 60 {
            return Err("name: 1 to 60 characters".into());
        }
        let ask = Ask::parse(&json!({"aud": v["aud"], "scope": v["scope"]}))?;
        let life = match &v["days"] {
            Value::Null => token::MAX_KEY_LIFE,
            d => {
                d.as_u64()
                    .filter(|d| (1..=3650).contains(d))
                    .ok_or("days: 1 to 3650")?
                    * 86_400
            }
        };
        let now = idn_common::epoch::secs();
        let _one = self.keys_lock.lock_ok();
        let mut list = self.api_keys_checked()?;
        // Keys past their life are gone for good (revoked or not): dropped from the list.
        list.retain(|k| key_holds(k, now));
        if list.iter().filter(|k| k["revoked"] != true).count() >= MAX_API_KEYS {
            return Err(format!("at most {MAX_API_KEYS} API keys"));
        }
        let id = idn_open_protocol::random::token_hex(6);
        let (tok, c) = self
            .authority
            .issue_key(
                &id,
                name,
                &ask.engine,
                &ask.machine,
                ask.scope.clone(),
                life,
            )
            .map_err(|e| e.to_string())?;
        list.push(json!({
            "id": id, "name": name,
            "aud": {"engine": c.engine, "machine": c.machine},
            "scope": c.scope.as_string(), "created": c.iat, "expires": c.exp, "by": by,
            "revoked": false, "last_used": null,
        }));
        self.store_api_keys(&list)?;
        Ok(
            json!({"ok": true, "id": id, "key": tok, "scope": c.scope.as_string(),
                  "aud": {"engine": c.engine, "machine": c.machine}}),
        )
    }

    /// `POST /api/v1/api_key_revoke {id}` (admin): the key stops at once on every machine.
    pub(super) fn api_key_revoke(&self, v: &Value) -> Result<(), String> {
        let id = v["id"].as_str().unwrap_or("");
        let _one = self.keys_lock.lock_ok();
        let mut list = self.api_keys_checked()?;
        // (One listed as revoked that isn't stopped can be revoked again: it answered
        // "no API key" while the key went on working; bug run 2026-12.)
        let i = list
            .iter()
            .position(|k| {
                k["id"] == id && (k["revoked"] != true || !key_stopped(&self.authority, id))
            })
            .ok_or(format!("no API key {id:?}"))?;
        let before = list[i].clone();
        list[i]["revoked"] = json!(true);
        list[i]["revoked_at"] = json!(idn_common::epoch::secs());
        // The list saved first: its "not before" is kept from pruning only while the list
        // says revoked (`revoked_key_options`), so one set with the list unsaved would be
        // dropped later and the key work again.
        self.store_api_keys(&list)?;
        // (Its "not before" a second on: a key made in the same second, its `iat` that
        // second, stopped too. A key is never issued again under its id.)
        if let Err(e) = self.authority.set_option(
            &OptionScope::Site,
            &token::not_before_key(&format!("key:{id}")),
            &(idn_common::epoch::secs() + 1).to_string(),
        ) {
            // Not stopped: listed as not revoked again, so a retry finds it.
            list[i] = before;
            return Err(match self.store_api_keys(&list) {
                Ok(()) => format!("the key isn't stopped ({e}): revoke it again"),
                Err(u) => format!("the key isn't stopped ({e}), though listed as revoked ({u})"),
            });
        }
        Ok(())
    }

    /// A machine asked for its newest release (idn-node.md §N.42): answered through its
    /// settings, `update_available` (empty: none for its product and track).
    pub(super) fn answer_update_check(&self, fp: &str, product: &str) {
        let track = crate::updates::machine_track(&self.authority, fp);
        let v = self.updates.newest_for(product, &track).unwrap_or_default();
        let _ = self.authority.set_node(
            fp,
            &[("update_available", v.as_str())],
            std::time::Duration::from_secs(5),
        );
    }

    /// A named API key used on `machine` (idn-node.md §N.42): its `last_used` (seconds
    /// since 1970) and `last_machine`.
    pub(super) fn key_used(&self, id: &str, machine: &str) {
        let _one = self.keys_lock.lock_ok();
        let Ok(mut list) = self.api_keys_checked() else {
            return;
        };
        let Some(k) = list.iter_mut().find(|k| k["id"] == id) else {
            return;
        };
        k["last_used"] = json!(idn_common::epoch::secs());
        k["last_machine"] = json!(machine);
        let _ = self.store_api_keys(&list);
    }
}

impl SiteManagerPanel {
    /// A token for `user` of the host's own (the host's users and roles: no role checked
    /// here; the host asks for the scope its user may have): `{aud: {engine, machine?},
    /// scope, ttl_s?}` as `POST /api/v1/token` takes it. Written in the audit as the
    /// host's.
    pub fn issue_token(&self, user: &str, ask: &Value) -> Result<Value, String> {
        self.issue_token_for(user, &crate::host_api::Caller::default(), ask)
    }

    /// [`issue_token`](Self::issue_token), audited with whom the host asked for
    /// (`caller`: their address and client).
    pub fn issue_token_for(
        &self,
        user: &str,
        caller: &crate::host_api::Caller,
        ask: &Value,
    ) -> Result<Value, String> {
        let r = match host_name_error(user) {
            Some(why) => Err(why),
            None => Ask::parse(ask).and_then(|a| self.state.issue(user, &a)),
        };
        self.state.users.audit_store().write(
            user,
            &caller.address,
            &caller.client,
            "token (host)",
            ask,
            r.as_ref().err().map(String::as_str),
        );
        r
    }

    /// Withdraws `user`'s tokens issued until now (a host's user removed or changed);
    /// `Err`: not written, the tokens still good.
    pub fn withdraw_tokens(&self, user: &str) -> Result<(), String> {
        self.state.withdraw_tokens(user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An authority and the site's store in a folder of their own, as a Site Manager's.
    fn site_in(dir: &std::path::Path) -> (idn_authority::Authority, idn_store::Store) {
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap();
        let store = idn_store::Store::open_redb(&dir.join("site.redb")).unwrap();
        (a, store)
    }

    /// Claims for `sub` issued `ago` seconds ago, living `ttl`.
    fn claims_of(a: &idn_authority::Authority, sub: &str, ago: u64, ttl: u64) -> token::Claims {
        token::Claims::new(
            &a.site_id(),
            sub,
            sub,
            "desk",
            "*",
            Scope::Control,
            idn_common::epoch::secs() - ago,
            ttl,
        )
        .unwrap()
    }

    /// What is issued is recorded (never the token), each with what the command line
    /// shows; the expired ones go at the next issue.
    #[test]
    fn the_record_lists_what_was_issued_and_drops_the_expired() {
        let dir = idn_common::testing::TempDir::new("sm-issued-record");
        let (a, store) = site_in(&dir);
        let old = claims_of(&a, "ann", 20_000, 3600);
        record_issue(&store, &old).unwrap();
        assert_eq!(issued_in(&store).unwrap().len(), 1);
        // Through the one issue: recorded with its answer's id.
        let ask =
            Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read", "ttl_s": 600})).unwrap();
        let got = issue_on(&a, &store, "bob", &ask).unwrap();
        let all = issued_in(&store).unwrap();
        assert_eq!(all.len(), 1, "the expired one dropped at this issue");
        let t = &all[0];
        assert_eq!(t.jti, got["jti"].as_str().unwrap());
        assert_eq!(
            (
                t.sub.as_str(),
                t.engine.as_str(),
                t.machine.as_str(),
                t.scope.as_str()
            ),
            ("bob", "desk", "*", "read")
        );
        assert_eq!(
            (t.iat, t.exp),
            (got["iat"].as_u64().unwrap(), got["exp"].as_u64().unwrap())
        );
        // Never the token itself.
        let rows = store.read(|r| r.range(ISSUED, .., 10)).unwrap();
        let tok = got["token"].as_str().unwrap();
        assert!(
            rows.iter()
                .all(|(_, v)| !String::from_utf8_lossy(v).contains(tok))
        );
        // One that ends now (within the skew) is still live, and kept.
        let edge = claims_of(&a, "cy", 3600, 3600);
        record_issue(&store, &edge).unwrap();
        record_issue(&store, &claims_of(&a, "dee", 0, 60)).unwrap();
        assert!(issued_in(&store).unwrap().iter().any(|t| t.jti == edge.jti));
    }

    /// One user issuing many can't push other people's tokens out of the record: past
    /// their share, or with the record full, their own that end soonest go; only a user
    /// with none other there pushes out the soonest ending of anyone's (bug run 2026-12b
    /// B6). The share as a setting: its range.
    #[test]
    fn one_user_cannot_push_others_out_of_the_record() {
        let dir = idn_common::testing::TempDir::new("sm-issued-per-user");
        let (a, store) = site_in(&dir);
        let subs = |s: &str| -> Vec<u64> {
            issued_in(&store)
                .unwrap()
                .into_iter()
                .filter(|t| t.sub == s)
                .map(|t| t.exp)
                .collect()
        };
        // Ann's and Bob's, ending soon.
        let ann = claims_of(&a, "ann", 0, 100);
        let bob = claims_of(&a, "bob", 0, 110);
        record_issue_within(&store, &ann, 3, 6).unwrap();
        record_issue_within(&store, &bob, 3, 6).unwrap();
        // Mallory issues many that end later: past her share of 3, her own soonest go.
        let mut hers = Vec::new();
        for i in 0..10 {
            let m = claims_of(&a, "mallory", 0, 1000 + i);
            record_issue_within(&store, &m, 3, 6).unwrap();
            assert!(
                subs("mallory").contains(&m.exp),
                "the one just issued is kept"
            );
            hers.push(m.exp);
        }
        assert_eq!(subs("mallory"), hers[7..].to_vec(), "her latest three");
        assert_eq!(subs("ann").len() + subs("bob").len(), 2, "the others kept");
        // The record full of other people's (each within their share): the newcomer's own
        // go first, and only one with none other there pushes out the soonest of anyone's.
        record_issue_within(&store, &claims_of(&a, "cy", 0, 500), 3, 6).unwrap();
        assert_eq!(issued_in(&store).unwrap().len(), 6);
        let cy = claims_of(&a, "cy", 0, 600);
        record_issue_within(&store, &cy, 3, 6).unwrap();
        assert_eq!(subs("cy"), vec![cy.exp], "cy's own went first");
        assert_eq!(subs("ann").len(), 1, "ann's kept");
        record_issue_within(&store, &claims_of(&a, "dee", 0, 700), 3, 6).unwrap();
        assert!(
            subs("ann").is_empty(),
            "the soonest ending of anyone's, dee having no other"
        );
        assert_eq!((subs("bob").len(), subs("dee").len()), (1, 1));
        assert_eq!(issued_in(&store).unwrap().len(), 6);
        // The share's setting: its default, and its range.
        assert!(PER_USER_RANGE.contains(&PER_USER));
        assert!(PER_USER_RANGE.end() <= &MAX_ISSUED);
    }

    /// The listing leaves out the expired, the withdrawn (the user's "not before"), the
    /// revoked (their marks) and those waiting to be revoked; one user's only when asked.
    #[test]
    fn the_listing_leaves_out_withdrawn_and_revoked_tokens() {
        let dir = idn_common::testing::TempDir::new("sm-issued-live");
        let (a, _store) = site_in(&dir);
        let now = idn_common::epoch::secs();
        let rec = |c: &token::Claims| IssuedToken::of(c);
        let live = claims_of(&a, "ann", 10, 3600);
        let gone = claims_of(&a, "ann", 20_000, 3600);
        let revoked = claims_of(&a, "ann", 10, 3600);
        let waiting = claims_of(&a, "ann", 10, 3600);
        let bobs = claims_of(&a, "bob", 100, 3600);
        let carls = claims_of(&a, "carl", 10, 3600);
        let mut opts = idn_open_protocol::trust::SiteOptions::default();
        opts.set(
            &OptionScope::Site,
            &token::revoked_key(&revoked.jti),
            &revoked.exp.to_string(),
            "",
        )
        .unwrap();
        // Bob's tokens withdrawn after his was issued.
        opts.set(
            &OptionScope::Site,
            &token::not_before_key("bob"),
            &(now - 50).to_string(),
            "",
        )
        .unwrap();
        let pending: std::collections::BTreeMap<String, u64> =
            [(waiting.jti.clone(), waiting.exp)].into();
        let all: Vec<IssuedToken> = [&live, &gone, &revoked, &waiting, &bobs, &carls]
            .into_iter()
            .map(rec)
            .collect();
        let ids = |v: Vec<IssuedToken>| v.into_iter().map(|t| t.jti).collect::<Vec<_>>();
        assert_eq!(
            ids(live_among(all.clone(), &opts, &pending, None, now)),
            vec![live.jti.clone(), carls.jti.clone()]
        );
        assert_eq!(
            ids(live_among(all, &opts, &pending, Some("ann"), now)),
            vec![live.jti.clone()]
        );
    }

    /// Ids chosen at the command line: an unknown, expired, malformed or other user's id
    /// refused before anything is written; known ones marked, and at the start revoked
    /// once (the site's own check refuses them then; the same user's other token goes on),
    /// the file gone; a mark that can't be set keeps the file for the next start.
    #[test]
    fn chosen_tokens_are_revoked_once_at_the_start() {
        let dir = idn_common::testing::TempDir::new("sm-revoke-pending");
        let (a, store) = site_in(&dir);
        let users = crate::users::Users::new(&dir);
        let ask = Ask::parse(&json!({"aud": {"engine": SITE_API}, "scope": "read"})).unwrap();
        let one = issue_on(&a, &store, "ann", &ask).unwrap();
        let two = issue_on(&a, &store, "ann", &ask).unwrap();
        let admins = issue_on(&a, &store, crate::users::ADMIN, &ask).unwrap();
        let old = claims_of(&a, "ann", 20_000, 3600);
        // (Recorded by hand, after the issues: kept until the next one.)
        store
            .write(|w| {
                w.insert(
                    ISSUED,
                    issued_key(old.exp, &old.jti).as_str(),
                    serde_json::to_vec(&IssuedToken::of(&old))
                        .unwrap()
                        .as_slice(),
                )
            })
            .unwrap();
        let jti = |v: &Value| v["jti"].as_str().unwrap().to_owned();
        let tok = |v: &Value| v["token"].as_str().unwrap().to_owned();
        assert!(verify_site_token(&a, &users, &tok(&one), SITE_API).is_ok());
        // The command line opens the store only while the Site Manager holds it closed.
        assert!(live_tokens_stopped(&dir, None).is_err(), "held open");
        drop(store);
        let listed = live_tokens_stopped(&dir, None).unwrap();
        assert_eq!(listed.len(), 3, "the expired one isn't listed");
        assert_eq!(
            live_tokens_stopped(&dir, Some(crate::users::ADMIN))
                .unwrap()
                .len(),
            1
        );
        let pending_file = dir.join(REVOKE_PENDING_FILE);
        for bad in [
            vec!["0123456789abcdef".to_owned()],
            vec![jti(&one), "not-an-id".to_owned()],
            vec![old.jti.clone()],
        ] {
            assert!(revoke_tokens_stopped(&dir, &bad, None).is_err(), "{bad:?}");
            assert!(!pending_file.exists(), "nothing written for {bad:?}");
        }
        assert!(chosen_tokens(&dir, &[jti(&one)], Some(crate::users::ADMIN)).is_err());
        // Upper case taken; marked, not yet revoked.
        let picked = revoke_tokens_stopped(&dir, &[jti(&one).to_uppercase()], None).unwrap();
        assert_eq!(picked.len(), 1);
        assert!(pending_file.exists());
        let listed = live_tokens_stopped(&dir, Some("ann")).unwrap();
        assert_eq!(listed.len(), 1, "waiting: no longer listed");
        assert!(verify_site_token(&a, &users, &tok(&one), SITE_API).is_ok());
        // The next start: revoked, once.
        assert_eq!(apply_pending_revokes(&a, &dir), Ok(1));
        assert!(!pending_file.exists());
        assert_eq!(apply_pending_revokes(&a, &dir), Ok(0), "once");
        assert!(token::revoked(&a.options(), "", &jti(&one)));
        assert!(verify_site_token(&a, &users, &tok(&one), SITE_API).is_err());
        assert!(verify_site_token(&a, &users, &tok(&two), SITE_API).is_ok());
        assert!(verify_site_token(&a, &users, &tok(&admins), SITE_API).is_ok());
        // A file whose marks can't all be set stays (the good ones set meanwhile).
        let mut odd = std::collections::BTreeMap::new();
        odd.insert(jti(&two), two["exp"].as_u64().unwrap());
        odd.insert("NOT AN ID".to_owned(), two["exp"].as_u64().unwrap());
        std::fs::write(&pending_file, serde_json::to_vec(&odd).unwrap()).unwrap();
        assert!(apply_pending_revokes(&a, &dir).is_err());
        assert!(pending_file.exists(), "kept for the next start");
        assert!(token::revoked(&a.options(), "", &jti(&two)));
        // One that can't be read stays too, and nothing is added to it.
        std::fs::write(&pending_file, b"{not json").unwrap();
        assert!(apply_pending_revokes(&a, &dir).is_err());
        assert!(revoke_pending(&dir, &picked).is_err());
        assert_eq!(std::fs::read(&pending_file).unwrap(), b"{not json");
    }

    /// A revoke mark is dropped with the stale "not before"s only once it stops nothing
    /// (its value, the token's expiry, past by twice the clock difference).
    #[test]
    fn a_revoke_mark_goes_once_it_stops_nothing() {
        let dir = idn_common::testing::TempDir::new("sm-revoke-stale");
        let (a, _store) = site_in(&dir);
        let now = idn_common::epoch::secs();
        let (live, stale) = ("00000000000000aa", "00000000000000bb");
        let edge = "00000000000000cc";
        for (id, exp) in [
            (live, now + 600),
            (stale, now - 2 * token::SKEW - 1),
            (edge, now - 2 * token::SKEW + 30),
        ] {
            a.set_option(
                &OptionScope::Site,
                &token::revoked_key(id),
                &exp.to_string(),
            )
            .unwrap();
        }
        withdraw_on(&a, &dir, "someone").unwrap();
        let o = a.options().for_device("");
        assert!(o.get(&token::revoked_key(live)).is_some());
        assert!(o.get(&token::revoked_key(edge)).is_some(), "not yet");
        assert!(o.get(&token::revoked_key(stale)).is_none());
        let t = 1_800_000_000;
        assert!(!revoked_mark_stale(t - 2 * token::SKEW, t));
        assert!(revoked_mark_stale(t - 2 * token::SKEW - 1, t));
    }

    #[test]
    fn times_read_for_people() {
        assert_eq!(utc_text(0), "1970-01-01 00:00 UTC");
        assert_eq!(utc_text(1_795_000_000), "2026-11-18 11:06 UTC");
        assert_eq!(utc_text(951_782_400), "2000-02-29 00:00 UTC");
        assert!(is_token_id("0123456789abcdef"));
        assert!(!is_token_id("0123456789ABCDEF") && !is_token_id("0123") && !is_token_id(""));
    }

    #[test]
    fn a_key_listed_as_revoked_is_stopped_at_start() {
        let dir = idn_common::testing::TempDir::new("sm-key-mend");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap();
        let now = idn_common::epoch::secs();
        // As a backup from between a revoke's two writes holds them: the list says
        // revoked, the store has no "not before". A live key and an expired one beside.
        let list = json!([
            {"id": "k1", "created": now - 10, "revoked": true, "revoked_at": now - 5},
            {"id": "k2", "created": now - 10},
            {"id": "k3", "created": 1, "expires": 2, "revoked": true},
        ]);
        std::fs::write(dir.join(API_KEYS_FILE), list.to_string()).unwrap();
        assert!(!key_stopped(&a, "k1"));
        assert_eq!(mend_revoked_keys(&a, &dir), Ok(1));
        assert!(key_stopped(&a, "k1"));
        assert!(!key_stopped(&a, "k2"), "a key in use is left alone");
        assert!(!key_stopped(&a, "k3"), "an expired key needs no stop");
        assert_eq!(mend_revoked_keys(&a, &dir), Ok(0), "once");
    }

    /// A revoked key's "not before" is kept while its tokens are still taken: to its end
    /// and the clock skew past it, not only to its end (bug run 2026-12).
    #[test]
    fn a_revoked_keys_stop_outlasts_its_end_by_the_skew() {
        let dir = idn_common::testing::TempDir::new("sm-key-skew");
        std::fs::create_dir_all(dir.path()).unwrap();
        let now = idn_common::epoch::secs();
        let list = json!([
            {"id": "k1", "created": 1, "expires": now - token::SKEW / 2, "revoked": true},
            {"id": "k2", "created": 1, "expires": now - token::SKEW - 1, "revoked": true},
        ]);
        std::fs::write(dir.join(API_KEYS_FILE), list.to_string()).unwrap();
        let keep = revoked_key_options(&dir).unwrap();
        assert!(
            keep.contains(&token::not_before_key("key:k1")),
            "within the skew"
        );
        assert!(!keep.contains(&token::not_before_key("key:k2")), "past it");
    }

    /// After a restore that didn't keep them, every person's tokens issued until the next
    /// start are refused from then on, once; API keys are not touched by it, and a restore
    /// that kept them withdraws nothing.
    #[test]
    fn a_restores_login_tokens_are_switched_off_at_the_next_start() {
        let dir = idn_common::testing::TempDir::new("sm-logins-restore");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap();
        let nb = |user: &str| token::not_before(&a.options(), "", user);
        assert_eq!(
            switch_off_logins(&a, &dir),
            Ok(false),
            "no restore: nothing"
        );
        assert_eq!(nb("ann"), None);
        // What the person restoring chose, as the note's words.
        assert_eq!(restore_note(false, false), "");
        let both = restore_note(true, true);
        assert!(note_has(&both, KEEP_API_KEYS) && note_has(&both, KEEP_LOGIN_TOKENS));
        assert!(!note_has(&restore_note(true, false), KEEP_LOGIN_TOKENS));
        assert!(!note_has(&restore_note(false, true), KEEP_API_KEYS));
        let now = idn_common::epoch::secs();
        mark_logins_off(&dir).unwrap();
        assert_eq!(switch_off_logins(&a, &dir), Ok(true));
        assert!(nb("ann").is_some_and(|t| t > now), "every person's");
        assert!(nb(crate::users::ADMIN).is_some_and(|t| t > now));
        assert_eq!(nb("key:k1"), None, "not an API key's");
        assert_eq!(switch_off_logins(&a, &dir), Ok(false), "once");
        // A person's own, later one still counts.
        a.set_option(
            &OptionScope::Site,
            &token::not_before_key("ann"),
            &(now + 500).to_string(),
        )
        .unwrap();
        assert_eq!(nb("ann"), Some(now + 500));
    }

    /// After a restore the backup's working keys are listed as revoked, and the next
    /// start stops each: one revoked after the backup was made doesn't work again.
    #[test]
    fn a_restores_api_keys_are_switched_off() {
        let dir = idn_common::testing::TempDir::new("sm-key-restore");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap();
        assert_eq!(switch_off_api_keys(&dir).unwrap(), 0, "no list: nothing");
        let now = idn_common::epoch::secs();
        let list = json!([
            {"id": "k1", "created": now - 10, "revoked": false},
            {"id": "k2", "created": now - 10, "revoked": true, "revoked_at": now - 5},
            {"id": "k3", "created": now - 10},
        ]);
        std::fs::write(dir.join(API_KEYS_FILE), list.to_string()).unwrap();
        assert_eq!(switch_off_api_keys(&dir).unwrap(), 2);
        assert_eq!(switch_off_api_keys(&dir).unwrap(), 0, "once");
        let list = api_keys_in(&dir).unwrap();
        assert!(list.iter().all(|k| k["revoked"] == true));
        assert_eq!(list[0]["revoked_by"], "restore");
        assert_eq!(
            list[1]["revoked_at"],
            now - 5,
            "one revoked before is as it was"
        );
        assert_eq!(mend_revoked_keys(&a, &dir), Ok(3));
        assert!(key_stopped(&a, "k1") && key_stopped(&a, "k3"));
    }

    #[test]
    fn roles_get_the_scopes_they_may_have() {
        use users::Role::*;
        let bus = Scope::Bus("aux:5".into());
        for (role, engine, scope, ok) in [
            (Viewer, "desk", &Scope::Read, true),
            (Viewer, "desk", &Scope::Control, false),
            (Viewer, "desk", &bus, false),
            (Operator, "desk", &Scope::Control, true),
            (Operator, "desk", &bus, true),
            (Operator, "switcher", &Scope::Control, true),
            (Operator, "node", &Scope::Read, true),
            (Operator, "node", &Scope::Control, false),
            (Admin, "node", &Scope::Control, true),
            // A program's engine: read for an operator, control for admins only.
            (Operator, "app:hostapp", &Scope::Read, true),
            (Operator, "app:hostapp", &Scope::Control, false),
            (Admin, "app:hostapp", &Scope::Control, true),
            // Voice's sign-in: read is enough, and any role may have it.
            (Viewer, VOICE_APP, &Scope::Read, true),
            (Operator, VOICE_APP, &Scope::Read, true),
            (Viewer, VOICE_APP, &Scope::Control, false),
            // ... and control, an operator's own role in Voice (never more).
            (Operator, VOICE_APP, &Scope::Control, true),
            (Operator, VOICE_APP, &Scope::Iem("m1".into()), false),
            (Admin, VOICE_APP, &Scope::Control, true),
        ] {
            assert_eq!(
                allowed(role, engine, scope),
                ok,
                "{role:?} {engine} {scope}"
            );
        }
        assert!(Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read"})).is_ok());
        assert!(Ask::parse(&json!({"aud": {"engine": VOICE_APP}, "scope": "read"})).is_ok());
        assert_eq!(
            Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read"}))
                .unwrap()
                .machine,
            "*"
        );
        assert!(Ask::parse(&json!({"aud": {"engine": "mixer"}, "scope": "read"})).is_err());
        assert!(Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "all"})).is_err());
        assert!(
            Ask::parse(&json!({"aud": {"engine": "desk"}, "scope": "read", "ttl_s": 43201}))
                .is_err(),
            "over 12 hours"
        );
    }

    /// Names a host issues tokens for: a device's, a phone's, a site user's; never one of
    /// Voice's own (a handset's, a guest's, a program's), a key's, the API key's, nor an
    /// empty, overlong or control-character one.
    #[test]
    fn host_names_are_not_voices_own() {
        for ok in [
            "phone:alice",
            "app:pc1",
            "ann",
            "dan.smith@example",
            "Ann Lee",
        ] {
            assert_eq!(host_name_error(ok), None, "{ok}");
        }
        for bad in [
            "",
            " ann",
            "ann ",
            "a\nb",
            "a\u{7f}b",
            "key:ab12",
            "handset:7",
            "driver:D1",
            "Ann (guest)",
            "Stage (feed)",
            "Voice Crew (source)",
            "key:link",
        ] {
            assert!(host_name_error(bad).is_some(), "{bad:?}");
        }
        assert!(host_name_error(&"x".repeat(MAX_HOST_NAME)).is_none());
        assert!(host_name_error(&"x".repeat(MAX_HOST_NAME + 1)).is_some());
    }

    /// With the built-in database the marks stay the folder's: no notes are read, and the
    /// command line opens no database beside the Site Manager.
    #[test]
    fn with_the_built_in_database_the_marks_stay_in_the_folder() {
        let dir = idn_common::testing::TempDir::new("sm-revoke-notes-redb");
        let (a, store) = site_in(&dir);
        assert_eq!(apply_revoke_notes(&a, &store), Ok(0));
        let c = claims_of(&a, "ann", 10, 3600);
        mark_pending(None, &dir, &[IssuedToken::of(&c)]).unwrap();
        assert!(dir.join(REVOKE_PENDING_FILE).exists());
        assert!(pending_of(&store, &dir).unwrap().contains_key(&c.jti));
        assert!(store.notes("").unwrap().is_empty());
        if !idn_store::Backend::env_is_postgres() {
            assert!(store_beside(&dir, "the login tokens").unwrap().is_none());
        }
    }

    /// With the state in Postgres (`IDN_TEST_POSTGRES` naming a database to test in; a
    /// schema of its own, dropped after): the command line, beside a running Site Manager,
    /// chooses among its recorded tokens and leaves its marks as notes; the Site Manager
    /// revokes the tokens and puts a password reset, made in another folder, into its own
    /// with the choice; each note taken once.
    #[cfg(feature = "postgres")]
    #[test]
    fn beside_a_postgres_store_the_marks_reach_the_site_manager() {
        let Some(url) = idn_common::switches::value("IDN_TEST_POSTGRES") else {
            return;
        };
        let schema = format!("idn_sm_test_{}", idn_open_protocol::random::token_hex(6));
        let cfg = idn_store::PgConfig::new(&url, &schema)
            .unwrap()
            .migrate(true);
        let owner = idn_store::Store::open_postgres(&cfg).unwrap();
        let dir = idn_common::testing::TempDir::new("sm-pg-notes");
        let a = idn_authority::Authority::open(idn_authority::AuthorityConfig {
            state_dir: dir.to_path_buf(),
            passphrase: None,
        })
        .unwrap();
        let c = claims_of(&a, crate::users::ADMIN, 10, 3600);
        record_issue(&owner, &c).unwrap();
        let beside =
            idn_store::Store::open_beside(&idn_store::Backend::Postgres(cfg.clone())).unwrap();
        let picks = chosen_in(&beside, &[c.jti.clone()], Some(crate::users::ADMIN)).unwrap();
        mark_pending(Some(&beside), &dir, &picks).unwrap();
        assert!(
            !dir.join(REVOKE_PENDING_FILE).exists(),
            "in the database, not the folder"
        );
        assert!(pending_of(&beside, &dir).unwrap().contains_key(&c.jti));
        assert_eq!(apply_revoke_notes(&a, &owner), Ok(1));
        assert!(token::revoked(&a.options(), "", &c.jti));
        assert!(pending_of(&beside, &dir).unwrap().is_empty(), "taken");
        // A note that never names a token: dropped, and said.
        beside.set_note(&format!("{REVOKE_NOTE}nope"), "1").unwrap();
        assert!(apply_revoke_notes(&a, &owner).is_err());
        assert!(owner.notes(REVOKE_NOTE).unwrap().is_empty());
        // A password reset made in the command line's own folder, tokens withdrawn.
        let cli = idn_common::testing::TempDir::new("sm-pg-notes-cli");
        crate::password_chosen(&cli, Some(&beside), "a-new-password", false).unwrap();
        assert!(crate::take_password_note(&owner, &dir).unwrap());
        assert!(
            crate::site_password_hash(&dir)
                .is_some_and(|h| idn_web::verify_password(&h, "a-new-password"))
        );
        assert!(dir.join(crate::ADMIN_TOKENS_CHOICE).exists());
        assert!(!crate::admin_tokens_kept(&dir), "the choice: remove");
        assert_eq!(
            crate::site_password_hash(&dir),
            crate::site_password_hash(&cli),
            "one hash in both"
        );
        assert!(!crate::take_password_note(&owner, &dir).unwrap(), "taken");
        // Made in the Site Manager's own folder: only taken, nothing written again.
        crate::password_chosen(&dir, Some(&beside), "another-password", true).unwrap();
        std::fs::remove_file(dir.join(crate::ADMIN_TOKENS_CHOICE)).unwrap();
        assert!(!crate::take_password_note(&owner, &dir).unwrap());
        assert!(!dir.join(crate::ADMIN_TOKENS_CHOICE).exists());
        assert!(owner.notes("").unwrap().is_empty());
        drop(beside);
        let _ = owner.drop_schema();
    }
}
