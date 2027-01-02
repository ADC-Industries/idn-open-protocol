//! The link's sites (idn-node.md §N.43, §N.44): the active slot read for the link, a
//! token join kept in a slot and made active, the slot's revocation list kept, and
//! leaving; and the active site reached over the link found on the LAN too.

use super::*;
use idn_common::fsutil::still_there;

/// A Site Manager's address kept as numbers, with the Discovery Server's usual port where
/// none was given (`10.0.0.5` is `10.0.0.5:5959`); `None` for a name.
pub(in crate::server) fn kept_numbers(server: &str) -> Option<std::net::SocketAddr> {
    idn_common::net::with_default_port(server, idn_open_protocol::discovery::ds::DEFAULT_PORT)
        .parse()
        .ok()
}

/// Whether the site in a slot answers at an address: [`NodeCore::proves_site`], or a test's.
pub(in crate::server) type Proves<'a> = &'a dyn Fn(&str, std::net::SocketAddr) -> io::Result<()>;

/// How long the addresses announced for a site are tried at one look at most (a flood of
/// forged announcements); the last one tried may take longer.
const PROVE_MOST: Duration = Duration::from_secs(15);

/// The most addresses whose failed proof is remembered as said.
const UNPROVEN_KEPT: usize = 64;

/// The link's side of the remembered sites. One key for the machine (`device.key` in the
/// Node's state).
impl crate::link::sites::SiteStore for NodeCore {
    fn key(&self) -> &idn_open_protocol::trust::pki::KeyFile {
        &self.device_key
    }

    fn active(&self) -> Option<crate::link::sites::LinkSite> {
        self.active_checked().ok().flatten()
    }

    fn active_checked(&self) -> io::Result<Option<crate::link::sites::LinkSite>> {
        self.settings_known()?;
        let Some(slot) = self.settings().site else {
            // (The settings gone, removed or set aside as damaged, while sites are
            // remembered: which was active isn't known, also once they are saved anew. Taken
            // for none, what was queued for it was deleted.)
            let trial = self.trial_site().and_then(|t| t.slot);
            if (self.site_unknown() || !still_there(&self.dir.join(SETTINGS_FILE)))
                && self
                    .slots()
                    .iter()
                    .any(|slot| Some(slot) != trial.as_ref() && self.slot_joined(slot))
            {
                return Err(io::Error::other(
                    "this machine's settings are gone, and with them which of its remembered \
                     sites is the active one: switch to it, or leave",
                ));
            }
            return Ok(None);
        };
        // The record says whether the site let this machine go and may hold the link's
        // addresses: there and not readable now, neither is known.
        let file = self.slot_dir(&slot).join(RECORD);
        if let Err(e) = std::fs::read(&file)
            && e.kind() != io::ErrorKind::NotFound
        {
            return Err(io::Error::new(e.kind(), format!("{}: {e}", file.display())));
        }
        let r = self.record(&slot);
        if r.unread {
            return Err(io::Error::other(format!("{}: not read", file.display())));
        }
        if r.revoked {
            return Ok(None);
        }
        // A slot joined on the LAN: its link addresses, if the site gives them, come with
        // its pushed settings (`link_urls`, space-separated).
        let pushed: Vec<String> = r
            .pushed
            .get(LINK_URLS)
            .map(|v| v.split_whitespace().map(str::to_owned).collect())
            .unwrap_or_default();
        crate::link::sites::read_slot(&self.slot_dir(&slot), &slot, pushed)
    }

    fn switched_from(&self, slot: &str) -> bool {
        self.settings().site.as_deref() != Some(slot)
    }

    fn site_manager_beside(&self) -> bool {
        self.has_hosted_site_manager()
    }

    fn join(&self, j: &crate::link::sites::Joined) -> io::Result<String> {
        self.join_by_token(j)
    }

