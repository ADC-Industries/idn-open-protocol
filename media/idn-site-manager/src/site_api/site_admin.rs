//! The site's own administration through the link's API (idn-site-manager.md §SM.11):
//! enrolment tokens (§SM.4.1), module settings pushed to machines (idn-node.md §N.44)
//! and the site's settings (the hold, §SM.6.3; unattended remote support, §SM.10.2).
//! Each operation is written once here: a handler checks its
//! caller's role, reads its request, calls one of these with the name the caller is
//! audited under, and writes the answer or [`ApiError`]. Their store commits run off the
//! runtime's workers ([`off_workers`]); their audit lines are written where the handler
//! ran, so they keep the request's address and client.

use super::ApiError;
use super::messages::off_workers;
use crate::link::server::SiteManager;
use std::collections::BTreeMap;
use std::time::Duration;

// --- Enrolment tokens (§SM.4.1) -----------------------------------------------------------

/// What a new enrolment token is asked for: the name and tags the machine gets, and how
/// many hours it is valid.
pub(crate) struct MintAsk {
    /// The name the machine gets (else its own).
    pub name: Option<String>,
    /// The tags the machine gets.
    pub tags: BTreeMap<String, String>,
    /// Hours the token is valid (24 when not given; at least 0.01, at most a year).
    pub hours: Option<f64>,
    /// The machine joins as waiting: an administrator admits it before it is a machine
    /// of the site.
    pub waiting: bool,
}

/// `POST /api/tokens {name?, tags?, hours?, waiting?}` (admins): an enrolment token minted
/// by `by`; audited `token.mint`. `{token, id, name, tags, expires_ms, waiting}`: the
/// token's text given this once. With `waiting`, the machine that joins with it only asks:
/// it is a machine of the site once an administrator admits it ([`token_decide`]). A site
/// with no address to give machines yet: 409. (Its token was minted all the same, and no
/// machine could join with it: it says where to go, and it said nowhere.)
pub(crate) async fn token_mint(
    sm: &SiteManager,
    ask: MintAsk,
    by: &str,
) -> Result<serde_json::Value, ApiError> {
    if sm.public_urls().is_empty() {
        return Err(ApiError::Conflict(
            "the site has no address to give machines: set its public URLs, or turn a tunnel on"
                .into(),
        ));
    }
    let hours = ask.hours.unwrap_or(24.0).clamp(0.01, 24.0 * 366.0);
    let MintAsk {
        name,
        tags,
        waiting,
        ..
    } = ask;
    let (text, rec) = off_workers(sm, move |sm| {
        let ttl = Duration::from_secs_f64(hours * 3600.0);
        if waiting {
            sm.mint_token_waiting(name, tags, ttl)
        } else {
            sm.mint_token(name, tags, ttl)
        }
    })
    .await?;
    sm.audit(
        by,
        "",
        "token.mint",
        serde_json::json!({ "id": rec.id, "name": rec.name, "tags": rec.tags,
            "expires_ms": rec.expires_ms, "waiting": rec.waiting }),
    );
    Ok(serde_json::json!({
        "token": text,
        "id": rec.id,
        "name": rec.name,
        "tags": rec.tags,
        "expires_ms": rec.expires_ms,
        "waiting": rec.waiting,
    }))
}

/// `GET /api/tokens` (admins): the enrolment tokens kept, never their secret:
/// `[{id, name, tags, created_ms, expires_ms, used_by, waiting, asked}]`; `asked`
/// (`{name, asked_ms, decision}`) is the request of the machine in `used_by` made with a
/// waiting token: `decision` null while it waits.
pub(crate) fn tokens_list(sm: &SiteManager) -> Result<Vec<serde_json::Value>, ApiError> {
    Ok(sm
        .tokens()?
        .into_iter()
        .map(|t| {
            serde_json::json!({
                "id": t.id, "name": t.name, "tags": t.tags, "created_ms": t.created_ms,
                "expires_ms": t.expires_ms, "used_by": t.used_by, "waiting": t.waiting,
                "asked": t.asked.as_ref().map(|a| serde_json::json!({
                    "name": a.name, "asked_ms": a.asked_ms, "decision": a.decision })),
            })
        })
        .collect())
}

/// `POST /api/tokens/{id}/admit` and `…/refuse` (admins): the machine waiting on token
/// `id` admitted or refused by `by`; audited `machine.admit` / `machine.refuse`. No
/// undecided request on that token: 404.
pub(crate) async fn token_decide(
    sm: &SiteManager,
    id: &str,
    admit: bool,
    by: &str,
) -> Result<(), ApiError> {
    let id2 = id.to_owned();
    let found = off_workers(sm, move |sm| {
        if admit {
            sm.admit_waiting(&id2)
        } else {
            sm.refuse_waiting(&id2)
        }
    })
    .await?;
    if !found {
        return Err(ApiError::NotFound(
            "no machine waiting on that token".into(),
        ));
    }
    let action = if admit {
        "machine.admit"
    } else {
        "machine.refuse"
    };
    sm.audit(by, "", action, serde_json::json!({ "id": id }));
    Ok(())
}

/// `DELETE /api/tokens/{id}` (admins): enrolment token `id` withdrawn by `by`; audited
/// `token.withdraw`. None so named: 404.
pub(crate) async fn token_withdraw(sm: &SiteManager, id: &str, by: &str) -> Result<(), ApiError> {
    let id2 = id.to_owned();
    if !off_workers(sm, move |sm| sm.revoke_token(&id2)).await? {
        return Err(ApiError::NotFound("no such token".into()));
    }
    sm.audit(by, "", "token.withdraw", serde_json::json!({ "id": id }));
    Ok(())
}

