//! The site's settings, a machine's values and the module settings pushed to machines
//! (idn-node.md §N.44, idn-site-manager.md §SM.11), on the API key.

use super::*;

pub(super) async fn site(State(app): State<App>, h: HeaderMap) -> Response {
    if !authorised(&app, &h) {
        return refused(&h);
    }
    Json(serde_json::json!({
        // (How the site is reached from off site: `GET /api/reach`, one surface.)
        "ca_fingerprint": app.sm.ca_fingerprint(),
        "version": env!("CARGO_PKG_VERSION"),
        "mqtt_clients": app.sm.broker().clients(),
        // Whether the broker acts on commands published to it (idn-site-manager.md §SM.6); off, it carries
        // what is published and the API is the command path.
        "mqtt_commands": app.sm.broker().commands(),
        "hold_days": app.sm.hold_days(),
        // Screen sessions start without asking the person at the machine (§SM.10.2).
        "remote_unattended": app.sm.remote_unattended(),
    }))
    .into_response()
}

/// The settings a `PUT /api/site` changes; those left out stay.
#[derive(Deserialize)]
pub(super) struct SitePut {
    hold_days: Option<u32>,
    remote_unattended: Option<bool>,
}

/// The site's settings (admins): the hold for messages no application has taken, and
/// unattended remote support. Each change audited with what it was and what it is.
pub(super) async fn site_put(
    State(app): State<App>,
    h: HeaderMap,
    Json(b): Json<SitePut>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let mut changed = serde_json::Map::new();
    if let Some(days) = b.hold_days {
        let before = app.sm.hold_days();
        match app.sm.set_hold_days(days) {
            Ok(()) => {
                changed.insert(
                    "hold_days".into(),
                    serde_json::json!({ "from": before, "to": days }),
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                return err(StatusCode::BAD_REQUEST, e.to_string());
            }
            Err(e) => return fail(e),
        }
    }
    if let Some(on) = b.remote_unattended {
        let before = app.sm.remote_unattended();
        if let Err(e) = app.sm.set_remote_unattended(on).await {
            // The hold may already be saved: audit what was applied before the error.
            if !changed.is_empty() {
                app.sm
                    .audit(&who(&app, &h), "", "site.settings", changed.into());
            }
            return fail(e);
        }
        changed.insert(
            "remote_unattended".into(),
            serde_json::json!({ "from": before, "to": on }),
        );
    }
    if !changed.is_empty() {
        app.sm
            .audit(&who(&app, &h), "", "site.settings", changed.into());
    }
    StatusCode::NO_CONTENT.into_response()
}

/// A machine's latest values (retained).
pub(super) async fn machine_values(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    // The plant's values: operators.
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let Some(m) = app
        .sm
        .machines()
        .ok()
        .and_then(|v| v.into_iter().find(|m| m.fingerprint == fp))
    else {
        return err(StatusCode::NOT_FOUND, "no such machine");
    };
    let prefix = format!("idn/{}/v/", m.topic);
    let mut out = serde_json::Map::new();
    for msg in app.sm.broker().retained_matching(&format!("{prefix}#")) {
        let name = msg.topic.trim_start_matches(&prefix).to_owned();
        out.insert(
            name,
            serde_json::from_slice(&msg.payload).unwrap_or(serde_json::Value::Null),
        );
    }
    Json(out).into_response()
}

/// Module settings pushed to machines (idn-node.md §N.44): `GET /api/modules`,
/// `PUT /api/modules/{machine:<fp>|tag:<k>=<v>}/{name}` (the TOML as the body), `DELETE`.
pub(super) async fn modules(State(app): State<App>, h: HeaderMap) -> Response {
    // Module settings (connections, queries) are admin's.
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.module_files() {
        Ok(v) => Json(
            v.into_iter()
                .map(|(scope, name, text)| {
                    // As JSON too (null if the text isn't valid TOML).
                    let json = toml::from_str::<toml::Value>(&text)
                        .ok()
                        .and_then(|v| serde_json::to_value(v).ok());
                    serde_json::json!({ "scope": scope, "name": name, "toml": text, "json": json })
                })
                .collect::<Vec<_>>(),
        )
        .into_response(),
        Err(e) => fail(e),
    }
}

pub(super) async fn module_put(
    State(app): State<App>,
    h: HeaderMap,
    Path((scope, name)): Path<(String, String)>,
    body: String,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    // JSON (`Content-Type: application/json`) is written as TOML (idn-node.md §N.45).
    let json = h
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    let body = if json {
        match serde_json::from_str::<serde_json::Value>(&body)
            .map_err(idn_common::err::invalid_input)
            .and_then(|v| to_toml(&v))
        {
            Ok(t) => t,
            Err(e) => return err(StatusCode::BAD_REQUEST, e.to_string()),
        }
    } else {
        body
    };
    match app.sm.put_module(&scope, &name, &body).await {
        Ok(warnings) => {
            // What every machine in the scope runs: who changed it, and to what (its hash).
            app.sm.audit(
                &who(&app, &h),
                scope.strip_prefix("machine:").unwrap_or(""),
                "module.put",
                serde_json::json!({
                    "scope": scope,
                    "name": name,
                    "sha256": idn_open_protocol::hash::sha256_hex(body.as_bytes()),
                }),
            );
            Json(serde_json::json!({ "warnings": warnings })).into_response()
        }
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => fail(e),
    }
}

pub(super) async fn module_delete(
    State(app): State<App>,
    h: HeaderMap,
    Path((scope, name)): Path<(String, String)>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    match app.sm.remove_module(&scope, &name).await {
        Ok(true) => {
            app.sm.audit(
                &who(&app, &h),
                scope.strip_prefix("machine:").unwrap_or(""),
                "module.remove",
                serde_json::json!({ "scope": scope, "name": name }),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => err(StatusCode::NOT_FOUND, "no such module settings"),
        Err(e) => fail(e),
    }
}

/// JSON from a form as TOML: nulls, empty strings and empty lists and tables left out
/// (they mean "not set"); whole numbers as integers. (The Node's settings files read it
/// the same way.)
fn to_toml(v: &serde_json::Value) -> std::io::Result<String> {
    use serde_json::Value as Json;
    fn conv(v: &Json) -> Option<toml::Value> {
        Some(match v {
            Json::Null => return None,
            Json::Bool(b) => toml::Value::Boolean(*b),
            Json::Number(n) => match n.as_i64() {
                Some(i) => toml::Value::Integer(i),
                None => toml::Value::Float(n.as_f64()?),
            },
            Json::String(s) if s.is_empty() => return None,
            Json::String(s) => toml::Value::String(s.clone()),
            Json::Array(a) => {
                let a: Vec<toml::Value> = a.iter().filter_map(conv).collect();
                if a.is_empty() {
                    return None;
                }
                toml::Value::Array(a)
            }
            Json::Object(o) => {
                let t: toml::Table = o
                    .iter()
                    .filter_map(|(k, v)| conv(v).map(|v| (k.clone(), v)))
                    .collect();
                if t.is_empty() {
                    return None;
                }
                toml::Value::Table(t)
            }
        })
    }
    let t = match conv(v) {
        Some(toml::Value::Table(t)) => t,
        None => toml::Table::new(),
        Some(_) => return Err(idn_common::err::invalid_input("the settings are a table")),
    };
    toml::to_string(&t).map_err(|e| idn_common::err::invalid_input(e.to_string()))
}

/// `GET /api/remote-access` (admins; §SM.17.2): everything that makes the site reachable
/// from off site, tokens left out.
pub(super) async fn remote_access(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    Json(app.sm.remote_access()).into_response()
}

/// `PUT /api/remote-access` (admins): the whole setting, checked first (nothing changes
/// when a part is wrong); a DDNS or tunnel token left out stays. Audited without tokens.
pub(super) async fn remote_access_put(
    State(app): State<App>,
    h: HeaderMap,
    Json(b): Json<crate::link::server::RemoteAccess>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Admin) {
        return e;
    }
    let before = app.sm.remote_access();
    let r = app.sm.set_remote_access(b);
    let after = app.sm.remote_access();
    app.sm.audit_result(
        &who(&app, &h),
        "",
        "site.remote_access",
        serde_json::json!({ "from": before, "to": after }),
        r.as_ref().err().map(ToString::to_string).as_deref(),
    );
    match r {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            err(StatusCode::BAD_REQUEST, e.to_string())
        }
        Err(e) => fail(e),
    }
}

/// `GET /api/reach` (§SM.17.2): how the site is reached from off site now: the door's
/// public address, mapping, STUN, each service's reach, site media.
pub(super) async fn reach(State(app): State<App>, h: HeaderMap) -> Response {
    if !authorised(&app, &h) {
        return refused(&h);
    }
    Json(serde_json::json!({
        "reach": app.sm.reach(),
        "ddns": app.sm.ddns(),
        "tunnel": app.sm.tunnel(),
        "public_urls": app.sm.public_urls(),
    }))
    .into_response()
}
