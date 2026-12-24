//! Remote support through the link's API (idn-site-manager.md §SM.10): chat with the
//! person at a machine, the screen sessions' start, list and end. Each operation is
//! written once here: a handler checks its caller's role, reads
//! its request, calls one of these, and writes the answer or [`ApiError`]. Of a session's
//! start the handler keeps what is the link API's: the one-time ticket and the address
//! of the session's WebSocket, and a machine's refusal answered in a shape of its own
//! (`refused`, `reason`).

use super::ApiError;
use crate::link::server::SiteManager;
use idn_common::code::Refusal;
use std::io;

/// `POST /api/machines/{fp}/chat {text}` (operators): `text` to the person at machine
/// `fp`, from `from`. A message over remote support's cap: 413, refused before it goes
/// anywhere (a trust message over its cap would close the machine's connection,
/// §SM.10.7); the machine's own refusal of its size: 413 too.
pub(crate) async fn chat_send(
    sm: &SiteManager,
    fp: &str,
    from: &str,
    text: &str,
) -> Result<(), ApiError> {
    idn_open_protocol::trust::check_remote_text("the chat message", text)
        .map_err(|e| ApiError::TooLarge(e.into()))?;
    match sm.send_chat(fp, from, text).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            Err(ApiError::TooLarge(e.to_string().into()))
        }
        Err(e) => Err(e.into()),
    }
}

/// `GET /api/machines/{fp}/monitors` (viewers): machine `fp`'s monitors, for a screen
/// session's `monitor` ([`SiteManager::machine_monitors`]).
pub(crate) async fn monitors(
    sm: &SiteManager,
    fp: &str,
) -> Result<Vec<serde_json::Value>, ApiError> {
    Ok(sm.machine_monitors(fp).await?)
}

/// Whether a screen session's request asks to control the machine (`control: true`), not
/// only to watch: an operator's then, a viewer's otherwise.
pub(crate) fn screen_control(params: &serde_json::Value) -> bool {
    params
        .get("control")
        .and_then(|c| c.as_bool())
        .unwrap_or(false)
}

/// A screen session's request as the machine is asked it: an object, anything else none
/// (`{}`).
fn screen_params(params: serde_json::Value) -> serde_json::Value {
    if params.is_object() {
        params
    } else {
        serde_json::json!({})
    }
}

/// A screen session started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScreenStarted {
    /// The session's id.
    pub session: String,
    /// The picture's width.
    pub width: u64,
    /// Its height.
    pub height: u64,
}

/// `POST /api/machines/{fp}/screen {control?, notify?, …}` (viewers; to control:
/// operators): a screen session started on machine `fp` for `user`
/// ([`SiteManager::start_screen`], `params` not an object taken as none). Refused at the
/// machine (the person there said no, nobody was there to ask, its remote support is
/// off): [`ApiError::Forbidden`] with the machine's reason, the only refusal it is
/// (the handler answers it with `refused` and `reason`); anything else by its I/O kind.
pub(crate) async fn screen_start(
    sm: &SiteManager,
    fp: &str,
    params: serde_json::Value,
    user: &str,
) -> Result<ScreenStarted, ApiError> {
    match sm.start_screen(fp, screen_params(params), user).await {
        Ok((session, width, height)) => Ok(ScreenStarted {
            session,
            width,
            height,
        }),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            Err(ApiError::Forbidden(Refusal::from(&e).into()))
        }
        Err(e) => Err(e.into()),
    }
}

/// `GET /api/screens` (viewers): the screen sessions running.
pub(crate) fn screens(sm: &SiteManager) -> Vec<serde_json::Value> {
    sm.screens()
}

/// `POST /api/screen/{session}/stop` (viewers): screen session `session` ended by `user`;
/// another's only with `others` (an operator). No such session: 404; another's without
/// `others`: 403. However else the end goes, it is done.
pub(crate) async fn screen_stop(
    sm: &SiteManager,
    session: &str,
    user: &str,
    others: bool,
) -> Result<(), ApiError> {
    if !sm.has_screen(session) {
        return Err(ApiError::NotFound("no such screen session".into()));
    }
    match sm.stop_screen_as(session, user, others).await {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            Err(ApiError::Forbidden(Refusal::from(&e).into()))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Control only when asked with `true`; a request that isn't an object asks nothing.
    #[test]
    fn a_screen_sessions_request() {
        assert!(screen_control(&serde_json::json!({"control": true})));
        assert!(!screen_control(&serde_json::json!({"control": "yes"})));
        assert!(!screen_control(&serde_json::json!({})));
        assert!(!screen_control(&serde_json::json!([true])));
        assert_eq!(
            screen_params(serde_json::json!({"control": true, "notify": false})),
            serde_json::json!({"control": true, "notify": false})
        );
        assert_eq!(
            screen_params(serde_json::json!(null)),
            serde_json::json!({})
        );
        assert_eq!(screen_params(serde_json::json!([1])), serde_json::json!({}));
    }
}
