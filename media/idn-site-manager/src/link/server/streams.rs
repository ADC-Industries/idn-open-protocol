//! Live streams over the link at the Site Manager (idn-link.md §L.9.3): the site's services
//! machines open (a TCP target, a machine's service relayed, or a handler the hosting
//! program registered with [`SiteManager::serve_streams`]), and the machines' services the
//! application opens ([`SiteManager::open_stream`], the API's WebSocket
//! `GET /api/machines/{fp}/streams/{service}`).
//!
//! At most [`LinkLimits::stream_max`] streams are open on one machine's link, both ways; a
//! stream with no bytes either way for [`LinkLimits::stream_idle`] is ended; a link that drops
//! ends its streams. Each open and refusal is logged with the machine, the service and
//! the reason; the audit records `stream.open` and `stream.refused` once a minute per
//! machine and service.

use super::*;
use idn_common::code::{Code, Refusal};
use idn_link::stream::{self, Counter, LinkStream};
use idn_link::transport::{Recv, Send};
use std::collections::HashSet;

/// How long a TCP target may take to accept.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// One audit record per machine, service and outcome in this long.
const AUDIT_EVERY: Duration = Duration::from_secs(60);
/// The service named in what is noted of a machine's streams to services there are none of:
/// the name is the machine's own text.
const NO_SERVICE: &str = "(unknown)";
/// How long a relayed stream's target machine may take to answer: less than the opener
/// waits ([`stream::OPEN_TIMEOUT`]), so the opener hears the reason rather than giving up.
const RELAY_OPEN_TIMEOUT: Duration = stream::OPEN_TIMEOUT.saturating_sub(Duration::from_secs(10));

/// A service at the site that machines may open (idn-link.md §L.9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// Its name (`app.api`): lower-case letters, digits, `.`, `-`, `_`; not `idn.`.
    pub name: String,
    /// Where its streams go.
    pub target: Target,
    /// Which machines may open it: any whose tags include one of these (`key=value`, or
    /// `key` for any value); empty: every machine of the site.
    pub tags: Vec<String>,
}

/// Where a site service's streams go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A TCP address the Site Manager connects to (`127.0.0.1:8080`).
    Tcp(String),
    /// A machine's service (`machine:NAME/service`): opened on that machine (by name or
    /// fingerprint), bytes copied both ways; the target sees who opened it.
    Machine {
        /// The machine's name or fingerprint.
        machine: String,
        /// Its service.
        service: String,
    },
    /// The handler the hosting program registers ([`SiteManager::serve_streams`]).
    Handler,
}

/// The site services from text: `name=target` comma separated, each target `host:port`,
/// `machine:NAME/service` or `handler`, optionally followed by `@tag|tag` (the tags that
/// may open it: `@role=remote|plant=PD`). `IDN_LINK_SERVICES`'s form.
pub fn parse_services(v: &str) -> io::Result<Vec<Service>> {
    let bad = |m: String| idn_common::err::invalid_input(format!("IDN_LINK_SERVICES: {m}"));
    let mut out: Vec<Service> = Vec::new();
    for one in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (name, rest) = one
            .split_once('=')
            .ok_or_else(|| bad(format!("{one}: name=target")))?;
        let name = name.trim();
        if !wire::valid_kind(name) || name.starts_with("idn.") {
            return Err(bad(format!(
                "{name}: a name of lower-case letters, digits, '.', '-', '_' (not idn.)"
            )));
        }
        let (target, tags) = match rest.split_once('@') {
            Some((t, tags)) => (
                t.trim(),
                tags.split('|')
                    .map(|t| t.trim().to_owned())
                    .filter(|t| !t.is_empty())
                    .collect(),
            ),
            None => (rest.trim(), Vec::new()),
        };
        let target = if target == "handler" {
            Target::Handler
        } else if let Some(m) = target.strip_prefix("machine:") {
            let (machine, service) = m
                .rsplit_once('/')
                .ok_or_else(|| bad(format!("{target}: machine:NAME/service")))?;
            if machine.is_empty() || !wire::valid_kind(service) {
                return Err(bad(format!("{target}: machine:NAME/service")));
            }
            Target::Machine {
                machine: machine.to_owned(),
                service: service.to_owned(),
            }
        } else {
            match target.rsplit_once(':') {
                Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok_and(|p| p != 0) => {
                    Target::Tcp(target.to_owned())
                }
                _ => {
                    return Err(bad(format!(
                        "{target}: host:port, machine:NAME/service or handler"
                    )));
                }
            }
        };
        if out.iter().any(|s| s.name == name) {
            return Err(bad(format!("{name}: named twice")));
        }
        out.push(Service {
            name: name.to_owned(),
            target,
            tags,
        });
    }
    Ok(out)
}