    fn keep_crl(&self, slot: &str, der: &[u8]) {
        if valid_slot(slot) && self.slot_dir(slot).is_dir() {
            crate::link::sites::write_crl(&self.slot_dir(slot), der);
            // The membership of that slot (its programs' trust) takes it at once.
            if self.member_slot(&self.settings()).as_deref() == Some(slot)
                && let Some(e) = self.member.read_ok().enrollment.clone()
            {
                e.reload_crl();
            }
        }
    }

    fn revoked(&self, site: &crate::link::sites::LinkSite) {
        let _one_at_a_time = self.changing.lock_ok();
        let s = self.settings();
        // Only a membership held over the link: one that joined at a server on the LAN hears
        // it there (one whose server was only found on the network may be away from it).
        // And only of the certificate it was refused with: joined again since, the machine
        // has a new one.
        if !(self.link_only_site(&s) || self.found_site(&s))
            || s.site.as_ref() != Some(&site.slot)
            || !matches!(self.active_checked(), Ok(Some(now)) if now.same_link(site))
        {
            return;
        }
        // (The answer is for the certificate this machine holds now: the wait after a join
        // by token is for the one before it. Held to that wait, a machine revoked within
        // a minute of its join, and started again, read as joined.)
        {
            let mut joined = self.joined_again.lock_ok();
            if joined.as_ref().is_some_and(|(slot, _)| *slot == site.slot) {
                *joined = None;
            }
        }
        let member = self.member.read_ok().enrollment.clone();
        if let Some(e) = &member {
            self.log("link: the site revoked this machine");
            e.told_revoked();
        }
        // Noted in the site's record now, not at the site loop's next round: the record is
        // all that says so once the program starts again, or its membership is made anew
        // (a change of the settings).
        let mut r = self.stored_record(&site.slot);
        if !r.revoked && !r.unread {
            r.revoked = true;
            if r.id.is_empty() {
                r.id = member.and_then(|e| e.ca_id()).unwrap_or_default();
            }
            self.save_record(&site.slot, &r);
            self.revoked_now(&site.slot, &r);
        }
    }

    fn keep_urls(&self, slot: &str, urls: &[String]) {
        if !valid_slot(slot) || urls.is_empty() {
            return;
        }
        // The slot's files and record are written by a join, a settings push and the
        // site loop under the same hold: a read-change-save between theirs lost one.
        let _one_at_a_time = self.changing.lock_ok();
        let dir = self.slot_dir(slot);
        if !dir.is_dir() {
            return;
        }
        // A token join's slot: its `link.json`.
        if crate::link::sites::has_link_file(&dir) {
            crate::link::sites::keep_urls_in(&dir, urls);
            return;
        }
        // A LAN membership the site gave link addresses (its pushed `link_urls`): those
        // follow the Site Manager too, so a machine joined on site and taken elsewhere
        // reaches it at its new addresses (idn-link.md §L.4.5). One with none stays so:
        // never given a `link.json`.
        let mut r = self.record(slot);
        let Some(cur) = r.pushed.get(LINK_URLS).filter(|v| !v.trim().is_empty()) else {
            return;
        };
        let new = urls.join(" ");
        if cur.split_whitespace().eq(urls.iter().map(String::as_str)) {
            return;
        }
        r.pushed.insert(LINK_URLS.into(), new.clone());
        self.save_record(slot, &r);
        self.log(&format!("link: the Site Manager's addresses are now {new}"));
    }

    fn leave(&self) -> io::Result<()> {
        self.leave_site().map_err(io::Error::other)
    }

