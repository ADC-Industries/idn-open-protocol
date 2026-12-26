//! Large files on the API (idn-link.md §L.9.2, idn-site-manager.md §SM.11): `PUT
//! /api/files/{id}?name=` (the body streamed to disk), `GET /api/files`, `GET
//! /api/files/{id}` (HTTP ranges), `DELETE /api/files/{id}`, and `POST
//! /api/machines/{fp}/files {"file", "name"?}` (offered to a machine). An operator's,
//! as the inbox and what goes down to machines are. Each handler checks its caller's
//! role, reads its request and calls one operation of [`crate::site_api::files`]; an
//! upload's body as a stream and a file served with its ranges stay here.

use super::*;
use crate::site_api::files as ops;

#[derive(Deserialize)]
pub(super) struct NameQuery {
    #[serde(default)]
    name: Option<String>,
}

/// `PUT /api/files/{id}?name=`: [`ops::file_put`], the body streamed to it;
/// `{id, name, size, sha256}` once on disk.
pub(super) async fn file_put(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<NameQuery>,
    body: axum::body::Body,
) -> Response {
    let c = match require(&app, &h, link_needs("PUT", "file")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Said up front when the length is given (and reserved from the start).
    let length = h
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    match ops::file_put(
        &app.sm,
        &id,
        q.name,
        length,
        body.into_data_stream(),
        &c.name,
    )
    .await
    {
        Ok(f) => Json(f).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/files`: [`ops::files_list`], `[{id, name, size, sha256, from, time_ms,
/// waiting?}]`.
pub(super) async fn files_list(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "files")) {
        return e;
    }
    match ops::files_list(&app.sm).await {
        Ok(l) => Json(l).into_response(),
        Err(e) => api_err(&e),
    }
}

/// `GET /api/files/{id}`: the file ([`ops::file_open`]), whole or the range asked.
pub(super) async fn file_get(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, link_needs("GET", "file")) {
        return e;
    }
    match ops::file_open(&app.sm, &id).await {
        Ok((file, info)) => idn_link::files::http_file(file, &info, &h).await,
        Err(e) => api_err(&e),
    }
}

/// `DELETE /api/files/{id}`: [`ops::file_delete`].
pub(super) async fn file_delete(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let c = match require(&app, &h, link_needs("DELETE", "file")) {
        Ok(c) => c,
        Err(e) => return e,
    };
    match ops::file_delete(&app.sm, &id, &c.name) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => api_err(&e),
    }
}

#[derive(Deserialize)]
pub(super) struct OfferBody {
    file: String,
    #[serde(default)]
    name: Option<String>,
}

/// `POST /api/machines/{fp}/files {"file", "name"?}`: [`ops::file_offer`], `{"id"}` the
/// message's.
pub(super) async fn machine_file(
    State(app): State<App>,
    c: Caller,
    Path(fp): Path<String>,
    Json(b): Json<OfferBody>,
) -> Response {
    if let Err(e) = c.need(&app, link_needs("POST", "file_offer")) {
        return e;
    }
    match ops::file_offer(&app.sm, &fp, &b.file, b.name.as_deref(), &c.name) {
        Ok(v) => Json(v).into_response(),
        Err(e) => api_err(&e),
    }
}
