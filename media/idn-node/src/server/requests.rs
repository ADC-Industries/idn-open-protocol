//! The Node's control requests (from its panel, programs, the Site Manager): each looked up
//! in the table of operations ([`OPERATIONS`]), its access checked and its handler run; and
//! the requests that have no other home here.

use super::operations::{OPERATIONS, ProgramAccess as Access, ProgramDoor};
use super::*;
use crate::asker::Asker;
use Access::{AdminWhileApproving, ApprovedLinking, ApprovedPanel, Open};
use std::sync::LazyLock;

/// One request as its handler sees it: the program's connection, the request, and its
/// replies (each naming the request's `id`).
pub(super) struct Req<'a> {
    pub(super) cid: u64,
    pub(super) m: &'a Element,
    pub(super) id: String,
}

impl Req<'_> {
    pub(super) fn ok(&self) -> Element {
        Element::new("ok").with_attr("id", &self.id)
    }

    pub(super) fn error(&self, code: Code, text: &str) -> Element {
        error(&self.id, code, text)
    }

    /// The refusal `why` as this request's answer.
    pub(super) fn refused(&self, why: impl Into<Refusal>) -> Element {
        let why = why.into();
        self.error(why.code, &why.text)
    }
}

/// The error answering request `id` (§N.4.1): why, and its code ([`Code`]).
pub(super) fn error(id: &str, code: Code, text: &str) -> Element {
    Element::new("error")
        .with_attr("id", id)
        .with_attr("code", code.as_str())
        .with_attr("text", text)
}

/// Every request the Node answers (any other: `not_found`): the programs' doors of the
/// table of operations.
static REQUESTS: LazyLock<Vec<&'static ProgramDoor>> =
    LazyLock::new(|| OPERATIONS.iter().flat_map(|o| o.program).collect());

impl NodeCore {
    /// One request (§N.4.2) to its reply.
    pub(super) fn handle(&self, cid: u64, m: &Element) -> Element {
        let rq = Req {
            cid,
            m,
            id: m.attr("id").unwrap_or("0").to_owned(),
        };
        let Some(request) = REQUESTS.iter().find(|r| r.name == m.name) else {
            let other = m.name.as_str();
            return rq.error(Code::NotFound, &format!("no request {other:?}"));
        };
        if request.access != Open
            && let Err(refused) = self.may_make(&rq, request.access)
        {
            return refused;
        }
        (request.run)(self, &rq)
    }

    /// Whether program `cid` may make a request of `access` other than `Open`: what uses
    /// the machine's identity or changes it waits for the operator (§N.8.1).
    fn may_make(&self, rq: &Req<'_>, access: Access) -> Result<(), Element> {
        let cid = rq.cid;
        // (The program and the settings read once: this runs for every request but the
        // open ones.)
        let (exe, admin) = self
            .clients
            .lock_ok()
            .get(&cid)
            .map(|c| (c.exe.clone(), c.admin))
            .unwrap_or_default();
        let s = self.settings();
        let approving = s.approve_programs;
        // Linking and joining through the Node's own tools (allowed without asking:
        // any program may run them) are for an administrator while programs need
        // approval: a waiting program read a link's code with `idn-node link`, then
        // had `idn-node link accept CODE` answer it.
        let own_tool = installed_with_node(&exe)
            && !s.programs.iter().any(|r| super::same_path(&r.path, &exe));
        if own_tool && approving && access == ApprovedLinking && !admin {
            return Err(rq.error(
                Code::NotAllowed,
                "while programs need approval, linking and joining from the command line are for root / an elevated administrator (or use the panel)",
            ));
        }
        // An API session likewise (a waiting program ran one of the Node's own tools to
        // get a session, and linked the machine, cleared the PIN or switched services
        // through the API): only an administrator.
        if own_tool && approving && access == ApprovedPanel && !admin {
            return Err(rq.error(
                Code::NotAllowed,
                "while programs need approval, an API session from the Node's own tools is for root / an elevated administrator",
            ));
        }
        match self.approval(&exe) {
            Approval::Allowed => {}
            Approval::Pending => {
                return Err(rq.error(
                    Code::NeedsApproval,
                    "this program waits for approval on the IDN Node (idn-node set program-allow=PATH, or the application carrying it)",
                ));
            }
            Approval::Blocked => {
                return Err(rq.error(
                    Code::NeedsApproval,
                    "this program is blocked on the IDN Node (idn-node set program-forget=PATH asks again)",
                ));
            }
        }
        if approving && access == AdminWhileApproving && !admin {
            return Err(rq.error(
                Code::NotAllowed,
                "while programs need approval, leaving, switching or forgetting sites is done from the panel, or as root / an elevated administrator",
            ));
        }
        Ok(())
    }