/// Whether a machine with `machine_tags` may open a service limited to `allowed`.
pub fn tags_allow(allowed: &[String], machine_tags: &BTreeMap<String, String>) -> bool {
    allowed.is_empty()
        || allowed.iter().any(|t| match t.split_once('=') {
            Some((k, v)) => machine_tags.get(k).is_some_and(|have| have == v),
            None => machine_tags.contains_key(t.as_str()),
        })
}

/// A stream a machine opened to a service served in-process ([`SiteManager::serve_streams`]).
pub struct Incoming {
    /// The machine's fingerprint.
    pub machine: String,
    /// The machine's name.
    pub name: String,
    /// The service asked for.
    pub service: String,
    /// The item's JSON payload (`{}` from a Node).
    pub payload: serde_json::Value,
    /// The bytes both ways.
    pub stream: LinkStream,
}

impl std::fmt::Debug for Incoming {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Incoming")
            .field("machine", &self.machine)
            .field("name", &self.name)
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

/// What takes an in-process service's streams: called once per stream, on the Site
/// Manager's runtime (spawn for anything long).
pub type Handler = Arc<dyn Fn(Incoming) + std::marker::Send + Sync>;

/// The streams' state: the handlers, the open streams per machine, the audit's last notes.
#[derive(Default)]
pub(crate) struct State {
    handlers: Mutex<HashMap<String, (stream::Class, Handler)>>,
    /// Services relayed to a machine by the hosting program ([`SiteManager::relay_streams`]).
    relays: Mutex<HashMap<String, Target>>,
    /// Relays' target machines written by name: the fingerprint each name was first found to
    /// be, when the relay was set where it can be, kept in the site's store ([`NAMES_ROW`])
    /// until a relay by that name is set again. (Names are the machines' own: another one
    /// taking the name stopped the relay, or got its streams.)
    named: Mutex<HashMap<String, String>>,
    /// Those of [`named`](Self::named) from an earlier run that no relay was set by since: a
    /// hosting program sets its relays anew at each start, which doesn't move them.
    from_before: Mutex<HashSet<String>>,
    /// One save of [`named`](Self::named) at a time.
    naming: Mutex<()>,
    open: Mutex<HashMap<String, Counter>>,
    audited: Mutex<HashMap<(String, String, &'static str), std::time::Instant>>,
}

/// The row of the site's store with the relays' machines by name ([`State::named`]).
const NAMES_ROW: &str = "relay-machines.json";

impl State {
    /// Nothing served or open, and the relays' machines by name as `store` has them.
    pub(super) fn load(store: &Store, cfg: &Config) -> io::Result<State> {
        let named: HashMap<String, String> =
            crate::site_state::load(store, &cfg.data_dir, NAMES_ROW, cfg.log_name.as_deref())?
                .unwrap_or_default();
        Ok(State {
            from_before: Mutex::new(named.keys().cloned().collect()),
            named: Mutex::new(named),
            ..Default::default()
        })
    }
}

impl SiteManager {
    /// Serves `name` in-process (idn-link.md §L.9.3): each stream a machine opens to it goes
    /// to `handler`. A service of that name in [`LinkLimits::services`] (target `handler`)
    /// sets which machines may; without one, every machine of the site may. Replaces one
    /// served under that name. Its side of each stream is sent in `class` (or the class
    /// the opener asked for, [`stream::class_in`]).
    pub fn serve_streams(
        &self,
        name: &str,
        class: stream::Class,
        handler: impl Fn(Incoming) + std::marker::Send + Sync + 'static,
    ) -> io::Result<()> {
        if !wire::valid_kind(name) || name.starts_with("idn.") {
            return Err(idn_common::err::invalid_input(
                "service: lower-case letters, digits, '.', '-', '_'; not idn.",
            ));
        }
        self.0
            .streams
            .handlers
            .lock_ok()
            .insert(name.to_owned(), (class, Arc::new(handler)));
        Ok(())
    }

