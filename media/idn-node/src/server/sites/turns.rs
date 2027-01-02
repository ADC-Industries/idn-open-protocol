//! The site loop's turns for the remembered sites: the active site's record kept up to
//! date, and the auto-switch (§N.43.2); and the programs holding the auto-switch back
//! (§N.43.5).

use super::*;
use crate::server::requests::Req;

/// What the auto-switch does once it has looked at the network (§N.43.2).
#[derive(Debug, PartialEq, Eq)]
pub(in crate::server) enum AutoSwitch {
    /// Nothing: the active site's Site Manager is there, or no other remembered site is.
    Stay,
    /// To this slot: the one other remembered site found.
    To(String),
    /// Several other remembered sites found (how many): none is chosen.
    Choose(usize),
}

/// The auto-switch's choice: `active`, the active site's id (empty: none known);
/// `others`, the remembered sites it may switch to (slot, id); `found`, the CA
/// fingerprints the Site Managers on the network announce.
pub(in crate::server) fn auto_switch_pick(
    active: &str,
    others: &[(String, String)],
    found: &[String],
) -> AutoSwitch {
    let seen = |id: &str| !id.is_empty() && found.iter().any(|f| f.starts_with(id));
    // The active site's own Site Manager on the network: not lost, no switch.
    if seen(active) {
        return AutoSwitch::Stay;
    }
    let hits: Vec<&String> = others
        .iter()
        .filter(|(_, id)| seen(id))
        .map(|(slot, _)| slot)
        .collect();
    match hits.as_slice() {
        [] => AutoSwitch::Stay,
        [slot] => AutoSwitch::To((*slot).clone()),
        many => AutoSwitch::Choose(many.len()),
    }
}

/// How long a site joined again by a token isn't marked revoked for the certificate it took
/// back: the membership takes the new one within 15 s.
const JOINED_AGAIN: Duration = Duration::from_secs(60);

/// How often the active site's address is looked up again.
const ADDRESS_LOOK_EVERY: Duration = Duration::from_secs(60);

/// How long a server found on the network may be out of reach, the link up, before it is
/// let go of ([`NodeCore::release_turn`]).
const FOUND_LOST: Duration = Duration::from_secs(30);

/// How long after that the site is not looked for on the network (an address that was
/// taken and never answered is not taken again every half minute).
const FOUND_AGAIN: Duration = Duration::from_secs(60);

/// How long the active site's Site Manager is out of reach before it is looked for at
/// another address, and how often it is then looked for.
const FOLLOW_AFTER: Duration = Duration::from_secs(10);
const FOLLOW_EVERY: Duration = Duration::from_secs(30);

/// Whether the Site Manager kept at `server` is to be looked for at another address `now`: an
/// address in numbers, out of reach since `unreachable` ([`FOLLOW_AFTER`]), and the next look
/// due. For as long as that lasts, and on whatever network this machine is: it may be there
/// long before its Site Manager is.
fn follow_due(
    server: Option<&str>,
    unreachable: Option<Instant>,
    next_look: Instant,
    now: Instant,
) -> bool {
    server.is_some_and(|a| kept_numbers(a).is_some())
        && unreachable.is_some_and(|t| now.saturating_duration_since(t) >= FOLLOW_AFTER)
        && now >= next_look
}