    /// Whose program `cid` is, for the paths its requests name ([`crate::asker`]).
    pub(super) fn asker(&self, cid: u64) -> Asker {
        let clients = self.clients.lock_ok();
        let Some(c) = clients.get(&cid) else {
            return Asker::Other(None);
        };
        let own = c.admin || c.owner.as_ref().is_some_and(crate::ipc::is_this_account);
        Asker::of(own, c.owner.clone())
    }

    pub(super) fn req_media(&self, rq: &Req<'_>) -> Element {
        let mut e = self.media.element().with_attr("id", &rq.id);
        if let Some(c) = &self.member.read_ok().channel {
            for d in c.devices() {
                e = e.with_child(
                    Element::new("machine")
                        .with_attr("fp", &d.fingerprint)
                        .with_attr("name", &d.name),
                );
            }
        }
        e
    }

    /// The media folder's index, for a program on this machine (IDN Data, §N.26):
    /// `<library json="{op, …}"/>` → `<ok json="…"/>` (`LibraryServer::local`: rescan,
    /// set, move, delete, import, the preview copies' settings).
    pub(super) fn req_library(&self, rq: &Req<'_>) -> Element {
        let v: serde_json::Value = match serde_json::from_str(rq.m.attr("json").unwrap_or("")) {
            Ok(v) => v,
            Err(e) => return rq.error(Code::BadRequest, &format!("json: {e}")),
        };
        let Some(index) = self.media.index() else {
            return rq.error(
                Code::NotRunning,
                "the media folder's index can't be opened (the Node's log says why)",
            );
        };
        // (By its connection: what it holds is let go of as it goes, [`Core::serve`].)
        let answer = index.local_of(rq.cid, &v);
        // (It went while it was asking: nothing it was given is kept for it.)
        if !self.clients.lock_ok().contains_key(&rq.cid) {
            index.program_gone(rq.cid);
        }
        match answer {
            Ok(r) => rq.ok().with_attr("json", &r.to_string()),
            Err(e) => rq.refused(e),
        }
    }

    /// The folders a program has for the machine's cloud backup
    /// ([`idn_open_protocol::node::folders`]).
    pub(super) fn req_folders(&self, rq: &Req<'_>) -> Element {
        let told = idn_open_protocol::node::folders::from_element(rq.m);
        match self.cloud().told(told, &self.asker(rq.cid)) {
            Ok(()) => {
                self.hand_over_folders();
                rq.ok()
            }
            Err(e) => rq.refused(e),
        }
    }

    /// What a backup's destination holds and a restore from it (`<restore json="{op, …}"/>`
    /// → `<ok json="…"/>`, [`crate::cloud::CloudCopy::here_asked`]).
    pub(super) fn req_restore(&self, rq: &Req<'_>) -> Element {
        // (What it holds is not said again in an error: a sign-in is in it.)
        let Ok(v) = serde_json::from_str::<serde_json::Value>(rq.m.attr("json").unwrap_or(""))
        else {
            return rq.error(Code::BadRequest, "json: not JSON");
        };
        match self
            .cloud()
            .here_asked(&v, self.in_site(), &self.asker(rq.cid))
        {
            Ok(r) => rq.ok().with_attr("json", &r.to_string()),
            Err(e) => rq.refused(e),
        }
    }