    /// Relays the site service `name` to `machine`'s service `service` (the machine by
    /// name or fingerprint), as a [`Target::Machine`] in [`LinkLimits::services`] does, set
    /// while running; `None`: no longer. A service of that name in
    /// [`LinkLimits::services`] comes first; one served in-process ([`serve_streams`](Self::serve_streams))
    /// is used only while no relay is set.
    ///
    /// A machine given by name stays the one the name is now, whatever machine takes the
    /// name later, also after a restart: the first relay set by that name since the start
    /// keeps the machine it was. Set once more, it is the machine of that name then.
    pub fn relay_streams(&self, name: &str, to: Option<(&str, &str)>) -> io::Result<()> {
        if !wire::valid_kind(name) || name.starts_with("idn.") {
            return Err(idn_common::err::invalid_input(
                "service: lower-case letters, digits, '.', '-', '_'; not idn.",
            ));
        }
        let streams = &self.0.streams;
        match to {
            Some((machine, service)) => {
                if !streams.from_before.lock_ok().remove(machine) {
                    // (The machine its name is now.)
                    self.name_let_go(machine);
                }
                streams.relays.lock_ok().insert(
                    name.to_owned(),
                    Target::Machine {
                        machine: machine.to_owned(),
                        service: service.to_owned(),
                    },
                );
                self.pin_name(machine);
            }
            None => {
                let was = streams.relays.lock_ok().remove(name);
                if let Some(Target::Machine { machine, .. }) = was
                    && !self.relayed_to(&machine)
                {
                    self.name_let_go(&machine);
                }
            }
        }
        Ok(())
    }

    /// Whether a relay goes to `machine`, as written.
    fn relayed_to(&self, machine: &str) -> bool {
        let to = |t: &Target| matches!(t, Target::Machine { machine: m, .. } if m == machine);
        self.0.cfg.link.services.iter().any(|s| to(&s.target))
            || self.0.streams.relays.lock_ok().values().any(to)
    }

    /// The machines of the relays in [`LinkLimits::services`] written by name, found at the
    /// start.
    pub(super) fn pin_services(&self) {
        for s in &self.0.cfg.link.services {
            if let Target::Machine { machine, .. } = &s.target {
                self.pin_name(machine);
            }
        }
    }

    /// The machine a relay's `name` is now kept as the relay's, when it is one machine's.
    /// (Found at the first stream only, another machine could take the name before it.)
    fn pin_name(&self, name: &str) {
        if self.0.streams.named.lock_ok().contains_key(name) {
            return;
        }
        // (Not to be read now: found at the first stream.)
        let Ok(all) = self.machines() else {
            return;
        };
        if all.iter().any(|m| m.fingerprint == name) {
            return;
        }
        if let [m] = &called(&all, name)[..] {
            self.keep_name(name, &m.fingerprint);
            self.save_names();
        }
    }

    /// `name` is machine `fp` for the relays from now on, unless it is one already; whether
    /// that is new (to be saved, [`save_names`](Self::save_names)).
    fn keep_name(&self, name: &str, fp: &str) -> bool {
        let mut named = self.0.streams.named.lock_ok();
        if named.contains_key(name) {
            return false;
        }
        named.insert(name.to_owned(), fp.to_owned());
        true
    }

    /// The relays' `name` is no machine's any more.
    fn name_let_go(&self, name: &str) {
        self.0.streams.from_before.lock_ok().remove(name);
        if self.0.streams.named.lock_ok().remove(name).is_some() {
            self.save_names();
        }
    }

    /// The relays' machines by name written to the site's store (a commit).
    fn save_names(&self) {
        let _one = self.0.streams.naming.lock_ok();
        // (By name: the row reads the same whatever the map's order.)
        let named: BTreeMap<String, String> = {
            let named = self.0.streams.named.lock_ok();
            named.iter().map(|(n, f)| (n.clone(), f.clone())).collect()
        };
        if let Err(e) = crate::site_state::save(&self.0.store, NAMES_ROW, &named) {
            self.log(&format!("site manager: the relays' machines: {e}"));
        }
    }

    /// Opens a machine's service (its Node's `[[service]]` or its host's handler,
    /// idn-link.md §L.9.3): raw bytes both ways until either side ends. `NotConnected`:
    /// the machine isn't linked; `NotFound`: no such service there; `PermissionDenied`:
    /// refused (too many streams); `ConnectionRefused`: its target unreachable. Both sides
    /// send in `class` (realtime before normal before bulk on the link).
    pub async fn open_stream(
        &self,
        fp: &str,
        service: &str,
        class: stream::Class,
    ) -> io::Result<LinkStream> {
        // (No name: the program itself, and no user of the site.)
        let by = opened_by("", Role::Operator);
        self.open_told(fp, service, by, "app", class).await
    }

