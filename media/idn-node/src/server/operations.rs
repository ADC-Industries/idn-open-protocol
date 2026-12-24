//! The Node's operations, in one table ([`OPERATIONS`]): each with its name, the doors that
//! answer it and who may ask at each. The doors are the panel's API (panel/commands.rs,
//! panel/api.rs), the local API (link/local_api.rs) and the requests of the programs here
//! (requests.rs).
//!
//! An operation that more than one door answers the same way has one typed request
//! ([`Ask`]), read from the panel's JSON body or a program request's attributes, and one
//! function that does it; each door gives the answer in its own form.

use super::requests::Req;
use super::*;
use crate::link::local_api::Api;
use axum::routing::{MethodFilter, MethodRouter};
use serde_json::{Value, json};

mod table;
pub(crate) use table::OPERATIONS;

// ---- the table

/// One operation, and the doors that answer it.
pub(crate) struct Operation {
    /// Its one name (the doors have their own words for it).
    #[allow(
        dead_code,
        reason = "read by the test that holds the table to its doors"
    )]
    pub(crate) name: &'static str,
    pub(crate) panel: &'static [PanelDoor],
    pub(crate) local: &'static [LocalDoor],
    pub(super) program: &'static [ProgramDoor],
}

/// An operation at the panel's API.
pub(crate) struct PanelDoor {
    pub(crate) at: PanelAt,
    pub(crate) access: PanelAccess,
}

/// Where the panel answers it.
pub(crate) enum PanelAt {
    /// `POST /api/v1/<command>`, and `{"cmd"}` on the push channel.
    Command(&'static str),
    /// A method and path of its own, answered in panel.rs, panel/front.rs and panel/api.rs.
    #[allow(
        dead_code,
        reason = "read by the test that holds the table to its doors"
    )]
    Call(&'static str, &'static str),
}

/// Who may ask it of the panel. (A caller that may only read is refused every command by
/// the shared API front.)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PanelAccess {
    /// Needs no session: it opens or ends one.
    Without,
    /// Any session.
    Session,
    /// Not a session opened by a program: they change the site, which such a panel can't do
    /// otherwise (it set the site and the site password).
    Full,
    /// Any session, but not on a machine its site locked (idn-site-manager.md §SM.3.4):
    /// they change the computer itself. (The settings and the routes look at the lock
    /// themselves, as every other change made here.)
    Unlocked,
}

/// An operation at the local API.
pub(crate) struct LocalDoor {
    pub(crate) method: MethodFilter,
    pub(crate) path: &'static str,
    pub(crate) access: LocalAccess,
    /// Its handler, for `method`.
    pub(crate) route: fn(MethodFilter) -> MethodRouter<Api>,
}

/// Who may ask it of the local API (this machine's programs only, whichever it is).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LocalAccess {
    /// A program with the API's token, checked before anything of the request is read.
    ApiToken,
    /// The handler checks a token of its own.
    OwnToken,
}

/// An operation as a program request (§N.4.2): its name, who may make it, its handler.
pub(super) struct ProgramDoor {
    pub(super) name: &'static str,
    pub(super) access: ProgramAccess,
    pub(super) run: fn(&NodeCore, &Req<'_>) -> Element,
}

/// Who may make a request (§N.8.1). Each entry of [`OPERATIONS`] names its own, so a new
/// request is decided where it is added (a list of the ones needing approval kept apart
/// let a new one through without asking).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ProgramAccess {
    /// Any connected program, approved or not: what it says of itself (its
    /// registrations, alerts) and what any program here may read.
    Open,
    /// Uses the machine's identity or changes it: waits for the operator's approval.
    Approved,
    /// As `Approved`; and while programs need approval, from the Node's own command-line
    /// tools only for an administrator: linking and joining (a waiting program read a
    /// link's code with `idn-node link`, then had `idn-node link accept CODE` answer it).
    ApprovedLinking,
    /// As `Approved`; and while programs need approval, from the Node's own tools only for
    /// an administrator: an API session.
    ApprovedPanel,
    /// As `Approved`; and while programs need approval, from any program only for root or
    /// an elevated administrator (the panel does it otherwise): leaving, switching and
    /// forgetting sites, as setting the site's address. (A check of its own in each
    /// handler let a blocked program run by an administrator leave.)
    AdminWhileApproving,
}