    /// Sends a file of the media folder to a machine of the site (by fingerprint
    /// or name), whose Node keeps it in its own media folder.
    pub(super) fn req_media_send(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let dir = self.media.dir();
        let path = match (m.attr("path"), m.attr("file")) {
            (Some(p), _) => PathBuf::from(p),
            (None, Some(f)) => dir.join(f),
            _ => return rq.error(Code::BadRequest, "path or file: a file of the media folder"),
        };
        // An archived library item: its bytes are in the library's bucket, not here; it
        // is restored first (`archive_restore`), then sent. (Not looked for on another
        // computer: the machine's own account signed in to it.)
        if !idn_common::fsutil::on_network(&path)
            && !path.exists()
            && let Some(rel) = idn_library::index::rel(&dir, &path)
            && let Some(ix) = self.media.index()
            && let Some(id) = ix.id_of(&rel)
            && ix.is_archived(&id)
        {
            return rq.error(
                Code::Archived,
                &format!("{rel}: {} (restore it first)", idn_library::ARCHIVED),
            );
        }
        if !crate::media::inside(&dir, &path) {
            return rq.error(
                Code::BadRequest,
                &format!(
                    "{}: not a file in the media folder {} (only those can be sent)",
                    path.display(),
                    dir.display()
                ),
            );
        }
        let Some(ch) = self.member.read_ok().channel.clone() else {
            return rq.error(Code::NoSite, "this machine isn't in a site");
        };
        let to = m.attr("to").unwrap_or("");
        let Some(peer) = ch
            .devices()
            .into_iter()
            .find(|d| d.fingerprint == to || d.name == to)
        else {
            return rq.error(
                Code::NotFound,
                &format!("no machine {to:?} in the site now"),
            );
        };
        let file = path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = std::fs::metadata(&path).map_or(0, |x| x.len());
        // `replace`: the box replaces a finished file of the name (once all of the
        // new one is there and checked) instead of keeping "NAME (2).EXT" beside it
        // (2026-11-26).
        let replace = m.attr("replace") == Some("true");
        let offer = format!(
            "{}{}-{file}",
            if replace {
                crate::media::REPLACE_PREFIX
            } else {
                crate::media::ID_PREFIX
            },
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        // Noted before it is offered: the box may fetch it all before the answer
        // is back here ("sent", §N.25).
        self.media.note(crate::media::Transfer {
            way: "out",
            id: offer.clone(),
            peer: peer.name.clone(),
            peer_fp: peer.fingerprint.clone(),
            file,
            size,
            done: Arc::new(AtomicU64::new(0)),
            state: "offered".into(),
            at: idn_common::epoch::secs(),
        });
        // Within a program's 5 s for an answer: accepting is at once, the file
        // follows (the receiving Node fetches it).
        let r = ch.push(&peer.fingerprint, &offer, &path, Duration::from_secs(4));
        use idn_open_protocol::channel::Reply;
        let (code, state) = match &r {
            Ok(Reply::Ok(_)) => {
                return rq
                    .ok()
                    .with_attr("to", &peer.name)
                    .with_attr("offer", &offer);
            }
            Ok(Reply::Refused) => (Code::MachineRefused, "refused".to_owned()),
            Ok(x @ Reply::Unknown) => (Code::Unsupported, format!("failed: {x:?}")),
            Ok(x) => (Code::MachineRefused, format!("failed: {x:?}")),
            Err(e) => (crate::refused::of_peer(e), format!("failed: {e}")),
        };
        self.media
            .set_out_state(&offer, &peer.fingerprint, state.clone());
        rq.error(code, &format!("{}: {state}", peer.name))
    }

    pub(super) fn req_identity(&self, rq: &Req<'_>) -> Element {
        self.identity().with_attr("id", &rq.id)
    }

    pub(super) fn req_clock(&self, rq: &Req<'_>) -> Element {
        self.clock_element().with_attr("id", &rq.id)
    }

    pub(super) fn req_sign(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let Some(data) = m.attr("data").and_then(unb64) else {
            return rq.error(Code::BadRequest, "no data");
        };
        match self.sign(m.attr("key").unwrap_or(""), &data) {
            Ok(sig) => Element::new("signed")
                .with_attr("id", &rq.id)
                .with_attr("sig", &b64(&sig)),
            Err(why) => {
                if why.code == Code::NotAllowed {
                    self.log("refused to sign something that isn't a TLS handshake");
                }
                rq.refused(why)
            }
        }
    }

    pub(super) fn req_options(&self, rq: &Req<'_>) -> Element {
        // (The site's own: a program takes what it is given as the site's it is in, and
        // would then pass over that site's documents of a lower version.)
        let o = self
            .enrollment()
            .map(|e| e.site_options().map_or_else(|| e.options(), |(_, o)| o))
            .unwrap_or_default();
        o.to_element().with_attr("id", &rq.id)
    }

    /// `<remote_unattended on="true|false"/>`: whether the site lets remote control start
    /// here without asking (idn-site-manager.md §SM.10.2): pushed over the link
    /// (`remote_unattended`), or the site's options on the LAN (this machine's own over
    /// the site's); off when neither says on.
    pub(super) fn req_remote_unattended(&self, rq: &Req<'_>) -> Element {
        let linked = self
            .remote_support
            .lock_ok()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|r| r.unattended());
        let lan = self.enrollment().is_some_and(|e| {
            e.options()
                .for_device(&e.fingerprint())
                .bool(idn_open_protocol::remote::UNATTENDED_OPTION)
                .unwrap_or(false)
        });
        Element::new("remote_unattended")
            .with_attr("id", &rq.id)
            .with_attr("on", if linked || lan { "true" } else { "false" })
    }