    /// [`open_stream`](Self::open_stream) for `user`, signed in with `role`: the machine is
    /// told both, and it is audited as theirs.
    pub(crate) async fn open_stream_by(
        &self,
        fp: &str,
        service: &str,
        user: &str,
        role: Role,
        class: stream::Class,
    ) -> io::Result<LinkStream> {
        let by = opened_by(user, role);
        self.open_told(fp, service, by, user, class).await
    }

    /// Opens `service` on machine `fp` with `payload`, logged and audited as `user`'s.
    async fn open_told(
        &self,
        fp: &str,
        service: &str,
        payload: serde_json::Value,
        user: &str,
        class: stream::Class,
    ) -> io::Result<LinkStream> {
        let r = self
            .open_on(fp, service, payload, stream::OPEN_TIMEOUT, class)
            .await;
        let detail = match &r {
            Ok(_) => None,
            Err(e) => Some(e.to_string()),
        };
        self.stream_noted(fp, service, user, "to the machine", detail.as_deref());
        r
    }

    /// Opens `service` on machine `fp`'s link with `payload`, counted on its link, waiting
    /// at most `wait` for the answer, sent in `class`.
    async fn open_on(
        &self,
        fp: &str,
        service: &str,
        payload: serde_json::Value,
        wait: Duration,
        class: stream::Class,
    ) -> io::Result<LinkStream> {
        let link = self
            .0
            .online
            .lock_ok()
            .get(fp)
            .map(|(l, _, _)| l.clone())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::NotConnected, "the machine isn't connected")
            })?;
        let slot = self.stream_slot(fp).ok_or_else(|| {
            Code::TooMany.io_as(
                io::ErrorKind::PermissionDenied,
                format_args!("{service}: refused: {}", stream::TOO_MANY),
            )
        })?;
        let idle = Some(self.0.cfg.link.stream_idle);
        stream::open_within(&link, service, &payload, idle, Some(slot), wait, class).await
    }

    /// A slot on machine `fp`'s counter, if under the cap. Taken under the map's lock, which
    /// also drops the other machines' counters with nothing open (a revoked or deleted
    /// machine's stays no longer than its last stream): none is dropped while a slot is
    /// being taken on it, so one machine never has two counters.
    fn stream_slot(&self, fp: &str) -> Option<stream::Slot> {
        let mut open = self.0.streams.open.lock_ok();
        open.retain(|k, c| k == fp || c.now() > 0);
        open.entry(fp.to_owned())
            .or_default()
            .take(self.0.cfg.link.stream_max)
    }

    /// Streams open now on machine `fp`'s link, both ways.
    pub fn streams_open(&self, fp: &str) -> usize {
        self.0
            .streams
            .open
            .lock_ok()
            .get(fp)
            .map_or(0, Counter::now)
    }

    /// The application's stream to machine `fp`'s `service` ended before its two ends did,
    /// and why: logged, and audited as `user`'s.
    pub(crate) fn stream_cut(&self, fp: &str, service: &str, user: &str, why: &str) {
        self.log(&format!(
            "site manager: stream {service} to {fp} ended: {why}"
        ));
        self.audit(
            user,
            fp,
            "stream.ended",
            serde_json::json!({"service": service, "reason": why}),
        );
    }

    /// Logs a stream opened (`why` `None`) or refused, and audits it at most once a minute
    /// per machine, service and outcome.
    fn stream_noted(&self, fp: &str, service: &str, user: &str, way: &str, why: Option<&str>) {
        let name = self
            .machine(fp)
            .map(|m| m.name)
            .unwrap_or_else(|| fp.to_owned());
        match why {
            None => self.log(&format!(
                "site manager: stream {service} opened ({way}, {name})"
            )),
            Some(w) => self.log(&format!(
                "site manager: stream {service} refused ({way}, {name}): {w}"
            )),
        }
        let action = if why.is_none() {
            "stream.open"
        } else {
            "stream.refused"
        };
        let now = std::time::Instant::now();
        {
            let mut a = self.0.streams.audited.lock_ok();
            let key = (fp.to_owned(), service.to_owned(), action);
            if a.get(&key)
                .is_some_and(|t| now.duration_since(*t) < AUDIT_EVERY)
            {
                return;
            }
            a.retain(|_, t| now.duration_since(*t) < AUDIT_EVERY);
            a.insert(key, now);
        }
        self.audit(
            user,
            fp,
            action,
            serde_json::json!({"service": service, "way": way, "reason": why}),
        );
    }

    /// An `OP_STREAM` a machine opened (idn-link.md §L.9.3): to the site service's target,
    /// refused over the cap or for its tags, unknown otherwise.
    pub(super) async fn machine_stream(&self, fp: &str, it: Item, s: Send, r: Recv) {
        let service = it.kind.clone();
        if !wire::valid_kind(&service) {
            let why = Code::BadRequest.why("a service's name: letters, digits, '.', '-', '_'");
            self.unknown_noted(fp, &why.text);
            return stream::refuse(s, wire::ST_REFUSED, why).await;
        }
        let payload: serde_json::Value =
            serde_json::from_slice(&it.payload).unwrap_or_else(|_| serde_json::json!({}));
        let Some(m) = self.machine(fp) else {
            return self
                .stream_refused(
                    fp,
                    &service,
                    s,
                    wire::ST_REFUSED,
                    Code::NotFound.why("unknown machine"),
                )
                .await;
        };
        let Some(slot) = self.stream_slot(fp) else {
            return self
                .stream_refused(
                    fp,
                    &service,
                    s,
                    wire::ST_REFUSED,
                    Code::TooMany.why(stream::TOO_MANY),
                )
                .await;
        };
        let handler = self.0.streams.handlers.lock_ok().get(&service).cloned();
        let svc = self
            .0
            .cfg
            .link
            .services
            .iter()
            .find(|x| x.name == service)
            .cloned();
        if let Some(svc) = &svc
            && !tags_allow(&svc.tags, &m.tags)
        {
            let why = Code::NotAllowed.why("not allowed for this machine (its tags)");
            return self
                .stream_refused(fp, &service, s, wire::ST_REFUSED, why)
                .await;
        }
        let idle = Some(self.0.cfg.link.stream_idle);
        // The opener's class, else (to a handler) the handler's.
        let asked = stream::class_in(&payload);
        let target = svc
            .map(|x| x.target)
            .or_else(|| self.0.streams.relays.lock_ok().get(&service).cloned());
        match target {
            Some(Target::Tcp(addr)) => {
                let tcp = match tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    tokio::net::TcpStream::connect(addr.as_str()),
                )
                .await
                {
                    Ok(Ok(t)) => t,
                    Ok(Err(e)) => {
                        let why = Code::OutsideFailed.why(format_args!("{addr}: {e}"));
                        return self
                            .stream_refused(fp, &service, s, wire::ST_ERROR, why)
                            .await;
                    }
                    Err(_) => {
                        let why = Code::Timeout.why(format_args!("{addr}: no answer"));
                        return self
                            .stream_refused(fp, &service, s, wire::ST_ERROR, why)
                            .await;
                    }
                };
                let _ = tcp.set_nodelay(true);
                let class = asked.unwrap_or_default();
                let Ok(mut st) = stream::accept(s, r, idle, Some(slot), class).await else {
                    return;
                };
                self.stream_noted(fp, &service, "link", "from the machine", None);
                let mut tcp = tcp;
                let _ = stream::splice(&mut st, &mut tcp).await;
            }
            Some(Target::Machine {
                machine,
                service: theirs,
            }) => {
                let to = match self.machine_named(&machine) {
                    Ok(to) => to,
                    Err(why) => {
                        return self
                            .stream_refused(fp, &service, s, wire::ST_ERROR, why)
                            .await;
                    }
                };
                // Both hops in the opener's class: a relay is no shared queue of its own.
                let class = asked.unwrap_or_default();
                let from = serde_json::json!({"from": {"fp": fp, "name": m.name}});
                let mut other = match self
                    .open_on(&to, &theirs, from, RELAY_OPEN_TIMEOUT, class)
                    .await
                {
                    Ok(o) => o,
                    Err(e) => {
                        let why = Refusal::from(e).said(|e| format!("{machine}: {e}"));
                        return self
                            .stream_refused(fp, &service, s, wire::ST_ERROR, why)
                            .await;
                    }
                };
                let Ok(mut st) = stream::accept(s, r, idle, Some(slot), class).await else {
                    return;
                };
                self.stream_noted(fp, &service, "link", "from the machine", None);
                self.stream_noted(&to, &theirs, "link", "relayed to the machine", None);
                let _ = stream::splice(&mut st, &mut other).await;
            }
            Some(Target::Handler) | None => {
                let Some((theirs, h)) = handler else {
                    let (st, why) = if svc_known(&self.0.cfg.link.services, &service) {
                        (wire::ST_ERROR, Code::NotRunning.why("not served now"))
                    } else {
                        let why = Code::NotFound.why("no such service");
                        self.unknown_noted(fp, &why.text);
                        return stream::refuse(s, wire::ST_UNKNOWN, why).await;
                    };
                    return self.stream_refused(fp, &service, s, st, why).await;
                };
                let class = asked.unwrap_or(theirs);
                let Ok(st) = stream::accept(s, r, idle, Some(slot), class).await else {
                    return;
                };
                self.stream_noted(fp, &service, "link", "from the machine", None);
                h(Incoming {
                    machine: fp.to_owned(),
                    name: m.name,
                    service,
                    payload,
                    stream: st,
                });
            }
        }
    }

    /// A machine's stream to a service there is none of, noted once a minute whatever names it
    /// asks for. (Each new name was a line of the log and of the audit.)
    fn unknown_noted(&self, fp: &str, why: &str) {
        let key = (fp.to_owned(), NO_SERVICE.to_owned(), "stream.refused");
        let noted = self.0.streams.audited.lock_ok().get(&key).copied();
        if noted.is_none_or(|t| t.elapsed() >= AUDIT_EVERY) {
            self.stream_noted(fp, NO_SERVICE, "link", "from the machine", Some(why));
        }
    }

    /// Refuses a machine's stream with `status` and why, noted.
    async fn stream_refused(&self, fp: &str, service: &str, s: Send, status: u8, why: Refusal) {
        self.stream_noted(fp, service, "link", "from the machine", Some(&why.text));
        stream::refuse(s, status, why).await;
    }

    /// A relay's target machine, by fingerprint (exactly), by name or, of several with one
    /// name, by `NAME (start of its fingerprint)`: its fingerprint while it is linked, else
    /// why not. A name resolves only when exactly one machine record that
    /// isn't revoked (online or not) has it: names are the machines' own, so two with the
    /// same one are refused, and named, rather than guessed between. The machine a name was first found
    /// to be stays the relay's ([`State::named`]), whatever other machine takes the name.
    fn machine_named(&self, name: &str) -> Result<String, Refusal> {
        if self.0.online.lock_ok().contains_key(name) {
            return Ok(name.to_owned());
        }
        let named = self.0.streams.named.lock_ok().get(name).cloned();
        let all = self
            .machines()
            .map_err(|e| Refusal::from(e).said(|e| format!("{name}: {e}")))?;
        if all.iter().any(|m| m.fingerprint == name) {
            return Err(Code::MachineOffline.why(format_args!("{name}: not linked now")));
        }
        let same: Vec<&Machine> = match &named {
            Some(fp) => (all.iter())
                .filter(|m| !m.revoked && m.fingerprint == *fp)
                .collect(),
            None => called(&all, name),
        };
        match &same[..] {
            [] if named.is_some() => Err(Code::NotFound.why(format_args!(
                "{name}: the machine it was is gone from the site; set the relay again, by the \
                 new machine's fingerprint"
            ))),
            [] => Err(Code::NotFound.why(format_args!("{name}: no such machine"))),
            [_, _, ..] => Err(Code::Conflict.why(format_args!(
                "{name}: {} machines have this name: {}: use one of these, or its fingerprint",
                same.len(),
                told_apart(&same)
            ))),
            [m] => {
                if self.keep_name(name, &m.fingerprint) {
                    // (Off the runtime's workers: a commit.)
                    let me = self.clone();
                    self.0.rt.spawn_blocking(move || me.save_names());
                }
                if self.0.online.lock_ok().contains_key(&m.fingerprint) {
                    Ok(m.fingerprint.clone())
                } else {
                    Err(Code::MachineOffline.why(format_args!("{name}: not linked now")))
                }
            }
        }
    }
}

