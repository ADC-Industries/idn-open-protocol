//! The services the start runs: the link component, the API, MQTT and Voice.

use super::*;

/// The link component's Site Manager side ([`Config::link`]), and why it doesn't run
/// when it was asked for and didn't start. Without it the audit still goes into the
/// store's table: one audit, read the same way either way.
pub(super) fn start_link_part(
    cfg: &Config,
    a: &Authority,
    (store, backend): (&idn_store::Store, &idn_store::Backend),
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
    discovery_port: u16,
    say: &(dyn Fn(String) + Send + Sync),
) -> (Option<LinkRunning>, Option<String>) {
    match &cfg.link {
        Some(l) => match start_link(
            l,
            (cfg.dir.as_path(), cfg.node_endpoint()),
            a,
            cfg.api_port.is_some(),
            (store, backend),
            users,
            parts,
            std::net::SocketAddr::from(([127, 0, 0, 1], discovery_port)),
        ) {
            Ok(r) => (Some(r), None),
            Err(e) => {
                say(format!("IDN Site Manager link: {e}"));
                without_link(store, users, parts);
                (None, Some(e.to_string()))
            }
        },
        None => {
            without_link(store, users, parts);
            (None, None)
        }
    }
}

/// What the link takes over as it starts, the site's own again when it doesn't run (it was
/// not asked for, or its start failed part way): the audit into the store's table, the update
/// manager's lines into that audit, and the events on no broker until the API has its own. (A
/// link that failed left its ended audit in place, and its broker's store open: the API's
/// broker couldn't open it, and the site ran without MQTT until a restart.)
fn without_link(
    store: &idn_store::Store,
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
) {
    users
        .audit_store()
        .set_sink(Arc::new(crate::link::server::TableAudit(store.clone())));
    let u = users.clone();
    parts.updates.set_audit(Arc::new(
        move |by: &str, fp: &str, action: &str, mut detail: serde_json::Value| {
            if !fp.is_empty() {
                detail["machine"] = fp.into();
            }
            u.audit(by, "", action, &detail, None);
        },
    ));
    parts.journal.clear_broker();
}

/// The Site Manager's API on the network ([`Config::api_port`]), on the link's broker
/// when the link runs; and why it doesn't run when it was asked for and didn't start.
pub(super) fn start_api(
    cfg: &Config,
    a: &Authority,
    discovery_port: u16,
    link: Option<&LinkRunning>,
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
    say: &(dyn Fn(String) + Send + Sync),
) -> (Option<Arc<crate::SiteManagerPanel>>, Option<String>) {
    let Some(port) = cfg.api_port else {
        return (None, None);
    };
    match crate::SiteManagerPanel::start_on(
        a.clone(),
        &cfg.dir,
        discovery_port,
        port,
        link.map(|l| l.sm.broker().clone()),
        Some(users.clone()),
        parts.clone(),
    ) {
        Ok(p) => {
            say(format!(
                "IDN Site Manager API on https://{}:{}/ (certificate SHA-256 {})",
                idn_open_protocol::discovery::hostname().to_lowercase(),
                p.port,
                p.fingerprint
            ));
            (Some(Arc::new(p)), None)
        }
        Err(e) => {
            say(format!("IDN Site Manager API: {e}"));
            (None, Some(e.to_string()))
        }
    }
}

/// The broker's TCP port (`IDN_MQTT`): the API's to keep (its MQTT settings) when it
/// runs; the API asked for but not started, the link serves it as set rather than
/// nobody.
pub(super) fn serve_mqtt_without_api(
    cfg: &Config,
    link: Option<&LinkRunning>,
    api: Option<&Arc<crate::SiteManagerPanel>>,
    say: &(dyn Fn(String) + Send + Sync),
) {
    if cfg.api_port.is_some()
        && api.is_none()
        && let (Some(l), Some(lc)) = (link, cfg.link.as_ref())
        && let Some(addr) = lc.server.listen.mqtt
    {
        match l.rt.block_on(l.sm.serve_mqtt_tcp(addr)) {
            Ok(()) => say(format!(
                "MQTT on TCP {addr} served by the link (the API didn't start)"
            )),
            Err(e) => say(format!("MQTT on TCP {addr}: {e}")),
        }
    }
}