    /// `<direct_path to="IP:port"/>`: a port on this machine carrying the source at `to`
    /// on another machine of the site directly, answered `<direct_path id to addr
    /// worked="true|false" error/>` (asked again: the same port, and how its paths went).
    pub(super) fn req_direct_path(&self, rq: &Req<'_>) -> Element {
        let Some(to) =
            rq.m.attr("to")
                .and_then(|t| t.parse::<std::net::SocketAddr>().ok())
        else {
            return rq.error(Code::BadRequest, "to: the source's IP:port");
        };
        match crate::link::direct::open(to) {
            Ok(addr) => {
                let (worked, error) = crate::link::direct::state(to).unwrap_or((false, None));
                let mut e = Element::new("direct_path")
                    .with_attr("id", &rq.id)
                    .with_attr("to", &to.to_string())
                    .with_attr("addr", &addr.to_string())
                    .with_attr("worked", if worked { "true" } else { "false" });
                if let Some(error) = error {
                    e = e.with_attr("error", &error);
                }
                e
            }
            Err(e) => rq.refused(e),
        }
    }

    /// The site's audio transmitters and their channel counts (§E.12.12), as the
    /// site last said (asked again when older than 5 s): a desk's routing view.
    pub(super) fn req_site_transmitters(&self, rq: &Req<'_>) -> Element {
        match self.enrollment() {
            Some(e) => e.site_transmitters().into_iter().fold(
                Element::new("site_transmitters").with_attr("id", &rq.id),
                |out, t| {
                    let mut tx = Element::new("tx")
                        .with_attr("name", &t.name)
                        .with_attr("channels", &t.channels.to_string())
                        .with_attr("machine", &t.machine);
                    // Where its sound comes from (§A.16), where the program said.
                    if let Some(o) = &t.origin {
                        for (k, v) in o.attrs() {
                            tx = tx.with_attr(k, &v);
                        }
                    }
                    out.with_child(tx)
                },
            ),
            None => Element::new("site_transmitters").with_attr("id", &rq.id),
        }
    }

