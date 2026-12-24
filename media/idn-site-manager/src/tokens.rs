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

mod issued;
mod keys;
mod revoke;
#[cfg(test)]
pub use issued::PER_USER;
use issued::*;
pub(crate) use issued::{ISSUED, live_among, per_user_from_env, record_issue, revoked_mark_stale};
pub use issued::{IssuedToken, MAX_ISSUED, is_token_id};
#[cfg(test)]
pub(crate) use keys::switch_off_logins;
use keys::*;
pub use keys::{
    KEEP_API_KEYS, KEEP_LOGIN_TOKENS, keep_api_keys_asked, keep_login_tokens_asked,
    mark_logins_off, restore_note, switch_off_api_keys,
};
pub(crate) use keys::{mend_revoked_keys, note_has, switch_off_logins_at_start};
#[cfg(test)]
use revoke::*;
pub(crate) use revoke::{
    REVOKE_NOTE, apply_pending_revokes, apply_revoke_notes, mark_pending, revoke_pending_at_start,
    say_revoke_notes, store_beside,
};
pub use revoke::{
    chosen_tokens, live_tokens_stopped, revoke_pending, revoke_tokens_stopped, token_lines,
    utc_text,
};

/// Named API keys a site holds at once (not revoked, not past their life).
pub const MAX_API_KEYS: usize = 500;

/// The longest name of a named API key, in characters.
pub const MAX_KEY_NAME: usize = 60;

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
/// only to its end let it work again for that minute.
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
/// (`handset:<id>`, `driver:<id>`, `person:<id>`, idn-voice.md §V.13.3).
pub const RESERVED_NAME_PREFIXES: &[&str] = &["key:", "handset:", "driver:", "person:"];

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

/// A token not taken is no sign-in, whatever is wrong with it; the users not read now, our
/// own fault.
impl From<Refused> for SiteError {
    fn from(e: Refused) -> SiteError {
        let code = match &e {
            Refused::Token(_) => Code::NotSignedIn,
            Refused::Unreadable(_) => Code::Internal,
        };
        code.why(e.to_string())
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
///
/// Its log line after the users' name ([`users::Users::log_name`]) when they have one.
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
                crate::link::server::log_as(
                    users.log_name(),
                    &format!(
                        "site manager: a token for {:?} not checked now: {e}",
                        claims.sub
                    ),
                );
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
/// too, as a revoked key's), a site option every machine gets. `Err`:
/// not written, the tokens still good.
pub(crate) fn withdraw_on(
    authority: &idn_authority::Authority,
    dir: &std::path::Path,
    user: &str,
) -> Result<(), SiteError> {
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
) -> Result<(), SiteError> {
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
) -> Result<(), SiteError> {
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
        .map_err(SiteError::from)
}

/// A token request's body: `{aud: {engine, machine?}, scope, ttl_s?}`.
pub(crate) struct Ask {
    pub engine: String,
    pub machine: String,
    pub scope: Scope,
    pub ttl: u64,
}

impl Ask {
    pub(crate) fn parse(v: &Value) -> Result<Ask, SiteError> {
        let engine = v["aud"]["engine"].as_str().unwrap_or("").to_owned();
        if !token::engine_ok(&engine) {
            return Err(format!(
                "aud.engine: one of {}, or app:<name> (a-z, 0-9, - _ .)",
                token::ENGINES.join(", ")
            )
            .into());
        }
        let machine = v["aud"]["machine"]
            .as_str()
            .filter(|m| !m.is_empty())
            .unwrap_or("*")
            .to_owned();
        // Voice and the Site Manager's own API take tokens for any machine only.
        if machine != "*" && (engine == VOICE_APP || engine == SITE_API) {
            return Err(format!("aud.machine: * for {engine}").into());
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
/// can't be recorded isn't given out. Its log lines after `log_name` when there is one.
pub(crate) fn issue_on(
    authority: &idn_authority::Authority,
    store: &idn_store::Store,
    user: &str,
    ask: &Ask,
    log_name: Option<&str>,
) -> Result<Value, SiteError> {
    if ask.machine != "*"
        && !authority
            .devices()
            .iter()
            .any(|d| d.fingerprint == ask.machine && !d.revoked)
    {
        return Err("aud.machine: a machine of the site (its fingerprint), or *".into());
    }
    let (tok, c) = authority.issue_token(
        user,
        user,
        &ask.engine,
        &ask.machine,
        ask.scope.clone(),
        ask.ttl,
    )?;
    record_issue(store, &c, log_name)
        .map_err(|e| Code::Internal.why(format!("the token wasn't recorded: {e}")))?;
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
        match crate::site_api::engine_token(
            &self.authority,
            self.settings.store(),
            &who,
            &v,
            self.log_name.as_deref(),
        ) {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => e.lan(),
        }
    }

    /// Signs a token for `user` as asked (the role already checked): its answer.
    pub(super) fn issue(&self, user: &str, ask: &Ask) -> Result<Value, SiteError> {
        issue_on(
            &self.authority,
            self.settings.store(),
            user,
            ask,
            self.log_name.as_deref(),
        )
    }

    /// Withdraws `user`'s tokens issued until now ([`withdraw_on`]). `Err` (also logged):
    /// not written, the tokens still good.
    pub(super) fn withdraw_tokens(&self, user: &str) -> Result<(), SiteError> {
        withdraw_on(&self.authority, &self.dir, user).inspect_err(|e| {
            self.log(&format!("panel: {user}'s tokens not withdrawn: {e}"));
        })
    }
}

impl SiteManagerPanel {
    /// A token for `user` of the host's own (the host's users and roles: no role checked
    /// here; the host asks for the scope its user may have): `{aud: {engine, machine?},
    /// scope, ttl_s?}` as `POST /api/v1/token` takes it. Written in the audit as the
    /// host's.
    pub fn issue_token(&self, user: &str, ask: &Value) -> Result<Value, SiteError> {
        self.issue_token_for(user, &crate::host_api::Caller::default(), ask)
    }

    /// [`issue_token`](Self::issue_token), audited with whom the host asked for
    /// (`caller`: their address and client).
    pub fn issue_token_for(
        &self,
        user: &str,
        caller: &crate::host_api::Caller,
        ask: &Value,
    ) -> Result<Value, SiteError> {
        let r = match host_name_error(user) {
            Some(why) => Err(why.into()),
            None => Ask::parse(ask).and_then(|a| self.state.issue(user, &a)),
        };
        self.state.users.audit_store().write(
            user,
            &caller.address,
            &caller.client,
            "token (host)",
            ask,
            r.as_ref().err().map(|e| e.text.as_str()),
        );
        r
    }

    /// Withdraws `user`'s tokens issued until now (a host's user removed or changed);
    /// `Err`: not written, the tokens still good.
    pub fn withdraw_tokens(&self, user: &str) -> Result<(), SiteError> {
        self.state.withdraw_tokens(user)
    }
}

#[cfg(test)]
mod tests;