impl NodeCore {
    /// Each round of the site loop: the active site's record kept up to date (its id once
    /// it approved, its name, this machine's role, where it was reached, when it was last
    /// active), an older slot of the same site dropped, a revocation noted.
    pub(in crate::server) fn settle_site(&self) {
        // (Looked up before the settings are held: a name server that doesn't answer held
        // every change of them up with it.)
        let address = self.active_address();
        // Not while the settings change: they and the membership are put in place one
        // after the other, and a round between them paired one site's enrollment with
        // another's slot. A busy round is skipped.
        let Ok(_one_at_a_time) = self.changing.try_lock() else {
            return;
        };
        self.sweep_slots();
        // Any slot joined whose id isn't noted yet (active too briefly): from its CA.
        for other in self.slots() {
            let mut r = self.stored_record(&other);
            self.say_damaged(&other, r.damaged);
            if r.id.is_empty() && self.slot_dir(&other).join(RECORD).exists() {
                // (`record` has it from the CA, read again only once that changes.)
                let id = self.record(&other).id;
                if !id.is_empty() {
                    r.id = id;
                    self.save_record(&other, &r);
                }
            }
        }
        let s = self.settings();
        let enrolled = self.enrollment();
        let up = enrolled
            .as_ref()
            .is_some_and(|e| matches!(e.state(), TrustState::Enrolled { connected: true }));
        // (A site whose connection ended, or that was switched away from.)
        self.save_last_active(s.site.as_deref().filter(|_| up));
        let Some(slot) = s.site.clone() else { return };
        let Some(e) = enrolled else { return };
        // (As kept: an id not noted yet is noted here, with the older slots of that site.)
        let mut r = self.stored_record(&slot);
        let before = r.clone();
        let state = e.state();
        // Joined again by a token a moment ago: its membership still has the certificate
        // the site took back, until it tries the new one.
        let joined_again = self
            .joined_again
            .lock_ok()
            .as_ref()
            .is_some_and(|(s, at)| *s == slot && at.elapsed() < JOINED_AGAIN);
        // Revoked, or refused once it was a member (its certificate gone, a new join
        // denied): the same for a remembered site.
        if matches!(state, TrustState::Revoked)
            || (matches!(state, TrustState::Denied) && !r.id.is_empty())
        {
            // (Said once, also when its record can't be saved: it was said again every
            // two seconds.)
            if !r.revoked && !joined_again {
                r.revoked = true;
                if r.id.is_empty() {
                    r.id = e.ca_id().unwrap_or_default();
                }
                if let Some(server) = &s.server {
                    r.server = server.clone();
                }
                self.revoked_now(&slot, &r);
            }
        } else if let Some(id) = e.ca_id() {
            r.id = id.clone();
            // The same site in an older slot (joined again by another address): one slot
            // per site, its pushed values carried over when this one has none. (Every
            // round: the id may have been noted from the CA above already, which skipped
            // this.)
            // (Not while either slot's record can't be read: what it holds isn't known, and
            // the older slot may be the one with the values. An older one that couldn't be
            // read was dropped, the settings in it with it.)
            // (The values carried over are saved before the older slot goes: a save that
            // failed lost them.)
            let mut kept = true;
            for other in self.slots() {
                if r.unread || other == slot {
                    continue;
                }
                let o = self.record(&other);
                if o.unread || o.id != id {
                    continue;
                }
                if r.pushed.is_empty() && !o.pushed.is_empty() {
                    r.pushed = o.pushed;
                    kept = self.keep_record(&slot, &r).is_ok();
                }
                if kept {
                    self.drop_slot(&other);
                }
            }
            if let Some(f) = self
                .sites_found()
                .into_iter()
                .chain(self.sites_seen_list.lock_ok().iter().cloned())
                .find(|f| f.ca.starts_with(&id))
            {
                r.name = f.name;
            }
            if matches!(state, TrustState::Enrolled { connected: true }) {
                let said = self.revoked_said.lock_ok().remove(&slot);
                if std::mem::take(&mut r.revoked) || said {
                    self.say_revoked(&r, true);
                }
                // (Its address is noted below, its settings come with the connection.)
                r.damaged = false;
                let now = idn_common::epoch::secs();
                if let Some(at) = self.records.active(&slot, r.last_active, now) {
                    r.last_active = at;
                }
                if let Some((server, a)) = address
                    && r.server == server
                {
                    r.last_address = Some(a);
                }
            }
        }
        // (A site reached over the link only.)
        if r.damaged && self.link_connected(&s) {
            r.damaged = false;
        }
        if r.name.is_empty() {
            r.name = self
                .trial_site()
                .map(|t| t.name)
                .unwrap_or_else(|| host_of(&r.server));
        }
        // (Another server than the one kept: set by a person, no longer one found.)
        if let Some(server) = s.server.as_ref()
            && r.server != *server
        {
            r.server = server.clone();
            r.found = false;
        }
        if r.psk != s.psk {
            r.psk = s.psk;
        }
        if r != before {
            self.save_record(&slot, &r);
        }
    }