    pub(super) fn req_directory(&self, rq: &Req<'_>) -> Element {
        match self.enrollment() {
            Some(e) => {
                e.watch_directory();
                directory_element(&e, &rq.id)
            }
            None => rq.error(Code::NoSite, "not in a site"),
        }
    }

    /// One file-channel endpoint a machine: the Node's own while it runs (§N.25).
    pub(super) fn req_endpoint(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        if self.member.read_ok().channel.is_some() {
            self.log("a program's file channel: refused (the Node's is this machine's)");
            return rq.error(
                Code::InUse,
                "the IDN Node's file channel is this machine's endpoint (idn-node.md §N.25)",
            );
        }
        match (
            self.enrollment(),
            m.attr("port").and_then(|p| p.parse().ok()),
        ) {
            (Some(e), Some(port)) => {
                // (`tcp="1"`: it listens on TCP too, idn-extensions.md §E.12.8.)
                e.announce_endpoint(port, matches!(m.attr("tcp"), Some("1" | "true")));
                rq.ok()
            }
            (None, _) => rq.error(Code::NoSite, "not in a site"),
            _ => rq.error(Code::BadRequest, "no port"),
        }
    }

    pub(super) fn req_status(&self, rq: &Req<'_>) -> Element {
        let mut parts = self.status_parts();
        // The links' codes (a request waiting here, this machine's own) only to a caller
        // the `pairs` request is for: a program waiting for approval read them here (bug
        // run 2026-12). Others get the links only, as `identity` gives them.
        if self.may_make(rq, ApprovedLinking).is_err() {
            let site = self.in_site();
            parts.pairs = self
                .pairs
                .element(!site, false)
                .with_attr("in_site", if site { "true" } else { "false" });
            // One of the Node's own programs (its session agent) is told that a request
            // waits and from whom, without its code, so it can say so on the desktop
            // while programs need approval; any other program is told
            // nothing of it.
            let exe = self.clients.lock_ok().get(&rq.cid).map(|c| c.exe.clone());
            if exe.is_some_and(|e| installed_with_node(&e))
                && let Some(asking) = self.pairs.asking()
            {
                parts.pairs = parts.pairs.with_child(asking);
            }
        }
        parts.element().with_attr("id", &rq.id)
    }

    /// The Node's typed events after place `after` (§N.41), for a client: each its
    /// place and its JSON (`event`, `level`, `text`, `at` and its fields); `now` the
    /// place to ask from next; `lost` some after `after` no longer kept.
    pub(super) fn req_notices(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        let after = m.attr("after").and_then(|v| v.parse().ok()).unwrap_or(0);
        let (l, now, lost) = self.problem_events.since_numbered(after);
        l.into_iter().fold(
            Element::new("notices")
                .with_attr("id", &rq.id)
                .with_attr("now", &now.to_string())
                .with_attr("lost", if lost { "true" } else { "false" }),
            |e, (seq, v)| {
                e.with_child(
                    Element::new("notice")
                        .with_attr("seq", &seq.to_string())
                        .with_text(&v.to_string()),
                )
            },
        )
    }

    /// Ctrl+Alt+Del for a screen under remote control (R.25): Windows lets only a
    /// service raise it, and the screen's capture runs in the user's session, so it
    /// asks here (an approved program only: its access in the request table).
    pub(super) fn req_sas(&self, rq: &Req<'_>) -> Element {
        if !self.service {
            return rq.error(
                Code::Unsupported,
                "Ctrl+Alt+Del needs the IDN Node running as the service",
            );
        }
        match idn_input::send_sas() {
            Ok(()) => rq.ok(),
            Err(e) => rq.refused(e),
        }
    }

