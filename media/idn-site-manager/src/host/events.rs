//! The authority's events as the host hears them: typed, as log lines, the audit's
//! join-code entries, who is online.

use super::*;
use crate::journal::{Way, machine_event};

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

/// What an authority event changes on the link component's side, and a machine's `joined`
/// for the ways of joining on the trust connection (§SM.4.1, §SM.4.5): a join by code or
/// approval is told to the link component, which journals it and makes its record only when
/// it first connects over the link (one it had before, revoked or left, is taken back); a
/// token's join made its own as it enrolled. Without the link component it is journalled
/// here. A device revoked here (the API, the console) is marked revoked in its record and
/// its link closed; one that left is marked left and its link closed, as is one whose join
/// was withdrawn after its approval took its record back.
/// `methods`: the machines that typed a join code (`CodeUsed`) or proved the site's
/// passphrase (`PassphraseUsed`), until their join is told; any other was approved.
pub(super) fn machine_record(
    a: &Authority,
    e: &AuthorityEvent,
    link: Option<&crate::link::server::SiteManager>,
    ev: &crate::journal::Journal,
    topics: &crate::topics::Topics,
    methods: &mut std::collections::BTreeMap<String, &'static str>,
) {
    match e {
        AuthorityEvent::CodeUsed { fingerprint, .. } => {
            methods.insert(fingerprint.clone(), "code");
        }
        AuthorityEvent::PassphraseUsed { fingerprint, .. } => {
            methods.insert(fingerprint.clone(), "passphrase");
        }
        AuthorityEvent::Approved(d) => {
            let method = methods.remove(&d.fingerprint).unwrap_or("approval");
            match link {
                Some(sm) => {
                    sm.machine_joined(&d.fingerprint, &d.name, method);
                    send_link_urls(a, &d.fingerprint, sm.public_urls().join(" "));
                }
                None => {
                    let topic = topics
                        .level_of(&d.fingerprint)
                        .or_else(|| idn_mqtt::topic::machine_level(&d.name));
                    let mut joined =
                        machine_event("joined", &d.fingerprint, &d.name, topic.as_deref());
                    joined["method"] = method.into();
                    joined["kind"] = serde_json::json!(d.kind);
                    ev.put(joined);
                }
            }
        }
        AuthorityEvent::Denied { fingerprint, .. }
        | AuthorityEvent::JoinFailed { fingerprint, .. } => {
            methods.remove(fingerprint);
        }
        AuthorityEvent::Withdrawn { fingerprint, .. } => {
            methods.remove(fingerprint);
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
        // A machine on the LAN held revocations this site had lost: on the list of revoked
        // machines and in the audit, as those a machine brings over its link.
        AuthorityEvent::TakenBack {
            fingerprint, taken, ..
        } => {
            if let Some(sm) = link {
                sm.taken_back(fingerprint, taken);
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

/// Where the events about machines get their names and topics: the site authority, the link
/// component's records where it runs, and the site's table of topics.
#[derive(Clone, Copy)]
pub(super) struct Names<'a> {
    pub(super) a: &'a Authority,
    pub(super) link: Option<&'a crate::link::server::SiteManager>,
    pub(super) topics: &'a crate::topics::Topics,
    pub(super) p: Option<&'a crate::SiteManagerPanel>,
}

impl Names<'_> {
    /// The machine `fp`'s name as the machine list gives it (`crate::machines::name_now`);
    /// `else_name` for one the site no longer knows.
    fn name(&self, fp: &str, else_name: &str) -> String {
        let record = self.link.and_then(|sm| sm.machine_now(fp)).map(|m| m.name);
        let name = crate::machines::name_on_site(self.a, fp, record.as_deref());
        if name.is_empty() {
            else_name.to_owned()
        } else {
            name
        }
    }

    /// The event `what` ([`machine_event`]) of the machine `fp`, with its name and topic.
    fn event(&self, what: &str, fp: &str, else_name: &str) -> serde_json::Value {
        let name = self.name(fp, else_name);
        let topic = self
            .topics
            .level_of(fp)
            .or_else(|| idn_mqtt::topic::machine_level(&name));
        machine_event(what, fp, &name, topic.as_deref())
    }
}

/// The machines on the trust connection as they are now, told where that changes something:
/// `online` with a machine's first connection, `offline` when its last is gone
/// ([`Journal::connected`](crate::journal::Journal::connected): one on the link as well is
/// told once), each with a line in the log (after `log_name` when there is one); and
/// `offline` for those connected before the start that haven't come back
/// ([`Journal::not_back`](crate::journal::Journal::not_back)).
pub(super) fn trust_events(names: Names<'_>, ev: &crate::journal::Journal, log_name: Option<&str>) {
    let mut now = std::collections::BTreeMap::<String, bool>::new();
    for d in names.a.devices().into_iter().filter(|d| !d.revoked) {
        *now.entry(d.fingerprint).or_default() |= d.online;
    }
    // One gone from the site: its `left` or `revoked` says so.
    ev.only_members(|fp| now.contains_key(fp));
    let on_site = |fp: &str| names.a.has_active_certificate(fp);
    for (fp, on) in now {
        let what = if on { "online" } else { "offline" };
        let mut who = String::new();
        let event = || {
            let mut e = names.event(what, &fp, "");
            e["transport"] = "trust".into();
            who = e["name"].as_str().unwrap_or(&fp).to_owned();
            e
        };
        let told = ev.connected(&fp, Way::Trust, on, || on_site(&fp), event);
        if told {
            crate::link::server::log_as(
                log_name,
                &format!("site manager: {who} is {what} on the LAN"),
            );
        }
    }
    for fp in ev.not_back(on_site, |fp| names.event("offline", fp, "")) {
        crate::link::server::log_as(
            log_name,
            &format!(
                "site manager: {} hasn't come back since the start: offline",
                names.name(&fp, &fp)
            ),
        );
    }
}

/// An authority event as the journal keeps it (idn-node.md §N.41). A join is
/// [`machine_record`]'s to tell, and with the link component a revoke is the link's.
pub(super) fn typed_event(ev: &crate::journal::Journal, names: Names<'_>, e: &AuthorityEvent) {
    use idn_web::problems::event;
    use serde_json::json;
    match e {
        AuthorityEvent::JoinRequested(r) => ev.put(event(
            "join_requested",
            "info",
            &format!("{} asks to join the site (code {})", r.name, r.code),
            json!({"id": r.id, "machine": r.name, "name": r.name, "kind": r.kind,
                "fingerprint": r.fingerprint, "code": r.code,
                "address": r.address.map(|x| x.to_string()), "by_code": r.by_code}),
        )),
        AuthorityEvent::JoinCancelled(id) => ev.put(event(
            "join_cancelled",
            "info",
            &format!("join request {id} withdrawn"),
            json!({"id": id}),
        )),
        AuthorityEvent::JoinFailed {
            id,
            name,
            fingerprint,
            reason,
        } => ev.put(event(
            "join_failed",
            "error",
            &format!("{name} was approved, but couldn't be put on the site: {reason}"),
            json!({"id": id, "machine": name, "name": name, "fingerprint": fingerprint,
                "reason": reason}),
        )),
        AuthorityEvent::Withdrawn { name, fingerprint } => ev.put(event(
            "join_withdrawn",
            "warning",
            &format!("{name} withdrew: its code wasn't confirmed on it"),
            json!({"machine": name, "name": name, "fingerprint": fingerprint}),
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
            json!({"id": id, "client": client, "machine": via, "name": via,
                "fingerprint": via_fingerprint, "pin": pin, "code_ok": code_ok}),
        )),
        AuthorityEvent::KeyRequestCancelled(id) => ev.put(event(
            "key_request_cancelled",
            "info",
            &format!("pairing {id} ended unanswered"),
            json!({"id": id}),
        )),
        AuthorityEvent::Left { name, fingerprint } => {
            ev.gone(fingerprint);
            ev.put(names.event("left", fingerprint, name));
        }
        AuthorityEvent::Revoked(d) if names.link.is_none() => {
            ev.gone(&d.fingerprint);
            ev.put(names.event("revoked", &d.fingerprint, &d.name));
        }
        AuthorityEvent::CodeUsed {
            id,
            name,
            fingerprint,
        } => {
            if let Some(p) = names.p {
                p.state.watch.code_ended(*id);
            }
            ev.put(event(
                "join_code_used",
                "info",
                &format!("join code {id} used by {name}"),
                json!({"id": id, "machine": name, "name": name, "fingerprint": fingerprint}),
            ));
        }
        _ => typed_problem(ev, names.p, e),
    }
}

/// The refusals and the join codes gone wrong, as the journal keeps them.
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
                json!({"machine": name, "name": name, "fingerprint": fingerprint}),
            );
        }
        AuthorityEvent::Refused { name, fingerprint } => {
            // (Once, not at each try of a machine that stays switched on.)
            ev.refused(idn_web::problems::event(
                crate::journal::JOIN_REFUSED,
                "warning",
                &format!("{name} was refused: denied or revoked before"),
                json!({"machine": name, "name": name, "fingerprint": fingerprint}),
            ));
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
                json!({"machine": name, "name": name, "tries_left": left,
                    "address": address.map(|a| a.to_string())}),
            );
        }
        AuthorityEvent::PassphraseWrong { name, address } => {
            ev.emit(
                "join_passphrase_wrong",
                "warning",
                &format!("too many wrong site passphrases, the last from {name}"),
                json!({"machine": name, "name": name,
                    "address": address.map(|a| a.to_string())}),
            );
        }
        AuthorityEvent::PassphraseStopped { name, fingerprint } => {
            ev.emit(
                "passphrase_join_off",
                "warning",
                &format!(
                    "{name} was removed and may know the site's passphrase: machines need a \
                     code or approval to join until the passphrase is changed"
                ),
                json!({"machine": name, "name": name, "fingerprint": fingerprint}),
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
        AuthorityEvent::JoinFailed {
            id,
            name,
            fingerprint,
            reason,
        } => format!(
            "join request {id}: {name:?} {fingerprint} was approved, but couldn't be put on the site: {reason}"
        ),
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
        AuthorityEvent::TakenBack {
            name,
            fingerprint,
            taken,
        } => format!(
            "{name:?} {fingerprint} holds revocations this site had lost (restored from a \
             backup?): {} machines and {} certificates revoked again",
            taken.machines.len(),
            taken.certificates
        ),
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
        AuthorityEvent::PassphraseUsed { name, fingerprint } => {
            format!("{name:?} {fingerprint} knows the site's passphrase")
        }
        AuthorityEvent::PassphraseWrong { name, address } => format!(
            "too many wrong site passphrases, the last from {name:?} ({})",
            address.map(|a| a.to_string()).unwrap_or_default()
        ),
        AuthorityEvent::PassphraseStopped { name, fingerprint } => format!(
            "{name:?} {fingerprint} may know the site's passphrase: machines need a code or approval to join until the passphrase is changed"
        ),
        AuthorityEvent::Refused { name, fingerprint } => format!(
            "refused {name:?} (denied or revoked fingerprint {fingerprint}; \"clear {fingerprint}\" to allow it again)"
        ),
    }
}