const fn command(name: &'static str, access: PanelAccess) -> PanelDoor {
    PanelDoor {
        at: PanelAt::Command(name),
        access,
    }
}

const fn call(method: &'static str, path: &'static str, access: PanelAccess) -> PanelDoor {
    PanelDoor {
        at: PanelAt::Call(method, path),
        access,
    }
}

const fn local(
    method: MethodFilter,
    path: &'static str,
    access: LocalAccess,
    route: fn(MethodFilter) -> MethodRouter<Api>,
) -> LocalDoor {
    LocalDoor {
        method,
        path,
        access,
        route,
    }
}

const fn program(
    name: &'static str,
    access: ProgramAccess,
    run: fn(&NodeCore, &Req<'_>) -> Element,
) -> ProgramDoor {
    ProgramDoor { name, access, run }
}

/// How many commands the panel has.
pub(crate) const fn count_commands() -> usize {
    let (mut n, mut i) = (0, 0);
    while i < OPERATIONS.len() {
        let doors = OPERATIONS[i].panel;
        let mut j = 0;
        while j < doors.len() {
            if matches!(doors[j].at, PanelAt::Command(_)) {
                n += 1;
            }
            j += 1;
        }
        i += 1;
    }
    n
}

/// The panel's commands ([`count_commands`] of them), in the table's order.
pub(crate) const fn commands<const N: usize>() -> [&'static str; N] {
    let mut names = [""; N];
    let (mut n, mut i) = (0, 0);
    while i < OPERATIONS.len() {
        let doors = OPERATIONS[i].panel;
        let mut j = 0;
        while j < doors.len() {
            if let PanelAt::Command(name) = doors[j].at {
                names[n] = name;
                n += 1;
            }
            j += 1;
        }
        i += 1;
    }
    names
}

/// Who may give the panel's command `cmd`; `None`: there is no such command.
pub(crate) fn command_access(cmd: &str) -> Option<PanelAccess> {
    OPERATIONS
        .iter()
        .flat_map(|o| o.panel)
        .find(|d| matches!(d.at, PanelAt::Command(name) if name == cmd))
        .map(|d| d.access)
}

// ---- one request for the panel and the programs

/// A request the panel and the programs both make. What each door gives is read as that
/// door always read it: a missing or odd field is the same default or refusal as before.
pub(crate) trait Ask: Sized {
    type Done: Answer;

    /// From the panel's JSON body.
    fn of_panel(body: &[u8]) -> Result<Self, Refusal>;

    /// From a program request's attributes.
    fn of_program(m: &Element) -> Result<Self, Refusal>;

    fn run(self, core: &NodeCore) -> Result<Self::Done, Refusal>;
}

/// What an operation gives once done, in each door's form.
pub(crate) trait Answer {
    /// The panel's: `{"ok": true, …}`.
    fn json(&self) -> Value;

    /// The answer to program request `id`.
    fn element(&self, id: &str) -> Element;
}

/// Done, with nothing more to say.
impl Answer for () {
    fn json(&self) -> Value {
        json!({"ok": true})
    }

    fn element(&self, id: &str) -> Element {
        Element::new("ok").with_attr("id", id)
    }
}

/// `O` asked by the panel with the JSON `body`.
pub(crate) fn asked_by_panel<O: Ask>(core: &NodeCore, body: &[u8]) -> Result<Value, Refusal> {
    Ok(O::of_panel(body)?.run(core)?.json())
}

/// `O` asked by a program: a request's handler.
pub(super) fn asked<O: Ask>(core: &NodeCore, rq: &Req<'_>) -> Element {
    match O::of_program(rq.m).and_then(|o| o.run(core)) {
        Ok(done) => done.element(&rq.id),
        Err(e) => rq.refused(e),
    }
}

/// The panel's body; one that isn't JSON has no fields.
fn fields(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_default()
}

/// The text of the panel's field `k`; "" when it isn't there or isn't a text.
fn text(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_owned()
}

/// An attribute that says yes.
fn yes(m: &Element, k: &str) -> bool {
    m.attr(k) == Some("true")
}

// ---- joining a site

/// The one join (§N.46): by an `IDNJ1-…` token through the link, or by a join code from
/// the site's Site Manager (§N.11.8).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Join {
    Token(String),
    Code(String),
}