    pub(super) fn req_register(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let kind = m.attr("kind").unwrap_or("output").to_owned();
        let name = m.attr("name").unwrap_or("").to_owned();
        // Within bounds: each goes into the report to the Site Manager, which a
        // program could otherwise push past a message's size.
        if kind.len() > 32
            || name.len() > 256
            || m.attr("handle").is_some_and(|h| h.len() > 64)
            || m.attr("labels").is_some_and(|l| l.len() > 16 * 1024)
        {
            return rq.error(Code::BadRequest, "a kind, name, handle or labels too long");
        }
        // The program's own handle (sent again after a reconnect), else a new one.
        let handle = m
            .attr("handle")
            .filter(|h| !h.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.next.fetch_add(1, Ordering::Relaxed).to_string());
        let channels_attr = if kind == "audio_rx" {
            "channels"
        } else {
            "audio_channels"
        };
        let channels = m
            .attr(channels_attr)
            .and_then(|c| c.parse::<u16>().ok())
            .filter(|c| (1..=idn_open_protocol::node::routing::MAX_CHANNELS).contains(c));
        if kind == "audio_rx" && (name.trim().is_empty() || channels.is_none()) {
            return rq.error(
                Code::BadRequest,
                "a receiver needs a name and 1 to 256 channels",
            );
        }
        let reg = Reg {
            kind: kind.clone(),
            name: name.clone(),
            port: m.attr("port").and_then(|p| p.parse().ok()),
            channels,
            labels: parse_labels(m.attr("labels")),
            states: BTreeMap::new(),
            need_ms: None,
            signal: Default::default(),
            levels: None,
            status: m
                .attr("status")
                .filter(|s| s.len() <= 16 * 1024)
                .map(str::to_owned),
            // What a receiver is, and an output's sound's origin (§A.16).
            rx_kind: m
                .attr("rx_kind")
                .map(|k| idn_open_protocol::node::routing::ReceiverKind::parse(k).name())
                .filter(|k| *k != "other")
                .unwrap_or("")
                .to_owned(),
            origin: idn_open_protocol::node::routing::AudioOrigin::from_element(m).filter(|o| {
                o.kind.len() <= 32
                    && o.device.len() <= 256
                    && m.attr("origin_channels").map_or(0, str::len) <= 16 * 1024
            }),
            via: BTreeMap::new(),
            lock: BTreeMap::new(),
            cost: BTreeMap::new(),
        };
        {
            // What registrations carry in all (name, labels, status), per program
            // and for the machine: each goes into the Node's status and its report
            // to the Site Manager, which a few large ones pushed past a message's
            // size, the Node's status failing for every program and the machine
            // falling off its site.
            const PER_PROGRAM: usize = 64 * 1024;
            const PER_MACHINE: usize = 512 * 1024;
            let size = |r: &Reg| {
                r.name.len()
                    + r.labels.iter().map(|l| l.len()).sum::<usize>()
                    + r.status.as_ref().map_or(0, String::len)
                    + r.origin.as_ref().map_or(0, |o| {
                        o.device.len() + o.channels.iter().map(String::len).sum::<usize>()
                    })
            };
            let mut clients = self.clients.lock_ok();
            // One program per receiver name on the machine: looked at under the same hold
            // as the insert below (two registering at once both passed).
            if kind == "audio_rx" {
                let taken = clients.iter().find_map(|(c, cl)| {
                    cl.regs
                        .iter()
                        .any(|(h, r)| {
                            r.kind == "audio_rx" && r.name == name && (*c != cid || *h != handle)
                        })
                        .then(|| cl.app.clone())
                });
                if let Some(app) = taken {
                    return rq.error(
                        Code::InUse,
                        &format!("receiver {name:?} is offered by {app}"),
                    );
                }
            }
            let (mut mine, mut all) = (size(&reg), size(&reg));
            // (A program's share counted over all its connections: one that opened
            // eight filled the machine's, and no other program could register; bug
            // review 3.)
            // (A program file the system didn't say is no program's: its own
            // connection only.)
            let exe = clients
                .get(&cid)
                .map(|c| c.exe.clone())
                .filter(|e| !e.is_empty());
            for (c, cl) in clients.iter() {
                let same_program = *c == cid || Some(&cl.exe) == exe.as_ref();
                for (h, r) in &cl.regs {
                    if *c == cid && *h == handle {
                        continue;
                    }
                    all += size(r);
                    if same_program {
                        mine += size(r);
                    }
                }
            }
            if mine > PER_PROGRAM || all > PER_MACHINE {
                return rq.error(
                    Code::TooMany,
                    "too much registered (names, labels and status)",
                );
            }
            if let Some(c) = clients.get_mut(&cid) {
                if c.regs.len() >= 256 && !c.regs.contains_key(&handle) {
                    return rq.error(Code::TooMany, "this program has 256 registrations already");
                }
                c.regs.insert(handle.clone(), reg);
            }
        }
        let mut reply = Element::new("registered")
            .with_attr("id", &rq.id)
            .with_attr("handle", &handle);
        if kind == "audio_rx" {
            let _one_at_a_time = self.telling_routes.lock_ok();
            let routes = self.routes_for(&name);
            // Also as an event, which the program goes by: a registration sent again after
            // a reconnect isn't waited for, and a change may go out before this answer.
            self.tell(cid, &routes);
            reply = reply.with_child(routes);
        }
        reply
    }

