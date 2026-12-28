//! Routes (§A) the Node applies and pushes to its receivers.

use super::requests::Req;
use super::*;

/// The longest route state a program may report (`ok`, `connecting`, `no_source`,
/// `no_channel`, idn-routing.md §A.3); a longer one is dropped, as a long `via` is.
pub(super) const MAX_ROUTE_STATE: usize = 32;

impl NodeCore {
    /// Route changes, from this machine or the Site Manager (`from_site`; idn-routing.md
    /// §A.3, §A.4): kept in `routes.xml`, then told to the programs offering the receivers.
    /// A machine locked by the site takes them from the Site Manager only (idn-site-manager.md §SM.3).
    pub fn apply_routes(&self, changes: &[RouteChange], from_site: bool) -> io::Result<()> {
        // (The site first: with another one active since, its lock wasn't looked at.)
        let site = self.settings().site;
        if !from_site && self.site_locked() {
            return Err(locked());
        }
        self.put_routes(site.as_deref(), changes, &[])
    }

    /// `put` puts other settings in force, `changing` held: with another site active in them,
    /// its routes come in force under the same hold of the routes. (They came a while after:
    /// a change in between saved the last site's routes over the new one's.) The programs
    /// offering receivers whose routes or latency differ there are told, one with none in the
    /// new site too. (They weren't: each played the last site's routes until one was changed.)
    /// The last site's floors go: only a site on the trust connection sees them to clear them.
    /// (Over the link alone, or in no site, receivers were held late by them for good.)
    pub(super) fn with_its_routes<T>(&self, put: impl FnOnce() -> T) -> T {
        let (done, another, changed) = {
            let _one_at_a_time = self.saving_routes.lock_ok();
            let before = self.settings().site;
            let done = put();
            let mut changed = Vec::new();
            let another = self.settings().site != before;
            if another {
                let t = RouteTable::load(&self.site_file("routes.xml"));
                let was = std::mem::replace(&mut *self.routes.lock_ok(), t.clone());
                changed = was.receivers();
                changed.extend(t.receivers());
                changed.retain(|r| was.routes(r) != t.routes(r) || was.latency(r) != t.latency(r));
                changed.extend(std::mem::take(&mut *self.floors.lock_ok()).into_keys());
                changed.sort();
                changed.dedup();
            }
            (done, another, changed)
        };
        if another {
            self.drop_sync_floors();
        }
        for name in changed {
            self.push_routes(&name);
        }
        done
    }

    /// The routes kept, tried again now and then after they couldn't be read; the programs
    /// offering the receivers are told what they are.
    pub(super) fn take_up_routes(&self) {
        let taken = {
            // (While a change is saved: at the next round, the site loop doesn't wait.)
            let Some(_one_at_a_time) = self.saving_routes.try_lock_ok() else {
                return;
            };
            let path = self.site_file("routes.xml");
            let mut held = self.routes.lock_ok();
            held.look_again(&path).then(|| held.receivers())
        };
        for name in taken.into_iter().flatten() {
            self.push_routes(&name);
        }
    }