/// The link and the API as one Site Manager: named keys and tokens on the link's API
/// note their use in the API's key list; the broker's machine topics and events
/// through the link's records and journal (§SM.6.2).
pub(super) fn hook_link_and_api(l: &LinkRunning, p: &Arc<crate::SiteManagerPanel>) {
    let weak = Arc::downgrade(&p.state);
    l.sm.on_key_used(Arc::new(move |id: &str| {
        if let Some(s) = weak.upgrade() {
            s.key_used(id, &idn_open_protocol::discovery::hostname());
        }
    }));
    // A user changed or removed on the link's API: their LAN sessions end, as a
    // change on the LAN API ends them (§SM.3.1).
    let weak = Arc::downgrade(&p.state);
    l.sm.on_user_changed(Arc::new(move |name: &str| {
        if let Some(s) = weak.upgrade() {
            s.sessions.end_user(name);
        }
    }));
    // How a machine's cloud copies do, as each try begins and ends (§SM.8.2).
    let weak = Arc::downgrade(&p.state);
    l.sm.on_copies_told(Arc::new(move |fp: &str, v: &serde_json::Value| {
        if let Some(s) = weak.upgrade() {
            s.cloud_told(fp, v);
        }
    }));
    // One revoke (§SM.4.5): the LAN API's and the console's take the link's rule
    // (listed for good, a machine that left the site included).
    let (w, rt) = (l.sm.downgrade(), l.rt.handle().clone());
    *p.state.revoker.lock_ok() = Some(Arc::new(move |fp: &str, by: &str| {
        let sm = w.upgrade().ok_or_else(|| {
            crate::Code::NoLink.io_as(io::ErrorKind::Other, "the link isn't running")
        })?;
        let _in = rt.enter();
        sm.revoke_machine(fp, by)
    }));
    // The site's commands (identify, restart, logs; `crate::machine_ops`): a machine
    // reached only on the link is sent them there.
    *p.state.link_side.lock_ok() = Some(l.sm.link_side());
    // The link's side of the machines (§SM.7): one list of them with the trust
    // connection's, and a machine connected on the link is reporting (the roll-up's
    // `offline`), its first report still to come right after a token join.
    let w = l.sm.downgrade();
    p.state.watch.linked.set(Arc::new(move || {
        w.upgrade().map(|sm| sm.link_sides()).unwrap_or_default()
    }));
    // The tags of the machines on the LAN only, kept with the link's records (§SM.4.5).
    let w = l.sm.downgrade();
    p.state.watch.linked.set_lan_tags(Arc::new(move || {
        w.upgrade().map(|sm| sm.lan_tags()).unwrap_or_default()
    }));
    // One update manager (E7): the API's LAN way and the link's way are both its
    // (`crate::updates`, set as each starts), so one rollout reaches either.
    if let Some(m) = &p.state.mqtt {
        m.set_link();
    }
}

/// Where Voice's recordings are kept: the link component's setting when it runs (read
/// from the environment with its others), else the environment's; checked.
pub(super) fn voice_recordings(cfg: &Config) -> io::Result<crate::link::server::VoiceRecordings> {
    let v = match &cfg.link {
        Some(l) => l.server.voice_recordings.clone(),
        None => crate::link::server::VoiceRecordings::from_env()?,
    };
    v.check()?;
    Ok(v)
}

/// IDN Voice: one per Site Manager (§SM.12), its users the site's, at `/voice` on the
/// link's HTTP port too when that runs; where it is told to both APIs. Its recordings
/// kept as `recordings` says.
pub(super) fn start_voice(
    cfg: &Config,
    recordings: &crate::link::server::VoiceRecordings,
    a: &Authority,
    users: &Arc<crate::users::Users>,
    backend: &idn_store::Backend,
    (link, api): (Option<&LinkRunning>, Option<&Arc<crate::SiteManagerPanel>>),
    say: &(dyn Fn(String) + Send + Sync),
) -> Option<crate::voice::Running> {
    let (caller, audit): (Option<crate::voice::Caller>, crate::voice::Audit) =
        match (link, &cfg.link) {
            (Some(l), Some(lc)) => {
                let (c, a) = crate::link::http::voice::hooks(&l.sm, Arc::new(lc.api_key.clone()));
                (Some(c), a)
            }
            _ => {
                let u = users.clone();
                let a: crate::voice::Audit =
                    Arc::new(move |who: &str, action: &str, detail: serde_json::Value| {
                        u.audit(who, "", action, &detail, None)
                    });
                (None, a)
            }
        };
    let v = crate::voice::start(crate::voice::Parts {
        dir: cfg.dir.clone(),
        users: users.clone(),
        authority: a.clone(),
        logins: api.map_or_else(Default::default, |p| p.state.logins.clone()),
        broker: link
            .map(|l| l.sm.broker().clone())
            .or_else(|| api.and_then(|p| p.state.mqtt.as_ref().map(|m| m.broker().clone()))),
        notices: link.map(|l| crate::link::http::voice::notices(&l.sm)),
        data: link.map(|l| l.sm.data_host()),
        backend: Some(backend.clone()),
        caller,
        sessions: api.map(|p| Arc::downgrade(&p.state)),
        audit,
        trust: Arc::new(idn_web::TrustedProxies::from_env()),
        api_port: api.map(|p| p.port),
        https: None,
        door: link.and_then(|l| l.sm.door()),
        door_site: link.and_then(|l| l.sm.door_site_name()),
        door_addrs: link.map(|l| crate::link::http::voice::door_addrs(&l.sm)),
        log_name: cfg.log_name(),
        node: cfg.node_endpoint(),
        recordings: recordings.store.clone(),
        transcripts: recordings.transcripts.clone(),
        options: cfg.voice_options(),
        public_urls: link.map(|l| {
            let w = l.sm.downgrade();
            Arc::new(move || w.upgrade().map(|sm| sm.public_urls()).unwrap_or_default())
                as crate::voice::PublicUrls
        }),
    });
    if let Some(port) = v.as_ref().and_then(|v| v.port) {
        say(format!(
            "IDN Voice on https://{}:{port}/voice/",
            idn_open_protocol::discovery::hostname().to_lowercase()
        ));
    }
    // Where it is, for phones asking either API (`/api/v1/voice`, `/api/voice`).
    let found = v.as_ref().and_then(crate::voice::Running::found);
    if let Some(p) = api {
        *p.state.voice.lock_ok() = found.clone();
    }
    if let Some(l) = link {
        l.sm.set_voice_found(found);
    }
    v
}

