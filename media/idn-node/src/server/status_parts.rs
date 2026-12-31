//! The Node's status (§N.4.2) in typed parts: the XML status ([`StatusParts::element`],
//! what `idn-node status` and the programs read) and the panel's JSON
//! (`panel/status_json.rs`) are both made from one [`StatusParts`] (
//! the JSON was made by reading the XML back, attribute by attribute).
//!
//! The settings are held typed: each settings section is written by its own type, the XML's
//! element by its `to_element` and the JSON's values by the accessors that `to_element`
//! writes with, so the two can't say a value differently. Parts
//! another module makes as its own element stay elements here: the clock's, the update's,
//! the links to other computers', the session agent's displays and encoders as it sent
//! them, and the routing matrix's `audio_tx` and `audio_rx`.

use super::*;
use crate::link::sites::LinkNow;
use crate::media::MediaNow;
use idn_open_protocol::discovery::site::SiteInfo;
use idn_open_protocol::node::rate;

/// `true` or `false`, as the status writes a switch.
fn tf(b: bool) -> &'static str {
    if b { "true" } else { "false" }
}

/// The status at one moment, in typed parts ([`NodeCore::status_parts`]).
#[derive(Debug, Clone)]
pub(crate) struct StatusParts {
    /// The settings held: the status's own switches and every settings section.
    pub(crate) settings: Settings,
    /// This machine's host name.
    pub(crate) host: String,
    /// The device key's fingerprint.
    pub(crate) fp: String,
    /// The build line.
    pub(crate) build: String,
    /// The panel's port; 0 while no panel is served.
    pub(crate) panel_port: u16,
    /// The LAN panel is on (a panel served and a LAN password set).
    pub(crate) lan_panel: bool,
    /// The site being asked to join, not kept yet: its server and its name.
    pub(crate) trial: Option<(String, String)>,
    /// The sample rate in use and where it came from (§N.40).
    pub(crate) rate: (u32, rate::Source),
    /// How long the Node has run, in seconds.
    pub(crate) uptime_s: u64,
    /// The site membership's state (§N.4.3).
    pub(crate) trust: TrustNow,
    /// The site's options' version, while there is an enrollment.
    pub(crate) options_version: Option<u64>,
    /// Locked by the site, as the lock holds now.
    pub(crate) site_locked: bool,
    /// The media folder and its transfers (§N.25).
    pub(crate) media: MediaNow,
    /// `<update>`, as the update module makes it.
    pub(crate) update: Element,
    /// `<clock>`, as the site clock makes it (idn-clock.md §C.3).
    pub(crate) clock: Element,
    /// The programs with sound open in the session.
    pub(crate) audio_apps: AudioAppsNow,
    /// `<displays>` and `<encoders>`: the session agent's lists as it sent them.
    pub(crate) displays: Element,
    pub(crate) encoders: Element,
    /// `<pairs>`: the links to other computers (§N.32), as the pairs module makes it.
    pub(crate) pairs: Element,
    /// The Node's own routers (§N.29).
    pub(crate) routers: Vec<RouterNow>,
    /// The Site Managers found on the network.
    pub(crate) sites_found: Vec<SiteInfo>,
    /// The remembered sites (§N.43).
    pub(crate) sites: SitesNow,
    /// The link to the active site, while it runs for one (§N.43.1, §N.44).
    pub(crate) link: Option<LinkNow>,
    /// The link client's whole status (`link::client::Status` as JSON), null while the
    /// link isn't running: a join that waits told from it ([`JoinWait`]).
    pub(crate) link_status: serde_json::Value,
    /// The SQL module's queries and their states (§N.47.6.4); empty while it doesn't run.
    pub(crate) sql: BTreeMap<String, crate::link::sql::QueryState>,
    /// The connected programs.
    pub(crate) clients: Vec<ClientNow>,
    /// `<audio_tx>` and `<audio_rx>` with their routes (idn-routing.md §A.4).
    pub(crate) audio: Vec<Element>,
    /// `<sync_group>` per displays' sync group (idn-extensions.md §E.14).
    pub(crate) sync_groups: Vec<Element>,
    /// Every service with how it is doing (§N.14.4).
    pub(crate) services: Vec<ServiceNow>,
}

/// A join by a token of the kind that waits, as the link tells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JoinWait {
    /// Asked: the site (its name, empty when it gave none) has the request, and an
    /// administrator there hasn't admitted this machine yet.
    Waiting(String),
    /// It ended without joining: why (refused, its request ran out).
    Ended(String),
}

impl JoinWait {
    /// From the link client's status (`waiting`, `waiting_error`); `None` for neither.
    pub(crate) fn from_link(v: &serde_json::Value) -> Option<JoinWait> {
        match (v["waiting"].as_str(), v["waiting_error"].as_str()) {
            (Some(site), _) => Some(JoinWait::Waiting(site.to_owned())),
            (None, Some(e)) => Some(JoinWait::Ended(e.to_owned())),
            (None, None) => None,
        }
    }

    /// `<join_wait state="waiting" site/>` or `<join_wait state="ended" error/>`.
    fn element(&self) -> Element {
        match self {
            JoinWait::Waiting(site) => Element::new("join_wait")
                .with_attr("state", "waiting")
                .with_attr("site", site),
            JoinWait::Ended(e) => Element::new("join_wait")
                .with_attr("state", "ended")
                .with_attr("error", e),
        }
    }
}

/// The link's outbox (§N.44), as the link client's status tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutboxNow {
    /// Items waiting to be sent, and their size in bytes.
    pub(crate) queued: u64,
    pub(crate) queued_bytes: u64,
    /// Items dropped over the limit.
    pub(crate) dropped: u64,
    /// The outbox's limit, in bytes.
    pub(crate) limit_bytes: u64,
}