/// What a door joins a site through: the Node itself, or its link (which also runs with no
/// Node around it).
pub(crate) trait Joins {
    fn by_token(&self, token: &str) -> io::Result<()>;
    fn by_code(&self, code: &str) -> io::Result<()>;
}

impl Joins for NodeCore {
    fn by_token(&self, token: &str) -> io::Result<()> {
        let f = self.token_join.lock_ok().clone();
        f.and_then(|f| f(token)).unwrap_or_else(|| {
            Err(Code::NoLink.io("the link isn't running: a token join needs it"))
        })
    }

    fn by_code(&self, code: &str) -> io::Result<()> {
        self.join_code(code).map_err(io::Error::from)
    }
}

impl Joins for crate::link::client::LinkClient {
    fn by_token(&self, token: &str) -> io::Result<()> {
        self.enrol(token).map(|_| ())
    }

    fn by_code(&self, code: &str) -> io::Result<()> {
        self.sites().join_by_code(code)
    }
}

impl Join {
    /// The panel's and the programs': the token when one is given, else the code, taken for
    /// what it looks like (a token given as `code` is one).
    fn as_it_looks(token: Option<&str>, code: Option<&str>) -> Join {
        let what = token
            .filter(|t| !t.trim().is_empty())
            .or(code)
            .unwrap_or("")
            .trim();
        if what.starts_with("IDNJ1-") {
            Join::Token(what.to_owned())
        } else {
            Join::Code(what.to_owned())
        }
    }

    /// The local API's: each field is what its name says, and one of them is needed.
    pub(crate) fn as_named(token: Option<String>, code: Option<String>) -> io::Result<Join> {
        let given = |v: Option<String>| v.filter(|v| !v.trim().is_empty());
        match (given(token), given(code)) {
            (Some(t), _) => Ok(Join::Token(t.trim().to_owned())),
            (None, Some(c)) => Ok(Join::Code(c)),
            (None, None) => Err(idn_common::err::invalid_input(
                "token (IDNJ1-…) or code: how to join",
            )),
        }
    }

    /// Joins the site `by` the door's way in.
    pub(crate) fn join(&self, by: &impl Joins) -> io::Result<()> {
        match self {
            Join::Token(t) => by.by_token(t),
            Join::Code(c) => by.by_code(c),
        }
    }
}

impl Ask for Join {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Join, Refusal> {
        let v = fields(body);
        Ok(Join::as_it_looks(v["token"].as_str(), v["code"].as_str()))
    }

    fn of_program(m: &Element) -> Result<Join, Refusal> {
        Ok(Join::as_it_looks(m.attr("token"), m.attr("code")))
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        self.join(core).map_err(Refusal::from)
    }
}

/// This machine's person, joining by code: the Site Manager shows the same code, or not
/// (§N.11).
pub(crate) struct ConfirmSite {
    matches: bool,
}

impl Ask for ConfirmSite {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        let matches = fields(body)["matches"].as_bool().unwrap_or(false);
        Ok(ConfirmSite { matches })
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        let matches = yes(m, "matches");
        Ok(ConfirmSite { matches })
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        let e = core
            .enrollment()
            .ok_or_else(|| Code::Conflict.why("no site being joined"))?;
        e.confirm_code(self.matches);
        Ok(())
    }
}

/// Leaves the site (§N.42): its certificates forgotten, no site after.
pub(crate) struct LeaveSite;

impl Ask for LeaveSite {
    type Done = ();

    fn of_panel(_: &[u8]) -> Result<Self, Refusal> {
        Ok(LeaveSite)
    }

    fn of_program(_: &Element) -> Result<Self, Refusal> {
        Ok(LeaveSite)
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.leave_site()
    }
}

/// A remembered site (§N.43) made the active one: its slot, id or name.
pub(crate) struct SwitchSite(String);

