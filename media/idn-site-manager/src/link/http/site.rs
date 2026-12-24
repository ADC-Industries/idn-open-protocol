//! The site's settings, a machine's values and the module settings pushed to machines
//! (idn-node.md §N.44, idn-site-manager.md §SM.11), on the API key.

use super::*;

/// `GET /api/site` (any caller): [`crate::site_api::site_admin::site`].
pub(super) async fn site(State(app): State<App>, h: HeaderMap) -> Response {
    if !authorised(&app, &h) {
        return refused(&h);
    }
    Json(crate::site_api::site_admin::site(&app.sm)).into_response()
}

/// The settings a `PUT /api/site` changes; those left out stay.
#[derive(Deserialize)]
pub(super) struct SitePut {
    hold_days: Option<u32>,
    remote_unattended: Option<bool>,
    /// What the site needs of a machine's link (idn-link.md §L.4.9): those given.
    link_need: Option<crate::link::server::LinkNeedChange>,
}

/// The site's settings (admins): the hold for messages no application has taken, and
/// unattended remote support ([`crate::site_api::site_admin::site_set`]). Each change
/// audited with what it was and what it is.
pub(super) async fn site_put(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<SitePut>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("PUT", "site")) {
        return e;
    }
    match crate::site_api::site_admin::site_set(
        &app.sm,
        b.hold_days,
        b.remote_unattended,
        b.link_need,
        &c.name,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// `POST /api/machines/{fp}/link-test {need_up_kbps?, need_down_kbps?}` (operators; the
/// body may be left out): a link test of the machine (idn-link.md §L.4.9), answered at once
/// with 202 and `{ok, started_ms, max_bytes, max_ms, need_up_kbps, need_down_kbps}`; its
/// result in the machine's `link.online.bandwidth.test` and a `site_link_tested` event.
/// 409 while one of the machine runs (or the site's limit, or a busy link), 503 when the
/// machine isn't on the link, 404 for no such machine. Audited `machine.link_test`.
pub(super) async fn machine_link_test(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "link_test")) {
        return e;
    }
    let b: serde_json::Value = if body.iter().all(u8::is_ascii_whitespace) {
        serde_json::json!({})
    } else {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(e) => {
                return api_err(&crate::site_api::ApiError::BadRequest(
                    format!("the body: {e}").into(),
                ));
            }
        }
    };
    let sm = app.sm.clone();
    let (fp2, b2) = (fp.clone(), b.clone());
    // (A machine not on the link is looked for in the store: off the runtime's workers.)
    let r = tokio::task::spawn_blocking(move || sm.link_test(&fp2, &b2).map_err(Into::into))
        .await
        .unwrap_or_else(|e| Err(crate::site_api::ApiError::Internal(e.to_string().into())));
    match r {
        Ok(v) => {
            app.sm.audit(&c.name, &fp, "machine.link_test", v.clone());
            (StatusCode::ACCEPTED, Json(v)).into_response()
        }
        Err(e) => api_err(&e),
    }
}

/// A machine's latest values (retained).
pub(super) async fn machine_values(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
) -> Response {
    // The plant's values: operators.
    if let Err(e) = require(&app, &h, link_needs("GET", "values")) {
        return e;
    }
    let Some(m) = app.sm.machine_now(&fp) else {
        return err(StatusCode::NOT_FOUND, "no such machine");
    };
    let prefix = format!("idn/{}/v/", m.topic);
    let mut out = serde_json::Map::new();
    for msg in app.sm.broker().retained_matching(&format!("{prefix}#")) {
        // The prefix taken once: a name that itself starts with it keeps it.
        let name = msg
            .topic
            .strip_prefix(prefix.as_str())
            .unwrap_or(msg.topic.as_str())
            .to_owned();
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
    if let Err(e) = require(&app, &h, link_needs("GET", "modules")) {
        return e;
    }
    match crate::site_api::site_admin::modules_list(&app.sm) {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `PUT /api/modules/{scope}/{name}` (admins; the TOML as the body, or JSON written as
/// TOML): [`crate::site_api::site_admin::module_put`].
pub(super) async fn module_put(
    State(app): State<App>,
    c: Caller,
    h: HeaderMap,
    Path((scope, name)): Path<(String, String)>,
    body: String,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    if let Err(e) = c.need(&app, link_needs("PUT", "modules")) {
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
    match crate::site_api::site_admin::module_put(&app.sm, &scope, &name, &body, &c.name).await {
        Ok(warnings) => Json(serde_json::json!({ "warnings": warnings })).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `DELETE /api/modules/{scope}/{name}` (admins):
/// [`crate::site_api::site_admin::module_remove`].
pub(super) async fn module_delete(
    State(app): State<App>,
    h: HeaderMap,
    Path((scope, name)): Path<(String, String)>,
) -> Response {
    // Changes the site: the role for it (the API key has every role).
    let c = match require(&app, &h, link_needs("DELETE", "modules")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::site_admin::module_remove(&app.sm, &scope, &name, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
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
    if let Err(e) = require(&app, &h, link_needs("GET", "remote_access")) {
        return e;
    }
    Json(app.sm.remote_access()).into_response()
}

/// `PUT /api/remote-access` (admins): the whole setting, checked first (nothing changes
/// when a part is wrong); a DDNS or tunnel token left out stays. Audited without tokens.
pub(super) async fn remote_access_put(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<crate::link::server::RemoteAccess>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("PUT", "remote_access")) {
        return e;
    }
    match crate::site_api::machine_admin::remote_access_set(&app.sm, b, &c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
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