impl OutboxNow {
    /// From the link client's status (`queued`, `queued_bytes`, `dropped`, `limit_bytes`);
    /// `None` while it has none.
    pub(crate) fn from_link(v: &serde_json::Value) -> Option<OutboxNow> {
        let n = |k: &str| v[k].as_u64();
        Some(OutboxNow {
            queued: n("queued")?,
            queued_bytes: n("queued_bytes")?,
            dropped: n("dropped")?,
            limit_bytes: n("limit_bytes")?,
        })
    }

    /// Its attributes on `<site_link>`: `queued queued_bytes dropped limit_bytes`.
    fn attrs(&self, e: Element) -> Element {
        e.with_attr("queued", &self.queued.to_string())
            .with_attr("queued_bytes", &self.queued_bytes.to_string())
            .with_attr("dropped", &self.dropped.to_string())
            .with_attr("limit_bytes", &self.limit_bytes.to_string())
    }
}

/// `<sql><query name state last_run_ms last_ok_ms rows/>…</sql>`, one per query (§N.47.6.4);
/// `None` without queries. A query's error text is left out: a driver's message can quote
/// the statement, values from the rows or the connection's attributes. The full text is on
/// the token-protected local API's `GET /status`.
fn sql_element(states: &BTreeMap<String, crate::link::sql::QueryState>) -> Option<Element> {
    if states.is_empty() {
        return None;
    }
    let mut e = Element::new("sql");
    for (name, st) in states {
        e = e.with_child(
            Element::new("query")
                .with_attr("name", name)
                .with_attr("state", &st.state)
                .with_attr("last_run_ms", &st.last_run_ms.to_string())
                .with_attr("last_ok_ms", &st.last_ok_ms.to_string())
                .with_attr("rows", &st.rows.to_string()),
        );
    }
    Some(e)
}

/// The site membership's state as the status, the identity and the report say it
/// (§N.4.3, §N.11).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TrustNow {
    /// The state's wire name (`none`, `error`, `pending`, `enrolled`, …).
    pub(crate) state: String,
    /// Enrolled: the authority is reachable now.
    pub(crate) connected: Option<bool>,
    /// The comparison code while joining.
    pub(crate) code: Option<String>,
    /// Why, in `error`; enrolled and not connected, that its server's name can't be looked
    /// up now.
    pub(crate) error: Option<String>,
    /// The passphrase key's id, when one is set.
    pub(crate) key_id: Option<String>,
    /// A typed join code's tries left (§N.11.8).
    pub(crate) code_left: Option<u32>,
    /// How the site takes machines, as its authority said (§E.10.10).
    pub(crate) join_mode: Option<&'static str>,
    /// The site's devices, from its directory (§N.42).
    pub(crate) site_devices: Option<usize>,
}

/// The programs with sound open in the session (the session agent's list), for the
/// panel's "Programs' sound".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AudioAppsNow {
    /// When the session agent last sent its list (Unix seconds).
    pub(crate) at: Option<u64>,
    /// The panel wants the list now.
    pub(crate) wanted: bool,
    /// (executable, name, playing).
    pub(crate) list: Vec<(String, String, bool)>,
}

/// The remembered sites with the auto-switch (§N.43).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SitesNow {
    /// The auto-switch is on (the host's choice or the setting).
    pub(crate) auto_switch: bool,
    /// `sites.switch_after` and `sites.max` as set.
    pub(crate) switch_after: u64,
    pub(crate) max: u32,
    /// Programs holding the auto-switch back (§N.43.5): (program, why).
    pub(crate) holds: Vec<(String, String)>,
    /// The remembered sites, in slot order.
    pub(crate) remembered: Vec<RememberedSite>,
}

/// A connected program with what the status says of it.
#[derive(Debug, Clone)]
pub(crate) struct ClientNow {
    /// The program as the Node holds it, its registrations with it.
    pub(crate) client: Client,
    /// Its approval (§N.8.1): `allowed`, `pending`, `blocked`.
    pub(crate) approval: &'static str,
    /// When it connected (Unix seconds).
    pub(crate) since: u64,
}

/// A service with how it is doing (§N.14.4), as [`NodeCore::services_now`] works it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ServiceNow {
    /// Its id, kind and title, and where it runs (as the settings' service says).
    pub(crate) id: String,
    pub(crate) kind: &'static str,
    pub(crate) title: String,
    pub(crate) runs: Runs,
    /// Running now, and starting by itself.
    pub(crate) on: bool,
    pub(crate) auto: bool,
    /// `off`, `unsupported`, `unset`, `running`, `failed`, `restarting`, `no_session` or
    /// `starting`.
    pub(crate) state: &'static str,
    /// Times started again and for how long it has run (or since it stopped), while its
    /// runner reports it.
    pub(crate) restarts: Option<u32>,
    /// What its runner says of those restarts.
    pub(crate) lately: Option<RestartsNow>,
    pub(crate) for_s: Option<u64>,
    /// Why it can't run on this system, or the last line it printed.
    pub(crate) line: Option<String>,
    /// Who runs it (a session's service: the session's user).
    pub(crate) by: Option<String>,
}

/// A service's restarts as its runner counts them ([`BridgeState`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RestartsNow {
    /// Of all its restarts, the crashes.
    pub(crate) crashes: u32,
    /// The restarts, and the crashes among them, of the last `window_s` seconds.
    pub(crate) in_window: u32,
    pub(crate) crashes_in_window: u32,
    pub(crate) window_s: u64,
    /// How it last ended, and how long it had run then; `None`: not started again yet.
    pub(crate) last_exit: Option<String>,
    pub(crate) last_ran_s: Option<u64>,
}