impl Ask for SwitchSite {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        Ok(SwitchSite(text(&fields(body), "site")))
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(SwitchSite(m.attr("site").unwrap_or("").to_owned()))
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.switch_site(&self.0, false)
    }
}

/// A remembered site (§N.43) that isn't active forgotten.
pub(crate) struct ForgetSite(String);

impl Ask for ForgetSite {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        Ok(ForgetSite(text(&fields(body), "site")))
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(ForgetSite(m.attr("site").unwrap_or("").to_owned()))
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.forget_site(&self.0)
    }
}

/// The site asked again now (§N.4.2).
pub(crate) struct Retry;

impl Ask for Retry {
    type Done = ();

    fn of_panel(_: &[u8]) -> Result<Self, Refusal> {
        Ok(Retry)
    }

    fn of_program(_: &Element) -> Result<Self, Refusal> {
        Ok(Retry)
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.retry();
        Ok(())
    }
}

/// The site asked for its newest release for this machine now (§N.42).
pub(crate) struct CheckUpdates;

impl Ask for CheckUpdates {
    type Done = ();

    fn of_panel(_: &[u8]) -> Result<Self, Refusal> {
        Ok(CheckUpdates)
    }

    fn of_program(_: &Element) -> Result<Self, Refusal> {
        Ok(CheckUpdates)
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.check_updates()
    }
}

// ---- routes

/// Routes of this machine's receivers (idn-routing.md §A.3), applied together. The panel
/// gives a receiver's changes, a program one (`idn-node route`; several are `routes`).
pub(crate) struct SetRoutes(Vec<RouteChange>);

impl Ask for SetRoutes {
    type Done = ();

    /// `{receiver, changes: [{ch, tx, tx_ch}]}`; `tx: ""` clears.
    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        let v: Value = serde_json::from_slice(body).map_err(|e| format!("bad JSON: {e}"))?;
        let receiver = text(&v, "receiver").trim().to_owned();
        let mut changes = Vec::new();
        for c in v["changes"].as_array().into_iter().flatten() {
            let num = |k: &str| {
                c[k].as_u64()
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|&n| n < 256)
            };
            let ch = num("ch").ok_or("each change needs ch, 0 to 255")?;
            let tx = text(c, "tx").trim().to_owned();
            let to = if tx.is_empty() {
                None
            } else {
                Some((tx, num("tx_ch").ok_or("each route needs tx_ch, 0 to 255")?))
            };
            changes.push(RouteChange {
                receiver: receiver.clone(),
                ch,
                to,
            });
        }
        if receiver.is_empty() || changes.is_empty() {
            return Err("give a receiver and at least one change".into());
        }
        Ok(SetRoutes(changes))
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(SetRoutes(vec![RouteChange::parse(m)?]))
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.apply_routes(&self.0, false).map_err(Refusal::from)
    }
}

/// A receiver's latency from this machine (idn-routing.md §A.12): `ms` none for the
/// program's own.
pub(crate) struct ReceiverLatency {
    receiver: String,
    ms: Option<u32>,
}

impl Ask for ReceiverLatency {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        let v = fields(body);
        Ok(ReceiverLatency {
            ms: crate::panel::latency_of(&v)?,
            receiver: text(&v, "receiver"),
        })
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(ReceiverLatency {
            ms: receiver_latency(m)?,
            receiver: m.attr("receiver").unwrap_or("").to_owned(),
        })
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.set_receiver_latency(&self.receiver, self.ms, false)
            .map_err(Refusal::from)
    }
}

// ---- linked computers (§N.32)

/// The computers on the network that take links.
pub(crate) struct FindPairs;

pub(crate) struct PairsFound(Vec<idn_open_protocol::discovery::service::Found>);

impl Answer for PairsFound {
    fn json(&self) -> Value {
        let machines: Vec<Value> = self
            .0
            .iter()
            .map(|f| json!({"name": f.instance, "addr": f.addr.to_string(), "port": f.port}))
            .collect();
        json!({"ok": true, "machines": machines})
    }

    fn element(&self, id: &str) -> Element {
        self.0
            .iter()
            .fold(Element::new("machines").with_attr("id", id), |e, f| {
                e.with_child(crate::pairs::found_element(f))
            })
    }
}

