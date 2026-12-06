//! Large files on the API (idn-link.md §L.9.2, idn-site-manager.md §SM.11): `PUT
//! /api/files/{id}?name=` (the body streamed to disk), `GET /api/files`, `GET
//! /api/files/{id}` (HTTP ranges), `DELETE /api/files/{id}`, and `POST
//! /api/machines/{fp}/files {"file", "name"?}` (offered to a machine). An operator's,
//! as the inbox and what goes down to machines are.

use super::*;
use crate::link::server::FileRefused;

fn file_refused(e: FileRefused) -> Response {
    let code = match &e {
        FileRefused::NotFound => StatusCode::NOT_FOUND,
        FileRefused::Taken => StatusCode::CONFLICT,
        FileRefused::TooLarge(_) => StatusCode::PAYLOAD_TOO_LARGE,
        FileRefused::NoRoom => StatusCode::INSUFFICIENT_STORAGE,
        FileRefused::Io(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            StatusCode::BAD_REQUEST
        }
        FileRefused::Io(e) if e.to_string().starts_with("the upload:") => StatusCode::BAD_REQUEST,
        FileRefused::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    err(code, e)
}

#[derive(Deserialize)]
pub(super) struct NameQuery {
    #[serde(default)]
    name: Option<String>,
}

/// `PUT /api/files/{id}?name=`: `{id, name, size, sha256}` once on disk.
pub(super) async fn file_put(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<NameQuery>,
    body: axum::body::Body,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    // Said up front when the length is given (and reserved from the start).
    let length = h
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let name = q.name.unwrap_or_else(|| id.clone());
    match app.sm.put_file(&id, &name, length, body.into_data_stream()).await {
        Ok(f) => {
            app.sm.audit(
                &who(&app, &h),
                "",
                "file.put",
                serde_json::json!({ "id": f.id, "name": f.name, "size": f.size }),
            );
            Json(f).into_response()
        }
        Err(e) => file_refused(e),
    }
}

/// `GET /api/files`: `[{id, name, size, sha256, from, time_ms}]`, oldest first (`from`:
/// the machine's fingerprint; absent for an upload).
pub(super) async fn files_list(State(app): State<App>, h: HeaderMap) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let sm = app.sm.clone();
    match tokio::task::spawn_blocking(move || sm.files()).await {
        Ok(l) => Json(l).into_response(),
        Err(e) => fail(idn_common::err::other(e)),
    }
}

/// `GET /api/files/{id}`: the file, whole or the range asked.
pub(super) async fn file_get(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let sm = app.sm.clone();
    let id2 = id.clone();
    let opened = tokio::task::spawn_blocking(move || sm.open_file(&id2))
        .await
        .unwrap_or_else(|e| Err(idn_common::err::other(e)));
    match opened {
        Ok(Some((file, info))) => idn_link::files::http_file(file, &info, &h).await,
        Ok(None) => file_refused(FileRefused::NotFound),
        Err(e) => file_refused(FileRefused::Io(e)),
    }
}

/// `DELETE /api/files/{id}`.
pub(super) async fn file_delete(
    State(app): State<App>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    match app.sm.delete_file(&id) {
        Ok(true) => {
            app.sm.audit(
                &who(&app, &h),
                "",
                "file.delete",
                serde_json::json!({ "id": id }),
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => file_refused(FileRefused::NotFound),
        Err(e) => fail(e),
    }
}

#[derive(Deserialize)]
pub(super) struct OfferBody {
    file: String,
    #[serde(default)]
    name: Option<String>,
}

/// `POST /api/machines/{fp}/files {"file", "name"?}`: offered to the machine (sent down
/// when it is next online; it fetches the file); `{"id"}` the message's.
pub(super) async fn machine_file(
    State(app): State<App>,
    h: HeaderMap,
    Path(fp): Path<String>,
    Json(b): Json<OfferBody>,
) -> Response {
    if let Err(e) = require(&app, &h, Role::Operator) {
        return e;
    }
    let m = match app.sm.down_open(&fp) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return err(StatusCode::NOT_FOUND, "no such machine");
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
            return err(StatusCode::SERVICE_UNAVAILABLE, e.to_string());
        }
        Err(e) => return fail(e),
    };
    let sent = app.sm.offer_file(&fp, &b.file, b.name.as_deref());
    app.sm.audit(
        &who(&app, &h),
        &fp,
        "file.offer",
        serde_json::json!({ "machine": m.topic, "file": b.file,
            "error": sent.as_ref().err().map(|e| e.to_string()) }),
    );
    match sent {
        Ok(id) => Json(serde_json::json!({ "id": id, "file": b.file })).into_response(),
        Err(e) => file_refused(e),
    }
}