impl RestartsNow {
    pub(super) fn of(st: &BridgeState) -> RestartsNow {
        RestartsNow {
            crashes: st.crashes,
            in_window: st.restarts_in_window,
            crashes_in_window: st.crashes_in_window,
            window_s: st.window_s,
            last_exit: st.last_exit.clone(),
            last_ran_s: st.last_ran_s,
        }
    }
}

impl NodeCore {
    /// The status's parts as they are now (§N.4.2).
    pub(crate) fn status_parts(&self) -> StatusParts {
        let settings = self.settings();
        let panel = self.panel_running();
        let trust = self.trust_now();
        let pairs = self.pairs_status();
        StatusParts {
            host: idn_open_protocol::discovery::hostname(),
            fp: self.fingerprint(),
            build: idn_open_protocol::build_line(),
            // No panel served: port 0 and no LAN panel (a hosted Node without
            // one reported the settings' ports).
            panel_port: if panel { settings.panel_port } else { 0 },
            lan_panel: panel && settings.lan_password.is_some(),
            trial: self.trial_site().map(|t| (t.server, t.name)),
            rate: self.audio_rate(),
            uptime_s: self.uptime().as_secs(),
            options_version: self.enrollment().map(|en| en.options().version),
            site_locked: self.site_locked(),
            media: self.media.now(),
            update: self.update_element(),
            clock: self.clock_element(),
            audio_apps: self.audio_apps_now(),
            displays: self.displays_element(),
            encoders: self.encoders_element(),
            pairs,
            routers: self.routers_now(),
            sites_found: self.sites_found(),
            sites: self.sites_now(),
            link: self.link_now(),
            link_status: self.link_status(),
            sql: self.sql_now(),
            clients: self
                .clients()
                .into_iter()
                .map(|c| ClientNow {
                    approval: self.approval(&c.exe).name(),
                    since: c
                        .since
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs()),
                    client: c,
                })
                .collect(),
            audio: self.audio_elements(),
            sync_groups: self.sync_group_elements(),
            services: self.services_now(),
            trust,
            settings,
        }
    }

    /// The site membership's state now (§N.4.3).
    pub(crate) fn trust_now(&self) -> TrustNow {
        let revoked = self.revoked_over_the_link(&self.settings());
        trust_of(&self.member.read_ok()).revoked_if(revoked)
    }

    /// Whether the active site is one joined by token that revoked this machine: after a
    /// restart there is no membership to say so (its certificate went with the
    /// revocation), only the site's record. (It read as joined by token again.)
    pub(super) fn revoked_over_the_link(&self, s: &Settings) -> bool {
        self.link_only_site(s)
            && s.site
                .as_ref()
                .is_some_and(|slot| self.record(slot).revoked)
    }
}

impl TrustNow {
    /// `revoked` for a state of none, when the active site's record says so
    /// ([`NodeCore::revoked_over_the_link`]).
    pub(super) fn revoked_if(mut self, revoked: bool) -> Self {
        if revoked && self.state == "none" {
            self.state = "revoked".to_owned();
        }
        self
    }
}

/// The membership's state as `m` holds it. While enrolled, the site's devices are asked
/// for (once) with its directory (§N.42, the Launcher's count).
pub(super) fn trust_of(m: &Member) -> TrustNow {
    let mut t = TrustNow::default();
    match &m.enrollment {
        Some(en) => {
            let st = en.state();
            t.state = state_name(&st).to_owned();
            match &st {
                TrustState::Enrolled { connected } => {
                    t.connected = Some(*connected);
                    if !connected {
                        t.error = en.lookup_error();
                    }
                    en.watch_directory();
                    t.site_devices = en.site_devices();
                }
                TrustState::Pending { code } | TrustState::ConfirmCode { code } => {
                    t.code = Some(code.clone());
                }
                TrustState::Error(x) => t.error = Some(x.clone()),
                TrustState::WrongCode { left } => t.code_left = Some(*left),
                _ => {}
            }
            t.join_mode = en.site_join_mode().map(|j| j.as_str());
        }
        None => match &m.error {
            Some(x) => {
                t.state = "error".to_owned();
                t.error = Some(x.clone());
            }
            None => t.state = "none".to_owned(),
        },
    }
    t.key_id = m.site.as_ref().map(|k| k.key_id.clone());
    t
}

impl TrustNow {
    /// Its attributes on the status, in the status's order (`code_left` and `join_mode`:
    /// a typed code's answer, §N.11.8; `site_devices`, §N.42).
    fn status_attrs(&self, mut e: Element) -> Element {
        e = e.with_attr("state", &self.state);
        if let Some(c) = self.connected {
            e = e.with_attr("connected", tf(c));
        }
        if let Some(c) = &self.code {
            e = e.with_attr("code", c);
        }
        if let Some(x) = &self.error {
            e = e.with_attr("error", x);
        }
        if let Some(k) = &self.key_id {
            e = e.with_attr("key_id", k);
        }
        if let Some(n) = self.code_left {
            e = e.with_attr("code_left", &n.to_string());
        }
        if let Some(m) = self.join_mode {
            e = e.with_attr("join_mode", m);
        }
        if let Some(n) = self.site_devices {
            e = e.with_attr("site_devices", &n.to_string());
        }
        e
    }