/// What a machine is told of who opened a stream to it here: their name as signed in ("" the
/// program the Site Manager runs in) and their role.
fn opened_by(user: &str, role: Role) -> serde_json::Value {
    serde_json::json!({"user": {"name": user, "role": role.as_str()}})
}

/// The characters of a fingerprint that tell machines of one name apart, at least.
const FP_START: usize = 6;

/// The machines `name` is, of `all` but the revoked ones: those of that name; with none, the
/// one it is written of as `NAME (start of its fingerprint)`.
fn called<'a>(all: &'a [Machine], name: &str) -> Vec<&'a Machine> {
    let named = |f: &dyn Fn(&Machine) -> bool| -> Vec<&'a Machine> {
        all.iter().filter(|m| !m.revoked && f(m)).collect()
    };
    let same = named(&|m| m.name == name);
    if !same.is_empty() {
        return same;
    }
    let one = name
        .strip_suffix(')')
        .and_then(|n| n.rsplit_once(" ("))
        .filter(|(_, start)| start.len() >= FP_START);
    let Some((name, start)) = one else {
        return Vec::new();
    };
    let start = start.to_ascii_lowercase();
    named(&|m| m.name == name && m.fingerprint.starts_with(&start))
}

/// Machines of one name as [`called`] takes each: with as much of their fingerprints as
/// tells them apart; the first few of many.
fn told_apart(same: &[&Machine]) -> String {
    const SAID: usize = 8;
    let start = |m: &Machine, n: usize| m.fingerprint.chars().take(n).collect::<String>();
    let apart = |n: usize| {
        let starts: std::collections::BTreeSet<_> = same.iter().map(|m| start(m, n)).collect();
        starts.len() == same.len()
    };
    let n = (FP_START..64).find(|n| apart(*n)).unwrap_or(64);
    let mut list: Vec<String> = (same.iter().take(SAID))
        .map(|m| format!("{} ({})", m.name, start(m, n)))
        .collect();
    if same.len() > SAID {
        list.push("…".into());
    }
    list.join(", ")
}