    /// The active site's server and its address, while its Site Manager is connected: looked
    /// up when the server changed, and once a minute.
    fn active_address(&self) -> Option<(String, String)> {
        let server = self.settings().server?;
        let up = self
            .enrollment()
            .is_some_and(|e| matches!(e.state(), TrustState::Enrolled { connected: true }));
        if !up {
            return None;
        }
        let held = self.address_looked.lock_ok().clone();
        let found = match held {
            Some((s, at, found)) if s == server && at.elapsed() < ADDRESS_LOOK_EVERY => found,
            _ => {
                let found = idn_open_protocol::discovery::ds::server_addr(&server)
                    .ok()
                    .map(|a| a.ip().to_string());
                *self.address_looked.lock_ok() =
                    Some((server.clone(), Instant::now(), found.clone()));
                found
            }
        };
        found.map(|a| (server, a))
    }

    /// The site of `slot` revoked this machine, noted in its record `r` just now: said
    /// once, and what the site gave this machine to use goes.
    pub(in crate::server) fn revoked_now(&self, slot: &str, r: &SiteRecord) {
        if self.revoked_said.lock_ok().insert(slot.to_owned()) {
            self.say_revoked(r, false);
            // Its cloud backup's plan, with the site's sign-in, goes now. (On a
            // thread of its own: a restore under way ends first.)
            let cloud = self.cloud().clone();
            std::thread::spawn(move || cloud.forget_plan());
            self.storage().forget_site();
        }
    }

    /// Says that the site of `r` removed this machine: `site_revoked`, once a revocation
    /// (whoever changes [`SiteRecord::revoked`] says it); `over`: that it let it in again,
    /// the same event with `over: true`.
    pub(in crate::server) fn say_revoked(&self, r: &SiteRecord, over: bool) {
        let name = r.shown_name();
        let mut fields = serde_json::json!({"site": r.id, "server": r.server});
        let (level, text) = if over {
            fields["over"] = true.into();
            ("ok", format!("the site {name} let this machine in again"))
        } else {
            ("warning", format!("the site {name} revoked this machine"))
        };
        self.problem_events
            .emit(super::super::problems::SITE_REVOKED, level, &text, fields);
    }

    /// The active site's id and address, once this machine was a member of it.
    pub(in crate::server) fn member_of(&self) -> Option<(String, String)> {
        let s = self.settings();
        let r = self.stored_record(s.site.as_deref()?);
        (!r.id.is_empty()).then(|| (r.id, s.server.unwrap_or(r.server)))
    }

    /// Says once that the record of the site in `slot` is damaged ([`SiteRecord::damaged`]):
    /// the event `site_record_damaged`, again only after it was whole meanwhile.
    fn say_damaged(&self, slot: &str, damaged: bool) {
        let mut said = self.damaged_said.lock_ok();
        if !damaged {
            said.remove(slot);
            return;
        }
        if !said.insert(slot.to_owned()) {
            return;
        }
        drop(said);
        let site = self.record(slot).id;
        let text = format!(
            "what this machine kept of the site {} was damaged and set aside: its address, passphrase and settings are gone until the machine reaches the site again",
            if site.is_empty() { slot } else { &site }
        );
        self.log(&format!("sites: {text}"));
        self.problem_events.emit(
            "site_record_damaged",
            "warning",
            &text,
            serde_json::json!({"site": site, "slot": slot}),
        );
    }