    /// Its attributes on the identity, in the identity's order, the key's id left out
    /// (it follows the certificates there).
    pub(super) fn identity_attrs(&self, mut e: Element) -> Element {
        e = e.with_attr("state", &self.state);
        if let Some(c) = self.connected {
            e = e.with_attr("connected", tf(c));
        }
        if let Some(n) = self.site_devices {
            e = e.with_attr("site_devices", &n.to_string());
        }
        if let Some(c) = &self.code {
            e = e.with_attr("code", c);
        }
        if let Some(x) = &self.error {
            e = e.with_attr("error", x);
        }
        if let Some(n) = self.code_left {
            e = e.with_attr("code_left", &n.to_string());
        }
        if let Some(m) = self.join_mode {
            e = e.with_attr("join_mode", m);
        }
        e
    }
}

impl AudioAppsNow {
    /// `<audio_apps at? wanted?><app exe name playing/>…</audio_apps>`.
    pub(crate) fn element(&self) -> Element {
        let mut e = Element::new("audio_apps");
        if let Some(t) = self.at {
            e = e.with_attr("at", &t.to_string());
        }
        if self.wanted {
            e = e.with_attr("wanted", "true");
        }
        for (exe, name, playing) in &self.list {
            e = e.with_child(
                Element::new("app")
                    .with_attr("exe", exe)
                    .with_attr("name", name)
                    .with_attr("playing", tf(*playing)),
            );
        }
        e
    }
}

impl SitesNow {
    /// `<sites auto_switch switch_after max><hold app reason/>…<site …/>…</sites>`.
    pub(crate) fn element(&self) -> Element {
        let mut e = Element::new("sites")
            .with_attr("auto_switch", if self.auto_switch { "on" } else { "off" })
            .with_attr("switch_after", &self.switch_after.to_string())
            .with_attr("max", &self.max.to_string());
        for (app, why) in &self.holds {
            e = e.with_child(
                Element::new("hold")
                    .with_attr("app", app)
                    .with_attr("reason", why),
            );
        }
        for x in &self.remembered {
            e = e.with_child(
                Element::new("site")
                    .with_attr("slot", &x.slot)
                    .with_attr("id", &x.id)
                    .with_attr("name", &x.name)
                    .with_attr("server", &x.server)
                    .with_attr("last_address", x.last_address.as_deref().unwrap_or(""))
                    .with_attr("active", tf(x.active))
                    .with_attr("found", tf(x.found))
                    .with_attr("locked", tf(x.locked))
                    .with_attr("revoked", tf(x.revoked))
                    .with_attr("damaged", tf(x.damaged))
                    .with_attr("joined", tf(x.joined))
                    .with_attr("last_active", &x.last_active.to_string())
                    .with_attr("via", x.via.name())
                    .with_attr("link", x.link.map(LinkConn::name).unwrap_or("")),
            );
        }
        e
    }
}

impl ClientNow {
    /// `<client app pid user exe approval since><reg handle …/>…</client>`.
    fn element(&self) -> Element {
        let c = &self.client;
        let mut e = Element::new("client")
            .with_attr("app", &c.app)
            .with_attr("pid", &c.pid.to_string())
            .with_attr("user", &c.user)
            .with_attr("exe", &c.exe)
            .with_attr("approval", self.approval)
            .with_attr("since", &self.since.to_string());
        for (h, r) in &c.regs {
            e = e.with_child(reg_element(Some(h), r));
        }
        e
    }
}

impl ServiceNow {
    /// `<service id kind title runs on auto restarts? crashes? restarts_in_window?
    /// crashes_in_window? window_s? last_exit? last_ran_s? for_s? line? by? state/>`.
    pub(crate) fn element(&self) -> Element {
        let mut e = Element::new("service")
            .with_attr("id", &self.id)
            .with_attr("kind", self.kind)
            .with_attr("title", &self.title)
            .with_attr("runs", self.runs.name())
            .with_attr("on", tf(self.on))
            .with_attr("auto", tf(self.auto));
        // (A runner's numbers and an unsupported one's reason never come together.)
        if let Some(n) = self.restarts {
            e = e.with_attr("restarts", &n.to_string());
        }
        if let Some(l) = &self.lately {
            e = e
                .with_attr("crashes", &l.crashes.to_string())
                .with_attr("restarts_in_window", &l.in_window.to_string())
                .with_attr("crashes_in_window", &l.crashes_in_window.to_string())
                .with_attr("window_s", &l.window_s.to_string());
            if let Some(x) = &l.last_exit {
                e = e.with_attr("last_exit", x);
            }
            if let Some(s) = l.last_ran_s {
                e = e.with_attr("last_ran_s", &s.to_string());
            }
        }
        if let Some(n) = self.for_s {
            e = e.with_attr("for_s", &n.to_string());
        }
        if let Some(l) = &self.line {
            e = e.with_attr("line", l);
        }
        if let Some(u) = &self.by {
            e = e.with_attr("by", u);
        }
        e.with_attr("state", self.state)
    }
}

/// A Node's own router as `<router_state name state full_name port/>` running, `<router_state
/// name state error retry_at/>` failed (§N.29).
fn router_element(r: &RouterNow) -> Element {
    let re = Element::new("router_state").with_attr("name", &r.name);
    match &r.state {
        RouterNowState::Running { full_name, port } => re
            .with_attr("state", "running")
            .with_attr("full_name", full_name)
            .with_attr("port", &port.to_string()),
        RouterNowState::Failed { error, retry_at } => re
            .with_attr("state", "failed")
            .with_attr("error", error)
            .with_attr("retry_at", &retry_at.to_string()),
    }
}