impl Ask for FindPairs {
    type Done = PairsFound;

    fn of_panel(_: &[u8]) -> Result<Self, Refusal> {
        Ok(FindPairs)
    }

    fn of_program(_: &Element) -> Result<Self, Refusal> {
        Ok(FindPairs)
    }

    fn run(self, core: &NodeCore) -> Result<PairsFound, Refusal> {
        Ok(PairsFound(core.pair_find()))
    }
}

/// Another computer asked to link: an address and port (found on the network), or `host`,
/// a name or an address, `:port` only when not the usual one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AskPair(std::net::SocketAddr);

/// The computer asked, and the code both show; its answer comes in the status
/// (`pairs.outgoing`).
pub(crate) struct PairAsked {
    name: String,
    code: String,
}

impl Answer for PairAsked {
    fn json(&self) -> Value {
        json!({"ok": true, "name": self.name, "code": self.code})
    }

    fn element(&self, id: &str) -> Element {
        ().element(id)
            .with_attr("name", &self.name)
            .with_attr("code", &self.code)
    }
}

impl Ask for AskPair {
    type Done = PairAsked;

    /// (Nothing usable given is the same refusal as a name not found.)
    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        let v = fields(body);
        match (v["addr"].as_str(), v["port"].as_u64(), v["host"].as_str()) {
            (Some(a), Some(p), _) => format!("{a}:{p}").parse().ok(),
            (_, _, Some(h)) => crate::pairs::lookup_v4(h),
            _ => None,
        }
        .map(AskPair)
        .ok_or_else(crate::pairs::not_looked_up)
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        match (m.attr("addr").zip(m.attr("port")), m.attr("host")) {
            (Some((a, p)), _) => format!("{a}:{p}").parse().ok(),
            (None, Some(h)) => {
                Some(crate::pairs::lookup_v4(h).ok_or_else(crate::pairs::not_looked_up)?)
            }
            (None, None) => None,
        }
        .map(AskPair)
        .ok_or_else(|| Code::BadRequest.why("addr and port, or host: the computer to ask"))
    }

    fn run(self, core: &NodeCore) -> Result<PairAsked, Refusal> {
        let (name, code) = core.pair_ask(self.0)?;
        Ok(PairAsked { name, code })
    }
}

/// This machine's person's word on the request it made: the codes match, or cancel.
pub(crate) struct ConfirmPair {
    ok: bool,
    code: Option<String>,
}

impl Ask for ConfirmPair {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        let v = fields(body);
        Ok(ConfirmPair {
            ok: v["ok"].as_bool().unwrap_or(false),
            code: v["code"].as_str().map(str::to_owned),
        })
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(ConfirmPair {
            ok: yes(m, "ok"),
            code: m.attr("code").map(str::to_owned),
        })
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.pair_confirm(self.ok, self.code.as_deref())
    }
}

/// This machine's person's answer to the request waiting: accepted (remembered, or this
/// time only) or not.
pub(crate) struct AnswerPair {
    accept: bool,
    remember: bool,
    code: Option<String>,
}

impl Ask for AnswerPair {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        let v = fields(body);
        Ok(AnswerPair {
            accept: v["accept"].as_bool().unwrap_or(false),
            remember: v["remember"].as_bool().unwrap_or(false),
            code: v["code"].as_str().map(str::to_owned),
        })
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(AnswerPair {
            accept: yes(m, "accept"),
            remember: yes(m, "remember"),
            code: m.attr("code").map(str::to_owned),
        })
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.pair_answer(self.accept, self.remember, self.code.as_deref())
    }
}

/// A link forgotten, by its fingerprint.
pub(crate) struct RemovePair(String);

impl Ask for RemovePair {
    type Done = ();

    fn of_panel(body: &[u8]) -> Result<Self, Refusal> {
        Ok(RemovePair(text(&fields(body), "fp")))
    }

    fn of_program(m: &Element) -> Result<Self, Refusal> {
        Ok(RemovePair(m.attr("fp").unwrap_or("").to_owned()))
    }

    fn run(self, core: &NodeCore) -> Result<(), Refusal> {
        core.pair_remove(&self.0)
    }
}

#[cfg(test)]
mod tests;
