//! The authority's events as the host hears them: typed, as log lines, the audit's
//! join-code entries, who is online.

use super::*;

/// A join code's use, wrong try or burn (extensions §E.10.10) in the audit, as the site's
/// (its issue is the API request's own entry).
pub(super) fn code_audit(p: &crate::SiteManagerPanel, e: &AuthorityEvent) {
    let (action, peer, detail, error) = match e {
        AuthorityEvent::CodeUsed {
            id,
            name,
            fingerprint,
        } => (
            "join_code/use",
            String::new(),
            serde_json::json!({"id": id, "name": name, "fingerprint": fingerprint}),
            None,
        ),
        AuthorityEvent::CodeWrong {
            name,
            address,
            left,
        } => (
            "join_code/wrong",
            address.map(|a| a.to_string()).unwrap_or_default(),
            serde_json::json!({"name": name, "tries_left": left}),
            Some("wrong code"),
        ),
        AuthorityEvent::CodeBurned { id, replaced } => (
            "join_code/burn",
            String::new(),
            serde_json::json!({"id": id, "why": if *replaced { "replaced" } else { "tries used up" }}),
            None,
        ),
        _ => return,
    };
    p.state.users.audit("", &peer, action, &detail, error);
}

/// A machine's `joined` event for every way of joining (§SM.4.1, §SM.4.5): a join by
/// code or approval (the trust connection's) is told to the link component, which makes
/// its record only when it first connects over the link (one it had before, revoked or
/// left, is taken back); a token's join made its own as it enrolled. Without the link component the event goes
/// onto the site's broker. A device revoked here (the API, the console) is marked revoked
/// in its record and its link closed; one that left is marked left and its link closed,
/// as is one whose join was withdrawn after its approval took its record back.
/// `by_code`: the machines that typed a join code
/// (`CodeUsed`), until their join is told.
pub(super) fn machine_record(
    a: &Authority,
    e: &AuthorityEvent,
    link: Option<&crate::link::server::SiteManager>,
    p: Option<&crate::SiteManagerPanel>,
    by_code: &mut std::collections::BTreeSet<String>,
) {
    match e {
        AuthorityEvent::CodeUsed { fingerprint, .. } => {
            by_code.insert(fingerprint.clone());
        }
        AuthorityEvent::Approved(d) => {
            let method = if by_code.remove(&d.fingerprint) {
                "code"
            } else {
                "approval"
            };
            match link {
                Some(sm) => {
                    sm.machine_joined(&d.fingerprint, &d.name, method);
                    send_link_urls(a, &d.fingerprint, sm.public_urls().join(" "));
                }
                None => {
                    if let Some(m) = p.and_then(|p| p.state.mqtt.as_ref()) {
                        m.event(serde_json::json!({
                            "event": "joined", "fingerprint": d.fingerprint,
                            "name": d.name, "method": method,
                            "machine": idn_mqtt::topic::machine_level(&d.name),
                        }));
                    }
                }
            }
        }
        AuthorityEvent::Denied { fingerprint, .. } => {
            by_code.remove(fingerprint);
        }
        AuthorityEvent::Withdrawn { fingerprint, .. } => {
            by_code.remove(fingerprint);
            // Its approval may have taken a left record back: left again.
            if let Some(sm) = link {
                sm.machine_withdrawn(fingerprint);
            }
        }
        AuthorityEvent::Revoked(d) => {
            if let Some(sm) = link {
                sm.machine_revoked(&d.fingerprint);
            }
        }
        AuthorityEvent::Left { fingerprint, .. } => {
            if let Some(sm) = link {
                sm.machine_left(fingerprint);
            }
        }
        _ => {}
    }
}