impl StatusParts {
    /// The status element (§N.4.2): what the panel and `idn-node status` show.
    pub(crate) fn element(&self) -> Element {
        let s = &self.settings;
        let (trial_server, trial_name) = match &self.trial {
            Some((server, name)) => (server.as_str(), name.as_str()),
            None => ("", ""),
        };
        let mut e = Element::new("status")
            .with_attr("node", env!("CARGO_PKG_VERSION"))
            .with_attr("name", &s.name)
            .with_attr("host", &self.host)
            .with_attr("fp", &self.fp)
            .with_attr("server", s.server.as_deref().unwrap_or(""))
            .with_attr("trial_server", trial_server)
            .with_attr("trial_name", trial_name)
            .with_attr("interface", s.interface.as_deref().unwrap_or(""))
            .with_attr("require", tf(s.require))
            .with_attr("passphrase_set", tf(s.psk.is_some()))
            .with_attr("panel_port", &self.panel_port.to_string())
            .with_attr("build", &self.build)
            .with_attr("lan_panel", tf(self.lan_panel))
            .with_attr("lan_port", &s.lan_port.to_string())
            .with_attr("auto_site", tf(s.auto_site))
            .with_attr("keep_awake", tf(s.keep_awake))
            // The machine's own rate (empty: the site's) and, as a child, the one in use.
            .with_attr(
                "audio_rate",
                &s.audio_rate.map(|r| r.to_string()).unwrap_or_default(),
            )
            .with_child(rate::element(self.rate.0, self.rate.1))
            .with_attr("uptime_s", &self.uptime_s.to_string())
            .with_attr("approve_programs", tf(s.approve_programs))
            .with_attr("link_requests", tf(s.link_requests))
            .with_child(s.video.to_element())
            .with_child(s.audio.to_element())
            .with_child(s.capture.to_element())
            .with_child(s.sitelink.to_element())
            .with_child(s.aes67.to_element())
            .with_child(s.listen.to_element())
            .with_child(s.data.to_element())
            .with_child(s.omt.to_element())
            .with_child(s.captions.to_element())
            .with_child(s.netaudio.to_element())
            .with_child(s.routers.to_element())
            .with_child(s.sitemanager.to_element())
            .with_child(s.apps.to_element())
            .with_child(self.media.element())
            .with_child(panel_element(s, self.site_locked))
            .with_child(self.update.clone())
            .with_child(s.services_off.element_with(&s.services_now))
            .with_child(self.clock.clone())
            .with_child(self.audio_apps.element())
            .with_child(self.displays.clone())
            .with_child(self.encoders.clone())
            .with_child(self.pairs.clone());
        for r in &self.routers {
            e = e.with_child(router_element(r));
        }
        for r in &s.programs {
            e = e.with_child(
                Element::new("program_rule")
                    .with_attr("path", &r.path)
                    .with_attr("allow", tf(r.allow))
                    .with_attr("app", &r.app),
            );
        }
        for site in &self.sites_found {
            e = e.with_child(
                Element::new("site")
                    .with_attr("name", &site.name)
                    .with_attr("server", &site.server())
                    .with_attr("ca", &site.ca),
            );
        }
        // The remembered sites (§N.43).
        e = e.with_child(self.sites.element());
        // The link to the active site (§N.43.1, §N.44), while it runs for one:
        // `<site_link slot state="connected|connecting" transport error queued
        // queued_bytes dropped limit_bytes/>`, the outbox's numbers as the link has them.
        if let Some(l) = &self.link {
            let mut sl = Element::new("site_link")
                .with_attr("slot", &l.slot)
                .with_attr(
                    "state",
                    if l.connected {
                        "connected"
                    } else {
                        "connecting"
                    },
                )
                .with_attr("transport", l.transport.unwrap_or(""))
                .with_attr("error", l.error.as_deref().unwrap_or(""));
            if let Some(o) = OutboxNow::from_link(&self.link_status) {
                sl = o.attrs(sl);
            }
            e = e.with_child(sl);
        }
        if let Some(j) = JoinWait::from_link(&self.link_status) {
            e = e.with_child(j.element());
        }
        // The SQL module's queries (§N.47.6.4), while it runs any.
        if let Some(q) = sql_element(&self.sql) {
            e = e.with_child(q);
        }
        e = self.trust.status_attrs(e);
        if let Some(v) = self.options_version {
            e = e.with_attr("options_version", &v.to_string());
        }
        for c in &self.clients {
            e = e.with_child(c.element());
        }
        for a in &self.audio {
            e = e.with_child(a.clone());
        }
        for g in &self.sync_groups {
            e = e.with_child(g.clone());
        }
        for x in &self.services {
            e = e.with_child(x.element());
        }
        e
    }

