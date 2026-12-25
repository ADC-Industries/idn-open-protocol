//! IDN Voice for a Site Manager that is the link component alone (a sidecar with
//! `IDN_VOICE=on` or `IDN_MESSAGING=on`): the one Voice ([`crate::voice`]) started with this Site Manager's
//! users, audit, broker and API key, held by it, its routes at `/voice`.

use super::App;
use crate::link::server::SiteManager;
use std::sync::Arc;

/// Voice's caller check and audit for Site Manager `sm`, holding it weakly (Voice is held
/// by it): the API key `key`, named keys and access tokens; the link's audit.
pub(crate) fn hooks(
    sm: &SiteManager,
    key: Arc<String>,
) -> (crate::voice::Caller, crate::voice::Audit) {
    let weak = sm.downgrade();
    let caller: crate::voice::Caller =
        Arc::new(move |h: &axum::http::HeaderMap| super::caller(&weak.upgrade()?, &key, h));
    let weak = sm.downgrade();
    let audit: crate::voice::Audit =
        Arc::new(move |who: &str, action: &str, detail: serde_json::Value| {
            if let Some(sm) = weak.upgrade() {
                sm.audit(who, "", action, detail);
            }
        });
    (caller, audit)
}

/// Where `sm`'s door is reached from outside now, as machines on the WebSocket are told
/// (its public QUIC addresses, then the router's mapping), holding it weakly.
pub(crate) fn door_addrs(sm: &SiteManager) -> crate::voice::PublicUrls {
    let w = sm.downgrade();
    Arc::new(move || {
        w.upgrade()
            .map(|sm| sm.quic_addresses())
            .unwrap_or_default()
    })
}

/// Voice's publications to `sm`'s event stream as live notices
/// ([`SiteManager::voice_notice`]), holding it weakly.
pub(crate) fn notices(sm: &SiteManager) -> crate::voice::Notices {
    let w = sm.downgrade();
    Arc::new(move |topic: &str, body: &serde_json::Value| {
        if let Some(sm) = w.upgrade() {
            sm.voice_notice(topic, body);
        }
    })
}

/// Starts Voice and gives its routes; `None` if it can't start (logged).
pub(super) fn start(app: &App) -> Option<axum::Router> {
    let sm = &app.sm;
    let (caller, audit) = hooks(sm, app.key.clone());
    let running = crate::voice::start(crate::voice::Parts {
        dir: sm.data_dir().to_owned(),
        users: sm.site_users().clone(),
        authority: sm.authority().clone(),
        logins: Arc::new(idn_web::Logins::default()),
        broker: Some(sm.broker().clone()),
        notices: Some(notices(sm)),
        data: Some(sm.data_host()),
        backend: Some(sm.backend().clone()),
        caller: Some(caller),
        sessions: None,
        audit,
        trust: app.trust.clone(),
        api_port: None,
        https: sm.sidecar().and_then(|s| s.voice_https),
        door: sm.door(),
        door_site: sm.door_site_name(),
        door_addrs: Some(door_addrs(sm)),
        log_name: sm.log_name(),
        node: sm.node_endpoint(),
        recordings: sm.voice_recordings().store.clone(),
        transcripts: sm.voice_recordings().transcripts.clone(),
        options: sm.voice_options(),
        public_urls: Some({
            let w = sm.downgrade();
            Arc::new(move || w.upgrade().map(|sm| sm.public_urls()).unwrap_or_default())
        }),
    })?;
    let routes = running.router();
    sm.hold_voice(running);
    routes
}