/// The link component's HTTP port served, Voice's routes at `/voice` there; the error
/// for [`Handle::link_error`] when the port can't be served.
pub(super) fn serve_link_part(
    l: &mut LinkRunning,
    lc: &LinkComponent,
    api: Option<&Arc<crate::SiteManagerPanel>>,
    voice: Option<&crate::voice::Running>,
    say: &(dyn Fn(String) + Send + Sync),
) -> Result<(), String> {
    // The broker's TCP port asked for (`IDN_MQTT`, a container's): the API keeps it,
    // so it is turned on there (and stays on, as on the API).
    if let (Some(at), Some(m)) = (
        lc.server.listen.mqtt,
        api.and_then(|p| p.state.mqtt.as_ref()),
    ) && let Err(e) = m.set(true, &at.to_string())
    {
        say(format!("site MQTT: {e}"));
    }
    match serve_link(l, lc, voice.and_then(|v| v.router())) {
        Ok(at) => {
            say(format!(
                "IDN Site Manager link: HTTP {at}, QUIC {}, site CA {}",
                lc.server
                    .door
                    .addr()
                    .map_or("off".into(), |q| q.to_string()),
                l.sm.ca_fingerprint()
            ));
            Ok(())
        }
        Err(e) => {
            say(format!("IDN Site Manager link: HTTP {}: {e}", lc.http));
            Err(format!("HTTP {}: {e}", lc.http))
        }
    }
}

/// Starts the link component's Site Manager side on a runtime of its own, with the site
/// authority `a` and the Site Manager's folder `dir`. With the API (`api`), the broker's
/// TCP port is the API's to keep (its MQTT settings, §SM.6.1): none here ([`start`] has
/// the link serve it when the API then doesn't start).
#[allow(clippy::too_many_arguments)]
pub(super) fn start_link(
    l: &LinkComponent,
    (dir, node): (&std::path::Path, Option<String>),
    a: &Authority,
    api: bool,
    (store, backend): (&idn_store::Store, &idn_store::Backend),
    users: &Arc<crate::users::Users>,
    parts: &crate::SiteParts,
    discovery: std::net::SocketAddr,
) -> io::Result<LinkRunning> {
    // (At most `DEFAULT_WORKERS_MOST` workers: it waits on the network, never computes.)
    let rt = idn_common::runtime::build("idn-site-link", None)?;
    let mut c = l.server.clone();
    c.data_dir = dir.to_owned();
    c.node = node;
    c.listen.discovery = Some(discovery);
    if api {
        c.listen.mqtt = None;
    }
    // (A sidecar runs on its own, never inside: `idn-site-manager` with `IDN_SIDECAR`.)
    c.endpoint = None;
    let given = crate::link::server::HostParts {
        authority: Some(a.clone()),
        store: Some((store.clone(), backend.clone())),
        users: Some(users.clone()),
        journal: Some(parts.journal.clone()),
        updates: Some(parts.updates.clone()),
        topics: Some(parts.topics.clone()),
    };
    let sm = rt.block_on(crate::link::server::SiteManager::start_with(c, given))?;
    Ok(LinkRunning {
        rt,
        sm,
        http: None,
        http_stop: None,
    })
}

/// Serves the link component's routes on its HTTP port (on its runtime); the address
/// bound.
pub(super) fn serve_link(
    l: &mut LinkRunning,
    lc: &LinkComponent,
    voice: Option<axum::Router>,
) -> io::Result<std::net::SocketAddr> {
    let (sm, key) = (l.sm.clone(), lc.api_key.clone());
    let name = sm.log_name();
    let (at, go) = l.rt.block_on(async {
        // (The router is built on the runtime.)
        let router = crate::link::http::router_opts(
            sm,
            key,
            crate::link::http::RouterOptions {
                voice: false,
                voice_routes: voice,
                trust: idn_web::TrustedProxies::from_env(),
            },
        );
        let listener = tokio::net::TcpListener::bind(lc.http).await?;
        let at = listener.local_addr()?;
        let (go, served) = crate::link::http::serve(listener, router);
        tokio::spawn(async move {
            if let Ok(Err(e)) = served.await {
                crate::link::server::log_as(
                    name.as_deref(),
                    &format!("site manager: link HTTP: {e}"),
                );
            }
        });
        Ok::<_, io::Error>((at, go))
    })?;
    l.http = Some(at);
    l.http_stop = Some(go);
    Ok(at)
}
