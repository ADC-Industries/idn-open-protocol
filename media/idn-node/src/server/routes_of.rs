//! Routes (§A) the Node applies and pushes to its receivers.

use super::requests::Req;
use super::*;

impl NodeCore {
    /// Route changes, from this machine or the Site Manager (`from_site`; idn-routing.md
    /// §A.3, §A.4): kept in `routes.xml`, then told to the programs offering the receivers.
    /// A machine locked by the site takes them from the Site Manager only (idn-site-manager.md §SM.3).
    pub fn apply_routes(&self, changes: &[RouteChange], from_site: bool) -> io::Result<()> {
        if !from_site && self.site_locked() {
            return Err(locked());
        }
        let changed: Vec<String> = {
            // On a copy, put in place once saved: a save that failed left the changes
            // in force while the answer said they failed (bug round F, F6-10).
            let mut held = self.routes.lock_ok();
            let mut t = held.clone();
            let mut changed: Vec<String> = changes
                .iter()
                .filter(|c| t.apply(c))
                .map(|c| c.receiver.clone())
                .collect();
            changed.sort();
            changed.dedup();
            if !changed.is_empty() {
                t.save(&self.site_file("routes.xml"))?;
                *held = t;
            }
            changed
        };
        for c in changes {
            self.log(&match &c.to {
                Some((tx, tx_ch)) => format!(
                    "route: {} channel {} <- {tx} channel {}",
                    c.receiver,
                    c.ch + 1,
                    tx_ch + 1
                ),
                None => format!("route: {} channel {} cleared", c.receiver, c.ch + 1),
            });
        }
        for name in changed {
            self.push_routes(&name);
        }
        Ok(())
    }

    /// The receiver's `routes` as its program gets them: the routes, the latency the site
    /// set (§A.12) and its sync group's floor (§A.14).
    pub(super) fn routes_for(&self, name: &str) -> Element {
        let mut e = {
            let t = self.routes.lock_ok();
            routes_element(name, &t.routes(name), t.latency(name))
        };
        if let Some(f) = self.floors.lock_ok().get(name) {
            e = e.with_attr("floor_ms", &f.to_string());
        }
        e
    }

    /// A receiver's sync-group floor from the Site Manager (§A.14; `None` clears it):
    /// kept while the Node runs and told to the program with its routes.
    pub fn set_receiver_floor(&self, receiver: &str, ms: Option<u32>) {
        let changed = {
            let mut f = self.floors.lock_ok();
            match ms.filter(|&m| m > 0) {
                Some(m) => f.insert(receiver.to_owned(), m) != Some(m),
                None => f.remove(receiver).is_some(),
            }
        };
        if changed {
            self.push_routes(receiver);
        }
    }

    /// The receiver's routes (and latency), to the programs offering it.
    pub(super) fn push_routes(&self, name: &str) {
        let routes = self.routes_for(name);
        {
            let owners: Vec<u64> = self
                .clients
                .lock_ok()
                .iter()
                .filter(|(_, c)| {
                    c.regs
                        .values()
                        .any(|r| r.kind == "audio_rx" && r.name == name)
                })
                .map(|(id, _)| *id)
                .collect();
            for cid in owners {
                self.tell(cid, &routes);
            }
        }
    }

    /// A receiver's latency (idn-routing.md §A.12), from this machine or the Site Manager
    /// (`from_site`; `None` clears it: the program's own): kept in `routes.xml` and told to
    /// the program offering the receiver with its routes.
    pub fn set_receiver_latency(
        &self,
        receiver: &str,
        ms: Option<u32>,
        from_site: bool,
    ) -> io::Result<()> {
        if !from_site && self.site_locked() {
            return Err(locked());
        }
        if receiver.trim().is_empty() {
            return Err(idn_common::err::invalid_input("latency: no receiver"));
        }
        {
            let mut t = self.routes.lock_ok();
            if !t.set_latency(receiver, ms) {
                return Ok(());
            }
            t.save(&self.site_file("routes.xml"))?;
        }
        self.log(&match ms {
            Some(ms) => format!("latency: {receiver} {ms} ms"),
            None => format!("latency: {receiver} as its program sets it"),
        });
        self.push_routes(receiver);
        Ok(())
    }

