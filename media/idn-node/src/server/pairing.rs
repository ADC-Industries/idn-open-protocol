//! Joining and pairing: tokens, the panel's PIN, approvals, signed updates; relayed pairings
//! (§N.42.3) and the panels' requests.

use super::requests::Req;
use super::*;

/// Relayed pairings' tickets kept for the programs that asked (as many as the
/// membership keeps answers for).
const KEY_TICKETS: usize = 64;

impl NodeCore {
    /// Uses a panel token: once, within 60 s of its issue; whether it is full
    /// ([`NodeCore::issue_token`]).
    pub fn take_token(&self, t: &str) -> Option<bool> {
        let mut v = self.tokens.lock_ok();
        v.retain(|(_, at, _)| at.elapsed() < Duration::from_secs(60));
        let i = v.iter().position(|(x, _, _)| {
            idn_open_protocol::trust::proto::same_secret(t.as_bytes(), x.as_bytes())
        })?;
        Some(v.remove(i).2)
    }

    /// An update offered by the Site Manager (idn-site-manager.md §SM.9): a release of the
    /// application carrying this Node, checked ([`crate::update::check_offer`]), fetched
    /// and handed to the carrier (now or at the next start) on a thread of its own.
    pub(super) fn take_update(self: &Arc<Self>, e: &Element) -> io::Result<()> {
        use crate::update;
        let (m, p) = update::check_offer(&self.dir, e, Some(&self.update_track()))
            .inspect_err(|err| {
                self.log(&format!(
                    "update {} offered by the Site Manager refused: {err}",
                    e.attr("version").unwrap_or("")
                ))
            })?;
        let host = self
            .settings()
            .server
            .ok_or_else(|| io::Error::other("update: not in a site"))?;
        // The name without its port, an IPv6 address bracketed for the URL (consistency
        // round 2026-12-02: a bare IPv6 address lost its last group).
        let host = match idn_common::net::split_host(&host).0 {
            h if h.contains(':') => format!("[{h}]"),
            h => h.to_owned(),
        };
        let when_now = e.attr("when") != Some("restart");
        // One at a time, whichever path (this one, the link's) asked: held until the
        // package is handed over or kept (the files then say an install is under way).
        let busy = idn_open_protocol::update::take_busy(&self.dir)?;
        *self.update.lock_ok() = Some(update::Progress {
            state: "downloading".into(),
            version: m.version.clone(),
            ..Default::default()
        });
        self.log(&format!(
            "update {} of {}: fetching it from the Site Manager",
            m.version, m.product
        ));
        let (core, e) = (self.clone(), e.clone());
        std::thread::Builder::new()
            .name("idn-node-update".into())
            .spawn(move || {
                let _busy = busy;
                let set = |state: &str, error: &str, progress: u8| {
                    *core.update.lock_ok() = Some(update::Progress {
                        state: state.into(),
                        version: m.version.clone(),
                        error: error.into(),
                        progress,
                    });
                };
                let got = update::fetch(&core.dir, &host, &e, &m, &p, &|pc| {
                    set("downloading", "", pc)
                });
                let proof = update::proof_of(&e);
                // Handed to the carrier, or kept for the next start: from here the files
                // say how it goes (a refusal left "installing" here for good, every next
                // offer refused as one in progress; bug run B).
                let r = got.and_then(|pkg| {
                    if when_now {
                        update::install(
                            &core.dir,
                            &m,
                            &pkg,
                            &proof,
                            core.service.load(Ordering::Relaxed),
                            false,
                        )
                    } else {
                        update::stage(&core.dir, &m.version, &pkg, &proof)
                    }
                });
                match r {
                    Ok(()) => {
                        *core.update.lock_ok() = None;
                        core.log(&format!(
                            "update {}: {}",
                            m.version,
                            if when_now {
                                "handed to the carrier"
                            } else {
                                "installed at the next start"
                            }
                        ));
                    }
                    Err(err) => {
                        core.log(&format!("update {}: {err}", m.version));
                        set("failed", &err.to_string(), 0);
                    }
                }
            })?;
        Ok(())
    }

    /// Checks a PIN that leaves simple mode (§N.20): none set, anything goes; five wrong
    /// in a row, a minute's wait.
    pub(super) fn check_panel_pin(&self, pin: &str) -> Result<(), String> {
        let Some(hash) = self.settings().panel_pin else {
            return Ok(());
        };
        // The try counted as wrong before the (slow) check: tries at the same time can't
        // all slip under the limit (as logins).
        self.pin_lock
            .check(|| idn_open_protocol::web::verify_password(&hash, pin.trim()))
    }