/// The events thread's parts: the authority's events, as they happen (looked at each
/// second for the stop); and the machines' comings and goings on the LAN, and their
/// reports kept.
pub(super) struct EventsThread {
    pub(super) a: Authority,
    pub(super) stop: Arc<AtomicBool>,
    /// How often it was started again after a panic.
    pub(super) beat: idn_common::heartbeat::Heartbeat,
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
    /// The machines' topics.
    pub(super) topics: crate::topics::Topics,
    /// The name its log lines start with ([`super::Config::log_name`]), when it has one.
    pub(super) log_name: Option<String>,
}

/// What the events thread remembers from one look to the next, kept over a restart of its
/// loop.
struct Looked {
    /// Without the panel (`--no-panel`, or it didn't start), what the command line leaves
    /// while it runs is followed here, every 5 s (the panel's own look does it otherwise).
    follow: super::CommandLineFollow,
    followed: std::time::Instant,
    behind: crate::files::BehindTold,
    /// Machines that typed a join code or proved the passphrase, until their join is told:
    /// its method.
    methods: std::collections::BTreeMap<String, &'static str>,
    /// The site's options' version as last sent: on a change (from the API, the console or
    /// a host) every machine is sent its settings again, each the way it is connected (one
    /// push, §SM.5.3: they carry unattended remote support, and over the link the options,
    /// which a machine with no trust connection checks tokens with; idn-link.md §L.4.8).
    options_v: u64,
    /// The Nodes reporting on their trust connection as last looked at, and the names they
    /// gave.
    reporting: std::collections::BTreeSet<String>,
    names: std::collections::BTreeMap<String, String>,
}

