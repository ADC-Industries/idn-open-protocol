//! Large files through the link's API (idn-link.md §L.9.2, idn-site-manager.md §SM.11):
//! an application's uploads, the files kept, one opened to be served, one deleted, one
//! offered to a machine. An operator's, as the inbox and what goes down to machines are.
//! Each operation is written once here: a handler checks its
//! caller's role, reads its request, calls one of these with the name the caller is
//! audited under, and writes the answer or [`ApiError`]. What is HTTP's stays in the
//! handler: an upload's body as a stream and its length, and a file served with the
//! ranges asked. Their audit lines are written where the handler ran, so they keep the
//! request's address and client.

use super::messages::off_workers;
use super::messages::off_workers_io;
use super::{ApiError, Why};
use crate::link::server::{FileRefused, SiteManager};
use idn_common::code::{Code, code_of};
use idn_link::files::FileInfo;
use std::io;

/// A file's refusal as the API answers it: none so named 404; the id a machine's file's
/// 409; over the largest file 413; the store full 507; an upload cut off or a wrong id
/// 400; anything else (the disk) 500. Its message as the refusal says it.
pub(crate) fn refused(e: FileRefused) -> ApiError {
    let why = e.to_string();
    match e {
        FileRefused::NotFound => ApiError::NotFound(why.into()),
        FileRefused::Taken => ApiError::Conflict(Why::new(Code::InUse, why)),
        FileRefused::TooLarge(_) => ApiError::TooLarge(why.into()),
        FileRefused::NoRoom => ApiError::InsufficientStorage(why.into()),
        FileRefused::Io(e) if e.kind() == io::ErrorKind::InvalidInput => {
            ApiError::BadRequest(why.into())
        }
        FileRefused::Io(_) if why.starts_with("the upload:") => ApiError::BadRequest(why.into()),
        FileRefused::Io(e) => ApiError::Internal(Why::new(code_of(&e), why)),
    }
}

/// A file as `GET /api/files` lists it.
#[derive(Debug, serde::Serialize)]
pub(crate) struct Listed {
    #[serde(flatten)]
    info: FileInfo,
    /// A machine offered it and it isn't here whole yet: its room is promised (`time_ms`: when
    /// it was offered). Left out for a file that is here.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    waiting: bool,
}

/// `PUT /api/files/{id}?name=` (operators): the upload `body` streamed to disk as file
/// `id`, named `name` (its id when not given), by `by` ([`SiteManager::put_file`]:
/// `length`, the body's when said, reserved from the start); audited `file.put`. Its
/// description once on disk; refused as [`refused`] says.
pub(crate) async fn file_put<S, B, E>(
    sm: &SiteManager,
    id: &str,
    name: Option<String>,
    length: Option<u64>,
    body: S,
    by: &str,
) -> Result<FileInfo, ApiError>
where
    S: futures::Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let name = name.unwrap_or_else(|| id.to_owned());
    let f = sm
        .put_file(id, &name, length, body)
        .await
        .map_err(refused)?;
    sm.audit(
        by,
        "",
        "file.put",
        serde_json::json!({ "id": f.id, "name": f.name, "size": f.size }),
    );
    Ok(f)
}

/// `GET /api/files` (operators): the files kept, oldest first (`from`: the machine's
/// fingerprint; absent for an upload).
pub(crate) async fn files_list(sm: &SiteManager) -> Result<Vec<Listed>, ApiError> {
    off_workers(sm, |sm| {
        let as_listed = |waiting| move |info| Listed { info, waiting };
        let kept = sm.files().into_iter().map(as_listed(false));
        let waiting = sm.files_waiting().into_iter().map(as_listed(true));
        Ok(kept.chain(waiting).collect())
    })
    .await
}

/// `GET /api/files/{id}` (operators): file `id` opened, with the description of exactly
/// those bytes, for the handler to serve (whole or the range asked). None so named: 404;
/// the disk unreadable: as [`refused`] says.
pub(crate) async fn file_open(
    sm: &SiteManager,
    id: &str,
) -> Result<(std::fs::File, FileInfo), ApiError> {
    let id2 = id.to_owned();
    match off_workers_io(sm, move |sm| sm.open_file(&id2)).await {
        Ok(Some(opened)) => Ok(opened),
        Ok(None) => Err(refused(FileRefused::NotFound)),
        Err(e) => Err(refused(FileRefused::Io(e))),
    }
}

/// `DELETE /api/files/{id}` (operators): file `id` deleted by `by` (any fetch of it under
/// way too); audited `file.delete`. None so named: 404; else a failure by its I/O kind.
pub(crate) fn file_delete(sm: &SiteManager, id: &str, by: &str) -> Result<(), ApiError> {
    if !sm.delete_file(id)? {
        return Err(refused(FileRefused::NotFound));
    }
    sm.audit(by, "", "file.delete", serde_json::json!({ "id": id }));
    Ok(())
}

/// `POST /api/machines/{fp}/files {"file", "name"?}` (operators): file `file` offered to
/// machine `fp` by `by`, `name` in place of its own (sent down when the machine is next
/// online; it fetches the file): `{"id", "file"}`, `id` the message's. A machine unknown
/// or revoked: 404; its queue full: 503 ([`super::messages::down_open`]). Audited
/// `file.offer` once the machine is found, offered or not; an offer refused as
/// [`refused`] says.
pub(crate) fn file_offer(
    sm: &SiteManager,
    fp: &str,
    file: &str,
    name: Option<&str>,
    by: &str,
) -> Result<serde_json::Value, ApiError> {
    let m = super::messages::down_open(sm, fp)?;
    let sent = sm.offer_file(fp, file, name);
    sm.audit(
        by,
        fp,
        "file.offer",
        serde_json::json!({ "machine": m.topic, "file": file,
            "error": sent.as_ref().err().map(|e| e.to_string()) }),
    );
    let id = sent.map_err(refused)?;
    Ok(serde_json::json!({ "id": id, "file": file }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each refusal its status, with the message the refusal gives.
    #[test]
    fn a_files_refusal_as_answered() {
        let cases = [
            (FileRefused::NotFound, 404, "no such file"),
            (FileRefused::Taken, 409, "that id is a file a machine sent"),
            (
                FileRefused::TooLarge(10),
                413,
                "a file is at most 10 bytes here",
            ),
            (
                FileRefused::NoRoom,
                507,
                "the file store is full (nothing is deleted for room)",
            ),
            (
                FileRefused::Io(idn_common::err::invalid_input("a wrong id")),
                400,
                "a wrong id",
            ),
            (
                FileRefused::Io(io::Error::other("the upload: cut off")),
                400,
                "the upload: cut off",
            ),
            (FileRefused::Io(io::Error::other("disk")), 500, "disk"),
            // (Another kind is still the disk's: 500, not read by its kind.)
            (
                FileRefused::Io(io::Error::new(io::ErrorKind::NotFound, "gone")),
                500,
                "gone",
            ),
        ];
        for (e, status, why) in cases {
            let a = refused(e);
            assert_eq!((a.status(), a.message()), (status, why), "{a:?}");
        }
    }
}