fn svc_known(services: &[Service], name: &str) -> bool {
    services.iter().any(|s| s.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_services_setting_is_read() {
        let v = parse_services(
            "app.api=127.0.0.1:8080, remote.preview=machine:STAGE-PC/remote.preview@role=desk|plant, \
             app.events=handler",
        )
        .unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].target, Target::Tcp("127.0.0.1:8080".into()));
        assert!(v[0].tags.is_empty());
        assert_eq!(
            v[1].target,
            Target::Machine {
                machine: "STAGE-PC".into(),
                service: "remote.preview".into()
            }
        );
        assert_eq!(v[1].tags, vec!["role=desk".to_owned(), "plant".to_owned()]);
        assert_eq!(v[2].target, Target::Handler);
        for bad in [
            "app.api",
            "App=127.0.0.1:1",
            "idn.own=127.0.0.1:1",
            "a=127.0.0.1",
            "a=127.0.0.1:0",
            "a=machine:PC",
            "a=127.0.0.1:1,a=127.0.0.1:2",
        ] {
            assert!(parse_services(bad).is_err(), "{bad}");
        }
        assert!(parse_services("").unwrap().is_empty());
    }

    async fn site(d: &idn_common::testing::TempDir) -> SiteManager {
        // (A Site Manager stopped just before lets its store go a moment after its stop.)
        let until = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let started = SiteManager::start(Config {
                data_dir: d.path().to_owned(),
                off_site: OffSite {
                    stun: Vec::new(),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await;
            match started {
                Err(e)
                    if e.to_string().contains("already open")
                        && std::time::Instant::now() < until =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                other => return other.unwrap(),
            }
        }
    }

    /// A relay by name goes on to the machine the name first was: another machine taking the
    /// name neither stops it nor gets its streams, also once the first is revoked; set again,
    /// it is the machine of that name now. The name taken is told, once, and its end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relays_name_stays_its_machines() {
        let d = idn_common::testing::TempDir::new("idn-sm-relay-name");
        let sm = site(&d).await;
        let (one, two) = ("a1".repeat(32), "b2".repeat(32));
        let known = |fp: &str, name: &str| {
            sm.record_at_link(fp, &serde_json::json!({ "name": name }))
                .unwrap();
        };
        known(&one, "STAGE");
        known(&two, "BOOTH");
        // (Neither is linked: found, and offline.)
        let code = || sm.machine_named("STAGE").unwrap_err().code;
        assert_eq!(code(), Code::MachineOffline);
        sm.follow_name(&two, "STAGE");
        sm.follow_name(&two, "stage 2");
        let told: Vec<_> = sm
            .journal_after(0, 100)
            .unwrap()
            .into_iter()
            .filter(|e| e["event"] == "name_taken")
            .collect();
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0]["other"] == one.as_str() && told[1]["over"] == true);
        sm.follow_name(&two, "STAGE");
        assert_eq!(code(), Code::MachineOffline, "not two of one name");
        sm.machine_revoked(&one);
        assert_eq!(code(), Code::NotFound, "never the other machine");
        sm.relay_streams("remote.preview", Some(("STAGE", "remote.preview")))
            .unwrap();
        assert_eq!(code(), Code::MachineOffline, "the one of that name now");
        sm.shutdown().await;
    }

    /// Of two machines with one name neither is guessed: both are said, each as it can be
    /// asked for, and asked for so each is the one meant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn machines_of_one_name_are_told_apart() {
        let d = idn_common::testing::TempDir::new("idn-sm-relay-same-name");
        let sm = site(&d).await;
        let (one, two) = ("a1".repeat(32), format!("a1a1a1b2{}", "0".repeat(56)));
        for fp in [&one, &two] {
            sm.record_at_link(fp, &serde_json::json!({ "name": "STAGE" }))
                .unwrap();
        }
        let why = sm.machine_named("STAGE").unwrap_err();
        assert_eq!(why.code, Code::Conflict);
        for name in ["STAGE (a1a1a1a)", "STAGE (a1a1a1b)"] {
            assert!(why.text.contains(name), "{}", why.text);
            assert_eq!(
                sm.machine_named(name).unwrap_err().code,
                Code::MachineOffline
            );
        }
        let named = |n: &str| sm.0.streams.named.lock_ok().get(n).cloned();
        assert_eq!(named("STAGE (a1a1a1b)"), Some(two));
        assert_eq!(named("STAGE"), None);
        // Too little of it, or another's: no machine.
        for name in ["STAGE (a1a1)", "STAGE (ffffff)", "BOOTH (a1a1a1a)"] {
            assert_eq!(sm.machine_named(name).unwrap_err().code, Code::NotFound);
        }
        let both = sm.machine_named("STAGE (a1a1a1)").unwrap_err();
        assert_eq!(both.code, Code::Conflict);
        sm.shutdown().await;
    }

    /// The machine a relay's name is stays its after a restart too, found when the relay is
    /// set, not at its first stream: another machine that took the name gets nothing, also
    /// once the first is revoked, until the relay is set once more.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_relays_name_outlives_a_restart() {
        let d = idn_common::testing::TempDir::new("idn-sm-relay-name-kept");
        let (one, two) = ("a1".repeat(32), "b2".repeat(32));
        let relay = |sm: &SiteManager| {
            sm.relay_streams("remote.preview", Some(("STAGE", "remote.preview")))
                .unwrap();
        };
        let sm = site(&d).await;
        for (fp, name) in [(&one, "STAGE"), (&two, "BOOTH")] {
            sm.record_at_link(fp, &serde_json::json!({ "name": name }))
                .unwrap();
        }
        relay(&sm);
        // No stream yet, and the name is taken.
        sm.follow_name(&two, "STAGE");
        sm.shutdown().await;
        drop(sm);
        let sm = site(&d).await;
        relay(&sm);
        let code = || sm.machine_named("STAGE").unwrap_err().code;
        assert_eq!(
            code(),
            Code::MachineOffline,
            "the first, not two of one name"
        );
        sm.machine_revoked(&one);
        assert_eq!(code(), Code::NotFound, "never the other machine");
        relay(&sm);
        assert_eq!(code(), Code::MachineOffline, "the one of that name now");
        sm.shutdown().await;
    }

    /// Streams to services there are none of are one line a minute, whatever their names.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_services_are_one_line() {
        let d = idn_common::testing::TempDir::new("idn-sm-streams-unknown");
        let sm = site(&d).await;
        for _ in 0..100 {
            sm.unknown_noted(&"ab".repeat(32), "no such service");
        }
        let me = sm.clone();
        let log = tokio::task::spawn_blocking(move || me.audit_log(0, 500));
        let log = log.await.unwrap().unwrap();
        let refused = log.iter().filter(|(_, l)| l["action"] == "stream.refused");
        assert_eq!(refused.count(), 1);
        sm.shutdown().await;
    }

    #[test]
    fn tags_choose_which_machines_may_open() {
        let mut t = BTreeMap::new();
        t.insert("role".to_owned(), "desk".to_owned());
        assert!(tags_allow(&[], &t));
        assert!(tags_allow(&["role=desk".into()], &t));
        assert!(tags_allow(&["plant=PD".into(), "role".into()], &t));
        assert!(!tags_allow(&["role=stage".into()], &t));
        assert!(!tags_allow(&["plant".into()], &BTreeMap::new()));
    }
}