impl EventsThread {
    /// Started on a thread of its own (`idn-site-events`), until `stop` is set. A panic in
    /// its loop is followed by another go at it, with what it remembered. (It ended the
    /// thread: the site heard of no join, no machine online or offline, until a restart,
    /// while all else went on.)
    pub(super) fn spawn(self) -> io::Result<std::thread::JoinHandle<()>> {
        std::thread::Builder::new()
            .name("idn-site-events".into())
            .spawn(move || self.run())
    }

    fn run(self) {
        let mut looked = Looked {
            follow: super::CommandLineFollow::new(self.log_name.clone()),
            followed: std::time::Instant::now(),
            behind: Default::default(),
            methods: Default::default(),
            options_v: self.a.options().version,
            reporting: Default::default(),
            names: Default::default(),
        };
        let what = "the site's events thread";
        idn_common::heartbeat::keep_running(what, &self.stop, &self.beat, || {
            if self.beat.restarts() > 0 {
                (self.say)(format!("{what} stopped on an error and was started again"));
            }
            self.looks(&mut looked);
        });
    }

    /// The loop: an event taken or a second passed, then a look at the rest, until `stop`.
    fn looks(&self, looked: &mut Looked) {
        let EventsThread {
            a,
            stop,
            beat: _,
            say,
            api,
            journal: ev,
            seen,
            link_sm,
            link_rt,
            dir,
            store,
            topics,
            log_name,
        } = self;
        let Looked {
            follow,
            followed,
            behind,
            methods,
            options_v,
            reporting,
            names,
        } = looked;
        while !stop.load(Ordering::Relaxed) {
            let e = a.recv(Duration::from_secs(1));
            let reports = a.node_reports();
            seen.note(&reports);
            // Each reporting Node's name as it says it now (one set on purpose).
            let reported_names: std::collections::BTreeMap<String, String> = reports
                .iter()
                .filter_map(|r| {
                    let name = crate::machines::reported_name(&r.report)?;
                    Some((r.fingerprint.clone(), name.to_owned()))
                })
                .collect();
            let now: std::collections::BTreeSet<String> =
                reports.into_iter().map(|r| r.fingerprint).collect();
            if let (Some(sm), Some(rt)) = (link_sm.as_ref().and_then(|w| w.upgrade()), link_rt) {
                let v = a.options().version;
                if v != *options_v {
                    *options_v = v;
                    let sm = sm.clone();
                    rt.spawn(async move { sm.push_site_settings().await });
                }
                // A Node that started reporting on the LAN: its settings there (one
                // on the link gets them at its hello).
                for fp in now.difference(reporting) {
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
            *reporting = now;
            *names = reported_names;
            if followed.elapsed() >= Duration::from_secs(5) {
                *followed = std::time::Instant::now();
                if api.is_none() {
                    follow.look(a, dir, store);
                }
                behind.look(store, ev);
            }
            // Relayed pairings past their life: their relays told, the host too.
            a.expire_key_requests();
            // Keys made for pairings taken back as they were sent: nobody holds
            // them, so they go.
            for key in a.take_unclaimed_keys() {
                if let Some(p) = api {
                    let r = p.state.api_key_revoke(&serde_json::json!({"id": key}));
                    p.state.users.audit_store().write(
                        "site",
                        "",
                        "",
                        "key_request/unclaimed",
                        &serde_json::json!({"key": key}),
                        r.as_ref().err().map(|e| e.text.as_str()),
                    );
                    say(format!(
                        "API key {key} revoked: its pairing was taken back as it was approved"
                    ));
                }
            }
            let link = link_sm.as_ref().and_then(|w| w.upgrade());
            let names = Names {
                a,
                link: link.as_ref(),
                topics,
                p: api.as_deref(),
            };
            if let Some(e) = e {
                // A machine asking for its newest release: answered (§N.42).
                if let AuthorityEvent::UpdateCheck {
                    fingerprint,
                    product,
                    ..
                } = &e
                {
                    if let Some(p) = api {
                        p.state.answer_update_check(fingerprint, product);
                    }
                    continue;
                }
                // A named API key's use: its `last_used`, not a log line.
                if let AuthorityEvent::KeyUsed { key, machine } = &e {
                    if let Some(p) = api {
                        p.state.key_used(key, machine);
                    }
                    continue;
                }
                if let Some(p) = api {
                    code_audit(p, &e);
                }
                // Every join gives the machine its record (§SM.4.5), so it may
                // also open the link; a revoke here marks it (the CRL is shared).
                machine_record(a, &e, link.as_ref(), ev, topics, methods);
                // The site CA's lists changed (a join, a revoke, a leave from any
                // side): sent to the store's copy of the folder at once.
                if matches!(
                    e,
                    AuthorityEvent::Approved(_)
                        | AuthorityEvent::Revoked(_)
                        | AuthorityEvent::Left { .. }
                        | AuthorityEvent::TakenBack { .. }
                ) {
                    crate::files::changed(dir);
                }
                typed_event(ev, names, &e);
                say(event_line(e));
            }
            // (A denial taken back, from any side: a refusal after it is told again.)
            ev.let_in(|fp| a.is_denied(fp));
            // (After the event: a machine that joined is `joined`, then `online`.)
            trust_events(names, ev, log_name.as_deref());
        }
    }
}
