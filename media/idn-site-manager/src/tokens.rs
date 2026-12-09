//! Access tokens for the engines (idn-site-manager.md §SM.3.5): the Site Manager signs a token
//! for a logged-in user (`POST /api/v1/token`, the scopes their role allows) or for its
//! host (`host::Handle::issue_token`: the host program's own users), and withdraws a
//! user's tokens (their "not before", a site option every machine gets) when the user is
//! removed or their role or password changes.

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
/// withdrawn since (its "not before"). Its role:
/// - a named API key (`key:<id>`): its scope's (`read` a viewer, `control` an
///   administrator: an administrator made it);
/// - a user of the site: their role now, at most the token's (`read` a viewer, `control`
///   their own role);
/// - any other name (one a host program issued it for: a PC's, a phone's): a viewer for
///   `read`, an operator for `control`, never an administrator; not a name no host may
///   issue tokens for ([`host_name_error`]: one of Voice's own principals', a guest's, a
///   handset's), which is refused.
pub(crate) fn verify_site_token(
    a: &idn_open_protocol::trust::Authority,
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
        |u| token::not_before(&opts, "", u),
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
    authority: &idn_open_protocol::trust::Authority,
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
    authority: &idn_open_protocol::trust::Authority,
    dir: &std::path::Path,
    name: &str,
) -> Result<(), String> {
    withdraw_before(authority, dir, name, idn_common::epoch::secs())
}

/// The one withdrawal: `user`'s "not before" set to `at` (seconds since 1970), and the
/// "not before"s past any token's life dropped on the way (they stop nothing), but a
/// revoked API key's while the key would still hold (the keys' file in `dir`; unreadable:
/// none dropped).
fn withdraw_before(
    authority: &idn_open_protocol::trust::Authority,
    dir: &std::path::Path,
    user: &str,
    at: u64,
) -> Result<(), String> {
    let now = idn_common::epoch::secs();
    // A "not before" older than a token's longest life (and the skew) stops nothing.
    let stale = now.saturating_sub(token::MAX_LIFE + token::SKEW);
    if let Ok(keep) = revoked_key_options(dir) {
        for (scope, key, value) in authority.options().entries() {
            if scope == OptionScope::Site
                && key.starts_with(token::NOT_BEFORE_PREFIX)
                && !keep.contains(&key)
                && value.parse::<u64>().is_ok_and(|t| t < stale)
            {
                let _ = authority.unset_option(&OptionScope::Site, &key);
            }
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
/// before" of a revoked key is dropped meanwhile; bug review 3).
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
        .filter(|k| k["revoked"] == true && key_expires(k) > now)
        .filter_map(|k| k["id"].as_str())
        .map(|id| token::not_before_key(&format!("key:{id}")))
        .collect())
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
/// answer. A named machine must be one of the site's (not revoked).
pub(crate) fn issue_on(
    authority: &idn_open_protocol::trust::Authority,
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
        match crate::site_api::engine_token(&self.authority, &who, &v) {
            Ok(v) => Response::json(v.to_string()),
            Err(e) => e.lan(),
        }
    }

    /// Signs a token for `user` as asked (the role already checked): its answer.
    pub(super) fn issue(&self, user: &str, ask: &Ask) -> Result<Value, String> {
        issue_on(&self.authority, user, ask)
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
const API_KEYS_FILE: &str = "api_keys.json";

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
        list.retain(|k| key_expires(k) > now);
        if list.iter().filter(|k| k["revoked"] != true).count() >= MAX_API_KEYS {
            return Err(format!("at most {MAX_API_KEYS} API keys"));
        }
        let id = idn_open_protocol::random::token_hex(6);
        let (tok, c) = self
            .authority
            .issue_key_lasting(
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
        let i = list
            .iter()
            .position(|k| k["id"] == id && k["revoked"] != true)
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
}
