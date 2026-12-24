//! Dead letters (idn-site-manager.md §SM.6.5) and held commands (idn-site-manager.md §SM.6.3).

use super::*;

#[derive(Deserialize)]
pub(super) struct DeadQuery {
    #[serde(default)]
    all: bool,
}

/// `GET /api/dead-letters?all=` (any role): [`crate::site_api::messages::dead_letters`].
pub(super) async fn dead_list(
    State(app): State<App>,
    h: HeaderMap,
    Query(q): Query<DeadQuery>,
) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "dead_letters")) {
        return e;
    }
    match crate::site_api::messages::dead_letters(&app.sm, q.all).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/dead-letters/{n}` (any role): [`crate::site_api::messages::dead_letter`], a
/// viewer's without the item (an operator's to read, §SM.3.2).
pub(super) async fn dead_one(State(app): State<App>, h: HeaderMap, Path(n): Path<u64>) -> Response {
    let role = match require(&app, &h, link_needs("GET", "dead_letter")) {
        Ok(c) => c.role,
        Err(e) => return e,
    };
    let full = role >= Role::Operator;
    match crate::site_api::messages::dead_letter(&app.sm, n, full).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct RefuseBody {
    id: String,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    reason: String,
}

/// An application refusing an item over HTTP (as `idn/<machine>/nack/<id>` over MQTT):
/// [`crate::site_api::messages::dead_refuse`].
pub(super) async fn dead_refuse(
    State(app): State<App>,
    c: Caller,
    Json(b): Json<RefuseBody>,
) -> Response {
    // The application (the API key) or an operator: not a viewer.
    if let Err(e) = c.need(&app, link_needs("POST", "dead_letters")) {
        return e;
    }
    match crate::site_api::messages::dead_refuse(&app.sm, b.id, b.code, b.reason, c.name).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `POST /api/dead-letters/{n}/retry` (operators): [`crate::site_api::messages::dead_retry`].
pub(super) async fn dead_retry(
    State(app): State<App>,
    h: HeaderMap,
    Path(n): Path<u64>,
) -> Response {
    let c = match require(&app, &h, link_needs("POST", "dead_letter_retry")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Where it goes is the dead letter's: down to its machine again, a sidecar's back into
    // the inbox (the event stream), else the broker.
    match crate::site_api::messages::dead_retry(&app.sm, n, c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct ResolveBody {
    #[serde(default)]
    note: String,
}

/// `POST /api/dead-letters/{n}/resolve {note}` (operators):
/// [`crate::site_api::messages::dead_resolve`].
pub(super) async fn dead_resolve(
    State(app): State<App>,
    c: Caller,
    Path(n): Path<u64>,
    Json(b): Json<ResolveBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "dead_letter_resolve")) {
        return e;
    }
    match crate::site_api::messages::dead_resolve(&app.sm, n, c.name, b.note).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/commands` (any role): [`crate::site_api::messages::commands_held`].
pub(super) async fn held_commands(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "commands")) {
        return e;
    }
    match crate::site_api::messages::commands_held(&app.sm).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}

/// Cancels a held command (idn-site-manager.md §SM.6.3): an administrator's
/// ([`crate::site_api::messages::command_cancel`]).
pub(super) async fn held_cancel(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let c = match require(&app, &h, link_needs("DELETE", "commands")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match crate::site_api::messages::command_cancel(&app.sm, id, c.name).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}