    pub(super) fn req_unregister(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        if let (Some(h), Some(c)) = (m.attr("handle"), self.clients.lock_ok().get_mut(&cid)) {
            c.regs.remove(h);
        }
        rq.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// Who may make which request: each name once, and the requests waiting for approval
    /// as they were when they were a list of names apart from the requests (2026-12-02).
    /// A change here is a change of what a waiting program may do.
    #[test]
    fn access_of_each_request() {
        let names: BTreeSet<&str> = REQUESTS.iter().map(|r| r.name).collect();
        assert_eq!(names.len(), REQUESTS.len(), "a request listed twice");
        let with = |a: &[Access]| -> BTreeSet<&'static str> {
            REQUESTS
                .iter()
                .filter(|r| a.contains(&r.access))
                .map(|r| r.name)
                .collect()
        };
        let approved: BTreeSet<&str> = [
            "audio_apps",
            "crash",
            "data_panel",
            "direct_path",
            "directory",
            "displays",
            "encoders",
            "endpoint",
            "folders",
            "get_levels",
            "key_answer",
            "key_request",
            "key_used",
            "key_withdraw",
            "library",
            "log",
            "log_file",
            "media_send",
            "notices",
            "offline_desk",
            "pair_answer",
            "pair_confirm",
            "pair_remove",
            "pair_request",
            "pair_use",
            "pairing_code",
            "pairs",
            "panel_pin",
            "panel_token",
            "panel_unlock",
            "receiver_floor",
            "receiver_latency",
            "restore",
            "route",
            "routes",
            "sas",
            "services_state",
            "set",
            "sign",
            "site_confirm",
            "site_forget",
            "site_hold",
            "site_join",
            "site_leave",
            "site_switch",
            "sites",
        ]
        .into();
        assert_eq!(
            with(&[
                Access::Approved,
                Access::ApprovedLinking,
                Access::ApprovedPanel,
                Access::AdminWhileApproving,
            ]),
            approved
        );
        let linking: BTreeSet<&str> = [
            "pair_answer",
            "pair_confirm",
            "pair_remove",
            "pair_request",
            "pair_use",
            "pairs",
            "site_confirm",
            "site_join",
        ]
        .into();
        assert_eq!(with(&[Access::ApprovedLinking]), linking);
        assert_eq!(
            with(&[Access::ApprovedPanel]),
            BTreeSet::from(["panel_token"])
        );
        // An administrator's only while programs need approval, whatever the program
        // (each handler checked it apart, and leaving needed no approval at all).
        assert_eq!(
            with(&[Access::AdminWhileApproving]),
            BTreeSet::from(["site_forget", "site_leave", "site_switch"])
        );
    }
}