    /// Route changes and receivers' latencies (`None`: the program's own) put in together:
    /// on a copy of the table, saved once, then in force and told to the programs offering
    /// the receivers. A save that fails leaves all of them out (a save that failed left
    /// changes in force while the answer said they failed: a bug round; and a
    /// message's latencies were put in one by one). Who reads the routes meanwhile has the
    /// table before the change, and doesn't wait for the disk. `site`: the slot active as the
    /// change was asked for; with another one active since, or while which one is active isn't
    /// known, it is refused.
    pub(super) fn put_routes(
        &self,
        site: Option<&str>,
        changes: &[RouteChange],
        latencies: &[(String, Option<u32>)],
    ) -> io::Result<()> {
        let (changed, latencies_changed) = {
            // (Until the changed table is in force: the next change starts from it, and is
            // saved after it.)
            let _one_at_a_time = self.saving_routes.lock_ok();
            // (Made in the folder of no site, and gone once the settings were read.)
            self.settings_known()?;
            // (The site and its table change under this hold: the path is the table's.)
            if self.settings().site.as_deref() != site {
                return Err(Code::Conflict
                    .io("this machine's site was changed meanwhile: the routes are as they were"));
            }
            let path = self.site_file("routes.xml");
            let (taken, mut t) = {
                let mut held = self.routes.lock_ok();
                // (Refused while the routes kept can't be read: they would be saved over.)
                let taken = held.read_again(&path)?;
                (taken, held.clone())
            };
            let mut changed: Vec<String> = changes
                .iter()
                .filter(|c| t.apply(c))
                .map(|c| c.receiver.clone())
                .collect();
            let latencies_changed: Vec<&(String, Option<u32>)> = latencies
                .iter()
                .filter(|(receiver, ms)| t.set_latency(receiver, *ms))
                .collect();
            changed.extend(latencies_changed.iter().map(|(r, _)| r.clone()));
            let all = if taken { t.receivers() } else { Vec::new() };
            if !changed.is_empty() {
                t.save(&path)?;
                *self.routes.lock_ok() = t;
            }
            changed.extend(all);
            changed.sort();
            changed.dedup();
            (changed, latencies_changed)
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
        for (receiver, ms) in latencies_changed {
            self.log(&match ms {
                Some(ms) => format!("latency: {receiver} {ms} ms"),
                None => format!("latency: {receiver} as its program sets it"),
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

    /// The receiver's routes (and latency), to the programs offering it: one after the other,
    /// so the newest are the last each gets. (Read before a switch of the site and sent after
    /// the new site's, the last site's stayed with the receiver.)
    pub(super) fn push_routes(&self, name: &str) {
        let _one_at_a_time = self.telling_routes.lock_ok();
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
        let site = self.settings().site;
        if !from_site && self.site_locked() {
            return Err(locked());
        }
        if receiver.trim().is_empty() {
            return Err(idn_common::err::invalid_input("latency: no receiver"));
        }
        // (On a copy, as routes: it stayed set in memory when its save failed.)
        self.put_routes(site.as_deref(), &[], &[(receiver.to_owned(), ms)])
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
    /// name, server or passphrase.
    pub(super) fn rebuild_member(&self) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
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
            // (Codes aren't confirmed on this machine: the Site Manager's approval is
            // enough, §N.11.4; the library's step, `Enrollment::start_confirming`, is
            // left off, so `site_confirm` has nothing to answer here.)
            match Enrollment::start_with_site_key(
                EnrollmentConfig {
                    discovery_server: server.clone(),
                    state_dir: dir,
                    name: s.name.clone(),
                    role: DeviceRole::App,
                    passphrase: None,
                },
                site.clone(),
            ) {
                Ok(e) => {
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
        let old = {
            let mut held = self.member.write_ok();
            // (Looked at under the lock the end takes after it says so: no membership is
            // left running once the Node has ended.)
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            std::mem::replace(&mut *held, m)
        };
        // Another site's (switched or left, §N.43): the one replaced ends now. Its connection
        // lingered, and a site switched away from could still act through it (its
        // revocation deleted that site's certificate). The same site's (a new name) lingers
        // as before: the Site Manager's change is answered on it.
        let another = old.slot != self.member.read_ok().slot;
        if let Some(e) = old.enrollment
            && another
        {
            // Its remote sessions first: each has a connection of its own, on which the site
            // left kept seeing the screen.
            let remote = self
                .remote_support
                .lock_ok()
                .as_ref()
                .and_then(std::sync::Weak::upgrade);
            if let Some(r) = remote {
                r.stop_all();
            }
            e.close();
        }
    }

    pub(super) fn req_route_state(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let rx = m.attr("receiver").unwrap_or("");
        // Only channels a route can name, and a state no longer than a real one: each
        // goes into the status and the report, which any u16 and any length pushed past
        // a message's size.
        let n_of = |c: &Element| -> Option<u16> {
            c.attr("n")?
                .parse::<u16>()
                .ok()
                .filter(|&n| n < idn_open_protocol::node::routing::MAX_CHANNELS)
        };
        let states: BTreeMap<u16, String> = m
            .children_named("ch")
            .filter_map(|c| {
                let s = c.attr("state").filter(|s| s.len() <= MAX_ROUTE_STATE)?;
                Some((n_of(c)?, s.to_owned()))
            })
            .collect();
        let need = m.attr("need_ms").and_then(|v| v.parse::<u32>().ok());
        // The channels with a signal arriving (§A.15).
        let signal: std::collections::BTreeSet<u16> = m
            .children_named("ch")
            .filter(|c| c.attr("sig") == Some("1"))
            .filter_map(n_of)
            .collect();
        // The transport each channel's sound comes by (§A.16).
        let via: BTreeMap<u16, String> = m
            .children_named("ch")
            .filter_map(|c| {
                let v = c.attr("via").filter(|v| !v.is_empty() && v.len() <= 16)?;
                Some((n_of(c)?, v.to_owned()))
            })
            .collect();
        // Each playing channel's lane lock (`lock`, `lock_ms`, `lock_ppm`, `lock_ended`).
        let lock: BTreeMap<u16, idn_open_protocol::audio::LaneLock> = m
            .children_named("ch")
            .filter_map(|c| {
                Some((
                    c.attr("n")?.parse().ok()?,
                    idn_open_protocol::node::routing::lock_from(c)?,
                ))
            })
            .collect();
        // And its lane's cost (`cost`).
        let cost: BTreeMap<u16, idn_open_protocol::audio::LaneCost> = m
            .children_named("ch")
            .filter_map(|c| Some((n_of(c)?, idn_open_protocol::node::routing::cost_from(c)?)))
            .collect();
        if let Some(c) = self.clients.lock_ok().get_mut(&cid) {
            for r in c.regs.values_mut() {
                if r.kind == "audio_rx" && r.name == rx {
                    r.states = states.clone();
                    r.need_ms = need;
                    r.signal = signal.clone();
                    r.via = via.clone();
                    r.lock = lock.clone();
                    r.cost = cost.clone();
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

    /// Several at once, all or none (§A.4: a matrix's drag run from a program, as
    /// the Site Manager's batches are).
    pub(super) fn req_routes(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        match m
            .children_named("route")
            .map(RouteChange::parse)
            .collect::<io::Result<Vec<_>>>()
            .and_then(|all| self.apply_routes(&all, false))
        {
            Ok(()) => rq.ok(),
            Err(e) => rq.refused(e),
        }
    }

    /// A receiver's sync-group floor from this machine (§A.14; the Site Manager's
    /// come in `idn_node_set`): refused on a machine the site locked.
    pub(super) fn req_receiver_floor(&self, rq: &Req<'_>) -> Element {
        let m = rq.m;
        if self.site_locked() {
            rq.error(Code::SiteLocked, "this machine is locked by its site")
        } else {
            self.set_receiver_floor(
                m.attr("receiver").unwrap_or(""),
                m.attr("ms").and_then(|v| v.parse().ok()),
            );
            rq.ok()
        }
    }
}