    fn may_join(&self, ca_fingerprint: &[u8; 32]) -> io::Result<()> {
        self.may_join_by_token()
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e))?;
        self.room_for_site(&idn_common::hex::hex(ca_fingerprint))
    }

    fn set_on_leave(&self, f: crate::link::sites::OnLeave) {
        *self.on_leave.lock_ok() = Some(f);
    }

    fn set_link_state(&self, f: crate::link::sites::LinkState) {
        *self.link_state.lock_ok() = Some(f);
    }

    fn set_link_status(&self, f: crate::link::sites::LinkStatus) {
        *self.link_status.lock_ok() = Some(f);
    }

    fn set_site_ask(&self, f: crate::link::sites::SiteAsk) {
        *self.site_ask.lock_ok() = Some(f);
    }

    fn set_token_join(&self, f: crate::link::sites::TokenJoin) {
        *self.token_join.lock_ok() = Some(f);
    }

    fn set_cancel_join(&self, f: crate::link::sites::CancelJoin) {
        *self.cancel_join.lock_ok() = Some(f);
    }

    fn set_pushed_settings(&self, f: crate::link::sites::PushedSettings) {
        *self.pushed_settings.lock_ok() = Some(f);
    }

    fn set_on_settings_read(&self, f: crate::link::sites::SettingsRead) {
        *self.on_settings_read.lock_ok() = Some(f);
    }

    fn node_status(&self) -> Option<serde_json::Value> {
        // (Made outside the lock: the status takes the Node's own.)
        let f = self.status_json.lock_ok().clone()?;
        Some(f())
    }

    /// The Node's name now, in its active site: one set after the link started counts at
    /// once. Empty: the link's own.
    fn machine_name(&self) -> Option<crate::link::sites::MachineName> {
        machine_name_of(self.settings())
    }

    fn machine_name_in(&self, slot: &str) -> Option<crate::link::sites::MachineName> {
        self.name_in_site(Some(slot))
    }

    /// (Joined before: its slot may hold the name that site gave. A person's name set
    /// before the join, `idn-node set name=U4` then `idn-node join --token …`, is the one
    /// offered.)
    fn machine_name_for(
        &self,
        ca_fingerprint: &[u8; 32],
    ) -> Option<crate::link::sites::MachineName> {
        let slot = self.slot_of_ca(&idn_common::hex::hex(ca_fingerprint));
        self.name_in_site(slot.as_deref())
    }

    fn join_by_code(&self, code: &str) -> io::Result<()> {
        self.join_code(code)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))
    }

    fn set_remote_support(&self, r: std::sync::Weak<dyn std::any::Any + Send + Sync>) {
        // (Handed over as `Any` by the shared link code: the Node's remote support.)
        let Some(remote) = r
            .upgrade()
            .and_then(|a| a.downcast::<crate::link::remote::Remote>().ok())
        else {
            return;
        };
        // The station's chat replies go up the membership current when they are sent
        // (a site left and joined again: the new one).
        if let Some(me) = self.me.get().cloned() {
            remote.set_trust_source(Arc::new(move || me.upgrade()?.enrollment()));
        }
        *self.remote_support.lock_ok() = Some(Arc::downgrade(&remote));
    }

    fn set_node_settings(&self, part: &toml::Table) -> io::Result<bool> {
        self.set_from_document(part).map(|()| true)
    }

    fn run_command(&self, c: &idn_open_protocol::node::command::Command) -> io::Result<()> {
        // The one handler the trust connection's commands take too (`do_command`).
        let me = self
            .me
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| Code::NotRunning.io("the Node is stopping"))?;
        me.do_command(c).map(drop).map_err(io::Error::other)
    }

    fn node_report(&self) -> Option<Element> {
        Some(self.report())
    }

    fn node_set(&self, m: &Element, slot: &str) -> io::Result<Element> {
        let me = self
            .me
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or_else(|| Code::NotRunning.io("the Node is stopping"))?;
        Ok(me.apply_link_node_set(m, slot))
    }
}

/// The name of settings `s` with where it comes from; `None` for an empty one.
fn machine_name_of(s: Settings) -> Option<crate::link::sites::MachineName> {
    Some(crate::link::sites::MachineName {
        name: s.name,
        set: s.name_set,
    })
    .filter(|n| !n.name.trim().is_empty())
}