/// A machine that joined on the LAN told the link's addresses (`link_urls`, space
/// separated, among its pushed values: idn-node.md §N.43.1), so it can use the link too:
/// once it is connected, tried for two minutes. Nothing without public addresses.
fn send_link_urls(a: &Authority, fp: &str, urls: String) {
    if urls.is_empty() {
        return;
    }
    // The site not kept open by this thread: it holds a weak handle, taken for each try,
    // and ends once the site is stopping.
    let (a, fp) = (a.downgrade(), fp.to_owned());
    let _ = std::thread::Builder::new()
        .name("idn-link-urls".into())
        .spawn(move || {
            let until = std::time::Instant::now() + Duration::from_secs(120);
            // Tries at a machine that is connected without an IDN Node: there is nothing
            // to tell there.
            let mut no_node = 0;
            while std::time::Instant::now() < until {
                {
                    let Some(a) = a.upgrade() else { return };
                    if a.closing() {
                        return;
                    }
                    let online = a
                        .devices()
                        .iter()
                        .any(|d| d.fingerprint == fp && d.online && !d.revoked);
                    if online {
                        if !a.node_online(&fp) {
                            no_node += 1;
                            if no_node >= 3 {
                                return;
                            }
                        } else if a
                            .set_node(
                                &fp,
                                &[("link_urls", urls.as_str())],
                                Duration::from_secs(10),
                            )
                            .is_ok()
                        {
                            return;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });
}

/// Each device's name and whether it is connected now (not removed), by fingerprint.
pub(super) fn online_now(a: &Authority) -> std::collections::BTreeMap<String, (String, bool)> {
    a.devices()
        .into_iter()
        .filter(|d| !d.revoked)
        .map(|d| (d.fingerprint, (d.name, d.online)))
        .collect()
}

/// A device that connected or lost its connection since `was`: `device_online` /
/// `device_offline` on the push channel (not the log: the link and the trust connection's
/// `online` / `offline` say it there). Each named as the machine list names it
/// (`crate::machines::name_now`: its Node's report, else `record_name`, its link record's,
/// else as enrolled), not by the name it was enrolled by.
pub(super) fn online_events(
    a: &Authority,
    ev: &crate::journal::Journal,
    was: &mut std::collections::BTreeMap<String, (String, bool)>,
    record_name: impl Fn(&str) -> Option<String>,
) {
    use idn_web::problems::event;
    let now = online_now(a);
    for (fp, (enrolled, on)) in &now {
        let before = was.get(fp).map(|(_, o)| *o);
        // (A device that just joined is told by `device_joined`; it comes online after.)
        if before.is_some_and(|b| b != *on) || (before.is_none() && *on) {
            let reported = a
                .node_reports()
                .into_iter()
                .find(|r| &r.fingerprint == fp)
                .and_then(|r| r.report.attr("name").map(str::to_owned));
            let record = record_name(fp);
            let name = crate::machines::name_now(reported.as_deref(), record.as_deref(), enrolled);
            let (name_ev, text) = if *on {
                ("device_online", format!("{name} is connected"))
            } else {
                ("device_offline", format!("{name} lost its connection"))
            };
            ev.put(event(
                name_ev,
                if *on { "ok" } else { "warning" },
                &text,
                serde_json::json!({"machine": name, "fingerprint": fp}),
            ));
        }
    }
    *was = now;
}

/// An authority event that is a typed one (idn-node.md §N.41): to the push channel (and the
/// log, for a join denied or refused, a device revoked, a join code burned or tried wrong;
/// join requests, joins and codes used are the log's lines already).
pub(super) fn typed_event(
    ev: &crate::journal::Journal,
    p: Option<&crate::SiteManagerPanel>,
    e: &AuthorityEvent,
) {
    use idn_web::problems::event;
    use serde_json::json;
    match e {
        AuthorityEvent::JoinRequested(r) => ev.put(event(
            "join_requested",
            "info",
            &format!("{} asks to join the site (code {})", r.name, r.code),
            json!({"id": r.id, "machine": r.name, "kind": r.kind, "fingerprint": r.fingerprint,
                "code": r.code, "address": r.address.map(|x| x.to_string()),
                "by_code": r.by_code}),
        )),
        AuthorityEvent::JoinCancelled(id) => ev.put(event(
            "join_cancelled",
            "info",
            &format!("join request {id} withdrawn"),
            json!({"id": id}),
        )),
        AuthorityEvent::Approved(d) => ev.put(event(
            "device_joined",
            "ok",
            &format!("{} joined the site", d.name),
            json!({"machine": d.name, "fingerprint": d.fingerprint, "kind": d.kind}),
        )),
        AuthorityEvent::Withdrawn { name, fingerprint } => ev.put(event(
            "join_withdrawn",
            "warning",
            &format!("{name} withdrew: its code wasn't confirmed on it"),
            json!({"machine": name, "fingerprint": fingerprint}),
        )),
        AuthorityEvent::KeyRequested {
            id,
            code_ok,
            client,
            via,
            via_fingerprint,
            pin,
        } => ev.put(event(
            "key_requested",
            "info",
            &format!("{client} asks to pair, through {via}"),
            json!({"id": id, "client": client, "machine": via, "fingerprint": via_fingerprint,
                "pin": pin, "code_ok": code_ok}),
        )),
        AuthorityEvent::KeyRequestCancelled(id) => ev.put(event(
            "key_request_cancelled",
            "info",
            &format!("pairing {id} ended unanswered"),
            json!({"id": id}),
        )),
        AuthorityEvent::Left { name, fingerprint } => ev.put(event(
            "device_left",
            "info",
            &format!("{name} left the site"),
            json!({"machine": name, "fingerprint": fingerprint}),
        )),
        AuthorityEvent::CodeUsed {
            id,
            name,
            fingerprint,
        } => {
            if let Some(p) = p {
                p.state.watch.code_ended(*id);
            }
            ev.put(event(
                "join_code_used",
                "info",
                &format!("join code {id} used by {name}"),
                json!({"id": id, "machine": name, "fingerprint": fingerprint}),
            ));
        }
        _ => typed_problem(ev, p, e),
    }
}

/// The typed events that go to the log too.
pub(super) fn typed_problem(
    ev: &crate::journal::Journal,
    p: Option<&crate::SiteManagerPanel>,
    e: &AuthorityEvent,
) {
    use serde_json::json;
    match e {
        AuthorityEvent::Denied { name, fingerprint } => {
            ev.emit(
                "join_denied",
                "warning",
                &format!("{name} was denied joining the site"),
                json!({"machine": name, "fingerprint": fingerprint}),
            );
        }
        AuthorityEvent::Refused { name, fingerprint } => {
            ev.emit(
                "join_refused",
                "warning",
                &format!("{name} was refused: denied or revoked before"),
                json!({"machine": name, "fingerprint": fingerprint}),
            );
        }
        AuthorityEvent::Revoked(d) => {
            ev.emit(
                "device_revoked",
                "warning",
                &format!("{} was removed from the site", d.name),
                json!({"machine": d.name, "fingerprint": d.fingerprint}),
            );
        }
        AuthorityEvent::CodeBurned { id, replaced } => {
            if let Some(p) = p {
                p.state.watch.code_ended(*id);
            }
            ev.emit(
                "join_code_burned",
                "warning",
                &format!(
                    "join code {id} {}",
                    if *replaced {
                        "replaced by a newer one"
                    } else {
                        "used up by wrong tries"
                    }
                ),
                json!({"id": id, "why": if *replaced { "replaced" } else { "tries used up" }}),
            );
        }
        AuthorityEvent::CodeWrong {
            name,
            address,
            left,
        } => {
            ev.emit(
                "join_code_wrong",
                "warning",
                &format!("a wrong join code from {name} ({left} tries left)"),
                json!({"machine": name, "address": address.map(|a| a.to_string()), "tries_left": left}),
            );
        }
        _ => {}
    }
}

/// An authority event as the log says it.
pub(super) fn event_line(e: AuthorityEvent) -> String {
    match e {
        AuthorityEvent::JoinRequested(r) => format!(
            "JOIN REQUEST {}: {:?} ({}) from {} code {} fingerprint {}  -> approve {} / deny {}",
            r.id,
            r.name,
            r.kind,
            r.address.map(|x| x.to_string()).unwrap_or_default(),
            idn_open_protocol::trust::show_code(&r.code),
            r.fingerprint,
            r.id,
            r.id
        ),
        AuthorityEvent::JoinCancelled(id) => format!("join request {id} withdrawn"),
        AuthorityEvent::KeyRequested {
            id, client, via, ..
        } => format!("PAIRING {id}: {client:?} asks for a key through {via}"),
        AuthorityEvent::KeyRequestCancelled(id) => format!("pairing {id} ended unanswered"),
        AuthorityEvent::Left { name, fingerprint } => {
            format!("{name:?} {fingerprint} left the site")
        }
        AuthorityEvent::KeyUsed { key, machine } => format!("API key {key} used on {machine}"),
        AuthorityEvent::UpdateCheck {
            fingerprint,
            product,
            version,
        } => format!("{fingerprint} ({product} {version}) asked for its newest release"),
        AuthorityEvent::Approved(d) => format!("approved {:?} {}", d.name, d.fingerprint),
        AuthorityEvent::Denied { name, fingerprint } => format!("denied {name:?} {fingerprint}"),
        AuthorityEvent::Revoked(d) => format!("revoked {:?} {}", d.name, d.fingerprint),
        AuthorityEvent::Withdrawn { name, fingerprint } => format!(
            "{name:?} {fingerprint} withdrew its join (its code wasn't confirmed there): not in the site"
        ),
        AuthorityEvent::CodeUsed {
            id,
            name,
            fingerprint,
        } => format!("{name:?} {fingerprint} typed join code {id}"),
        AuthorityEvent::CodeWrong {
            name,
            address,
            left,
        } => format!(
            "a wrong join code from {name:?} at {} ({left} tries left)",
            address.map(|x| x.to_string()).unwrap_or_default()
        ),
        AuthorityEvent::CodeBurned { id, replaced } => format!(
            "join code {id} {}",
            if replaced {
                "replaced by a newer one"
            } else {
                "used up by wrong tries"
            }
        ),
        AuthorityEvent::Refused { name, fingerprint } => format!(
            "refused {name:?} (denied or revoked fingerprint {fingerprint}; \"clear {fingerprint}\" to allow it again)"
        ),
    }
}

/// The events thread's parts: the authority's events, as they happen (looked at each
/// second for the stop); and the devices' comings and goings, and their reports kept.
pub(super) struct EventsThread {
    pub(super) a: Authority,
    pub(super) stop: Arc<AtomicBool>,
    /// Its lines (also into the API's log).
    pub(super) say: Arc<dyn Fn(String) + Send + Sync>,
    pub(super) api: Option<Arc<crate::SiteManagerPanel>>,
    /// The site's one event log.
    pub(super) journal: crate::journal::Journal,
    /// Each machine's last report.
    pub(super) seen: Arc<crate::host_api::LastSeen>,
    /// The link component's Site Manager side and its runtime, when it runs.
    pub(super) link_sm: Option<crate::link::server::WeakSiteManager>,
    pub(super) link_rt: Option<tokio::runtime::Handle>,
    /// The Site Manager's folder (the store's copy told of the CA's lists changing).
    pub(super) dir: PathBuf,
    /// The site's store (what the command line leaves there for a Site Manager running
    /// without its panel, [`super::CommandLineFollow`]).
    pub(super) store: idn_store::Store,
    /// The name its log lines start with ([`super::Config::log_name`]), when it has one.
    pub(super) log_name: Option<String>,
}

impl EventsThread {
    /// Started on a thread of its own (`idn-site-events`), until `stop` is set.
    pub(super) fn spawn(self) -> io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("idn-site-events".into())
            .spawn(move || self.run())
    }

    fn run(self) {
        let EventsThread {
            a,
            stop,
            say,
            api,
            journal: ev,
            seen,
            link_sm,
            link_rt,
            dir,
            store,
            log_name,
        } = self;
        // Without the panel (`--no-panel`, or it didn't start), what the command line
        // leaves while it runs is followed here, every 5 s (the panel's own look does it
        // otherwise).
        let mut follow = super::CommandLineFollow::new(log_name);
        let mut followed = std::time::Instant::now();
        let mut online = online_now(&a);
        // Machines that typed a join code, until their join is told (its method).
        let mut by_code = std::collections::BTreeSet::new();
        // The site's options' version as last sent: on a change (from the API, the
        // console or a host) every machine is sent its settings again, each the way
        // it is connected (one push, §SM.5.3: they carry unattended remote support,
        // and over the link the options, which a machine with no trust connection
        // checks tokens with; idn-link.md §L.4.8).
        let mut options_v = a.options().version;
        // The Nodes reporting on their trust connection as last looked at, and the names
        // they gave.
        let mut reporting = std::collections::BTreeSet::new();
        let mut names = std::collections::BTreeMap::<String, String>::new();
        while !stop.load(Ordering::Relaxed) {
            let e = a.recv(Duration::from_secs(1));
            let reports = a.node_reports();
            seen.note(&reports);
            // Each reporting Node's name as it says it now.
            let reported_names: std::collections::BTreeMap<String, String> = reports
                .iter()
                .filter_map(|r| Some((r.fingerprint.clone(), r.report.attr("name")?.to_owned())))
                .collect();
            let now: std::collections::BTreeSet<String> =
                reports.into_iter().map(|r| r.fingerprint).collect();
            if let (Some(sm), Some(rt)) = (link_sm.as_ref().and_then(|w| w.upgrade()), &link_rt) {
                let v = a.options().version;
                if v != options_v {
                    options_v = v;
                    let sm = sm.clone();
                    rt.spawn(async move { sm.push_site_settings().await });
                }
                // A Node that started reporting on the LAN: its settings there (one
                // on the link gets them at its hello).
                for fp in now.difference(&reporting) {
                    let (sm, fp) = (sm.clone(), fp.clone());
                    rt.spawn(async move { sm.push_machine_settings(&fp).await });
                }
                // A machine renamed on its panel: its link record follows (looked at when
                // the name it reports changes; `follow_name`), so it keeps one name once
                // it stops reporting too.
                for (fp, name) in &reported_names {
                    if names.get(fp) != Some(name) {
                        sm.follow_name(fp, name);
                    }
                }
            }
            reporting = now;
            names = reported_names;
            if api.is_none() && followed.elapsed() >= Duration::from_secs(5) {
                followed = std::time::Instant::now();
                follow.look(&a, &dir, &store);
            }
            // Relayed pairings past their life: their relays told, the host too.
            a.expire_key_requests();
            // Keys made for pairings taken back as they were sent: nobody holds
            // them, so they go.
            for key in a.take_unclaimed_keys() {
                if let Some(p) = &api {
                    let r = p.state.api_key_revoke(&serde_json::json!({"id": key}));
                    p.state.users.audit_store().write(
                        "site",
                        "",
                        "",
                        "key_request/unclaimed",
                        &serde_json::json!({"key": key}),
                        r.as_ref().err().map(String::as_str),
                    );
                    say(format!(
                        "API key {key} revoked: its pairing was taken back as it was approved"
                    ));
                }
            }
            let link = link_sm.as_ref().and_then(|w| w.upgrade());
            online_events(&a, &ev, &mut online, |fp| {
                link.as_ref()
                    .and_then(|sm| sm.machine_now(fp))
                    .map(|m| m.name)
            });
            if let Some(e) = e {
                // A machine asking for its newest release: answered (§N.42).
                if let AuthorityEvent::UpdateCheck {
                    fingerprint,
                    product,
                    ..
                } = &e
                {
                    if let Some(p) = &api {
                        p.state.answer_update_check(fingerprint, product);
                    }
                    continue;
                }
                // A named API key's use: its `last_used`, not a log line.
                if let AuthorityEvent::KeyUsed { key, machine } = &e {
                    if let Some(p) = &api {
                        p.state.key_used(key, machine);
                    }
                    continue;
                }
                if let Some(p) = &api {
                    code_audit(p, &e);
                }
                // Every join gives the machine its record (§SM.4.5), so it may
                // also open the link; a revoke here marks it (the CRL is shared).
                machine_record(
                    &a,
                    &e,
                    link_sm.as_ref().and_then(|w| w.upgrade()).as_ref(),
                    api.as_deref(),
                    &mut by_code,
                );
                // The site CA's lists changed (a join, a revoke, a leave from any
                // side): sent to the store's copy of the folder at once.
                if matches!(
                    e,
                    AuthorityEvent::Approved(_)
                        | AuthorityEvent::Revoked(_)
                        | AuthorityEvent::Left { .. }
                ) {
                    crate::files::changed(&dir);
                }
                typed_event(&ev, api.as_deref(), &e);
                say(event_line(e));
            }
        }
    }
}