    /// Where the program at `exe` stands (§N.8.1).
    pub fn approval(&self, exe: &str) -> Approval {
        let s = self.settings();
        if !s.approve_programs {
            return Approval::Allowed;
        }
        if !exe.is_empty() {
            if let Some(r) = s.programs.iter().find(|r| super::same_path(&r.path, exe)) {
                return if r.allow {
                    Approval::Allowed
                } else {
                    Approval::Blocked
                };
            }
            if installed_with_node(exe) {
                return Approval::Allowed;
            }
        }
        Approval::Pending
    }

    /// Whether program `cid` may relay pairings with the site's code: the program that
    /// hosts this Node (the same process, as the system tells it) or an
    /// administrator. Any other program here gets no code, and its relayed requests wait
    /// for a person (bug run 2026-11-25: on a relay machine any program read the code and
    /// verified its own request). By process, not by executable path: paths compared after
    /// `canonicalize` never matched on Windows (`\\?\`), nor on Linux after an upgrade
    /// replaced the running file (bug run B).
    fn may_relay(&self, cid: u64) -> bool {
        self.clients.lock_ok().get(&cid).is_some_and(|c| {
            // (The executable known means the system gave the process too, not the
            // program's own word in its hello.)
            c.admin || (!c.exe.is_empty() && c.pid == std::process::id())
        })
    }

    /// The program on connection `cid` ("" when not known).
    fn exe_of(&self, cid: u64) -> String {
        self.clients
            .lock_ok()
            .get(&cid)
            .map(|c| c.exe.clone())
            .unwrap_or_default()
    }

    /// A client's pairing relayed by a program here (a host program on a machine
    /// without the Site Manager, idn-node.md §N.42.3): to the site, and its answer
    /// back.
    pub(super) fn req_key_request(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        match self.enrollment() {
            Some(e) => match e.request_key(
                m.attr("client").unwrap_or(""),
                m.attr("pin")
                    .filter(|p| !p.is_empty() && self.may_relay(cid)),
            ) {
                Ok(t) => {
                    let mut kt = self.key_tickets.lock_ok();
                    kt.insert(t, (self.exe_of(cid), cid));
                    while kt.len() > KEY_TICKETS {
                        kt.pop_first();
                    }
                    rq.ok().with_attr("ticket", &t.to_string())
                }
                Err(x) => rq
                    .error("failed", &x.to_string())
                    .with_attr("kind", &format!("{:?}", x.kind())),
            },
            None => rq.error("state", "not in a site"),
        }
    }

    /// The site's pairing code, for relaying (§N.42.3): only to the program hosting this Node
    /// or an administrator.
    pub(super) fn req_pairing_code(&self, rq: &Req<'_>) -> Element {
        if !self.may_relay(rq.cid) {
            return rq.error(
                "denied",
                "the pairing code is for the program hosting this IDN Node (or an administrator)",
            );
        }
        match self.enrollment() {
            Some(e) => match e.pairing_code_left(Duration::from_secs(5)) {
                Ok((code, until, left)) => rq
                    .ok()
                    .with_attr("code", &code)
                    .with_attr("until", &until.to_string())
                    .with_attr("left", &left.as_secs().to_string()),
                Err(x) => rq
                    .error("failed", &x.to_string())
                    .with_attr("kind", &format!("{:?}", x.kind())),
            },
            None => rq.error("state", "not in a site"),
        }
    }

    /// A relayed pairing's answer, for the program that asked (§N.42.3).
    pub(super) fn req_key_answer(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        match (
            self.enrollment(),
            m.attr("ticket").and_then(|t| t.parse::<u64>().ok()),
        ) {
            // (Only the program that asked is answered: an answer is taken once, and
            // it is a site key.)
            (Some(_), Some(t))
                if !self.key_tickets.lock_ok().get(&t).is_some_and(|(exe, by)| {
                    // (By its program file; one the system didn't say: by its
                    // connection.)
                    if exe.is_empty() {
                        *by == cid
                    } else {
                        *exe == self.exe_of(cid)
                    }
                }) =>
            {
                rq.error("bad", "no such pairing")
            }
            (Some(e), Some(t)) => match e.key_status(t) {
                idn_open_protocol::trust::KeyStatus::Waiting { code_wrong } => {
                    let w = rq.ok().with_attr("waiting", "true");
                    if code_wrong {
                        w.with_attr("code", "wrong")
                    } else {
                        w
                    }
                }
                idn_open_protocol::trust::KeyStatus::Answered(g) => rq
                    .ok()
                    .with_attr("approved", if g.approved { "true" } else { "false" })
                    .with_attr("key_id", &g.id)
                    .with_attr("key", &g.key)
                    .with_attr("scope", &g.scope)
                    .with_attr("engine", &g.engine)
                    .with_attr("error", &g.error),
            },
            (None, _) => rq.error("state", "not in a site"),
            _ => rq.error("bad", "no ticket"),
        }
    }