impl NodeCore {
    /// The machine's name in the site kept in `slot` (`None`: a site it has none for): the
    /// one that site gave it, else the machine's own, set by a person or the default; never
    /// one another site gave it (offered to the next site as set on purpose, the active
    /// site's name for the machine took the place of the one the token named it).
    fn name_in_site(&self, slot: Option<&str>) -> Option<crate::link::sites::MachineName> {
        let now = self.settings();
        if slot.is_some() && slot == now.site.as_deref() {
            return machine_name_of(now);
        }
        if let Some(name) = slot.and_then(|s| self.record(s).given_name()) {
            return Some(crate::link::sites::MachineName { name, set: true });
        }
        // (The settings in force hold the machine's own, but where the active site gave
        // it one.)
        let given = now
            .site
            .as_deref()
            .is_some_and(|s| self.record(s).given_name().is_some());
        machine_name_of(if given {
            // (Not readable now: as with none set.)
            self.own_settings().unwrap_or_else(|_| Settings::defaults())
        } else {
            now
        })
    }

    /// The slot of the remembered site whose CA has the fingerprint `ca_hex` (its SPKI's
    /// SHA-256, hex: a token's).
    fn slot_of_ca(&self, ca_hex: &str) -> Option<String> {
        let id = ca_hex.get(..16).unwrap_or(ca_hex).to_ascii_lowercase();
        // (A record's id comes from its CA when not noted yet: `record`.)
        self.slots().into_iter().find(|x| self.record(x).id == id)
    }

    /// Hands settings the Site Manager pushed over the trust connection (or `{}`: the
    /// site's are gone) to the link's modules, as the link's are; `false` while the
    /// link's modules aren't running.
    pub(in crate::server) fn take_site_settings(&self, cfg: serde_json::Value) -> bool {
        let f = self.pushed_settings.lock_ok().clone();
        f.map(|f| f(cfg)).is_some()
    }

    /// Ends a token join still waiting to be admitted, once a person chose something else
    /// (a join by code, a switch by hand, leaving). Not the auto-switch: nobody asked it to.
    pub(in crate::server) fn cancel_waiting_join(&self) {
        // (Called outside the lock: the link takes its own.)
        let f = self.cancel_join.lock_ok().clone();
        if let Some(f) = f {
            f();
        }
    }

    /// Whether a token join may go ahead (asked before the token is used, and again
    /// before its result is kept): not on a machine its site locked (its Site Manager
    /// lets it go), nor on one that runs its site's Site Manager.
    pub(crate) fn may_join_by_token(&self) -> Result<(), Refusal> {
        self.settings_known()?;
        if self.site_locked() {
            return Err(Code::SiteLocked
                .why("this machine is locked by its site: its Site Manager lets it go first"));
        }
        if self.runs_own_site_now(&self.settings()) {
            return Err(Code::Conflict
                .why("this machine runs its site's Site Manager: turn that off first"));
        }
        Ok(())
    }

    /// Whether a site whose CA has the fingerprint `ca_hex` (its SPKI's SHA-256, hex: a
    /// token's) may be joined by token without going over `sites.max`: one remembered
    /// already takes its own slot again. Asked before the token is used (the Site Manager
    /// spends it and enrols the machine at once); [`Self::join_by_token`] checks again
    /// under the settings lock.
    pub(crate) fn room_for_site(&self, ca_hex: &str) -> io::Result<()> {
        let known = self.slot_of_ca(ca_hex).is_some();
        let max = self.settings().sites.max;
        if known || self.joined_count() < max as usize {
            return Ok(());
        }
        Err(too_many_sites(max))
    }

