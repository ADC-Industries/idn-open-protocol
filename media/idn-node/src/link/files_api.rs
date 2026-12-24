//! The local API's file transfers (idn-node.md §N.46): files sent to the Site Manager
//! and the files it sent here, through the link client's files (`NodeFiles`).

use idn_link::files::{self as lf, Refused};
use std::io;

use super::local_api::Api;
use crate::refused::{Code, axum as err};
use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

#[derive(serde::Deserialize)]
pub(super) struct NameQuery {
    name: String,
}

fn no_such_file() -> Response {
    err(StatusCode::NOT_FOUND, Code::NotFound.why("no such file"))
}

/// `POST /files?name=`: the body streamed into `files/out/` and offered to the Site
/// Manager; `{"id"}`. 413 over `[files] max_gb`, 507 when `files/` is full.
pub(super) async fn api_post(
    State(api): State<Api>,
    h: HeaderMap,
    Query(q): Query<NameQuery>,
    body: axum::body::Body,
) -> Response {
    let files = api.node.files().clone();
    // Said up front when the length is given (and reserved from the start).
    let length = h
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    match files
        .upload(&api.node, body.into_data_stream(), &q.name, length)
        .await
    {
        Ok(id) => Json(serde_json::json!({ "id": id })).into_response(),
        Err(e @ Refused::TooLarge(_)) => err(
            StatusCode::PAYLOAD_TOO_LARGE,
            Code::TooLarge.why(e.to_string()),
        ),
        Err(e @ Refused::NoRoom) => err(
            StatusCode::INSUFFICIENT_STORAGE,
            Code::NoRoom.why(e.to_string()),
        ),
        Err(Refused::Io(e)) => {
            // (The body broke off: the caller's.)
            if e.kind() == io::ErrorKind::Other && e.to_string().starts_with("the upload:") {
                return err(StatusCode::BAD_REQUEST, Code::BadRequest.why(e.to_string()));
            }
            let status = match e.kind() {
                io::ErrorKind::InvalidInput => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            err(status, e)
        }
    }
}

/// `GET /files`: the files the Site Manager sent, oldest first.
pub(super) async fn api_list(State(api): State<Api>) -> Response {
    let files = api.node.files().clone();
    match tokio::task::spawn_blocking(move || files.list()).await {
        Ok(l) => Json(l).into_response(),
        Err(e) => err(
            StatusCode::INTERNAL_SERVER_ERROR,
            Code::Internal.why(e.to_string()),
        ),
    }
}

/// `GET /files/{id}`: a file the Site Manager sent, whole or the range asked.
pub(super) async fn api_get(
    State(api): State<Api>,
    h: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let files = api.node.files().clone();
    let opened = tokio::task::spawn_blocking(move || files.open(&id))
        .await
        .unwrap_or_else(|e| Err(io::Error::other(e)));
    match opened {
        Ok(Some((file, info))) => lf::http_file(file, &info, &h).await,
        Ok(None) => no_such_file(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}

/// `DELETE /files/{id}`: a file the Site Manager sent, deleted.
pub(super) async fn api_delete(State(api): State<Api>, UrlPath(id): UrlPath<String>) -> Response {
    if !lf::valid_id(&id) {
        return no_such_file();
    }
    match api.node.files().delete(&id) {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => no_such_file(),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e),
    }
}