    /// A relayed request taken back by the program that asked (§N.42.3).
    pub(super) fn req_key_withdraw(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        match (
            self.enrollment(),
            m.attr("ticket").and_then(|t| t.parse::<u64>().ok()),
        ) {
            (Some(e), Some(t)) => {
                let mine = self.key_tickets.lock_ok().get(&t).is_some_and(|(exe, by)| {
                    if exe.is_empty() {
                        *by == cid
                    } else {
                        *exe == self.exe_of(cid)
                    }
                });
                if !mine {
                    rq.error("bad", "no such pairing")
                } else {
                    // (Kept while its answer is still to collect: a key that came
                    // just before is the program's; bug run 2026-11-24.)
                    match e.withdraw_key_request(t) {
                        Ok(()) => {
                            self.key_tickets.lock_ok().remove(&t);
                            rq.ok()
                        }
                        Err(x) => rq
                            .error("failed", &x.to_string())
                            .with_attr("kind", &format!("{:?}", x.kind())),
                    }
                }
            }
            (None, _) => rq.error("state", "not in a site"),
            _ => rq.error("bad", "no ticket"),
        }
    }

    /// A named API key used by a program here (idn-node.md §N.42): to the site.
    pub(super) fn req_key_used(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        if let Some(e) = self.enrollment() {
            e.send_to_authority(
                &Element::new("idn_key_used").with_attr("key", m.attr("key").unwrap_or("")),
            );
        }
        rq.ok()
    }

    /// The panels' simple mode (§N.20): is there a PIN.
    pub(super) fn req_panel_lock(&self, rq: &Req<'_>) -> Element {
        let s = self.settings();
        panel_element(&s, self.site_locked()).with_attr("id", &rq.id)
    }

    /// The panels' simple mode (§N.20): is the PIN right.
    pub(super) fn req_panel_unlock(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match self.check_panel_pin(m.attr("pin").unwrap_or("")) {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("denied", &e),
        }
    }

    /// The panels' simple mode (§N.20): a new PIN (none: cleared).
    pub(super) fn req_panel_pin(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match self.set(Change {
            panel_pin: Some(m.attr("pin").map(str::to_owned).filter(|p| !p.is_empty())),
            ..Default::default()
        }) {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("refused", &e.to_string()),
        }
    }

    /// A one-time token for a session on the Node's API (§N.6), as a URL that takes it
    /// (`GET` it within 60 s: `{"session"}`); none when the API isn't served (a product
    /// hosting the Node without it).
    pub(super) fn req_panel_token(&self, rq: &Req<'_>) -> Element {
        let cid = rq.cid;
        if !self.panel_running() {
            return rq.error(
                "no_panel",
                "this IDN Node runs without its HTTP API (the program hosting it is its UI)",
            );
        }
        let port = self.settings().panel_port;
        // A full session (approvals and the like) for root / an elevated administrator,
        // or while programs need no approval; else one that can't change them (F6-1).
        let full = !self.settings().approve_programs
            || self.clients.lock_ok().get(&cid).is_some_and(|c| c.admin);
        Element::new("panel_token")
            .with_attr("id", &rq.id)
            .with_attr(
                "url",
                &format!(
                    "http://127.0.0.1:{port}/api/v1/session?t={}",
                    self.issue_token(full)
                ),
            )
    }

    /// A one-time token for IDN Data's panel, for `idn data --open` when IDN Data
    /// already runs; with `key`, the key itself, for an IDN Data this Node didn't
    /// start (so the Node's tokens open it). An approved program only (its access in
    /// the request table), which could ask for tokens anyway.
    pub(super) fn req_data_panel(&self, rq: &Req<'_>) -> Element {
        if rq.m.attr("key") == Some("1") {
            return rq.ok().with_attr("key", &self.data_panel_key());
        }
        rq.ok().with_attr("t", &self.data_panel_token())
    }
}