    /// A token join (§N.43, idn-site-manager.md §SM.4.4): kept in the slot this machine
    /// has for that site (one joined on the LAN gets the link's addresses beside its
    /// membership), else in a new slot, then made the active site. The site active before
    /// stays remembered.
    pub(crate) fn join_by_token(&self, j: &crate::link::sites::Joined) -> io::Result<String> {
        self.may_join_by_token()
            .map_err(|e| io::Error::new(io::ErrorKind::PermissionDenied, e))?;
        let id = crate::link::sites::ca_id(&j.ca)
            .ok_or_else(|| idn_common::err::invalid_data("the site's CA doesn't read"))?;
        let slot = {
            let _one_at_a_time = self.changing.lock_ok();
            let s = self.settings();
            let existing = self.slots().into_iter().find(|x| self.record(x).id == id);
            let slot = match &existing {
                Some(x) => x.clone(),
                None => {
                    if self.joined_count() >= s.sites.max as usize {
                        return Err(too_many_sites(s.sites.max));
                    }
                    self.new_slot()?
                }
            };
            let d = self.slot_dir(&slot);
            if let Err(e) = crate::link::sites::write_slot(&d, &self.dir.join("device.key"), j) {
                if existing.is_none() {
                    self.drop_slot(&slot);
                }
                return Err(e);
            }
            let mut r = self.record(&slot);
            r.id = id;
            match &j.site_name {
                Some(n) => r.name = n.clone(),
                None if r.name.is_empty() => {
                    r.name = j.urls.first().map(|u| url_host(u)).unwrap_or_default()
                }
                None => {}
            }
            let was_revoked =
                std::mem::take(&mut r.revoked) | self.revoked_said.lock_ok().remove(&slot);
            r.last_active = idn_common::epoch::secs();
            *self.joined_again.lock_ok() = Some((slot.clone(), Instant::now()));
            self.save_record(&slot, &r);
            if was_revoked {
                self.say_revoked(&r, true);
            }
            // The site active already, over the link alone: its membership is made again,
            // on the new certificate. (It has no server to ask again, so nothing looked for
            // that: joined again after a revocation, the machine stayed without a
            // certificate and was marked revoked again a minute later.)
            if s.site.as_deref() == Some(slot.as_str()) && self.link_only_site(&s) {
                self.rebuild_member();
            }
            slot
        };
        self.log(&format!("sites: joined a site by token, kept as {slot}"));
        // (The site active already, revoked and joined again: nothing to switch. With a
        // server its membership takes the new certificate from the slot by itself, within
        // the trust code's 15 s retry of a refused device.)
        self.switch_site(&slot, false).map_err(|e| {
            io::Error::other(e.said(|e| {
                format!(
                    "joined the site (remembered as {slot}), but it couldn't be made active: {e}"
                )
            }))
        })?;
        // (Only a name the site gave: the machine's own default come back is no name to
        // keep, it goes on following the computer's.)
        if j.name_given {
            self.take_site_name(&slot, &j.name);
        }
        let _ = self.events.send(self.identity().to_xml());
        Ok(slot)
    }

    /// The name site `slot` gave this machine at a token join, taken where the Node has none
    /// set on purpose, and kept as that site's as a name its Site Manager sets is: the
    /// machine has one name, here and at the site. (It went by the token's name until its
    /// first hello, and by its host name from then on.)
    fn take_site_name(&self, slot: &str, name: &str) {
        let name = name.trim();
        let _one_at_a_time = self.changing.lock_ok();
        let s = self.settings();
        // (One that is the computer's name too is taken: the machine's from then on, not its
        // default.)
        if s.site.as_deref() != Some(slot) || s.name_set || name.is_empty() {
            return;
        }
        let c = Change {
            name: Some(name.to_owned()),
            from_site: true,
            ..Default::default()
        };
        match self.set_held(c) {
            Ok(()) => {
                if let Err(e) =
                    self.keep_pushed(&Element::new("idn_node_set").with_attr("name", name))
                {
                    self.log(&format!("sites: the name the site gave, {name:?}: {e}"));
                }
                self.log(&format!("sites: this machine is {name:?} at its site"));
            }
            Err(e) => self.log(&format!("sites: the name the site gave, {name:?}: {e}")),
        }
    }

    /// The active site is reached by the link only (a token join: no server on the LAN).
    pub(in crate::server) fn link_only_site(&self, s: &Settings) -> bool {
        s.site.is_some() && s.server.is_none()
    }

    /// The link as it is now (its slot, connected or not), once the link started and
    /// while it has a site with link addresses.
    pub(crate) fn link_now(&self) -> Option<crate::link::sites::LinkNow> {
        // (Read outside the lock: the link takes its own.)
        let f = self.link_state.lock_ok().clone()?;
        f()
    }