    /// Whether the auto-switch is on: the host's choice while it runs
    /// ([`Self::set_auto_switch_override`]), else the setting `sites.auto_switch`.
    pub(in crate::server) fn auto_switch_on(&self, s: &Settings) -> bool {
        match self.auto_switch_override.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => s.sites.auto_switch,
        }
    }

    /// The auto-switch's turn (§N.43.2), from the site loop: with the active site out of
    /// reach for `sites.switch_after` (20 s just after the start) or no site active, the
    /// network is looked at every 30 s; exactly one other remembered site found is
    /// switched to ([`auto_switch_pick`]).
    pub(in crate::server) fn auto_switch_turn(
        &self,
        next_look: &mut Instant,
        unreachable: &mut Option<Instant>,
    ) {
        let s = self.settings();
        // A site reached by the link only has no Site Manager on this network to look
        // for: never "lost" here; one reached both ways is reached while either is.
        let connected = self.link_only_site(&s)
            || self.link_connected(&s)
            || matches!(
                self.enrollment().map(|e| e.state()),
                Some(TrustState::Enrolled { connected: true })
            );
        if connected {
            // Out of reach again later: a choice made by hand gives way then.
            if unreachable.is_some() {
                *unreachable = None;
            }
            self.auto_lost.store(false, Ordering::Relaxed);
            return;
        }
        let since = *unreachable.get_or_insert_with(Instant::now);
        if !self.auto_lost.swap(true, Ordering::Relaxed) {
            self.auto_paused.store(false, Ordering::Relaxed);
        }
        let wait = if self.uptime() < Duration::from_secs(60) {
            Duration::from_secs(20).min(Duration::from_secs(s.sites.switch_after))
        } else {
            Duration::from_secs(s.sites.switch_after)
        };
        if !self.auto_switch_on(&s)
            || !self.site_holds.lock_ok().is_empty()
            || self.auto_paused.load(Ordering::Relaxed)
            || since.elapsed() < wait
            || Instant::now() < *next_look
            || self.site_locked()
            || self.runs_own_site_now(&s)
        {
            return;
        }
        *next_look = Instant::now() + Duration::from_secs(30);
        let others: Vec<(String, String)> = self
            .slots()
            .into_iter()
            .filter(|x| s.site.as_deref() != Some(x.as_str()) && self.slot_joined(x))
            .filter_map(|x| {
                let r = self.record(&x);
                (!r.revoked && !r.id.is_empty()).then_some((x, r.id))
            })
            .collect();
        if others.is_empty() {
            return;
        }
        let found = idn_open_protocol::discovery::site::find_sites(Duration::from_secs(2));
        self.note_seen(&found);
        let active = s
            .site
            .as_deref()
            .map(|slot| self.record(slot).id)
            .unwrap_or_default();
        let cas: Vec<String> = found.iter().map(|f| f.ca.clone()).collect();
        match auto_switch_pick(&active, &others, &cas) {
            AutoSwitch::To(slot) => {
                if let Err(e) = self.switch_site(&slot, true) {
                    self.log(&format!("sites: switching by itself: {e}"));
                }
            }
            AutoSwitch::Stay => {}
            AutoSwitch::Choose(n) => self.log(&format!(
                "sites: {n} remembered sites found on the network; choose one"
            )),
        }
    }

    /// While the active site's Site Manager has been out of reach for 10 s at an address
    /// kept as numbers: looked for on the network every 30 s, and followed to the address
    /// it announces now ([`Self::follow_lan`]). `unreachable` as
    /// [`Self::auto_switch_turn`] keeps it. On a thread of its own: what is announced is
    /// asked before it is followed, which may take a while.
    pub(in crate::server) fn follow_turn(
        self: &Arc<Self>,
        next_look: &mut Instant,
        unreachable: Option<Instant>,
    ) {
        if unreachable.is_none() {
            return;
        }
        let (s, now) = (self.settings(), Instant::now());
        if s.site.is_none()
            || !follow_due(s.server.as_deref(), unreachable, *next_look, now)
            || self.runs_own_site_now(&s)
        {
            return;
        }
        *next_look = now + FOLLOW_EVERY;
        self.look_for_site(|core, found| {
            core.follow_lan(found, &|slot, at| core.proves_site(slot, at));
        });
    }

    /// While the link is down and the active site's Site Manager is connected on the network:
    /// the link tries it at that address too ([`Self::link_to`]). (Its addresses came from the
    /// link itself alone: with all of them out of date it never came up again.)
    pub(in crate::server) fn link_turn(&self) {
        if self.link_now().is_none_or(|l| l.connected) || self.runs_own_site_now(&self.settings()) {
            return;
        }
        if let Some(at) = self.active_address().and_then(|(_, a)| a.parse().ok()) {
            self.link_to(at);
        }
    }

    /// The network looked at for sites on a thread of its own, and `then` what was found.
    fn look_for_site(
        self: &Arc<Self>,
        then: impl FnOnce(&Arc<Self>, &[idn_open_protocol::discovery::site::SiteInfo]) + Send + 'static,
    ) {
        let weak = Arc::downgrade(self);
        let look = move || {
            let found = idn_open_protocol::discovery::site::find_sites(Duration::from_secs(2));
            let Some(core) = weak.upgrade() else { return };
            if core.stop.load(Ordering::Relaxed) {
                return;
            }
            core.note_seen(&found);
            then(&core, &found);
        };
        let spawned = std::thread::Builder::new()
            .name("idn-node-find-site".into())
            .spawn(look);
        if let Err(e) = spawned {
            self.log(&format!("sites: looking for the site on the network: {e}"));
        }
    }

    /// Whether the active site's Site Manager is still to be found on this network: the site
    /// is reached over the link alone, with a membership from its slot's files (§N.43.1), so
    /// the search of a Node without one never runs.
    pub(in crate::server) fn wants_lan(&self, s: &Settings) -> bool {
        self.link_only_site(s)
            && self.enrollment().is_some()
            && self.trial_site().is_none()
            && s.site.as_ref().is_none_or(|x| !self.record(x).revoked)
            && !self.runs_own_site_now(s)
    }

    /// While the active site is reached over the link alone: its Site Manager looked for on
    /// the network every 30 s (or when asked to look now), and reached there too once found
    /// ([`Self::adopt_lan`]). On a thread of its own: a machine away from its site's network
    /// looks for good, and each look would hold the site loop up for its 2 s.
    pub(in crate::server) fn adopt_turn(self: &Arc<Self>, next_look: &mut Instant) {
        if !self.wants_lan(&self.settings())
            || (Instant::now() < *next_look && !self.search_now.swap(false, Ordering::Relaxed))
        {
            return;
        }
        *next_look = Instant::now() + Duration::from_secs(30);
        self.look_for_site(|core, found| {
            core.adopt_lan(found, &|slot, at| core.proves_site(slot, at));
        });
    }

    /// While the active site's server is one found on the network ([`Self::found_site`])
    /// and the link is up: once the server hasn't been reached for [`FOUND_LOST`], it is
    /// let go of ([`Self::release_lan`]) and not looked for again for [`FOUND_AGAIN`]. The
    /// link being up says the Site Manager runs: it is this machine that isn't on its
    /// network any more, or the address that is no longer its own. `lost`: since when,
    /// kept by the site loop.
    pub(in crate::server) fn release_turn(
        &self,
        lost: &mut Option<Instant>,
        next_adopt_look: &mut Instant,
    ) {
        let s = self.settings();
        let there = matches!(
            self.enrollment().map(|e| e.state()),
            Some(TrustState::Enrolled { connected: true })
        );
        if there || !self.found_site(&s) || !self.link_connected(&s) {
            *lost = None;
            return;
        }
        if lost.get_or_insert_with(Instant::now).elapsed() < FOUND_LOST {
            return;
        }
        *lost = None;
        if self.release_lan() {
            *next_adopt_look = Instant::now() + FOUND_AGAIN;
        }
    }

    /// Notes the sites found on the network (for the list's `found`).
    pub(in crate::server) fn note_seen(
        &self,
        found: &[idn_open_protocol::discovery::site::SiteInfo],
    ) {
        *self.sites_seen.lock_ok() = found
            .iter()
            .map(|f| f.ca.chars().take(16).collect())
            .collect();
        *self.sites_seen_list.lock_ok() = found.to_vec();
    }

    /// A connected program holds the auto-switch back (§N.43.5) while its connection
    /// lasts, or lets go: `reason` is shown with it (the panel, `idn-node sites`).
    /// Switching by hand still works.
    pub(in crate::server) fn site_hold(&self, cid: u64, app: &str, on: bool, reason: &str) {
        let mut h = self.site_holds.lock_ok();
        let was = h.len();
        if on {
            let reason: String = reason
                .chars()
                .filter(|c| !c.is_control())
                .take(120)
                .collect();
            h.insert(cid, (app.to_owned(), reason));
        } else {
            h.remove(&cid);
        }
        let now = h.len();
        drop(h);
        if now != was {
            self.log(&format!(
                "sites: {app} {} the auto-switch",
                if on { "holds" } else { "let go of" }
            ));
        }
    }

    /// A program's connection ended: its hold too.
    pub(in crate::server) fn release_site_hold(&self, cid: u64) {
        let gone = self.site_holds.lock_ok().remove(&cid);
        if let Some((app, _)) = gone {
            self.log(&format!(
                "sites: {app} disconnected: its hold on the auto-switch ends"
            ));
        }
    }

    /// Whether a site found on the network is asked to join: the host's choice while it runs
    /// ([`Self::set_auto_site_override`]), else the setting `auto_site`.
    pub(in crate::server) fn auto_site_on(&self, s: &Settings) -> bool {
        match self.auto_site_override.load(Ordering::Relaxed) {
            1 => false,
            2 => true,
            _ => s.auto_site,
        }
    }

    /// The host's choice of the site search (`host::Config::auto_site`): it wins over the
    /// setting while it runs.
    pub fn set_auto_site_override(&self, v: Option<bool>) {
        self.auto_site_override
            .store(v.map_or(0, |on| 1 + u8::from(on)), Ordering::Relaxed);
    }

    /// The host's choice of the auto-switch (`host::Config::auto_switch`): it wins over
    /// the setting while it runs.
    pub fn set_auto_switch_override(&self, v: Option<bool>) {
        self.auto_switch_override.store(
            match v {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            },
            Ordering::Relaxed,
        );
    }

    /// A program holds the auto-switch back while connected (§N.43.5).
    /// (Under the clients' lock: a program that disconnected while this waited is
    /// gone from them, and its hold never set; set after the disconnect's release it
    /// stayed for good. `on`: true/1/yes/on, anything else lets go.)
    pub(in crate::server) fn req_site_hold(&self, rq: &Req<'_>) -> Element {
        let (cid, m) = (rq.cid, rq.m);
        let clients = self.clients.lock_ok();
        let Some(app) = clients.get(&cid).map(|c| c.app.clone()) else {
            return rq.error(Code::BadRequest, "this program is disconnecting");
        };
        let on = matches!(
            m.attr("on").map(str::to_ascii_lowercase).as_deref(),
            Some("true" | "1" | "yes" | "on")
        );
        self.site_hold(cid, &app, on, m.attr("reason").unwrap_or(""));
        drop(clients);
        rq.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An older slot of the active site is dropped only once its record could be read: the
    /// settings in it are carried over first.
    #[test]
    fn an_older_slot_that_cant_be_read_keeps_its_settings() {
        use idn_open_protocol::trust::pki::{Ca, KeyFile};
        let dir = idn_common::testing::TempDir::new("idn-node-older-slot-unread");
        let core = NodeCore::start(dir.path()).unwrap();
        let ca = Ca::from_key(KeyFile::generate().unwrap()).unwrap();
        let (cert, _) = ca.issue(&core.device_key.spki(), "PC", "app").unwrap();
        let slot = core
            .join_by_token(&crate::link::sites::Joined {
                ca: ca.cert_der(),
                cert,
                crl: Vec::new(),
                urls: vec!["ws://127.0.0.1:1/l".into()],
                name: "PC".into(),
                name_given: false,
                site_name: None,
                tags: Default::default(),
            })
            .unwrap();
        assert!(core.stored_record(&slot).pushed.is_empty());
        let older = SiteRecord {
            id: core.record(&slot).id,
            pushed: BTreeMap::from([("a_setting".to_owned(), "its value".to_owned())]),
            ..Default::default()
        };
        // (Under the hold the site loop's own rounds take: none sees it half made.)
        let other = {
            let _one_at_a_time = core.changing.lock_ok();
            let other = core.new_slot().unwrap();
            let d = core.slot_dir(&other);
            for f in ["ca.crt", "device.crt"] {
                std::fs::copy(core.slot_dir(&slot).join(f), d.join(f)).unwrap();
            }
            // (A folder in its place: there, and not readable as a file.)
            std::fs::remove_file(d.join(RECORD)).unwrap();
            std::fs::create_dir(d.join(RECORD)).unwrap();
            other
        };
        let r = core.record(&other);
        assert!(r.unread && r.id == older.id, "{r:?}");
        core.settle_site();
        assert!(core.slots().contains(&other), "kept while it can't be read");
        {
            let _one_at_a_time = core.changing.lock_ok();
            let d = core.slot_dir(&other);
            std::fs::remove_dir(d.join(RECORD)).unwrap();
            older.save(&d).unwrap();
        }
        // (A round while the site loop has its own is skipped: again.)
        let done = || {
            core.settle_site();
            !core.slots().contains(&other) && core.stored_record(&slot).pushed == older.pushed
        };
        let end = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < end, "carried over, and the older one gone");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A Site Manager out of reach at an address in numbers is looked for from 10 s on, every
    /// 30 s without end, whichever network the address was of; one kept as a name isn't.
    #[test]
    fn a_site_manager_out_of_reach_is_looked_for_without_end() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        for server in ["192.168.10.10:5959", "10.20.30.40:5959", "172.16.0.5"] {
            let mut looks = Vec::new();
            let mut next = start;
            for s in (0..6 * 3600).step_by(2) {
                if follow_due(Some(server), Some(start), next, at(s)) {
                    looks.push(s);
                    next = at(s) + FOLLOW_EVERY;
                }
            }
            assert_eq!(looks[..3], [10, 40, 70], "{server}");
            assert!(looks.windows(2).all(|w| w[1] - w[0] == 30), "{server}");
            assert!(looks.last().is_some_and(|s| s + 30 >= 6 * 3600), "{server}");
        }
        let due = |server, unreachable| follow_due(server, unreachable, start, at(60));
        assert!(!due(Some("192.168.10.10:5959"), None), "it is reached");
        assert!(!due(Some("sm.example:5959"), Some(start)));
        assert!(!due(None, Some(start)));
    }

    /// The auto-switch's choice (§N.43.2): the one other remembered site found; none
    /// while the active site's Site Manager is there; none of several.
    #[test]
    fn the_auto_switch_takes_the_one_site_found() {
        let a = "a1a1a1a1a1a1a1a1";
        let b = "b2b2b2b2b2b2b2b2";
        let c = "c3c3c3c3c3c3c3c3";
        let others = vec![
            ("site-2".to_owned(), b.to_owned()),
            ("site-3".to_owned(), c.to_owned()),
        ];
        let ca = |id: &str| format!("{id}{}", "0".repeat(48));
        assert_eq!(
            auto_switch_pick(a, &others, &[ca(b)]),
            AutoSwitch::To("site-2".into())
        );
        assert_eq!(
            auto_switch_pick(a, &others, &[ca(a), ca(b)]),
            AutoSwitch::Stay
        );
        assert_eq!(auto_switch_pick(a, &others, &[]), AutoSwitch::Stay);
        assert_eq!(
            auto_switch_pick(a, &others, &[ca(b), ca(c)]),
            AutoSwitch::Choose(2)
        );
        // No site active (or its id not known yet): any one found is taken.
        assert_eq!(
            auto_switch_pick("", &others, &[ca(c)]),
            AutoSwitch::To("site-3".into())
        );
        // A site with no id noted is never matched (an empty id starts every CA).
        let unnamed = vec![("site-4".to_owned(), String::new())];
        assert_eq!(auto_switch_pick("", &unnamed, &[ca(b)]), AutoSwitch::Stay);
    }
}