    /// Starts the site's file channel (media files, §N.25) once the machine is enrolled;
    /// it needs the site's certificate, which comes with the approval.
    pub(super) fn ensure_channel(&self) {
        let e = {
            let m = self.member.read_ok();
            if m.channel.is_some() {
                return;
            }
            match &m.enrollment {
                Some(e) if matches!(e.state(), TrustState::Enrolled { .. }) => e.clone(),
                _ => return,
            }
        };
        match idn_open_protocol::channel::Channel::start(
            idn_open_protocol::channel::ChannelConfig::new(e.clone()),
            self.media.clone(),
        ) {
            Ok(c) => {
                let mut m = self.member.write_ok();
                // Unless the membership changed meanwhile.
                if m.enrollment.as_ref().is_some_and(|x| Arc::ptr_eq(x, &e)) {
                    m.channel = Some(c);
                }
            }
            Err(x) => self.log(&format!("site: no file channel yet: {x}")),
        }
    }

    /// (Re)starts the membership from the settings: after a start, or a change of the
    /// name, server or passphrase. `admin_code` is the authority's one-time code to
    /// become an administrator.
    pub(super) fn rebuild_member(&self, admin_code: Option<String>) {
        let s = self.settings();
        let mut m = Member::default();
        let site = s.psk.as_ref().and_then(|k| match SiteKey::from_psk(k) {
            Ok(k) => Some(k),
            Err(e) => {
                self.log(&format!("passphrase: {e}"));
                None
            }
        });
        // Its slot (§N.43): the active site's, else the found site's being asked; a server
        // set without one (none could be made) runs in a new one.
        let slot = self.member_slot(&s);
        // The server set, else a site found on the network being asked; else, for a slot
        // joined over the link (§N.44: certificate, no LAN server), none: the membership
        // runs from the slot's files, so its programs present site trust too.
        let server = s
            .server
            .clone()
            .or_else(|| self.trial_site().map(|t| t.server))
            .or_else(|| {
                slot.as_deref()
                    .filter(|sl| self.slot_joined(sl))
                    .map(|_| String::new())
            });
        if let (Some(server), Some(slot)) = (server.clone(), slot.clone()) {
            let dir = self.slot_dir(&slot);
            if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| self.slot_key(&dir)) {
                self.log(&format!("site: {slot}'s folder: {e}"));
            }
            // (No confirming here: there is no device-side "the code
            // matches" step; the Site Manager's approval is enough, §N.11.4.)
            match Enrollment::start_with_site_key(
                EnrollmentConfig {
                    discovery_server: server.clone(),
                    state_dir: dir,
                    name: s.name.clone(),
                    role: DeviceRole::App,
                    passphrase: None,
                    admin_code,
                },
                site.clone(),
            ) {
                Ok(e) => {
                    // Joined by code, the site is trusted only once its code is confirmed
                    // here (on before its thread starts, F6-8).
                    m.site = e.site_key();
                    m.enrollment = Some(e);
                }
                Err(e) => {
                    self.log(&format!("site: can't use the server {server}: {e}"));
                    m.error = Some(e.to_string());
                }
            }
        } else if let Some(server) = server {
            self.log(&format!("site: {server}: no folder for its membership"));
            m.error = Some("no folder for the site's membership".into());
        }
        if m.enrollment.is_none() {
            m.site = site;
        }
        m.slot = slot;
        let old = std::mem::replace(&mut *self.member.write_ok(), m);
        // Another site's (switched or left, §N.43): the one replaced ends now. Its connection
        // lingered, and a site switched away from could still act through it (its
        // revocation deleted that site's certificate). The same site's (a new name) lingers
        // as before: the Site Manager's change is answered on it.
        if let Some(e) = old.enrollment
            && old.slot != self.member.read_ok().slot
        {
            e.close();
        }
    }

    pub(super) fn req_route_state(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let rx = m.attr("receiver").unwrap_or("");
        let states: BTreeMap<u16, String> = m
            .children_named("ch")
            .filter_map(|c| Some((c.attr("n")?.parse().ok()?, c.attr("state")?.to_owned())))
            .collect();
        let need = m.attr("need_ms").and_then(|v| v.parse::<u32>().ok());
        // The channels with a signal arriving (§A.15).
        let signal: std::collections::BTreeSet<u16> = m
            .children_named("ch")
            .filter(|c| c.attr("sig") == Some("1"))
            .filter_map(|c| c.attr("n")?.parse().ok())
            .collect();
        // The transport each channel's sound comes by (§A.16).
        let via: BTreeMap<u16, String> = m
            .children_named("ch")
            .filter_map(|c| {
                let v = c.attr("via").filter(|v| !v.is_empty() && v.len() <= 16)?;
                Some((c.attr("n")?.parse().ok()?, v.to_owned()))
            })
            .collect();
        if let Some(c) = self.clients.lock_ok().get_mut(&cid) {
            for r in c.regs.values_mut() {
                if r.kind == "audio_rx" && r.name == rx {
                    r.states = states.clone();
                    r.need_ms = need;
                    r.signal = signal.clone();
                    r.via = via.clone();
                }
            }
        }
        rq.ok()
    }

    /// An output's levels while a matrix watches (§A.15): kept for the matrix.
    pub(super) fn req_levels(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let db = m.attr("db").unwrap_or("");
        if let (Some(h), true) = (m.attr("handle"), db.len() <= 8 * 256) {
            let db: String = idn_open_protocol::node::meters::parse(db)
                .iter()
                .map(i32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            if let Some(r) = self
                .clients
                .lock_ok()
                .get_mut(&cid)
                .and_then(|c| c.regs.get_mut(h))
                .filter(|r| r.kind == "output")
            {
                r.levels = Some((Instant::now(), db));
            }
        }
        rq.ok()
    }

    /// This machine's transmitters' levels, for a matrix (the IDN Mixer's panel).
    pub(super) fn req_get_levels(&self, rq: &Req<'_>) -> Element {
        self.levels_element().with_attr("id", &rq.id)
    }

    /// A route change from this machine (`idn-node route`, idn-routing.md §A.3).
    pub(super) fn req_route(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match RouteChange::parse(m).and_then(|c| self.apply_routes(&[c], false)) {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("bad", &e.to_string()),
        }
    }

    /// Several at once, all or none (§A.4: a matrix's drag run from a program, as
    /// the Site Manager's batches are; bug round 2026-11-09).
    pub(super) fn req_routes(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match m
            .children_named("route")
            .map(RouteChange::parse)
            .collect::<io::Result<Vec<_>>>()
            .and_then(|all| self.apply_routes(&all, false))
        {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("bad", &e.to_string()),
        }
    }

    /// A receiver's sync-group floor from this machine (§A.14; the Site Manager's
    /// come in `idn_node_set`): refused on a machine the site locked.
    pub(super) fn req_receiver_floor(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        if self.site_locked() {
            rq.error("locked", "this machine is locked by its site")
        } else {
            self.set_receiver_floor(
                m.attr("receiver").unwrap_or(""),
                m.attr("ms").and_then(|v| v.parse().ok()),
            );
            rq.ok()
        }
    }

    /// A receiver's latency from this machine (idn-routing.md §A.12).
    pub(super) fn req_receiver_latency(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match receiver_latency(m)
            .and_then(|ms| self.set_receiver_latency(m.attr("receiver").unwrap_or(""), ms, false))
        {
            Ok(()) => rq.ok(),
            Err(e) => rq.error("bad", &e.to_string()),
        }
    }
}