    /// A status with every part filled, for the tests of both writers.
    #[cfg(test)]
    pub(crate) fn sample() -> StatusParts {
        let mut settings = Settings::defaults();
        settings.name = "BOOTH".into();
        settings.server = Some("10.0.0.5:29202".into());
        settings.interface = Some("10.0.0.9".into());
        settings.psk = Some([7; 32]);
        settings.require = true;
        settings.lan_port = 29213;
        settings.auto_site = false;
        settings.keep_awake = true;
        settings.audio_rate = Some(96_000);
        settings.approve_programs = true;
        settings.link_requests = false;
        settings.panel_pin = Some("hash".into());
        settings.panel_site_only = true;
        settings.video.threads = Some(4);
        settings.audio.mic = true;
        settings.audio.mic_name = Some("Pulpit".into());
        settings.programs = vec![ProgramRule {
            path: "/usr/bin/player".into(),
            allow: true,
            app: "Player".into(),
        }];
        let mut regs = BTreeMap::new();
        regs.insert(
            "h1".to_owned(),
            Reg {
                kind: "output".into(),
                name: "Stage".into(),
                port: Some(29400),
                channels: Some(2),
                ..Default::default()
            },
        );
        StatusParts {
            settings,
            host: "booth-pc".into(),
            fp: "ab12".into(),
            build: "build 1".into(),
            panel_port: 29201,
            lan_panel: true,
            trial: Some(("10.0.0.7:29202".into(), "Annex".into())),
            rate: (48_000, rate::Source::Site),
            uptime_s: 77,
            trust: TrustNow {
                state: "enrolled".into(),
                connected: Some(true),
                code: Some("482913".into()),
                error: Some("none really".into()),
                key_id: Some("k1".into()),
                code_left: Some(2),
                join_mode: Some("approval"),
                site_devices: Some(12),
            },
            options_version: Some(5),
            site_locked: true,
            media: MediaNow {
                dir: "/srv/media".into(),
                library: true,
                transfers: vec![crate::media::TransferNow {
                    way: "in",
                    offer: "media:1".into(),
                    peer: "FOH".into(),
                    file: "song.mp4".into(),
                    size: 1000,
                    done: 250,
                    state: "receiving".into(),
                    at: 1_700_000_000,
                }],
            },
            update: Element::new("update").with_attr("available", "0.9.0"),
            clock: Element::new("clock")
                .with_attr("state", "slave")
                .with_attr("locked", "true")
                .with_attr("gm", "gm-1")
                .with_attr("offset_ns", "12.5")
                .with_attr("delay_ns", "800")
                .with_attr("domain", "0")
                .with_attr("ports", "319,320")
                .with_attr("error", "")
                .with_attr("protocol", "v2")
                .with_attr("enabled", "true"),
            audio_apps: AudioAppsNow {
                at: Some(100),
                wanted: true,
                list: vec![("spotify.exe".into(), "Spotify".into(), true)],
            },
            displays: Element::new("displays").with_attr("at", "101").with_child(
                Element::new("display")
                    .with_attr("id", "d1")
                    .with_attr("name", "Main")
                    .with_attr("width", "1920")
                    .with_attr("height", "1080")
                    .with_attr("hz", "60")
                    .with_attr("primary", "true")
                    .with_attr("position", "0")
                    .with_attr("connector", "HDMI-1"),
            ),
            encoders: Element::new("encoders").with_attr("at", "102").with_child(
                Element::new("encoder")
                    .with_attr("processor", "gpu")
                    .with_attr("codec", "h264")
                    .with_attr("by", "nvenc"),
            ),
            pairs: Element::new("pairs")
                .with_attr("on", "false")
                .with_attr("in_site", "true")
                .with_child(
                    Element::new("incoming")
                        .with_attr("by", "Laptop")
                        .with_attr("code", "1234")
                        .with_attr("left_s", "30"),
                )
                .with_child(
                    Element::new("outgoing")
                        .with_attr("to", "Desk")
                        .with_attr("code", "5678")
                        .with_attr("state", "waiting")
                        .with_attr("reason", ""),
                )
                .with_child(
                    Element::new("last")
                        .with_attr("at", "103")
                        .with_attr("ok", "true")
                        .with_attr("text", "linked"),
                )
                .with_child(
                    Element::new("pair")
                        .with_attr("fp", "cd34")
                        .with_attr("name", "Desk")
                        .with_attr("since", "104")
                        .with_attr("once", "false"),
                ),
            routers: vec![
                RouterNow {
                    name: "Lobby".into(),
                    state: RouterNowState::Running {
                        full_name: "BOOTH (Lobby)".into(),
                        port: 29400,
                    },
                },
                RouterNow {
                    name: "Stage".into(),
                    state: RouterNowState::Failed {
                        error: "no port".into(),
                        retry_at: 1234,
                    },
                },
            ],
            sites_found: vec![SiteInfo {
                name: "St Mark".into(),
                addr: std::net::Ipv4Addr::new(10, 0, 0, 5),
                port: 29202,
                ca: "ef56".into(),
            }],
            sites: SitesNow {
                auto_switch: false,
                switch_after: 30,
                max: 8,
                holds: vec![
                    ("Player".into(), "live".into()),
                    ("Recorder".into(), String::new()),
                ],
                remembered: vec![RememberedSite {
                    slot: "site-1".into(),
                    id: "0011223344556677".into(),
                    name: "St Mark".into(),
                    server: "10.0.0.5:29202".into(),
                    last_address: Some("10.0.0.5".into()),
                    active: true,
                    found: true,
                    locked: true,
                    revoked: false,
                    damaged: false,
                    joined: true,
                    last_active: 1_700_000_001,
                    via: SiteVia::Both,
                    link: Some(LinkConn::Connected),
                }],
            },
            link: Some(LinkNow {
                slot: "site-1".into(),
                connected: true,
                transport: Some("quic"),
                error: None,
            }),
            link_status: serde_json::json!({
                "connected": true,
                "waiting": "Annex",
                "queued": 3,
                "queued_bytes": 2048,
                "dropped": 1,
                "limit_bytes": 1_048_576,
            }),
            sql: BTreeMap::from([
                (
                    "orders".to_owned(),
                    crate::link::sql::QueryState {
                        state: "ok".into(),
                        error: None,
                        last_run_ms: 1_700_000_002_000,
                        last_ok_ms: 1_700_000_002_000,
                        rows: 12,
                    },
                ),
                (
                    "stock".to_owned(),
                    crate::link::sql::QueryState {
                        state: "error".into(),
                        error: Some("Incorrect syntax near 'FROM items WHERE code = 7'".into()),
                        last_run_ms: 1_700_000_003_000,
                        last_ok_ms: 1_700_000_001_000,
                        rows: 4,
                    },
                ),
            ]),
            clients: vec![ClientNow {
                client: Client {
                    app: "Player".into(),
                    pid: 4321,
                    user: "av".into(),
                    admin: false,
                    uid: Some(1000),
                    owner: None,
                    exe: "/usr/bin/player".into(),
                    since: std::time::UNIX_EPOCH + Duration::from_secs(1_000),
                    regs,
                    out: None,
                    services: None,
                    faults: BTreeMap::new(),
                },
                approval: "allowed",
                since: 1_000,
            }],
            audio: vec![
                Element::new("audio_tx")
                    .with_attr("name", "Stage")
                    .with_attr("channels", "2"),
                Element::new("audio_rx")
                    .with_attr("name", "Desk In")
                    .with_attr("channels", "2")
                    .with_attr("app", "Mixer")
                    .with_attr("latency_ms", "20")
                    .with_child(
                        Element::new("route")
                            .with_attr("ch", "1")
                            .with_attr("tx", "Stage")
                            .with_attr("tx_ch", "1")
                            .with_attr("state", "connected")
                            .with_attr("sig", "1")
                            .with_attr("via", "machine"),
                    ),
            ],
            sync_groups: vec![
                Element::new("sync_group")
                    .with_attr("name", "stage")
                    .with_attr("need_ms", "42.5")
                    .with_attr("floor_ms", "50"),
            ],
            services: vec![
                ServiceNow {
                    id: "mic".into(),
                    kind: "mic",
                    title: "Pulpit".into(),
                    runs: Runs::Session,
                    on: true,
                    auto: true,
                    state: "running",
                    restarts: Some(3),
                    lately: Some(RestartsNow {
                        crashes: 2,
                        in_window: 2,
                        crashes_in_window: 1,
                        window_s: 3600,
                        last_exit: Some("signal 11".into()),
                        last_ran_s: Some(754),
                    }),
                    for_s: Some(60),
                    line: Some("started".into()),
                    by: Some("av".into()),
                },
                ServiceNow {
                    id: "app:spotify.exe".into(),
                    kind: "app",
                    title: "Spotify".into(),
                    runs: Runs::Session,
                    on: true,
                    auto: false,
                    state: "unsupported",
                    restarts: None,
                    lately: None,
                    for_s: None,
                    line: Some("Windows only".into()),
                    by: None,
                },
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The XML status made from typed parts, in full: every attribute in its place and
    /// order (the settings' elements are their own, made as before).
    #[test]
    fn the_status_element_from_its_parts() {
        let p = StatusParts::sample();
        let s = &p.settings;
        let sections: String = [
            s.video.to_element(),
            s.audio.to_element(),
            s.capture.to_element(),
            s.sitelink.to_element(),
            s.aes67.to_element(),
            s.listen.to_element(),
            s.data.to_element(),
            s.omt.to_element(),
            s.captions.to_element(),
            s.netaudio.to_element(),
            s.routers.to_element(),
            s.sitemanager.to_element(),
            s.apps.to_element(),
        ]
        .iter()
        .map(Element::to_xml)
        .collect();
        let services_off = s.services_off.element_with(&s.services_now).to_xml();
        let want = format!(
            concat!(
                r#"<status node="{node}" name="BOOTH" host="booth-pc" fp="ab12" "#,
                r#"server="10.0.0.5:29202" trial_server="10.0.0.7:29202" trial_name="Annex" "#,
                r#"interface="10.0.0.9" require="true" passphrase_set="true" panel_port="29201" "#,
                r#"build="build 1" lan_panel="true" lan_port="29213" auto_site="false" "#,
                r#"keep_awake="true" audio_rate="96000" uptime_s="77" approve_programs="true" "#,
                r#"link_requests="false" state="enrolled" connected="true" code="482913" "#,
                r#"error="none really" key_id="k1" code_left="2" join_mode="approval" "#,
                r#"site_devices="12" options_version="5">"#,
                r#"<audio_rate hz="48000" from="site"/>"#,
                "{sections}",
                r#"<media dir="/srv/media" library="true"><transfer way="in" offer="media:1" "#,
                r#"peer="FOH" file="song.mp4" size="1000" done="250" state="receiving" "#,
                r#"at="1700000000"/></media>"#,
                r#"<panel pin="true" site_only="true" locked="true"/>"#,
                r#"<update available="0.9.0"/>"#,
                "{services_off}",
                r#"<clock state="slave" locked="true" gm="gm-1" offset_ns="12.5" delay_ns="800" "#,
                r#"domain="0" ports="319,320" error="" protocol="v2" enabled="true"/>"#,
                r#"<audio_apps at="100" wanted="true"><app exe="spotify.exe" name="Spotify" "#,
                r#"playing="true"/></audio_apps>"#,
                r#"<displays at="101"><display id="d1" name="Main" width="1920" height="1080" "#,
                r#"hz="60" primary="true" position="0" connector="HDMI-1"/></displays>"#,
                r#"<encoders at="102"><encoder processor="gpu" codec="h264" by="nvenc"/></encoders>"#,
                r#"<pairs on="false" in_site="true"><incoming by="Laptop" code="1234" left_s="30"/>"#,
                r#"<outgoing to="Desk" code="5678" state="waiting" reason=""/>"#,
                r#"<last at="103" ok="true" text="linked"/>"#,
                r#"<pair fp="cd34" name="Desk" since="104" once="false"/></pairs>"#,
                r#"<router_state name="Lobby" state="running" full_name="BOOTH (Lobby)" port="29400"/>"#,
                r#"<router_state name="Stage" state="failed" error="no port" retry_at="1234"/>"#,
                r#"<program_rule path="/usr/bin/player" allow="true" app="Player"/>"#,
                r#"<site name="St Mark" server="10.0.0.5:29202" ca="ef56"/>"#,
                r#"<sites auto_switch="off" switch_after="30" max="8">"#,
                r#"<hold app="Player" reason="live"/><hold app="Recorder" reason=""/>"#,
                r#"<site slot="site-1" id="0011223344556677" name="St Mark" server="10.0.0.5:29202" "#,
                r#"last_address="10.0.0.5" active="true" found="true" locked="true" revoked="false" damaged="false" "#,
                r#"joined="true" last_active="1700000001" via="both" link="connected"/></sites>"#,
                r#"<site_link slot="site-1" state="connected" transport="quic" error="" "#,
                r#"queued="3" queued_bytes="2048" dropped="1" limit_bytes="1048576"/>"#,
                r#"<join_wait state="waiting" site="Annex"/>"#,
                r#"<sql><query name="orders" state="ok" last_run_ms="1700000002000" "#,
                r#"last_ok_ms="1700000002000" rows="12"/>"#,
                r#"<query name="stock" state="error" last_run_ms="1700000003000" "#,
                r#"last_ok_ms="1700000001000" rows="4"/></sql>"#,
                r#"<client app="Player" pid="4321" user="av" exe="/usr/bin/player" approval="allowed" "#,
                r#"since="1000"><reg handle="h1" kind="output" name="Stage" port="29400" "#,
                r#"channels="2"/></client>"#,
                r#"<audio_tx name="Stage" channels="2"/>"#,
                r#"<audio_rx name="Desk In" channels="2" app="Mixer" latency_ms="20">"#,
                r#"<route ch="1" tx="Stage" tx_ch="1" state="connected" sig="1" via="machine"/>"#,
                r#"</audio_rx>"#,
                r#"<sync_group name="stage" need_ms="42.5" floor_ms="50"/>"#,
                r#"<service id="mic" kind="mic" title="Pulpit" runs="session" on="true" auto="true" "#,
                r#"restarts="3" crashes="2" restarts_in_window="2" crashes_in_window="1" "#,
                r#"window_s="3600" last_exit="signal 11" last_ran_s="754" "#,
                r#"for_s="60" line="started" by="av" state="running"/>"#,
                r#"<service id="app:spotify.exe" kind="app" title="Spotify" runs="session" on="true" "#,
                r#"auto="false" line="Windows only" state="unsupported"/>"#,
                "</status>",
            ),
            node = env!("CARGO_PKG_VERSION"),
            sections = sections,
            services_off = services_off,
        );
        assert_eq!(p.element().to_xml(), want);
    }

    /// The membership's attributes keep each document's own order: the status's, and
    /// the identity's (its key's id after the certificates, written by the identity).
    #[test]
    fn the_membership_in_each_order() {
        let t = StatusParts::sample().trust;
        let names = |e: Element| -> Vec<String> { e.attrs.into_iter().map(|(k, _)| k).collect() };
        assert_eq!(
            names(t.status_attrs(Element::new("status"))),
            [
                "state",
                "connected",
                "code",
                "error",
                "key_id",
                "code_left",
                "join_mode",
                "site_devices"
            ]
        );
        assert_eq!(
            names(t.identity_attrs(Element::new("identity"))),
            [
                "state",
                "connected",
                "site_devices",
                "code",
                "error",
                "code_left",
                "join_mode"
            ]
        );
    }

    /// The outbox's numbers on `<site_link>`, as the link's status has them; none while
    /// it has none.
    #[test]
    fn the_outbox_numbers_on_the_site_link() {
        let mut p = StatusParts::sample();
        let sl = p.element().child("site_link").cloned().unwrap();
        assert_eq!(
            ["queued", "queued_bytes", "dropped", "limit_bytes"].map(|k| sl.attr(k)),
            [Some("3"), Some("2048"), Some("1"), Some("1048576")]
        );
        p.link_status = serde_json::Value::Null;
        let sl = p.element().child("site_link").cloned().unwrap();
        assert_eq!(sl.attr("state"), Some("connected"));
        assert_eq!(sl.attr("queued"), None);
        assert_eq!(sl.attr("limit_bytes"), None);
    }

    /// `<sql>` lists every query with its state and numbers; no error text (a driver's
    /// message can quote the statement or row values), no statement, no connection.
    #[test]
    fn the_sql_queries_without_their_text() {
        let p = StatusParts::sample();
        let e = p.element();
        let q: Vec<(String, String)> = e
            .child("sql")
            .unwrap()
            .children_named("query")
            .map(|q| {
                (
                    q.attr("name").unwrap().to_owned(),
                    q.attr("state").unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            q,
            [
                ("orders".to_owned(), "ok".to_owned()),
                ("stock".to_owned(), "error".to_owned())
            ]
        );
        for q in e.child("sql").unwrap().children_named("query") {
            let names: Vec<&str> = q.attrs.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(
                names,
                ["name", "state", "last_run_ms", "last_ok_ms", "rows"]
            );
        }
        let xml = e.to_xml();
        assert!(!xml.contains("FROM"), "{xml}");
        assert!(!xml.contains("Incorrect syntax"), "{xml}");
    }

    /// No `<sql>` while the module runs no query.
    #[test]
    fn no_sql_without_queries() {
        let mut p = StatusParts::sample();
        p.sql.clear();
        assert!(p.element().child("sql").is_none());
        assert!(!p.element().to_xml().contains("<sql"));
    }
}