    /// The link client's whole status (`link::client::Status` as JSON), null while the
    /// link isn't running.
    pub(crate) fn link_status(&self) -> serde_json::Value {
        let f = self.link_status.lock_ok().clone();
        f.and_then(|f| f()).unwrap_or_default()
    }

    /// Asks the Site Manager of the site in `slot` over the link: its answer's status and
    /// payload.
    pub(in crate::server) fn ask_site(
        &self,
        slot: &str,
        kind: &str,
        payload: Vec<u8>,
    ) -> io::Result<(u8, Vec<u8>)> {
        // (Asked outside the lock: the answer may take seconds.)
        let f = self.site_ask.lock_ok().clone();
        let f = f.ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))?;
        f(slot, kind, payload)
    }

    /// How to read the SQL module's queries and their states, for the status's `<sql>`
    /// (§N.47.6.4): set once the link's modules started.
    pub(crate) fn set_sql_states(&self, f: crate::link::service::SqlStates) {
        *self.sql_states.lock_ok() = Some(f);
    }

    /// How to read what of the link isn't as it should be, for the problems (§N.41.3).
    pub(crate) fn set_link_troubles(&self, f: crate::link::service::TroublesReader) {
        *self.link_troubles.lock_ok() = Some(f);
    }

    /// What of the link isn't as it should be now; nothing without one.
    pub(in crate::server) fn link_troubles(&self) -> crate::link::service::Troubles {
        // (Read outside the lock: the link takes its own.)
        let f = self.link_troubles.lock_ok().clone();
        f.map(|f| f()).unwrap_or_default()
    }

    /// The SQL module's queries and their states now; empty while the module doesn't run.
    pub(crate) fn sql_now(
        &self,
    ) -> std::collections::BTreeMap<String, crate::link::sql::QueryState> {
        // (Read outside the lock: the modules take their own.)
        let f = self.sql_states.lock_ok().clone();
        f.map(|f| f()).unwrap_or_default()
    }

    /// Makes the status the panel gives the one the local API answers (the panel, as
    /// it starts).
    pub(crate) fn set_status_json(&self, f: StatusJson) {
        *self.status_json.lock_ok() = Some(f);
    }

    /// The link to the active site is connected now.
    pub(in crate::server) fn link_connected(&self, s: &Settings) -> bool {
        s.site.as_deref().is_some_and(|slot| {
            self.link_now()
                .is_some_and(|l| l.connected && l.slot == slot)
        })
    }

    /// The active site, reached over the link only, found on the network (§N.11.4,
    /// §N.43.1): its Site Manager's address is kept in its slot and the trust connection
    /// opened with the certificate the token join brought (the same site CA): no request
    /// to join, nothing for the Site Manager to approve. The link stays as it is. Exactly
    /// one address found with the active site's id where the site answers (`proves`): an
    /// announcement alone is anyone's, and the machine's programs look their sources up at
    /// the address kept. True when it was taken.
    pub(in crate::server) fn adopt_lan(
        &self,
        found: &[idn_open_protocol::discovery::site::SiteInfo],
        proves: Proves<'_>,
    ) -> bool {
        let wanted = |s: &Settings| -> Option<(String, SiteRecord)> {
            let slot = s.site.clone().filter(|_| self.link_only_site(s))?;
            let r = self.record(&slot);
            let known = !r.revoked && !r.id.is_empty() && self.slot_joined(&slot);
            known.then_some((slot, r))
        };
        let Some((slot, r)) = wanted(&self.settings()) else {
            return false;
        };
        let hits = found.iter().filter(|f| f.ca.starts_with(r.id.as_str()));
        // (Asked with the settings let go: it may take seconds.)
        let Some(f) = self.proven(&slot, hits, proves) else {
            return false;
        };
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        let Some((_, mut r)) = wanted(&now).filter(|(s, w)| *s == slot && w.id == r.id) else {
            return false; // changed meanwhile
        };
        r.server = f.server();
        r.found = true;
        r.last_address = Some(f.addr.to_string());
        if let Err(e) = self.keep_record(&slot, &r) {
            self.log(&format!("sites: keeping {slot}'s address on the LAN: {e}"));
            return false;
        }
        // (The machine's own settings can't be read now: at a later look.)
        let Ok(s) = self.compose(&now, Some(&slot)) else {
            return false;
        };
        if let Err(e) = self.commit(&now, s, Commit::default()) {
            self.log(&format!(
                "sites: reaching {slot}'s site on the LAN too: {e}"
            ));
            return false;
        }
        self.log(&format!(
            "sites: the site {} (reached over the link) found on the network at {}: \
             connecting there too with this machine's certificate from it (no request to join)",
            if r.name.is_empty() { &r.id } else { &r.name },
            r.server
        ));
        true
    }

    /// The one of `hits` (announcements with the id of the site in `slot`) at whose address
    /// that site answers; none when none does, or more than one. An address where it
    /// doesn't is said once in the log and changes nothing.
    fn proven<'a>(
        &self,
        slot: &str,
        hits: impl Iterator<Item = &'a idn_open_protocol::discovery::site::SiteInfo>,
        proves: Proves<'_>,
    ) -> Option<&'a idn_open_protocol::discovery::site::SiteInfo> {
        let began = Instant::now();
        let mut there = Vec::new();
        for f in hits {
            if began.elapsed() > PROVE_MOST {
                break;
            }
            let at = std::net::SocketAddr::from((f.addr, f.port));
            let proof = proves(slot, at);
            let mut said = self.unproven_said.lock_ok();
            match proof {
                Ok(()) => {
                    said.remove(&at);
                    there.push(f);
                }
                Err(e) => {
                    if said.len() >= UNPROVEN_KEPT {
                        said.clear();
                    }
                    if said.insert(at) {
                        drop(said);
                        self.log(&format!(
                            "sites: {at} is announced on the network as {slot}'s site, but the \
                             site doesn't answer there: not used ({e})"
                        ));
                    }
                }
            }
        }
        match there.as_slice() {
            [f] => Some(*f),
            _ => None,
        }
    }

    /// Whether the site in `slot` answers at `at` itself: a trust connection's handshake
    /// there, its certificate checked against the slot's site CA, and the address the site
    /// says it was reached at (a stranger's that passes the connection on isn't it).
    pub(in crate::server) fn proves_site(
        &self,
        slot: &str,
        at: std::net::SocketAddr,
    ) -> io::Result<()> {
        let d = self.slot_dir(slot);
        let creds = crate::link::tls::creds(
            self.device_key.clone(),
            std::fs::read(d.join("device.crt"))?,
            std::fs::read(d.join("ca.crt"))?,
            None,
        )?;
        idn_open_protocol::trust::site_answers_at(at, &creds)
    }

    /// The active site's server is one found on the network for a site joined over the
    /// link ([`Self::adopt_lan`]): the link is its membership's road, the server an extra.
    pub(in crate::server) fn found_site(&self, s: &Settings) -> bool {
        s.server.is_some()
            && s.site
                .as_deref()
                .is_some_and(|slot| self.record(slot).found)
    }

    /// The address found on the network for the active site ([`Self::adopt_lan`]) is let
    /// go of: the site is reached over the link alone again, as before it was found, and
    /// looked for on the network anew. For a machine that left its site's network: with
    /// the address kept, its programs asked a Discovery Server that no longer answers
    /// and announced nothing. True when it was let go of.
    pub(in crate::server) fn release_lan(&self) -> bool {
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        let (Some(slot), Some(kept)) = (now.site.clone(), now.server.clone()) else {
            return false;
        };
        let mut r = self.record(&slot);
        if !r.found || r.unread {
            return false;
        }
        r.server = String::new();
        r.found = false;
        if let Err(e) = self.keep_record(&slot, &r) {
            self.log(&format!(
                "sites: letting go of {slot}'s address on the LAN: {e}"
            ));
            return false;
        }
        // (The machine's own settings can't be read now: at a later look.)
        let Ok(s) = self.compose(&now, Some(&slot)) else {
            return false;
        };
        if let Err(e) = self.commit(&now, s, Commit::default()) {
            self.log(&format!(
                "sites: reaching {slot}'s site over the link alone again: {e}"
            ));
            return false;
        }
        self.log(&format!(
            "sites: the site {} isn't reached at {kept} any more, where it was found on the \
             network: over the link alone again",
            if r.name.is_empty() { &r.id } else { &r.name },
        ));
        true
    }

    /// The active site's Site Manager, out of reach at the address kept, found on the
    /// network at another (its machine was given a new address, §N.11.4): that address is
    /// kept in the site's slot and the trust connection goes there, once the site was found
    /// to answer there (`proves`): an announcement alone is anyone's, and the machine's
    /// programs look their sources up at the address kept. Only an address kept as numbers
    /// is followed, with or without its port ([`kept_numbers`]; a name is looked up at each
    /// connection anyway). Exactly one found with the active site's id where the site
    /// answers, at another address than the one kept (one that still announces the kept
    /// address too is no reason to stay there: it didn't answer); true when it was taken.
    pub(in crate::server) fn follow_lan(
        &self,
        found: &[idn_open_protocol::discovery::site::SiteInfo],
        proves: Proves<'_>,
    ) -> bool {
        let wanted = |s: &Settings| -> Option<(String, String, SiteRecord)> {
            let (slot, kept) = (s.site.clone()?, s.server.clone()?);
            let r = self.record(&slot);
            let known = !r.revoked && !r.id.is_empty() && self.slot_joined(&slot);
            known.then_some((slot, kept, r))
        };
        let Some((slot, kept, r)) = wanted(&self.settings()) else {
            return false;
        };
        let Some(at) = kept_numbers(&kept) else {
            return false;
        };
        let hits = found.iter().filter(|f| {
            f.ca.starts_with(r.id.as_str()) && std::net::SocketAddr::from((f.addr, f.port)) != at
        });
        // (Asked with the settings let go: it may take seconds.)
        let Some(f) = self.proven(&slot, hits, proves) else {
            return false;
        };
        let _one_at_a_time = self.changing.lock_ok();
        let now = self.settings();
        let Some((_, _, mut r)) =
            wanted(&now).filter(|(s, k, w)| *s == slot && *k == kept && w.id == r.id)
        else {
            return false; // changed meanwhile
        };
        r.server = f.server();
        r.last_address = Some(f.addr.to_string());
        if let Err(e) = self.keep_record(&slot, &r) {
            self.log(&format!("sites: keeping {slot}'s new address: {e}"));
            return false;
        }
        // (The machine's own settings can't be read now: at a later look.)
        let Ok(s) = self.compose(&now, Some(&slot)) else {
            return false;
        };
        if let Err(e) = self.commit(&now, s, Commit::default()) {
            self.log(&format!(
                "sites: following {slot}'s site to {}: {e}",
                r.server
            ));
            return false;
        }
        self.log(&format!(
            "sites: the site {} didn't answer at {kept} and is found on the network at {}: \
             connecting there",
            if r.name.is_empty() { &r.id } else { &r.name },
            r.server
        ));
        true
    }

    /// The active site is reached on the network at `at`: its link's addresses in numbers are
    /// tried there too, before the others ([`crate::link::sites::urls_at`]); true when that is
    /// new. Only for an address where the site has shown its certificate.
    pub(in crate::server) fn link_to(&self, at: std::net::Ipv4Addr) -> bool {
        use crate::link::sites::SiteStore as _;
        let Ok(Some(site)) = self.active_checked() else {
            return false;
        };
        let Some(urls) = crate::link::sites::urls_at(&site.urls, at) else {
            return false;
        };
        self.keep_urls(&site.slot, &urls);
        true
    }

    /// Whether a site found on the network (its CA's fingerprint `ca`) is one this
    /// machine remembers already, joined or waiting (it is never asked to join again).
    pub(in crate::server) fn remembers_ca(&self, ca: &str) -> bool {
        self.slots().iter().any(|slot| {
            let id = self.record(slot).id;
            !id.is_empty() && ca.starts_with(id.as_str())
        })
    }
}