// --- Module settings (idn-node.md §N.44) ----------------------------------------------------

/// `GET /api/modules` (admins): every module file kept,
/// `[{scope, name, toml, json}]` (`json`: the TOML as JSON, null when it isn't valid).
pub(crate) fn modules_list(sm: &SiteManager) -> Result<Vec<serde_json::Value>, ApiError> {
    Ok(sm
        .module_files()?
        .into_iter()
        .map(|(scope, name, text)| {
            // As JSON too (null if the text isn't valid TOML).
            let json = toml::from_str::<toml::Value>(&text)
                .ok()
                .and_then(|v| serde_json::to_value(v).ok());
            serde_json::json!({ "scope": scope, "name": name, "toml": text, "json": json })
        })
        .collect())
}

/// `PUT /api/modules/{scope}/{name}` (admins): module file `name` of `scope` set to the
/// TOML `text` by `by` ([`SiteManager::put_module`]: checked, then sent to the machines
/// it applies to); audited `module.put` with its hash and the way it went to each machine
/// (`via`: by fingerprint, `link`, `lan`, `pending` (sent when it is next reached) or
/// `refused`). What was ignored in it, as warnings. Not valid: 400.
pub(crate) async fn module_put(
    sm: &SiteManager,
    scope: &str,
    name: &str,
    text: &str,
    by: &str,
) -> Result<Vec<String>, ApiError> {
    let (warnings, via) = sm.put_module_sent(scope, name, text).await?;
    // What every machine in the scope runs: who changed it, and to what (its hash).
    sm.audit(
        by,
        scope.strip_prefix("machine:").unwrap_or(""),
        "module.put",
        serde_json::json!({
            "scope": scope,
            "name": name,
            "sha256": idn_open_protocol::hash::sha256_hex(text.as_bytes()),
            "via": via,
        }),
    );
    Ok(warnings)
}

/// `DELETE /api/modules/{scope}/{name}` (admins): module file `name` of `scope` removed
/// by `by` (the machines it applied to sent their settings); audited `module.remove`.
/// None so: 404.
pub(crate) async fn module_remove(
    sm: &SiteManager,
    scope: &str,
    name: &str,
    by: &str,
) -> Result<(), ApiError> {
    if !sm.remove_module(scope, name).await? {
        return Err(ApiError::NotFound("no such module settings".into()));
    }
    sm.audit(
        by,
        scope.strip_prefix("machine:").unwrap_or(""),
        "module.remove",
        serde_json::json!({ "scope": scope, "name": name }),
    );
    Ok(())
}

// --- The site's settings ------------------------------------------------------------------

/// `GET /api/site` (any caller): the site CA's fingerprint, the version, the broker's
/// clients and whether it acts on commands published to it (§SM.6), the hold (§SM.6.3)
/// and unattended remote support (§SM.10.2). (How the site is reached from off site:
/// `GET /api/reach`, one surface.)
pub(crate) fn site(sm: &SiteManager) -> serde_json::Value {
    serde_json::json!({
        "ca_fingerprint": sm.ca_fingerprint(),
        "version": env!("CARGO_PKG_VERSION"),
        "mqtt_clients": sm.broker().clients(),
        // Whether the broker acts on commands published to it (idn-site-manager.md §SM.6); off, it carries
        // what is published and the API is the command path.
        "mqtt_commands": sm.broker().commands(),
        "hold_days": sm.hold_days(),
        // Screen sessions start without asking the person at the machine (§SM.10.2).
        "remote_unattended": sm.remote_unattended(),
        // What the site needs of a machine's link (idn-link.md §L.4.9).
        "link_need": sm.link_need(),
    })
}

/// `PUT /api/site {hold_days?, remote_unattended?, link_need?}` (admins): the site's
/// settings changed by `by`, those left out kept: what the site needs of a machine's link
/// (idn-link.md §L.4.9, those of its fields given), the hold for messages no application
/// has taken, then unattended remote support. The changes made audited together
/// (`site.settings`, what each was and is), also when a later one then fails; the first
/// refused: nothing changed, nothing audited.
pub(crate) async fn site_set(
    sm: &SiteManager,
    hold_days: Option<u32>,
    remote_unattended: Option<bool>,
    link_need: Option<crate::link::server::LinkNeedChange>,
    by: &str,
) -> Result<(), ApiError> {
    let mut changed = serde_json::Map::new();
    if let Some(change) = link_need {
        let before = sm.link_need();
        let after = off_workers(sm, move |sm| sm.set_link_need(&change)).await?;
        changed.insert(
            "link_need".into(),
            serde_json::json!({ "from": before, "to": after }),
        );
    }
    if let Some(days) = hold_days {
        let before = sm.hold_days();
        if let Err(e) = off_workers(sm, move |sm| sm.set_hold_days(days)).await {
            if !changed.is_empty() {
                sm.audit(by, "", "site.settings", changed.into());
            }
            return Err(e);
        }
        changed.insert(
            "hold_days".into(),
            serde_json::json!({ "from": before, "to": days }),
        );
    }
    if let Some(on) = remote_unattended {
        let before = sm.remote_unattended();
        if let Err(e) = sm.set_remote_unattended(on).await {
            // The hold may already be saved: audit what was applied before the error.
            if !changed.is_empty() {
                sm.audit(by, "", "site.settings", changed.into());
            }
            return Err(e.into());
        }
        changed.insert(
            "remote_unattended".into(),
            serde_json::json!({ "from": before, "to": on }),
        );
    }
    if !changed.is_empty() {
        sm.audit(by, "", "site.settings", changed.into());
    }
    Ok(())
}
